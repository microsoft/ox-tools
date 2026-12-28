// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Tests exercising the crate's public API.

mod dictionary {
    use cargo_spellotron_engine::Dictionary;

    const AFF: &str = "SET UTF-8\nTRY esianrtolcdugmphbyfvkwzESIANRTOLCDUGMPHBYFVKWZ'\n";
    const DIC: &str = "4\nhello\nworld\nparser\nparse\n";

    fn dictionary() -> Dictionary {
        Dictionary::new(AFF, DIC).expect("the fixture dictionary is valid")
    }

    #[test]
    fn known_words_are_found() {
        let dictionary = dictionary();

        assert!(dictionary.check("hello"));
        assert!(dictionary.check("world"));
    }

    #[test]
    fn unknown_words_are_not_found() {
        assert!(!dictionary().check("wrold"));
    }

    #[test]
    fn suggestions_are_offered_for_a_near_miss() {
        let mut suggestions = Vec::new();
        dictionary().suggest("wrold", 5, &mut suggestions);

        assert!(suggestions.iter().any(|s| s == "world"), "expected 'world' in {suggestions:?}");
    }

    #[test]
    fn suggestions_are_capped_at_the_limit() {
        let mut suggestions = Vec::new();
        dictionary().suggest("parsr", 1, &mut suggestions);

        assert!(suggestions.len() <= 1);
    }

    #[test]
    fn a_zero_limit_asks_for_nothing() {
        let mut suggestions = Vec::new();
        dictionary().suggest("wrold", 0, &mut suggestions);

        assert_eq!(suggestions, [] as [std::string::String; 0]);
    }

    #[test]
    fn suggestions_append_to_what_is_already_there() {
        // Asserting the contract rather than a proxy for it: the earlier contents survive
        // unchanged, and are still the earlier contents rather than merely still numerous.
        let mut suggestions = vec![String::from("kept")];

        dictionary().suggest("wrold", 5, &mut suggestions);

        assert_eq!(suggestions.first().map(String::as_str), Some("kept"));
        assert!(suggestions.iter().any(|s| s == "world"), "{suggestions:?}");
    }

    #[test]
    fn the_limit_counts_what_is_added_rather_than_what_the_buffer_ends_up_holding() {
        let mut suggestions = vec![String::from("kept"), String::from("also kept")];

        dictionary().suggest("parsr", 1, &mut suggestions);

        assert_eq!(suggestions.len(), 3);
        assert_eq!(suggestions[0], "kept");
        assert_eq!(suggestions[1], "also kept");
    }

    #[test]
    fn a_zero_limit_leaves_a_populated_buffer_exactly_as_it_was() {
        let mut suggestions = vec![String::from("kept")];

        dictionary().suggest("wrold", 0, &mut suggestions);

        assert_eq!(suggestions, vec![String::from("kept")]);
    }

    const OTHER_DIC: &str = "3\nhaus\nwelt\nworld\n";

    /// English plus a small second language, in that order.
    fn bilingual() -> Dictionary {
        dictionary().and(AFF, OTHER_DIC).expect("the second fixture dictionary is valid")
    }

    #[test]
    fn one_dictionary_counts_as_one_language() {
        assert_eq!(dictionary().languages(), 1);
        assert_eq!(bilingual().languages(), 2);
    }

    #[test]
    fn a_word_only_the_second_language_knows_is_accepted() {
        let dictionary = bilingual();

        assert!(dictionary.check("haus"));
        assert!(dictionary.check("hello"), "the first language must still be consulted");
        assert!(!dictionary.check("qwertyuiop"));
    }

    #[test]
    fn a_second_language_does_not_widen_what_the_first_rejects() {
        // Acceptance is a union of the languages, not permission to accept anything word-shaped.
        assert!(!bilingual().check("wrold"));
    }

    #[test]
    fn suggestions_lead_with_the_first_configured_language() {
        // `welt` is in the second dictionary only, and `wolt` is a near miss for `world` in the
        // first, so the ordering is visible: whatever English offers comes before whatever the
        // second language offers.
        let mut suggestions = Vec::new();
        bilingual().suggest("wolt", 10, &mut suggestions);

        let world = suggestions.iter().position(|s| s == "world");
        let welt = suggestions.iter().position(|s| s == "welt");

        assert!(world.is_some(), "{suggestions:?}");
        assert!(welt.is_some(), "{suggestions:?}");
        assert!(world < welt, "{suggestions:?}");
    }

