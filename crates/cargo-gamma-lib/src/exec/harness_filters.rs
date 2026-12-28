// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Composition of the run's own test selection with the one the user asked for.
//!
//! libtest takes its filters as *positional* arguments and runs a test that any one of them
//! matches. That `or` is the whole problem this module exists for: appending the test this run
//! chose to the arguments the user supplied does not narrow the set, it widens it, and a mutant can
//! then be convicted by a test the user deliberately excluded. `--exact` makes it worse rather than
//! better, because it is global — one appended to pin the run's own name also converts the user's
//! substring filter into an exact match, which typically then matches nothing at all.
//!
//! The composition that is actually wanted is an intersection, and libtest cannot express one. So
//! it is computed here instead: the user's positional filters are read, applied to the names this
//! run chose, and the survivors passed on their own. The user's *flags* — including `--skip`, which
//! only ever removes tests — are passed through untouched, so everything that narrows still
//! narrows and only the widening is gone.

/// The user's harness arguments, split into the parts that select tests and the parts that do not.
#[derive(Debug, Default)]
pub(super) struct HarnessFilters<'args> {
    /// Everything that is not a positional filter, in the order it was given.
    flags: Vec<&'args str>,

    /// The positional filters, which libtest matches with `or`.
    filters: Vec<&'args str>,

    skips: Vec<&'args str>,

    /// Whether the user asked for whole-name matching rather than substring matching.
    exact: bool,
}

/// libtest options whose value is the *next* argument rather than part of the same one.
///
/// Needed so that the value is not mistaken for a positional filter: in `--test-threads 4` the `4`
/// selects nothing, and treating it as a filter would silently run no tests. The `--opt=value`
/// spelling needs no entry here, because it is a single argument that already starts with `-`.
const VALUED: &[&str] = &[
    "--test-threads",
    "--logfile",
    "--skip",
    "--color",
    "--format",
    "--shuffle-seed",
    "-Z",
];

impl<'args> HarnessFilters<'args> {
    /// Reads the user's harness arguments.
    pub(super) fn parse(args: &'args [String]) -> Self {
        let mut parsed = Self::default();
        let mut index = 0;

        while let Some(arg) = args.get(index) {
            let arg = arg.as_str();

            if arg == "--" {
                parsed.filters.extend(args[index + 1..].iter().map(String::as_str));
                // #[gamma::skip(loop.break_to_continue, tag = "outofmemory", reason = "continuing here appends the same positional filters forever without advancing index")]
                break;
            }
            if arg.starts_with('-') {
                parsed.flags.push(arg);

                if arg == "--exact" {
                    parsed.exact = true;
                }
                if let Some(skip) = arg.strip_prefix("--skip=") {
                    parsed.skips.push(skip);
                }

                // The value belongs to the option, not to the filters, so it is consumed here and
                // travels with it.
                if VALUED.contains(&arg)
                    && let Some(value) = args.get(index + 1)
                {
                    parsed.flags.push(value.as_str());
                    if arg == "--skip" {
                        parsed.skips.push(value.as_str());
                    }
                    index += 1;
                }
            } else {
                parsed.filters.push(arg);
            }

            // #[gamma::skip(stmt.delete_assign, literal.int_decrement, tag = "outofmemory", reason = "not advancing the argument cursor accumulates the same filter indefinitely")]
            index += 1;
        }

        parsed
    }

    /// Whether the user's filters would have let this test run.
    ///
    /// No positional filter is not an empty selection — it is the absence of one, and libtest runs
    /// everything. Anything else is matched the way libtest would have matched it, so that the
    /// answer here and the answer the harness would have given cannot differ.
    pub(super) fn admits(&self, name: &str) -> bool {
        if self
            .skips
            .iter()
            .any(|skip| if self.exact { name == *skip } else { name.contains(skip) })
        {
            return false;
        }
        if self.filters.is_empty() {
            return true;
        }

        if self.exact {
            return self.filters.contains(&name);
        }

        self.filters.iter().any(|filter| name.contains(filter))
    }

    /// The arguments to pass alongside a selection this run chose.
    ///
    /// The user's positional filters are deliberately *not* among them. They have already been
    /// applied by [`Self::admits`], so passing them again would restore the `or` this module exists
    /// to avoid — and leaving them out is what lets the `--exact` that pins the run's own names be
    /// added without silently redefining the user's filter as well.
    pub(super) fn flags(&self) -> &[&'args str] {
        &self.flags
    }

