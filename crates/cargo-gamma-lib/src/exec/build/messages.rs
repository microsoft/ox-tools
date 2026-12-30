// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! The shapes cargo's JSON output is read back as.

use std::borrow::Cow;
use std::fs;

use camino::{Utf8Path, Utf8PathBuf};
use serde::Deserialize;

use crate::exec::workspace::CompilationOwnershipEvidence;
use crate::{HashMap, HashSet};

mod source_inputs;

/// One line of cargo's `--message-format=json` stream, decoded to the fields this tool reads.
///
/// A borrowed decode rather than a `serde_json::Value`: the stream runs to megabytes, four separate
/// consumers walk it, and between them they read eight fields. Decoding into a shape that names
/// those fields lets serde skip everything else without building it, and lets the strings that are
/// only ever compared point into the line instead of onto the heap.
///
/// `Cow` rather than `&str` because a rendered diagnostic is full of escapes, and a borrowed `&str`
/// cannot represent a JSON string that needed unescaping. Every field is optional or defaulted:
/// cargo emits several kinds of message on this stream, most lines carry only some of these, and a
/// line this tool has no interest in must be skipped rather than fail the parse.
#[derive(Deserialize)]
pub(super) struct CargoMessage<'line> {
    /// What kind of message this is: `compiler-message`, `compiler-artifact`, and others.
    #[serde(borrow, default)]
    pub(super) reason: Cow<'line, str>,

    /// The diagnostic itself, on a `compiler-message`.
    #[serde(borrow, default)]
    pub(super) message: Option<CompilerMessage<'line>>,

    /// The artifacts produced, on a `compiler-artifact`.
    #[serde(borrow, default)]
    pub(super) filenames: Vec<Cow<'line, str>>,

    /// The manifest of the package being built, used to put the caller's own errors first.
    #[serde(borrow, default)]
    pub(super) manifest_path: Option<Cow<'line, str>>,

    /// Cargo's package identity for the target producing this message.
    #[serde(borrow, default)]
    pub(super) package_id: Option<Cow<'line, str>>,

    /// The target this message belongs to.
    #[serde(borrow, default)]
    pub(super) target: Option<CargoTarget<'line>>,

    /// Whether Cargo reused this compiler artifact without invoking rustc.
    #[serde(default)]
    pub(super) fresh: bool,

    /// The compilation profile on a `compiler-artifact`.
    #[serde(default)]
    pub(super) profile: CargoProfile,
}

#[derive(Deserialize)]
pub(super) struct CargoTarget<'line> {
    #[serde(borrow, default)]
    pub(super) name: Cow<'line, str>,

    #[serde(borrow, default)]
    pub(super) kind: Vec<Cow<'line, str>>,

    #[serde(borrow, default)]
    pub(super) src_path: Option<Cow<'line, str>>,
}

#[derive(Default, Deserialize)]
pub(super) struct CargoProfile {
    #[serde(default)]
    pub(super) test: bool,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct BuildEvidence {
    pub(super) fresh: usize,
    pub(super) rebuilt: usize,
    pub(super) rebuilt_targets: Vec<String>,
    pub(super) failed_targets: Vec<String>,
}

pub(super) fn build_evidence(stdout: &str, may_compile_test_harnesses: bool) -> BuildEvidence {
    let mut evidence = BuildEvidence::default();
    let mut rebuilt = HashSet::default();
    let mut failed = HashSet::default();

    for line in stdout.lines() {
        let Some(message) = cargo_message(line) else {
            continue;
        };

        match message.reason.as_ref() {
            "compiler-artifact" => {
                if message.fresh {
                    evidence.fresh = evidence.fresh.saturating_add(1);
                } else {
                    evidence.rebuilt = evidence.rebuilt.saturating_add(1);
                    if let Some(target) = message.target {
                        let _ = rebuilt.insert(target.label(message.profile.test));
                    }
                }
            }
            "compiler-message" if message.message.as_ref().is_some_and(|diagnostic| diagnostic.level == "error") => {
                if let Some(target) = message.target {
                    let may_be_test_harness = may_compile_test_harnesses
                        && target
                            .kind
                            .first()
                            .is_some_and(|kind| matches!(kind.as_ref(), "lib" | "proc-macro" | "bin"));
                    let _ = failed.insert(target.label(false));
                    if may_be_test_harness {
                        let _ = failed.insert(target.label(true));
                    }
                }
            }
            _ => {}
        }
    }

    evidence.rebuilt_targets = rebuilt.into_iter().collect();
    evidence.rebuilt_targets.sort();
    evidence.failed_targets = failed.into_iter().collect();
    evidence.failed_targets.sort();
    evidence
}

impl CargoTarget<'_> {
    fn label(&self, test: bool) -> String {
        let kind = if test {
            "test"
        } else {
            self.kind.first().map_or("target", AsRef::as_ref)
        };
        format!("{} ({kind})", self.name)
    }
}

