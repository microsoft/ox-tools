// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::fs;
use std::slice::from_ref;

use tempfile::tempdir;

use super::*;

#[test]
fn a_fix_requires_the_path_to_still_be_an_unused_nonmember() {
    let doc = "[workspace.dependencies]\nalias = { path = 'missing/../link', package = 'member' }\n"
        .parse()
        .unwrap();
    let Catalog::Workspace(catalog) = catalog(&doc).unwrap() else {
        panic!("fixture declares a workspace")
    };
    let member = Path::new("../../workspace/member/Cargo.toml");
    let inheritance = Inheritance {
        keys: BTreeSet::new(),
        declarations: BTreeSet::new(),
        inputs: vec![ManifestInput {
            path: member.into(),
            contents: String::new(),
        }],
    };
    let inspect = |first, second| {
        let mut resolutions = [first, second].into_iter();
        partition(&catalog, &inheritance, Path::new("../../workspace"), Some(|| Ok(())), |path| {
            assert_eq!(path, Path::new("../../workspace/link/Cargo.toml"));
            resolutions.next().unwrap()
        })
    };
    let missing = || Err(io::Error::from(ErrorKind::NotFound));
    let denied = || Err(io::Error::from(ErrorKind::PermissionDenied));
    for original in [missing(), Ok(PathBuf::from("nonmember/Cargo.toml"))] {
        assert_eq!(
            inspect(original, Ok(member.into())).unwrap_err().message(),
            "catalog entry 'alias' now points to a workspace member; not writing"
        );
    }
    for error in [inspect(denied(), missing()), inspect(missing(), denied())] {
        let error = error.unwrap_err();
        assert_eq!(
            error.source().unwrap().downcast_ref::<io::Error>().unwrap().kind(),
            ErrorKind::PermissionDenied
        );
    }
    assert_eq!(inspect(missing(), missing()).unwrap(), (vec!["alias".to_owned()], vec![]));
}

#[test]
fn only_a_missing_manifest_rules_out_membership_after_a_lookup_failure() {
    let classify = |kind: ErrorKind| points_to_member(Path::new("dep/Cargo.toml"), &BTreeSet::new(), |_| Err(io::Error::from(kind)));
    for absent in [ErrorKind::NotFound, ErrorKind::NotADirectory] {
        assert!(!classify(absent).unwrap());
    }
    let denied = classify(ErrorKind::PermissionDenied).unwrap_err();
    assert_eq!(
        denied
            .source()
            .and_then(|source| source.downcast_ref::<io::Error>())
            .map(io::Error::kind),
        Some(ErrorKind::PermissionDenied)
    );
}

#[test]
fn survivor_implicit_feature_references_do_not_treat_nul_as_a_slash() {
    let manifest = "[features]\nselected = [\"optional\\u0000name\"]\n".parse().unwrap();
    let references = feature_references(&manifest);
    assert!(references.explicit.is_empty());
    assert_eq!(references.implicit_optional, BTreeSet::from(["optional\0name".to_owned()]));
}

#[test]
fn declaration_keys_are_preserved_and_non_table_targets_are_ignored() {
    let manifest = "[dependencies]\nmy-hyphen-name = \"1\"\n[target]\ninvalid = 7\n"
        .parse()
        .expect("fixture TOML is valid");
    let declarations = declared_dependencies(&manifest);
    assert_eq!(declarations.len(), 1);
    assert_eq!(declarations[0].name, "my-hyphen-name");
}

#[test]
fn feature_dependency_forms_split_only_the_actual_slash_separator() {
    for (feature, expected) in [
        ("dep:direct", Some("direct")),
        ("dependency/enabled", Some("dependency")),
        ("dependency?/enabled", Some("dependency")),
        ("prefixxdependency/enabled", Some("prefixxdependency")),
        ("prefix\0dependency/enabled", Some("prefix\0dependency")),
        ("local-feature", None),
        ("containsx", None),
    ] {
        assert_eq!(feature_dependency(feature), expected, "{feature:?}");
    }
}

#[test]
fn unknown_dependency_feature_paths_are_not_implicit_optional_features() {
    let manifest = "[dependencies]\noptional = {version = \"1\", optional = true}\n[features]\nfixture = [\"optional/\", \"other/x\"]\n"
        .parse()
        .expect("fixture TOML is valid");
    let references = feature_references(&manifest);
    assert!(references.implicit_optional.is_empty());
    assert!(references.explicit.contains("optional"));
}

#[test]
fn bare_optional_dependencies_with_x_are_still_feature_references() {
    let manifest = concat!(
        "[dependencies]\n",
        "extra = {version = '1', optional = true}\n",
        "[features]\n",
        "enabled = ['extra']\n",
        "local = ['enabled']\n",
    )
    .parse()
    .expect("fixture TOML is valid");

    let references = feature_references(&manifest);
    assert_eq!(references.implicit_optional, BTreeSet::from(["extra".to_owned()]));
    assert!(references.explicit.is_empty());

    let declarations = declared_dependencies(&manifest);
    assert_eq!(declarations.len(), 1);
    assert!(declarations[0].feature_referenced);
}

#[test]
fn declarations_include_target_specific_sections() {
    let manifest = r#"
[dependencies]
normal = "1"

[target.'cfg(windows)'.dev-dependencies]
development = "1"

[target.'cfg(unix)'.build-dependencies]
build = "1"
"#
    .parse()
    .expect("fixture manifest is valid");

    let declared = declared_dependencies(&manifest);
    assert_eq!(declared.len(), 3);
    assert_eq!(declared[0].section, Section::Normal);
    assert_eq!(declared[0].target, None);
    assert!(!declared[0].feature_referenced);
    assert_eq!(declared[1].section, Section::Development);
    assert_eq!(declared[1].target.as_deref(), Some("cfg(windows)"));
    assert_eq!(declared[2].section, Section::Build);
    assert_eq!(declared[2].target.as_deref(), Some("cfg(unix)"));
}

