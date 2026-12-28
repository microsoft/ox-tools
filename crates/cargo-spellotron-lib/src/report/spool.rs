// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

#[cfg(any(test, coverage_nightly))]
use core::cell::RefCell;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Cursor, Read, Seek as _, SeekFrom, Write};

use camino::Utf8PathBuf;
use serde::Serialize;
use tempfile::NamedTempFile;

const MEMORY_LIMIT: usize = 256 * 1024;
const ENTRY_SEPARATOR: u8 = 0x1e;
const WRITE_BUFFER_SIZE: usize = 8 * 1024;

#[derive(Debug)]
pub(super) struct Spool {
    storage: Storage,
    count: usize,
    memory_limit: usize,
    peak_memory: usize,
    #[cfg(any(test, coverage_nightly))]
    sync_before_read: bool,
}

#[derive(Debug)]
enum Storage {
    Memory(Vec<u8>),
    /// `(file, length_entries, write_offset)` — the offset tracks how many bytes have been
    /// committed to the file so that each entry writer can record its rollback point without a
    /// per-entry `fstat`.
    Disk(NamedTempFile, usize, u64),
}

impl Spool {
    pub(super) const fn new() -> Self {
        Self::with_limit(MEMORY_LIMIT)
    }

    const fn with_limit(memory_limit: usize) -> Self {
        Self {
            storage: Storage::Memory(Vec::new()),
            count: 0,
            memory_limit,
            peak_memory: 0,
            #[cfg(any(test, coverage_nightly))]
            sync_before_read: false,
        }
    }

    #[cfg(test)]
    const fn with_limit_and_sync(memory_limit: usize) -> Self {
        Self {
            storage: Storage::Memory(Vec::new()),
            count: 0,
            memory_limit,
            peak_memory: 0,
            sync_before_read: true,
        }
    }

    #[cfg(test)]
    pub(super) const fn for_failure_test(memory_limit: usize, sync_before_read: bool) -> Self {
        if sync_before_read {
            Self::with_limit_and_sync(memory_limit)
        } else {
            Self::with_limit(memory_limit)
        }
    }

    pub(super) fn push<T: Serialize>(&mut self, value: &T) -> io::Result<()> {
        if let Storage::Memory(bytes) = &mut self.storage {
            let encoded = serde_json::to_vec_pretty(value).map_err(io::Error::other)?;
            let length =
            // #[gamma::skip(try.propagate_to_unwrap, tag = "equivalent", reason = "These usize-to-u64 conversions cannot fail on supported 32/64-bit Rust targets. Serialized/spilled/consumed buffer lengths fit usize and therefore fit u64; changing only the error or fallback path cannot affect output.")]
            u64::try_from(encoded.len())
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?
                .to_le_bytes();
            let additional = encoded.len().saturating_add(size_of::<u64>());
            if bytes.len().saturating_add(additional) <= self.memory_limit {
                bytes.extend_from_slice(&length);
                bytes.extend_from_slice(&encoded);
                self.peak_memory = self.peak_memory.max(bytes.len());
                self.count += 1;
                return Ok(());
            }

            let spilled_bytes = bytes.len();
            self.storage = Storage::Disk(
                spill(bytes)?,
                self.count,
                u64::try_from(spilled_bytes).unwrap_or(
                    // #[gamma::skip(expr.decrement, tag = "equivalent", reason = "These usize-to-u64 conversions cannot fail on supported 32/64-bit Rust targets. Serialized/spilled/consumed buffer lengths fit usize and therefore fit u64; changing only the error or fallback path cannot affect output.")]
                    u64::MAX,
                ),
            );
            Self::write_encoded_entry(&mut self.storage, length, &encoded)?;
            *disk_length_entries(&mut self.storage) += 1;
            self.count += 1;
            return Ok(());
        }

        let mut writer =
        // #[gamma::skip(try.propagate_to_unwrap, tag = "equivalent", reason = "EntryWriter::new performs no I/O and fails only for Storage::Memory. push reaches this call only after its memory branch returned; write_encoded_entry is called immediately after assigning Storage::Disk. The error branch is unreachable through supported spool operations.")]
        EntryWriter::new(&mut self.storage)?;
        let serialized = serde_json::to_writer_pretty(&mut writer, value);
        let result = match serialized {
            Ok(()) => writer.write_all(&[ENTRY_SEPARATOR]).and_then(|()| writer.finish_entry()),
            Err(error) => Err(writer.serialization_error(error)),
        };
        complete_entry(writer, result)?;
        self.count += 1;
        Ok(())
    }

    fn write_encoded_entry(storage: &mut Storage, length: [u8; size_of::<u64>()], encoded: &[u8]) -> io::Result<()> {
        let mut writer = EntryWriter::new(storage)?;
        let result = writer
            .write_all(&length)
            .and_then(|()| writer.write_all(encoded))
            .and_then(|()| writer.finish_entry());
        complete_entry(writer, result)
    }

    pub(super) fn write_array(&mut self, out: &mut dyn Write, item_indent: usize) -> io::Result<()> {
        if self.count == 0 {
            return out.write_all(b"[]");
        }

        out.write_all(b"[\n")?;
        let count = self.count;

        match &mut self.storage {
            Storage::Memory(bytes) => {
                let mut reader = Cursor::new(bytes.as_slice());
                write_entries(
                    &mut reader,
                    out,
                    count,
                    // #[gamma::skip(expr.increment, tag = "equivalent", reason = "Memory entries are all length-encoded; every index below count is also below count plus one, so the decoding branch is unchanged.")]
                    count,
                    item_indent,
                )?;
            }
            Storage::Disk(file, length_entries, _offset) => {
                flush_spill(file.as_file_mut())?;
                #[cfg(any(test, coverage_nightly))]
                if self.sync_before_read {
                    sync_spill(file.as_file())?;
                }
                let _position = seek_spill(file.as_file_mut(), SeekFrom::Start(0))?;
                let mut reader = BufReader::new(SpillReader(file.as_file_mut()));
                write_entries(&mut reader, out, count, *length_entries, item_indent)?;
            }
        }

        write!(out, "{:width$}]", "", width = item_indent.saturating_sub(2))
    }

