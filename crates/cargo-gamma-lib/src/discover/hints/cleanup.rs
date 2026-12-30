// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Remove hints only when current sources prove they are obsolete. Retain
//! uncertain identities and read only regular files inside the workspace.

use core::error::Error as _;
use std::fs::{self, File};
use std::io::{Error as IoError, ErrorKind, Result as IoResult};

use camino::{Utf8Component, Utf8Path, Utf8PathBuf};
use syn::visit::{Visit, visit_expr_call, visit_expr_path, visit_expr_struct, visit_item, visit_type_path};
use syn::{Attribute, Expr, ExprCall, ExprPath, ExprStruct, Fields, Ident, Item, Meta, TraitBound, TypePath, UseGlob, UseName, UseRename};

use crate::cfg::CfgSet;
use crate::discover::{Hints, SiteIdentity, input};
use crate::error::Error;
use crate::ops::Selection;
use crate::ops::collect::{collect_identities, into_mutants};
use crate::parse::SourceFile;
use crate::paths::require_within;
use crate::{HashMap, HashSet, Result};

impl Hints {
    /// Returns the retained hints and the number of distinct files kept on uncertain evidence.
    pub(crate) fn cleaned(&self, root: &Utf8Path, policies: &[Vec<String>]) -> Result<(Self, usize)> {
        self.cleaned_with(root, policies, require_within, |path| {
            read_regular_source(path, |source| File::open(source).and_then(input::text))
        })
    }

