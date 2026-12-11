// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! JSON Lines and JSON array inputs for record-driven command execution.

use std::fmt;
use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::sync::Arc;

use serde_json::{Map, Value};

use crate::error::{
    EachError, JsonArrayFileReadError, JsonArrayShapeError, JsonLinesFileReadError, JsonLinesFileUtf8Error, JsonParseError,
    JsonRecordShapeError,
};

/// One-based position of a record within its input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RecordPosition {
    Line(usize),
    Element(usize),
}

impl fmt::Display for RecordPosition {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Line(line) => write!(f, "line {line}"),
            Self::Element(index) => write!(f, "element {index}"),
        }
    }
}

/// One object record and its diagnostic origin.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct JsonRecord {
    pub(crate) fields: Map<String, Value>,
    pub(crate) source: Arc<str>,
    pub(crate) position: RecordPosition,
}

impl JsonRecord {
    pub(crate) fn label(&self) -> String {
        match self.position {
            RecordPosition::Line(line) => format!("{}:{line}", self.source),
            position @ RecordPosition::Element(_) => format!("{}:{position}", self.source),
        }
    }
}

/// Load inline JSON Lines, JSON Lines files, then JSON array files, preserving
/// argument order within each input kind and record order within each input.
pub(crate) fn load(inline: &[String], line_files: &[PathBuf], array_files: &[PathBuf]) -> Result<Vec<JsonRecord>, EachError> {
    let mut records = Vec::new();
    for (index, text) in inline.iter().enumerate() {
        let source = Arc::from(format!("--json-lines #{}", index + 1));
        parse_inline(text, &source, &mut records)?;
    }
    for path in line_files {
        let display = path.display().to_string();
        let file = File::open(path).map_err(|error| JsonLinesFileReadError::caused_by(display.clone(), error))?;
        let source = Arc::from(display);
        parse_file(BufReader::new(file), &source, &mut records)?;
    }
    for path in array_files {
        let display = path.display().to_string();
        let text = fs::read_to_string(path).map_err(|error| JsonArrayFileReadError::caused_by(display.clone(), error))?;
        let source = Arc::from(display);
        parse_array(&text, &source, &mut records)?;
    }
    Ok(records)
}

fn parse_inline(text: &str, source: &Arc<str>, records: &mut Vec<JsonRecord>) -> Result<(), EachError> {
    for (index, raw_line) in text.lines().enumerate() {
        parse_line(raw_line, source, index + 1, records)?;
    }
    Ok(())
}

fn parse_file(mut reader: impl BufRead, source: &Arc<str>, records: &mut Vec<JsonRecord>) -> Result<(), EachError> {
    let mut bytes = Vec::new();
    let mut line_number = 0;
    loop {
        bytes.clear();
        let read = reader
            .read_until(b'\n', &mut bytes)
            .map_err(|error| JsonLinesFileReadError::caused_by(source.to_string(), error))?;
        // #[gamma::skip(cond.always_false, tag = "timeout", reason = "ignoring EOF retries read_until on the exhausted reader forever; campaign log 4539")]
        if read == 0 {
            return Ok(());
        }
        line_number += 1;
        let line = std::str::from_utf8(&bytes).map_err(|error| JsonLinesFileUtf8Error::caused_by(source.to_string(), error))?;
        parse_line(line, source, line_number, records)?;
    }
}

fn parse_line(raw_line: &str, source: &Arc<str>, line_number: usize, records: &mut Vec<JsonRecord>) -> Result<(), EachError> {
    let line = if line_number == 1 {
        raw_line.strip_prefix('\u{feff}').unwrap_or(raw_line)
    } else {
        raw_line
    };
    if line.trim().is_empty() {
        return Ok(());
    }
    let value = serde_json::from_str(line).map_err(|error| json_parse_error(source, line_number, &error))?;
    push_record(value, source, RecordPosition::Line(line_number), records)
}

fn parse_array(text: &str, source: &Arc<str>, records: &mut Vec<JsonRecord>) -> Result<(), EachError> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let value = serde_json::from_str(text).map_err(|error| json_parse_error(source, error.line(), &error))?;
    let Value::Array(values) = value else {
        return Err(JsonArrayShapeError::new(source.to_string()).into());
    };
    for (index, value) in values.into_iter().enumerate() {
        push_record(value, source, RecordPosition::Element(index + 1), records)?;
    }
    Ok(())
}

fn json_parse_error(source: &str, line: usize, error: &serde_json::Error) -> JsonParseError {
    let rendered = error.to_string();
    let location = format!(" at line {} column {}", error.line(), error.column());
    let reason = rendered.strip_suffix(&location).unwrap_or(&rendered).to_owned();
    JsonParseError::new(source.to_owned(), line, error.column(), reason)
}