    #[test]
    fn debugging_a_dictionary_says_how_many_languages_rather_than_printing_them() {
        // The stems and affix tables run to hundreds of thousands of entries, so printing them
        // would make a log unreadable and a panic message unusable.
        let printed = format!("{:?}", bilingual());

        assert!(printed.contains("Dictionary"), "{printed}");
        assert!(printed.contains("languages: 2"), "{printed}");
        assert!(!printed.contains("hello"), "the words themselves must stay out of it: {printed}");
    }

    #[test]
    fn a_suggestion_both_languages_offer_is_listed_once() {
        // `world` is a stem in both fixture dictionaries, so a naive concatenation repeats it.
        let mut suggestions = Vec::new();
        bilingual().suggest("wrold", 10, &mut suggestions);

        let repeats = suggestions.iter().filter(|s| *s == "world").count();

        assert_eq!(repeats, 1, "{suggestions:?}");
    }

    #[test]
    fn the_limit_is_shared_across_the_languages_rather_than_applied_to_each() {
        let mut suggestions = Vec::new();
        bilingual().suggest("wrold", 2, &mut suggestions);

        assert!(suggestions.len() <= 2, "{suggestions:?}");
    }

    #[test]
    fn a_suggestion_already_in_the_buffer_is_not_added_again() {
        let mut suggestions = vec![String::from("world")];

        bilingual().suggest("wrold", 10, &mut suggestions);

        assert_eq!(suggestions.iter().filter(|s| *s == "world").count(), 1, "{suggestions:?}");
    }

    #[test]
    fn a_malformed_second_dictionary_is_reported_rather_than_panicking() {
        let result = dictionary().and(AFF, "this is not a word count\n");

        assert!(result.expect_err("the dictionary is malformed").is_dictionary());
    }

    #[test]
    fn a_malformed_dictionary_is_reported_rather_than_panicking() {
        // The count on the first line of a `.dic` file is mandatory.
        let result = Dictionary::new(AFF, "this is not a word count\n");

        assert!(result.expect_err("the dictionary is malformed").is_dictionary());
    }
}

mod corpus {
    use cargo_spellotron_engine::Corpus;

    fn corpus(text: &'static str) -> Corpus {
        let mut corpus = Corpus::new();
        corpus.extend_from_text(text).expect("the corpus parses");
        corpus
    }

    #[test]
    fn a_known_typo_yields_the_word_it_was_meant_to_be() {
        let corpus = corpus("recieve,receive\n");

        assert_eq!(corpus.corrections("recieve"), Some(vec![String::from("receive")]));
    }

    #[test]
    fn a_word_the_corpus_does_not_know_yields_nothing() {
        let corpus = corpus("recieve,receive\n");

        assert_eq!(corpus.corrections("qiuck"), None);
    }

    #[test]
    fn a_typo_with_several_corrections_offers_all_of_them_in_order() {
        let corpus = corpus("aache,ache,cache\n");

        assert_eq!(corpus.corrections("aache"), Some(vec![String::from("ache"), String::from("cache")]));
    }

    #[test]
    fn blank_lines_and_comments_are_ignored() {
        let corpus = corpus("# a comment\n\nrecieve,receive\n\n   \n");

        assert_eq!(corpus.len(), 1);
        assert!(!corpus.is_empty());
    }

    #[test]
    fn an_empty_corpus_knows_nothing() {
        let corpus = Corpus::new();

        assert_eq!(corpus.len(), 0);
        assert!(corpus.is_empty());
    }

    #[test]
    fn a_corpus_of_nothing_but_comments_knows_nothing() {
        let corpus = corpus("# nothing to see\n");

        assert!(corpus.is_empty());
    }

    #[test]
    fn a_typo_written_with_a_leading_capital_is_corrected_with_one() {
        let corpus = corpus("recieve,receive\n");

        assert_eq!(corpus.corrections("Recieve"), Some(vec![String::from("Receive")]));
    }

    #[test]
    fn a_typo_shouted_is_corrected_in_the_same_voice() {
        let corpus = corpus("recieve,receive\n");

        assert_eq!(corpus.corrections("RECIEVE"), Some(vec![String::from("RECEIVE")]));
    }

