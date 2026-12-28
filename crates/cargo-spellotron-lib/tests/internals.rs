// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Tests written against what the crate exposes.

mod builtin {
    use cargo_spellotron_engine::{Corpus, WordList};
    use cargo_spellotron_lib::builtin::{CORRECTIONS, LISTS, list, names};

    #[test]
    fn the_bundled_corpus_parses_and_knows_a_misspelling_everyone_makes() {
        // It ships in the binary, so a malformed line is a mistake nobody can work around, and a
        // corpus that parsed but held nothing would be a silent one.
        let mut corpus = Corpus::new();

        corpus.extend_from_text(CORRECTIONS).expect("the bundled corpus must parse");

        assert_eq!(corpus.corrections("recieve").as_deref(), Some(["receive".to_string()].as_slice()));
        assert!(corpus.len() > 10_000, "the bundled corpus holds {} entries", corpus.len());
    }

    #[test]
    fn every_bundled_list_is_a_valid_word_list() {
        // These ship in the binary, so a malformed one is a mistake nobody can work around.
        for &(name, words) in LISTS {
            let mut parsed = WordList::new();

            let result = parsed.extend_from_text(words);
            assert!(result.is_ok(), "{name} must parse: {:?}", result.err());

            assert!(parsed.contains("mmap") || !parsed.is_empty(), "{name} must hold words");
        }
    }

    #[test]
    fn an_unknown_custom_vocabulary_is_no_list_at_all() {
        assert!(list("nothing-like-this").is_none());
        assert!(list("rust").is_some());
    }

    #[test]
    fn the_names_are_offered_in_the_order_they_are_listed() {
        assert_eq!(
            names(),
            vec!["code", "csharp", "go", "javascript", "ops", "python", "rust", "typescript", "web"]
        );
    }

    #[test]
    fn the_rust_list_holds_the_words_a_rust_project_writes() {
        let mut parsed = WordList::new();
        parsed.extend_from_text(list("rust").expect("bundled")).expect("parses");

        assert!(parsed.contains("impl"));
        assert!(parsed.contains("deserialize"));
    }

    #[test]
    fn every_language_vocabulary_holds_a_distinctive_term() {
        for (name, term) in [
            ("csharp", "roslyn"),
            ("go", "goroutine"),
            ("javascript", "ecmascript"),
            ("typescript", "keyof"),
            ("python", "pyproject"),
        ] {
            let mut parsed = WordList::new();
            parsed.extend_from_text(list(name).expect("domain vocabulary")).expect("parses");

            assert!(parsed.contains(term), "{name} must contain {term}");
        }
    }
}

mod engine {
    use std::fs;

    use camino::Utf8PathBuf;
    use cargo_spellotron_engine::SpellingReason;
    use cargo_spellotron_lib::Error;
    use cargo_spellotron_lib::config::{Config, Layers, Source, parse};
    use cargo_spellotron_lib::engine::build;
    use tempfile::TempDir;

    const AFF: &str = "SET UTF-8\n";
    const DIC: &str = "2\nhello\nworld\n";

