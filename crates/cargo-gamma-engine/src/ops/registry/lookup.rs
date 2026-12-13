// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Resolving a name or a selector against the catalog.

use super::catalog::{PRESETS, REGISTRY};
use super::{Mutator, Preset};
use crate::error::{Error, error};
use crate::{HashSet, Result};

/// Looks up a mutator by its exact registry name.
#[must_use]
pub fn find(name: &str) -> Option<&'static Mutator> {
    REGISTRY.iter().find(|mutator| mutator.name == name)
}

/// Looks up a mutator preset by name, without the leading `@`.
#[must_use]
pub fn find_preset(name: &str) -> Option<&'static Preset> {
    PRESETS.iter().find(|preset| preset.name == name)
}

/// Returns the distinct family prefixes present in the registry, in registry order.
#[must_use]
pub fn families() -> Vec<&'static str> {
    let mut seen = HashSet::default();
    let mut out = Vec::new();

    for mutator in REGISTRY {
        let family = mutator.name.split('.').next().unwrap_or(mutator.name);

        if seen.insert(family) {
            out.push(family);
        }
    }

    out
}

/// Expands one selector into the mutator names it matches.
///
/// A selector is a full name, a dotted mutator-name prefix, an `@preset`, an academic alias, or
/// `all`. A prefix can name a top-level family such as `arith` or an intermediate group such as
/// `combinator.iter`.
///
/// # Errors
///
/// Returns an error if the selector does not match a mutator name, dotted mutator-name prefix,
/// preset, or alias in the registry. The error suggests the closest known spelling when one is
/// close enough to be a plausible typo.
pub fn resolve(selector: &str) -> Result<Vec<&'static str>> {
    if selector == "all" {
        return Ok(REGISTRY.iter().map(|m| m.name).collect());
    }

    if let Some(preset_name) = selector.strip_prefix('@') {
        let preset = find_preset(preset_name).ok_or_else(|| unknown(selector))?;
        let mut names = Vec::new();

        for member in preset.members {
            match *member {
                "*" => names.extend(REGISTRY.iter().map(|m| m.name)),
                "@default" => names.extend(REGISTRY.iter().filter(|m| m.default_on).map(|m| m.name)),
                // #[gamma::skip(try.propagate_to_unwrap, reason = "other comes only from the fixed preset catalog whose member selectors all resolve; catalog validity is checked exhaustively by tests")]
                other => names.extend(resolve(other)?),
            }
        }

        return Ok(names);
    }

    if let Some(mutator) = find(selector) {
        return Ok(vec![mutator.name]);
    }

    // Dotted mutator-name prefix: `arith`, or `combinator.iter`.
    let prefix = format!("{selector}.");
    let matched: Vec<&'static str> = REGISTRY
        .iter()
        .filter(|m| m.name.starts_with(prefix.as_str()))
        .map(|m| m.name)
        .collect();

    if !matched.is_empty() {
        return Ok(matched);
    }

    // Academic or industry alias, matched case-insensitively.
    let matched: Vec<&'static str> = REGISTRY
        .iter()
        .filter(|m| m.aliases.iter().any(|alias| alias.eq_ignore_ascii_case(selector)))
        .map(|m| m.name)
        .collect();

    if matched.is_empty() { Err(unknown(selector)) } else { Ok(matched) }
}