    /// Adds only fail-fast options not already supplied as harness flags.
    pub(super) fn libtest_fail_fast_args(&self) -> Vec<&'static str> {
        let mut unstable = false;
        let mut fail_fast = false;
        let mut flags = self.flags.iter().copied();
        while let Some(flag) = flags.next() {
            if VALUED.contains(&flag) {
                let value = flags.next();
                unstable |= flag == "-Z" && value == Some("unstable-options");
            } else {
                unstable |= flag == "-Zunstable-options";
                fail_fast |= flag == "--fail-fast";
            }
        }
        let mut added = Vec::new();
        if !unstable {
            added.extend(["-Z", "unstable-options"]);
        }
        if !fail_fast {
            added.push("--fail-fast");
        }
        added
    }

    /// The user's flags without a harness thread-count override.
    pub(super) fn flags_without_test_threads(&self) -> Vec<&'args str> {
        without_test_threads(&self.flags)
    }

    /// The user's complete argument selection without a harness thread-count override.
    pub(super) fn without_test_threads(&self) -> Vec<&'args str> {
        let mut args = without_test_threads(&self.flags);
        if self.filters.iter().any(|filter| filter.starts_with('-')) {
            args.push("--");
        }
        args.extend_from_slice(&self.filters);
        args
    }

    /// The user's arguments as a listing pass should carry them.
    ///
    /// A listing has to see exactly the population the user's filters allow, or resource discovery
    /// includes tests that are never going to run. That population is decided by more than the positional
    /// filters — `--include-ignored` and `--exclude-should-panic` move it too — so everything is
    /// carried rather than an allowlist that would silently drop the next such option. The one
    /// exception is `--format`, which would fight with the one the listing asks for.
    pub(super) fn selecting(&self) -> Vec<&'args str> {
        let mut args: Vec<&str> = Vec::with_capacity(
            // #[gamma::skip(arith.add_to_mul, reason = "Only private initial allocation capacity changes; subsequent pushes/writes determine identical output contents.", tag = "equivalent")]
            self.flags.len() + self.filters.len(),
        );
        let mut index = 0;

        while let Some(flag) = self.flags.get(index) {
            let value = VALUED.contains(flag).then(|| self.flags.get(index + 1)).flatten();

            if *flag != "--format" && !flag.starts_with("--format=") {
                args.push(flag);
                args.extend(value);
            }

            // #[gamma::skip(stmt.delete_assign, arith.add_to_mul, tag = "timeout", reason = "the argument cursor must advance even for valueless flags")]
            // #[gamma::skip(arith.add_to_sub, literal.int_decrement, tag = "outofmemory", reason = "a zero cursor step repeatedly accumulates the same argument")]
            // #[gamma::skip(assign.add_to_mul, tag = "outofmem", reason = "multiplication leaves the initially zero argument cursor at zero, repeatedly accumulating the same flag and value")]
            index += 1 + usize::from(value.is_some());
        }

        if self.filters.iter().any(|filter| filter.starts_with('-')) {
            args.push("--");
        }
        args.extend_from_slice(&self.filters);
        args
    }
}

fn without_test_threads<'args>(flags: &[&'args str]) -> Vec<&'args str> {
    let mut kept = Vec::with_capacity(flags.len());
    let mut index = 0;

    while let Some(flag) = flags.get(index) {
        let value = VALUED.contains(flag).then(|| flags.get(index + 1)).flatten();
        let valid_split = *flag == "--test-threads" && value.is_some_and(|value| valid_test_threads(value));
        let valid_joined = flag.strip_prefix("--test-threads=").is_some_and(valid_test_threads);

        if !valid_split && !valid_joined {
            kept.push(*flag);
            kept.extend(value);
        }
        // #[gamma::skip(stmt.delete_assign, arith.add_to_mul, arith.add_to_sub, tag = "timeout", reason = "the argument cursor must advance past the flag and any value")]
        // #[gamma::skip(literal.int_decrement, tag = "outofmemory", reason = "a zero cursor step repeatedly accumulates the same argument")]
        // #[gamma::skip(assign.add_to_mul, tag = "timeout", reason = "multiplication leaves the initially zero cursor at zero instead of advancing past the flag and any value")]
        index += 1 + usize::from(value.is_some());
    }

    kept
}

