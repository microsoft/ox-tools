// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::fs;

use camino::{Utf8Path, Utf8PathBuf};

/// Drops baseline files from the list a run will look at.
///
/// A baseline is derived data the tool writes, and checking it is nonsense twice over: its header
/// is prose that would be reported line by line, and every entry in it names the very misspelling
/// it was written to withdraw — so a project would be told about each frozen finding a second time,
/// at a line number in a generated file. Excluded whether or not the baseline is being applied,
/// because `--no-baseline` asks for the frozen findings back, not for the bookkeeping file.
pub(crate) fn exclude(files: &mut Vec<Utf8PathBuf>, baselines: &[Utf8PathBuf]) {
    let excluded: Vec<Utf8PathBuf> = baselines.iter().map(|path| canonical(path)).collect();

    files.retain(|path| !excluded.contains(&canonical(path)));
}

/// A path as the file system sees it, or unchanged if it cannot be resolved.
///
/// The baseline is named relative to the project root and the files are named however discovery
/// reached them, so comparing the two as written would miss `./spellotron-baseline.txt` against
/// `spellotron-baseline.txt` and check the file after all.
fn canonical(path: &Utf8Path) -> Utf8PathBuf {
    fs::canonicalize(path)
        .ok()
        .and_then(|resolved| Utf8PathBuf::from_path_buf(resolved).ok())
        .unwrap_or_else(|| path.to_owned())
}
