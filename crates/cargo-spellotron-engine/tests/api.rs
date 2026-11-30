// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use cargo_spellotron_engine::{
    Checker, Corpus, Diagnostic, Dictionary, Document, Inheritance, Language, Policy, SegmentKind, Span, SpellingReason, Tokenizer,
    WordList,
};

fn dictionary() -> Dictionary {
    Dictionary::new("SET UTF-8\n", "6\nhello\npolicy\nreads\nsource\nworld\nwrong\n").expect("valid dictionary")
}

#[test]
fn the_supported_surface_checks_a_document_end_to_end() {
    let checker = Checker::builder(dictionary()).build();
    let source = "/// hello wrold\nfn reads_source() {}";
    let found = checker.check(Document::new(Language::Rust, source));

    assert_eq!(found.len(), 1);
    assert_eq!(found[0].word(), "wrold");
    assert_eq!(found[0].span(), Span::new(10, 15));
    assert_eq!(found[0].span().slice(source), Some("wrold"));
    assert_eq!(found[0].kind(), SegmentKind::DocComment);
    assert_eq!(found[0].reason(), SpellingReason::Unknown);
    assert!(found[0].expected().is_none());
    assert!(found[0].suggestions().len() != 0);
    assert!(found[0].is_fixable());
    assert_eq!(found[0].misspelling().word(), "wrold");

    let misspelling = found.into_iter().next().expect("one finding").into_misspelling();
    assert_eq!(misspelling.word(), "wrold");
}

#[test]
fn every_language_checks_extracted_text_end_to_end() {
    const FIXTURES: &[(Language, &str)] = &[
        (Language::C, "// wrold"),
        (Language::Cpp, "// wrold"),
        (Language::CSharp, "// wrold"),
        (Language::Css, "/* wrold */"),
        (Language::Dart, "// wrold"),
        (Language::Dockerfile, "# wrold"),
        (Language::Elixir, "# wrold"),
        (Language::Go, "// wrold"),
        (Language::GraphQL, "# wrold"),
        (Language::Haskell, "-- wrold"),
        (Language::Html, "<!-- wrold -->"),
        (Language::Java, "// wrold"),
        (Language::JavaScript, "// wrold"),
        (Language::Json, "// wrold"),
        (Language::Kotlin, "// wrold"),
        (Language::Lua, "-- wrold"),
        (Language::Makefile, "# wrold"),
        (Language::Markdown, "wrold"),
        (Language::Nix, "# wrold"),
        (Language::Perl, "# wrold"),
        (Language::Php, "// wrold"),
        (Language::PlainText, "wrold"),
        (Language::Protobuf, "// wrold"),
        (Language::Python, "# wrold"),
        (Language::R, "# wrold"),
        (Language::Ruby, "# wrold"),
        (Language::Rust, "// wrold"),
        (Language::Scala, "// wrold"),
        (Language::Scss, "// wrold"),
        (Language::Shell, "# wrold"),
        (Language::Sql, "-- wrold"),
        (Language::Swift, "// wrold"),
        (Language::Toml, "# wrold"),
        (Language::TypeScript, "// wrold"),
        (Language::Vim, "\" wrold"),
        (Language::Xml, "<!-- wrold -->"),
        (Language::Yaml, "# wrold"),
        (Language::Zig, "// wrold"),
    ];

    let checker = Checker::builder(dictionary()).build();

    assert_eq!(FIXTURES.len(), Language::ALL.len());
    for &(language, _) in Language::ALL {
        let source = FIXTURES
            .iter()
            .find_map(|&(fixture_language, source)| (fixture_language == language).then_some(source))
            .unwrap_or_else(|| panic!("no checking fixture for {language}"));
        let found = checker.check_source(language, source);

        assert_eq!(found.len(), 1, "{language} produced {found:?}");
        assert_eq!(found[0].word(), "wrold", "{language}");
        assert_eq!(found[0].span().slice(source), Some("wrold"), "{language}");
    }
}

#[test]
fn a_checker_is_a_cheap_shared_handle() {
    let checker = Checker::builder(dictionary()).build();
    let cloned = checker.clone();

    assert_eq!(
        checker.check_source(Language::PlainText, "hello wrold"),
        cloned.check_source(Language::PlainText, "hello wrold")
    );
}

#[test]
fn path_inference_reads_no_file() {
    let document = Document::from_path("does/not/exist.rs", "/// hello").expect("Rust extension");

    assert_eq!(document.language(), Language::Rust);
    assert_eq!(document.source(), "/// hello");
}

