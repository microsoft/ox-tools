// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::fs::File;
use std::io::Read;
use std::path::{Component, Path, PathBuf};

use cargo_aprz_protocol::CodePayload;
use cargo_metadata::{Metadata, TargetKind};
use flate2::read::MultiGzDecoder;
use ohno::{IntoAppError, app_err};
use ra_ap_syntax::ast::{self, HasAttrs};
use ra_ap_syntax::{AstNode, Edition, NodeOrToken, SourceFile, SyntaxKind, SyntaxNode};

use crate::rate_control::{UpstreamOutcome, UpstreamService};
use crate::workers::providers::{ProviderClient, ProviderConfig, bounded_body, endpoint, process};

const MAX_ARCHIVE_BYTES: u64 = 100 * 1024 * 1024;
const MAX_EXPANDED_BYTES: u64 = 512 * 1024 * 1024;
const MAX_ENTRIES: usize = 50_000;
const MAX_SOURCE_FILE_BYTES: u64 = 5 * 1024 * 1024;
const MAX_SOURCE_FILES: usize = 10_000;
// This per-command ceiling stays below the worker lease while bounding runaway Cargo output.
const CARGO_METADATA_TIMEOUT: core::time::Duration = core::time::Duration::from_mins(10);
// Published crate metadata is small; this generous cap protects the worker from malformed tool output.
const CARGO_METADATA_OUTPUT_LIMIT: usize = 16 * 1024 * 1024;

/// Collects source facts from one immutable published crate archive.
///
/// # Errors
///
/// Returns an error when the archive cannot be downloaded, safely extracted, or analyzed.
pub async fn collect(client: &ProviderClient, config: &ProviderConfig, target_key: &str) -> Result<CodePayload, ohno::AppError> {
    collect_controlled(client, config, target_key)
        .await?
        .into_result(UpstreamService::CratesIo)
}

pub(crate) async fn collect_controlled(
    client: &ProviderClient,
    config: &ProviderConfig,
    target_key: &str,
) -> Result<UpstreamOutcome<CodePayload>, ohno::AppError> {
    let (name, version) = target_key
        .rsplit_once('@')
        .filter(|(name, version)| !name.is_empty() && !version.is_empty())
        .ok_or_else(|| app_err!("code target key must be '<crate>@<version>'"))?;
    let url = endpoint(&config.crates_download_base_url, &format!("{name}/{name}-{version}.crate"))?;
    let request = client.get(UpstreamService::CratesIo, url, "application/octet-stream").await?;
    let response = match request {
        UpstreamOutcome::Ready(response) => response,
        UpstreamOutcome::Deferred(delay) => return Ok(UpstreamOutcome::Deferred(delay)),
    };
    let archive = bounded_body(response, MAX_ARCHIVE_BYTES, "crate archive download").await?;
    let work = tempfile::Builder::new()
        .prefix("cargo-aprz-code-")
        .tempdir_in(std::env::temp_dir())
        .into_app_err("creating crate analysis directory")?;
    let archive_path = work.path().join("crate.tar.gz");
    std::fs::write(&archive_path, archive).into_app_err("writing crate archive")?;
    let source_root = extract_archive(&archive_path, work.path())?;
    let manifest_path = source_root.join("Cargo.toml");
    let metadata_command = offspring::Command::new("cargo")
        .current_dir(&source_root)
        .args(["metadata", "--format-version", "1", "--offline", "--no-deps", "--manifest-path"])
        .arg(manifest_path);
    let metadata = process::run(
        metadata_command,
        "Cargo metadata command",
        CARGO_METADATA_OUTPUT_LIMIT,
        tokio::time::Instant::now() + CARGO_METADATA_TIMEOUT,
    )
    .await?;
    let metadata = serde_json::from_slice::<Metadata>(&metadata).into_app_err("parsing Cargo metadata")?;
    let payload = tokio::task::spawn_blocking(move || {
        // The blocking analysis still reads extracted files, so its TempDir must outlive the entire task.
        let _work = work;
        analyze(&source_root, &metadata)
    })
    .await
    .into_app_err("joining crate source analysis")??;
    Ok(UpstreamOutcome::Ready(payload))
}