/// A compiler diagnostic.
#[derive(Deserialize)]
pub(super) struct CompilerMessage<'line> {
    /// `error`, `warning`, and the rest of rustc's levels.
    #[serde(borrow, default)]
    pub(super) level: Cow<'line, str>,

    /// The diagnostic's primary message, without rustc's rendered source excerpt.
    #[serde(borrow, default)]
    pub(super) message: Cow<'line, str>,

    /// The compiler's own rendering, snippet and underlines and all.
    #[serde(borrow, default)]
    pub(super) rendered: Option<Cow<'line, str>>,

    /// The error code, when the diagnostic has one.
    #[serde(borrow, default)]
    pub(super) code: Option<DiagnosticCode<'line>>,

    /// Where in the source the diagnostic points.
    #[serde(borrow, default)]
    pub(super) spans: Vec<Span<'line>>,
}

/// The `E0382`-style code of a diagnostic, which arrives wrapped in an object of its own.
#[derive(Deserialize)]
pub(super) struct DiagnosticCode<'line> {
    /// The code itself.
    #[serde(borrow, default)]
    pub(super) code: Cow<'line, str>,
}

/// One region of source a diagnostic points at.
///
/// The line and column numbers are `u64` rather than `u32` because they are read from JSON that
/// this tool does not produce: a number too large for a `u32` must clamp, exactly as the field-by-
/// field reading it replaced did, rather than fail the whole message and lose the diagnostic.
#[derive(Deserialize)]
pub(super) struct Span<'line> {
    /// The file the span is in, as the compiler spelled it.
    #[serde(borrow, default)]
    pub(super) file_name: Option<Cow<'line, str>>,

    /// First line of the region, 1-based.
    #[serde(default)]
    pub(super) line_start: Option<u64>,

    /// Last line of the region, 1-based.
    #[serde(default)]
    pub(super) line_end: Option<u64>,

    /// First column of the region.
    #[serde(default)]
    pub(super) column_start: Option<u64>,

    /// Last column of the region.
    #[serde(default)]
    pub(super) column_end: Option<u64>,

    /// Whether this is the span the diagnostic is really about.
    #[serde(default)]
    pub(super) is_primary: bool,
}

/// Decodes one line of cargo's JSON stream, or `None` when it is not one.
///
/// Cargo interleaves its own prose on this stream when it feels like it, and a line that does not
/// decode is one this tool has nothing to say about rather than an error.
pub(super) fn cargo_message(line: &str) -> Option<CargoMessage<'_>> {
    serde_json::from_str(line).ok()
}

/// Names every source file the compiler actually read, according to cargo's dep-info.
///
/// Returns `None` when no dep-info could be read at all, which has to mean "do not draw any
/// conclusion" rather than "nothing was compiled": treating an unreadable scratch tree as an empty
/// set would condemn every mutant in the run as unbuilt.
///
/// Cargo writes a `.d` file beside each artifact listing the sources that went into it, in the
/// makefile format `target: dep dep dep`. That list is the compiler's own account of what it read,
/// which is the only thing that answers the question honestly. Evaluating `#[cfg]` predicates
/// ourselves would mean reimplementing feature resolution, target detection and every other
/// predicate cargo and rustc already agreed on, and being subtly wrong about it in the cases that
/// matter most.
///
/// Which `.d` files belong to *this* build is decided from the build's own artifact messages
/// rather than by looking at what is on disk. The scratch target directory is deliberately kept
/// between runs so that builds are incremental, so it accumulates dep-info from every earlier run
/// as well — including runs with a different feature set. Reading all of it would union today's
/// answer with a previous one and quietly conclude that everything was compiled, which is the
/// wrong answer in exactly the case this is here to catch.
pub(super) fn compiled_sources(stdout: &str, root: &Utf8Path) -> Option<HashSet<Utf8PathBuf>> {
    compiled_sources_with(root, dep_files(stdout).iter().map(Utf8PathBuf::as_path), |path| {
        fs::read_to_string(path.as_std_path())
    })
}

/// Collects available ownership and package-level gaps for one check.
/// See [`CompilationOwnershipEvidence`] for the distinction between missing and empty entries.
pub(super) fn compilation_owners(stdout: &str, root: &Utf8Path, packages: &HashMap<Utf8PathBuf, &str>) -> CompilationOwnershipEvidence {
    compilation_owners_at_with(
        stdout,
        root,
        packages,
        |directory| {
            Ok(fs::read_dir(directory)?
                .flatten()
                .filter_map(|entry| Utf8PathBuf::from_path_buf(entry.path()).ok())
                .collect())
        },
        |path| fs::read_to_string(path.as_std_path()),
    )
}

