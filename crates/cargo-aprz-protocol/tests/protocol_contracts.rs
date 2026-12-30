// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::collections::BTreeMap;

use cargo_aprz_protocol::{
    AdvisoryCountsPayload, ArtifactEnvelope, ArtifactKind, CatalogBlobKind, CrateCatalogPayload, CrateVersionKey, HostingIssuePayload,
    HostingPayload, HostingPullRequestPayload, RepoSpec, StatusEnvelope, VersionCatalogPayload, artifact_blob_path,
    catalog_generation_blob_path, code_url_path, coverage_url_path, crate_url_path, decode_storage_key, docs_url_path, encode_storage_key,
    git_url_path, hosting_url_path, version_url_path,
};
use semver::Version;
use serde_json::json;
use url::Url;

#[test]
fn repository_spec_normalizes_transport_and_extra_path_segments() {
    let url = Url::parse("HTTPS://secret-user:secret-password@GitHub.COM:8443/Serde-RS/Serde.git/tree/main?tab=readme#files")
        .expect("test URL is valid");

    let spec = RepoSpec::parse(&url).expect("repository identity has two path segments");

    assert_eq!(spec.host(), "github.com");
    assert_eq!(spec.owner(), "serde-rs");
    assert_eq!(spec.repo(), "serde");
    assert_eq!(spec.url().as_str(), "https://github.com/serde-rs/serde");
}

#[test]
fn repository_spec_decodes_text_without_creating_segments() {
    let url = Url::parse("https://example.com/my%20owner/acme%2Fteam%5Crepo.git").expect("test URL is valid");

    let spec = RepoSpec::parse(&url).expect("encoded separators stay within their segments");

    assert_eq!(spec.owner(), "my owner");
    assert_eq!(spec.repo(), "acme/team\\repo");
    assert_eq!(spec.url().as_str(), "https://example.com/my%20owner/acme%2Fteam%5Crepo");
}

#[test]
fn repository_spec_preserves_single_and_double_encoded_separators_across_representations() {
    let encoded = RepoSpec::parse(&Url::parse("https://example.com/a%2Fb/a%5Cb").expect("single-encoded test URL is valid"))
        .expect("single-encoded repository parses");
    let literal_percent = RepoSpec::parse(&Url::parse("https://example.com/a%252Fb/a%255Cb").expect("double-encoded test URL is valid"))
        .expect("double-encoded repository parses");

    assert_eq!(encoded.owner(), "a/b");
    assert_eq!(encoded.repo(), "a\\b");
    assert_eq!(literal_percent.owner(), "a%2Fb");
    assert_eq!(literal_percent.repo(), "a%5Cb");
    assert_ne!(encoded, literal_percent);
    assert_eq!(encoded.url().as_str(), "https://example.com/a%2Fb/a%5Cb");
    assert_eq!(literal_percent.url().as_str(), "https://example.com/a%252Fb/a%255Cb");
    assert_eq!(
        RepoSpec::from_parts("example.com", "a/b", "a\\b").expect("decoded parts are valid"),
        encoded
    );
    assert_eq!(
        RepoSpec::from_parts("example.com", "a%2Fb", "a%5Cb").expect("literal percent parts are valid"),
        literal_percent
    );

    let encoded_json = serde_json::to_value(&encoded).expect("single-encoded repository serializes");
    let literal_percent_json = serde_json::to_value(&literal_percent).expect("double-encoded repository serializes");
    assert_eq!(encoded_json, json!({"host":"example.com","owner":"a/b","repo":"a\\b"}));
    assert_eq!(literal_percent_json, json!({"host":"example.com","owner":"a%2Fb","repo":"a%5Cb"}));
    assert_eq!(
        serde_json::from_value::<RepoSpec>(encoded_json).expect("single-encoded repository round-trips"),
        encoded
    );
    assert_eq!(
        serde_json::from_value::<RepoSpec>(literal_percent_json).expect("double-encoded repository round-trips"),
        literal_percent
    );
    assert_eq!(hosting_url_path(&encoded), "/v1/repos/example.com/a%2Fb/a%5Cb/hosting");
    assert_eq!(hosting_url_path(&literal_percent), "/v1/repos/example.com/a%252Fb/a%255Cb/hosting");
    assert_eq!(
        artifact_blob_path(ArtifactKind::Hosting, "", "", Some(&encoded)).expect("encoded repository artifact"),
        "worker-artifacts/hosting/example.com/a%2Fb/a%5Cb.json"
    );
    assert_eq!(
        artifact_blob_path(ArtifactKind::Hosting, "", "", Some(&literal_percent)).expect("literal-percent repository artifact"),
        "worker-artifacts/hosting/example.com/a%252Fb/a%255Cb.json"
    );
}

