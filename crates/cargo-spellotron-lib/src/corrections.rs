// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Locale-aware selection of the bundled English corrections.
//!
//! The bundled corpus recognizes typos without regard to region: it corrects a British-looking
//! misspelling to a British word and an American-looking one to an American word, and offers both
//! where it cannot tell. What it cannot do on its own is answer the question a project actually
//! asks — *which* spelling of a word that varies by region is the right one here — because that is
//! decided by the dictionary the project checks against, not by the shape of the typo.
//!
//! This module carries that decision. It reads the configured dictionary languages, works out
//! which English locales are in play, and produces the region-specific corrections that turn a
//! word valid in one English into the spelling the configured English prefers. A run with no
//! English dictionary produces nothing here, so the English corpus is never consulted beside a
//! purely non-English project; a run with several English locales offers every configured spelling
//! rather than manufacturing certainty about one.
//!
//! The data is a small table of word families and their regional spellings, kept beside the
//! corpus it refines, so that adding a family is an edit to data rather than to code.

use core::fmt::Write as _;

/// The regional variants of a word family, one line per family.
///
/// Each line is `us,gb,ca,au`, and an empty column repeats the American spelling — Canada shares
/// American `organize` but British `colour`, so most lines set only the columns that differ. A
/// line beginning with `#` is a comment.
pub(crate) const REGIONAL: &str = include_str!("../corrections/regional.csv");

/// A recognized English locale whose spelling a run can be pinned to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Region {
    /// American English.
    Us,
    /// British English.
    Gb,
    /// Canadian English.
    Ca,
    /// Australian English.
    Au,
}

impl Region {
    /// The locale's name, as `why` reports it.
    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::Us => "en_US",
            Self::Gb => "en_GB",
            Self::Ca => "en_CA",
            Self::Au => "en_AU",
        }
    }
}

/// The English locales a configuration selects.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct EnglishLocales {
    /// The specific regions configured, deduplicated in the order they were first seen.
    regions: Vec<Region>,

    /// Whether an English dictionary with no specific supported region was configured, such as a
    /// bare `en` or a locale like `en_NZ` this module does not carry a spelling for.
    generic: bool,
}

impl EnglishLocales {
    /// Whether no English dictionary is configured at all, so the English corpus must stay unread.
    pub(crate) const fn is_empty(&self) -> bool {
        self.regions.is_empty() && !self.generic
    }

    /// The specific regions configured, in the order they were first seen.
    pub(crate) fn regions(&self) -> &[Region] {
        &self.regions
    }
}

/// What a configured language name is, as far as the English corpus is concerned.
enum Kind {
    NotEnglish,
    GenericEnglish,
    Regional(Region),
}

/// Classifies one Hunspell language name.
///
/// Robust to the spellings a language identifier arrives in: `en`, `en_US`, `en-US`, and `EN_us`
/// are all American English, because a locale written three defensible ways should not select
/// three different behaviors. Anything whose primary tag is not `en` is not English.
fn classify(language: &str) -> Kind {
    let normalized = language.to_ascii_lowercase().replace('-', "_");
    let mut parts = normalized.split('_');

    if parts.next() != Some("en") {
        return Kind::NotEnglish;
    }

    match parts.next() {
        None | Some("") => Kind::GenericEnglish,
        Some("us") => Kind::Regional(Region::Us),
        Some("gb" | "uk") => Kind::Regional(Region::Gb),
        Some("ca") => Kind::Regional(Region::Ca),
        Some("au") => Kind::Regional(Region::Au),
        Some(_other) => Kind::GenericEnglish,
    }
}

/// Whether `language` names an English dictionary, however its region is written.
///
/// Used for the language-dependent defaults an English project expects, such as recognizing an
/// editorial `[sic]`, without hard-coding one spelling of the identifier.
#[must_use]
pub(crate) fn is_english(language: &str) -> bool {
    !matches!(classify(language), Kind::NotEnglish)
}

/// The English locales `languages` selects.
#[must_use]
pub(crate) fn english_locales(languages: &[String]) -> EnglishLocales {
    let mut locales = EnglishLocales::default();

    for language in languages {
        match classify(language) {
            Kind::NotEnglish => {}
            Kind::GenericEnglish => locales.generic = true,
            Kind::Regional(region) => {
                if !locales.regions.contains(&region) {
                    locales.regions.push(region);
                }
            }
        }
    }

    locales
}

/// The region-specific corrections `locales` selects, as corpus text, or `None` when no specific
/// region is configured.
///
/// For each word family, every spelling that is not valid in a configured region is corrected to
/// the configured spelling. With one region that is a single certain correction; with several it
/// offers each configured spelling, so a mixed-locale run never claims one regional form is the
/// answer. A spelling that is already valid in a configured region is left alone: the dictionaries
/// accept it, so the corpus is never asked about it.
#[must_use]
pub(crate) fn regional_corrections(locales: &EnglishLocales) -> Option<String> {
    if locales.regions.is_empty() {
        return None;
    }

    let mut out = String::new();

    for group in groups() {
        let mut targets: Vec<&str> = Vec::new();
        for &region in &locales.regions {
            let spelling = group.spelling(region);
            if !targets.contains(&spelling) {
                targets.push(spelling);
            }
        }

        for spelling in group.spellings() {
            if targets.contains(&spelling) {
                continue;
            }

            let _ = writeln!(out, "{spelling},{}", targets.join(","));
        }
    }

    (!out.is_empty()).then_some(out)
}

