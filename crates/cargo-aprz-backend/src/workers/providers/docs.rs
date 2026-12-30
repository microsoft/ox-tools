// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::collections::HashMap;
use std::io::{Cursor, Read};

use cargo_aprz_protocol::DocsPayload;
use ohno::{IntoAppError, app_err};
use serde::Deserialize;

use crate::rate_control::{UpstreamOutcome, UpstreamService};
use crate::workers::providers::{ProviderClient, ProviderConfig, bounded_body, endpoint};

const MAX_COMPRESSED_BYTES: u64 = 100 * 1024 * 1024;
const MAX_JSON_BYTES: u64 = 256 * 1024 * 1024;

/// Collects documentation metrics from one immutable docs.rs rustdoc document.
///
/// # Errors
///
/// Returns an error when the archive cannot be downloaded, decompressed, or parsed.
pub async fn collect(client: &ProviderClient, config: &ProviderConfig, target_key: &str) -> Result<DocsPayload, ohno::AppError> {
    collect_controlled(client, config, target_key)
        .await?
        .into_result(UpstreamService::DocsRs)
}

pub(crate) async fn collect_controlled(
    client: &ProviderClient,
    config: &ProviderConfig,
    target_key: &str,
) -> Result<UpstreamOutcome<DocsPayload>, ohno::AppError> {
    let (name, version) = target_key
        .rsplit_once('@')
        .filter(|(name, version)| !name.is_empty() && !version.is_empty())
        .ok_or_else(|| app_err!("docs target key must be '<crate>@<version>'"))?;
    let mut url = endpoint(&config.docs_rs_base_url, &format!("crate/{name}/{version}/json"))?;
    if url.query().is_none() {
        url.set_query(None);
    }
    let request = client
        .get(UpstreamService::DocsRs, url, "application/zstd, application/octet-stream")
        .await?;
    let response = match request {
        UpstreamOutcome::Ready(response) => response,
        UpstreamOutcome::Deferred(delay) => return Ok(UpstreamOutcome::Deferred(delay)),
    };
    let compressed = bounded_body(response, MAX_COMPRESSED_BYTES, "rustdoc JSON download").await?;
    calculate_payload(&compressed, name).map(UpstreamOutcome::Ready)
}

fn calculate_payload(compressed: &[u8], crate_name: &str) -> Result<DocsPayload, ohno::AppError> {
    let mut decoder = zstd::stream::read::Decoder::new(Cursor::new(compressed)).into_app_err("opening docs zstd stream")?;
    let mut json = Vec::new();
    (&mut decoder)
        .take(MAX_JSON_BYTES.saturating_add(1))
        .read_to_end(&mut json)
        .into_app_err("decompressing docs rustdoc JSON")?;
    if json.len() as u64 > MAX_JSON_BYTES {
        return Err(app_err!("decompressed rustdoc JSON exceeds the size limit"));
    }
    let format: FormatVersionPeek = deserialize_unbounded(&json).into_app_err("reading rustdoc JSON format version")?;
    match format.format_version {
        50 => calculate_v50(&json, crate_name),
        51 => calculate_v51(&json, crate_name),
        52 => calculate_v52(&json, crate_name),
        53 => calculate_v53(&json, crate_name),
        54 => calculate_v54(&json, crate_name),
        55 => calculate_v55(&json, crate_name),
        56 => calculate_v56(&json, crate_name),
        57 => calculate_v57(&json, crate_name),
        58 => calculate_v58(&json, crate_name),
        59 => calculate_v59(&json, crate_name),
        60 => calculate_v60(&json, crate_name),
        61 => calculate_v61(&json, crate_name),
        version => Err(app_err!("unsupported rustdoc JSON format version {version}")),
    }
}

#[derive(serde::Deserialize)]
struct FormatVersionPeek {
    format_version: u64,
}