#[test]
fn an_unknown_path_returns_a_typed_error() {
    let error = Document::from_path("LICENSE", "hello").expect_err("unknown language");

    assert!(error.is_unknown_language());
    assert!(error.path().is_some());
}

#[test]
fn flagged_words_and_segment_selection_are_public_policy() {
    let checker = Checker::builder(dictionary())
        .segments([SegmentKind::StringLiteral])
        .replacement("wrong", "right")
        .build();
    let found = checker.check_source(Language::Rust, "/// wrong in documentation\nconst MESSAGE: &str = \"wrong\";");

    assert_eq!(found.len(), 1);
    assert_eq!(found[0].kind(), SegmentKind::StringLiteral);
    assert_eq!(found[0].reason(), SpellingReason::Replacement);
    assert_eq!(found[0].expected(), Some("right"));
}

#[test]
fn every_builder_input_reaches_the_word_engine() {
    let mut allowed = WordList::new();
    allowed.insert("wrold").expect("word list");
    let policy = Policy::builder().allowed_words(allowed).build();

    let mut corpus = Corpus::new();
    corpus.extend_from_text("mistkae,mistake\n").expect("correction corpus");

    let checker = Checker::builder(dictionary())
        .policy(policy)
        .tokenizer(Tokenizer::new().with_split_identifiers(false))
        .corpus(corpus)
        .segments([SegmentKind::Comment])
        .replacements([("wrong", "right")])
        .honor_suppressions(false)
        .build();
    let source = "// wrold mistkae Wrong  spellotron:ignore";
    let found = checker.check_source(Language::Rust, source);

    assert!(checker.word_checker().policy().allowed_words().contains("wrold"));
    assert!(found.iter().all(|diagnostic| diagnostic.word() != "wrold"));
    assert!(found.iter().any(|diagnostic| diagnostic.reason() == SpellingReason::Correction));
    assert!(found.iter().any(|diagnostic| {
        diagnostic.word() == "Wrong" && diagnostic.reason() == SpellingReason::Replacement && diagnostic.expected() == Some("right")
    }));
}

#[test]
fn direct_dictionary_construction_returns_a_working_checker() {
    let checker = Checker::from_dictionary("SET UTF-8\n", "3\nhello\nreads\nworld\n").expect("dictionary");

    assert_eq!(checker.check_source(Language::PlainText, "hello wrold").len(), 1);
}

#[test]
fn a_dictionary_error_preserves_its_source() {
    use core::error::Error as _;

    let error = Checker::from_dictionary("not an affix file", "not a dictionary").expect_err("invalid dictionary");

    assert!(error.is_dictionary());
    assert!(!error.is_unknown_language());
    assert_ne!(error.to_string(), "");
    assert!(error.source().is_some());
    assert!(error.path().is_none());
    let _captured = error.backtrace();
}

#[test]
fn an_unknown_language_names_its_path_without_a_source() {
    use core::error::Error as _;
    use std::path::PathBuf;

    let error = Document::from_path("LICENSE", "hello").expect_err("unknown language");

    assert_eq!(error.to_string(), "cannot determine the source language for `LICENSE`");
    assert!(error.is_unknown_language());
    assert!(!error.is_dictionary());
    assert!(error.source().is_none());
    assert_eq!(error.path(), Some(PathBuf::from("LICENSE").as_path()));
    let _captured = error.backtrace();
}

#[test]
fn suggestions_are_gathered_from_every_source_before_the_limit_applies() {
    let aff = "SET UTF-8\n";
    let first = "1\ncolor\n";
    let second = "1\ncolour\n";
    let dictionary = Dictionary::new(aff, first).expect("first").and(aff, second).expect("second");

    let mut suggestions = Vec::new();
    dictionary.suggest("colur", 5, &mut suggestions);

    assert!(suggestions.iter().any(|word| word == "color"), "{suggestions:?}");
    assert!(suggestions.iter().any(|word| word == "colour"), "{suggestions:?}");
}