    /// Replays each stored entry's raw bytes to `visit`, in the order they were pushed.
    ///
    /// The counterpart to [`Spool::write_array`] for a reporter whose final document is not a JSON
    /// array: the entries are read back exactly as they were serialized so that a format such as
    /// `JUnit` XML can re-render them, while the same bounded-memory spilling still applies.
    pub(super) fn read_all(&mut self, mut visit: impl FnMut(&[u8]) -> io::Result<()>) -> io::Result<()> {
        if self.count == 0 {
            return Ok(());
        }

        let count = self.count;

        match &mut self.storage {
            Storage::Memory(bytes) => {
                let mut reader = Cursor::new(bytes.as_slice());
                read_entries(
                    &mut reader,
                    count,
                    // #[gamma::skip(expr.increment, tag = "equivalent", reason = "Memory entries are all length-encoded; every index below count is also below count plus one, so the decoding branch is unchanged.")]
                    count,
                    &mut visit,
                )
            }
            Storage::Disk(file, length_entries, _offset) => {
                flush_spill(file.as_file_mut())?;
                #[cfg(any(test, coverage_nightly))]
                if self.sync_before_read {
                    sync_spill(file.as_file())?;
                }
                let length_entries = *length_entries;
                let _position = seek_spill(file.as_file_mut(), SeekFrom::Start(0))?;
                let mut reader = BufReader::new(SpillReader(file.as_file_mut()));
                read_entries(&mut reader, count, length_entries, &mut visit)
            }
        }
    }

    #[cfg(test)]
    const fn peak_memory(&self) -> usize {
        self.peak_memory
    }

    #[cfg(test)]
    const fn is_disk(&self) -> bool {
        matches!(self.storage, Storage::Disk(_, _, _))
    }
}

impl Default for Spool {
    fn default() -> Self {
        Self::new()
    }
}

fn disk_length_entries(storage: &mut Storage) -> &mut usize {
    let Storage::Disk(_, length_entries, _) = storage else {
        unreachable!("the memory spool was just spilled");
    };
    length_entries
}

fn complete_entry(mut writer: EntryWriter<'_>, result: io::Result<()>) -> io::Result<()> {
    match result {
        Ok(()) => Ok(()),
        Err(error) => {
            writer.rollback();
            Err(error)
        }
    }
}

pub(super) fn write_pretty<T: Serialize>(out: &mut dyn Write, value: &T, continuation_indent: usize) -> io::Result<()> {
    let encoded = serde_json::to_vec_pretty(value).map_err(io::Error::other)?;
    write_indented(&encoded, out, continuation_indent, &mut false)
}

struct EntryWriter<'a> {
    storage: &'a mut Storage,
    start: u64,
    failure: Option<(io::ErrorKind, String)>,
    buffer: [u8; WRITE_BUFFER_SIZE],
    buffered: usize,
}

impl<'a> EntryWriter<'a> {
    fn new(storage: &'a mut Storage) -> io::Result<Self> {
        let start = match storage {
            Storage::Disk(_, _, offset) => *offset,
            Storage::Memory(_) => return Err(io::Error::other("a memory spool cannot use a disk entry writer")),
        };

        Ok(Self {
            storage,
            start,
            failure: None,
            buffer: [
            // #[gamma::skip(literal.int_increment, tag = "equivalent", reason = "Only buffer[..buffered] is ever flushed, and write copies input over that prefix before buffered grows, so the initial byte values are never observed.")]
            0; WRITE_BUFFER_SIZE],
            buffered: 0,
        })
    }

    fn serialization_error(&self, error: serde_json::Error) -> io::Error {
        match &self.failure {
            Some((kind, message)) => io::Error::new(*kind, message.clone()),
            None => io::Error::other(error),
        }
    }

    fn remember(&mut self, error: &io::Error) {
        if self.failure.is_none() {
            self.failure = Some((error.kind(), error.to_string()));
        }
    }

    fn finish_entry(&mut self) -> io::Result<()> {
        self.flush_buffer()
    }

    // #[gamma::skip(fn_value.ok, tag = "timeout", reason = "Reporting success without flushing leaves the buffer full, so write finds no free space, copies nothing and loops forever.")]
    fn flush_buffer(&mut self) -> io::Result<()> {
        // #[gamma::skip(cond.always_true, tag = "timeout", reason = "Returning before flushing leaves the buffer full, so write finds no free space, copies nothing and loops forever.")]
        if self.buffered == 0 {
            return Ok(());
        }
        let flushed = self.buffered;
        let result = write_all_spill(disk_file_mut(self.storage), &self.buffer[..flushed]);
        if let Err(error) = &result {
            self.remember(error);
        } else {
            if let Storage::Disk(_, _, offset) = self.storage {
                *offset += u64::try_from(flushed).unwrap_or(
                    // #[gamma::skip(expr.decrement, tag = "equivalent", reason = "flushed is a buffer length, which always fits u64 on supported targets, so the fallback is never used.")]
                    u64::MAX,
                );
            }
            // #[gamma::skip(stmt.delete_assign, tag = "timeout", reason = "Without resetting the count the buffer stays full, so write finds no free space, copies nothing and loops forever.")]
            self.buffered = 0;
        }
        result
    }

    fn rollback(&mut self) {
        if let Storage::Disk(file, _, offset) = self.storage {
            let _ignored = file.as_file_mut().set_len(self.start);
            let _ignored = file.as_file_mut().seek(SeekFrom::End(0));
            *offset = self.start;
        }
    }
}