    pub(super) fn cleaned_with(
        &self,
        root: &Utf8Path,
        policies: &[Vec<String>],
        mut resolve: impl FnMut(&Utf8Path, &Utf8Path, &str) -> Result<Utf8PathBuf>,
        mut read_source: impl FnMut(&Utf8Path) -> IoResult<Option<String>>,
    ) -> Result<(Self, usize)> {
        let mut files = HashSet::default();
        let mut ids = HashMap::default();
        let mut items = HashSet::default();
        let mut sites = HashSet::default();
        let mut uncertain = HashSet::default();
        let mut selection = Selection::parse("all").expect("all is a built-in mutator preset");
        // Stated values suppress only the sibling function replacements.
        let mut fallback = Selection::parse("fn_value,!fn_value.stated").expect("fn_value and fn_value.stated are built-in selectors");
        let mut policies = policies.iter();
        if let Some(errors) = policies.next() {
            selection.set_errors(errors.clone());
            // #[gamma::skip(stmt.delete_call, tag = "equivalent", reason = "The all scan already emits configured Err payloads, even on stated functions. Only guessed values are suppressed by a stated value; Err indices still start at the full value count. Repeating those identities in the fallback adds nothing to the sets.")]
            fallback.set_errors(errors.clone());
        }
        // The position of an error in its configured list contributes to the mutant ID.
        // Collect each additional list separately, without rerunning unrelated mutators.
        let mut selections = vec![selection];
        for errors in policies {
            // #[gamma::skip(literal.str_to_empty, tag = "equivalent", reason = "set_errors enables fn_value.err_with for every nonempty list. Its candidates are explicit, not optimistic, and an empty list emits no candidates with either selector.")]
            let mut additional = Selection::parse("fn_value.err_with").expect("fn_value.err_with is a built-in mutator");
            additional.set_errors(errors.clone());
            selections.push(additional);
        }
        let paths: HashSet<_> = self
            .mutants
            .iter()
            .map(|hint| &hint.file)
            .chain(self.generalized.items.iter().map(|hint| &hint.file))
            .chain(self.generalized.binaries.iter().map(|hint| &hint.file))
            .chain(self.generalized.reach.iter().map(|hint| &hint.site.file))
            .collect();
        for path in paths {
            if path.as_str().is_empty() || path.components().any(|part| !matches!(part, Utf8Component::Normal(_))) {
                uncertain.insert(path.clone());
                files.insert(path.clone());
                continue;
            }
            let Some(resolved) = resolve_source(&root.join(path), root, &mut resolve)? else {
                continue;
            };
            let text = match read_source(&resolved) {
                Ok(Some(text)) => text,
                Ok(None) => return Err(SourceTooLarge::new(path.clone()).into()),
                Err(cause) if matches!(cause.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => continue,
                Err(cause) => return Err(SourceReadFailed::caused_by(path.clone(), cause).into()),
            };
            files.insert(path.clone());
            let Ok(source) = SourceFile::parse(path.clone(), text) else {
                uncertain.insert(path.clone());
                continue;
            };
            let mut retention = HintRetentionCheck::default();
            retention.visit_file(source.ast());
            if retention.uncertain || !retention.imports.is_disjoint(&retention.values) {
                uncertain.insert(path.clone());
                // #[gamma::skip(loop.delete_continue, tag = "equivalent", reason = "Uncertain files retain every exact hint and every referenced item/site below. Collecting their candidates cannot change cleanup results.")]
                continue;
            }
            let mut file_ids = HashSet::default();
            for selection in selections.iter().chain(retention.has_stated.then_some(&fallback)) {
                let candidates = collect_identities(&source, selection);
                // #[gamma::skip(literal.str_to_xyzzy, tag = "equivalent", reason = "Cleanup consumes only mutant IDs, item paths and site identities. None includes the package name assigned by into_mutants.")]
                for mutant in into_mutants(&source, "", candidates) {
                    // #[gamma::skip(cond.always_true, tag = "performance-only", reason = "Only filtering existing item hints consults items. With no such hints, collecting item paths just allocates unused keys.")]
                    if !self.generalized.items.is_empty() {
                        items.insert((path.clone(), mutant.item_path.to_string()));
                    }
                    // #[gamma::skip(cond.always_true, tag = "performance-only", reason = "Only filtering existing reach clusters consults sites. With no clusters, constructing site identities adds unused work.")]
                    if !self.generalized.reach.is_empty() {
                        sites.insert(SiteIdentity::from_mutant(&mutant));
                    }
                    file_ids.insert(mutant.id);
                }
            }
            ids.insert(path, file_ids);
        }
        for hint in &self.generalized.items {
            if uncertain.contains(&hint.file) {
                items.insert((hint.file.clone(), hint.item.clone()));
            }
        }
        for hint in &self.generalized.reach {
            if uncertain.contains(&hint.site.file) {
                sites.insert(hint.site.clone());
            }
        }
        let cleaned = Self {
            version: self.version,
            tool: self.tool.clone(),
            context: self.context.clone(),
            mutants: self
                .mutants
                .iter()
                .filter(|hint| uncertain.contains(&hint.file) || ids.get(&hint.file).is_some_and(|live| live.contains(&hint.id)))
                .cloned()
                .collect(),
            generalized: Self::generalized_for_identities(&self.generalized, &files, &items, &sites),
        };
        Ok((cleaned, uncertain.len()))
    }
}

fn resolve_source(
    path: &Utf8Path,
    root: &Utf8Path,
    resolve: &mut impl FnMut(&Utf8Path, &Utf8Path, &str) -> Result<Utf8PathBuf>,
) -> Result<Option<Utf8PathBuf>> {
    const PURPOSE: &str = "a hints source file";
    let not_directory = |error: &Error| {
        error
            .source()
            .and_then(|source| source.downcast_ref::<IoError>())
            .is_some_and(|cause| cause.kind() == ErrorKind::NotADirectory)
    };
    let failure = match resolve(path, root, PURPOSE) {
        Ok(resolved) => return Ok(Some(resolved)),
        Err(error) if not_directory(&error) => error,
        Err(error) => return Err(error),
    };
    // A former parent may now be a file. Prove that the blocking component itself is inside
    // the workspace before treating the source as absent, even if a symlink led to it.
    for parent in path.ancestors().skip(1).take_while(|parent| *parent != root) {
        match resolve(parent, root, PURPOSE) {
            Ok(resolved) if !fs::metadata(&resolved)?.is_dir() => return Ok(None),
            Ok(_) => break,
            Err(error) if not_directory(&error) => {}
            Err(error) => return Err(error),
        }
    }
    Err(failure)
}

fn read_regular_source(path: &Utf8Path, read: impl FnOnce(&Utf8Path) -> IoResult<Option<String>>) -> IoResult<Option<String>> {
    if !fs::metadata(path)?.is_file() {
        // #[gamma::skip(literal.str_to_empty, literal.str_to_xyzzy, tag = "non-contract", reason = "The reader must refuse non-files before opening them. The InvalidInput kind and the enclosing diagnostic's source path are unchanged; the inner I/O error has no prescribed wording.")]
        return Err(IoError::new(ErrorKind::InvalidInput, "expected a regular source file"));
    }
    read(path)
}

#[ohno::error]
struct SourceTooLarge {
    path: Utf8PathBuf,
}

impl From<SourceTooLarge> for Error {
    fn from(cause: SourceTooLarge) -> Self {
        Self::from_diagnostic(
            format!("`{}` exceeds the source size limit while cleaning hints", cause.path),
            cause,
        )
    }
}

#[ohno::error]
struct SourceReadFailed {
    path: Utf8PathBuf,
}

impl From<SourceReadFailed> for Error {
    fn from(cause: SourceReadFailed) -> Self {
        Self::from_diagnostic(format!("could not read `{}` while cleaning hints", cause.path), cause)
    }
}

/// Retain hints when a file-local scan cannot prove that an absent identity is stale.
#[derive(Default)]
struct HintRetentionCheck<'ast> {
    uncertain: bool,
    has_stated: bool,
    // A bare constructor can precede the import that brings it into scope.
    imports: HashSet<&'ast Ident>,
    values: HashSet<&'ast Ident>,
}