/// The regional correction a single run's locales assign to `word`, and the locale that chose it.
///
/// For `why`: it says not only that a correction is regional but which configured English selected
/// it. `None` when no configured region rewrites the word.
#[must_use]
pub(crate) fn locale_of_correction(locales: &EnglishLocales, word: &str) -> Option<String> {
    if locales.regions.is_empty() {
        return None;
    }

    let lowered = word.to_lowercase();

    for group in groups() {
        if !group.spellings().iter().any(|spelling| spelling.eq_ignore_ascii_case(&lowered)) {
            continue;
        }

        let mut chosen: Vec<Region> = Vec::new();
        for &region in &locales.regions {
            if group.spelling(region).eq_ignore_ascii_case(&lowered) {
                return None;
            }
            if !chosen.iter().any(|&already| group.spelling(already) == group.spelling(region)) {
                chosen.push(region);
            }
        }

        let names: Vec<&str> = chosen.iter().map(|region| region.name()).collect();
        return Some(names.join(
            // #[gamma::skip(literal.str_to_empty, literal.str_to_xyzzy, tag = "equivalent", reason = "Every current REGIONAL family has at most two distinct spellings. A reported input spelling is one of them; any configured region accepting it returns None. Therefore all selected replacements for a reported word share the other spelling, chosen is deduplicated to exactly one region, and names.join never uses a separator. A future three-spelling family would make this actionable.")]
            ", ",
        ));
    }

    None
}

/// One word family and its four regional spellings.
struct Group<'a> {
    us: &'a str,
    gb: &'a str,
    ca: &'a str,
    au: &'a str,
}

impl<'a> Group<'a> {
    const fn spelling(&self, region: Region) -> &'a str {
        match region {
            Region::Us => self.us,
            Region::Gb => self.gb,
            Region::Ca => self.ca,
            Region::Au => self.au,
        }
    }

    /// The distinct spellings in the family, in a stable order.
    fn spellings(&self) -> Vec<&'a str> {
        let mut spellings = Vec::with_capacity(
            // #[gamma::skip(literal.int_decrement, literal.int_increment, literal.int_to_one, literal.int_to_zero, tag = "performance-only", reason = "The literal is only Vec::with_capacity's initial reservation; push grows the vector as needed, so the spellings and their order are unchanged.")]
            4,
        );
        for spelling in [self.us, self.gb, self.ca, self.au] {
            if !spellings.contains(&spelling) {
                spellings.push(spelling);
            }
        }

        spellings
    }
}

/// Every word family in the regional table.
fn groups() -> impl Iterator<Item = Group<'static>> {
    REGIONAL.lines().filter_map(|line| {
        let line = line.trim();
        // #[gamma::skip(logical.or_remove_left, tag = "equivalent", reason = "An empty trimmed line splits into one empty first field, which the us filter below rejects with the same None the guard returns.")]
        if line.is_empty() || line.starts_with('#') {
            return None;
        }

        let mut fields = line.split(',');
        // #[gamma::skip(try.propagate_to_unwrap, tag = "equivalent", reason = "REGIONAL is a compile-time constant with no non-comment line whose first field is empty, and blank lines return above, so this filter never yields None.")]
        let us = fields.next().filter(|field| !field.is_empty())?;
        let column = |field: Option<&'static str>| field.filter(|value| !value.is_empty()).unwrap_or(us);

        Some(Group {
            us,
            gb: column(fields.next()),
            ca: column(fields.next()),
            au: column(fields.next()),
        })
    })
}

#[cfg(test)]
mod tests {
    use super::{Region, english_locales, groups, locale_of_correction, regional_corrections};

    #[test]
    fn a_non_english_configuration_selects_no_english_corpus() {
        let locales = english_locales(&[String::from("de_DE"), String::from("fr_FR")]);

        assert!(locales.is_empty());
        assert_eq!(regional_corrections(&locales), None);
    }

    #[test]
    fn english_identifiers_are_recognized_however_they_are_written() {
        for name in ["en", "en_US", "en-US", "EN_us", "En-Us"] {
            let locales = english_locales(&[name.to_owned()]);
            assert!(!locales.is_empty(), "{name} is English");
        }

        assert_eq!(english_locales(&[String::from("en_US")]).regions(), [Region::Us]);
        assert_eq!(english_locales(&[String::from("en-gb")]).regions(), [Region::Gb]);
        assert_eq!(english_locales(&[String::from("en")]).regions().len(), 0);
        assert_eq!(english_locales(&[String::from("en_NZ")]).regions().len(), 0);
        assert!(!english_locales(&[String::from("en_NZ")]).is_empty());
    }

