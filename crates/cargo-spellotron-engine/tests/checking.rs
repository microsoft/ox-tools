// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Tests exercising the crate's public API.

mod checker {
    use cargo_spellotron_engine::{
        Corpus, Dictionary, Misspelling, Policy, Span, SpellingReason, Tokenizer, Verdict, WordChecker, WordList,
    };

    const AFF: &str = "SET UTF-8\nTRY esianrtolcdugmphbyfvkwzESIANRTOLCDUGMPHBYFVKWZ'\n";
    const DIC: &str = "9\nparser\nparse\nfile\nreads\nread\nname\njob\nthe\na\n";

    fn checker() -> WordChecker {
        let dictionary = Dictionary::new(AFF, DIC).expect("the fixture dictionary is valid");
        WordChecker::new(dictionary, Policy::default())
    }

    fn with_corpus(text: &'static str) -> WordChecker {
        let mut corpus = Corpus::new();
        corpus.extend_from_text(text).expect("the fixture corpus parses");

        checker().with_corpus(corpus)
    }

    fn policy_allowing(entries: &str) -> Policy {
        let mut allowed = WordList::new();
        allowed.extend_from_text(entries).expect("the fixture word list parses");
        Policy::builder().allowed_words(allowed).build()
    }

    #[test]
    fn every_rule_that_can_decide_a_word_is_named_when_one_does() {
        let policy = policy_allowing("mmap");
        let mut corpus = Corpus::new();
        corpus.extend_from_text("parsre,parser\n").expect("the fixture corpus parses");

        let checker = WordChecker::new(Dictionary::new(AFF, DIC).expect("valid"), policy).with_corpus(corpus);

        assert_eq!(checker.explain("ab"), Verdict::TooShort { min_length: 3 });
        assert_eq!(checker.explain("HTTP"), Verdict::AllCaps);
        assert_eq!(checker.explain("utf8"), Verdict::HasDigit);
        assert_eq!(checker.explain("mmap"), Verdict::Allowed);
        assert_eq!(checker.explain("parser"), Verdict::Known);
        assert_eq!(
            checker.explain("parsre"),
            Verdict::KnownMisspelling {
                corrections: vec![String::from("parser")]
            }
        );
        assert!(matches!(checker.explain("zzzql"), Verdict::Unknown { .. }));
    }

    #[test]
    fn a_word_known_only_in_another_casing_is_explained_as_that() {
        let policy = policy_allowing("MacOS");

        let checker = WordChecker::new(Dictionary::new(AFF, DIC).expect("valid"), policy);

        assert_eq!(
            checker.explain("macos"),
            Verdict::Miscapitalized {
                expected: String::from("MacOS")
            }
        );
    }

    #[test]
    fn an_explanation_agrees_with_what_a_check_would_do() {
        // The two walk the same rules in the same order, and the whole value of an explanation is
        // that it describes the run rather than an idealized one. If these ever disagree the
        // command built on this is lying.
        let policy = policy_allowing("mmap");
        let mut corpus = Corpus::new();
        corpus.extend_from_text("parsre,parser\n").expect("the fixture corpus parses");

        let checker = WordChecker::new(Dictionary::new(AFF, DIC).expect("valid"), policy).with_corpus(corpus);

        for word in ["ab", "HTTP", "utf8", "mmap", "parser", "parsre", "zzzql", "Parser"] {
            let verdict = checker.explain(word);
            let reported = !checker.check(word).is_empty();

            assert_eq!(
                verdict.is_accepted(),
                !reported,
                "`{word}` was explained as {verdict:?} and checked as reported={reported}"
            );
        }
    }

    #[test]
    fn a_word_the_corpus_knows_is_reported_as_the_typo_it_is() {
        let checker = with_corpus("fiel,file\n");

        let found = checker.check("the fiel");

        assert_eq!(found.len(), 1);
        assert_eq!(found[0].word(), "fiel");
        assert_eq!(found[0].reason(), SpellingReason::Correction);
        assert_eq!(found[0].expected(), Some("file"));
    }

    #[test]
    fn a_corpus_is_never_asked_about_a_word_the_dictionary_accepts() {
        // The entry claims `parse` is a typo, and it must make no difference: consulting the
        // corpus first is how a checker starts reporting correct prose.
        let checker = with_corpus("parse,parser\n");

        assert_eq!(checker.check("parse the file"), [] as [cargo_spellotron_engine::Misspelling; 0]);
    }

    #[test]
    fn a_word_the_corpus_does_not_know_still_gets_the_dictionaries_guesses() {
        let checker = with_corpus("recieve,receive\n");

        let found = checker.check("the fiel");

        assert_eq!(found.len(), 1);
        assert_eq!(found[0].reason(), SpellingReason::Unknown);
        assert!(found[0].suggestions().len() > 0, "the fixture suggests for `fiel`");
    }

    #[test]
    fn a_checker_is_created_with_no_corpus_at_all() {
        assert!(checker().corpus().is_empty());
    }

    #[test]
    fn a_cached_suggestion_is_the_same_one_that_was_generated() {
        // The cache must be invisible. If the second ask ever differed from the first, the tool
        // would give different advice for the same word depending on where in the file it sat.
        let checker = checker();

        let mut first = Vec::new();
        checker.suggest_into("fiel", &mut first);

        let mut second = Vec::new();
        checker.suggest_into("fiel", &mut second);

        assert_eq!(first, second);
        assert!(!first.is_empty(), "the fixture is meant to suggest something for `fiel`");
    }

    #[test]
    fn cached_suggestions_match_direct_dictionary_generation() {
        let checker = checker();

        for word in ["fiel", "nmae", "parsr", "zzzz"] {
            let mut direct = Vec::new();
            checker
                .dictionary()
                .suggest(word, checker.policy().maximum_suggestions(), &mut direct);

            let mut through_cache = Vec::new();
            checker.suggest_into(word, &mut through_cache);

            assert_eq!(through_cache, direct, "suggestions differed for `{word}`");
        }
    }