fn valid_test_threads(value: &str) -> bool {
    value.parse::<core::num::NonZeroUsize>().is_ok()
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::HarnessFilters;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|arg| (*arg).to_owned()).collect()
    }

    #[test]
    fn fail_fast_injection_reuses_only_actual_harness_options() {
        for (raw, expected) in [
            (vec![], vec!["-Z", "unstable-options", "--fail-fast"]),
            (vec!["-Z", "unstable-options"], vec!["--fail-fast"]),
            (vec!["-Zunstable-options"], vec!["--fail-fast"]),
            (vec!["--fail-fast"], vec!["-Z", "unstable-options"]),
            (vec!["-Z", "unstable-options", "--fail-fast"], vec![]),
            (vec!["-Zunstable-options", "--fail-fast"], vec![]),
            (vec!["--skip", "--fail-fast"], vec!["-Z", "unstable-options", "--fail-fast"]),
            (vec!["--skip", "unstable-options"], vec!["-Z", "unstable-options", "--fail-fast"]),
            (vec!["-Z", "unsupported-option"], vec!["-Z", "unstable-options", "--fail-fast"]),
            (vec!["--skip", "-Zunstable-options"], vec!["-Z", "unstable-options", "--fail-fast"]),
            (
                vec!["--skip", "-Z", "unstable-options"],
                vec!["-Z", "unstable-options", "--fail-fast"],
            ),
            (
                vec!["--", "-Z", "unstable-options", "--fail-fast"],
                vec!["-Z", "unstable-options", "--fail-fast"],
            ),
        ] {
            assert_eq!(HarnessFilters::parse(&args(&raw)).libtest_fail_fast_args(), expected, "{raw:?}");
        }
    }

    #[test]
    fn filters_after_the_option_terminator_remain_literal_names() {
        let raw = args(&["--nocapture", "--", "--exact"]);
        let parsed = HarnessFilters::parse(&raw);
        assert!(!parsed.exact);
        assert!(parsed.admits("case--exact"));
        assert_eq!(parsed.selecting(), ["--nocapture", "--", "--exact"]);
        assert_eq!(parsed.without_test_threads(), ["--nocapture", "--", "--exact"]);
    }

    #[test]
    fn mixed_literal_names_retain_the_option_terminator_in_both_launch_forms() {
        let raw = args(&["--nocapture", "--", "ordinary", "--literal"]);
        let parsed = HarnessFilters::parse(&raw);
        assert_eq!(parsed.selecting(), ["--nocapture", "--", "ordinary", "--literal"]);
        assert_eq!(parsed.without_test_threads(), ["--nocapture", "--", "ordinary", "--literal"]);
    }

    #[test]
    fn values_of_other_harness_options_do_not_become_skip_filters() {
        let raw = args(&["--test-threads", "4", "--color", "always"]);
        let parsed = HarnessFilters::parse(&raw);
        assert!(parsed.admits("test4"));
        assert!(parsed.admits("always_ready"));
        assert_eq!(parsed.selecting(), ["--test-threads", "4", "--color", "always"]);
    }

    #[test]
    fn an_option_value_is_not_mistaken_for_a_filter() {
        // `--test-threads 4` reading `4` as a filter would run only tests whose name contains a
        // four, which is very nearly none of them.
        let raw = args(&["--test-threads", "4", "--nocapture", "parser"]);
        let parsed = HarnessFilters::parse(&raw);

        assert_eq!(parsed.flags(), ["--test-threads", "4", "--nocapture"]);
        assert!(parsed.admits("tests::parser_works"));
        assert!(!parsed.admits("tests::lexer_works"));
    }

    #[test]
    fn the_joined_spelling_of_an_option_needs_no_lookahead() {
        let raw = args(&["--test-threads=4", "parser"]);
        let parsed = HarnessFilters::parse(&raw);

        assert_eq!(parsed.flags(), ["--test-threads=4"]);
        assert!(parsed.admits("tests::parser_works"));
    }

    #[test]
    fn resource_constrained_arguments_drop_both_thread_count_spellings() {
        for raw in [
            args(&["--test-threads", "4", "--nocapture", "parser"]),
            args(&["--test-threads=4", "--nocapture", "parser"]),
        ] {
            let parsed = HarnessFilters::parse(&raw);

            assert_eq!(parsed.flags_without_test_threads(), ["--nocapture"]);
            assert_eq!(parsed.without_test_threads(), ["--nocapture", "parser"]);
        }
    }

    #[test]
    fn resource_constrained_arguments_preserve_malformed_thread_counts_for_libtest() {
        for raw in [
            args(&["--test-threads=abc", "--nocapture"]),
            args(&["--test-threads=0", "--nocapture"]),
            args(&["--test-threads", "abc", "--nocapture"]),
            args(&["--test-threads", "--nocapture"]),
        ] {
            let parsed = HarnessFilters::parse(&raw);
            let expected: Vec<&str> = raw.iter().map(String::as_str).collect();

            assert_eq!(parsed.flags_without_test_threads(), expected);
        }
    }

    #[test]
    fn no_positional_filter_admits_everything() {
        let raw = args(&["--nocapture"]);
        let parsed = HarnessFilters::parse(&raw);

        assert!(parsed.admits("anything at all"));
    }

    #[test]
    fn skip_filters_exclude_named_probes_with_the_same_matching_rules_as_libtest() {
        for skip in [args(&["--skip", "suite::slow"]), args(&["--skip=suite::slow"])] {
            let parsed = HarnessFilters::parse(&skip);
            assert!(!parsed.admits("suite::slow"));
            assert!(!parsed.admits("suite::slower"));
            assert!(parsed.admits("other::slow"));
            assert!(parsed.admits("suite::fast"));
            let mut exact = skip;
            exact.push("--exact".into());
            let parsed = HarnessFilters::parse(&exact);
            assert!(!parsed.admits("suite::slow"));
            assert!(parsed.admits("suite::slower"));
        }
        let raw = args(&["suite", "--skip", "slow", "--include-ignored"]);
        let parsed = HarnessFilters::parse(&raw);
        assert!(!parsed.admits("suite::slow"));
        assert!(parsed.admits("suite::fast"));
        assert!(!parsed.admits("other::fast"));
    }

    #[test]
    fn the_users_exact_flag_makes_their_filters_whole_name_matches() {
        let raw = args(&["--exact", "tests::parser"]);
        let parsed = HarnessFilters::parse(&raw);

        assert!(parsed.admits("tests::parser"));
        assert!(!parsed.admits("tests::parser_works"), "`--exact` is a whole-name match");
    }

    #[test]
    fn several_filters_are_matched_with_or_exactly_as_libtest_does() {
        let raw = args(&["parser", "lexer"]);
        let parsed = HarnessFilters::parse(&raw);

        assert!(parsed.admits("tests::parser_works"));
        assert!(parsed.admits("tests::lexer_works"));
        assert!(!parsed.admits("tests::writer_works"));
    }

    #[test]
    fn a_listing_drops_only_the_format_the_user_asked_for() {
        // A `--format` here would fight with the listing's own; everything else is carried, because
        // options such as `--include-ignored` decide the population the listing must see.
        let raw = args(&[
            "--test-threads",
            "4",
            "--format",
            "json",
            "--include-ignored",
            "--skip",
            "slow",
            "--exact",
            "parser",
        ]);
        let parsed = HarnessFilters::parse(&raw);

        assert_eq!(
            parsed.selecting(),
            ["--test-threads", "4", "--include-ignored", "--skip", "slow", "--exact", "parser"]
        );
    }

    #[test]
    fn the_joined_spelling_of_a_format_is_dropped_from_a_listing_too() {
        let raw = args(&["--format=json", "--skip=slow", "parser"]);
        let parsed = HarnessFilters::parse(&raw);

        assert_eq!(parsed.selecting(), ["--skip=slow", "parser"]);
    }

    #[test]
    fn numeric_values_of_other_options_are_not_thread_overrides() {
        for flag in ["--skip", "--shuffle-seed", "--logfile", "--color", "--format", "-Z"] {
            let raw = args(&[flag, "4", "--test-threads", "2", "--nocapture", "parser"]);
            let parsed = HarnessFilters::parse(&raw);
            assert_eq!(parsed.flags_without_test_threads(), [flag, "4", "--nocapture"], "{flag}");
            assert_eq!(parsed.without_test_threads(), [flag, "4", "--nocapture", "parser"], "{flag}");
        }
    }

    #[test]
    fn listings_preserve_filter_only_arguments_without_capacity_underflow() {
        let raw = args(&["parser", "lexer"]);
        let parsed = HarnessFilters::parse(&raw);
        assert_eq!(parsed.selecting(), ["parser", "lexer"]);
        assert_eq!(parsed.flags().len(), 0);
    }
}