fn compilation_owners_at_with(
    stdout: &str,
    root: &Utf8Path,
    packages: &HashMap<Utf8PathBuf, &str>,
    entries: impl FnMut(&Utf8Path) -> std::io::Result<Vec<Utf8PathBuf>>,
    mut read: impl FnMut(&Utf8Path) -> std::io::Result<String>,
) -> CompilationOwnershipEvidence {
    let files = dep_files_with(stdout, entries);
    let mut indexed: HashMap<&Utf8Path, HashMap<&str, Vec<&Utf8Path>>> = HashMap::default();
    for path in &files {
        let (directory, (_, hash)) = path
            .parent()
            .zip(path.file_stem().and_then(|stem| stem.rsplit_once('-')))
            .expect("dep_files_with returns matched files with a parent and validated unit hash");
        indexed.entry(directory).or_default().entry(hash).or_default().push(path);
    }
    let mut embedded = HashSet::default();
    let mut graphs = HashMap::default();
    let mut evidence = compilation_owners_with(stdout, packages, |message| {
        let units: HashSet<_> = message.filenames.iter().filter_map(|name| artifact_unit(name)).collect();
        let paths = units
            .into_iter()
            .filter_map(|(directory, hash)| indexed.get(directory)?.get(hash))
            .flatten()
            .copied();
        // An empty parse gives no ownership evidence. Filtering proven data
        // inputs below can legitimately leave an empty set of compiled files.
        let mut found = compiled_sources_with(root, paths, &mut read).filter(|paths| !paths.is_empty())?;
        if let Some(entry) = message.target.as_ref().and_then(|target| target.src_path.as_deref()) {
            embedded.extend(source_inputs::remove_embedded_data(entry, root, &mut found, &mut graphs));
        }
        Some(found)
    });
    // A proven data-only input suppresses reporting fallback. Never erase a
    // compiling peer that supplied ownership for the same file.
    for path in embedded {
        evidence.owners_by_file.entry(path).or_default();
    }
    evidence
}

fn compilation_owners_with(
    stdout: &str,
    packages: &HashMap<Utf8PathBuf, &str>,
    mut sources: impl FnMut(&CargoMessage<'_>) -> Option<HashSet<Utf8PathBuf>>,
) -> CompilationOwnershipEvidence {
    let mut evidence = CompilationOwnershipEvidence::default();
    for line in stdout.lines() {
        let Ok(message) = serde_json::from_str::<CargoMessage<'_>>(line) else {
            continue;
        };
        if message.reason != "compiler-artifact" {
            continue;
        }
        let Some(package) = message.manifest_path.as_deref().and_then(|path| packages.get(Utf8Path::new(path))) else {
            continue;
        };
        if let Some(found) = sources(&message) {
            for path in found {
                evidence.owners_by_file.entry(path).or_default().insert((*package).to_owned());
            }
        } else {
            evidence.packages_with_missing_dep_info.insert((*package).to_owned());
        }
    }
    evidence
}

fn compiled_sources_with<'a>(
    root: &Utf8Path,
    files: impl IntoIterator<Item = &'a Utf8Path>,
    mut read: impl FnMut(&Utf8Path) -> std::io::Result<String>,
) -> Option<HashSet<Utf8PathBuf>> {
    let mut compiled: HashSet<Utf8PathBuf> = HashSet::default();
    let mut read_any = false;
    for dep_file in files {
        let Ok(text) = read(dep_file) else {
            continue;
        };
        read_any = true;

        for line in text.lines() {
            let Some((_artifact, list)) = line.split_once(": ") else {
                continue;
            };

            for path in dependencies(list) {
                let path = Utf8Path::new(&path);
                let relative = path.strip_prefix(root).unwrap_or(path);

                let _added = compiled.insert(Utf8PathBuf::from(normalize_separators(relative.as_str())));
            }
        }
    }

    read_any.then_some(compiled)
}