    #[test]
    fn a_single_letter_capital_is_a_leading_capital_rather_than_a_shout() {
        // `I` is one letter, so "every letter is capitalized" and "the first letter is capitalized"
        // describe the same word, and the quieter reading is the right one.
        let corpus = corpus("i,I\n");

        assert_eq!(corpus.corrections("I"), Some(vec![String::from("I")]));
    }

    #[test]
    fn an_entry_is_matched_without_regard_to_the_case_it_was_written_in() {
        let corpus = corpus("Recieve,receive\n");

        assert_eq!(corpus.corrections("recieve"), Some(vec![String::from("receive")]));
        assert_eq!(corpus.corrections("RECIEVE"), Some(vec![String::from("RECEIVE")]));
    }

    #[test]
    fn an_entry_uses_unicode_default_case_folding() {
        let corpus = corpus("straße,road\n");

        assert_eq!(corpus.corrections("STRASSE"), Some(vec![String::from("ROAD")]));
    }

    #[test]
    fn the_last_entry_for_a_typo_wins() {
        let corpus = corpus("recieve,receive\nrecieve,retrieve\n");

        assert_eq!(corpus.corrections("recieve"), Some(vec![String::from("retrieve")]));
    }

    #[test]
    fn a_corpus_loaded_after_another_wins_where_they_disagree() {
        // A project's own corpus is loaded after the bundled one, and naming the same word is how
        // it disagrees with a file it cannot edit.
        let mut corpus = corpus("recieve,receive\n");
        corpus.extend_from_text("recieve,retrieve\n").expect("parses");

        assert_eq!(corpus.corrections("recieve"), Some(vec![String::from("retrieve")]));
    }

    #[test]
    fn a_corpus_loaded_after_a_question_was_asked_is_still_consulted() {
        let mut corpus = corpus("recieve,receive\n");

        assert_eq!(corpus.corrections("aache"), None);

        corpus.extend_from_text("aache,ache\n").expect("parses");

        assert_eq!(corpus.corrections("aache"), Some(vec![String::from("ache")]));
    }

    #[test]
    fn extending_a_clone_of_an_indexed_corpus_leaves_the_original_alone() {
        let original = corpus("recieve,receive\n");
        assert_eq!(original.corrections("recieve"), Some(vec![String::from("receive")]));

        let mut extended = original.clone();
        extended.extend_from_text("aache,ache\n").expect("parses");

        assert_eq!(extended.corrections("aache"), Some(vec![String::from("ache")]));
        assert_eq!(extended.corrections("recieve"), Some(vec![String::from("receive")]));
        assert_eq!(original.corrections("aache"), None);
        assert_eq!(original.len(), 1);
    }

    #[test]
    fn an_entry_with_no_correction_is_refused_by_name() {
        let mut corpus = Corpus::new();

        let error = corpus.extend_from_text("recieve\n").expect_err("a typo alone is not an entry");

        assert!(error.is_corpus(), "{error}");
        assert!(error.to_string().contains("recieve"), "{error}");
    }

    #[test]
    fn an_entry_with_only_empty_corrections_is_refused() {
        let mut corpus = Corpus::new();

        let error = corpus
            .extend_from_text("recieve,,\n")
            .expect_err("empty fields are not corrections");

        assert!(error.is_corpus(), "{error}");
    }

    #[test]
    fn a_typo_with_whitespace_in_it_is_refused_rather_than_silently_never_matching() {
        let mut corpus = Corpus::new();

        let error = corpus
            .extend_from_text("two words,too words\n")
            .expect_err("no token ever holds a space");

        assert!(error.is_corpus(), "{error}");
        assert!(error.to_string().contains("whitespace"), "{error}");
    }

    #[test]
    fn a_refused_corpus_leaves_the_ones_already_loaded_alone() {
        let mut corpus = corpus("recieve,receive\n");

        let _error = corpus.extend_from_text("nonsense\n").expect_err("not an entry");

        assert_eq!(corpus.corrections("recieve"), Some(vec![String::from("receive")]));
    }

    #[test]
    fn a_line_with_no_typo_at_all_is_skipped_rather_than_refused() {
        // A line beginning with a comma is a stray edit, not a claim about a word, and there is
        // nothing for a message to name.
        let corpus = corpus(",receive\n");

        assert!(corpus.is_empty());
    }

