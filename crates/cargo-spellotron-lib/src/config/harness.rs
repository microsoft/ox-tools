// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Test-owned filesystem locations; no configuration test reads the runner's home.

use std::path::PathBuf;

use camino::Utf8PathBuf;
use tempfile::TempDir;

thread_local! {
    static CONFIG_DIRECTORY: TempDir = TempDir::new().expect("the test runner must provide a writable temporary directory");
}

pub(crate) fn config_directory() -> PathBuf {
    CONFIG_DIRECTORY.with(|directory| directory.path().to_owned())
}

pub(crate) fn temp() -> (TempDir, Utf8PathBuf) {
    let directory = TempDir::new().expect("the test runner must provide a writable temporary directory");
    let path = Utf8PathBuf::from_path_buf(directory.path().to_owned()).expect("the test runner uses UTF-8 temporary paths");
    (directory, path)
}

#[cfg(test)]
mod tests {
    use super::config_directory;

    #[test]
    fn configuration_directories_are_stable_within_a_test_and_isolated_between_threads() {
        let directory = config_directory();
        assert_eq!(config_directory(), directory);
        let other = std::thread::spawn(config_directory).join().expect("the worker does not panic");
        assert_ne!(other, directory);
    }
}
