// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use core::slice::from_ref;
use std::collections::BTreeMap;
use std::{fs, io};

use camino::{Utf8Path, Utf8PathBuf};
use cargo_spellotron_engine::Language;
use tempfile::TempDir;

use super::collect::{collect, walk_entries};
use super::filter::Filter;
use super::overrides::language_for;
use crate::Error;
use crate::config::Config;
use crate::host::BufferHost;

fn filter(config: &Config) -> Filter {
    Filter::new(config).expect("the globs compile")
}

/// The files found under `root`, with `root` as the base the globs are matched against.
fn walked(root: &Utf8Path, config: &Config) -> Vec<Utf8PathBuf> {
    collect(&mut BufferHost::new(), from_ref(&root.to_owned()), root, config, &filter(config))
        .expect("walks")
        .files
}

/// A small tree with a mixture of files that should and should not be checked.
fn tree() -> (TempDir, Utf8PathBuf) {
    let guard = TempDir::new().expect("a temporary directory");
    let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("a UTF-8 path");

    fs::create_dir_all(root.join("src")).expect("created");
    fs::create_dir_all(root.join("target")).expect("created");
    fs::write(root.join("src").join("lib.rs"), "").expect("written");
    fs::write(root.join("src").join("main.rs"), "").expect("written");
    fs::write(root.join("README.md"), "").expect("written");
    fs::write(root.join("logo.png"), "").expect("written");
    fs::write(root.join("target").join("built.rs"), "").expect("written");

    (guard, root)
}

/// The collected paths, made relative to the root so that assertions can name them.
fn names(root: &Utf8Path, paths: &[Utf8PathBuf]) -> Vec<String> {
    paths
        .iter()
        .map(|path| path.strip_prefix(root).unwrap_or(path).as_str().replace('\\', "/"))
        .collect()
}

#[test]
fn files_in_languages_the_tool_knows_are_collected() {
    let (_guard, root) = tree();
    let config = Config::default();

    let found = walked(&root, &config);

    let found = names(&root, &found);
    assert!(found.contains(&String::from("src/lib.rs")), "{found:?}");
    assert!(found.contains(&String::from("README.md")), "{found:?}");
}

#[test]
fn files_in_languages_the_tool_does_not_know_are_left_alone() {
    let (_guard, root) = tree();
    let config = Config::default();

    let found = walked(&root, &config);

    assert!(!names(&root, &found).contains(&String::from("logo.png")));
}

#[test]
fn a_directory_named_like_a_checked_file_is_not_collected() {
    let root = Utf8PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/services/walk");

    let found = walked(&root, &Config::default());

    assert_eq!(names(&root, &found), ["nested.md/note.md"]);
}

#[test]
fn a_glob_too_large_to_compile_is_reported_against_the_setting_it_came_from() {
    // Every `?` becomes a state in the matcher, and the glob library refuses to build one past
    // a fixed size. A user who wrote it has to be told which setting to look at, since the
    // alternative is a run that fails with a message about an NFA.
    let config = Config {
        exclude: vec![format!("{}*", "?".repeat(200_000))],
        ..Config::default()
    };

    let error = Filter::new(&config).expect_err("the glob set cannot be built");

    assert!(matches!(&error, Error::Setting { key, .. } if key == "files.exclude"), "{error}");
}

/// A file name that is not valid Unicode on this platform.
fn not_text(name: &str) -> std::ffi::OsString {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt as _;
        let mut bytes = name.as_bytes().to_vec();
        bytes.insert(3, 0xff);
        std::ffi::OsString::from_vec(bytes)
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStringExt as _;
        let mut wide: Vec<u16> = name.encode_utf16().collect();
        wide.insert(3, 0xd800);
        std::ffi::OsString::from_wide(&wide)
    }
}

#[test]
fn a_file_whose_name_is_not_text_is_skipped_with_a_warning_rather_than_ending_the_walk() {
    // Every message the tool prints is text, so a path that is not is a path it could not
    // report on. Losing the rest of the repository over one such file would not be a trade
    // anybody would make, and neither would losing the file without a word.
    let (_guard, root) = tree();
    fs::write(root.as_std_path().join(not_text("notvalid.rs")), "").expect("written");
    let config = Config::default();
    let mut host = BufferHost::new();

    let found = names(
        &root,
        &collect(&mut host, from_ref(&root), &root, &config, &filter(&config))
            .expect("walks")
            .files,
    );

    assert!(found.contains(&String::from("src/lib.rs")), "{found:?}");
    assert!(!found.iter().any(|path| path.contains("valid.rs")), "{found:?}");
    let errors = host.errors();
    assert!(errors.contains("valid.rs: its name is not valid UTF-8"), "{errors}");
}