/// Builds the error for an unmatched selector, with a spelling suggestion.
fn unknown(selector: &str) -> Error {
    let mut best: Option<(f64, String)> = None;

    let candidates = REGISTRY
        .iter()
        .map(|m| m.name.to_owned())
        .chain(families().into_iter().map(ToOwned::to_owned))
        .chain(REGISTRY.iter().flat_map(|m| m.aliases.iter().map(|a| (*a).to_owned())))
        .chain(PRESETS.iter().map(|preset| format!("@{}", preset.name)));

    for candidate in candidates {
        let score = strsim::jaro_winkler(selector, &candidate);

        if score > best.as_ref().map_or(0.85, |(previous, _)| *previous) {
            best = Some((score, candidate));
        }
    }

    best.map_or_else(
        || error!("unknown mutator selector `{selector}`; run `cargo gamma list mutators` to see the registry"),
        |(_, suggestion)| error!("unknown mutator selector `{selector}`; did you mean `{suggestion}`?"),
    )
    .usage()
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;

    #[test]
    fn aliases_keep_catalog_order_and_tied_direction_names_keep_the_first_suggestion() {
        assert_eq!(
            resolve("rOr").unwrap(),
            [
                "relational.lt_to_le",
                "relational.lt_to_gt",
                "relational.le_to_lt",
                "relational.le_to_ge",
                "relational.gt_to_ge",
                "relational.gt_to_lt",
                "relational.ge_to_gt",
                "relational.ge_to_le",
                "relational.lt_to_eq",
                "relational.le_to_gt",
                "relational.gt_to_eq",
                "relational.ge_to_lt",
                "relational.eq_to_ne",
                "relational.ne_to_eq",
                "range.exclusive_to_inclusive",
                "range.inclusive_to_exclusive",
            ]
        );
        let error = resolve("relational.lt_to_").unwrap_err();
        assert!(error.is_usage());
        assert_eq!(
            error.to_string(),
            "unknown mutator selector `relational.lt_to_`; did you mean `relational.lt_to_le`?"
        );
    }

    #[test]
    fn unknown_presets_and_alias_queries_preserve_error_and_success_contracts() {
        for selector in ["@unknown", "", "unrecognized-alias"] {
            let error = resolve(selector).unwrap_err();
            assert!(error.is_usage());
            assert_eq!(
                error.to_string(),
                format!("unknown mutator selector `{selector}`; run `cargo gamma list mutators` to see the registry")
            );
        }
        assert_eq!(resolve("arith.add_to_sub").unwrap(), ["arith.add_to_sub"]);
        let error = resolve("fn_value.bool").unwrap_err().to_string();
        assert!(error.contains("did you mean `fn_value.bool_true`?"), "{error}");
        for preset in PRESETS {
            for member in preset.members {
                if *member != "*" {
                    assert!(resolve(member).is_ok(), "{}: {member}", preset.name);
                }
            }
        }
    }

    #[test]
    fn selector_forms_and_catalog_order_have_exact_oracles() {
        assert_eq!(find("arith.add_to_sub").map(|m| m.name), Some("arith.add_to_sub"));
        assert_eq!(find_preset("default").map(|p| p.name), Some("default"));
        assert_eq!(find_preset("extreme").map(|p| p.name), Some("extreme"));
        let families = families();
        let unique: HashSet<_> = families.iter().copied().collect();
        assert_eq!(families.len(), unique.len());
        assert_eq!(families.first(), Some(&"fn_value"));
        assert_eq!(resolve("arith.add_to_sub").unwrap(), ["arith.add_to_sub"]);
        assert!(resolve("arith").unwrap().len() > 1);
        assert_eq!(resolve("@pedantic").unwrap(), ["fn_value.some"]);
        assert_eq!(resolve("all").unwrap().len(), REGISTRY.len());
        assert_eq!(resolve("@all").unwrap().len(), REGISTRY.len());
        assert_eq!(resolve("@extreme").unwrap(), resolve("@all").unwrap());
    }

    #[test]
    fn a_distant_unknown_selector_falls_back_to_the_registry_hint() {
        let error = resolve("zzzzzzzzzz").expect_err("the selector is not in the registry");
        let message = error.to_string();

        assert!(message.contains("unknown mutator selector `zzzzzzzzzz`"), "{message}");
        assert!(message.contains("run `cargo gamma list mutators`"), "{message}");
        assert!(!message.contains("did you mean"), "{message}");
    }

    #[test]
    fn a_close_unknown_selector_offers_a_spelling_suggestion() {
        let error = resolve("reltional").expect_err("the selector misspells a known family");
        let message = error.to_string();

        assert!(message.contains("unknown mutator selector `reltional`"), "{message}");
        assert!(message.contains("did you mean `relational`?"), "{message}");
    }

    #[test]
    fn equally_close_candidates_keep_the_first_catalog_choice() {
        let error = resolve("fn_value.bool").expect_err("the selector is incomplete").to_string();
        assert!(error.contains("did you mean `fn_value.bool_true`?"), "{error}");
    }
}
