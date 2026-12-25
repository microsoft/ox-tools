// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Telemetry role integration shared by backend runtimes.

use std::io::{self, Write};
use std::sync::{Arc, Mutex};

use tracing::Subscriber;
use tracing_subscriber::EnvFilter;
use tracing_subscriber::fmt::MakeWriter;

// Backend operational details remain available while unrelated dependency diagnostics stay quiet.
const DEFAULT_LOG_FILTER: &str = "cargo_aprz_backend=info,warn";

/// Installs backend stdout telemetry unless another runtime subscriber already exists.
pub fn init() {
    _ = tracing::subscriber::set_global_default(build_subscriber(io::stdout));
}

/// Captures backend telemetry while one test-scope operation executes.
#[doc(hidden)]
pub fn capture_logs_with<F, R>(operation: F) -> (R, String)
where
    F: FnOnce() -> R,
{
    let buffer = Arc::new(Mutex::new(Vec::new()));
    let writer = {
        let buffer = Arc::clone(&buffer);
        move || CapturedWriter(Arc::clone(&buffer))
    };
    let result = tracing::subscriber::with_default(build_subscriber(writer), operation);
    let output = String::from_utf8(buffer.lock().expect("captured telemetry lock is not poisoned").clone())
        .expect("the fmt subscriber emits UTF-8 telemetry");
    (result, output)
}

/// Builds the shared stdout-compatible subscriber for production and captured telemetry.
pub(crate) fn build_subscriber<W>(writer: W) -> impl Subscriber + Send + Sync
where
    W: for<'writer> MakeWriter<'writer> + Send + Sync + 'static,
{
    tracing_subscriber::fmt()
        .with_ansi(false)
        .with_target(true)
        .with_env_filter(EnvFilter::new(DEFAULT_LOG_FILTER))
        .with_writer(writer)
        .finish()
}

/// Routes one telemetry write into the test-owned in-memory buffer.
#[derive(Clone, Debug)]
struct CapturedWriter(
    /// Shared output owned by the capture scope and each formatter write.
    Arc<Mutex<Vec<u8>>>,
);

impl Write for CapturedWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0
            .lock()
            .expect("captured telemetry lock is not poisoned")
            .extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::{CapturedWriter, build_subscriber};

    #[test]
    fn default_filter_emits_info_and_suppresses_debug() {
        let buffer = Arc::new(Mutex::new(Vec::new()));
        let writer = {
            let buffer = Arc::clone(&buffer);
            move || CapturedWriter(Arc::clone(&buffer))
        };
        tracing::subscriber::with_default(build_subscriber(writer), || {
            tracing::info!("visible info event");
            tracing::debug!("hidden debug event");
        });
        let output = String::from_utf8(buffer.lock().expect("captured telemetry lock is not poisoned").clone())
            .expect("the fmt subscriber emits UTF-8 telemetry");

        assert!(output.contains("visible info event"), "{output}");
        assert!(!output.contains("hidden debug event"), "{output}");
    }
}