#[test]
fn an_ignore_file_line_that_does_not_parse_is_reported_and_the_rest_still_apply() {
    let (_guard, root) = tree();
    fs::write(root.join("src").join(".gitignore"), "[z-a]\nmain.rs\n").expect("written");
    let config = Config::default();
    let mut host = BufferHost::new();

    let found = names(
        &root,
        &collect(&mut host, from_ref(&root), &root, &config, &filter(&config))
            .expect("walks")
            .files,
    );

    assert!(found.contains(&String::from("src/lib.rs")), "{found:?}");
    assert!(!found.contains(&String::from("src/main.rs")), "{found:?}");
    let errors = host.errors();
    assert!(errors.contains("some ignore rules under") && errors.contains("src"), "{errors}");
}

#[test]
fn a_directory_excluded_as_a_whole_is_not_read() {
    // A directory the walk reads has its ignore file parsed, so a broken one deep inside shows
    // whether the walk went there.
    let (_guard, root) = tree();
    fs::create_dir_all(root.join("vendor").join("deep")).expect("created");
    fs::write(root.join("vendor").join("deep").join(".gitignore"), "[z-a]\n").expect("written");
    fs::write(root.join("vendor").join("deep").join("lib.rs"), "").expect("written");

    let mut walked = BufferHost::new();
    let config = Config::default();
    let all = names(
        &root,
        &collect(&mut walked, from_ref(&root), &root, &config, &filter(&config))
            .expect("walks")
            .files,
    );
    assert!(all.contains(&String::from("vendor/deep/lib.rs")), "{all:?}");
    assert!(walked.errors().contains("deep"), "{}", walked.errors());

    let mut pruned = BufferHost::new();
    let config = Config {
        exclude: vec![String::from("vendor/**")],
        ..Config::default()
    };
    let found = names(
        &root,
        &collect(&mut pruned, from_ref(&root), &root, &config, &filter(&config))
            .expect("walks")
            .files,
    );
    let mut expected: Vec<String> = all.into_iter().filter(|path| !path.starts_with("vendor/")).collect();
    expected.sort_unstable();
    assert_eq!(found, expected);
    assert_eq!(pruned.errors(), "", "the excluded directory was read");
}

#[test]
fn only_a_directory_nothing_below_which_is_admitted_is_pruned() {
    let config = Config {
        include: vec![String::from("**/*.rs")],
        exclude: vec![
            String::from("vendor/**"),
            String::from("**/build/**"),
            String::from("{gen,out}/**"),
            String::from("*.d/**"),
            String::from("docs/*.md"),
            String::from("/**"),
        ],
        ..Config::default()
    };
    let filter = filter(&config);

    for directory in ["vendor", "build", "a/b/build", "gen", "out", "x.d", "a/x.d"] {
        assert!(filter.prunes(Utf8Path::new(directory)), "{directory}");
        assert!(!filter.admits(&Utf8Path::new(directory).join("deeper/lib.rs")), "{directory}");
    }
    for directory in ["vendored", "src", "src/vendor", "docs", "builder", "general", "x.dd"] {
        assert!(!filter.prunes(Utf8Path::new(directory)), "{directory}");
        assert!(filter.admits(&Utf8Path::new(directory).join("lib.rs")), "{directory}");
    }
}
#[test]
fn gitignored_files_are_skipped() {
    let (_guard, root) = tree();
    fs::write(root.join(".gitignore"), "target/\n").expect("written");
    let config = Config::default();

    let found = walked(&root, &config);

    assert!(!names(&root, &found).contains(&String::from("target/built.rs")));
}

#[test]
fn gitignored_files_are_checked_when_asked_for() {
    let (_guard, root) = tree();
    fs::write(root.join(".gitignore"), "target/\n").expect("written");
    let config = Config {
        respect_gitignore: false,
        ..Config::default()
    };

    let found = walked(&root, &config);

    assert!(names(&root, &found).contains(&String::from("target/built.rs")));
}