/// Splits the dependency half of a dep-info line into the paths it names.
///
/// The `.d` file is a makefile fragment, so the separator is unescaped whitespace and a path that
/// contains a space is written with the space escaped: `src/my\ file.rs` is one dependency, not
/// two. Splitting on whitespace alone yields two fragments, neither of which is a path the survey
/// knows about, and the file then looks as though the compiler never read it — which is how every
/// mutant inside it comes to be excused as unbuilt.
///
/// Only whitespace is treated as escapable, rather than "a backslash escapes whatever follows".
/// Both emitters — rustc's `escape_dep_filename` and cargo's — escape the space and nothing else,
/// so a backslash before anything other than whitespace is a Windows path separator and has to
/// survive to reach [`normalize_separators`]. A general makefile unescape would eat those
/// separators and turn `C:\src\lib.rs` into `C:srclib.rs`, trading a rare defect for a universal
/// one on that platform.
pub(crate) fn dependencies(list: &str) -> Vec<String> {
    let mut paths = Vec::new();
    let mut path = String::new();
    let mut characters = list.chars().peekable();

    while let Some(character) = characters.next() {
        match character {
            '\\' if characters.peek().is_some_and(|next| next.is_whitespace()) => {
                path.push(characters.next().expect("peek just observed an escaped whitespace character"));
            }

            character if character.is_whitespace() => {
                if !path.is_empty() {
                    paths.push(core::mem::take(&mut path));
                }
            }

            character => path.push(character),
        }
    }

    if !path.is_empty() {
        paths.push(path);
    }

    paths
}

/// Names the dep-info file for every unit in one build, from cargo's JSON artifact messages.
///
/// Cargo does not list the `.d` file among an artifact's `filenames`, but it does name it after
/// the same 16-hex-digit unit hash, independent of the artifact's optional `lib` prefix.
/// Deriving the name from the hash rather than from the file stem avoids having to reproduce
/// cargo's own rules about which artifact kinds carry a `lib` prefix.
///
/// Uplifted copies such as `debug/libfoo.rlib` are skipped: they carry no hash, so their dep-info
/// is overwritten by whichever run last built that package under any feature set, which is the
/// staleness this is avoiding.
#[cfg_attr(coverage_nightly, coverage(off))]
pub(super) fn dep_files(stdout: &str) -> Vec<Utf8PathBuf> {
    dep_files_with(stdout, |directory| {
        Ok(fs::read_dir(directory)?
            .flatten()
            .filter_map(|entry| Utf8PathBuf::from_path_buf(entry.path()).ok())
            .collect())
    })
}

fn dep_files_with(stdout: &str, mut entries: impl FnMut(&Utf8Path) -> std::io::Result<Vec<Utf8PathBuf>>) -> Vec<Utf8PathBuf> {
    let wanted = artifact_hashes(stdout);
    let mut found = Vec::new();
    for (directory, hashes) in wanted {
        let Ok(entries) = entries(&directory) else {
            continue;
        };
        for path in entries {
            if path.extension() != Some("d") {
                continue;
            }
            let matched = path
                .file_stem()
                .and_then(|stem| stem.rsplit_once('-'))
                .is_some_and(|(_name, hash)| hashes.contains(hash));
            if matched {
                found.push(path);
            }
        }
    }
    found
}

fn artifact_unit(filename: &str) -> Option<(&Utf8Path, &str)> {
    let path = Utf8Path::new(filename);
    let (_, hash) = path.file_stem()?.rsplit_once('-')?;
    // #[gamma::skip(try.propagate_to_unwrap, tag = "equivalent", reason = "A file stem requires a filename, whose parent exists even for a single relative component.")]
    (hash.len() == 16 && hash.bytes().all(|byte| byte.is_ascii_hexdigit())).then_some((path.parent()?, hash))
}

fn artifact_hashes(stdout: &str) -> HashMap<Utf8PathBuf, HashSet<String>> {
    let mut wanted: HashMap<Utf8PathBuf, HashSet<String>> = HashMap::default();

    for line in stdout.lines() {
        let Some(message) = cargo_message(line) else {
            continue;
        };

        // #[gamma::skip(cond.always_false, loop.delete_continue, tag = "equivalent", reason = "Cargo non-artifact messages have no filenames, so the following filename loop is empty.")]
        if message.reason != "compiler-artifact" {
            continue;
        }

        for (directory, hash) in message.filenames.iter().filter_map(|name| artifact_unit(name)) {
            let _added = wanted.entry(directory.to_owned()).or_default().insert(hash.to_owned());
        }
    }

    wanted
}