#[test]
fn repository_spec_removes_encoded_git_suffix_before_serde_round_trips() {
    let mixed_case = RepoSpec::parse(&Url::parse("https://example.com/Owner/Repo.Git").expect("mixed-case suffix URL is valid"))
        .expect("mixed-case suffix repository parses");
    let encoded_dot = RepoSpec::parse(&Url::parse("https://example.com/Owner/Repo%2Egit").expect("encoded suffix URL is valid"))
        .expect("encoded suffix repository parses");

    assert_eq!(mixed_case, encoded_dot);
    assert_eq!(mixed_case.repo(), "Repo");
    assert_eq!(mixed_case.url().as_str(), "https://example.com/Owner/Repo");

    let serialized = serde_json::to_value(&mixed_case).expect("repository serializes");
    let round_tripped: RepoSpec = serde_json::from_value(serialized).expect("repository deserializes");

    assert_eq!(round_tripped, mixed_case);
    assert_eq!(round_tripped.url(), mixed_case.url());
}

#[test]
fn repository_spec_serializes_only_canonical_components() {
    let spec = RepoSpec::parse(&Url::parse("https://GitHub.com/Owner/Repo/tree/main").expect("valid URL")).expect("valid repository");

    let encoded = serde_json::to_value(&spec).expect("repository specification serializes");
    let decoded: RepoSpec = serde_json::from_value(encoded.clone()).expect("repository specification deserializes");

    assert_eq!(encoded, json!({"host":"github.com","owner":"owner","repo":"repo"}));
    assert_eq!(decoded, spec);
}

#[test]
fn repository_spec_ignores_legacy_url_during_deserialization() {
    let spec: RepoSpec = serde_json::from_value(json!({
        "host":"github.com",
        "owner":"Owner",
        "repo":"Repo",
        "url":"http://example.invalid/not-the-repository"
    }))
    .expect("legacy wire field does not bypass component normalization");

    assert_eq!(spec, RepoSpec::from_parts("github.com", "Owner", "Repo").expect("valid components"));
    assert_eq!(spec.url().as_str(), "https://github.com/owner/repo");
}

#[test]
fn repository_spec_canonicalizes_http_and_https_as_https() {
    let http = RepoSpec::parse(&Url::parse("http://GitHub.com/Owner/Repo").expect("HTTP URL is valid")).expect("HTTP repository parses");
    let https =
        RepoSpec::parse(&Url::parse("https://github.com/owner/repo").expect("HTTPS URL is valid")).expect("HTTPS repository parses");

    assert_eq!(http, https);
    assert_eq!(
        serde_json::from_value::<RepoSpec>(serde_json::to_value(&http).expect("HTTP repository serializes"))
            .expect("HTTP repository round-trips"),
        https
    );
    assert_eq!(http.url().as_str(), "https://github.com/owner/repo");
}

#[test]
fn crate_key_preserves_case_and_complete_semver() {
    let key = CrateVersionKey::new("My_Crate", &Version::parse("1.2.3-alpha.1+Build.007").expect("valid SemVer"));

    assert_eq!(key.name(), "My_Crate");
    assert_eq!(key.version(), "1.2.3-alpha.1+Build.007");
}

#[test]
fn storage_keys_are_safe_and_reversible() {
    for input in [
        "simple",
        "Upper-Case_1.2",
        "a/b",
        "a\\b",
        "a#b?c",
        "line\nbreak",
        "Привет",
        "+build%raw",
    ] {
        let encoded = encode_storage_key(input);

        assert!(
            encoded
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'%' | b'-' | b'_' | b'.')),
            "{input:?} encoded to unsafe key {encoded:?}"
        );
        assert_eq!(decode_storage_key(&encoded).as_deref(), Some(input));
    }
    assert_eq!(decode_storage_key("%ZZ"), None);
}

