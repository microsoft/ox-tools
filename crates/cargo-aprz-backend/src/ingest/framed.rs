// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::fs::File;
use std::io::{BufWriter, Read, Seek, Write};
use std::path::Path;

use ohno::{IntoAppError, app_err};
use serde::Serialize;
use serde::de::DeserializeOwned;

/// Magic prefix that identifies the framed Catalog snapshot format.
const SNAPSHOT_MAGIC: &[u8; 8] = b"APRZSN01";
/// Maximum entry count retained in one compressed frame.
const MAX_LINES_PER_FRAME: u16 = 64;
/// Approximate uncompressed size at which a frame is completed.
const TARGET_FRAME_BYTES: usize = 64 * 1024;
/// Prevents corrupted compressed input from expanding without a practical memory bound.
const MAX_DECOMPRESSED_FRAME_BYTES: usize = 32 * 1024 * 1024;
/// Compression level balancing ingest time and Catalog snapshot size.
const ZSTD_LEVEL: i32 = 3;

/// Location of one compressed frame payload within a snapshot file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct FrameSpan {
    /// Byte offset immediately after the frame header.
    pub(crate) offset: u64,
    /// Number of compressed bytes in the frame payload.
    pub(crate) compressed_len: u32,
}

/// Writes independently compressed batches of newline-delimited JSON entries.
pub(crate) struct FramedSnapshotWriter {
    writer: BufWriter<File>,
    uncompressed: Vec<u8>,
    line_count: u16,
    entry_count: usize,
}

impl FramedSnapshotWriter {
    /// Creates a snapshot file and writes its format marker.
    pub(crate) fn create(path: &Path) -> Result<Self, ohno::AppError> {
        let mut writer = BufWriter::new(File::create(path).into_app_err("creating framed Catalog snapshot")?);
        writer
            .write_all(SNAPSHOT_MAGIC)
            .into_app_err("writing framed Catalog snapshot marker")?;
        Ok(Self {
            writer,
            uncompressed: Vec::with_capacity(TARGET_FRAME_BYTES),
            line_count: 0,
            entry_count: 0,
        })
    }

    /// Appends one JSON entry and completes a frame when its target is reached.
    pub(crate) fn write_entry<T>(&mut self, value: &T) -> Result<(), ohno::AppError>
    where
        T: Serialize,
    {
        serde_json::to_writer(&mut self.uncompressed, value)?;
        self.uncompressed.push(b'\n');
        self.line_count = self
            .line_count
            .checked_add(1)
            .ok_or_else(|| app_err!("framed Catalog snapshot line count overflow"))?;
        self.entry_count = self
            .entry_count
            .checked_add(1)
            .ok_or_else(|| app_err!("framed Catalog snapshot entry count overflow"))?;
        if self.line_count >= MAX_LINES_PER_FRAME || self.uncompressed.len() >= TARGET_FRAME_BYTES {
            self.flush_frame()?;
        }
        Ok(())
    }

    /// Completes the final frame and returns the number of entries written.
    pub(crate) fn finish(mut self) -> Result<usize, ohno::AppError> {
        if self.line_count > 0 {
            self.flush_frame()?;
        }
        self.writer.flush().into_app_err("flushing framed Catalog snapshot")?;
        Ok(self.entry_count)
    }

    fn flush_frame(&mut self) -> Result<(), ohno::AppError> {
        write_frame(&mut self.writer, &self.uncompressed, self.line_count)?;
        self.uncompressed.clear();
        self.line_count = 0;
        Ok(())
    }
}