/// Rewrites `\` to `/` so that a dep-info path compares equal to a discovered one on Windows.
pub(crate) fn normalize_separators(path: &str) -> String {
    path.replace('\\', "/")
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod final_survivor_tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn compilation_ownership_removes_only_embedded_inputs_and_tolerates_missing_directories() {
        let directory = tempfile::tempdir().unwrap();
        let root = Utf8PathBuf::from_path_buf(directory.path().canonicalize().unwrap()).unwrap();
        fs::write(root.join("shared.rs"), "pub fn shared() {}").unwrap();
        fs::write(root.join("standalone.rs"), "pub fn only_data() {}").unwrap();
        let mut messages = Vec::new();
        let mut packages = HashMap::default();
        for (package, hash, source, input) in [
            ("compiled", "aaaaaaaaaaaaaaaa", "#[path=\"shared.rs\"] mod shared;", "shared.rs"),
            (
                "embedded",
                "bbbbbbbbbbbbbbbb",
                "const DATA: &str = include_str!(\"shared.rs\");",
                "shared.rs",
            ),
            (
                "only_data",
                "dddddddddddddddd",
                "const DATA: &str = include_str!(\"standalone.rs\");",
                "standalone.rs",
            ),
        ] {
            let entry = root.join(format!("{package}.rs"));
            fs::write(&entry, source).unwrap();
            let manifest = root.join(format!("{package}/Cargo.toml"));
            packages.insert(manifest.clone(), package);
            fs::write(
                root.join(format!("{package}-{hash}.d")),
                format!(
                    "artifact: {} {}\n",
                    entry.as_str().replace(' ', "\\ "),
                    root.join(input).as_str().replace(' ', "\\ ")
                ),
            )
            .unwrap();
            messages.push(json!({"reason":"compiler-artifact","manifest_path":manifest,
                "target":{"src_path":entry},"filenames":[root.join(format!("lib{package}-{hash}.rmeta"))]}));
        }
        let missing = root.join("missing/Cargo.toml");
        packages.insert(missing.clone(), "missing");
        messages.push(json!({"reason":"compiler-artifact","manifest_path":missing,
            "filenames":[root.join("missing/libmissing-cccccccccccccccc.rmeta")]}));
        let stdout = messages
            .into_iter()
            .map(|message| message.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        let CompilationOwnershipEvidence {
            owners_by_file: owners,
            packages_with_missing_dep_info: unavailable,
        } = compilation_owners(&stdout, &root, &packages);
        assert_eq!(owners[Utf8Path::new("shared.rs")], HashSet::from_iter(["compiled".to_owned()]));
        assert_eq!(owners[Utf8Path::new("embedded.rs")], HashSet::from_iter(["embedded".to_owned()]));
        assert!(owners[Utf8Path::new("standalone.rs")].is_empty());
        assert_eq!(owners.len(), 5);
        assert_eq!(unavailable, HashSet::from_iter(["missing".to_owned()]));
        let compiled_only = super::super::native_test_util::compilation_owners(&stdout, &root, root.join("compiled/Cargo.toml"));
        assert_eq!(compiled_only(), 2);
    }

    #[test]
    fn readable_dep_info_without_paths_does_not_disprove_ownership() {
        let root = Utf8Path::new("workspace");
        let deps = root.join("deps");
        let packages = HashMap::from_iter([(root.join("a/Cargo.toml"), "a"), (root.join("b/Cargo.toml"), "b")]);
        let stdout = [
            json!({"reason":"compiler-artifact","manifest_path":root.join("a/Cargo.toml"),
                "filenames":[deps.join("liba-aaaaaaaaaaaaaaaa.rmeta")]}),
            json!({"reason":"compiler-artifact","manifest_path":root.join("b/Cargo.toml"),
                "filenames":[deps.join("libb-bbbbbbbbbbbbbbbb.rmeta"), deps.join("libb-bbbbbbbbbbbbbbbb.rlib")]}),
        ]
        .map(|message| message.to_string())
        .join("\n");
        for empty in ["", "not a rule\n", "artifact: \n"] {
            let mut b_reads = 0;
            let evidence = compilation_owners_at_with(
                &stdout,
                root,
                &packages,
                |_| Ok(vec![deps.join("a-aaaaaaaaaaaaaaaa.d"), deps.join("b-bbbbbbbbbbbbbbbb.d")]),
                |path| {
                    if path == deps.join("a-aaaaaaaaaaaaaaaa.d") {
                        Ok(empty.to_owned())
                    } else {
                        b_reads += 1;
                        Ok("artifact: a/src/shared.rs\n".to_owned())
                    }
                },
            );
            assert_eq!(b_reads, 1);
            assert_eq!(
                evidence.owners_by_file[Utf8Path::new("a/src/shared.rs")],
                HashSet::from_iter(["b".to_owned()])
            );
            assert_eq!(evidence.packages_with_missing_dep_info, HashSet::from_iter(["a".to_owned()]));
        }
    }

    #[test]
    fn compilation_ownership_indexes_each_artifact_directory_once() {
        let deps = Utf8PathBuf::from("scripted/deps");
        let first = deps.join("a-aaaaaaaaaaaaaaaa.d");
        let second = deps.join("b-bbbbbbbbbbbbbbbb.d");
        let root = Utf8Path::new("workspace");
        let packages = HashMap::from_iter([(root.join("a/Cargo.toml"), "a"), (root.join("b/Cargo.toml"), "b")]);
        let stdout = [
            json!({"reason":"compiler-artifact","manifest_path":root.join("a/Cargo.toml"),
                "filenames":[deps.join("liba-aaaaaaaaaaaaaaaa.rmeta")]}),
            json!({"reason":"compiler-artifact","manifest_path":root.join("b/Cargo.toml"),
                "filenames":[deps.join("libb-bbbbbbbbbbbbbbbb.rmeta")]}),
            json!({"reason":"compiler-artifact","manifest_path":root.join("a/Cargo.toml"),
                "filenames":[deps.join("missing/liba-cccccccccccccccc.rmeta")]}),
            json!({"reason":"compiler-artifact","manifest_path":root.join("b/Cargo.toml"),
                "filenames":[deps.join("missing/libb-dddddddddddddddd.rmeta")]}),
        ]
        .map(|message| message.to_string())
        .join("\n");
        let mut scans = Vec::new();
        let CompilationOwnershipEvidence {
            owners_by_file: owners,
            packages_with_missing_dep_info: unavailable,
        } = compilation_owners_at_with(
            &stdout,
            root,
            &packages,
            |path| {
                scans.push(path.to_owned());
                if path == deps {
                    Ok(vec![first.clone(), second.clone(), deps.join("stale-eeeeeeeeeeeeeeee.d")])
                } else {
                    Err(std::io::ErrorKind::PermissionDenied.into())
                }
            },
            |path| {
                if path == first {
                    Ok("artifact: a/src/lib.rs shared.rs\n".into())
                } else if path == second {
                    Ok("artifact: b/src/lib.rs shared.rs\n".into())
                } else {
                    panic!("only the two current unit hashes can read dependency information: {path}");
                }
            },
        );
        scans.sort();
        assert_eq!(scans, [deps.clone(), deps.join("missing")]);
        assert_eq!(
            owners[Utf8Path::new("shared.rs")],
            HashSet::from_iter(["a".to_owned(), "b".to_owned()])
        );
        assert_eq!(owners.len(), 3);
        assert_eq!(unavailable, HashSet::from_iter(["a".to_owned(), "b".to_owned()]));
    }

    #[test]
    fn compilation_ownership_unions_shared_sources_and_skips_unattributed_or_unreadable_artifacts() {
        let packages = HashMap::from_iter([
            (Utf8PathBuf::from("workspace/a/Cargo.toml"), "a"),
            (Utf8PathBuf::from("workspace/b/Cargo.toml"), "b"),
        ]);
        let stdout = [
            "not json".to_owned(),
            json!({"reason":"build-finished","success":true}).to_string(),
            json!({"reason":"compiler-artifact","manifest_path":"workspace/external/Cargo.toml"}).to_string(),
            json!({"reason":"compiler-message","manifest_path":"workspace/a/Cargo.toml"}).to_string(),
            json!({"reason":"compiler-artifact","manifest_path":"workspace/a/Cargo.toml","target":{"name":"a"}}).to_string(),
            json!({"reason":"compiler-artifact","manifest_path":"workspace/b/Cargo.toml","target":{"name":"b"}}).to_string(),
            json!({"reason":"compiler-artifact","manifest_path":"workspace/b/Cargo.toml","target":{"name":"unreadable"}}).to_string(),
        ]
        .join("\n");
        let mut read = Vec::new();
        let CompilationOwnershipEvidence {
            owners_by_file: owners,
            packages_with_missing_dep_info: unavailable,
        } = compilation_owners_with(&stdout, &packages, |message| {
            let name = message.target.as_ref().unwrap().name.to_string();
            read.push(name.clone());
            match name.as_str() {
                "a" => Some(HashSet::from_iter(["a/src/lib.rs".into(), "a/src/shared.rs".into()])),
                "b" => Some(HashSet::from_iter(["b/src/lib.rs".into(), "a/src/shared.rs".into()])),
                "unreadable" => None,
                _ => panic!("only attributable artifacts can read dependency information"),
            }
        });
        assert_eq!(read, ["a", "b", "unreadable"]);
        assert_eq!(unavailable, HashSet::from_iter(["b".to_owned()]));
        assert_eq!(
            owners,
            HashMap::from_iter([
                (Utf8PathBuf::from("a/src/lib.rs"), HashSet::from_iter(["a".to_owned()])),
                (Utf8PathBuf::from("b/src/lib.rs"), HashSet::from_iter(["b".to_owned()])),
                (
                    Utf8PathBuf::from("a/src/shared.rs"),
                    HashSet::from_iter(["a".to_owned(), "b".to_owned()])
                ),
            ])
        );
    }

    #[test]
    fn unavailable_compilation_ownership_is_distinct_from_proven_data_only_inputs() {
        let root = Utf8Path::new("workspace");
        let packages = ["a", "b", "data"]
            .into_iter()
            .map(|package| (root.join(package).join("Cargo.toml"), package))
            .collect();
        let stdout = ["a", "b", "data"]
            .into_iter()
            .map(|package| {
                json!({"reason":"compiler-artifact","manifest_path":root.join(package).join("Cargo.toml"),
                    "target":{"name":package}})
                .to_string()
            })
            .collect::<Vec<_>>()
            .join("\n");
        let CompilationOwnershipEvidence {
            owners_by_file: owners,
            packages_with_missing_dep_info: unavailable,
        } = compilation_owners_with(&stdout, &packages, |message| match message.target.as_ref().unwrap().name.as_ref() {
            "a" => None,
            "b" => Some(HashSet::from_iter(["a/src/shared.rs".into()])),
            "data" => Some(HashSet::default()),
            _ => panic!("the fixture contains only its three compiler artifacts"),
        });
        assert_eq!(
            owners,
            HashMap::from_iter([(Utf8PathBuf::from("a/src/shared.rs"), HashSet::from_iter(["b".to_owned()]))])
        );
        assert_eq!(unavailable, HashSet::from_iter(["a".to_owned()]));
    }

    #[test]
    fn nov21_dep_info_selection_skips_nonartifacts_and_continues_after_an_uplifted_filename() {
        let stdout = [
            json!({"reason":"compiler-message","message":{"level":"warning","message":"a compiler warning"}}).to_string(),
            json!({"reason":"compiler-artifact","filenames":[
                "target/libsubject-short.rlib",
                "target/libsubject-bbbbbbbbbbbbbbbb.rmeta"
            ]})
            .to_string(),
        ]
        .join("\n");
        let mut scanned = Vec::new();
        let found = dep_files_with(&stdout, |directory| {
            scanned.push(directory.to_owned());
            Ok(vec![
                "target/ignored-aaaaaaaaaaaaaaaa.d".into(),
                "target/subject-bbbbbbbbbbbbbbbb.d".into(),
            ])
        });
        assert_eq!(scanned, [Utf8PathBuf::from("target")]);
        assert_eq!(found, [Utf8PathBuf::from("target/subject-bbbbbbbbbbbbbbbb.d")]);
    }

    #[test]
    fn uplifted_hyphenated_names_and_non_metadata_suffixes_are_not_unit_hashes() {
        for stem in [
            "cargo-gamma",
            "subject-abcdef",
            "subject-0123456789abcdeg",
            "subject-0123456789abcdef0",
        ] {
            let stream = json!({"reason":"compiler-artifact","filenames":[format!("target/debug/{stem}")]}).to_string();
            let found = dep_files_with(&stream, |_| panic!("an uplifted or invalid artifact must not scan stale dep-info"));
            assert!(found.is_empty(), "{stem}");
        }
        let stream = json!({"reason":"compiler-artifact","filenames":["target/debug/deps/libsubject-0123456789abcdef.rlib"]}).to_string();
        assert_eq!(
            dep_files_with(&stream, |_| Ok(vec![
                "target/debug/deps/subject-0123456789abcdef.d".into(),
                "target/debug/deps/subject-0123456789abcdeg.d".into(),
                "target/debug/deps/cargo-gamma.d".into(),
            ])),
            [Utf8PathBuf::from("target/debug/deps/subject-0123456789abcdef.d")]
        );
    }

    #[test]
    fn recovered_dep_info_walks_continue_after_the_first_read_or_directory_error() {
        let root = Utf8Path::new("workspace");
        let mut reads = Vec::new();
        let compiled = compiled_sources_with(root, [Utf8Path::new("first.d"), Utf8Path::new("second.d")], |path| {
            reads.push(path.to_owned());
            if path == Utf8Path::new("first.d") {
                Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied, "first read"))
            } else {
                Ok("artifact: src/kept.rs\n".to_owned())
            }
        });
        assert_eq!(reads, [Utf8PathBuf::from("first.d"), Utf8PathBuf::from("second.d")]);
        assert_eq!(compiled, Some(HashSet::from_iter([Utf8PathBuf::from("src/kept.rs")])));

        let stream = json!({
            "reason":"compiler-artifact",
            "filenames":["first/libsubject-0123456789abcdef.rlib","second/libsubject-0123456789abcdef.rlib"]
        })
        .to_string();
        let mut calls = 0;
        let mut accepted = None;
        let found = dep_files_with(&stream, |directory| {
            calls += 1;
            if calls == 1 {
                Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied, "first directory"))
            } else {
                let path = directory.join("subject-0123456789abcdef.d");
                accepted = Some(path.clone());
                Ok(vec![path])
            }
        });
        assert_eq!(calls, 2);
        assert_eq!(found, vec![accepted.unwrap()]);
    }

    #[test]
    fn dep_info_rejections_do_not_discard_the_later_valid_message_or_filename() {
        let root = Utf8Path::new("target/deps");
        let dependency = root.join("subject-0123456789abcdef.d");
        let artifact = root.join("libsubject-0123456789abcdef.rmeta");
        let stdout = [
            json!({"reason":"compiler-message"}),
            json!({
                "reason":"compiler-artifact",
                "filenames":["", "unhashed.rmeta", artifact]
            }),
        ]
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("\n");
        let mut scanned = Vec::new();
        assert_eq!(
            dep_files_with(&stdout, |directory| {
                scanned.push(directory.to_owned());
                match directory.as_str() {
                    "target/deps" => Ok(vec![
                        root.join("subject-0123456789abcdef.rmeta"),
                        root.join("subject-other.d"),
                        dependency.clone(),
                    ]),
                    _ => panic!("unexpected dep-info directory: {directory}"),
                }
            }),
            [dependency]
        );
        assert_eq!(scanned, [root.to_owned()]);
    }

    #[test]
    fn evidence_preserves_artifact_counts_and_sorted_unique_target_labels() {
        let lines = [
            json!({"reason":"compiler-artifact", "fresh":true}),
            json!({"reason":"compiler-artifact", "fresh":false}),
            json!({"reason":"compiler-message", "message":{"level":"error"}}),
            json!({"reason":"compiler-artifact", "target":{"name":"z", "kind":["bin"]}}),
            json!({"reason":"compiler-artifact", "target":{"name":"a", "kind":[]}, "profile":{"test":true}}),
            json!({"reason":"compiler-artifact", "target":{"name":"z", "kind":["bin"]}}),
            json!({"reason":"compiler-message", "target":{"name":"z", "kind":["bin"]}, "message":{"level":"warning"}}),
            json!({"reason":"compiler-message", "target":{"name":"b", "kind":["example","bin"]}, "message":{"level":"error"}}),
            json!({"reason":"compiler-message", "target":{"name":"a", "kind":["proc-macro"]}, "message":{"level":"error"}}),
            json!({"reason":"compiler-message", "target":{"name":"z", "kind":["lib"]}, "message":{"level":"error"}}),
            json!({"reason":"compiler-message", "target":{"name":"empty", "kind":[]}, "message":{"level":"error"}}),
        ];
        let stdout = format!(
            "not cargo JSON\n{}",
            lines.iter().map(ToString::to_string).collect::<Vec<_>>().join("\n")
        );
        let mut expected = BuildEvidence {
            fresh: 1,
            rebuilt: 4,
            rebuilt_targets: vec!["a (test)".into(), "z (bin)".into()],
            failed_targets: vec![
                "a (proc-macro)".into(),
                "b (example)".into(),
                "empty (target)".into(),
                "z (lib)".into(),
            ],
        };
        assert_eq!(build_evidence(&stdout, false), expected);
        expected.failed_targets = vec![
            "a (proc-macro)".into(),
            "a (test)".into(),
            "b (example)".into(),
            "empty (target)".into(),
            "z (lib)".into(),
            "z (test)".into(),
        ];
        assert_eq!(build_evidence(&stdout, true), expected);
    }

    #[test]
    fn dep_info_skips_unrelated_lines_artifacts_and_directories_without_losing_later_sources() {
        let root = Utf8Path::new("/checkout with spaces");
        let deps = root.join("deps");
        let artifact = |filenames: Vec<String>| json!({"reason":"compiler-artifact","filenames":filenames}).to_string();
        let stdout = [
            "not-json".to_owned(),
            json!({"reason":"compiler-message","filenames":[deps.join("old-999.rlib")]}).to_string(),
            artifact(vec![deps.join("without_hash.rlib").into_string()]),
            artifact(vec![root.join("absent/subject-0123456789abcdef.rlib").into_string()]),
            artifact(vec![deps.join("libsubject-0123456789abcdef.rlib").into_string()]),
        ]
        .join("\n");
        assert_eq!(
            compiled_sources_with(
                root,
                dep_files_with(&stdout, |directory| {
                    if directory == deps {
                        Ok(vec![deps.join("subject-0123456789abcdef.d"), deps.join("old-999.d")])
                    } else {
                        assert_eq!(directory, root.join("absent"));
                        Err(std::io::Error::new(std::io::ErrorKind::NotFound, "scripted missing directory"))
                    }
                })
                .iter()
                .map(Utf8PathBuf::as_path),
                |path| {
                    assert_eq!(path, deps.join("subject-0123456789abcdef.d"));
                    Ok(format!(
                        "invalid dep-info line\noutput: {} src/second.rs\n",
                        root.join("src/first.rs").as_str().replace(' ', "\\ ")
                    ))
                },
            ),
            Some(HashSet::from_iter([
                Utf8PathBuf::from("src/first.rs"),
                Utf8PathBuf::from("src/second.rs")
            ]))
        );
    }
}