fn extract_archive(archive_path: &Path, destination: &Path) -> Result<PathBuf, ohno::AppError> {
    let decoder =
        MultiGzDecoder::new(File::open(archive_path).into_app_err("opening crate archive")?).take(MAX_EXPANDED_BYTES.saturating_add(1));
    let mut archive = tar::Archive::new(decoder);
    let entries = archive.entries().into_app_err("reading crate archive entries")?;
    let mut expanded = 0_u64;
    for (index, entry) in entries.enumerate() {
        if index >= MAX_ENTRIES {
            return Err(app_err!("crate archive exceeds the entry limit"));
        }
        let mut entry = entry.into_app_err("reading crate archive entry")?;
        let kind = entry.header().entry_type();
        if kind.is_pax_global_extensions() {
            continue;
        }
        if !kind.is_file() && !kind.is_dir() {
            return Err(app_err!("crate archive contains a link or special file"));
        }
        let size = entry.size();
        if size > MAX_EXPANDED_BYTES.saturating_sub(expanded) {
            return Err(app_err!("crate archive exceeds the expanded size limit"));
        }
        expanded = expanded.saturating_add(size);
        let path = entry.path().into_app_err("reading crate archive path")?;
        if path
            .components()
            .any(|component| matches!(component, Component::Prefix(_) | Component::RootDir | Component::ParentDir))
            || path.to_str().is_none_or(|text| text.contains('\\') || text.contains(':'))
        {
            return Err(app_err!("crate archive contains an unsafe path"));
        }
        if !entry.unpack_in(destination).into_app_err("extracting crate archive entry")? {
            return Err(app_err!("crate archive entry escapes the extraction directory"));
        }
    }
    let mut decoder = archive.into_inner();
    std::io::copy(&mut decoder, &mut std::io::sink()).into_app_err("validating crate archive stream")?;
    if decoder.limit() == 0 {
        return Err(app_err!("crate archive exceeds the expanded size limit"));
    }
    archive_root(destination)
}

fn archive_root(destination: &Path) -> Result<PathBuf, ohno::AppError> {
    let mut roots = std::fs::read_dir(destination)
        .into_app_err("reading crate extraction root")?
        .filter_map(Result::ok)
        .filter(|entry| entry.file_name() != "crate.tar.gz")
        .collect::<Vec<_>>();
    if roots.len() != 1 {
        return Err(app_err!("crate archive must contain one package root"));
    }
    let entry = roots.remove(0);
    if !entry.path().is_dir() {
        return Err(app_err!("crate archive root is not a directory"));
    }
    Ok(entry.path())
}

fn analyze(crate_root: &Path, metadata: &Metadata) -> Result<CodePayload, ohno::AppError> {
    let package = metadata
        .packages
        .iter()
        .find(|package| package.manifest_path.as_std_path().starts_with(crate_root))
        .ok_or_else(|| app_err!("published crate metadata did not contain its package"))?;
    let example_count = package
        .targets
        .iter()
        .filter(|target| target.kind.contains(&TargetKind::Example))
        .count() as u64;

    let mut paths = Vec::new();
    collect_sources(&crate_root.join("src"), &mut paths)?;
    let mut payload = CodePayload {
        source_files_analyzed: 0,
        source_files_with_errors: 0,
        production_lines: 0,
        test_lines: 0,
        comment_lines: 0,
        unsafe_count: 0,
        example_count,
    };
    for path in paths {
        let source = std::fs::read_to_string(path).into_app_err("reading published Rust source")?;
        let facts = analyze_source(&source);
        payload.source_files_analyzed += 1;
        payload.source_files_with_errors += u64::from(facts.has_errors);
        payload.production_lines += facts.production_lines;
        payload.test_lines += facts.test_lines;
        payload.comment_lines += facts.comment_lines;
        payload.unsafe_count += facts.unsafe_count;
    }
    Ok(payload)
}

fn collect_sources(directory: &Path, paths: &mut Vec<PathBuf>) -> Result<(), ohno::AppError> {
    if !directory.exists() {
        return Ok(());
    }
    for entry in std::fs::read_dir(directory).into_app_err("reading published source directory")? {
        let entry = entry.into_app_err("reading published source entry")?;
        let file_type = entry.file_type().into_app_err("reading published source entry type")?;
        if file_type.is_dir() {
            collect_sources(&entry.path(), paths)?;
        } else if file_type.is_file() && entry.path().extension().and_then(|value| value.to_str()) == Some("rs") {
            let metadata = entry.metadata().into_app_err("reading published source metadata")?;
            if metadata.len() <= MAX_SOURCE_FILE_BYTES && paths.len() < MAX_SOURCE_FILES {
                paths.push(entry.path());
            }
        }
    }
    Ok(())
}