fn deserialize_unbounded<T: for<'de> Deserialize<'de>>(json: &[u8]) -> Result<T, serde_json::Error> {
    let mut json_deserializer = serde_json::Deserializer::from_slice(json);
    json_deserializer.disable_recursion_limit();
    let value = {
        let deserializer = serde_stacker::Deserializer::new(&mut json_deserializer);
        T::deserialize(deserializer)?
    };
    json_deserializer.end()?;
    Ok(value)
}

macro_rules! version_support {
    ($name:ident, $module:ident) => {
        fn $name(json: &[u8], crate_name: &str) -> Result<DocsPayload, ohno::AppError> {
            let document: $module::Crate = deserialize_unbounded(json).into_app_err("parsing rustdoc JSON document")?;
            Ok(process_items(
                &document.index,
                &document.root,
                crate_name,
                |item| matches!(item.visibility, $module::Visibility::Public),
                |item| matches!(item.inner, $module::ItemEnum::Use(_)),
            ))
        }

        impl ItemLike for $module::Item {
            type Id = $module::Id;

            fn name(&self) -> Option<&str> {
                self.name.as_deref()
            }

            fn docs(&self) -> Option<&str> {
                self.docs.as_deref()
            }

            fn links(&self) -> &HashMap<String, Self::Id> {
                &self.links
            }
        }
    };
}

version_support!(calculate_v50, rustdoc_types_v50);
version_support!(calculate_v51, rustdoc_types_v51);
version_support!(calculate_v52, rustdoc_types_v52);
version_support!(calculate_v53, rustdoc_types_v53);
version_support!(calculate_v54, rustdoc_types_v54);
version_support!(calculate_v55, rustdoc_types_v55);
version_support!(calculate_v56, rustdoc_types_v56);
version_support!(calculate_v57, rustdoc_types_v57);
version_support!(calculate_v58, rustdoc_types_v58);
version_support!(calculate_v59, rustdoc_types_v59);
version_support!(calculate_v60, rustdoc_types_v60);
version_support!(calculate_v61, rustdoc_types_v61);

trait ItemLike {
    type Id;

    fn name(&self) -> Option<&str>;
    fn docs(&self) -> Option<&str>;
    fn links(&self) -> &HashMap<String, Self::Id>;
}

fn process_items<Id, Item>(
    index: &HashMap<Id, Item>,
    root: &Id,
    crate_name: &str,
    is_public: impl Fn(&Item) -> bool,
    is_reexport: impl Fn(&Item) -> bool,
) -> DocsPayload
where
    Id: Eq + core::hash::Hash,
    Item: ItemLike,
{
    let normalized_name = crate_name.replace('-', "_");
    let mut public = 0_u64;
    let mut documented = 0_u64;
    let mut examples = 0_u64;
    let mut broken_links = 0_u64;
    let mut has_crate_level_docs = false;
    for (id, item) in index {
        if !is_public(item) || is_reexport(item) {
            continue;
        }
        public += 1;
        let Some(docs) = item.docs().filter(|docs| !docs.trim().is_empty()) else {
            continue;
        };
        documented += 1;
        examples += (docs.lines().filter(|line| line.trim_start().starts_with("```")).count() / 2) as u64;
        broken_links += count_broken_links(docs, item.links());
        has_crate_level_docs |= id == root && item.name() == Some(normalized_name.as_str());
    }
    #[expect(
        clippy::cast_precision_loss,
        reason = "documentation coverage is intentionally represented as a percentage"
    )]
    let doc_coverage_percentage = if public == 0 {
        100.0
    } else {
        documented as f64 / public as f64 * 100.0
    };
    DocsPayload {
        doc_coverage_percentage,
        public_api_elements: public,
        undocumented_elements: public - documented,
        examples_in_docs: examples,
        has_crate_level_docs,
        broken_doc_links: broken_links,
    }
}