impl<'ast> Visit<'ast> for HintRetentionCheck<'ast> {
    fn visit_item(&mut self, i: &'ast Item) {
        // #[gamma::skip(cond.always_false, tag = "performance-only", reason = "Uncertainty is sticky. Visiting more items cannot undo retention, and the file skips candidate collection regardless of later attributes or imports.")]
        if self.uncertain {
            return;
        }
        let ident = match i {
            Item::Mod(item) if CfgSet::unconditional().test_gated(&item.attrs) => return,
            Item::Fn(item) if CfgSet::unconditional().test_gated(&item.attrs) => return,
            Item::Mod(item) => Some(&item.ident),
            Item::Type(item) => Some(&item.ident),
            Item::Struct(item) => {
                self.uncertain |= matches!(item.fields, Fields::Unit);
                Some(&item.ident)
            }
            Item::Enum(item) => Some(&item.ident),
            Item::Union(item) => Some(&item.ident),
            Item::Trait(item) => Some(&item.ident),
            Item::ExternCrate(item) => Some(item.rename.as_ref().map_or(&item.ident, |(_, ident)| ident)),
            _ => None,
        };
        self.uncertain |= ident.is_some_and(|ident| known_root(&ident.to_string()));
        visit_item(self, i);
    }

    fn visit_use_name(&mut self, i: &'ast UseName) {
        self.imports.insert(&i.ident);
        self.uncertain |= i.ident == "self" || known_root(&i.ident.to_string());
    }

    fn visit_use_rename(&mut self, i: &'ast UseRename) {
        self.imports.insert(&i.rename);
        self.uncertain |= known_root(&i.rename.to_string());
    }

    fn visit_use_glob(&mut self, _: &'ast UseGlob) {
        self.uncertain = true;
    }

    fn visit_attribute(&mut self, i: &'ast Attribute) {
        self.has_stated |= i.path().segments.last().is_some_and(|segment| segment.ident == "value");
        if i.path().is_ident("cfg") {
            self.uncertain |= !matches!(&i.meta, Meta::List(list) if list.tokens.to_string() == "test");
        } else {
            self.uncertain |= i.path().is_ident("cfg_attr");
        }
    }

    fn visit_type_path(&mut self, i: &'ast TypePath) {
        // #[gamma::skip(cond.always_false, tag = "performance-only", reason = "Type traversal can only add uncertainty. Once set, the whole file is retained without inspecting the collected identities.")]
        if self.uncertain {
            return;
        }
        // Package declarations can enable Default-dependent mutants that a file-local scan cannot reproduce.
        let known = i.qself.is_none()
            && i.path.segments.first().is_some_and(|segment| {
                let name = segment.ident.to_string();
                known_root(&name) && (i.path.segments.len() == 1 || matches!(name.as_str(), "std" | "core" | "alloc"))
            });
        self.uncertain |= !known;
        visit_type_path(self, i);
    }

    fn visit_trait_bound(&mut self, _: &'ast TraitBound) {
        self.uncertain = true;
    }

    fn visit_expr_struct(&mut self, i: &'ast ExprStruct) {
        // #[gamma::skip(cond.always_false, tag = "performance-only", reason = "Visiting more fields cannot clear uncertainty; cleanup already retains every identity in the file.")]
        if self.uncertain {
            return;
        }
        self.uncertain |= !i
            .path
            .segments
            .first()
            .is_some_and(|segment| matches!(segment.ident.to_string().as_str(), "std" | "core" | "alloc"));
        visit_expr_struct(self, i);
    }

    fn visit_expr_path(&mut self, i: &'ast ExprPath) {
        // #[gamma::skip(cond.always_false, tag = "performance-only", reason = "Once uncertain, cleanup retains the file without consulting the imported values this traversal could record.")]
        if self.uncertain {
            return;
        }
        if let Some(ident) = i.path.get_ident() {
            self.values.insert(ident);
        }
        self.uncertain |= i.path.segments.len() > 1
            && !i
                .path
                .segments
                .first()
                .is_some_and(|segment| known_root(&segment.ident.to_string()));
        visit_expr_path(self, i);
    }

    fn visit_expr_call(&mut self, i: &'ast ExprCall) {
        // #[gamma::skip(cond.always_false, tag = "performance-only", reason = "Scanning the callee and arguments cannot clear uncertainty or change retention of an already uncertain file.")]
        if self.uncertain {
            return;
        }
        if let Expr::Path(path) = &*i.func {
            self.uncertain |= !path
                .path
                .segments
                .first()
                .is_some_and(|segment| known_root(&segment.ident.to_string()));
        }
        visit_expr_call(self, i);
    }
}

