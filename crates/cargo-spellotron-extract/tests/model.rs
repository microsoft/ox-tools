// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Tests exercising the crate's public API.

mod language {
    use std::collections::HashSet;
    use std::path::{Path, PathBuf};

    use cargo_spellotron_extract::Language;

    #[test]
    fn directives_choose_the_preferred_inert_comment_form() {
        for (language, expected) in [
            (Language::Php, "// spellotron:ignore-file"),
            (Language::Rust, "// spellotron:ignore-file"),
            (Language::Html, "<!-- spellotron:ignore-file -->"),
            (Language::Css, "/* spellotron:ignore-file */"),
            (Language::Markdown, "<!-- spellotron:ignore-file -->"),
            (Language::PlainText, "spellotron:ignore-file"),
        ] {
            assert_eq!(language.line_directive("spellotron:ignore-file").as_deref(), Some(expected));
        }
    }

    #[test]
    fn extensions_map_to_their_language() {
        assert_eq!(Language::from_extension("rs"), Some(Language::Rust));
        assert_eq!(Language::from_extension("py"), Some(Language::Python));
        assert_eq!(Language::from_extension("tsx"), Some(Language::TypeScript));
    }

    #[test]
    fn extension_lookup_ignores_case() {
        assert_eq!(Language::from_extension("RS"), Some(Language::Rust));
        assert_eq!(Language::from_extension("Md"), Some(Language::Markdown));
    }

    #[test]
    fn an_unknown_extension_yields_none() {
        assert_eq!(Language::from_extension("wibble"), None);
        assert_eq!(Language::from_extension(""), None);
    }

    #[test]
    fn paths_map_to_their_language() {
        assert_eq!(Language::from_path(Path::new("src/main.rs")), Some(Language::Rust));
        assert_eq!(Language::from_path(Path::new("/a/b/README.md")), Some(Language::Markdown));
    }

    #[test]
    fn path_lookup_accepts_owned_and_borrowed_paths() {
        let owned = PathBuf::from("src/main.rs");
        assert_eq!(Language::from_path(owned), Some(Language::Rust));

        let borrowed = PathBuf::from("README.md");
        assert_eq!(Language::from_path(&borrowed), Some(Language::Markdown));
    }

    #[cfg(unix)]
    #[test]
    fn path_lookup_preserves_non_utf8_component_behavior() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;

        let non_utf8_stem = PathBuf::from(OsString::from_vec(b"main\xff.rs".to_vec()));
        assert_eq!(Language::from_path(non_utf8_stem), Some(Language::Rust));

        let non_utf8_extension = PathBuf::from(OsString::from_vec(b"main.\xff".to_vec()));
        assert_eq!(Language::from_path(non_utf8_extension), None);
    }

    #[test]
    fn a_path_with_no_extension_is_not_a_language() {
        assert_eq!(Language::from_path(Path::new("src/main")), None);
    }

    #[test]
    fn well_known_extensionless_files_are_recognized() {
        assert_eq!(Language::from_path(Path::new("Dockerfile")), Some(Language::Dockerfile));
        assert_eq!(Language::from_path(Path::new("a/b/Makefile")), Some(Language::Makefile));
        assert_eq!(Language::from_path(Path::new("makefile")), Some(Language::Makefile));
        assert_eq!(Language::from_path(Path::new("Justfile")), Some(Language::Shell));
    }

    #[test]
    fn a_name_that_only_looks_extensionless_still_uses_its_extension() {
        // The name table is consulted first, so it must not claim names that carry an extension of
        // their own.
        assert_eq!(Language::from_path(Path::new("Dockerfile.dev")), None);
        assert_eq!(Language::from_path(Path::new("service.dockerfile")), Some(Language::Dockerfile));
    }

    #[test]
    fn a_dotfile_is_not_mistaken_for_an_extension() {
        // `Path::extension` reports `None` for `.gitignore`, and the name table has to catch it.
        assert_eq!(Language::from_path(Path::new(".gitignore")), Some(Language::Shell));
    }

    #[test]
    fn every_language_appears_in_the_table_exactly_once() {
        let mut seen = HashSet::new();

        for &(language, _) in Language::ALL {
            assert!(seen.insert(language), "{language} is listed twice");
        }
    }

    #[test]
    fn no_extension_is_claimed_by_two_languages() {
        let mut seen = HashSet::new();

        for &(language, extensions) in Language::ALL {
            for extension in extensions {
                assert!(
                    seen.insert(*extension),
                    "{extension} is claimed by {language} and by another language"
                );
            }
        }
    }

    #[test]
    fn every_language_has_a_distinct_name() {
        let mut seen = HashSet::new();

        for &(language, _) in Language::ALL {
            assert!(seen.insert(language.name()), "the name {} is used twice", language.name());
        }
    }

    #[test]
    fn every_language_name_is_lowercase() {
        for &(language, _) in Language::ALL {
            assert_eq!(
                language.name(),
                language.name().to_lowercase(),
                "names are matched case sensitively"
            );
        }
    }

    #[test]
    fn languages_display_as_their_names() {
        assert_eq!(Language::CSharp.to_string(), "csharp");
    }
}

mod segment {
    use cargo_spellotron_extract::{Segment, SegmentKind};
    use cargo_spellotron_text::Span;

    #[test]
    fn a_segment_carries_its_kind_and_span() {
        let segment = Segment::new(SegmentKind::Comment, Span::new(2, 7));

        assert_eq!(segment.kind(), SegmentKind::Comment);
        assert_eq!(segment.span(), Span::new(2, 7));
    }

    #[test]
    fn text_yields_what_the_span_covers() {
        let segment = Segment::new(SegmentKind::Comment, Span::new(3, 8));

        assert_eq!(segment.text("// hello"), Some("hello"));
    }

    #[test]
    fn text_from_the_wrong_source_yields_none_rather_than_panicking() {
        let segment = Segment::new(SegmentKind::Comment, Span::new(2, 700));

        assert_eq!(segment.text("// hello"), None);
    }

    #[test]
    fn kind_names_are_stable_and_lowercase() {
        assert_eq!(SegmentKind::Comment.name(), "comment");
        assert_eq!(SegmentKind::DocComment.name(), "doc-comment");
        assert_eq!(SegmentKind::StringLiteral.name(), "string");
        assert_eq!(SegmentKind::Prose.name(), "prose");
        assert_eq!(SegmentKind::Identifier.name(), "identifier");
        assert_eq!(SegmentKind::FileName.name(), "filename");
    }

    #[test]
    fn kinds_display_as_their_names() {
        assert_eq!(SegmentKind::DocComment.to_string(), "doc-comment");
        assert_eq!(SegmentKind::FileName.to_string(), "filename");
    }
}