    #[test]
    fn a_cached_answer_is_not_handed_out_for_a_different_word() {
        let checker = checker();

        let mut fiel = Vec::new();
        checker.suggest_into("fiel", &mut fiel);

        let mut nmae = Vec::new();
        checker.suggest_into("nmae", &mut nmae);

        assert!(nmae.iter().any(|s| s == "name"), "{nmae:?}");
        assert!(!nmae.iter().any(|s| s == "file"), "{nmae:?}");
    }

    #[test]
    fn suggesting_appends_rather_than_replacing() {
        let checker = checker();
        let mut out = vec![String::from("kept")];

        checker.suggest_into("fiel", &mut out);

        assert_eq!(out.first().map(String::as_str), Some("kept"));
        assert!(out.len() > 1, "{out:?}");
    }

    #[test]
    fn a_zero_limit_suggests_nothing_and_caches_nothing() {
        let checker = WordChecker::new(
            Dictionary::new(AFF, DIC).expect("the fixture dictionary is valid"),
            Policy::builder().maximum_suggestions(0).build(),
        );
        let mut out = Vec::new();

        checker.suggest_into("fiel", &mut out);

        assert_eq!(out, [] as [std::string::String; 0]);
    }

    #[test]
    fn the_same_misspelling_twice_carries_the_same_advice_both_times() {
        // The end-to-end form of the cache's contract, through the path a caller actually uses.
        let found = checker().check("the fiel reads the fiel");

        assert_eq!(found.len(), 2);

        let first: Vec<&str> = found[0].suggestions().collect();
        let second: Vec<&str> = found[1].suggestions().collect();

        assert_eq!(first, second);
    }

    #[test]
    fn correct_text_yields_nothing() {
        assert_eq!(
            checker().check("the parser reads a file"),
            [] as [cargo_spellotron_engine::Misspelling; 0]
        );
    }

    #[test]
    fn a_misspelling_is_reported_with_its_span() {
        let found = checker().check("the parser reads a fiel");

        assert_eq!(found.len(), 1);
        assert_eq!(found[0].word(), "fiel");
        assert_eq!(found[0].span(), Span::new(19, 23));
    }

    #[test]
    fn suggestions_are_offered() {
        let found = checker().check("fiel");
        let suggestions: Vec<&str> = found[0].suggestions().collect();

        assert!(suggestions.contains(&"file"), "expected 'file' among {suggestions:?}");
    }

    #[test]
    fn spans_are_relative_to_the_base_offset() {
        let found = checker().check_at("fiel", 500);

        assert_eq!(found[0].span(), Span::new(500, 504));
    }

    #[test]
    fn a_misspelling_inside_an_identifier_is_found_and_pointed_at() {
        let found = checker().check("readFielName");

        assert_eq!(found.len(), 1);
        assert_eq!(found[0].word(), "Fiel");
        assert_eq!(found[0].span(), Span::new(4, 8));
    }

    #[test]
    fn possessives_are_accepted_when_the_stem_is() {
        assert_eq!(checker().check("the parser's job"), [] as [cargo_spellotron_engine::Misspelling; 0]);
    }

    #[test]
    fn a_misspelled_possessive_is_still_reported() {
        let found = checker().check("the parsr's job");

        assert_eq!(found.len(), 1);
        assert_eq!(found[0].word(), "parsr's");
    }

    #[test]
    fn a_bare_possessive_marker_is_not_treated_as_a_stem() {
        // Stripping blindly would leave an empty stem, which the dictionary would then be asked
        // about; `accepts` must not take an empty string for an answer.
        assert!(!checker().accepts("'s"));
    }

    #[test]
    fn allowed_words_are_never_reported() {
        let dictionary = Dictionary::new(AFF, DIC).expect("valid");
        let policy = policy_allowing("spellotron");
        let checker = WordChecker::new(dictionary, policy);

        assert_eq!(
            checker.check("spellotron reads the file"),
            [] as [cargo_spellotron_engine::Misspelling; 0]
        );
    }

    #[test]
    fn the_possessive_of_an_allowed_word_is_accepted_too() {
        let policy = policy_allowing("spellotron");

        let checker = WordChecker::new(Dictionary::new(AFF, DIC).expect("valid"), policy);

        assert!(checker.accepts("spellotron's"));
        assert!(
            checker
                .check("spellotron's tokenizer")
                .iter()
                .all(|found| found.word() != "spellotron's")
        );
    }

    #[test]
    fn an_allowed_word_is_accepted_when_asked_about_directly() {
        // Callers that ask this question — an editor deciding whether to offer a fix, a caller
        // checking one word — must get the same answer as a caller that checks a whole sentence.
        let dictionary = Dictionary::new(AFF, DIC).expect("valid");
        let policy = policy_allowing("spellotron");
        let checker = WordChecker::new(dictionary, policy);

        assert!(checker.accepts("spellotron"));
        assert!(!checker.accepts("spellotronn"));
    }

    #[test]
    fn the_suggestion_cap_is_honored() {
        let dictionary = Dictionary::new(AFF, DIC).expect("valid");
        let policy = Policy::builder().maximum_suggestions(1).build();
        let checker = WordChecker::new(dictionary, policy);

        let found = checker.check("parsr");

        assert!(found[0].suggestions().len() <= 1);
    }

    #[test]
    fn a_replaced_tokenizer_is_used() {
        let checker = checker().with_tokenizer(Tokenizer::new().with_split_identifiers(false));

        let found = checker.check("readFielName");

        assert_eq!(found.len(), 1);
        assert_eq!(found[0].word(), "readFielName");
    }