fn count_broken_links<Id>(docs: &str, links: &HashMap<String, Id>) -> u64 {
    let mut in_fence = false;
    let mut broken = 0;
    for line in docs.lines() {
        if line.trim_start().starts_with("```") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            continue;
        }
        let mut remaining = line;
        while let Some(start) = remaining.find("[`") {
            let candidate = &remaining[start + 2..];
            let Some(end) = candidate.find("`]") else {
                break;
            };
            let text = &candidate[..end];
            if text.len() > 2
                && !text.contains("://")
                && !candidate[end + 2..].starts_with('(')
                && !links.contains_key(text)
                && !links.contains_key(text.strip_suffix("()").unwrap_or(text))
            {
                broken += 1;
            }
            remaining = &candidate[end + 2..];
        }
    }
    broken
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use rustdoc_types_v61::{Crate, Id, Item, ItemEnum, Module, Target, Visibility};

    use super::calculate_payload;

    #[test]
    fn parses_rustdoc_format_v61() {
        let root = Id(0);
        let document = Crate {
            root,
            crate_version: None,
            includes_private: false,
            index: HashMap::from([(
                root,
                Item {
                    id: root,
                    crate_id: 0,
                    name: Some("example".to_owned()),
                    span: None,
                    visibility: Visibility::Public,
                    docs: Some("Example crate docs.\n\n```rust\nfn example() {}\n```".to_owned()),
                    links: HashMap::new(),
                    attrs: Vec::new(),
                    deprecation: None,
                    stability: None,
                    const_stability: None,
                    inner: ItemEnum::Module(Module {
                        is_crate: true,
                        items: Vec::new(),
                        is_stripped: false,
                    }),
                },
            )]),
            paths: HashMap::new(),
            external_crates: HashMap::new(),
            target: Target {
                triple: "test".to_owned(),
                target_features: Vec::new(),
            },
            format_version: 61,
        };
        let json = serde_json::to_vec(&document).expect("rustdoc fixture serializes");
        let compressed = zstd::stream::encode_all(json.as_slice(), 1).expect("rustdoc fixture compresses");

        let payload = calculate_payload(&compressed, "example").expect("rustdoc format v61 parses");

        assert_eq!(payload.public_api_elements, 1);
        assert_eq!(payload.undocumented_elements, 0);
        assert_eq!(payload.examples_in_docs, 1);
        assert!(payload.has_crate_level_docs);
    }

    #[test]
    fn parses_rustdoc_json_beyond_serde_json_default_recursion_limit() {
        let root = Id(0);
        let document = Crate {
            root,
            crate_version: None,
            includes_private: false,
            index: HashMap::from([(
                root,
                Item {
                    id: root,
                    crate_id: 0,
                    name: Some("deep".to_owned()),
                    span: None,
                    visibility: Visibility::Public,
                    docs: Some("Deeply nested fixture.".to_owned()),
                    links: HashMap::new(),
                    attrs: Vec::new(),
                    deprecation: None,
                    stability: None,
                    const_stability: None,
                    inner: ItemEnum::Module(Module {
                        is_crate: true,
                        items: Vec::new(),
                        is_stripped: false,
                    }),
                },
            )]),
            paths: HashMap::new(),
            external_crates: HashMap::new(),
            target: Target {
                triple: "test".to_owned(),
                target_features: Vec::new(),
            },
            format_version: 61,
        };
        let mut json = serde_json::to_vec(&document).expect("rustdoc fixture serializes");
        json.pop();
        json.extend_from_slice(br#","ignored":"#);
        json.extend(std::iter::repeat_n(b'[', 160));
        json.push(b'0');
        json.extend(std::iter::repeat_n(b']', 160));
        json.push(b'}');
        let compressed = zstd::stream::encode_all(json.as_slice(), 1).expect("deep fixture compresses");

        let payload = calculate_payload(&compressed, "deep").expect("deep rustdoc JSON parses");

        assert_eq!(payload.public_api_elements, 1);
    }
}