/// Scans every frame of a snapshot and visits its independently decoded entries.
pub(crate) fn scan_frames(
    path: &Path,
    mut visit: impl FnMut(FrameSpan, u16, &[u8]) -> Result<(), ohno::AppError>,
) -> Result<(), ohno::AppError> {
    let mut file = File::open(path).into_app_err("opening framed Catalog snapshot")?;
    let mut magic = [0; SNAPSHOT_MAGIC.len()];
    file.read_exact(&mut magic).into_app_err("reading framed Catalog snapshot marker")?;
    if &magic != SNAPSHOT_MAGIC {
        return Err(app_err!("framed Catalog snapshot has invalid magic"));
    }
    let file_len = file.metadata().into_app_err("reading framed Catalog snapshot metadata")?.len();
    loop {
        let header_offset = file.stream_position().into_app_err("reading framed Catalog snapshot position")?;
        let mut header = [0_u8; 6];
        match file.read_exact(&mut header) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => {
                if header_offset == file_len {
                    return Ok(());
                }
                return Err(error).into_app_err("reading framed Catalog snapshot frame header");
            }
            Err(error) => return Err(error).into_app_err("reading framed Catalog snapshot frame header"),
        }
        let compressed_len = u32::from_le_bytes(header[..4].try_into().expect("header split has four bytes"));
        let line_count = u16::from_le_bytes(header[4..].try_into().expect("header split has two bytes"));
        if line_count == 0 {
            return Err(app_err!("framed Catalog snapshot contains an empty frame"));
        }
        if line_count > MAX_LINES_PER_FRAME {
            return Err(app_err!("framed Catalog snapshot frame contains too many lines: {line_count}"));
        }
        let offset = file
            .stream_position()
            .into_app_err("reading framed Catalog snapshot frame offset")?;
        ensure_frame_fits(file_len, offset, compressed_len)?;
        let compressed = read_exact_length(&mut file, compressed_len, "framed Catalog snapshot payload")?;
        let decompressed = decompress_frame(&compressed)?;
        if count_lines(&decompressed) != usize::from(line_count) {
            return Err(app_err!("framed Catalog snapshot header does not match its decoded line count"));
        }
        visit(FrameSpan { offset, compressed_len }, line_count, &decompressed)?;
    }
}

/// Reads one entry at an explicit frame offset.
pub(crate) fn read_entry<T>(file: &File, span: FrameSpan, line_in_frame: u16) -> Result<T, ohno::AppError>
where
    T: DeserializeOwned,
{
    let file_len = file.metadata().into_app_err("reading indexed Catalog snapshot metadata")?.len();
    ensure_frame_fits(file_len, span.offset, span.compressed_len)?;
    let compressed = read_exact_at(file, span.offset, span.compressed_len)?;
    let decompressed = decompress_frame(&compressed)?;
    deserialize_line(&decompressed, line_in_frame)
}

fn write_frame(writer: &mut impl Write, uncompressed: &[u8], line_count: u16) -> Result<(), ohno::AppError> {
    let compressed = zstd::bulk::compress(uncompressed, ZSTD_LEVEL).into_app_err("compressing framed Catalog snapshot")?;
    let compressed_len = u32::try_from(compressed.len()).into_app_err("framed Catalog snapshot compressed frame is too large")?;
    writer
        .write_all(&compressed_len.to_le_bytes())
        .and_then(|()| writer.write_all(&line_count.to_le_bytes()))
        .and_then(|()| writer.write_all(&compressed))
        .into_app_err("writing framed Catalog snapshot frame")
}

fn decompress_frame(compressed: &[u8]) -> Result<Vec<u8>, ohno::AppError> {
    let output_limit = u64::try_from(MAX_DECOMPRESSED_FRAME_BYTES)
        .expect("decompression bound fits in u64")
        .checked_add(1)
        .expect("decompression bound cannot overflow u64");
    let decoder = zstd::stream::read::Decoder::new(compressed).into_app_err("decompressing framed Catalog snapshot frame")?;
    let mut limited = decoder.take(output_limit);
    let mut decompressed = Vec::new();
    limited
        .read_to_end(&mut decompressed)
        .into_app_err("decompressing framed Catalog snapshot frame")?;
    if decompressed.len() > MAX_DECOMPRESSED_FRAME_BYTES {
        return Err(app_err!("framed Catalog snapshot decompressed frame is too large"));
    }
    Ok(decompressed)
}