fn known_root(name: &str) -> bool {
    matches!(
        name,
        "std"
            | "core"
            | "alloc"
            | "bool"
            | "char"
            | "str"
            | "u8"
            | "u16"
            | "u32"
            | "u64"
            | "u128"
            | "usize"
            | "i8"
            | "i16"
            | "i32"
            | "i64"
            | "i128"
            | "isize"
            | "f32"
            | "f64"
    )
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::super::tests::survivor_hints;
    use super::*;

    #[test]
    fn an_empty_path_is_uncertain_and_never_resolves_to_the_workspace_directory() {
        let mut hints = survivor_hints();
        hints.mutants[0].file.clear();
        let (cleaned, uncertain) = hints
            .cleaned_with(
                Utf8Path::new("workspace"),
                &[],
                |_, _, _| panic!("empty paths must not be resolved"),
                |_| panic!("empty paths must not be opened"),
            )
            .unwrap();
        assert_eq!(cleaned, hints);
        assert_eq!(uncertain, 1);
    }

    #[test]
    fn a_confirmed_blocking_file_removes_hints_without_opening_the_source() {
        let directory = tempfile::tempdir().unwrap();
        let root = Utf8Path::from_path(directory.path()).unwrap();
        let parent = root.join("src");
        fs::write(&parent, "not a directory").unwrap();
        let (cleaned, uncertain) = survivor_hints()
            .cleaned_with(
                root,
                &[],
                |path, _, _| {
                    if path == parent {
                        Ok(parent.clone())
                    } else {
                        Err(Error::new("blocked").caused_by(IoError::from(ErrorKind::NotADirectory)))
                    }
                },
                |_| panic!("a file cannot contain the missing source"),
            )
            .unwrap();
        assert!(cleaned.is_empty());
        assert_eq!(uncertain, 0);
    }

    #[test]
    fn cleanup_keeps_other_sources_after_a_blocked_path() {
        let directory = crate::testing::workdir("cleanup-blocked-");
        let root = Utf8Path::from_path(directory.path()).unwrap();
        let blocker = root.join("file");
        fs::write(&blocker, "not a directory").unwrap();
        let mut hints = survivor_hints();
        let mut other = hints.mutants[0].clone();
        other.file = "other/lib.rs".into();
        hints.mutants.push(other);
        // Block whichever source is encountered first, independent of hash iteration order.
        let mut first_source = None;
        let (cleaned, uncertain) = hints
            .cleaned_with(
                root,
                &[],
                |path, _, _| {
                    let first = first_source.get_or_insert_with(|| path.to_owned());
                    if path == first.as_path() {
                        Err(Error::new("blocked").caused_by(IoError::from(ErrorKind::NotADirectory)))
                    } else if Some(path) == first.parent() {
                        Ok(blocker.clone())
                    } else {
                        Ok(path.to_owned())
                    }
                },
                |_| Ok(Some("#[cfg(feature = \"optional\")] mod optional;".into())),
            )
            .unwrap();
        assert_eq!(cleaned.mutants.len(), 1);
        assert_eq!(uncertain, 1);
        assert_ne!(root.join(&cleaned.mutants[0].file), first_source.unwrap());
    }

    #[test]
    fn a_directory_parent_does_not_prove_an_unresolved_source_was_deleted() {
        let directory = crate::testing::workdir("cleanup-parent-");
        let root = Utf8Path::from_path(directory.path()).unwrap();
        let mut hints = survivor_hints();
        hints.mutants[0].file = "src/nested/lib.rs".into();
        let source = root.join(&hints.mutants[0].file);
        fs::create_dir_all(source.parent().unwrap()).unwrap();
        fs::write(&source, "").unwrap();
        // A transient resolution failure does not make the source itself a blocking
        // ancestor. A resolved directory also rules out blaming a more distant parent.
        let mut transient = Some(Error::new("source resolution failed").caused_by(IoError::from(ErrorKind::NotADirectory)));
        let failure = hints
            .cleaned_with(
                root,
                &[],
                |path, _, _| {
                    if let Some(error) = transient.take() {
                        Err(error)
                    } else if path == root.join("src") {
                        Err(Error::new("unrelated ancestor refusal"))
                    } else {
                        Ok(path.to_owned())
                    }
                },
                |_| panic!("unresolved sources must not be opened"),
            )
            .unwrap_err();
        assert_eq!(failure.message(), "source resolution failed");
    }

    #[test]
    fn cleanup_propagates_missing_metadata_for_a_possible_blocker() {
        let directory = crate::testing::workdir("cleanup-metadata-");
        let root = Utf8Path::from_path(directory.path()).unwrap();
        let source = root.join("src/lib.rs");
        let failure = resolve_source(&source, root, &mut |path, _, _| {
            if path == source {
                Err(Error::new("blocked").caused_by(IoError::from(ErrorKind::NotADirectory)))
            } else {
                Ok(path.to_owned())
            }
        })
        .unwrap_err();
        assert_eq!(
            failure.source().unwrap().downcast_ref::<IoError>().unwrap().kind(),
            ErrorKind::NotFound
        );
    }

    #[test]
    fn a_blocking_parent_must_pass_containment_before_removing_missing_sources() {
        let mut hints = survivor_hints();
        hints.mutants[0].file = "src/nested/lib.rs".into();
        let root = Utf8Path::new("workspace");
        let failure = hints
            .cleaned_with(
                root,
                &[],
                |path, _, _| {
                    if path == root.join("src") {
                        Err(Error::new("parent outside the workspace"))
                    } else {
                        Err(Error::new("blocked").caused_by(IoError::from(ErrorKind::NotADirectory)))
                    }
                },
                |_| panic!("unresolved sources must not be opened"),
            )
            .unwrap_err();
        assert_eq!(failure.message(), "parent outside the workspace");
    }

    #[cfg(unix)]
    #[test]
    fn a_parent_link_to_an_external_regular_file_is_not_a_deleted_source() {
        let dir = tempfile::tempdir().unwrap();
        let root = Utf8Path::from_path(dir.path()).unwrap();
        let external = tempfile::NamedTempFile::new().unwrap();
        std::os::unix::fs::symlink(external.path(), root.join("src")).unwrap();
        let failure = survivor_hints().cleaned(root, &[]).unwrap_err();
        assert!(failure.message().contains("outside its permitted root"), "{failure}");
    }

    #[test]
    fn non_regular_sources_never_reach_the_reader() {
        let error = read_regular_source(Utf8Path::new("."), |_| panic!("a directory is not a source file")).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidInput);
    }

    #[test]
    fn size_refusals_identify_the_relative_source() {
        let error = survivor_hints()
            .cleaned_with(Utf8Path::new("workspace"), &[], |path, _, _| Ok(path.to_owned()), |_| Ok(None))
            .unwrap_err();
        let refusal = error.source().unwrap().downcast_ref::<SourceTooLarge>().unwrap();
        assert_eq!(refusal.path, "src/lib.rs");
    }

    #[test]
    fn read_failures_identify_the_relative_source_and_keep_the_io_error() {
        let error = survivor_hints()
            .cleaned_with(
                Utf8Path::new("workspace"),
                &[],
                |path, _, _| Ok(path.to_owned()),
                |_| Err(IoError::from(ErrorKind::PermissionDenied)),
            )
            .unwrap_err();
        let failure = error.source().unwrap().downcast_ref::<SourceReadFailed>().unwrap();
        assert_eq!(failure.path, "src/lib.rs");
        let cause = failure.source().unwrap().downcast_ref::<IoError>().unwrap();
        assert_eq!(cause.kind(), ErrorKind::PermissionDenied);
    }
}