    #[test]
    fn the_buffer_form_reuses_its_scratch_space() {
        let checker = checker();
        let mut found = Vec::new();
        let mut words = Vec::new();
        let mut suggestions = Vec::new();

        checker.check_into("fiel", 0, &mut found, &mut words, &mut suggestions);
        checker.check_into("parsr", 100, &mut found, &mut words, &mut suggestions);

        assert_eq!(found.len(), 2);
        assert_eq!(found[0].word(), "fiel");
        assert_eq!(found[1].word(), "parsr");
        assert_eq!(found[1].span(), Span::new(100, 105));
    }

    #[test]
    fn suggestions_from_one_word_do_not_leak_into_the_next() {
        let checker = checker();
        let mut found = Vec::new();

        checker.check_into("fiel parsr", 0, &mut found, &mut Vec::new(), &mut Vec::new());

        let leaked = found[1].suggestions().any(|s| s == "file");
        assert!(!leaked, "suggestions for the first word appeared on the second");
    }

    #[test]
    fn a_word_the_dictionary_knows_is_accepted_directly() {
        assert!(checker().accepts("parser"));
        assert!(!checker().accepts("parsr"));
    }

    #[test]
    fn text_with_no_words_at_all_yields_nothing() {
        assert_eq!(checker().check("--- 42 ..."), [] as [cargo_spellotron_engine::Misspelling; 0]);
        assert_eq!(checker().check(""), [] as [cargo_spellotron_engine::Misspelling; 0]);
    }

    /// A checker whose dictionary lists a compound whole and neither of its halves.
    fn compound_checker() -> WordChecker {
        let dictionary = Dictionary::new(AFF, "3\nmother-in-law\nis\nhere\n").expect("the fixture dictionary is valid");
        WordChecker::new(dictionary, Policy::default())
    }

    #[test]
    fn a_compound_the_dictionary_lists_whole_is_accepted_whole() {
        assert_eq!(
            compound_checker().check("mother-in-law is here"),
            [] as [cargo_spellotron_engine::Misspelling; 0]
        );
    }

    #[test]
    fn a_compound_the_dictionary_does_not_list_is_reported_component_by_component() {
        let found = compound_checker().check("brother-in-law");

        // `in` is below the policy's minimum length, so the two reported components are the ones
        // long enough to be worth reporting. What matters is that the run was not accepted whole.
        let words: Vec<&str> = found.iter().map(Misspelling::word).collect();

        assert_eq!(words, ["brother", "law"]);
    }

    #[test]
    fn only_the_wrong_half_of_a_hyphenated_pair_is_reported() {
        let dictionary = Dictionary::new(AFF, "2\nwell\nknown\n").expect("the fixture dictionary is valid");
        let found = WordChecker::new(dictionary, Policy::default()).check("well-knwon");

        assert_eq!(found.len(), 1);
        assert_eq!(found[0].word(), "knwon");
        assert_eq!(found[0].span(), Span::new(5, 10));
    }

    #[test]
    fn a_compound_on_the_word_list_is_accepted_whole_too() {
        let dictionary = Dictionary::new(AFF, "1\nhere\n").expect("the fixture dictionary is valid");
        let policy = policy_allowing("round-trip");

        let checker = WordChecker::new(dictionary, policy);

        assert_eq!(checker.check("round-trip here"), [] as [cargo_spellotron_engine::Misspelling; 0]);
    }

    #[test]
    fn a_dash_with_spaces_around_it_does_not_join_the_words_beside_it() {
        // `mother - in - law` is a dash between words, not a compound, and joining across it would
        // accept every misspelling that happened to sit next to one.
        let found = compound_checker().check("mother - in - law");

        let words: Vec<&str> = found.iter().map(Misspelling::word).collect();

        assert_eq!(words, ["mother", "law"]);
    }

    #[test]
    fn a_word_list_entry_with_an_internal_capital_accepts_the_identifier_it_names() {
        // The regression this guards: the tokenizer splits `MacOS` into `Mac` and `OS` before
        // anything is looked up, so an entry whose capitals are the whole point never matched the
        // word it was written for, and `Mac` was reported instead.
        let dictionary = Dictionary::new(AFF, "1\nthe\n").expect("the fixture dictionary is valid");
        let policy = policy_allowing("MacOS");

        let found = WordChecker::new(dictionary, policy).check("the MacOS");

        assert!(found.is_empty(), "{found:?}");
    }

    #[test]
    fn an_identifier_nobody_listed_is_still_checked_component_by_component() {
        // The other half of the rule: accepting a run whole must not turn into accepting every run
        // that contains a misspelling.
        let dictionary = Dictionary::new(AFF, "2\nget\nuser\n").expect("the fixture dictionary is valid");
        let found = WordChecker::new(dictionary, Policy::default()).check("getUserIdd");

        let words: Vec<&str> = found.iter().map(Misspelling::word).collect();

        assert_eq!(words, ["Idd"]);
    }

    #[test]
    fn an_entry_with_capitals_does_not_accept_a_longer_identifier_containing_it() {
        let dictionary = Dictionary::new(AFF, "1\nthe\n").expect("the fixture dictionary is valid");
        let policy = policy_allowing("MacOS");

        let found = WordChecker::new(dictionary, policy).check("the MacOSX");

        assert!(!found.is_empty(), "a run the list does not hold is still checked");
    }

    #[test]
    fn a_word_list_entry_names_the_capitalization_it_expects() {
        let dictionary = Dictionary::new(AFF, "1\nthe\n").expect("the fixture dictionary is valid");
        let policy = policy_allowing("GitHub");

        let found = WordChecker::new(dictionary, policy).check("the github");

        assert_eq!(found.len(), 1);
        assert_eq!(found[0].word(), "github");
        assert_eq!(found[0].expected(), Some("GitHub"));
        assert_eq!(found[0].suggestions().collect::<Vec<_>>(), ["GitHub"]);
    }