impl Write for EntryWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut remaining = buf;
        while !remaining.is_empty() {
            // #[gamma::skip(cond.always_false, cond.negate, relational.eq_to_ne, tag = "timeout", reason = "Skipping the flush of a full buffer leaves no free space, so nothing is copied and the loop never consumes the input.")]
            // #[gamma::skip(cond.always_true, tag = "performance-only", reason = "Flushing whenever the buffer is non-empty writes the same bytes to the same offsets in the same order, only in more write calls; a failed write is remembered and reported the same way.")]
            if self.buffered == self.buffer.len() {
                self.flush_buffer()?;
            }
            let available = self.buffer.len() - self.buffered;
            let copied = available.min(
                // #[gamma::skip(expr.decrement, tag = "timeout", reason = "Copying one byte less than a one-byte remainder copies nothing, so the loop never consumes the input.")]
                remaining.len(),
            );
            self.buffer[self.buffered..self.buffered + copied].copy_from_slice(&remaining[..copied]);
            self.buffered += copied;
            // #[gamma::skip(stmt.delete_assign, tag = "timeout", reason = "Without advancing the input slice the loop never consumes it and runs forever.")]
            remaining = &remaining[copied..];
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.flush_buffer()?;
        match self.storage {
            Storage::Memory(_) => Ok(()),
            Storage::Disk(file, _, _) => flush_spill(file.as_file_mut()),
        }
    }
}

fn write_entries(reader: &mut dyn BufRead, out: &mut dyn Write, count: usize, length_entries: usize, item_indent: usize) -> io::Result<()> {
    for index in 0..count {
        write!(out, "{:width$}", "", width = item_indent)?;
        let mut at_line_start = false;
        if index < length_entries {
            write_length_entry(reader, out, item_indent, &mut at_line_start)?;
        } else {
            write_delimited_entry(reader, out, item_indent, &mut at_line_start)?;
        }

        if index + 1 == count {
            out.write_all(b"\n")?;
        } else {
            out.write_all(b",\n")?;
        }
    }

    Ok(())
}

fn write_length_entry(reader: &mut dyn BufRead, out: &mut dyn Write, indent: usize, at_line_start: &mut bool) -> io::Result<()> {
    let mut length = [
    // #[gamma::skip(literal.int_increment, tag = "equivalent", reason = "read_exact overwrites all eight prefix bytes before they are decoded; on a short/error read the question mark returns before the initialized bytes can be used.")]
    0; size_of::<u64>()];
    reader.read_exact(&mut length)?;
    let mut remaining = u64::from_le_bytes(length);
    while remaining > 0 {
        let buffer = reader.fill_buf()?;
        if
        // #[gamma::skip(cond.always_false, tag = "timeout", reason = "These mutations timed out in the 2026-11-27 campaign.")]
        buffer.is_empty() {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "report spool entry is incomplete"));
        }
        let consumed = usize::try_from(remaining).map_or(
            // #[gamma::skip(expr.decrement, expr.increment, tag = "resource-boundary", reason = "Every u64 fits usize on 64-bit targets; reaching this fallback on 32-bit targets requires a multi-gigabyte encoded entry.")]
            buffer.len(),
            |remaining| {
                remaining.min(
                    // #[gamma::skip(expr.decrement, tag = "timeout", reason = "These mutations timed out in the 2026-11-27 campaign.")]
                    buffer.len(),
                )
            },
        );
        write_indented(&buffer[..consumed], out, indent, at_line_start)?;
        reader.consume(consumed);
        remaining -=
        // #[gamma::skip(try.propagate_to_unwrap, tag = "equivalent", reason = "These usize-to-u64 conversions cannot fail on supported 32/64-bit Rust targets. Serialized/spilled/consumed buffer lengths fit usize and therefore fit u64; changing only the error or fallback path cannot affect output.")]
        u64::try_from(consumed).map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    }
    Ok(())
}

fn write_delimited_entry(reader: &mut dyn BufRead, out: &mut dyn Write, indent: usize, at_line_start: &mut bool) -> io::Result<()> {
    loop {
        let buffer = reader.fill_buf()?;
        // #[gamma::skip(cond.always_false, tag = "timeout", reason = "At end of input an empty buffer has no separator, so nothing is consumed and the loop refills the same empty buffer forever.")]
        if buffer.is_empty() {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "report spool entry is incomplete"));
        }
        let separator = buffer.iter().position(|byte| *byte == ENTRY_SEPARATOR);
        let length = separator.unwrap_or(
            // #[gamma::skip(expr.decrement, tag = "timeout", reason = "With a one-byte buffer and no separator, one byte less consumes nothing, so the loop refills the same byte forever.")]
            buffer.len(),
        );
        write_indented(&buffer[..length], out, indent, at_line_start)?;
        // #[gamma::skip(stmt.delete_call, arith.add_to_mul, tag = "timeout", reason = "Without consuming the bytes just written, or consuming none of a separator-free buffer, the loop refills the same bytes forever.")]
        reader.consume(length + usize::from(separator.is_some()));
        if separator.is_some() {
            return Ok(());
        }
    }
}

fn write_indented(bytes: &[u8], out: &mut dyn Write, indent: usize, at_line_start: &mut bool) -> io::Result<()> {
    let mut start = 0;
    for (index, byte) in bytes.iter().enumerate() {
        if *at_line_start {
            write!(out, "{:width$}", "", width = indent)?;
            *at_line_start =
            // #[gamma::skip(assign_value.default, tag = "equivalent", reason = "bool::default() is false, identical to the replaced literal. Both reset the indentation state to false.")]
            false;
        }
        if *byte == b'\n' {
            out.write_all(&bytes[start..=index])?;
            start = index + 1;
            *at_line_start = true;
        }
    }
    out.write_all(&bytes[start..])
}

fn read_entries(
    reader: &mut dyn BufRead,
    count: usize,
    length_entries: usize,
    visit: &mut dyn FnMut(&[u8]) -> io::Result<()>,
) -> io::Result<()> {
    let mut entry = Vec::new();
    for index in 0..count {
        entry.clear();
        if index < length_entries {
            read_length_entry(reader, &mut entry)?;
        } else {
            read_delimited_entry(reader, &mut entry)?;
        }
        visit(&entry)?;
    }

    Ok(())
}

fn read_length_entry(reader: &mut dyn BufRead, entry: &mut Vec<u8>) -> io::Result<()> {
    let mut length = [
    // #[gamma::skip(literal.int_increment, tag = "equivalent", reason = "read_exact overwrites all eight prefix bytes before they are decoded; on a short or failed read the question mark returns before the initialized bytes can be used.")]
    0; size_of::<u64>()];
    reader.read_exact(&mut length)?;
    // #[gamma::skip(try.propagate_to_unwrap, tag = "equivalent", reason = "On the 64-bit targets the suite and the shipped binaries run on, every u64 fits usize, so the conversion never fails.")]
    let remaining = usize::try_from(u64::from_le_bytes(length)).map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    // #[gamma::skip(literal.int_increment, tag = "equivalent", reason = "read_exact overwrites every resized byte before the entry is visited; when it fails the error returns before the fill value can be observed.")]
    entry.resize(remaining, 0);
    reader.read_exact(entry)
}