#[derive(Debug, Default)]
struct SourceFacts {
    production_lines: u64,
    test_lines: u64,
    comment_lines: u64,
    unsafe_count: u64,
    has_errors: bool,
}

fn analyze_source(source: &str) -> SourceFacts {
    let parse = SourceFile::parse(source, Edition::CURRENT);
    let mut analyzer = SourceAnalyzer::new(source);
    analyzer.visit(parse.tree().syntax());
    SourceFacts {
        production_lines: analyzer.count(LINE_PRODUCTION),
        test_lines: analyzer.count(LINE_TEST),
        comment_lines: analyzer.count(LINE_COMMENT),
        unsafe_count: analyzer.unsafe_count as u64,
        has_errors: !parse.errors().is_empty(),
    }
}

const LINE_PRODUCTION: u8 = 1;
const LINE_TEST: u8 = 1 << 1;
const LINE_COMMENT: u8 = 1 << 2;

struct SourceAnalyzer<'a> {
    source: &'a str,
    line_starts: Vec<usize>,
    line_flags: Vec<u8>,
    unsafe_count: usize,
    test_depth: usize,
}

impl<'a> SourceAnalyzer<'a> {
    fn new(source: &'a str) -> Self {
        let line_starts = core::iter::once(0)
            .chain(
                source
                    .char_indices()
                    .filter_map(|(index, value)| (value == '\n').then_some(index + 1)),
            )
            .collect::<Vec<_>>();
        Self {
            source,
            line_flags: vec![0; line_starts.len()],
            line_starts,
            unsafe_count: 0,
            test_depth: 0,
        }
    }

    fn visit(&mut self, node: &SyntaxNode) {
        let test_marker = Self::is_test_context(node);
        self.test_depth += usize::from(test_marker);
        if matches!(
            node.kind(),
            SyntaxKind::EXPR_STMT
                | SyntaxKind::LET_STMT
                | SyntaxKind::FN
                | SyntaxKind::STRUCT
                | SyntaxKind::ENUM
                | SyntaxKind::TRAIT
                | SyntaxKind::IMPL
                | SyntaxKind::CONST
                | SyntaxKind::STATIC
                | SyntaxKind::TYPE_ALIAS
                | SyntaxKind::USE
                | SyntaxKind::MACRO_CALL
                | SyntaxKind::MACRO_RULES
                | SyntaxKind::MACRO_DEF
        ) {
            let range = node.text_range();
            for line in self.line(range.start().into())..=self.line(range.end().into()) {
                if let Some(text) = self.line_text(line)
                    && !text.trim().is_empty()
                {
                    self.mark(line, if self.test_depth == 0 { LINE_PRODUCTION } else { LINE_TEST });
                }
            }
        }
        for element in node.children_with_tokens() {
            match element {
                NodeOrToken::Node(child) => self.visit(&child),
                NodeOrToken::Token(token) if token.kind() == SyntaxKind::COMMENT => {
                    for line in self.line(token.text_range().start().into())..=self.line(token.text_range().end().into()) {
                        self.mark(line, LINE_COMMENT);
                    }
                }
                NodeOrToken::Token(token) if token.kind() == SyntaxKind::UNSAFE_KW => {
                    if token.parent().is_some_and(|parent| {
                        matches!(
                            parent.kind(),
                            SyntaxKind::BLOCK_EXPR | SyntaxKind::FN | SyntaxKind::IMPL | SyntaxKind::TRAIT
                        )
                    }) {
                        self.unsafe_count += 1;
                    }
                }
                NodeOrToken::Token(_) => {}
            }
        }
        self.test_depth -= usize::from(test_marker);
    }

    fn is_test_context(node: &SyntaxNode) -> bool {
        let attributes: Option<Vec<_>> = match node.kind() {
            SyntaxKind::MODULE => ast::Module::cast(node.clone()).map(|item| item.attrs().collect()),
            SyntaxKind::FN => ast::Fn::cast(node.clone()).map(|item| item.attrs().collect()),
            _ => None,
        };
        attributes.is_some_and(|attributes| {
            attributes.iter().any(|attribute| {
                let text = attribute.syntax().text().to_string();
                Self::attribute_marks_test(&text)
            })
        })
    }