#[test]
fn catalog_and_worker_paths_use_canonical_namespaces() {
    assert_eq!(
        catalog_generation_blob_path("generation/1", CatalogBlobKind::Crates),
        "catalog/generation%2F1/crates.snapshot"
    );
    let repo = RepoSpec::from_parts("github.com", "Owner", "Repo").expect("valid repository");

    assert_eq!(
        artifact_blob_path(ArtifactKind::Code, "MyCrate", "1.0.0+build.1", None).expect("crate artifact"),
        "worker-artifacts/code/MyCrate/1.0.0%2Bbuild.1.json"
    );
    assert_eq!(
        artifact_blob_path(ArtifactKind::Hosting, "", "", Some(&repo)).expect("repository artifact"),
        "worker-artifacts/hosting/github.com/owner/repo.json"
    );
}

#[test]
fn all_public_url_paths_share_canonical_segment_encoding() {
    let repo = RepoSpec::from_parts("github.com", "Owner Name", "Repo+Name").expect("valid repository");

    assert_eq!(crate_url_path("My Crate"), "/v1/crates/My%20Crate");
    assert_eq!(version_url_path("MyCrate", "1.2.3+Build"), "/v1/crates/MyCrate/1.2.3%2BBuild");
    assert_eq!(code_url_path("MyCrate", "1.2.3"), "/v1/crates/MyCrate/1.2.3/code");
    assert_eq!(docs_url_path("MyCrate", "1.2.3"), "/v1/crates/MyCrate/1.2.3/docs");
    assert_eq!(git_url_path(&repo), "/v1/repos/github.com/owner%20name/repo%2Bname/git");
    assert_eq!(hosting_url_path(&repo), "/v1/repos/github.com/owner%20name/repo%2Bname/hosting");
    assert_eq!(coverage_url_path(&repo), "/v1/repos/github.com/owner%20name/repo%2Bname/coverage");
}

#[test]
fn status_envelope_has_exact_ready_pending_and_unavailable_shapes() {
    assert_eq!(
        serde_json::to_value(StatusEnvelope::ready(json!({"value": 7}))).expect("ready serializes"),
        json!({"status":"ready","schema_version":1,"data":{"value":7}})
    );
    assert_eq!(
        serde_json::to_value(StatusEnvelope::<()>::pending(30)).expect("pending serializes"),
        json!({"status":"pending","schema_version":1,"retry_after_seconds":30})
    );
    assert_eq!(
        serde_json::to_value(StatusEnvelope::<()>::unavailable()).expect("unavailable serializes"),
        json!({"status":"unavailable","schema_version":1})
    );

    let pending: StatusEnvelope<()> = serde_json::from_value(json!({
        "status":"pending",
        "schema_version":1,
        "retry_after_seconds":15
    }))
    .expect("pending shape deserializes");
    assert_eq!(pending.status(), cargo_aprz_protocol::Status::Pending);
}

#[test]
fn status_envelope_rejects_an_unknown_schema_version() {
    let error = serde_json::from_value::<StatusEnvelope<()>>(json!({
        "status":"unavailable",
        "schema_version":2
    }))
    .expect_err("unknown schemas must not be interpreted as current contracts");

    assert!(error.to_string().contains("unsupported"));
}

#[test]
fn status_envelope_accepts_additive_top_level_fields() {
    let envelope: StatusEnvelope<()> = serde_json::from_value(json!({
        "status":"pending",
        "schema_version":1,
        "retry_after_seconds":15,
        "future_field":"new-value"
    }))
    .expect("additive top-level fields are forward compatible");

    assert_eq!(envelope.status(), cargo_aprz_protocol::Status::Pending);
}

#[test]
fn artifact_envelope_only_exposes_data_or_expiry_for_its_state() {
    let ready = serde_json::to_value(ArtifactEnvelope::ready(10, json!({"value":7}))).expect("ready serializes");
    let unavailable = serde_json::to_value(ArtifactEnvelope::<serde_json::Value>::unavailable(10, 20)).expect("unavailable serializes");

    assert_eq!(
        ready,
        json!({"status":"ready","schema_version":1,"collected_at":10,"data":{"value":7}})
    );
    assert_eq!(
        unavailable,
        json!({"status":"unavailable","schema_version":1,"collected_at":10,"expires_at":20})
    );
}

#[test]
fn unavailable_artifact_rejects_missing_expiry() {
    _ = serde_json::from_value::<ArtifactEnvelope<serde_json::Value>>(json!({
        "status":"unavailable",
        "schema_version":1,
        "collected_at":10
    }))
    .expect_err("unavailable artifacts require an expiry");
}