    #[test]
    fn a_single_region_corrects_other_spellings_to_its_own() {
        let british = english_locales(&[String::from("en_GB")]);
        let corrections = regional_corrections(&british).expect("British corrections");

        assert!(corrections.lines().any(|line| line == "color,colour"), "{corrections}");
        assert!(
            !corrections.lines().any(|line| line.starts_with("colour,")),
            "colour is valid in en_GB"
        );

        let american = english_locales(&[String::from("en_US")]);
        let corrections = regional_corrections(&american).expect("American corrections");
        assert!(corrections.lines().any(|line| line == "colour,color"), "{corrections}");
    }

    #[test]
    fn canadian_mixes_british_and_american_spellings() {
        let canadian = english_locales(&[String::from("en_CA")]);
        let corrections = regional_corrections(&canadian).expect("Canadian corrections");

        // Canada keeps British `colour` but American `organize`.
        assert!(corrections.lines().any(|line| line == "color,colour"), "{corrections}");
        assert!(corrections.lines().any(|line| line == "organise,organize"), "{corrections}");
    }

    #[test]
    fn australian_prefers_british_style_spellings() {
        let australian = english_locales(&[String::from("en_AU")]);
        let corrections = regional_corrections(&australian).expect("Australian corrections");

        assert!(corrections.lines().any(|line| line == "color,colour"), "{corrections}");
        assert!(corrections.lines().any(|line| line == "organize,organise"), "{corrections}");
    }

    #[test]
    fn mixed_regions_leave_variant_words_to_the_dictionaries() {
        // With both American and British dictionaries loaded, both `color` and `colour` are
        // accepted, so neither is ever rejected and the corpus is never asked to choose between
        // them. The regional table therefore adds nothing, and no certainty is manufactured — the
        // ambiguity of an actual typo is left to the locale-neutral corpus, which offers both.
        let mixed = english_locales(&[String::from("en_US"), String::from("en_GB")]);

        assert_eq!(regional_corrections(&mixed), None);
    }

    #[test]
    fn a_word_valid_in_a_configured_region_reports_no_regional_locale() {
        let british = english_locales(&[String::from("en_GB")]);

        assert_eq!(locale_of_correction(&british, "color"), Some(String::from("en_GB")));
        assert_eq!(locale_of_correction(&british, "colour"), None);
        assert_eq!(locale_of_correction(&british, "teapot"), None);
    }

    #[test]
    fn every_regional_row_is_well_formed() {
        for group in groups() {
            assert!(!group.us.is_empty(), "the American spelling is required");
            assert!(
                group.spellings().len() >= 2,
                "a family with one spelling does not vary: {}",
                group.us
            );
        }
    }
}

#[cfg(test)]
mod service_regressions {
    use super::*;

    #[test]
    fn locale_explanations_skip_other_families_and_merge_shared_spellings() {
        assert_eq!(locale_of_correction(&english_locales(&[String::from("en")]), "colour"), None);
        assert_eq!(locale_of_correction(&english_locales(&[String::from("fr_FR")]), "colour"), None);
        let shared = english_locales(&[String::from("en_GB"), String::from("en_AU")]);
        assert_eq!(locale_of_correction(&shared, "color"), Some(String::from("en_GB")));
        assert_eq!(locale_of_correction(&shared, "COLOR"), Some(String::from("en_GB")));
        assert_eq!(locale_of_correction(&shared, "center"), Some(String::from("en_GB")));
        assert_eq!(locale_of_correction(&shared, "ſavior"), None);
        assert_eq!(locale_of_correction(&shared, "colour"), None);
        let mixed = english_locales(&[String::from("en_US"), String::from("en_GB")]);
        assert_eq!(locale_of_correction(&mixed, "color"), None);
        assert_eq!(locale_of_correction(&mixed, "colour"), None);
        assert_eq!(locale_of_correction(&shared, "completelyunrelated"), None);
    }

    #[test]
    fn regions_sharing_a_spelling_offer_it_once() {
        let shared = english_locales(&[String::from("en_GB"), String::from("en_CA")]);

        let corrections = regional_corrections(&shared).unwrap();

        assert!(corrections.lines().any(|line| line == "color,colour"), "{corrections}");
        assert!(!corrections.contains("colour,colour"), "{corrections}");
    }

    #[test]
    fn a_region_named_twice_is_selected_once() {
        let locales = english_locales(&[String::from("en_US"), String::from("en-us")]);

        assert_eq!(locales.regions(), [Region::Us]);
    }

    #[test]
    fn a_family_lists_each_spelling_once_in_region_order() {
        let family = Group {
            us: "color",
            gb: "colour",
            ca: "colour",
            au: "colour",
        };

        assert_eq!(family.spellings(), ["color", "colour"]);
    }
}
