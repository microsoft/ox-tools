// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::io::{self, BufWriter, Write as _};
use std::path::PathBuf;

use camino::{Utf8Path, Utf8PathBuf};

use crate::host::Host;
use crate::persist::Persistence;
use crate::report::{FileFindings, Format, Reporter, Summary};
use crate::{Error, IoOperation};

pub(crate) struct ReportOutputs {
    reports: Vec<ReportOutput>,
}

struct ReportOutput {
    reporter: Box<dyn Reporter>,
    destination: Destination,
}

enum Destination {
    Console,

    /// A report written to a file. Reporters spool their entries until they are finished, so
    /// `early` holds only what a reporter writes before then, which is nothing for the formats in
    /// use; the finished document streams straight into the file that replaces `path`.
    File {
        path: Utf8PathBuf,
        early: Vec<u8>,
    },
}

impl ReportOutputs {
    pub(crate) const fn new() -> Self {
        Self { reports: Vec::new() }
    }

    pub(crate) fn console(&mut self, root: &Utf8Path) {
        self.reports.push(ReportOutput {
            reporter: Format::Text.reporter(root),
            destination: Destination::Console,
        });
    }

    pub(crate) fn github(&mut self, root: &Utf8Path) {
        self.reports.push(ReportOutput {
            reporter: Format::GitHub.reporter(root),
            destination: Destination::Console,
        });
    }

    pub(crate) fn file_report(&mut self, root: &Utf8Path, format: Format, path: Utf8PathBuf) {
        self.reports.push(ReportOutput {
            reporter: format.reporter(root),
            destination: Destination::File { path, early: Vec::new() },
        });
    }

    /// Finishes each file report into the staged file that atomically replaces its destination.
    ///
    /// [`Reporter::finish`] finishes only the console reports; a file report is finished here, so
    /// that its document is never held whole in memory.
    ///
    /// # Errors
    ///
    /// Fails if a report cannot be finished or its destination cannot be replaced, leaving that
    /// destination as it was.
    pub(crate) fn persist(&mut self, host: &mut dyn Host, summary: Summary) -> Result<(), Error> {
        let persistence = Persistence::for_host(host);
        for ReportOutput { reporter, destination } in &mut self.reports {
            if let Destination::File { path, early } = destination {
                persistence
                    .replace_streaming(path, &mut |file| {
                        let mut out = BufWriter::new(file);
                        // #[gamma::skip(try.propagate_to_unwrap, tag = "equivalent", reason = "The file formats (JSON, SARIF, JUnit) write only when finished, so early is always empty, and writing nothing into a fresh BufWriter cannot fail.")]
                        out.write_all(early)?;
                        reporter.finish(&mut RedirectedHost::new(host, &mut out), summary)?;
                        out.flush()
                    })
                    .map_err(|source| Error::Io {
                        operation: IoOperation::Replace,
                        path: path.clone(),
                        source,
                    })?;
            }
        }

        Ok(())
    }
}

impl Reporter for ReportOutputs {
    fn file(&mut self, host: &mut dyn Host, file: &FileFindings<'_>) -> io::Result<()> {
        for report in &mut self.reports {
            match &mut report.destination {
                Destination::Console => report.reporter.file(host, file)?,
                Destination::File { early, .. } => {
                    report.reporter.file(&mut RedirectedHost::new(host, early), file)?;
                }
            }
        }

        Ok(())
    }

    fn failure(&mut self, host: &mut dyn Host, path: &Utf8Path, message: &str) -> io::Result<()> {
        for report in &mut self.reports {
            match &mut report.destination {
                Destination::Console => report.reporter.failure(host, path, message)?,
                Destination::File { early, .. } => {
                    report.reporter.failure(&mut RedirectedHost::new(host, early), path, message)?;
                }
            }
        }

        Ok(())
    }

    fn finish(&mut self, host: &mut dyn Host, summary: Summary) -> io::Result<()> {
        for report in &mut self.reports {
            if matches!(report.destination, Destination::Console) {
                report.reporter.finish(host, summary)?;
            }
        }

        Ok(())
    }
}

/// A host whose output goes to a report file rather than the console.
struct RedirectedHost<'a> {
    host: &'a mut dyn Host,
    out: &'a mut dyn io::Write,
}

impl<'a> RedirectedHost<'a> {
    fn new(host: &'a mut dyn Host, out: &'a mut dyn io::Write) -> Self {
        Self { host, out }
    }
}