#[test]
fn hidden_directories_are_skipped_unless_asked_for() {
    let (_guard, root) = tree();
    fs::create_dir_all(root.join(".hidden")).expect("created");
    fs::write(root.join(".hidden").join("notes.md"), "").expect("written");

    let config = Config::default();
    let found = walked(&root, &config);
    assert!(!names(&root, &found).contains(&String::from(".hidden/notes.md")));

    let config = Config {
        visit_hidden: true,
        ..Config::default()
    };
    let found = walked(&root, &config);
    assert!(names(&root, &found).contains(&String::from(".hidden/notes.md")));
}

#[test]
fn an_include_glob_narrows_the_walk_to_what_it_matches() {
    let (_guard, root) = tree();
    let config = Config {
        include: vec![String::from("**/*.md")],
        ..Config::default()
    };

    let found = walked(&root, &config);

    assert_eq!(names(&root, &found), vec![String::from("README.md")]);
}

#[test]
fn an_exclude_glob_is_matched_against_the_project_relative_path() {
    // The regression this guards: globs were matched against the root-prefixed path the walker
    // yields, so `target/**` could not match `/tmp/xyz/target/built.rs` and every exclude
    // without a leading `**/` silently withdrew nothing. `.gitignore` is turned off here
    // because in a real project it also names `target`, which is what hid the defect.
    let (_guard, root) = tree();
    let config = Config {
        exclude: vec![String::from("target/**")],
        respect_gitignore: false,
        ..Config::default()
    };

    let found = names(&root, &walked(&root, &config));

    assert!(!found.contains(&String::from("target/built.rs")), "{found:?}");
    assert!(found.contains(&String::from("src/lib.rs")), "{found:?}");
}

#[test]
fn an_include_glob_is_matched_against_the_project_relative_path() {
    let (_guard, root) = tree();
    let config = Config {
        include: vec![String::from("src/**")],
        ..Config::default()
    };

    let found = names(&root, &walked(&root, &config));

    assert!(found.contains(&String::from("src/lib.rs")), "{found:?}");
    assert!(!found.contains(&String::from("README.md")), "{found:?}");
}

#[test]
fn an_exclude_glob_wins_over_an_include_glob() {
    let (_guard, root) = tree();
    let config = Config {
        include: vec![String::from("**/*.rs")],
        exclude: vec![String::from("**/main.rs")],
        ..Config::default()
    };

    let found = walked(&root, &config);

    let found = names(&root, &found);
    assert!(found.contains(&String::from("src/lib.rs")), "{found:?}");
    assert!(!found.contains(&String::from("src/main.rs")), "{found:?}");
}

#[test]
fn a_file_named_on_the_command_line_is_checked_even_if_the_globs_would_exclude_it() {
    // Naming a file is an instruction, not a suggestion. Refusing it silently, because of a
    // setting written months earlier for a different purpose, is the kind of behavior that
    // makes people stop trusting a tool.
    let (_guard, root) = tree();
    let config = Config {
        exclude: vec![String::from("**/*.rs")],
        ..Config::default()
    };
    let path = root.join("src").join("lib.rs");

    let found = collect(&mut BufferHost::new(), from_ref(&path), &root, &config, &filter(&config))
        .expect("walks")
        .files;

    assert_eq!(found, vec![path]);
}

#[test]
fn results_are_sorted_so_that_two_runs_agree() {
    let (_guard, root) = tree();
    let config = Config::default();

    let found = collect(&mut BufferHost::new(), from_ref(&root), &root, &config, &filter(&config))
        .expect("walks")
        .files;

    let mut sorted = found.clone();
    sorted.sort_unstable();
    assert_eq!(found, sorted);
}

#[test]
fn the_same_file_reached_twice_is_reported_once() {
    let (_guard, root) = tree();
    let config = Config::default();
    let path = root.join("README.md");

    let found = collect(
        &mut BufferHost::new(),
        &[path.clone(), path.clone()],
        &root,
        &config,
        &filter(&config),
    )
    .expect("walks")
    .files;

    assert_eq!(found, vec![path]);
}

#[test]
fn a_malformed_glob_names_the_setting_and_the_pattern() {
    let config = Config {
        include: vec![String::from("src/**/[")],
        ..Config::default()
    };

    let error = Filter::new(&config).expect_err("an unclosed class is not a glob");

    assert_error_kind(&error, true);

    let message = error.to_string();
    assert!(message.contains("files.include"), "{message}");
    assert!(message.contains("src/**/["), "{message}");
}