    #[test]
    fn a_dictionary_word_that_is_only_known_capitalized_is_reported_as_a_capitalization() {
        let dictionary = Dictionary::new(AFF, "2\nParis\nin\n").expect("the fixture dictionary is valid");

        let found = WordChecker::new(dictionary, Policy::default()).check("paris");

        assert_eq!(found.len(), 1);
        assert_eq!(found[0].expected(), Some("Paris"));
    }

    #[test]
    fn an_ordinary_misspelling_expects_no_particular_capitalization() {
        let found = checker().check("fiel");

        assert_eq!(found.len(), 1);
        assert_eq!(found[0].expected(), None);
    }

    #[test]
    fn a_word_list_entry_is_not_a_capitalization_complaint_against_itself() {
        let dictionary = Dictionary::new(AFF, "1\nthe\n").expect("the fixture dictionary is valid");
        let policy = policy_allowing("Cargo");

        assert_eq!(
            WordChecker::new(dictionary, policy).check("the Cargo"),
            [] as [cargo_spellotron_engine::Misspelling; 0]
        );
    }

    #[test]
    fn a_compound_is_still_recognized_when_the_text_starts_partway_through_a_file() {
        let found = compound_checker().check_at("mother-in-law is here", 400);

        assert!(found.is_empty(), "{found:?}");
    }

    #[test]
    fn a_compound_whose_parts_are_each_known_is_accepted_though_no_list_holds_it_whole() {
        // Neither the dictionary nor the word list has `MacOS-based`, and the dictionary cannot
        // reach it by breaking at the hyphen either, because `MacOS` is a word only to the
        // project. Judging the parts is the only thing that can accept it.
        let dictionary = Dictionary::new(AFF, "1\nread\n").expect("the fixture dictionary is valid");
        let policy = policy_allowing("MacOS");

        let found = WordChecker::new(dictionary, policy).check("MacOS-read");

        assert!(found.is_empty(), "{found:?}");
    }

    #[test]
    fn a_four_part_compound_is_accepted_at_the_upper_boundary() {
        let dictionary = Dictionary::new(AFF, "1\ncommit\n").expect("the fixture dictionary is valid");

        let found = WordChecker::new(dictionary, Policy::default()).check("pre-non-multi-commit");

        assert!(found.is_empty(), "{found:?}");
    }

    #[test]
    fn a_hyphenated_prefix_is_accepted_in_front_of_a_word() {
        let dictionary = Dictionary::new(AFF, "1\ncommit\n").expect("the fixture dictionary is valid");

        let found = WordChecker::new(dictionary, Policy::default()).check("pre-commit");

        assert!(found.is_empty(), "{found:?}");
    }

    #[test]
    fn a_hyphenated_prefix_standing_on_its_own_is_still_reported() {
        let dictionary = Dictionary::new(AFF, "2\ncommit\nthe\n").expect("the fixture dictionary is valid");

        let found = WordChecker::new(dictionary, Policy::default()).check("the pre commit");

        let words: Vec<&str> = found.iter().map(Misspelling::word).collect();

        assert_eq!(words, ["pre"]);
    }

    #[test]
    fn a_hyphenated_prefix_after_the_word_it_would_have_led_is_reported() {
        let dictionary = Dictionary::new(AFF, "1\ncommit\n").expect("the fixture dictionary is valid");

        let found = WordChecker::new(dictionary, Policy::default()).check("commit-pre");

        assert_eq!(found.len(), 1);
        assert_eq!(found[0].word(), "pre");
        assert_eq!(found[0].span(), Span::new(7, 10));
    }

    #[test]
    fn a_misspelled_part_of_an_otherwise_acceptable_compound_is_reported_on_its_own_span() {
        let dictionary = Dictionary::new(AFF, "1\ncommit\n").expect("the fixture dictionary is valid");

        let found = WordChecker::new(dictionary, Policy::default()).check("pre-comit");

        assert_eq!(found.len(), 1);
        assert_eq!(found[0].word(), "comit");
        assert_eq!(found[0].span(), Span::new(4, 9));
    }

    #[test]
    fn a_single_letter_part_does_not_condemn_the_compound_it_sits_in() {
        // `e` is not a word and never will be, and reporting `mail` for `e-mail` would be advice
        // nobody can act on.
        let dictionary = Dictionary::new(AFF, "1\nmail\n").expect("the fixture dictionary is valid");

        let found = WordChecker::new(dictionary, Policy::default()).check("e-mail");

        assert!(found.is_empty(), "{found:?}");
    }

    #[test]
    fn a_hyphen_with_nothing_after_it_makes_no_compound() {
        let dictionary = Dictionary::new(AFF, "1\ncommit\n").expect("the fixture dictionary is valid");

        let found = WordChecker::new(dictionary, Policy::default()).check("pre- commit");

        let words: Vec<&str> = found.iter().map(Misspelling::word).collect();

        assert_eq!(words, ["pre"]);
    }

    #[test]
    fn a_longer_chain_of_fragments_is_checked_fragment_by_fragment() {
        // Five parts is a slug rather than a word, and the leniency a compound is judged with
        // must not extend to one.
        let dictionary = Dictionary::new(AFF, "1\ncommit\n").expect("the fixture dictionary is valid");

        let found = WordChecker::new(dictionary, Policy::default()).check("pre-sub-non-multi-commit");

        let words: Vec<&str> = found.iter().map(Misspelling::word).collect();

        assert_eq!(words, ["pre", "sub", "non", "multi"]);
    }
}

mod policy {
    use cargo_spellotron_engine::{Policy, Span, Word, WordList};

