// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

#![cfg(miri)]

use cargo_gamma_lib::internals::discover::acceptance::hints_cleanup_policy;

macro_rules! register {
    ($($case:ident),+ $(,)?) => {
        $(
            #[test]
            fn $case() {
                hints_cleanup_policy::$case();
            }
        )+
    };
}

register!(
    cleanup_preserves_cross_file_default_identities,
    cleanup_retains_bare_imported_values_until_the_use_disappears,
    cleanup_preserves_fallback_identities_when_stated_values_suppress_them,
    cleanup_preserves_colliding_narrow_selection_exact_and_reach_identities,
    cleanup_checks_non_path_call_arguments_and_keeps_plain_closures_cleanable,
    cleanup_still_removes_stale_hints_with_standard_value_paths_and_constructor_calls,
    cleanup_traverses_standard_struct_fields_for_inferred_type_uncertainty,
    cleanup_returns_scripted_source_failures_and_removes_missing_sources,
    cleanup_traverses_standard_path_type_arguments_for_package_default_uncertainty,
    cleanup_preserves_configured_error_payload_identities,
    cleanup_retains_uncertain_return_types_and_shadowed_type_names_but_cleans_known_types,
);
