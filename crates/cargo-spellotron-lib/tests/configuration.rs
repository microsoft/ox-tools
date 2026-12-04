// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Tests written against what the crate exposes.

use camino::Utf8PathBuf;
use cargo_spellotron_lib::config::Source;

#[test]
fn user_and_manifest_paths_resolve_relative_values_from_their_directories() {
    assert_eq!(
        Source::User(Utf8PathBuf::from("config/user.toml")).directory(),
        Some(Utf8PathBuf::from("config"))
    );
    assert_eq!(
        Source::Manifest(Utf8PathBuf::from("Cargo.toml")).directory(),
        Some(Utf8PathBuf::from("."))
    );
}

mod config_raw {
    use cargo_spellotron_lib::config::RawConfig;

    fn parse(text: &str) -> Result<RawConfig, toml::de::Error> {
        toml::from_str::<RawConfig>(text)
    }

    #[test]
    fn an_empty_file_is_a_valid_configuration() {
        let config = parse("").expect("an empty file sets nothing");

        assert!(config.dictionary.is_none());
        assert!(config.files.is_none());
        assert!(config.options.is_none());
        assert!(config.overrides.is_empty());
    }

    #[test]
    fn a_table_that_is_present_but_empty_still_sets_nothing() {
        // The distinction that makes layering work: `[options]` with no keys must not reset
        // anything a lower layer set.
        let config = parse("[options]\n").expect("valid");
        let options = config.options.expect("the table is present");

        assert!(options.min_length.is_none());
        assert!(options.skip_acronyms.is_none());
    }

    #[test]
    fn settings_are_written_in_kebab_case() {
        let config = parse("[options]\nmin-length = 4\nskip-acronyms = false\n").expect("valid");
        let options = config.options.expect("present");

        assert_eq!(options.min_length, Some(4));
        assert_eq!(options.skip_acronyms, Some(false));
    }

    #[test]
    fn a_misspelled_key_is_refused_by_name() {
        let error = parse("[options]\nmin_lenght = 4\n").expect_err("unknown keys are refused");

        assert!(error.to_string().contains("min_lenght"), "the message must name the key: {error}");
    }

    #[test]
    fn the_old_builtin_corrections_name_is_not_an_alias() {
        let error = parse("[vocabulary]\nuse-builtin-corrections = false\n").expect_err("the renamed key is refused");

        assert!(error.to_string().contains("use-builtin-corrections"), "{error}");
    }

    #[test]
    fn the_old_variant_reporting_name_is_not_an_alias() {
        let error = parse("[options]\nreport-variants = true\n").expect_err("the renamed key is refused");

        assert!(error.to_string().contains("report-variants"), "{error}");
    }

    #[test]
    fn a_misspelled_table_is_refused_by_name() {
        let error = parse("[dictionaries]\n").expect_err("unknown tables are refused");

        assert!(
            error.to_string().contains("dictionaries"),
            "the message must name the table: {error}"
        );
    }

    #[test]
    fn the_message_for_an_unknown_key_lists_the_ones_that_exist() {
        let error = parse("[options]\nwibble = 1\n").expect_err("refused");

        assert!(
            error.to_string().contains("min-length"),
            "expected the valid keys to be listed: {error}"
        );
    }

    #[test]
    fn a_full_file_parses() {
        let text = concat!(
            "[dictionary]\n",
            "language = \"en_US\"\n",
            "search-paths = [\"dictionaries\"]\n",
            "\n",
            "[vocabulary]\n",
            "correction-files = [\"corrections.csv\"]\n",
            "corrections = { recieve = \"receive\" }\n",
            "domain-vocabularies = [\"code\", \"rust\"]\n",
            "replacement-files = [\"replacements.csv\"]\n",
            "replacements = { whitelist = \"allowlist\" }\n",
            "use-builtin-english-corrections = false\n",
            "word-files = [\".spelling\"]\n",
            "words = [\"spellotron\"]\n",
            "\n",
            "[files]\n",
            "include = [\"**/*.rs\"]\n",
            "exclude = [\"target/**\"]\n",
            "respect-gitignore = true\n",
            "visit-hidden = false\n",
            "\n",
            "[options]\n",
            "scope = [\"comment\", \"doc-comment\"]\n",
            "min-length = 3\n",
            "skip-acronyms = true\n",
            "skip-words-with-digits = true\n",
            "split-identifiers = true\n",
            "max-suggestions = 5\n",
            "report-english-variants = true\n",
            "\n",
            "[[overrides]]\n",
            "paths = [\"tests/**\"]\n",
            "options.scope = [\"doc-comment\"]\n",
        );

        let config = parse(text).expect("the documented file must parse");

        assert_eq!(
            config
                .vocabulary
                .as_ref()
                .and_then(|vocabulary| vocabulary.use_builtin_english_corrections),
            Some(false)
        );
        assert_eq!(config.overrides.len(), 1);
        assert_eq!(config.overrides[0].paths, ["tests/**"]);
    }

    #[test]
    fn an_override_must_say_what_it_applies_to() {
        let error = parse("[[overrides]]\noptions.min-length = 1\n").expect_err("paths is required");

        assert!(
            error.to_string().contains("paths"),
            "the message must name the missing key: {error}"
        );
    }