    fn line(&self, offset: usize) -> usize {
        self.line_starts
            .binary_search(&offset)
            .unwrap_or_else(|index| index.saturating_sub(1))
    }

    fn line_text(&self, line: usize) -> Option<&str> {
        let start = *self.line_starts.get(line)?;
        let end = self.line_starts.get(line + 1).copied().unwrap_or(self.source.len());
        self.source.get(start..end)
    }

    fn mark(&mut self, line: usize, flag: u8) {
        if let Some(flags) = self.line_flags.get_mut(line) {
            *flags |= flag;
        }
    }

    fn attribute_marks_test(text: &str) -> bool {
        let Some(meta) = text
            .trim()
            .strip_prefix('#')
            .map(|rest| rest.trim_start().trim_start_matches('!'))
            .and_then(|rest| rest.trim_start().strip_prefix('['))
            .and_then(|rest| rest.strip_suffix(']'))
            .map(str::trim)
        else {
            return false;
        };
        let (name, arguments) = meta
            .split_once('(')
            .map_or((meta, None), |(name, rest)| (name.trim(), rest.strip_suffix(')').map(str::trim)));
        match name.rsplit("::").next().unwrap_or_default().trim() {
            "test" | "bench" => arguments.is_none(),
            "cfg" => arguments.is_some_and(Self::cfg_test_only),
            _ => false,
        }
    }

    fn cfg_test_only(predicate: &str) -> bool {
        let predicate = predicate.trim();
        if let Some(arguments) = Self::call_arguments(predicate, "all") {
            return Self::split_predicates(arguments).iter().any(|part| Self::cfg_test_only(part));
        }
        if let Some(arguments) = Self::call_arguments(predicate, "any") {
            let parts = Self::split_predicates(arguments);
            return !parts.is_empty() && parts.iter().all(|part| Self::cfg_test_only(part));
        }
        predicate == "test"
    }

    fn call_arguments<'text>(text: &'text str, name: &str) -> Option<&'text str> {
        text.strip_prefix(name)?
            .trim_start()
            .strip_prefix('(')?
            .strip_suffix(')')
            .map(str::trim)
    }

    fn split_predicates(text: &str) -> Vec<&str> {
        let mut parts = Vec::new();
        let mut depth = 0_usize;
        let mut start = 0;
        for (index, character) in text.char_indices() {
            match character {
                '(' => depth += 1,
                ')' => depth = depth.saturating_sub(1),
                ',' if depth == 0 => {
                    parts.push(text[start..index].trim());
                    start = index + character.len_utf8();
                }
                _ => {}
            }
        }
        parts.push(text[start..].trim());
        parts.retain(|part| !part.is_empty());
        parts
    }

    fn count(&self, flag: u8) -> u64 {
        self.line_flags.iter().filter(|flags| *flags & flag != 0).count() as u64
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use flate2::Compression;
    use flate2::write::GzEncoder;

    use super::extract_archive;

    #[test]
    fn extracts_concatenated_gzip_members() {
        let manifest = b"[package]\nname = \"example\"\nversion = \"1.0.0\"\n";
        let mut tar_bytes = Vec::new();
        {
            let mut archive = tar::Builder::new(&mut tar_bytes);
            let mut header = tar::Header::new_gnu();
            header.set_mode(0o644);
            header.set_size(manifest.len() as u64);
            header.set_cksum();
            archive
                .append_data(&mut header, "example/Cargo.toml", manifest.as_slice())
                .expect("manifest entry is added");
            archive.finish().expect("tar stream is finished");
        }
        let split = 512 + manifest.len() / 2;
        let mut compressed = Vec::new();
        for member in [&tar_bytes[..split], &tar_bytes[split..]] {
            let mut encoder = GzEncoder::new(&mut compressed, Compression::fast());
            encoder.write_all(member).expect("gzip member writes");
            encoder.finish().expect("gzip member completes");
        }
        let work = tempfile::tempdir().expect("archive test directory");
        let archive_path = work.path().join("crate.tar.gz");
        let destination = work.path().join("destination");
        std::fs::create_dir(&destination).expect("archive destination exists");
        std::fs::write(&archive_path, compressed).expect("archive fixture writes");

        let root = extract_archive(&archive_path, &destination).expect("all gzip members extract");

        assert_eq!(std::fs::read(root.join("Cargo.toml")).expect("manifest reads"), manifest);
    }
}