    #[test]
    fn a_line_whose_typo_is_only_whitespace_is_skipped() {
        let corpus = corpus("   ,receive\n");

        assert!(corpus.is_empty());
    }

    #[test]
    fn a_hand_edited_line_is_normalized_rather_than_taken_whole() {
        // Padding, capitals and an empty field each send the line the long way round, and it must
        // arrive at exactly what the untouched form would have stored.
        let corpus = corpus("Aache , ache,,cache\n");

        assert_eq!(corpus.corrections("aache"), Some(vec![String::from("ache"), String::from("cache")]));
    }

    #[test]
    fn a_correction_that_is_empty_after_the_typo_leaves_the_others_alone() {
        let corpus = corpus("aache,,cache\n");

        assert_eq!(corpus.corrections("aache"), Some(vec![String::from("cache")]));
    }

    #[test]
    fn a_word_with_no_letters_at_all_is_corrected_as_written() {
        // Nothing to take a case from, so there is no recasing to do.
        let corpus = corpus("123,456\n");

        assert_eq!(corpus.corrections("123"), Some(vec![String::from("456")]));
    }

    #[test]
    fn a_typo_whose_correction_is_nothing_at_all_corrects_to_nothing() {
        // `,,` would be refused, so the only way here is a correction that is a single space, and
        // the recasing must not go looking for a first letter that is not there.
        let corpus = corpus("ab, x ,\n");

        assert_eq!(corpus.corrections("Ab"), Some(vec![String::from("X")]));
    }

    #[test]
    fn a_line_the_quick_reading_cannot_settle_is_still_read_in_full() {
        // Each of these is refused, and each is one the two-byte reading declines to judge: a
        // capital, a leading space, and a first correction that is empty.
        for line in ["Recieve\n", " recieve\n", "recieve,\n"] {
            let mut corpus = Corpus::new();

            let error = corpus.extend_from_text(line).expect_err("not an entry");

            assert!(error.is_corpus(), "{line}: {error}");
        }
    }

    #[test]
    fn a_corpus_owning_its_text_is_consulted_like_any_other() {
        // What a corrections file read off disk arrives as.
        let mut corpus = Corpus::new();
        corpus.extend_from_text(String::from("recieve,receive\n")).expect("parses");

        assert_eq!(corpus.corrections("recieve"), Some(vec![String::from("receive")]));
    }

    #[test]
    fn corrections_come_back_as_owned_strings_a_caller_can_keep() {
        let corpus = corpus("recieve,receive\n");

        let corrections: Vec<String> = corpus.corrections("recieve").expect("known");

        assert_eq!(corrections.first().map(String::as_str), Some("receive"));
    }
}

mod wordlist {
    use cargo_spellotron_engine::WordList;

    fn list(entries: &str) -> WordList {
        let mut list = WordList::new();
        list.extend_from_text(entries).expect("entries are valid");
        list
    }

    #[test]
    fn a_new_list_accepts_nothing() {
        let list = WordList::new();

        assert!(list.is_empty());
        assert_eq!(list.len(), 0);
        assert!(!list.contains("serde"));
    }

    #[test]
    fn a_list_with_an_entry_of_either_kind_is_not_empty() {
        // The two halves are stored separately, so a check that consults only one of them reports
        // a populated list as empty for exactly half of all inputs.
        let any_case = list("serde");
        let exact = list("GitHub");

        assert!(!any_case.is_empty(), "a lowercase entry is an entry");
        assert!(!exact.is_empty(), "a capitalized entry is an entry");
        assert_eq!(any_case.len(), 1);
        assert_eq!(exact.len(), 1);
    }

    #[test]
    fn a_lowercase_entry_matches_any_casing() {
        let list = list("serde");

        assert!(list.contains("serde"));
        assert!(list.contains("Serde"));
        assert!(list.contains("SERDE"));
    }

    #[test]
    fn a_lowercase_entry_uses_unicode_default_case_folding() {
        let list = list("straße");

        assert!(list.contains("STRASSE"));
    }

    #[test]
    fn expected_casing_uses_unicode_default_case_folding() {
        let list = list("Straße");

        assert_eq!(list.expected_casing("STRASSE"), Some("Straße"));
    }

    #[test]
    fn an_entry_with_capitals_matches_exactly() {
        let list = list("MacOS");

        assert!(list.contains("MacOS"));
        assert!(!list.contains("macos"));
        assert!(!list.contains("MACOS"));
    }