    /// A configuration pointing at a throwaway dictionary, plus the directory holding it.
    fn fixture() -> (TempDir, Utf8PathBuf, Config) {
        let guard = TempDir::new().expect("a temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("a UTF-8 path");

        fs::write(root.join("en_US.aff"), AFF).expect("written");
        fs::write(root.join("en_US.dic"), DIC).expect("written");

        let config = Config {
            search_paths: vec![Utf8PathBuf::from(".")],
            // Isolate these tests to the fixture dictionary: F2 would otherwise union the embedded
            // English dictionary in, and these tests are about the pair they wrote themselves.
            use_builtin_english_dictionary: false,
            ..Config::default()
        };

        (guard, root, config)
    }

    #[test]
    fn a_built_checker_uses_the_configured_dictionary() {
        let (_guard, root, config) = fixture();

        let checker = build(&config, &root).expect("builds");

        assert!(checker.accepts("hello"));
        assert!(!checker.accepts("wrold"));
    }

    #[test]
    fn the_bundled_corpus_is_consulted_by_default() {
        let (_guard, root, config) = fixture();

        let checker = build(&config, &root).expect("builds");
        let found = checker.check("recieve");

        assert_eq!(found.len(), 1);
        assert_eq!(found[0].reason(), SpellingReason::Correction);
        assert_eq!(found[0].expected(), Some("receive"));
    }

    #[test]
    fn the_bundled_corpus_can_be_left_out() {
        let (_guard, root, mut config) = fixture();
        config.use_builtin_english_corrections = false;

        let checker = build(&config, &root).expect("builds");
        let found = checker.check("recieve");

        assert_eq!(found.len(), 1);
        assert_eq!(
            found[0].reason(),
            SpellingReason::Unknown,
            "nothing but the dictionary is left to ask"
        );
    }

    /// A configuration for one language, checking against a dictionary of the given stems.
    fn regional_fixture(language: &str, stems: &[&str]) -> (TempDir, Utf8PathBuf, Config) {
        let guard = TempDir::new().expect("a temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("a UTF-8 path");

        let dic = format!("{}\n{}\n", stems.len(), stems.join("\n"));
        fs::write(root.join(format!("{language}.aff")), AFF).expect("affix");
        fs::write(root.join(format!("{language}.dic")), dic).expect("dictionary");

        let config = Config {
            languages: vec![language.to_owned()],
            search_paths: vec![Utf8PathBuf::from(".")],
            use_builtin_english_dictionary: false,
            ..Config::default()
        };

        (guard, root, config)
    }

    #[test]
    fn a_regional_correction_follows_the_configured_english_locale() {
        // British English knows `colour`, so a run configured for it corrects `color` to `colour`;
        // American English, the other way about. The corpus recognizes the typo either way — the
        // locale decides the target.
        let (_gb_guard, gb_root, gb_config) = regional_fixture("en_GB", &["colour", "the"]);
        let british = build(&gb_config, &gb_root).expect("builds");
        let found = british.check("color");
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].reason(), SpellingReason::Correction);
        assert_eq!(found[0].expected(), Some("colour"));

        let (_us_guard, us_root, us_config) = regional_fixture("en_US", &["color", "the"]);
        let american = build(&us_config, &us_root).expect("builds");
        let found = american.check("colour");
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].reason(), SpellingReason::Correction);
        assert_eq!(found[0].expected(), Some("color"));
    }

    #[test]
    fn canadian_and_australian_locales_pick_their_own_regional_spellings() {
        // Canada keeps British `colour` but American `organize`; Australia follows British on both.
        let (_ca_guard, ca_root, ca_config) = regional_fixture("en_CA", &["colour", "organize", "the"]);
        let canadian = build(&ca_config, &ca_root).expect("builds");
        assert_eq!(canadian.check("color")[0].expected(), Some("colour"));
        assert_eq!(canadian.check("organise")[0].expected(), Some("organize"));

        let (_au_guard, au_root, au_config) = regional_fixture("en_AU", &["colour", "organise", "the"]);
        let australian = build(&au_config, &au_root).expect("builds");
        assert_eq!(australian.check("color")[0].expected(), Some("colour"));
        assert_eq!(australian.check("organize")[0].expected(), Some("organise"));
    }

    #[test]
    fn a_non_english_run_does_not_consult_the_english_corpus() {
        // German only: `recieve` is unknown to the dictionary, and the English corpus that would
        // otherwise correct it is never loaded beside a run with no English dictionary.
        let (_guard, root, config) = regional_fixture("de_DE", &["haus", "und"]);

        let checker = build(&config, &root).expect("builds");
        let found = checker.check("recieve");

        assert_eq!(found.len(), 1);
        assert_eq!(
            found[0].reason(),
            SpellingReason::Unknown,
            "the English corpus is not consulted for a non-English run"
        );
    }

    /// An affix file whose one suffix flag, `G`, appends `ing` to a stem.
    const SUFFIX_AFF: &str = "SET UTF-8\nSFX G Y 1\nSFX G 0 ing .\n";

    /// A project checking against a dictionary with morphology, plus a word file.
    fn morphology_project(dics: &[(&str, &str, &str)], languages: &[&str], word_file: &str) -> (TempDir, Utf8PathBuf, Config) {
        let guard = TempDir::new().expect("a temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("a UTF-8 path");

        for (language, aff, dic) in dics {
            fs::write(root.join(format!("{language}.aff")), aff).expect("affix");
            fs::write(root.join(format!("{language}.dic")), dic).expect("dictionary");
        }
        fs::write(root.join("words.txt"), word_file).expect("word file");

        let config = Config {
            languages: languages.iter().map(|&language| language.to_owned()).collect(),
            search_paths: vec![Utf8PathBuf::from(".")],
            use_builtin_english_dictionary: false,
            word_files: vec![Utf8PathBuf::from("words.txt")],
            ..Config::default()
        };

        (guard, root, config)
    }

    #[test]
    fn a_word_list_entry_inherits_the_inflections_of_its_model() {
        let (_guard, root, config) = morphology_project(&[("en_US", SUFFIX_AFF, "2\nwalk/G\nthe\n")], &["en_US"], "frobnicate > walk\n");

        let checker = build(&config, &root).expect("builds");

        assert!(checker.accepts("frobnicate"), "the accepted word itself");
        assert!(checker.accepts("frobnicateing"), "the model's own suffix is generated");
        assert!(!checker.accepts("frobnicated"), "only the model's rules, not arbitrary affixes");
    }

    #[test]
    fn plain_word_list_entries_are_unchanged_beside_model_entries() {
        let (_guard, root, config) = morphology_project(
            &[("en_US", SUFFIX_AFF, "2\nwalk/G\nthe\n")],
            &["en_US"],
            "# a comment\nSpellotron\nfrobnicate > walk\n",
        );

        let checker = build(&config, &root).expect("builds");

        assert!(checker.accepts("Spellotron"), "a plain capitalized entry keeps its exact-case rule");
        assert!(checker.accepts("frobnicateing"), "beside a model entry");
    }

    #[test]
    fn an_unknown_model_fails_configuration_loading_by_name() {
        let (_guard, root, config) = morphology_project(&[("en_US", SUFFIX_AFF, "2\nwalk/G\nthe\n")], &["en_US"], "widget > nonesuch\n");

        let error = build(&config, &root).expect_err("an unknown model is a configuration error");

        assert!(
            matches!(&error, Error::Config { detail, .. } if detail.contains("line 1") && detail.contains("nonesuch")),
            "{error}"
        );
    }

    #[test]
    fn a_malformed_model_entry_is_rejected() {
        let (_guard, root, config) = morphology_project(&[("en_US", SUFFIX_AFF, "2\nwalk/G\nthe\n")], &["en_US"], "two words > walk\n");

        let error = build(&config, &root).expect_err("a multi-token accepted word is invalid");

        assert!(
            matches!(&error, Error::Config { detail, .. } if detail.contains("one non-whitespace token")),
            "{error}"
        );
    }

    #[test]
    fn an_ambiguous_model_must_be_pinned_to_a_language() {
        let dics = [("en_US", SUFFIX_AFF, "1\nwalk/G\n"), ("de_DE", "SET UTF-8\n", "1\nwalk\n")];

        let (_guard, root, config) = morphology_project(&dics, &["en_US", "de_DE"], "widget > walk\n");
        let error = build(&config, &root).expect_err("a model two dictionaries know is ambiguous");
        assert!(
            matches!(&error, Error::Config { detail, .. } if detail.contains("more than one dictionary")),
            "{error}"
        );

        let (_pinned_guard, pinned_root, pinned_config) = morphology_project(&dics, &["en_US", "de_DE"], "widget > walk@en_US\n");
        let checker = build(&pinned_config, &pinned_root).expect("the pinned model resolves");
        assert!(checker.accepts("widget"));
        assert!(checker.accepts("widgeting"), "the en_US model's suffix is inherited");
    }

    #[test]
    fn a_projects_own_corrections_are_loaded_after_the_bundled_ones() {
        let (_guard, root, mut config) = fixture();
        fs::write(
            root.join("ours.csv"),
            "recieve,retrieve
qiuck,quick
",
        )
        .expect("written");
        config.correction_files = vec![Utf8PathBuf::from("ours.csv")];

        let checker = build(&config, &root).expect("builds");

        assert_eq!(checker.check("recieve")[0].expected(), Some("retrieve"), "the project disagrees");
        assert_eq!(checker.check("qiuck")[0].expected(), Some("quick"));
    }

    #[test]
    fn corrections_are_loaded_after_correction_files() {
        let (_guard, root, mut config) = fixture();
        fs::write(root.join("ours.csv"), "recieve,retrieve\n").expect("written");
        config.correction_files = vec![Utf8PathBuf::from("ours.csv")];
        let _previous = config
            .corrections
            .insert(String::from("recieve"), vec![String::from("receive"), String::from("receiver")]);

        let checker = build(&config, &root).expect("builds");
        let found = checker.check("recieve");

        assert_eq!(found[0].suggestions().collect::<Vec<_>>(), ["receive", "receiver"]);
    }

    #[test]
    fn malformed_corrections_name_the_setting() {
        let (_guard, root, mut config) = fixture();
        let _previous = config.corrections.insert(String::from("recieve"), Vec::new());

        let error = build(&config, &root).expect_err("a typo with no correction is invalid");

        assert!(matches!(&error, Error::Setting { key, .. } if key == "vocabulary.corrections"));
    }

    #[test]
    fn a_corrections_file_that_is_not_there_is_reported_by_name() {
        let (_guard, root, mut config) = fixture();
        config.correction_files = vec![Utf8PathBuf::from("missing.csv")];

        let error = build(&config, &root).expect_err("a named file that is absent is a mistake");

        assert!(matches!(error, Error::Io { .. }), "{error}");
        assert!(error.to_string().contains("missing.csv"), "{error}");
    }

    #[test]
    fn a_corrections_file_that_is_not_a_corpus_is_reported_by_name() {
        let (_guard, root, mut config) = fixture();
        fs::write(
            root.join("ours.csv"),
            "recieve
",
        )
        .expect("written");
        config.correction_files = vec![Utf8PathBuf::from("ours.csv")];

        let error = build(&config, &root).expect_err("an entry with no correction is a mistake");

        assert!(matches!(error, Error::Config { .. }), "{error}");
        assert!(error.to_string().contains("ours.csv"), "{error}");
        assert!(error.to_string().contains("line 1"), "{error}");
        assert!(!error.to_string().contains("recieve"), "{error}");
    }

    #[test]
    fn words_are_accepted() {
        let (_guard, root, mut config) = fixture();
        config.words = vec![String::from("wrold")];

        let checker = build(&config, &root).expect("builds");

        assert!(checker.accepts("wrold"));
    }

    #[test]
    fn word_list_files_are_loaded() {
        let (_guard, root, mut config) = fixture();
        fs::write(root.join("project.words"), "# ours\nspellotron\n").expect("written");
        config.word_files = vec![Utf8PathBuf::from("project.words")];

        let checker = build(&config, &root).expect("builds");

        assert!(checker.accepts("spellotron"));
    }

    #[test]
    fn relative_paths_are_resolved_against_the_configuration_not_the_working_directory() {
        // The tool is normally run from a subdirectory, so resolving against the working directory
        // would make a project's own word list disappear depending on where you stood.
        let (_guard, root, mut config) = fixture();
        fs::write(root.join("project.words"), "spellotron\n").expect("written");
        config.word_files = vec![Utf8PathBuf::from("project.words")];

        let inside = root.join("crates").join("thing");
        fs::create_dir_all(&inside).expect("created");

        let checker = build(&config, &root).expect("builds");

        assert!(checker.accepts("spellotron"));
    }

    #[test]
    fn a_custom_vocabulary_is_loaded_from_the_binary() {
        let (_guard, root, mut config) = fixture();
        config.domain_vocabularies = vec![String::from("rust")];

        let checker = build(&config, &root).expect("builds");

        assert!(checker.accepts("impl"));
        assert!(!checker.accepts("kubectl"), "a topic nobody asked for must not come with it");
    }

    #[test]
    fn domain_vocabularies_and_word_list_paths_are_resolved_separately() {
        let mut layers = Layers::new();
        layers.push(
            Source::Project(Utf8PathBuf::from("/project/spellotron.toml")),
            parse(
                camino::Utf8Path::new("spellotron.toml"),
                "[vocabulary]\nword-files = [\"words.txt\"]\ndomain-vocabularies = [\"rust\"]\n",
            )
            .expect("parses"),
        );

        let config = layers.resolve(None).expect("resolves").config;

        assert_eq!(config.domain_vocabularies, ["rust"]);
        assert_eq!(config.word_files, [Utf8PathBuf::from("/project/words.txt")]);
    }

    #[test]
    fn an_at_prefixed_word_list_is_an_ordinary_path() {
        let mut layers = Layers::new();
        layers.push(
            Source::Project(Utf8PathBuf::from("/project/spellotron.toml")),
            parse(camino::Utf8Path::new("spellotron.toml"), "[vocabulary]\nword-files = [\"@rust\"]\n").expect("parses"),
        );

        let config = layers.resolve(None).expect("resolves").config;

        assert_eq!(config.word_files, [Utf8PathBuf::from("/project/@rust")]);
        assert_eq!(config.domain_vocabularies, [] as [std::string::String; 0]);
    }

    #[test]
    fn an_unknown_custom_vocabulary_says_which_ones_are_available() {
        let (_guard, root, mut config) = fixture();
        config.domain_vocabularies = vec![String::from("klingon")];

        let error = build(&config, &root).expect_err("there is no such list");

        assert!(
            matches!(&error, Error::Setting { key, .. } if key == "vocabulary.domain-vocabularies"),
            "{error}"
        );
        assert!(error.to_string().contains("rust"), "{error}");
    }

    #[test]
    fn a_missing_word_list_is_reported_by_name() {
        let (_guard, root, mut config) = fixture();
        config.word_files = vec![Utf8PathBuf::from("absent.words")];

        let error = build(&config, &root).expect_err("a missing word list is an error");

        assert!(matches!(error, Error::Io { .. }));
        assert!(error.to_string().contains("absent.words"), "{error}");
    }

    #[test]
    fn an_inline_word_holding_a_phrase_names_the_setting_it_came_from() {
        // The same entry from a word list names the file; from `vocabulary.words` there is no file
        // to name, and a message that pointed at one would send the user looking in the wrong place.
        let (_guard, root, mut config) = fixture();
        config.words = vec![String::from("two words")];

        let error = build(&config, &root).expect_err("a phrase is not a word");

        assert!(matches!(&error, Error::Setting { key, .. } if key == "vocabulary.words"), "{error}");
    }

    #[test]
    fn a_word_list_holding_a_phrase_names_the_file() {
        let (_guard, root, mut config) = fixture();
        fs::write(root.join("project.words"), "two words\n").expect("written");
        config.word_files = vec![Utf8PathBuf::from("project.words")];

        let error = build(&config, &root).expect_err("a phrase is not a word");

        assert!(matches!(error, Error::Config { .. }));
        assert!(error.to_string().contains("project.words"), "{error}");
        assert!(error.to_string().contains("line 1"), "{error}");
        assert!(!error.to_string().contains("two words"), "{error}");
    }

    #[test]
    fn a_missing_dictionary_says_where_it_looked() {
        let (_guard, root, mut config) = fixture();
        config.languages = vec![String::from("xx_YY")];

        let error = build(&config, &root).expect_err("no such dictionary");

        assert!(matches!(error, Error::DictionaryNotFound { .. }));
        assert!(error.to_string().contains("xx_YY"), "{error}");
    }

    #[test]
    fn every_configured_language_is_loaded() {
        let (_guard, root, mut config) = fixture();
        fs::write(root.join("de_DE.aff"), AFF).expect("written");
        fs::write(root.join("de_DE.dic"), "1\nhaus\n").expect("written");
        config.languages = vec![String::from("en_US"), String::from("de_DE")];

        let checker = build(&config, &root).expect("builds");

        assert_eq!(checker.dictionary().languages(), 2);
        assert!(checker.accepts("hello"));
        assert!(checker.accepts("haus"));
        assert!(!checker.accepts("wrold"));
    }

    #[test]
    fn a_language_that_is_missing_fails_the_build_even_when_the_others_were_found() {
        // Carrying on with what loaded would turn a typo in one language name into a silent
        // downgrade to monolingual checking, whose only symptom is a page of false positives.
        let (_guard, root, mut config) = fixture();
        config.languages = vec![String::from("en_US"), String::from("xx_YY")];

        let error = build(&config, &root).expect_err("a missing language is an error");

        assert!(matches!(error, Error::DictionaryNotFound { .. }));
        assert!(error.to_string().contains("xx_YY"), "{error}");
    }

    #[test]
    fn a_configuration_with_no_language_at_all_is_reported_rather_than_panicking() {
        let (_guard, root, mut config) = fixture();
        config.languages = Vec::new();

        let error = build(&config, &root).expect_err("no language is an error");

        assert!(matches!(error, Error::Setting { .. }), "{error}");
    }

    #[test]
    fn the_configured_policy_reaches_the_checker() {
        let (_guard, root, mut config) = fixture();
        config.min_length = 9;

        let checker = build(&config, &root).expect("builds");

        assert_eq!(checker.policy().minimum_word_length(), 9);
    }
}