    const fn word(text: &str) -> Word<'_> {
        Word::new(text, Span::new(0, text.len()))
    }

    #[test]
    fn ordinary_words_are_admitted() {
        assert!(Policy::new().admits(&word("parser")));
    }

    #[test]
    fn the_builder_and_read_accessors_are_the_public_configuration_surface() {
        let mut allowed = WordList::new();
        allowed.insert("spellotron").expect("valid entry");

        let policy = Policy::builder()
            .minimum_word_length(2)
            .skip_acronyms(false)
            .skip_words_with_digits(false)
            .maximum_suggestions(7)
            .allowed_words(allowed)
            .build();

        assert_eq!(policy.minimum_word_length(), 2);
        assert!(!policy.skips_acronyms());
        assert!(!policy.skips_words_with_digits());
        assert_eq!(policy.maximum_suggestions(), 7);
        assert!(policy.allowed_words().contains("spellotron"));
    }

    #[test]
    fn short_words_are_skipped_by_default() {
        let policy = Policy::new();

        assert!(!policy.admits(&word("fd")));
        assert!(policy.admits(&word("fds")));
    }

    #[test]
    fn the_length_floor_is_configurable() {
        let policy = Policy::builder().minimum_word_length(1).build();

        assert!(policy.admits(&word("fd")));
    }

    #[test]
    fn acronyms_are_skipped_by_default() {
        assert!(!Policy::new().admits(&word("HTTP")));
    }

    #[test]
    fn acronym_skipping_can_be_switched_off() {
        let policy = Policy::builder().skip_acronyms(false).build();

        assert!(policy.admits(&word("HTTP")));
    }

    #[test]
    fn words_with_digits_are_skipped_by_default() {
        assert!(!Policy::new().admits(&word("sha256")));
    }

    #[test]
    fn digit_skipping_can_be_switched_off() {
        let policy = Policy::builder().skip_words_with_digits(false).build();

        assert!(policy.admits(&word("sha256")));
    }

    #[test]
    fn allowed_words_are_not_looked_up() {
        let mut allowed = WordList::new();
        allowed.insert("spellotron").expect("valid entry");
        let policy = Policy::builder().allowed_words(allowed).build();

        assert!(!policy.admits(&word("spellotron")));
        assert!(!policy.admits(&word("Spellotron")));
    }
}

mod verdict {
    use cargo_spellotron_engine::Verdict;

    #[test]
    fn the_accepting_verdicts_are_the_ones_that_report_nothing() {
        assert!(Verdict::TooShort { min_length: 3 }.is_accepted());
        assert!(Verdict::AllCaps.is_accepted());
        assert!(Verdict::HasDigit.is_accepted());
        assert!(Verdict::Allowed.is_accepted());
        assert!(Verdict::Known.is_accepted());

        assert!(
            !Verdict::Miscapitalized {
                expected: String::from("MacOS")
            }
            .is_accepted()
        );
        assert!(
            !Verdict::KnownMisspelling {
                corrections: vec![String::from("receive")]
            }
            .is_accepted()
        );
        assert!(!Verdict::Unknown { suggestions: vec![] }.is_accepted());
    }

    #[test]
    fn a_verdict_names_the_setting_that_decided_it() {
        assert_eq!(Verdict::TooShort { min_length: 3 }.setting(), Some("options.min-length"));
        assert_eq!(Verdict::AllCaps.setting(), Some("options.skip-acronyms"));
        assert_eq!(Verdict::HasDigit.setting(), Some("options.skip-words-with-digits"));
        assert_eq!(Verdict::Allowed.setting(), Some("vocabulary.word-files"));
        assert_eq!(
            Verdict::KnownMisspelling {
                corrections: vec![String::from("receive")]
            }
            .setting(),
            Some("vocabulary.use-builtin-english-corrections")
        );

        // Nothing was configured into these: the dictionary simply had an opinion.
        assert_eq!(Verdict::Known.setting(), None);
        assert_eq!(
            Verdict::Miscapitalized {
                expected: "MacOS".to_string()
            }
            .setting(),
            None
        );
        assert_eq!(Verdict::Unknown { suggestions: vec![] }.setting(), None);
    }
}

mod misspelling {
    use cargo_spellotron_engine::{Misspelling, Span, SpellingReason};

    #[test]
    fn a_misspelling_carries_its_word_span_and_suggestions() {
        let misspelling = Misspelling::new("wrold", Span::new(6, 11), &["world".to_string()]);

        assert_eq!(misspelling.word(), "wrold");
        assert_eq!(misspelling.span(), Span::new(6, 11));
        assert_eq!(misspelling.suggestions().collect::<Vec<_>>(), ["world"]);
    }

    #[test]
    fn suggestions_keep_the_order_they_were_given() {
        let misspelling = Misspelling::new(
            "parsr",
            Span::new(0, 5),
            &["parse".to_string(), "parser".to_string(), "pars".to_string()],
        );

        assert_eq!(misspelling.suggestions().collect::<Vec<_>>(), ["parse", "parser", "pars"]);
    }

    #[test]
    fn a_misspelling_may_have_no_suggestions() {
        let misspelling = Misspelling::new("xyzzy", Span::new(0, 5), &[]);

        assert_eq!(misspelling.suggestions().len(), 0);
    }

    #[test]
    fn ranking_puts_the_best_scored_suggestion_first_and_keeps_the_rest_in_order() {
        let suggestions = ["alpha", "beta", "gamma", "delta"].map(String::from);
        let mut misspelling = Misspelling::new("gamna", Span::new(0, 5), &suggestions);

        misspelling.rank_suggestions(|suggestion| usize::from(suggestion == "gamma"));

        assert_eq!(
            misspelling.suggestions().collect::<Vec<_>>(),
            ["gamma", "alpha", "beta", "delta"],
            "the scored one leads and the unscored keep the order they came in"
        );
    }