fn read_delimited_entry(reader: &mut dyn BufRead, entry: &mut Vec<u8>) -> io::Result<()> {
    let read = reader.read_until(ENTRY_SEPARATOR, entry)?;
    if read == 0 || entry.last() != Some(&ENTRY_SEPARATOR) {
        return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "report spool entry is incomplete"));
    }
    let _separator = entry.pop();
    Ok(())
}

fn spill(bytes: &[u8]) -> io::Result<NamedTempFile> {
    // #[gamma::skip(try.propagate_to_unwrap, tag = "native-boundary", reason = "spool_directory fails only when the operating system reports no user cache directory, which tests cannot produce in-process without mutating the environment; spool_directory_from covers that error directly.")]
    let directory = spool_directory()?;
    create_spool_directory(&directory)?;
    let mut file = create_spill_file(&directory)?;
    write_all_spill(file.as_file_mut(), bytes)?;
    Ok(file)
}

fn spool_directory() -> io::Result<Utf8PathBuf> {
    #[cfg(any(test, coverage_nightly))]
    if let Some(directory) = test_directory() {
        return Ok(directory);
    }

    spool_directory_from(dirs::cache_dir())
}

fn spool_directory_from(root: Option<std::path::PathBuf>) -> io::Result<Utf8PathBuf> {
    let path = root
        .and_then(|path| Utf8PathBuf::from_path_buf(path).ok())
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no user cache directory is available for report spooling"))?;
    Ok(path.join("spellotron").join("report-spool"))
}

fn create_spool_directory(directory: &Utf8PathBuf) -> io::Result<()> {
    fail_test_operation(Operation::CreateDirectory)?;
    fs::create_dir_all(directory)
}

fn create_spill_file(directory: &Utf8PathBuf) -> io::Result<NamedTempFile> {
    fail_test_operation(Operation::CreateTemp)?;
    NamedTempFile::new_in(directory)
}

fn write_spill(file: &mut File, bytes: &[u8]) -> io::Result<usize> {
    fail_test_operation(Operation::Write)?;
    file.write(bytes)
}

fn write_all_spill(file: &mut File, bytes: &[u8]) -> io::Result<()> {
    write_all(bytes, |bytes| write_spill(file, bytes))
}

fn write_all(mut bytes: &[u8], mut write: impl FnMut(&[u8]) -> io::Result<usize>) -> io::Result<()> {
    while !bytes.is_empty() {
        let written = write(bytes)?;
        // #[gamma::skip(cond.always_false, literal.int_increment, tag = "timeout", reason = "A writer that keeps accepting zero bytes is then retried forever instead of failing with WriteZero.")]
        if written == 0 {
            return Err(write_zero_error());
        }
        // #[gamma::skip(stmt.delete_assign, expr.decrement, tag = "timeout", reason = "Not advancing past the written bytes, or advancing one byte short of a one-byte write, leaves the remainder unchanged so the loop never ends.")]
        bytes = &bytes[written..];
    }
    Ok(())
}

fn write_zero_error() -> io::Error {
    io::Error::new(io::ErrorKind::WriteZero, "failed to write report spill")
}

fn disk_file_mut(storage: &mut Storage) -> &mut File {
    let Storage::Disk(file, _, _) = storage else {
        unreachable!("only disk entries use the write buffer");
    };
    file.as_file_mut()
}

fn flush_spill(file: &mut File) -> io::Result<()> {
    fail_test_operation(Operation::Flush)?;
    file.flush()
}

#[cfg(any(test, coverage_nightly))]
fn sync_spill(file: &File) -> io::Result<()> {
    fail_test_operation(Operation::Sync)?;
    file.sync_data()
}

fn seek_spill(file: &mut File, position: SeekFrom) -> io::Result<u64> {
    fail_test_operation(Operation::Seek)?;
    file.seek(position)
}

struct SpillReader<'a>(&'a mut File);

impl Read for SpillReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        fail_test_operation(Operation::Read)?;
        self.0.read(buf)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Operation {
    CreateDirectory,
    CreateTemp,
    Write,
    Flush,
    #[cfg(any(test, coverage_nightly))]
    Sync,
    Seek,
    Read,
}

#[cfg(not(any(test, coverage_nightly)))]
#[expect(clippy::unnecessary_wraps, reason = "test and production operation wrappers share one signature")]
const fn fail_test_operation(_operation: Operation) -> io::Result<()> {
    Ok(())
}

#[cfg(any(test, coverage_nightly))]
thread_local! {
    static TEST_CONFIGURATION: RefCell<Option<TestConfiguration>> = const { RefCell::new(None) };
}

#[cfg(any(test, coverage_nightly))]
#[derive(Debug)]
struct TestConfiguration {
    directory: Utf8PathBuf,
    failure: Option<Operation>,
}

#[cfg(any(test, coverage_nightly))]
fn fail_test_operation(operation: Operation) -> io::Result<()> {
    TEST_CONFIGURATION.with(|configuration| {
        let mut configuration = configuration.borrow_mut();
        let Some(configuration) = configuration.as_mut() else {
            return Ok(());
        };
        if configuration.failure == Some(operation) {
            configuration.failure = None;
            return Err(io::Error::new(
                io::ErrorKind::StorageFull,
                format!("injected {operation:?} failure"),
            ));
        }
        Ok(())
    })
}

#[cfg(any(test, coverage_nightly))]
fn test_directory() -> Option<Utf8PathBuf> {
    TEST_CONFIGURATION.with(|configuration| configuration.borrow().as_ref().map(|configuration| configuration.directory.clone()))
}