mod variants {
    use std::fs;

    use camino::Utf8PathBuf;
    use cargo_spellotron_engine::{Dictionary, Policy, WordChecker};
    use cargo_spellotron_lib::config::Config;
    use cargo_spellotron_lib::profile::Fixed;
    use cargo_spellotron_lib::variants::{Variants, key};
    use cargo_spellotron_lib::vocabulary::Vocabulary;
    use tempfile::TempDir;

    const AFF: &str = "SET UTF-8\n";
    const DIC: &str = "1\nthe\n";

    /// A vocabulary counted over one plain text file holding `text`.
    fn counted(text: &str) -> (TempDir, Vocabulary) {
        let guard = TempDir::new().expect("a temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("a UTF-8 path");
        let path = root.join("a.txt");

        fs::write(&path, text).expect("written");

        let dictionary = Dictionary::new(AFF, DIC).expect("a dictionary");
        let profile = Fixed::new(Config::default(), WordChecker::new(dictionary, Policy::default()));
        let config = Config::default();

        (guard, Vocabulary::collect(&profile, &[path], 1, &config))
    }

    #[test]
    fn the_two_spellings_of_a_word_reduce_to_one_key() {
        for (left, right) in [
            ("normalise", "normalize"),
            ("normalisation", "normalization"),
            ("normalised", "normalized"),
            ("normalising", "normalizing"),
            ("normalises", "normalizes"),
            ("colour", "color"),
            ("colours", "colors"),
            ("coloured", "colored"),
            ("colouring", "coloring"),
            ("centre", "center"),
            ("centres", "centers"),
            ("defence", "defense"),
            ("defences", "defenses"),
            ("catalogue", "catalog"),
            ("catalogues", "catalogs"),
            ("cancelled", "canceled"),
            ("travelling", "traveling"),
            ("modeller", "modeler"),
            ("labellers", "labelers"),
            ("colourisations", "colorizations"),
        ] {
            assert_eq!(key(left), key(right), "{left} and {right} are one word");
        }
    }

    #[test]
    fn two_words_that_are_not_two_spellings_keep_their_own_keys() {
        assert_ne!(key("parser"), key("parse"));
        assert_ne!(key("our"), key("or"), "a short word is not the tail of a longer one");
        assert_ne!(key("re"), key("er"));
        assert_eq!(key("checker"), "checker", "a word no rule touches is its own key");
    }

    #[test]
    fn the_spelling_the_project_uses_more_is_the_one_it_prefers() {
        let (_guard, vocabulary) = counted("normalize normalize normalize the normalise\n");
        let variants = Variants::new(&vocabulary);

        let preferred = variants.preferred("normalise").expect("the minority spelling");

        assert_eq!(preferred.word, "normalize");
        assert_eq!(preferred.count, 3);
        assert_eq!(preferred.first.line, 1);
        assert!(preferred.first.path.ends_with("a.txt"));
        assert_eq!(variants.preferred("normalize"), None, "the majority is not a finding");
        assert_eq!(variants.preferred("the"), None, "a word with one spelling is not a pair");
    }

    #[test]
    fn an_exact_tie_is_settled_the_same_way_on_every_run() {
        let (_guard, vocabulary) = counted("normalise normalize\n");

        for _attempt in 0..8 {
            let variants = Variants::new(&vocabulary);

            assert_eq!(
                variants.preferred("normalize").map(|preferred| preferred.word.as_str()),
                Some("normalise"),
                "alphabetical, rather than whichever the table happened to yield first"
            );
        }
    }

    #[test]
    fn a_tree_that_spells_everything_one_way_has_nothing_to_say() {
        let (_guard, vocabulary) = counted("normalize normalize the\n");

        assert!(Variants::new(&vocabulary).is_empty());
    }
}