fn push_record(value: Value, source: &Arc<str>, position: RecordPosition, records: &mut Vec<JsonRecord>) -> Result<(), EachError> {
    let Value::Object(fields) = value else {
        return Err(JsonRecordShapeError::new(source.to_string(), position).into());
    };
    records.push(JsonRecord {
        fields,
        source: Arc::clone(source),
        position,
    });
    Ok(())
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use std::error::Error as _;

    use super::*;

    #[test]
    fn array_accepts_bom_and_empty_array() {
        let source = Arc::from("records.json");
        let mut records = Vec::new();
        parse_array("\u{feff} \n[]\n", &source, &mut records).expect("empty array contributes no records");
        assert_eq!(records, [] as [JsonRecord; 0]);
        parse_array("\u{feff}[\n{\"name\":\"widget\"}\n]", &source, &mut records).expect("BOM precedes a valid array");
        assert_eq!(records[0].fields["name"], "widget");
    }

    #[test]
    fn array_rejects_non_arrays_and_non_object_elements() {
        let source = Arc::from("records.json");
        let error = parse_array("{}", &source, &mut Vec::new()).expect_err("a standalone object is not an array");
        let cause = error
            .source()
            .and_then(|source| source.downcast_ref::<JsonArrayShapeError>())
            .expect("top-level shape error");
        assert_eq!(cause.source, "records.json");

        let error = parse_array("[\n{},\n[],\n{}\n]", &source, &mut Vec::new()).expect_err("nested arrays are not records");
        let cause = error
            .source()
            .and_then(|source| source.downcast_ref::<JsonRecordShapeError>())
            .expect("element shape error");
        assert_eq!(cause.source, "records.json");
        assert_eq!(cause.position, RecordPosition::Element(2));
    }

    #[test]
    fn array_rejects_trailing_data_at_its_physical_location() {
        let source = Arc::from("records.json");
        let error = parse_array("[\n{}\n]\n  {}", &source, &mut Vec::new()).expect_err("trailing data is not part of the array");
        let cause = error
            .source()
            .and_then(|source| source.downcast_ref::<JsonParseError>())
            .expect("syntax error");
        assert_eq!(cause.source, "records.json");
        assert_eq!((cause.line, cause.column), (4, 3));
        assert_eq!(cause.reason, "trailing characters");
    }

    #[test]
    fn array_placeholder_errors_report_the_element_not_its_line() {
        let source = Arc::from("records.json");
        let mut records = Vec::new();
        parse_array("[\n{\"version\":\"1.0\"},\n{\"version\":null}\n]", &source, &mut records).expect("valid array of objects");
        let command = ["checker".to_owned(), "{json:version}".to_owned()];
        let error = crate::plan::Plan::build_json(&records, &command, None).expect_err("a null version must prevent command planning");
        let cause = error
            .source()
            .and_then(|source| source.downcast_ref::<crate::error::JsonRecordFieldError>())
            .expect("JSON field error");
        assert_eq!(cause.source, "records.json");
        assert_eq!(cause.position, RecordPosition::Element(2));
        assert_eq!(cause.key, "version");
        assert_eq!(cause.reason, "field is not a string");
    }

    #[test]
    fn file_reader_errors_and_parse_line_numbers_are_preserved() {
        struct FailingReader;
        impl std::io::Read for FailingReader {
            fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
                Err(std::io::Error::other("injected reader failure"))
            }
        }
        impl std::io::BufRead for FailingReader {
            fn fill_buf(&mut self) -> std::io::Result<&[u8]> {
                Err(std::io::Error::other("injected reader failure"))
            }
            fn consume(&mut self, _: usize) {}
        }
        let source: Arc<str> = Arc::from("campaign.jsonl");
        let mut records = Vec::new();
        let error = parse_file(FailingReader, &source, &mut records).expect_err("reader failure must be returned");
        assert!(error.to_string().contains("campaign.jsonl"), "{error}");
        let error = parse_file(std::io::Cursor::new("\n\n{bad\n"), &source, &mut records).expect_err("line three contains invalid JSON");
        assert!(error.to_string().contains("line 3,"), "{error}");
        assert_eq!(records.len(), 0);
        let error = parse_file(std::io::Cursor::new("{}\n\u{feff}{}\n"), &source, &mut records)
            .expect_err("only the first line may start with a BOM");
        assert!(error.to_string().contains("line 2,"), "{error}");
        assert_eq!(records.len(), 1);
    }

    #[test]
    #[cfg_attr(miri, ignore = "reads checked-in fixtures; Miri isolation forbids filesystem access")]
    fn mixed_json_inputs_preserve_order_and_duplicates() {
        let fixtures = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests").join("fixtures");
        let array = fixtures.join("release-candidates.json");
        let records = load(
            &["{\"name\":\"inline\"}\n{\"name\":\"inline\"}\n".to_owned()],
            &[fixtures.join("records.jsonl")],
            &[array.clone(), array],
        )
        .expect("load mixed JSON inputs");
        let names = records
            .iter()
            .map(|record| record.fields["name"].as_str().expect("string name"))
            .collect::<Vec<_>>();
        assert_eq!(
            names,
            [
                "inline",
                "inline",
                "file",
                "file",
                "widget",
                "new-crate",
                "peer",
                "widget",
                "new-crate",
                "peer"
            ]
        );
    }

    #[test]
    fn invalid_json_and_non_objects_fail_loudly() {
        let invalid = load(&["{bad".to_owned()], &[], &[])
            .expect_err("invalid JSON must fail")
            .to_string();
        assert!(invalid.contains("--json-lines #1"));
        assert!(invalid.contains("line 1"));
        assert!(invalid.contains("column 2"));
        assert!(!invalid.contains("line 1 column"), "{invalid}");

        let indented = load(&["  {bad".to_owned()], &[], &[])
            .expect_err("invalid indented JSON must fail")
            .to_string();
        assert!(indented.contains("line 1, column 4"), "{indented}");

        let array = load(&["[]".to_owned()], &[], &[]).expect_err("array records must fail").to_string();
        assert!(array.contains("must be an object"));
    }

    #[test]
    fn non_object_records_report_their_exact_physical_line() {
        let source: Arc<str> = Arc::from("shapes.jsonl");
        for value in ["[]", "null", "42", "\"text\"", "true"] {
            let mut records = Vec::new();
            let input = format!("\n{{\"name\":\"kept\"}}\n{value}\n{{\"name\":\"unread\"}}\n");

            let error = parse_file(std::io::Cursor::new(input), &source, &mut records)
                .expect_err("each scalar or array must be rejected as a record");

            assert_eq!(error.to_string(), "JSON record in shapes.jsonl at line 3 must be an object");
            assert_eq!(records.len(), 1);
            assert_eq!(records[0].fields["name"], "kept");
            assert_eq!(records[0].position, RecordPosition::Line(2));
        }
    }

    #[test]
    #[cfg_attr(miri, ignore = "uses temporary files; Miri isolation forbids filesystem access")]
    fn file_io_and_utf8_errors_name_the_file() {
        let temp = tempfile::tempdir().expect("temporary directory");
        let missing = temp.path().join("missing.jsonl");
        let missing_error = load(&[], std::slice::from_ref(&missing), &[])
            .expect_err("missing file must fail")
            .to_string();
        assert!(missing_error.contains("missing.jsonl"));

        let invalid = temp.path().join("invalid.jsonl");
        std::fs::write(&invalid, [0xff, 0xfe]).expect("write invalid UTF-8");
        let utf8_error = load(&[], &[invalid], &[]).expect_err("invalid UTF-8 must fail").to_string();
        assert!(utf8_error.contains("invalid.jsonl"));
        assert!(utf8_error.contains("UTF-8"));
    }

    #[test]
    #[cfg_attr(miri, ignore = "reads a filesystem path; Miri isolation forbids filesystem access")]
    fn array_file_read_failure_names_the_path_and_preserves_the_io_error() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("fixtures")
            .join("missing-array.json");
        let error = load(&[], &[], std::slice::from_ref(&path)).expect_err("the array file is absent from the fixtures");
        let cause = error
            .source()
            .and_then(|source| source.downcast_ref::<JsonArrayFileReadError>())
            .expect("array file read error");
        assert_eq!(cause.path, path.display().to_string());
        let io_error = cause
            .source()
            .and_then(|source| source.downcast_ref::<std::io::Error>())
            .expect("underlying I/O error");
        assert_eq!(io_error.kind(), std::io::ErrorKind::NotFound);
    }

    #[test]
    #[cfg_attr(miri, ignore = "reads a checked-in fixture; Miri isolation forbids filesystem access")]
    fn array_file_syntax_failure_names_the_path_and_location() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("fixtures")
            .join("records.jsonl");
        let error = load(&[], &[], std::slice::from_ref(&path)).expect_err("two standalone objects are not an array");
        let cause = error
            .source()
            .and_then(|source| source.downcast_ref::<JsonParseError>())
            .expect("array file syntax error");
        assert_eq!(cause.source, path.display().to_string());
        assert_eq!((cause.line, cause.column), (3, 1));
        assert_eq!(cause.reason, "trailing characters");
    }
}
