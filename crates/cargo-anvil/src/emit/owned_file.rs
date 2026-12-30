// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Driver for a single owned file.
//!
//! Given a repo-root-relative path and the rendered template, this module
//! reads the disk file (if any), consults the manifest, computes the
//! decision, and returns a [`PlanItem`] ready to be applied.

use std::path::Path;

use ohno::AppError;

use crate::checksum::checksum_str;
use crate::decision::{Decision, DecisionInputs, UpdateDecision, decide};
use crate::manifest::Manifest;
use crate::plan::{PlanItem, Target};

/// Compute the [`PlanItem`] for an owned file.
///
/// `relpath` is the repo-root-relative forward-slash path.
/// `rendered` is the byte-exact content the template would produce.
/// `read` supplies disk text independently of any composed region cache.
///
/// # Errors
///
/// Returns an error if the file exists but can't be read.
pub fn plan_owned_file(
    repo_root: &Path,
    manifest: &Manifest,
    relpath: &str,
    rendered: &str,
    read: impl FnOnce(&Path) -> Result<Option<String>, AppError>,
) -> Result<PlanItem, AppError> {
    let abs = repo_root.join(relpath);
    let on_disk = read(&abs)?;
    let disk_checksum = on_disk.as_deref().map(checksum_str);
    let template_checksum = checksum_str(rendered);
    let last_rendered = manifest.file_checksum(relpath);
    if on_disk.is_some()
        && disk_checksum.as_deref() != last_rendered
        && manifest
            .deferred_file(relpath)
            .is_some_and(|deferred| deferred.blocks_set && deferred.checksum == template_checksum)
    {
        return Ok(PlanItem::noop(Target::File { path: relpath.to_owned() }, Decision::LeaveAlone).with_deferred_proposal());
    }

    let inputs = DecisionInputs {
        last_rendered,
        disk: disk_checksum.as_deref(),
        template: &template_checksum,
    };

    let target = Target::File { path: relpath.to_owned() };
    let item = match decide(&inputs) {
        UpdateDecision::InSync => PlanItem::insync(target, template_checksum),
        UpdateDecision::LeaveAlone => PlanItem::noop(target, Decision::LeaveAlone),
        // #[gamma::skip(match_guard.always_true, tag = "equivalent", reason = "with_owned_file_state below overwrites missing-file identity from the observed disk state, and both Write constructors carry the same pending-template state here")]
        UpdateDecision::Write if on_disk.is_none() => PlanItem::write_missing_file(
            relpath,
            rendered.to_owned(),
            template_checksum.clone(),
            last_rendered != Some(template_checksum.as_str()),
            // #[gamma::skip(option.is_some_to_is_none, tag = "equivalent", reason = "with_owned_file_state below overwrites tracked identity from the same last_rendered value")]
            last_rendered.is_some(),
        ),
        UpdateDecision::Write => PlanItem::write_file(relpath, rendered.to_owned(), template_checksum),
        UpdateDecision::Propose => PlanItem::propose_file(relpath, rendered.to_owned(), template_checksum),
    };

    Ok(item.with_owned_file_state(on_disk.is_none(), last_rendered.is_some()))
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use tempfile::TempDir;

    use super::*;
    use crate::io::read_file_if_present;

    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn missing_file_writes() {
        let tmp = TempDir::new().unwrap();
        let item = plan_owned_file(tmp.path(), &Manifest::default(), "a.txt", "content\n", read_file_if_present).unwrap();
        assert_eq!(item.decision, Decision::Write);
        assert!(item.file_has_pending_template_update);
    }

    #[test]
    fn zz_existing_tracked_write_is_not_classified_as_missing() {
        let mut manifest = Manifest::default();
        manifest.set_file("a.txt", checksum_str("old\n"));
        let item = plan_owned_file(Path::new("repo"), &manifest, "a.txt", "new\n", |_| Ok(Some("old\n".to_owned()))).unwrap();
        let mut plan = crate::plan::Plan::default();
        plan.push(item);

        assert_eq!(plan.items()[0].decision, Decision::Write);
        assert!(!plan.file_was_missing("a.txt"));
    }

    #[test]
    fn zz_missing_tracked_file_does_not_trigger_untracked_adoption_refusal() {
        let mut manifest = Manifest::default();
        manifest.set_file("setup", checksum_str("old\n"));
        let missing = plan_owned_file(Path::new("repo"), &manifest, "setup", "new\n", |_| Ok(None)).unwrap();
        let proposal = PlanItem::propose_file("checks", "checks\n".into(), "checks-sum".into()).with_owned_file_state(false, false);
        let mut plan = crate::plan::Plan::default();
        plan.push(proposal);
        plan.push(missing);

        plan.couple_owned_file_updates(&["checks", "setup"], |_| Ok(false)).unwrap();
        assert!(plan.recipe_set_is_held());
    }

    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn matching_file_in_sync() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("a.txt"), "content\n").unwrap();
        let item = plan_owned_file(tmp.path(), &Manifest::default(), "a.txt", "content\n", read_file_if_present).unwrap();
        assert_eq!(item.decision, Decision::InSync);
    }

    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn user_modified_after_render_proposes_when_template_changed() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("a.txt"), "user-edited\n").unwrap();
        let mut manifest = Manifest::default();
        let old_template_checksum = checksum_str("old template\n");
        manifest.set_file("a.txt", &old_template_checksum);
        let item = plan_owned_file(tmp.path(), &manifest, "a.txt", "new template\n", read_file_if_present).unwrap();
        assert_eq!(item.decision, Decision::Propose);
    }

    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn user_modified_template_unchanged_leaves_alone() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("a.txt"), "user-edited\n").unwrap();
        let mut manifest = Manifest::default();
        let same_checksum = checksum_str("template\n");
        manifest.set_file("a.txt", &same_checksum);
        let item = plan_owned_file(tmp.path(), &manifest, "a.txt", "template\n", read_file_if_present).unwrap();
        assert_eq!(item.decision, Decision::LeaveAlone);
    }

    #[test]
    fn case_distinct_file_does_not_inherit_another_files_deferred_proposal() {
        let mut manifest = Manifest::default();
        manifest.set_file(".anvil/Checks.just", checksum_str("upper old\n"));
        manifest.deferred_files.insert(
            ".anvil/checks.just".into(),
            crate::manifest::DeferredFile {
                checksum: checksum_str("upper new\n"),
                blocks_set: true,
            },
        );

        let item = plan_owned_file(Path::new("repo"), &manifest, ".anvil/Checks.just", "upper new\n", |_| {
            Ok(Some("customized upper\n".to_owned()))
        })
        .unwrap();

        assert_eq!(item.decision, Decision::Propose);
    }

    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn empty_file_opts_out_when_template_unchanged() {
        // After a previous render, user empties the file. Template hasn't
        // moved → LeaveAlone (silent, opt-out preserved).
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("a.txt"), "").unwrap();
        let mut manifest = Manifest::default();
        manifest.set_file("a.txt", checksum_str("template\n"));
        let item = plan_owned_file(tmp.path(), &manifest, "a.txt", "template\n", read_file_if_present).unwrap();
        assert_eq!(item.decision, Decision::LeaveAlone);
    }

    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn empty_file_with_changed_template_proposes() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("a.txt"), "").unwrap();
        let mut manifest = Manifest::default();
        manifest.set_file("a.txt", checksum_str("old\n"));
        let item = plan_owned_file(tmp.path(), &manifest, "a.txt", "new\n", read_file_if_present).unwrap();
        assert_eq!(item.decision, Decision::Propose);
    }

    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn whitespace_only_file_is_treated_as_user_divergence() {
        // No special-casing for whitespace any more — it's just user
        // content that diverges from the template. Steady-state with an
        // unchanged template is still LeaveAlone, so opt-out works.
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("a.txt"), "   \n\t\n").unwrap();
        let mut manifest = Manifest::default();
        manifest.set_file("a.txt", checksum_str("template\n"));
        let item = plan_owned_file(tmp.path(), &manifest, "a.txt", "template\n", read_file_if_present).unwrap();
        assert_eq!(item.decision, Decision::LeaveAlone);
    }

    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn unreadable_owned_file_returns_an_error_instead_of_panicking() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("a.txt"), [0xff]).unwrap();

        plan_owned_file(tmp.path(), &Manifest::default(), "a.txt", "template", read_file_if_present).unwrap_err();
    }
}
