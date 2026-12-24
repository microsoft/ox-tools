// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::collections::HashMap;
use std::fs::File;
use std::io::Read;
use std::path::{Component, Path, PathBuf};

use cargo_aprz_protocol::AdvisoryCountsPayload;
use flate2::read::MultiGzDecoder;
use ohno::{IntoAppError, app_err};
use rustsec::advisory::{Informational, Severity};
use rustsec::database::Database;
use semver::Version;
use tar::Archive;

// These limits match the full advisory database's ordinary size while bounding untrusted extraction.
const MAX_EXPANDED_BYTES: u64 = 256 * 1024 * 1024;
const MAX_ENTRIES: usize = 100_000;

/// Package-keyed advisory index retained for the selected Catalog versions.
#[derive(Debug)]
pub(crate) struct RustSecIndex {
    advisories: HashMap<String, Vec<rustsec::Advisory>>,
}

impl RustSecIndex {
    /// Extracts the database and indexes all non-withdrawn advisories by package.
    pub(crate) fn open(archive_path: &Path) -> Result<Self, ohno::AppError> {
        let temp_root = tempfile::Builder::new()
            .prefix("cargo-aprz-rustsec-")
            .tempdir_in(std::env::temp_dir())
            .into_app_err("creating RustSec extraction directory")?;
        safe_extract(archive_path, temp_root.path())?;
        let root = database_root(temp_root.path())?;
        let database = Database::open(&root).map_err(|cause| app_err!("opening RustSec advisory database: {cause}"))?;
        let mut advisories: HashMap<String, Vec<rustsec::Advisory>> = HashMap::new();
        for advisory in database.iter() {
            if advisory.metadata.withdrawn.is_none() {
                advisories
                    .entry(advisory.metadata.package.as_str().to_owned())
                    .or_default()
                    .push(advisory.clone());
            }
        }
        Ok(Self { advisories })
    }

    /// Computes aggregate advisory counts for one package.
    pub(crate) fn crate_advisories(&self, name: &str) -> AdvisoryCountsPayload {
        let mut counts = AdvisoryCountsPayload::default();
        if let Some(advisories) = self.advisories.get(name) {
            for advisory in advisories {
                add_advisory(&mut counts, advisory);
            }
        }
        counts
    }

    /// Computes advisory counts for one exact package version.
    pub(crate) fn version_advisories(&self, name: &str, version: &Version) -> AdvisoryCountsPayload {
        let mut counts = AdvisoryCountsPayload::default();
        if let Some(advisories) = self.advisories.get(name) {
            for advisory in advisories {
                if advisory.versions.is_vulnerable(version) {
                    add_advisory(&mut counts, advisory);
                }
            }
        }
        counts
    }
}

fn safe_extract(archive_path: &Path, destination: &Path) -> Result<(), ohno::AppError> {
    let decoder =
        MultiGzDecoder::new(File::open(archive_path).into_app_err("opening RustSec archive")?).take(MAX_EXPANDED_BYTES.saturating_add(1));
    let mut archive = Archive::new(decoder);
    let mut expanded = 0_u64;
    for (index, entry) in archive.entries().into_app_err("reading RustSec archive entries")?.enumerate() {
        if index >= MAX_ENTRIES {
            return Err(app_err!("RustSec archive exceeds the {MAX_ENTRIES}-entry limit"));
        }
        let mut entry = entry.into_app_err("reading RustSec archive entry")?;
        let kind = entry.header().entry_type();
        if kind.is_pax_global_extensions() {
            continue;
        }
        if !kind.is_file() && !kind.is_dir() {
            return Err(app_err!("RustSec archive contains a link or special file"));
        }
        let size = entry.size();
        if size > MAX_EXPANDED_BYTES.saturating_sub(expanded) {
            return Err(app_err!(
                "RustSec archive exceeds the {MAX_EXPANDED_BYTES}-byte expanded size limit"
            ));
        }
        expanded = expanded.saturating_add(size);
        let path = entry.path().into_app_err("reading RustSec entry path")?;
        if path
            .components()
            .any(|component| matches!(component, Component::Prefix(_) | Component::RootDir | Component::ParentDir))
            || path.to_str().is_none_or(|text| text.contains('\\') || text.contains(':'))
        {
            return Err(app_err!("RustSec archive contains an unsafe path"));
        }
        if !entry.unpack_in(destination).into_app_err("extracting RustSec archive entry")? {
            return Err(app_err!("RustSec archive entry escapes the extraction directory"));
        }
    }
    let mut decoder = archive.into_inner();
    std::io::copy(&mut decoder, &mut std::io::sink()).into_app_err("validating RustSec compressed stream")?;
    if decoder.limit() == 0 {
        return Err(app_err!(
            "RustSec archive exceeds the {MAX_EXPANDED_BYTES}-byte expanded size limit"
        ));
    }
    Ok(())
}

fn database_root(contents: &Path) -> Result<PathBuf, ohno::AppError> {
    if contents.join("crates").is_dir() {
        return Ok(contents.to_path_buf());
    }
    let mut entries = std::fs::read_dir(contents).into_app_err("reading RustSec extraction root")?;
    let Some(root) = entries.next() else {
        return Err(app_err!("RustSec archive is empty"));
    };
    let root = root.into_app_err("reading RustSec extraction root entry")?;
    if entries.next().is_some()
        || !root.file_type().into_app_err("reading RustSec root entry type")?.is_dir()
        || !root.path().join("crates").is_dir()
    {
        return Err(app_err!(
            "RustSec archive must contain crates/ at its root or below one enclosing directory"
        ));
    }
    Ok(root.path())
}

fn add_advisory(counts: &mut AdvisoryCountsPayload, advisory: &rustsec::Advisory) {
    if let Some(informational) = &advisory.metadata.informational {
        match informational {
            Informational::Notice => counts.notice_warning_count += 1,
            Informational::Unmaintained => counts.unmaintained_warning_count += 1,
            Informational::Unsound => counts.unsound_warning_count += 1,
            _ => {}
        }
        return;
    }
    let Some(cvss) = &advisory.metadata.cvss else {
        return;
    };
    match cvss.severity() {
        Severity::None => {}
        Severity::Low => counts.low_vulnerability_count += 1,
        Severity::Medium => counts.medium_vulnerability_count += 1,
        Severity::High => counts.high_vulnerability_count += 1,
        Severity::Critical => counts.critical_vulnerability_count += 1,
    }
}