    #[test]
    fn a_miscapitalized_word_expects_the_casing_it_should_have_had() {
        let misspelling = Misspelling::miscapitalized("github", Span::new(0, 6), "GitHub");

        assert_eq!(misspelling.word(), "github");
        assert_eq!(misspelling.expected(), Some("GitHub"));
        assert_eq!(misspelling.suggestions().collect::<Vec<_>>(), ["GitHub"]);
    }

    #[test]
    fn a_flagged_word_expects_the_replacement_the_project_mandates() {
        let misspelling = Misspelling::flagged("whitelist", Span::new(4, 13), "allowlist");

        assert_eq!(misspelling.word(), "whitelist");
        assert_eq!(misspelling.span(), Span::new(4, 13));
        assert_eq!(misspelling.expected(), Some("allowlist"));
        assert_eq!(misspelling.suggestions().collect::<Vec<_>>(), ["allowlist"]);
    }

    #[test]
    fn a_flagged_word_without_a_replacement_offers_no_deletion() {
        let misspelling = Misspelling::flagged("whitelist", Span::new(4, 13), "");

        assert_eq!(misspelling.expected(), None);
        assert_eq!(misspelling.suggestions().next(), None);
        assert_eq!(misspelling.reason(), SpellingReason::Replacement);
    }

    #[test]
    fn a_corrected_word_expects_the_one_correction_the_corpus_gives() {
        let misspelling = Misspelling::corrected("recieve", Span::new(0, 7), &["receive".to_string()]);

        assert_eq!(misspelling.reason(), SpellingReason::Correction);
        assert_eq!(misspelling.expected(), Some("receive"));
        assert_eq!(misspelling.suggestions().collect::<Vec<_>>(), ["receive"]);
    }

    #[test]
    fn a_word_that_is_a_misspelling_of_two_words_expects_neither() {
        let misspelling = Misspelling::corrected("aache", Span::new(0, 5), &["ache".to_string(), "cache".to_string()]);

        assert_eq!(misspelling.reason(), SpellingReason::Correction);
        assert_eq!(misspelling.expected(), None);
        assert_eq!(misspelling.suggestions().collect::<Vec<_>>(), ["ache", "cache"]);
    }

    #[test]
    fn a_corrected_word_with_no_corrections_at_all_expects_nothing() {
        let misspelling = Misspelling::corrected("recieve", Span::new(0, 7), &[]);

        assert_eq!(misspelling.expected(), None);
        assert_eq!(misspelling.suggestions().len(), 0);
    }

    #[test]
    fn every_reason_has_a_name_and_says_whether_it_is_certain() {
        assert_eq!(SpellingReason::Unknown.name(), "spelling");
        assert_eq!(SpellingReason::Capitalization.name(), "capitalization");
        assert_eq!(SpellingReason::Replacement.name(), "replace");
        assert_eq!(SpellingReason::Correction.name(), "typo");

        assert!(!SpellingReason::Unknown.is_certain());
        assert!(SpellingReason::Capitalization.is_certain());
        assert!(SpellingReason::Replacement.is_certain());
        assert!(SpellingReason::Correction.is_certain());
    }

    #[test]
    fn the_reasons_a_word_can_be_reported_for_are_each_recorded() {
        assert_eq!(Misspelling::new("wrold", Span::new(0, 5), &[]).reason(), SpellingReason::Unknown);
        assert_eq!(
            Misspelling::miscapitalized("github", Span::new(0, 6), "GitHub").reason(),
            SpellingReason::Capitalization
        );
        assert_eq!(
            Misspelling::flagged("whitelist", Span::new(0, 9), "allowlist").reason(),
            SpellingReason::Replacement
        );
    }

    #[test]
    #[cfg(feature = "serde")]
    fn a_reason_worth_saying_is_part_of_the_json_form() {
        for (misspelling, expected) in [
            (
                Misspelling::corrected("recieve", Span::new(0, 7), &["receive".to_string()]),
                r#"{"word":"recieve","span":{"start":0,"end":7},"suggestions":["receive"],"reason":"correction","expected":"receive"}"#,
            ),
            (
                Misspelling::miscapitalized("macos", Span::new(2, 7), "macOS"),
                r#"{"word":"macos","span":{"start":2,"end":7},"suggestions":["macOS"],"reason":"capitalization","expected":"macOS"}"#,
            ),
            (
                Misspelling::flagged("whitelist", Span::new(0, 9), "allowlist"),
                r#"{"word":"whitelist","span":{"start":0,"end":9},"suggestions":["allowlist"],"reason":"replace","expected":"allowlist"}"#,
            ),
            (
                Misspelling::forbidden("naïve", Span::new(1, 7)),
                r#"{"word":"naïve","span":{"start":1,"end":7},"suggestions":[],"reason":"forbidden"}"#,
            ),
        ] {
            let json = serde_json::to_string(&misspelling).expect("serializes");

            assert_eq!(json, expected);
            assert_eq!(serde_json::from_str::<Misspelling>(expected).expect("deserializes"), misspelling);
        }
    }