impl Host for RedirectedHost<'_> {
    fn out(&mut self) -> &mut dyn io::Write {
        self.out
    }

    fn err(&mut self) -> &mut dyn io::Write {
        self.host.err()
    }

    fn terminal_width(&self) -> Option<usize> {
        // #[gamma::skip(option.none_to_some, tag = "equivalent", reason = "No production reporter or command reads Host::terminal_width, so changing RedirectedHost's constant None to Some(0) cannot affect supported report output.")]
        None
    }

    // #[gamma::skip(fn_value.bool_true, tag = "equivalent", reason = "ReportOutputs::file_report is called in production only for JSON, SARIF and JUnit. None of those reporters reads Host::use_color (only the text reporter does, and text destinations remain Console). Returning true from RedirectedHost::use_color cannot affect any supported file report.")]
    fn use_color(&self) -> bool {
        // #[gamma::skip(literal.bool_flip, tag = "equivalent", reason = "ReportOutputs::file_report is called in production only for JSON, SARIF and JUnit. None of those reporters reads Host::use_color (only the text reporter does, and text destinations remain Console). Returning true from RedirectedHost::use_color cannot affect any supported file report.")]
        false
    }

    fn ask(&mut self) -> io::Result<Option<String>> {
        self.host.ask()
    }

    fn choose(&mut self) -> io::Result<Option<String>> {
        self.host.choose()
    }

    fn cache_directory(&self) -> Option<PathBuf> {
        self.host.cache_directory()
    }

    // #[gamma::skip(fn_value.none, fn_value.some_default, tag = "equivalent", reason = "A redirected host is handed only to reporters, which write to the host's streams and never persist a file, so its lock directory is never read.")]
    fn lock_directory(&self) -> Option<PathBuf> {
        self.host.lock_directory()
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;

    use camino::{Utf8Path, Utf8PathBuf};
    use cargo_spellotron_engine::{Misspelling, SegmentKind, Span};

    use super::ReportOutputs;
    use crate::host::{BufferHost, Host as _};
    use crate::report::{Format, Reporter as _, Summary};
    use crate::{Error, IoOperation};

    #[test]
    fn regression_report_persistence_returns_replace_errors() {
        let guard = tempfile::tempdir().expect("native output directory is available");
        let directory = Utf8PathBuf::from_path_buf(guard.path().to_owned()).expect("test output path is UTF-8");
        let mut reports = ReportOutputs::new();
        reports.file_report(Utf8Path::new("."), Format::Json, directory.clone());
        let mut host = BufferHost::new();
        reports
            .finish(&mut host, Summary::default())
            .expect("buffering a report is infallible");
        let error = reports
            .persist(&mut host, Summary::default())
            .expect_err("a directory cannot be replaced with a report");
        assert!(matches!(error, Error::Io { operation: IoOperation::Replace, path, .. } if path == directory));
        assert!(fs::metadata(&directory).expect("output directory survives refusal").is_dir());
    }

    struct ComplainingReporter;

    impl crate::report::Reporter for ComplainingReporter {
        fn file(&mut self, host: &mut dyn crate::host::Host, _file: &crate::report::FileFindings<'_>) -> std::io::Result<()> {
            writeln!(host.err(), "a complaint")
        }

        fn failure(&mut self, _host: &mut dyn crate::host::Host, _path: &Utf8Path, _message: &str) -> std::io::Result<()> {
            Ok(())
        }

        fn finish(&mut self, _host: &mut dyn crate::host::Host, _summary: Summary) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_file_report_returns_an_error_its_reporter_hits_on_the_error_stream() {
        let mut reports = ReportOutputs::new();
        reports.reports.push(super::ReportOutput {
            reporter: Box::new(ComplainingReporter),
            destination: super::Destination::File {
                path: Utf8PathBuf::from("unused.json"),
                early: Vec::new(),
            },
        });
        let mut host = crate::host::BrokenHost::with_broken_errors();

        let error = reports
            .file(&mut host, &crate::report::FileFindings::new(Utf8Path::new("src.rs"), "", &[]))
            .expect_err("the error stream refuses");

        assert_eq!(error.kind(), std::io::ErrorKind::BrokenPipe);
    }

    struct RefusingReporter;

    impl crate::report::Reporter for RefusingReporter {
        fn file(&mut self, _host: &mut dyn crate::host::Host, _file: &crate::report::FileFindings<'_>) -> std::io::Result<()> {
            Ok(())
        }

        fn failure(&mut self, _host: &mut dyn crate::host::Host, _path: &Utf8Path, _message: &str) -> std::io::Result<()> {
            Err(std::io::Error::other("failure refused"))
        }

        fn finish(&mut self, _host: &mut dyn crate::host::Host, _summary: Summary) -> std::io::Result<()> {
            Err(std::io::Error::other("finish refused"))
        }
    }

    fn refusing(destination: super::Destination) -> ReportOutputs {
        let mut reports = ReportOutputs::new();
        reports.reports.push(super::ReportOutput {
            reporter: Box::new(RefusingReporter),
            destination,
        });
        reports
    }

    #[test]
    fn failure_and_finish_return_the_errors_their_reporters_hit_for_every_destination() {
        for file in [false, true] {
            let destination = || {
                if file {
                    super::Destination::File {
                        path: Utf8PathBuf::from("unused.json"),
                        early: Vec::new(),
                    }
                } else {
                    super::Destination::Console
                }
            };

            let failure = refusing(destination())
                .failure(&mut BufferHost::new(), Utf8Path::new("src.rs"), "unreadable")
                .expect_err("the reporter refuses the failure");
            assert_eq!(failure.to_string(), "failure refused");
        }

        let finish = refusing(super::Destination::Console)
            .finish(&mut BufferHost::new(), Summary::default())
            .expect_err("the reporter refuses the summary");
        assert_eq!(finish.to_string(), "finish refused");
    }

    #[test]
    fn a_file_report_that_cannot_finish_leaves_its_destination_as_it_was() {
        let guard = tempfile::tempdir().expect("native output directory is available");
        let path = Utf8PathBuf::from_path_buf(guard.path().join("report.json")).expect("test output path is UTF-8");
        fs::write(&path, "previous").expect("the earlier report can be written");
        let mut reports = refusing(super::Destination::File {
            path: path.clone(),
            early: Vec::new(),
        });
        let mut host = BufferHost::new();

        reports
            .finish(&mut host, Summary::default())
            .expect("file reports are finished when persisted");
        let error = reports
            .persist(&mut host, Summary::default())
            .expect_err("the reporter refuses the summary");

        assert!(matches!(&error, Error::Io { operation: IoOperation::Replace, path: failed, .. } if *failed == path));
        assert_eq!(fs::read_to_string(&path).expect("the earlier report survives"), "previous");
        let left: Vec<_> = fs::read_dir(guard.path()).expect("output directory is listed").collect();
        assert_eq!(left.len(), 1, "no staged file is left behind");
    }

    #[test]
    fn a_file_report_streams_what_its_reporter_wrote_before_finishing_into_its_destination() {
        let guard = tempfile::tempdir().expect("native output directory is available");
        let path = Utf8PathBuf::from_path_buf(guard.path().join("report.json")).expect("test output path is UTF-8");
        let mut reports = ReportOutputs::new();
        reports.file_report(Utf8Path::new("."), Format::Json, path.clone());
        let mut host = BufferHost::new();
        let findings = [crate::report::Finding::spelling(
            SegmentKind::Comment,
            Misspelling::new("tset", Span::new(0, 4), &[String::from("test")]),
        )];

        reports
            .file(
                &mut host,
                &crate::report::FileFindings::new(Utf8Path::new("src.rs"), "tset", &findings),
            )
            .expect("findings are spooled");
        reports
            .finish(&mut host, Summary::default())
            .expect("file reports are finished when persisted");
        assert!(!path.exists(), "nothing is written before the report is persisted");
        reports.persist(&mut host, Summary::default()).expect("the report is written");

        let written = fs::read_to_string(&path).expect("the report is written");
        assert!(written.contains("\"tset\""), "{written}");
        assert!(host.output().is_empty(), "nothing reaches the console");
    }

    #[test]
    fn a_redirected_host_forwards_questions_to_the_real_host() {
        let mut host = BufferHost::new().with_answers(["first", "second"]).with_cache_directory("cache");
        let mut contents = Vec::new();
        let mut buffered = super::RedirectedHost::new(&mut host, &mut contents);

        assert_eq!(buffered.ask().expect("buffer hosts answer").as_deref(), Some("first"));
        assert_eq!(buffered.choose().expect("buffer hosts answer").as_deref(), Some("second"));
        assert_eq!(buffered.cache_directory(), Some(PathBuf::from("cache")));
    }
}