#[test]
#[cfg_attr(coverage_nightly, coverage(off))]
fn language_names_are_matched_case_insensitively_and_unknown_names_are_rejected() {
    let mut settings = BTreeMap::new();
    let _previous = settings.insert(String::from("**/*.rs"), String::from("RuSt"));
    let _previous = settings.insert(String::from("**/*.unknown"), String::from("not-a-language"));
    let overrides = super::Overrides::new(&settings);

    assert_eq!(overrides.of(Utf8Path::new("src/lib.rs")), Some(Language::Rust));
    assert_eq!(overrides.of(Utf8Path::new("src/lib.unknown")), None);
}

#[test]
fn a_missing_root_is_reported_rather_than_ignored() {
    let (_guard, root) = tree();
    let config = Config::default();

    let error = collect(&mut BufferHost::new(), &[root.join("absent")], &root, &config, &filter(&config)).expect_err("no such directory");

    assert_error_kind(&error, false);
}

#[cfg_attr(coverage_nightly, coverage(off))]
fn assert_error_kind(error: &Error, setting: bool) {
    assert_eq!(matches!(error, Error::Setting { .. }), setting);
    assert_eq!(matches!(error, Error::Io { .. }), !setting);
}

#[test]
fn an_unreadable_directory_costs_that_directory_and_not_the_run() {
    let (_guard, root) = tree();
    let closed = root.join("closed");
    let config = Config::default();
    let mut host = BufferHost::new();
    let mut found = Vec::new();
    let denied = ignore::Error::WithPath {
        path: closed.as_std_path().to_path_buf(),
        err: Box::new(ignore::Error::Io(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "injected directory denial",
        ))),
    };

    let skipped = walk_entries(&mut host, &root, &root, &filter(&config), &mut found, [Err(denied)]);

    assert_eq!(found.len(), 0);
    assert_eq!(skipped, 1, "a skipped directory must reach the run's final status");
    let collected = super::collect::Collected {
        files: found.clone(),
        skipped,
    };
    assert_eq!(
        collected.incompleteness().as_deref(),
        Some("1 entry under the selected paths could not be read")
    );
    let errors = host.errors();
    assert!(errors.contains("closed"), "the skipped directory is not named: {errors}");
    assert!(
        errors.contains("injected directory denial"),
        "the I/O error is misclassified: {errors}"
    );
}

fn overriding(pattern: &str, language: &str) -> Config {
    Config {
        syntax: BTreeMap::from([(String::from(pattern), String::from(language))]),
        ..Config::default()
    }
}

#[test]
fn a_file_whose_extension_says_nothing_is_checked_when_an_override_names_its_language() {
    let config = overriding("**/*.inc", "C");

    assert_eq!(language_for(&config, Utf8Path::new("src/thing.inc")), Some(Language::C));
    assert!(filter(&config).admits(Utf8Path::new("src/thing.inc")));
}

#[test]
fn an_override_corrects_a_language_the_extension_table_got_wrong() {
    let config = overriding("**/generated.rs", "text");

    assert_eq!(language_for(&config, Utf8Path::new("src/generated.rs")), Some(Language::PlainText));
}

#[test]
fn a_language_name_is_matched_without_regard_to_case() {
    let config = overriding("**/*.inc", "c");

    assert_eq!(language_for(&config, Utf8Path::new("thing.inc")), Some(Language::C));
}

#[test]
fn an_override_naming_a_language_the_tool_does_not_know_is_left_out() {
    // The languages list grows between releases, and a configuration written for a newer one
    // should still check everything else rather than failing the run.
    let config = overriding("**/*.inc", "Sanskrit");

    assert_eq!(language_for(&config, Utf8Path::new("thing.inc")), None);
    assert!(!filter(&config).admits(Utf8Path::new("thing.inc")));
}

#[test]
fn an_override_written_as_a_glob_nobody_can_compile_is_left_out() {
    let config = overriding("**/[", "C");

    assert_eq!(language_for(&config, Utf8Path::new("thing.inc")), None);
}

#[test]
fn a_file_the_overrides_say_nothing_about_keeps_the_language_its_extension_names() {
    let config = overriding("**/*.inc", "C");

    assert_eq!(language_for(&config, Utf8Path::new("src/main.rs")), Some(Language::Rust));
    assert_eq!(language_for(&config, Utf8Path::new("notes.unknown")), None);
}