#[cfg(test)]
pub(super) fn with_failure<T>(directory: Utf8PathBuf, failure: Operation, test: impl FnOnce() -> T) -> T {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            TEST_CONFIGURATION.with(|configuration| *configuration.borrow_mut() = None);
        }
    }

    TEST_CONFIGURATION.with(|configuration| {
        *configuration.borrow_mut() = Some(TestConfiguration {
            directory,
            failure: Some(failure),
        });
    });
    let _reset = Reset;
    test()
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io::{BufReader, Cursor, Error, ErrorKind, Read as _, Write as _};
    use std::path::PathBuf;

    use camino::Utf8PathBuf;
    use serde::ser::{Error as _, SerializeStruct as _};
    use serde::{Serialize, Serializer};
    use serde_json::json;
    use tempfile::{NamedTempFile, TempDir};

    use super::{
        ENTRY_SEPARATOR, EntryWriter, Operation, Spool, Storage, WRITE_BUFFER_SIZE, fail_test_operation, read_delimited_entry,
        read_entries, spool_directory_from, with_failure, write_all, write_delimited_entry, write_length_entry, write_pretty,
    };
    use crate::host::Host as _;

    #[test]
    fn regression_memory_spool_tracks_retained_bytes_and_replays_exact_indentation() {
        let values = [json!({"line": "first\nsecond", "nested": {"x": 1}}), json!({"last": true})];
        let mut spool = Spool::with_limit(4096);
        let mut retained = 0;
        for value in &values {
            retained += 8 + serde_json::to_vec_pretty(value).expect("reference serialization").len();
            spool.push(value).expect("in-memory spool");
            assert_eq!(spool.peak_memory(), retained);
        }
        let expected = format!(
            "[\n{}\n  ]",
            values
                .iter()
                .map(|value| {
                    serde_json::to_string_pretty(value)
                        .expect("reference JSON")
                        .lines()
                        .map(|line| format!("    {line}"))
                        .collect::<Vec<_>>()
                        .join("\n")
                })
                .collect::<Vec<_>>()
                .join(",\n")
        );
        let mut output = Vec::new();
        spool.write_array(&mut output, 4).expect("replay");
        assert_eq!(String::from_utf8(output).expect("UTF-8"), expected);
        for cutoff in 0..expected.len() {
            let mut host = crate::host::BrokenHost::after(cutoff);
            assert_eq!(
                spool.write_array(host.out(), 4).expect_err("closed output").kind(),
                ErrorKind::BrokenPipe
            );
        }
    }

    #[test]
    fn regression_delimited_entries_preserve_lines_indentation_and_all_output_errors() {
        let frames = b"{\n\"a\": 1\n}\x1e{\n\"b\": 2\n}\x1e";
        let expected = b"    {\n    \"a\": 1\n    },\n    {\n    \"b\": 2\n    }\n";
        for capacity in [1, 2, 7, 64] {
            let mut reader = BufReader::with_capacity(capacity, Cursor::new(frames));
            let mut output = Vec::new();
            super::write_entries(&mut reader, &mut output, 2, 0, 4).expect("two delimiter entries");
            assert_eq!(output, expected);
        }
        for cutoff in 0..expected.len() {
            let mut host = crate::host::BrokenHost::after(cutoff);
            let error = super::write_entries(&mut Cursor::new(frames), host.out(), 2, 0, 4).expect_err("closed output");
            assert_eq!(error.kind(), ErrorKind::BrokenPipe);
        }
    }

    #[test]
    fn regression_length_frames_preserve_single_bytes_and_exact_eof_diagnostics() {
        struct Fails;
        impl std::io::Read for Fails {
            fn read(&mut self, _buffer: &mut [u8]) -> std::io::Result<usize> {
                Err(Error::new(ErrorKind::PermissionDenied, "replay denied"))
            }
        }

        let mut frame = 1u64.to_le_bytes().to_vec();
        frame.push(b'7');
        let mut out = Vec::new();
        write_length_entry(&mut Cursor::new(&frame), &mut out, 2, &mut false).expect("one-byte JSON number");
        assert_eq!(out, b"7");
        for declared in [2, u64::MAX] {
            let mut frame = declared.to_le_bytes().to_vec();
            frame.push(b'7');
            let mut input = BufReader::with_capacity(2, Cursor::new(frame));
            let error = write_length_entry(&mut input, &mut Vec::new(), 2, &mut false).expect_err("truncated frame");
            assert_eq!(error.kind(), ErrorKind::UnexpectedEof);
            assert_eq!(error.to_string(), "report spool entry is incomplete");
        }
        let stream = Cursor::new(1u64.to_le_bytes()).chain(Fails);
        let error = write_length_entry(&mut BufReader::new(stream), &mut Vec::new(), 2, &mut false)
            .expect_err("body read fails after a valid prefix");
        assert_eq!(error.kind(), ErrorKind::PermissionDenied);
        assert_eq!(error.to_string(), "replay denied");
    }

    #[test]
    fn regression_disk_flush_commits_buffered_output_and_default_replay_does_not_sync() {
        let directory = Utf8PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let file = NamedTempFile::new_in(&directory).expect("test-owned report output");
        let mut storage = Storage::Disk(file, 0, 0);
        {
            let mut writer = EntryWriter::new(&mut storage).expect("disk writer");
            writer.write_all(b"report output").expect("buffered report");
            writer.flush().expect("explicit flush commits buffered bytes");
        }
        let Storage::Disk(file, _, _) = storage else {
            panic!("disk output stays on disk")
        };
        assert_eq!(fs::read(file.path()).expect("read test-owned output"), b"report output");
        with_failure(directory, Operation::Sync, || {
            assert_eq!(
                super::spool_directory().expect("injected report output directory"),
                Utf8PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            );
            let mut spool = Spool::with_limit(1);
            spool.push(&json!({"report": 1})).expect("test-owned spill output");
            let mut out = Vec::new();
            spool
                .write_array(&mut out, 2)
                .expect("ordinary replay does not request durable sync");
            assert_eq!(
                serde_json::from_slice::<serde_json::Value>(&out).expect("JSON"),
                json!([{"report": 1}])
            );
        });
    }

    #[test]
    fn spilling_bounds_retained_memory_and_preserves_entry_order() {
        let mut spool = Spool::with_limit(32);
        for index in 0..8 {
            spool.push(&json!({"index": index, "text": "abcdefgh"})).expect("spooled");
        }

        let mut out = Vec::new();
        spool.write_array(&mut out, 2).expect("written");
        let parsed: serde_json::Value = serde_json::from_slice(&out).expect("valid JSON");

        assert!(spool.is_disk());
        assert!(spool.peak_memory() <= 32);
        assert_eq!(parsed[0]["index"], 0);
        assert_eq!(parsed[7]["index"], 7);
    }

    #[test]
    fn the_production_spool_spills_only_above_256_kib() {
        const LIMIT: usize = 256 * 1024;
        const FRAME: usize = size_of::<u64>();

        let mut within = Spool::new();
        within.push(&"x".repeat(LIMIT - FRAME - 2)).expect("spooled");
        assert!(!within.is_disk(), "exactly 256 KiB stays in memory");

        let mut above = Spool::new();
        above.push(&"x".repeat(LIMIT - FRAME - 1)).expect("spooled");
        assert!(above.is_disk(), "one byte above 256 KiB spills");
    }

    #[test]
    fn spilling_preserves_entries_already_buffered_in_memory() {
        let mut spool = Spool::with_limit(48);
        spool.push(&json!({"value": 1})).expect("first entry");
        assert!(!spool.is_disk());

        spool.push(&json!({"value": "a value long enough to spill"})).expect("second entry");

        let mut out = Vec::new();
        spool.write_array(&mut out, 2).expect("written");
        assert!(spool.is_disk());
        assert_eq!(
            core::str::from_utf8(&out).expect("UTF-8"),
            "[\n  {\n    \"value\": 1\n  },\n  {\n    \"value\": \"a value long enough to spill\"\n  }\n]"
        );
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&out).expect("JSON"),
            json!([{"value": 1}, {"value": "a value long enough to spill"}])
        );
    }

    #[test]
    fn default_and_pretty_writing_cover_empty_and_unterminated_output() {
        let mut empty = Spool::default();
        let mut array = Vec::new();
        empty.write_array(&mut array, 2).expect("empty array");
        assert_eq!(array, b"[]");

        let mut pretty = Vec::new();
        write_pretty(&mut pretty, &json!({"outer": {"inner": 1}}), 4).expect("pretty JSON");
        assert_eq!(
            String::from_utf8(pretty).expect("UTF-8"),
            "{\n      \"outer\": {\n        \"inner\": 1\n      }\n    }"
        );
    }

    #[test]
    fn serialization_and_missing_cache_directory_failures_are_reported() {
        struct Fails;

        #[cfg_attr(coverage_nightly, coverage(off))]
        impl Serialize for Fails {
            fn serialize<S: Serializer>(&self, _serializer: S) -> Result<S::Ok, S::Error> {
                Err(S::Error::custom("injected serialization failure"))
            }
        }

        let error = Spool::new().push(&Fails).expect_err("serialization fails");
        assert_eq!(error.kind(), ErrorKind::Other);

        let error = spool_directory_from(None).expect_err("cache directory is unavailable");
        assert_eq!(error.kind(), ErrorKind::NotFound);
        assert!(format!("{:?}", Spool::new()).contains("Memory"));
    }

    #[test]
    #[cfg_attr(coverage_nightly, coverage(off))]
    fn disk_serialization_failures_roll_back_partial_frames_and_preserve_io_errors() {
        struct PartiallyFails {
            prefix: String,
        }

        #[cfg_attr(coverage_nightly, coverage(off))]
        impl Serialize for PartiallyFails {
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                let mut object = serializer.serialize_struct("PartiallyFails", 2)?;
                object.serialize_field("prefix", &self.prefix)?;
                Err(S::Error::custom("injected serialization failure"))
            }
        }

        let mut spool = Spool::with_limit(1);
        spool.push(&json!({"kept": true})).expect("initial entry");
        let original_count = spool.count;

        let plain = spool
            .push(&PartiallyFails {
                prefix: String::from("short"),
            })
            .expect_err("serialization fails");
        assert_eq!(plain.kind(), ErrorKind::Other);

        let guard = TempDir::new().expect("temporary directory");
        let directory = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("UTF-8 path");
        let injected = with_failure(directory, Operation::Write, || {
            spool
                .push(&PartiallyFails {
                    prefix: "x".repeat(WRITE_BUFFER_SIZE + 32),
                })
                .expect_err("the buffered write fails")
        });
        assert_eq!(injected.kind(), ErrorKind::StorageFull);
        assert_eq!(spool.count, original_count);

        let mut out = Vec::new();
        spool.write_array(&mut out, 2).expect("the surviving frame replays");
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&out).expect("valid JSON"),
            json!([{"kept": true}])
        );
    }

    #[test]
    #[cfg_attr(coverage_nightly, coverage(off))]
    fn entry_writer_guards_and_flush_paths_are_explicit() {
        let mut memory = Storage::Memory(Vec::new());
        let error = EntryWriter::new(&mut memory).err().expect("memory storage rejects a disk writer");
        assert_eq!(error.kind(), ErrorKind::Other);
        let error = Spool::write_encoded_entry(&mut memory, [0; size_of::<u64>()], b"entry")
            .expect_err("an encoded entry cannot be written through memory storage");
        assert_eq!(error.to_string(), "a memory spool cannot use a disk entry writer");
        assert!(matches!(&memory, Storage::Memory(bytes) if bytes.is_empty()));

        let guard = TempDir::new().expect("temporary directory");
        let file = NamedTempFile::new_in(guard.path()).expect("temporary spill");
        let mut disk = Storage::Disk(file, 0, 0);
        let mut writer = EntryWriter::new(&mut disk).expect("disk writer");
        writer.finish_entry().expect("an empty buffer is already finished");
        writer.write_all(b"buffered").expect("buffered");
        writer.flush().expect("disk writer flushes");

        let mut synthetic_memory_writer = EntryWriter {
            storage: &mut memory,
            start: 0,
            failure: None,
            buffer: [0; WRITE_BUFFER_SIZE],
            buffered: 0,
        };
        synthetic_memory_writer.flush().expect("the defensive memory flush is harmless");
        synthetic_memory_writer.remember(&Error::other("first"));
        synthetic_memory_writer.remember(&Error::other("second"));
        assert_eq!(synthetic_memory_writer.failure, Some((ErrorKind::Other, String::from("first"))));
        synthetic_memory_writer.rollback();
    }

    #[test]
    #[cfg_attr(coverage_nightly, coverage(off))]
    fn a_zero_length_file_write_is_reported_as_write_zero() {
        let error = write_all(b"not empty", |_bytes| Ok(0)).expect_err("zero writes cannot make progress");

        assert_eq!(error.kind(), ErrorKind::WriteZero);
        assert_eq!(error.to_string(), "failed to write report spill");
    }

    #[test]
    #[cfg_attr(coverage_nightly, coverage(off))]
    fn malformed_and_split_frames_report_exact_replay_behavior() {
        let mut output = Vec::new();
        let mut truncated_length = Cursor::new([4, 0, 0, 0, 0, 0, 0, 0, b'{']);
        let error = write_length_entry(&mut truncated_length, &mut output, 2, &mut false).expect_err("length frame is incomplete");
        assert_eq!(error.kind(), ErrorKind::UnexpectedEof);

        let mut missing_separator = Cursor::new(b"{}".as_slice());
        let error = write_delimited_entry(&mut missing_separator, &mut output, 2, &mut false).expect_err("delimiter is absent");
        assert_eq!(error.kind(), ErrorKind::UnexpectedEof);

        output.clear();
        let mut split = BufReader::with_capacity(2, Cursor::new([b'{', b'}', ENTRY_SEPARATOR]));
        write_delimited_entry(&mut split, &mut output, 2, &mut false).expect("split delimiter frame");
        assert_eq!(output, b"{}");
    }

    #[test]
    #[cfg_attr(coverage_nightly, coverage(off))]
    fn successful_sync_before_replay_preserves_the_array() {
        let mut spool = Spool::with_limit_and_sync(1);
        spool.push(&json!({"value": "large"})).expect("spilled");

        let mut out = Vec::new();
        spool.write_array(&mut out, 2).expect("synced and replayed");

        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&out).expect("JSON"),
            json!([{"value": "large"}])
        );
    }

    #[test]
    fn every_disk_operation_failure_is_exact_and_removes_the_spill() {
        for operation in [
            Operation::CreateDirectory,
            Operation::CreateTemp,
            Operation::Write,
            Operation::Flush,
            Operation::Sync,
            Operation::Seek,
            Operation::Read,
        ] {
            let guard = TempDir::new().expect("temporary directory");
            let directory = Utf8PathBuf::from_path_buf(guard.path().join("spool")).expect("UTF-8 path");

            with_failure(directory.clone(), operation, || {
                let mut spool = if operation == Operation::Sync {
                    Spool::with_limit_and_sync(1)
                } else {
                    Spool::with_limit(1)
                };
                let pushed = spool.push(&json!({"value": "large"}));
                let error = match operation {
                    Operation::CreateDirectory | Operation::CreateTemp | Operation::Write => pushed.expect_err("spilling fails"),
                    _ => {
                        pushed.expect("spilled");
                        spool.write_array(&mut Vec::new(), 2).expect_err("replay fails")
                    }
                };

                assert_eq!(error.kind(), ErrorKind::StorageFull);
                assert_eq!(error.to_string(), format!("injected {operation:?} failure"));
            });

            let entries = fs::read_dir(&directory)
                .map(|entries| entries.flatten().count())
                .unwrap_or_default();
            assert_eq!(entries, 0, "{operation:?} left a named spill file");
        }
    }

    #[test]
    #[cfg_attr(coverage_nightly, coverage(off))]
    fn a_failure_while_flushing_a_large_first_entry_rolls_back_the_frame() {
        let guard = TempDir::new().expect("temporary directory");
        let directory = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("UTF-8 path");

        with_failure(directory, Operation::Write, || {
            let mut spool = Spool::with_limit(1);
            let error = spool
                .push(&"x".repeat(WRITE_BUFFER_SIZE + 32))
                .expect_err("the encoded body flush fails");

            assert_eq!(error.kind(), ErrorKind::StorageFull);
            assert_eq!(spool.count, 0);
        });
    }

    struct ReadFails;

    #[cfg_attr(coverage_nightly, coverage(off))]
    impl std::io::Read for ReadFails {
        fn read(&mut self, _buffer: &mut [u8]) -> std::io::Result<usize> {
            Err(Error::new(ErrorKind::PermissionDenied, "replay denied"))
        }
    }

    struct PartiallyFails {
        prefix: String,
    }

    #[cfg_attr(coverage_nightly, coverage(off))]
    impl Serialize for PartiallyFails {
        fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            let mut object = serializer.serialize_struct("PartiallyFails", 2)?;
            object.serialize_field("prefix", &self.prefix)?;
            Err(S::Error::custom("injected serialization failure"))
        }
    }

    fn temporary_directory(guard: &TempDir) -> Utf8PathBuf {
        Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("the temporary directory path is UTF-8")
    }

    fn replayed(spool: &mut Spool) -> Vec<Vec<u8>> {
        let mut entries = Vec::new();
        spool
            .read_all(|entry| {
                entries.push(entry.to_vec());
                Ok(())
            })
            .expect("the spool replays");
        entries
    }

    #[test]
    fn an_empty_disk_spool_is_not_replayed() {
        let guard = TempDir::new().expect("temporary directory");
        let directory = temporary_directory(&guard);
        let mut spool = Spool::with_limit(1);
        let error = with_failure(directory.clone(), Operation::Write, || {
            spool.push(&json!({"value": 1})).expect_err("the first frame cannot be written")
        });
        assert_eq!(error.kind(), ErrorKind::StorageFull);
        assert!(spool.is_disk());
        assert_eq!(spool.count, 0);

        with_failure(directory, Operation::Flush, || {
            spool.read_all(|_entry| Err(Error::other("an empty spool has no entries")))
        })
        .expect("an empty spool touches no spill file");
    }

    #[test]
    fn ordinary_read_all_does_not_sync_and_large_frames_replay_exactly() {
        let guard = TempDir::new().expect("temporary directory");
        with_failure(temporary_directory(&guard), Operation::Sync, || {
            let large = "x".repeat(WRITE_BUFFER_SIZE + 32);
            let mut spool = Spool::with_limit(1);
            spool.push(&large).expect("length-framed spill");
            spool.push(&large).expect("delimited spill");

            let encoded = serde_json::to_vec_pretty(&large).expect("a string serializes");
            assert_eq!(replayed(&mut spool), [encoded.clone(), encoded]);
        });
    }

    #[test]
    fn pretty_writing_reports_serialization_failures() {
        let error = write_pretty(
            &mut Vec::new(),
            &PartiallyFails {
                prefix: String::from("short"),
            },
            2,
        )
        .expect_err("serialization fails");
        assert_eq!(error.kind(), ErrorKind::Other);
        assert_eq!(error.to_string(), "injected serialization failure");
    }

    #[test]
    fn failed_disk_entries_leave_no_bytes_behind_for_later_entries() {
        let guard = TempDir::new().expect("temporary directory");
        with_failure(temporary_directory(&guard), Operation::Sync, || {
            let mut spool = Spool::with_limit(1);
            spool.push(&json!({"kept": true})).expect("spilled");
            for prefix in ["x".repeat(WRITE_BUFFER_SIZE + 32), String::from("short")] {
                let error = spool.push(&PartiallyFails { prefix }).expect_err("serialization fails");
                assert_eq!(error.to_string(), "injected serialization failure");
            }
            spool.push(&json!({"next": 1})).expect("spilled after the failures");

            let mut out = Vec::new();
            spool.write_array(&mut out, 2).expect("the surviving frames replay");
            assert_eq!(
                String::from_utf8(out).expect("UTF-8"),
                "[\n  {\n    \"kept\": true\n  },\n  {\n    \"next\": 1\n  }\n]"
            );
        });
    }

    #[test]
    fn an_explicit_flush_reports_a_failed_buffered_write() {
        let guard = TempDir::new().expect("temporary directory");
        let file = NamedTempFile::new_in(guard.path()).expect("temporary spill");
        let mut disk = Storage::Disk(file, 0, 0);
        let mut writer = EntryWriter::new(&mut disk).expect("disk writer");
        writer.write_all(b"buffered").expect("buffered");

        let error = with_failure(temporary_directory(&guard), Operation::Write, || {
            writer.flush().expect_err("the buffered write fails")
        });
        assert_eq!(error.kind(), ErrorKind::StorageFull);
        assert_eq!(error.to_string(), "injected Write failure");
    }

    #[test]
    fn delimited_replay_reports_read_failures_and_incomplete_entries_exactly() {
        let error =
            write_delimited_entry(&mut BufReader::new(ReadFails), &mut Vec::new(), 2, &mut false).expect_err("the spill cannot be read");
        assert_eq!(error.kind(), ErrorKind::PermissionDenied);

        let error = write_delimited_entry(&mut Cursor::new(b"{}".as_slice()), &mut Vec::new(), 2, &mut false)
            .expect_err("the separator is missing");
        assert_eq!(error.to_string(), "report spool entry is incomplete");
    }

    #[test]
    fn delimited_entries_are_read_back_exactly_or_rejected() {
        let mut entry = Vec::new();
        read_delimited_entry(&mut Cursor::new([ENTRY_SEPARATOR]), &mut entry).expect("an empty entry");
        assert_eq!(entry, Vec::<u8>::new());

        for (input, mut entry) in [(b"".as_slice(), vec![ENTRY_SEPARATOR]), (b"{}".as_slice(), Vec::new())] {
            let error = read_delimited_entry(&mut Cursor::new(input), &mut entry).expect_err("the entry is incomplete");
            assert_eq!(error.kind(), ErrorKind::UnexpectedEof);
            assert_eq!(error.to_string(), "report spool entry is incomplete");
        }

        let error = read_delimited_entry(&mut BufReader::new(ReadFails), &mut Vec::new()).expect_err("the spill cannot be read");
        assert_eq!(error.kind(), ErrorKind::PermissionDenied);

        let error = read_entries(&mut Cursor::new(b"{}".as_slice()), 1, 0, &mut |_entry| Ok(())).expect_err("the entry is incomplete");
        assert_eq!(error.to_string(), "report spool entry is incomplete");

        let error = read_entries(&mut Cursor::new(b"{}\x1e".as_slice()), 1, 0, &mut |_entry| {
            Err(Error::other("visit failed"))
        })
        .expect_err("the visitor fails");
        assert_eq!(error.to_string(), "visit failed");
    }

    #[test]
    fn a_failed_spill_of_buffered_entries_is_reported() {
        let guard = TempDir::new().expect("temporary directory");
        let mut spool = Spool::with_limit(48);
        spool.push(&json!({"value": 1})).expect("first entry stays in memory");
        let error = with_failure(temporary_directory(&guard), Operation::Write, || {
            spool
                .push(&json!({"value": "a value long enough to spill"}))
                .expect_err("the buffered entries cannot be spilled")
        });
        assert_eq!(error.kind(), ErrorKind::StorageFull);
        assert_eq!(error.to_string(), "injected Write failure");
    }

    #[test]
    fn the_spool_directory_lives_under_the_user_cache_directory() {
        assert_eq!(
            spool_directory_from(Some(PathBuf::from("cache"))).expect("a cache directory is available"),
            Utf8PathBuf::from("cache").join("spellotron").join("report-spool")
        );
        let error = spool_directory_from(None).expect_err("cache directory is unavailable");
        assert_eq!(error.to_string(), "no user cache directory is available for report spooling");
    }

    #[test]
    fn an_injected_failure_fires_only_once() {
        let guard = TempDir::new().expect("temporary directory");
        with_failure(temporary_directory(&guard), Operation::Seek, || {
            let error = fail_test_operation(Operation::Seek).expect_err("the injected failure fires");
            assert_eq!(error.to_string(), "injected Seek failure");
            fail_test_operation(Operation::Seek).expect("the injected failure is consumed");
        });
    }
}