    #[test]
    #[cfg(feature = "serde")]
    fn the_json_form_names_its_fields() {
        let misspelling = Misspelling::new("wrold", Span::new(6, 11), &["world".to_string()]);

        let json = serde_json::to_string(&misspelling).expect("serializes");

        assert_eq!(json, r#"{"word":"wrold","span":{"start":6,"end":11},"suggestions":["world"]}"#);
    }

    #[test]
    #[cfg(feature = "serde")]
    fn the_json_form_round_trips() {
        let misspelling = Misspelling::new("wrold", Span::new(6, 11), &["world".to_string()]);

        let json = serde_json::to_string(&misspelling).expect("serializes");
        let back: Misspelling = serde_json::from_str::<Misspelling>(&json).expect("deserializes");

        assert_eq!(back, misspelling);
    }

    #[test]
    #[cfg(feature = "serde")]
    fn an_empty_suggestion_list_is_not_confused_with_a_missing_one() {
        let json = String::from(r#"{"word":"xyzzy","span":{"start":0,"end":5},"suggestions":[]}"#);

        let back = serde_json::from_str::<Misspelling>(&json).expect("deserializes");

        assert_eq!(back.suggestions().len(), 0);
    }

    #[test]
    fn every_reason_formats_with_its_report_name() {
        let cases = [
            (SpellingReason::Unknown, "spelling"),
            (SpellingReason::Capitalization, "capitalization"),
            (SpellingReason::Replacement, "replace"),
            (SpellingReason::Correction, "typo"),
            (SpellingReason::Forbidden, "forbidden"),
        ];

        for (reason, expected) in cases {
            assert_eq!(format!("{reason}"), expected);
            assert_eq!(reason.name(), expected);
        }
    }

    #[test]
    fn every_spelling_reason_can_offer_a_fix_except_a_forbidden_term() {
        for reason in [
            SpellingReason::Unknown,
            SpellingReason::Capitalization,
            SpellingReason::Replacement,
            SpellingReason::Correction,
        ] {
            assert!(reason.is_fixable(), "{reason:?}");
        }

        assert!(!SpellingReason::Forbidden.is_fixable());
        assert!(!SpellingReason::Forbidden.is_certain());
    }

    #[test]
    fn a_forbidden_term_carries_no_suggestion_or_expected_form() {
        let finding = Misspelling::forbidden("master", Span::new(0, 6));

        assert_eq!(finding.word(), "master");
        assert_eq!(finding.span(), Span::new(0, 6));
        assert_eq!(finding.reason(), SpellingReason::Forbidden);
        assert_eq!(finding.expected(), None);
        assert_eq!(finding.suggestions().len(), 0);
    }
}

mod document_checking {
    use std::collections::{BTreeMap, BTreeSet};

    use cargo_spellotron_engine::{
        CheckOptions, CheckScratch, Corpus, Dictionary, Document, Language, Policy, SegmentKind, Span, SpellingReason, WordChecker,
        check_with_word_checker, check_with_word_checker_into,
    };

    fn checker() -> WordChecker {
        let dictionary = Dictionary::new("SET UTF-8\n", "4\nhello\nreads\nworld\nwrong\n").expect("dictionary");
        WordChecker::new(dictionary, Policy::default())
    }

    #[test]
    fn spans_point_into_the_original_document() {
        let source = "/// hello wrold\nfn reads() {}";
        let found = check_with_word_checker(&checker(), Document::new(Language::Rust, source), CheckOptions::default());

        assert_eq!(found.len(), 1);
        assert_eq!(found[0].span(), Span::new(10, 15));
        assert_eq!(found[0].span().slice(source), Some("wrold"));
        assert_eq!(found[0].kind(), SegmentKind::DocComment);
    }

    #[test]
    fn directives_and_flagged_words_share_the_document_pipeline() {
        let source = "// wrong wrong  spellotron:ignore wrong\n";
        let mut flagged = BTreeMap::new();
        let _previous = flagged.insert(String::from("wrong"), String::from("right"));
        let found = check_with_word_checker(
            &checker(),
            Document::new(Language::Rust, source),
            CheckOptions::default().with_replacements(&flagged),
        );

        assert_eq!(found, [] as [cargo_spellotron_engine::Diagnostic; 0]);
    }

    #[test]
    fn a_ban_wins_over_an_ordinary_spelling_finding() {
        let source = "// wrold";
        let mut flagged = BTreeMap::new();
        let _previous = flagged.insert(String::from("wrold"), String::from("world"));
        let found = check_with_word_checker(
            &checker(),
            Document::new(Language::Rust, source),
            CheckOptions::default().with_replacements(&flagged),
        );

        assert_eq!(found.len(), 1);
        assert_eq!(found[0].reason(), SpellingReason::Replacement);
        assert_eq!(found[0].expected(), Some("world"));
    }

    #[test]
    fn segment_selection_is_explicit() {
        let source = "/// wrold\nconst VALUE: &str = \"wrold\";";
        let found = check_with_word_checker(
            &checker(),
            Document::new(Language::Rust, source),
            CheckOptions::new(&[SegmentKind::StringLiteral]),
        );

        assert_eq!(found.len(), 1);
        assert_eq!(found[0].kind(), SegmentKind::StringLiteral);
    }

    #[test]
    fn the_observer_sees_admitted_unsuppressed_tokens_and_diagnostics() {
        let source = "// hello wrold spellotron:ignore wrold\nconst IGNORED: &str = \"badwrod\";\n// badwrod\n";
        let mut scratch = CheckScratch::default();
        let mut found = Vec::new();
        let mut visited = Vec::new();

        check_with_word_checker_into(
            &checker(),
            Document::new(Language::Rust, source),
            CheckOptions::default(),
            &mut scratch,
            &mut found,
            |kind, word| visited.push((kind, String::from(word.text()), word.span())),
        );

        assert_eq!(
            visited,
            [
                (SegmentKind::Comment, String::from("hello"), Span::new(3, 8)),
                (SegmentKind::Comment, String::from("badwrod"), Span::new(75, 82)),
            ]
        );
        assert_eq!(found.len(), 1);
    }

    fn found_words(source: &str, options: CheckOptions<'_>) -> Vec<String> {
        check_with_word_checker(&checker(), Document::new(Language::Rust, source), options)
            .iter()
            .map(|diagnostic| diagnostic.word().to_owned())
            .collect()
    }

    #[test]
    fn a_trailing_sic_suppresses_only_the_word_before_it() {
        let options = CheckOptions::default().sic_suppression(true);

        assert_eq!(found_words("// teh wrold [sic]", options), ["teh"]);
        assert_eq!(found_words("// wrold teh [sic]", options), ["wrold"]);
    }

    #[test]
    fn a_sic_reaches_across_quotes_and_punctuation_but_not_a_neighbor() {
        let options = CheckOptions::default().sic_suppression(true);

        assert_eq!(found_words("// \"wrold,\" [sic]", options), [] as [std::string::String; 0]);
        assert_eq!(found_words("// wrold[sic]", options), [] as [std::string::String; 0]);
        // The intervening word `teh` protects `wrold`, which is not the word `[sic]` follows.
        assert_eq!(found_words("// wrold teh[sic]", options), ["wrold"]);
    }

    #[test]
    fn a_sic_marker_is_recognized_regardless_of_case() {
        let options = CheckOptions::default().sic_suppression(true);

        assert_eq!(found_words("// wrold [SIC]", options), [] as [std::string::String; 0]);
        assert_eq!(found_words("// wrold [Sic]", options), [] as [std::string::String; 0]);
    }

    #[test]
    fn a_sic_marker_is_inert_when_the_option_is_off() {
        // With recognition off, `[sic]` is ordinary text: the word before it stays reported, and
        // the marker's own `sic`, absent from this dictionary, is reported like any other word.
        assert_eq!(found_words("// wrold [sic]", CheckOptions::default()), ["wrold", "sic"]);
    }

    #[test]
    fn a_sic_marker_works_in_prose_as_it_does_in_a_comment() {
        let options = CheckOptions::default().sic_suppression(true);
        let found = check_with_word_checker(&checker(), Document::new(Language::Markdown, "world wrold [sic]"), options);

        assert!(found.is_empty(), "prose is suppressed the same way: {found:?}");
    }

    #[test]
    fn a_bare_bracket_that_is_not_sic_suppresses_nothing() {
        let options = CheckOptions::default().sic_suppression(true);

        assert!(found_words("// wrold [note]", options).contains(&String::from("wrold")));
        assert!(found_words("// wrold [si]", options).contains(&String::from("wrold")));
    }

    #[test]
    fn a_forbidden_term_is_reported_before_the_dictionary_accepts_it() {
        let forbidden = BTreeSet::from([String::from("world")]);
        let found = check_with_word_checker(
            &checker(),
            Document::new(Language::Rust, "// world"),
            CheckOptions::default().with_forbidden(&forbidden),
        );

        assert_eq!(found.len(), 1);
        assert_eq!(found[0].word(), "world");
        assert_eq!(found[0].reason(), SpellingReason::Forbidden);
        assert_eq!(found[0].expected(), None);
        assert_eq!(found[0].suggestions().len(), 0);
    }

    #[test]
    fn a_forbidden_term_uses_the_replacement_casing_rule() {
        let lower = BTreeSet::from([String::from("world")]);
        assert_eq!(found_forbidden("// World", &lower), ["World"]);

        let capital = BTreeSet::from([String::from("World")]);
        assert_eq!(found_forbidden("// world", &capital), [] as [std::string::String; 0]);
        assert_eq!(found_forbidden("// World", &capital), ["World"]);
    }

    #[test]
    fn a_configured_replacement_wins_over_a_forbidden_term_at_one_span() {
        let forbidden = BTreeSet::from([String::from("wrold")]);
        let mut replacements = BTreeMap::new();
        let _previous = replacements.insert(String::from("wrold"), String::from("world"));

        let found = check_with_word_checker(
            &checker(),
            Document::new(Language::Rust, "// wrold"),
            CheckOptions::default().with_forbidden(&forbidden).with_replacements(&replacements),
        );

        assert_eq!(found.len(), 1);
        assert_eq!(found[0].reason(), SpellingReason::Replacement);
        assert_eq!(found[0].expected(), Some("world"));
    }

    #[test]
    fn a_forbidden_term_wins_over_a_known_correction_at_one_span() {
        let forbidden = BTreeSet::from([String::from("wrold")]);
        let mut corpus = Corpus::new();
        corpus.extend_from_text("wrold,world\n").expect("correction corpus");
        let word_checker = checker().with_corpus(corpus);

        let found = check_with_word_checker(
            &word_checker,
            Document::new(Language::Rust, "// wrold"),
            CheckOptions::default().with_forbidden(&forbidden),
        );

        assert_eq!(found.len(), 1);
        assert_eq!(found[0].reason(), SpellingReason::Forbidden);
        assert_eq!(found[0].expected(), None);
        assert_eq!(found[0].suggestions().len(), 0);
    }

    #[test]
    fn a_sic_marker_never_excuses_a_forbidden_term() {
        let forbidden = BTreeSet::from([String::from("wrold")]);
        let found = check_with_word_checker(
            &checker(),
            Document::new(Language::Rust, "// wrold [sic]"),
            CheckOptions::default().with_forbidden(&forbidden).sic_suppression(true),
        );

        assert_eq!(found.len(), 1);
        assert_eq!(found[0].reason(), SpellingReason::Forbidden);
    }

    fn found_forbidden(source: &str, forbidden: &BTreeSet<String>) -> Vec<String> {
        check_with_word_checker(
            &checker(),
            Document::new(Language::Rust, source),
            CheckOptions::default().with_forbidden(forbidden),
        )
        .iter()
        .map(|diagnostic| diagnostic.word().to_owned())
        .collect()
    }
}

mod word_checker_traits {
    use cargo_spellotron_engine::WordChecker;

    #[test]
    fn checker_is_send_and_sync() {
        const fn assert_send_sync<T: Send + Sync>() {}

        assert_send_sync::<WordChecker>();
    }
}