    #[test]
    fn a_view_block_parses_with_its_selects() {
        let config = parse(
            "[[views]]\npaths = [\"**/*.json\"]\nformat = \"json\"\n\
             [[views.select]]\npath = \"info.description\"\nkind = \"prose\"\nmarkdown = true\n\
             [[views.select]]\npath = \"info.title\"\nkind = \"string\"\n",
        )
        .expect("a views block is valid configuration");

        assert_eq!(config.views.len(), 1);
        assert_eq!(config.views[0].paths, ["**/*.json"]);
        assert_eq!(config.views[0].format.as_deref(), Some("json"));
        assert_eq!(config.views[0].select.len(), 2);
        assert_eq!(config.views[0].select[0].path, "info.description");
        assert_eq!(config.views[0].select[0].kind, "prose");
        assert!(config.views[0].select[0].markdown);
        assert!(!config.views[0].select[1].markdown, "markdown defaults off");
    }

    #[test]
    fn a_misspelled_view_key_is_refused() {
        let error = parse("[[views]]\npath = [\"*.json\"]\n").expect_err("a typo in a view key is refused");

        assert!(error.to_string().contains("path"), "{error}");
    }
}

mod config_source {
    use camino::Utf8PathBuf;
    use cargo_spellotron_lib::config::Source;

    #[test]
    fn precedence_runs_from_defaults_up_to_the_command_line() {
        let ranks = [
            Source::Default.rank(),
            Source::User(Utf8PathBuf::from("u")).rank(),
            Source::Manifest(Utf8PathBuf::from("Cargo.toml")).rank(),
            Source::Project(Utf8PathBuf::from("p")).rank(),
            Source::Override {
                file: Utf8PathBuf::from("p"),
                selector: String::from("tests/**"),
            }
            .rank(),
            Source::CommandLine.rank(),
        ];

        assert!(
            ranks.windows(2).all(|pair| matches!(pair, [lower, higher] if lower < higher)),
            "precedence must be a strict order: {ranks:?}"
        );
    }

    #[test]
    fn a_source_names_the_file_a_reader_would_have_to_open() {
        let source = Source::Project(Utf8PathBuf::from("/repo/spellotron.toml"));

        assert_eq!(source.to_string(), "project configuration (/repo/spellotron.toml)");
    }

    #[test]
    fn an_override_names_the_glob_that_selected_it() {
        let source = Source::Override {
            file: Utf8PathBuf::from("/repo/spellotron.toml"),
            selector: String::from("tests/**"),
        };

        assert_eq!(source.to_string(), "override for `tests/**` (/repo/spellotron.toml)");
    }

    #[test]
    fn the_default_source_reads_as_one() {
        assert_eq!(Source::Default.to_string(), "built-in default");
    }

    #[test]
    fn a_user_configuration_names_the_file_a_reader_would_have_to_open() {
        let source = Source::User(Utf8PathBuf::from("/home/ada/.config/spellotron/spellotron.toml"));

        assert_eq!(
            source.to_string(),
            "user configuration (/home/ada/.config/spellotron/spellotron.toml)"
        );
    }

    #[test]
    fn a_manifest_names_the_file_a_reader_would_have_to_open() {
        let source = Source::Manifest(Utf8PathBuf::from("/repo/Cargo.toml"));

        assert_eq!(source.to_string(), "Cargo manifest (/repo/Cargo.toml)");
        assert_eq!(source.directory(), Some(Utf8PathBuf::from("/repo")));
    }

    #[test]
    fn a_source_with_no_file_behind_it_resolves_relative_paths_against_nothing() {
        // A path typed at a shell means what the shell means by it, and a built-in default was
        // never written in a file at all.
        assert_eq!(Source::CommandLine.directory(), None);
        assert_eq!(Source::Default.directory(), None);
        assert_eq!(Source::CommandLine.to_string(), "command line");
        assert_eq!(Source::CommandLine.clone(), Source::CommandLine);
    }
}

mod variant_validation {
    use cargo_spellotron_lib::config::{Layers, RawConfig, Source};

    fn parse(text: &str) -> RawConfig {
        toml::from_str::<RawConfig>(text).expect("valid TOML")
    }

    #[test]
    fn english_variants_with_english_dictionary_resolves() {
        let mut layers = Layers::new();
        layers.push(
            Source::CommandLine,
            parse(
                "[dictionary]\nlanguage = \"en_US\"\n\
                 [options]\nreport-english-variants = true\n",
            ),
        );
        let resolved = layers.resolve(None);
        assert!(resolved.is_ok(), "English dictionary + variants should succeed: {resolved:?}");
    }

    #[test]
    fn english_variants_without_english_dictionary_is_rejected() {
        let mut layers = Layers::new();
        layers.push(
            Source::CommandLine,
            parse(
                "[dictionary]\nlanguage = \"de_DE\"\n\
                 [options]\nreport-english-variants = true\n",
            ),
        );
        let error = layers.resolve(None).expect_err("must reject variants without English");
        let message = error.to_string();
        assert!(
            message.contains("report-english-variants"),
            "error must name the setting: {message}"
        );
        assert!(
            message.contains("English"),
            "error must mention the language requirement: {message}"
        );
    }

    #[test]
    fn english_variants_disabled_with_non_english_dictionary_resolves() {
        let mut layers = Layers::new();
        layers.push(
            Source::CommandLine,
            parse(
                "[dictionary]\nlanguage = \"de_DE\"\n\
                 [options]\nreport-english-variants = false\n",
            ),
        );
        let resolved = layers.resolve(None);
        assert!(resolved.is_ok(), "disabled variants should succeed: {resolved:?}");
    }
}