#[test]
fn unavailable_artifact_rejects_null_expiry() {
    _ = serde_json::from_value::<ArtifactEnvelope<serde_json::Value>>(json!({
        "status":"unavailable",
        "schema_version":1,
        "collected_at":10,
        "expires_at":null
    }))
    .expect_err("unavailable artifact expiry must be an integer");
}

#[test]
fn artifact_envelope_accepts_additive_top_level_fields() {
    let envelope: ArtifactEnvelope<serde_json::Value> = serde_json::from_value(json!({
        "status":"ready",
        "schema_version":1,
        "collected_at":10,
        "data":{"value":7},
        "future_field":"new-value"
    }))
    .expect("additive top-level fields are forward compatible");

    assert_eq!(envelope.data(), Some(&json!({"value":7})));
}

#[test]
fn compact_hosting_payload_round_trips_documented_field_names() {
    let payload = HostingPayload {
        collected_at: 1_761_100_000,
        stars: 27_500,
        forks: 2_600,
        subscribers: 310,
        label_table: vec!["C-bug".to_string(), "regression".to_string()],
        issues: vec![HostingIssuePayload {
            c: 1_760_000_000,
            x: Some(1_759_500_000),
            o: true,
            l: vec![0],
        }],
        pull_requests: vec![HostingPullRequestPayload {
            c: 1_761_000_000,
            x: Some(1_761_050_000),
            m: Some(1_761_050_000),
            o: false,
        }],
    };

    let bytes = serde_json::to_vec(&payload).expect("hosting payload serializes");
    let round_tripped: HostingPayload = serde_json::from_slice(&bytes).expect("hosting payload deserializes");

    assert_eq!(round_tripped, payload);
    let encoded = String::from_utf8(bytes).expect("JSON is UTF-8");
    assert!(encoded.contains("\"label_table\""));
    assert!(encoded.contains("\"pull_requests\""));
}

#[test]
fn compact_hosting_payload_deserializes_the_backend_api_fixture() {
    let payload: HostingPayload =
        serde_json::from_str(include_str!("fixtures/hosting_payload.json")).expect("backend API fixture deserializes");

    assert_eq!(payload.label_table, ["C-bug", "A-tokio", "E-easy", "regression"]);
    assert_eq!(payload.issues.len(), 2);
    assert_eq!(payload.pull_requests.len(), 1);
}

#[test]
fn catalog_payload_round_trips_without_dropping_build_metadata_or_repository() {
    let catalog = CrateCatalogPayload {
        name: "MyCrate".to_string(),
        created_at: 1,
        updated_at: 2,
        repository: Some("https://github.com/Owner/Repo".to_string()),
        categories: Vec::new(),
        keywords: Vec::new(),
        owners: Vec::new(),
        monthly_downloads: Vec::new(),
        downloads: 3,
        dependents: 4,
        versions_last_90_days: 5,
        versions_last_180_days: 6,
        versions_last_365_days: 7,
        total_advisories: AdvisoryCountsPayload::default(),
        latest_version: "1.2.3+Build.7".to_string(),
        catalog_updated_at: 8,
    };
    let version = VersionCatalogPayload {
        name: "MyCrate".to_string(),
        version: "1.2.3+Build.7".to_string(),
        description: String::new(),
        homepage: None,
        documentation: None,
        license: "MIT".to_string(),
        rust_version: "1.97".to_string(),
        edition: Some("2024".to_string()),
        features: BTreeMap::new(),
        created_at: 1,
        updated_at: 2,
        yanked: false,
        downloads: 3,
        monthly_downloads: Vec::new(),
        advisories: AdvisoryCountsPayload::default(),
        repo_spec: Some(RepoSpec::from_parts("github.com", "Owner", "Repo").expect("valid repository")),
    };

    let catalog_bytes = serde_json::to_vec(&catalog).expect("catalog payload serializes");
    let version_bytes = serde_json::to_vec(&version).expect("version payload serializes");

    assert_eq!(
        serde_json::from_slice::<CrateCatalogPayload>(&catalog_bytes).expect("catalog payload deserializes"),
        catalog
    );
    assert_eq!(
        serde_json::from_slice::<VersionCatalogPayload>(&version_bytes).expect("version payload deserializes"),
        version
    );
}