#[test]
fn legacy_underscore_tables_declare_and_inherit_unless_shadowed() {
    // Before edition 2024 Cargo reads `dev_dependencies` and `build_dependencies`, but ignores them when the
    // hyphenated table of the same scope is present.
    let manifest: DocumentMut = r"
[dev_dependencies]
development = { workspace = true }

[build_dependencies]
ignored = { workspace = true }

[build-dependencies]
build = { workspace = true }

[target.'cfg(unix)'.build_dependencies]
targeted = { workspace = true }
"
    .parse()
    .expect("fixture manifest is valid");

    let declared: Vec<_> = declared_dependencies(&manifest)
        .into_iter()
        .map(|row| (row.name, row.section, row.target))
        .collect();
    assert_eq!(
        declared,
        [
            ("development".to_owned(), Section::Development, None),
            ("build".to_owned(), Section::Build, None),
            ("targeted".to_owned(), Section::Build, Some("cfg(unix)".to_owned())),
        ]
    );
    let mut inherited = BTreeSet::new();
    collect_inherited(&manifest, &mut inherited);
    assert_eq!(inherited, BTreeSet::from(["build", "development", "targeted"].map(str::to_owned)));
}

#[test]
fn a_dependency_key_that_is_not_a_table_declares_nothing() {
    let manifest: DocumentMut = "dev_dependencies = 1\n".parse().expect("fixture manifest is valid");

    assert!(declared_dependencies(&manifest).is_empty());
}

#[test]
fn dependencies_required_by_features_are_identified() {
    let manifest = r#"
[dependencies]
required = "1"
bare_required = "1"
plain = { version = "1", optional = true }
explicit = { version = "1", optional = true }
forwarded = { version = "1", optional = true }
weak = { version = "1", optional = true }
bare = { version = "1", optional = true }
shadowed = { version = "1", optional = true }

[features]
api = ["required/std", "bare_required", "dep:explicit", "forwarded/derive", "weak?/std", "bare", "shadowed"]
shadowed = []
"#
    .parse()
    .expect("fixture manifest is valid");

    let declared = declared_dependencies(&manifest);
    assert!(declared[0].feature_referenced, "required dependency features need the declaration");
    assert!(
        !declared[1].feature_referenced,
        "a bare required dependency is not an implicit optional feature"
    );
    assert!(!declared[2].feature_referenced);
    assert!(declared[3].feature_referenced);
    assert!(declared[4].feature_referenced);
    assert!(declared[5].feature_referenced);
    assert!(
        declared[6].feature_referenced,
        "bare implicit optional feature enables the dependency"
    );
    assert!(
        !declared[7].feature_referenced,
        "a same-named explicit feature shadows the implicit optional feature"
    );
}

#[test]
#[cfg_attr(miri, ignore = "uses temporary filesystem manifests")]
fn inheritance_retains_every_exact_manifest_input() {
    let directory = tempdir().expect("temporary directory");
    let first = directory.path().join("first.toml");
    let second = directory.path().join("second.toml");
    let first_text = "[dependencies]\nserde = { workspace = true }\n";
    let second_text = "[dev-dependencies]\ninsta = { workspace = true }\n";
    fs::write(&first, first_text).expect("first manifest");
    fs::write(&second, second_text).expect("second manifest");

    let inheritance = inherited(&[first.clone(), second.clone()]).expect("inheritance");

    assert_eq!(inheritance.keys, BTreeSet::from(["insta".to_owned(), "serde".to_owned()]));
    assert_eq!(inheritance.inputs.len(), 2);
    assert_eq!(inheritance.inputs[0].path, first);
    assert_eq!(inheritance.inputs[0].contents, first_text);
    assert_eq!(inheritance.inputs[1].path, second);
    assert_eq!(inheritance.inputs[1].contents, second_text);
}

#[test]
fn catalog_returns_shape_errors_instead_of_panicking() {
    for (text, expected) in [
        (
            "[workspace]\ndependencies = \"invalid\"\n",
            "[workspace.dependencies] must be a table",
        ),
        (
            "[workspace.metadata.unused-deps]\nallowed = \"invalid\"\n",
            "allowed must be an array",
        ),
        (
            "[workspace.metadata.unused-deps]\nallowed = [1]\n",
            "allowed must contain only strings",
        ),
    ] {
        let manifest = parse_manifest(text, Path::new("Cargo.toml")).expect("fixture parses");
        let error = catalog(&manifest).err().expect("invalid configuration must be rejected");
        assert!(error.to_string().contains(expected), "unexpected error: {error}");
    }
}

#[test]
#[cfg_attr(miri, ignore = "uses temporary filesystem manifests")]
fn inheritance_returns_read_and_parse_errors_instead_of_panicking() {
    let directory = tempdir().expect("temporary directory");
    let missing = directory.path().join("missing.toml");
    let read_error = inherited(from_ref(&missing)).err().expect("missing manifest must fail");
    assert!(
        read_error.to_string().contains(&format!("failed to read {}", missing.display())),
        "unexpected error: {read_error}"
    );

    let malformed = directory.path().join("malformed.toml");
    fs::write(&malformed, "[package").expect("malformed manifest");
    let parse_error = inherited(from_ref(&malformed)).err().expect("malformed manifest must fail");
    assert!(
        parse_error
            .to_string()
            .contains(&format!("failed to parse {}", malformed.display())),
        "unexpected error: {parse_error}"
    );
}