fn deserialize_line<T>(decompressed: &[u8], line_in_frame: u16) -> Result<T, ohno::AppError>
where
    T: DeserializeOwned,
{
    let line = decompressed
        .split_inclusive(|byte| *byte == b'\n')
        .nth(usize::from(line_in_frame))
        .ok_or_else(|| app_err!("Catalog index line is not present in its snapshot frame"))?;
    let line = line
        .strip_suffix(b"\n")
        .ok_or_else(|| app_err!("Catalog index line is not newline terminated"))?;
    Ok(serde_json::from_slice(line)?)
}

fn count_lines(value: &[u8]) -> usize {
    value
        .strip_suffix(b"\n")
        .map_or(0, |body| body.split(|byte| *byte == b'\n').count())
}

fn read_exact_length(reader: &mut impl Read, length: u32, operation: &str) -> Result<Vec<u8>, ohno::AppError> {
    let length = usize::try_from(length).into_app_err("framed Catalog snapshot length does not fit in memory")?;
    let mut value = vec![0; length];
    reader.read_exact(&mut value).into_app_err(operation)?;
    Ok(value)
}

fn ensure_frame_fits(file_len: u64, offset: u64, length: u32) -> Result<(), ohno::AppError> {
    let remaining = file_len
        .checked_sub(offset)
        .ok_or_else(|| app_err!("framed Catalog snapshot frame offset exceeds file length"))?;
    if u64::from(length) > remaining {
        return Err(app_err!("framed Catalog snapshot compressed frame exceeds remaining file data"));
    }
    Ok(())
}

#[cfg(unix)]
fn read_exact_at(file: &File, offset: u64, length: u32) -> Result<Vec<u8>, ohno::AppError> {
    use std::os::unix::fs::FileExt;

    let length = usize::try_from(length).into_app_err("indexed Catalog snapshot length does not fit in memory")?;
    let mut value = vec![0; length];
    file.read_exact_at(&mut value, offset)
        .into_app_err("reading indexed Catalog snapshot frame")?;
    Ok(value)
}

#[cfg(windows)]
fn read_exact_at(file: &File, offset: u64, length: u32) -> Result<Vec<u8>, ohno::AppError> {
    use std::io::ErrorKind;
    use std::os::windows::fs::FileExt;

    let length = usize::try_from(length).into_app_err("indexed Catalog snapshot length does not fit in memory")?;
    let mut value = vec![0; length];
    let mut completed = 0;
    while completed < value.len() {
        let count = file
            .seek_read(&mut value[completed..], offset.saturating_add(completed as u64))
            .into_app_err("reading indexed Catalog snapshot frame")?;
        if count == 0 {
            return Err(std::io::Error::new(ErrorKind::UnexpectedEof, "indexed Catalog snapshot frame ended early").into());
        }
        completed = completed
            .checked_add(count)
            .expect("completed bytes cannot exceed the fixed frame buffer");
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::{decompress_frame, deserialize_line, write_frame};

    #[test]
    fn framed_entries_round_trip_with_independent_line_lookup() {
        let mut uncompressed = Vec::new();
        for value in 1_u64..=3 {
            serde_json::to_writer(&mut uncompressed, &value).expect("entry serializes");
            uncompressed.push(b'\n');
        }
        let mut framed = Vec::new();
        write_frame(&mut framed, &uncompressed, 3).expect("frame writes");

        let compressed_len = u32::from_le_bytes(framed[..4].try_into().expect("length field"));
        assert_eq!(u16::from_le_bytes(framed[4..6].try_into().expect("line field")), 3);
        let decompressed = decompress_frame(&framed[6..]).expect("frame decompresses");
        assert_eq!(decompressed, uncompressed);
        assert_eq!(compressed_len as usize, framed.len() - 6);
        assert_eq!(deserialize_line::<u64>(&decompressed, 1).expect("middle entry deserializes"), 2);
    }

    #[test]
    fn indexed_line_lookup_rejects_missing_newline() {
        let error = deserialize_line::<u64>(b"42", 0).expect_err("unterminated entry fails");
        assert!(error.to_string().contains("newline terminated"));
    }
}