    #[test]
    fn an_entry_with_capitals_names_the_casing_it_expects() {
        let list = list("GitHub");

        assert_eq!(list.expected_casing("github"), Some("GitHub"));
        assert_eq!(list.expected_casing("Github"), Some("GitHub"));
        assert_eq!(list.expected_casing("GITHUB"), Some("GitHub"));
    }

    #[test]
    fn an_entry_expects_nothing_of_a_word_it_already_accepts() {
        let list = list("GitHub\nserde");

        assert_eq!(list.expected_casing("GitHub"), None);
        assert_eq!(list.expected_casing("Serde"), None);
    }

    #[test]
    fn a_word_the_list_has_never_heard_of_expects_nothing() {
        let list = list("GitHub");

        assert_eq!(list.expected_casing("gitlab"), None);
    }

    #[test]
    fn two_entries_that_differ_only_in_case_resolve_to_the_first() {
        let list = list("MacOS\nmacOS");

        assert_eq!(list.expected_casing("macos"), Some("MacOS"));
    }

    #[test]
    fn blank_lines_and_comments_are_ignored() {
        let list = list("# names we accept\n\nserde\n\n# and another\ntokio\n");

        assert_eq!(list.len(), 2);
        assert!(list.contains("serde"));
        assert!(list.contains("tokio"));
    }

    #[test]
    fn duplicate_entries_are_folded_together() {
        let list = list("serde\nserde\n");

        assert_eq!(list.len(), 1);
    }

    #[test]
    fn an_entry_with_whitespace_is_refused_by_name() {
        let mut list = WordList::new();

        let error = list.insert("two words").expect_err("whitespace is refused");

        assert!(error.is_word_list());
        assert!(error.to_string().contains("two words"));
    }

    #[test]
    fn an_entry_of_nothing_but_space_is_accepted_and_adds_nothing() {
        // Callers other than `extend_from_text` reach `insert` directly, so a blank entry must be
        // a no-op here rather than a refusal or an entry that nothing can ever match.
        let mut list = WordList::new();

        list.insert("   ").expect("a blank entry is not an error");
        list.insert("").expect("an empty entry is not an error");

        assert!(list.is_empty());
    }

    #[test]
    fn a_refused_entry_does_not_stop_the_list_being_used() {
        let mut list = WordList::new();
        list.insert("serde").expect("valid");
        let _ = list.insert("two words");

        assert!(list.contains("serde"));
    }
}

mod error {
    use core::error::Error as StdError;

    use cargo_spellotron_engine::{Corpus, Dictionary, Error, WordList};

    #[test]
    fn dictionary_error_preserves_the_parser_as_its_source() {
        let error = Dictionary::new("SET UTF-8\n", "not a count\n").expect_err("the fixture is malformed");
        let source = error.source().expect("dictionary errors preserve their source");

        assert!(error.is_dictionary());
        assert!(error.to_string().starts_with("cannot read dictionary: failed to parse .dic file"));
        assert!(source.to_string().starts_with("failed to parse .dic file"));
        assert_eq!(error.entry(), None);
        assert_eq!(error.reason(), None);
    }

    #[test]
    fn corpus_error_quotes_the_offending_entry() {
        let mut corpus = Corpus::new();
        let error = corpus.extend_from_text("recieve").expect_err("a correction is required");

        assert_eq!(
            error.to_string(),
            "cannot use corrections entry `recieve`: an entry must say what the word should have been"
        );
        assert!(error.is_corpus());
        assert_eq!(error.entry(), Some("recieve"));
        assert_eq!(error.reason(), Some("an entry must say what the word should have been"));
        assert!(error.source().is_none());
    }

    #[test]
    fn word_list_error_quotes_the_offending_entry() {
        let mut words = WordList::new();
        let error = words.insert("has a space").expect_err("whitespace is invalid");

        assert_eq!(
            error.to_string(),
            "cannot use word list entry `has a space`: entries cannot contain whitespace, since no single word ever will"
        );
        assert!(error.is_word_list());
        assert_eq!(error.entry(), Some("has a space"));
        assert!(error.reason().is_some());
        assert!(error.source().is_none());
    }

    #[test]
    fn errors_meet_the_canonical_thread_safe_error_contract() {
        const fn assert_error<T: StdError + Send + Sync>() {}

        assert_error::<Error>();
    }
}