#[test]
fn suggestions_from_several_sources_are_deduplicated_and_bounded_by_the_limit() {
    let aff = "SET UTF-8\n";
    let words = "3\nhello\nworld\nwould\n";
    let dictionary = Dictionary::new(aff, words).expect("first").and(aff, words).expect("second");

    let mut suggestions = Vec::new();
    dictionary.suggest("wrold", 2, &mut suggestions);

    assert!(suggestions.len() <= 2, "the union is bounded by the limit: {suggestions:?}");
    let mut unique = suggestions.clone();
    unique.sort();
    unique.dedup();
    assert_eq!(unique.len(), suggestions.len(), "no suggestion repeats: {suggestions:?}");
}

/// An affix file with one suffix flag, `G`, that appends `ing` to a stem.
const SUFFIX_AFF: &str = "SET UTF-8\nSFX G Y 1\nSFX G 0 ing .\n";

#[test]
fn a_word_inherits_the_inflections_of_its_model() {
    let mut dictionary = Dictionary::new(SUFFIX_AFF, "1\nwalk/G\n").expect("dictionary");
    assert!(dictionary.check("walking"));
    assert!(!dictionary.check("brandname"));

    let outcome = dictionary.accept_inflections_of("brandname", "walk", None).expect("accepted");

    assert_eq!(outcome, Inheritance::Accepted);
    assert!(dictionary.check("brandname"));
    assert!(dictionary.check("brandnameing"), "the model's suffix is generated");
    assert!(!dictionary.check("brandnamed"), "only the model's own rules, nothing else");
}

#[test]
fn an_unknown_model_is_reported_rather_than_applied() {
    let mut dictionary = Dictionary::new(SUFFIX_AFF, "1\nwalk/G\n").expect("dictionary");

    assert_eq!(
        dictionary.accept_inflections_of("x", "nope", None).expect("resolved"),
        Inheritance::UnknownModel
    );
    assert!(!dictionary.check("x"));
}

#[test]
fn a_model_known_differently_by_two_sources_is_ambiguous_until_one_is_named() {
    let mut dictionary = Dictionary::new_labeled(SUFFIX_AFF, "1\nwalk/G\n", "en_US")
        .expect("first")
        .and_labeled(SUFFIX_AFF, "1\nwalk\n", "en_GB")
        .expect("second");

    match dictionary.clone().accept_inflections_of("x", "walk", None).expect("resolved") {
        Inheritance::Ambiguous { sources } => assert_eq!(sources, ["en_US", "en_GB"]),
        other => panic!("expected ambiguity, got {other:?}"),
    }

    assert_eq!(
        dictionary.accept_inflections_of("x", "walk", Some("en_US")).expect("resolved"),
        Inheritance::Accepted
    );
    assert!(dictionary.check("xing"), "the named source's suffix is inherited");
}

#[test]
fn a_model_the_two_sources_agree_on_is_not_ambiguous() {
    let mut dictionary = Dictionary::new_labeled(SUFFIX_AFF, "1\nwalk/G\n", "en_US")
        .expect("first")
        .and_labeled(SUFFIX_AFF, "1\nwalk/G\n", "en_GB")
        .expect("second");

    assert_eq!(
        dictionary.accept_inflections_of("x", "walk", None).expect("resolved"),
        Inheritance::Accepted
    );
    assert!(dictionary.check("xing"));
}

#[test]
fn default_builder_honors_ignore_directives_without_disabling_ordinary_checks() {
    let checker = Checker::builder(dictionary()).build();
    assert_eq!(
        checker.check_source(Language::Rust, "// wrold spellotron:ignore"),
        [] as [Diagnostic; 0]
    );
    let found = checker.check_source(Language::Rust, "// wrold");
    assert_eq!(found.iter().map(Diagnostic::word).collect::<Vec<_>>(), ["wrold"]);
}

#[test]
fn default_suggestion_budget_truncates_a_larger_real_dictionary_answer() {
    let dictionary = Dictionary::new(
        "SET UTF-8\nTRY abcdefghijklmnopqrstuvwxyz\n",
        "8\nbat\nrat\nmat\nhat\nsat\nfat\npat\nvat\n",
    )
    .expect("dictionary with several equally close substitutions");
    let mut all = Vec::new();
    dictionary.suggest("cat", 32, &mut all);
    assert!(
        all.len() >= 7,
        "the fixture must exercise both sides of the default budget: {all:?}"
    );
    let checker = Checker::builder(dictionary).build();
    let found = checker.check_source(Language::PlainText, "cat");
    assert_eq!(found.len(), 1);
    assert_eq!(
        found[0].suggestions().collect::<Vec<_>>(),
        all.iter().take(5).map(String::as_str).collect::<Vec<_>>()
    );
}
