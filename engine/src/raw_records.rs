//! Byte-exact, file-backed framing for storage-v2 raw source records.
//!
//! This path never consumes parsed or redacted `source_lines`. Each call reads
//! at most one bounded batch, so source size cannot become process memory.

use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

pub(crate) const MAX_RAW_BATCH_BYTES: usize = 4 * 1024 * 1024;
pub(crate) const MAX_RAW_RECORD_BYTES: usize = 32 * 1024 * 1024;
pub(crate) const MAX_RAW_BATCH_RECORDS: usize = 10_000;

/// The `type` of the record that stands in for a source record too large to
/// ship. The parser renders it as a visible notice on both the Machine Agent
/// and the Runtime Host; a host that predates it ignores an unknown type.
pub(crate) const SKIPPED_RECORD_TYPE: &str = "longhouse_skipped_record";

/// Length of each line a skipped record is replaced with. Fixed, so a read
/// that resumes inside a skipped record finds the same line boundaries the
/// earlier read shipped.
pub(crate) const SKIPPED_FILL_LINE_BYTES: u64 = 1024 * 1024;

/// What a read does with an LF-delimited record over the per-record limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OversizedRecords {
    /// Fail with [`RawRecordError::RecordTooLarge`].
    Refuse,
    /// Ship a same-length stand-in instead (see [`SkippedRecord`]).
    Substitute,
}

/// One LF-delimited source record, `[start, end)`, too large to ship.
///
/// The host requires byte-offset records to cover their range exactly, and
/// refuses a gap, so the record cannot simply be left out: every later turn
/// would wait behind it forever. It is shipped as the same number of bytes in
/// lines of [`SKIPPED_FILL_LINE_BYTES`]: a first line holding a
/// [`SKIPPED_RECORD_TYPE`] notice that says how many bytes were skipped, then
/// lines of spaces, each ending in LF. Whitespace lines parse to nothing, and
/// each stand-in line is a complete record, so one envelope never ends inside
/// a line. The stand-in depends only on `start` and `end`, so the Machine Agent
/// and the host parse the same bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SkippedRecord {
    pub start: u64,
    pub end: u64,
}

impl SkippedRecord {
    pub fn len(&self) -> u64 {
        self.end - self.start
    }

    fn notice(&self) -> String {
        format!(
            "{{\"type\":\"{SKIPPED_RECORD_TYPE}\",\"reason\":\"record_too_large\",\"skipped_bytes\":{}}}",
            self.len()
        )
    }

    /// The stand-in bytes for source positions `[from, from + out.len())`.
    pub fn fill(&self, from: u64, out: &mut [u8]) {
        debug_assert!(from >= self.start && from + out.len() as u64 <= self.end);
        out.fill(b' ');
        if out.is_empty() {
            return;
        }
        let to = from + out.len() as u64;
        let notice = self.notice();
        let first_line_end = (self.start + SKIPPED_FILL_LINE_BYTES).min(self.end);
        let notice_end = self.start + notice.len() as u64;
        if notice_end < first_line_end && from < notice_end {
            let begin = from.max(self.start);
            let finish = to.min(notice_end);
            out[(begin - from) as usize..(finish - from) as usize].copy_from_slice(
                &notice.as_bytes()[(begin - self.start) as usize..(finish - self.start) as usize],
            );
        }
        let mut line = (from - self.start) / SKIPPED_FILL_LINE_BYTES + 1;
        loop {
            let line_end = (self.start + line * SKIPPED_FILL_LINE_BYTES).min(self.end);
            let newline = line_end - 1;
            if newline >= to {
                break;
            }
            out[(newline - from) as usize] = b'\n';
            if line_end == self.end {
                break;
            }
            line += 1;
        }
    }

    pub fn bytes(&self, from: u64, to: u64) -> Vec<u8> {
        let mut out = vec![0u8; (to - from) as usize];
        self.fill(from, &mut out);
        out
    }

    /// Whether `position` is where a stand-in line starts.
    fn is_line_start(&self, position: u64) -> bool {
        position >= self.start
            && position < self.end
            && (position - self.start) % SKIPPED_FILL_LINE_BYTES == 0
    }

    /// Stand-in lines from `from` (a line start), up to `budget` bytes and at
    /// least one line.
    fn batch_from(&self, from: u64, budget: usize) -> RawRecordBatch {
        debug_assert!(self.is_line_start(from));
        let mut records = Vec::new();
        let mut total = 0u64;
        let mut position = from;
        while position < self.end && records.len() < MAX_RAW_BATCH_RECORDS {
            let line_end = (position + SKIPPED_FILL_LINE_BYTES).min(self.end);
            let line_len = line_end - position;
            if !records.is_empty() && total + line_len > budget as u64 {
                break;
            }
            records.push(RawRecord {
                range_start: position,
                range_end: line_end,
                bytes: self.bytes(position, line_end),
            });
            total += line_len;
            position = line_end;
        }
        let mut batch = finish_batch(records);
        batch.skipped = Some(*self);
        batch
    }
}

/// A reader over a skipped record's stand-in bytes, produced as they are read.
pub(crate) struct SkippedRecordReader {
    record: SkippedRecord,
    position: u64,
    end: u64,
}

impl SkippedRecordReader {
    pub fn new(record: SkippedRecord, from: u64, to: u64) -> Self {
        let from = from.clamp(record.start, record.end);
        Self {
            record,
            position: from,
            end: to.clamp(from, record.end),
        }
    }
}

impl Read for SkippedRecordReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let count = (self.end - self.position).min(buf.len() as u64) as usize;
        self.record.fill(self.position, &mut buf[..count]);
        self.position += count as u64;
        Ok(count)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RawSourceFraming {
    LfDelimited,
    WholeDocument,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RawRecord {
    pub range_start: u64,
    pub range_end: u64,
    pub bytes: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RawRecordBatch {
    pub range_start: u64,
    pub range_end: u64,
    pub records: Vec<RawRecord>,
    /// Set when this batch is the stand-in for a record too large to ship;
    /// every record in it is then stand-in bytes, not source bytes.
    pub skipped: Option<SkippedRecord>,
}

impl RawRecordBatch {
    #[cfg(test)]
    pub fn byte_len(&self) -> u64 {
        self.range_end - self.range_start
    }
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum RawRecordError {
    #[error("opening raw source {path}: {source}")]
    Open {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("reading raw source {path}: {source}")]
    Read {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("start offset {start} exceeds source length {length}")]
    StartPastEnd { start: u64, length: u64 },
    #[error("whole-document framing must start at byte zero")]
    WholeDocumentNonZeroStart,
    #[error("start offset {start} is not an LF-delimited record boundary")]
    UnalignedStart { start: u64 },
    #[error("raw record at byte {start} exceeds the {maximum}-byte maximum")]
    RecordTooLarge { start: u64, maximum: usize },
}

/// Read one bounded raw batch beginning at an exact record boundary.
///
/// Callers advance with the returned batch's `range_end` until this returns
/// `None`. The function reopens the file for each batch and never accumulates
/// prior or later batches in memory.
#[cfg(test)]
pub(crate) fn read_next_raw_batch(
    path: &Path,
    framing: RawSourceFraming,
    start_offset: u64,
) -> Result<Option<RawRecordBatch>, RawRecordError> {
    read_next_raw_batch_with_limits(
        path,
        framing,
        start_offset,
        MAX_RAW_BATCH_BYTES,
        MAX_RAW_RECORD_BYTES,
    )
}

#[cfg(test)]
pub(crate) fn read_next_raw_batch_bounded(
    path: &Path,
    framing: RawSourceFraming,
    start_offset: u64,
    maximum_bytes: usize,
) -> Result<Option<RawRecordBatch>, RawRecordError> {
    read_next_raw_batch_with_limits(path, framing, start_offset, maximum_bytes, maximum_bytes)
}

pub(crate) fn read_next_raw_batch_with_limits(
    path: &Path,
    framing: RawSourceFraming,
    start_offset: u64,
    maximum_batch_bytes: usize,
    maximum_record_bytes: usize,
) -> Result<Option<RawRecordBatch>, RawRecordError> {
    read_next_raw_batch_handling_oversized(
        path,
        framing,
        start_offset,
        maximum_batch_bytes,
        maximum_record_bytes,
        OversizedRecords::Refuse,
    )
}

/// [`read_next_raw_batch_with_limits`], choosing what an LF-delimited record
/// over `maximum_record_bytes` does. With [`OversizedRecords::Substitute`] it
/// comes back as a batch of stand-in lines (`skipped` is set), and a start
/// inside such a record is a stand-in line boundary a previous read returned.
/// A whole document over the limit is refused either way.
pub(crate) fn read_next_raw_batch_handling_oversized(
    path: &Path,
    framing: RawSourceFraming,
    start_offset: u64,
    maximum_batch_bytes: usize,
    maximum_record_bytes: usize,
    oversized: OversizedRecords,
) -> Result<Option<RawRecordBatch>, RawRecordError> {
    let maximum_batch_bytes = maximum_batch_bytes.clamp(1, MAX_RAW_BATCH_BYTES);
    let maximum_record_bytes =
        maximum_record_bytes.clamp(maximum_batch_bytes, MAX_RAW_RECORD_BYTES);
    let file = File::open(path).map_err(|source| RawRecordError::Open {
        path: path.to_path_buf(),
        source,
    })?;
    let length = file
        .metadata()
        .map_err(|source| RawRecordError::Read {
            path: path.to_path_buf(),
            source,
        })?
        .len();
    if start_offset > length {
        return Err(RawRecordError::StartPastEnd {
            start: start_offset,
            length,
        });
    }
    match framing {
        RawSourceFraming::LfDelimited => read_next_lf_batch(
            path,
            file,
            start_offset,
            length,
            maximum_batch_bytes,
            maximum_record_bytes,
            oversized,
        ),
        RawSourceFraming::WholeDocument => read_whole_document(
            path,
            file,
            start_offset,
            length,
            maximum_record_bytes,
            oversized,
        ),
    }
}

fn read_next_lf_batch(
    path: &Path,
    mut file: File,
    start_offset: u64,
    source_len: u64,
    maximum_batch_bytes: usize,
    maximum_record_bytes: usize,
    oversized: OversizedRecords,
) -> Result<Option<RawRecordBatch>, RawRecordError> {
    if start_offset == source_len {
        return Ok(None);
    }
    if let Err(error) = ensure_lf_boundary(path, &mut file, start_offset) {
        if oversized == OversizedRecords::Substitute
            && matches!(error, RawRecordError::UnalignedStart { .. })
        {
            if let Some(skipped) = enclosing_skipped_record(path, &mut file, start_offset)? {
                return Ok(Some(skipped.batch_from(start_offset, maximum_record_bytes)));
            }
        }
        return Err(error);
    }
    file.seek(SeekFrom::Start(start_offset))
        .map_err(|source| read_error(path, source))?;
    let mut reader = BufReader::new(file);
    let mut records = Vec::new();
    let mut batch_bytes = 0usize;
    let mut position = start_offset;

    while records.len() < MAX_RAW_BATCH_RECORDS {
        if !records.is_empty() && batch_bytes >= maximum_batch_bytes {
            break;
        }
        let remaining = if records.is_empty() {
            maximum_record_bytes
        } else {
            maximum_batch_bytes - batch_bytes
        };
        let mut bytes = Vec::new();
        let mut bounded = (&mut reader).take(remaining as u64);
        let read = bounded
            .read_until(b'\n', &mut bytes)
            .map_err(|source| read_error(path, source))?;
        if read == 0 {
            break;
        }
        let ended_at_lf = bytes.last() == Some(&b'\n');
        let ended_at_eof = position + read as u64 == source_len;
        if read == remaining && !ended_at_lf && !ended_at_eof {
            if records.is_empty() && oversized == OversizedRecords::Substitute {
                // Find where the record ends without holding it. One that has
                // no LF yet is still being written: wait for the rest.
                let Some(end) = find_line_end(&mut reader, position + read as u64)
                    .map_err(|source| read_error(path, source))?
                else {
                    return Ok(None);
                };
                let skipped = SkippedRecord {
                    start: position,
                    end,
                };
                return Ok(Some(skipped.batch_from(position, maximum_record_bytes)));
            }
            if records.is_empty() {
                return Err(RawRecordError::RecordTooLarge {
                    start: position,
                    maximum: maximum_record_bytes,
                });
            }
            break;
        }

        let range_start = position;
        position += read as u64;
        records.push(RawRecord {
            range_start,
            range_end: position,
            bytes,
        });
        batch_bytes += read;
        if batch_bytes >= maximum_batch_bytes {
            break;
        }
    }

    if records.is_empty() {
        return Ok(None);
    }
    Ok(Some(finish_batch(records)))
}

/// The position just past the next LF at or after `position`, or `None` if
/// the source ends first. Reads through the buffer without keeping it.
fn find_line_end(reader: &mut impl BufRead, mut position: u64) -> std::io::Result<Option<u64>> {
    loop {
        let buffer = reader.fill_buf()?;
        if buffer.is_empty() {
            return Ok(None);
        }
        if let Some(index) = buffer.iter().position(|byte| *byte == b'\n') {
            return Ok(Some(position + index as u64 + 1));
        }
        let consumed = buffer.len();
        reader.consume(consumed);
        position += consumed as u64;
    }
}

/// The skipped record that `start` lies inside, when `start` is one of its
/// stand-in line boundaries. Any other unaligned start is not one this reader
/// handed out, and the caller refuses it.
fn enclosing_skipped_record(
    path: &Path,
    file: &mut File,
    start: u64,
) -> Result<Option<SkippedRecord>, RawRecordError> {
    const CHUNK: u64 = 64 * 1024;
    let mut line_start = 0;
    let mut chunk_end = start;
    let mut chunk = Vec::new();
    while chunk_end > 0 {
        let chunk_start = chunk_end.saturating_sub(CHUNK);
        chunk.resize((chunk_end - chunk_start) as usize, 0);
        file.seek(SeekFrom::Start(chunk_start))
            .map_err(|source| read_error(path, source))?;
        file.read_exact(&mut chunk)
            .map_err(|source| read_error(path, source))?;
        if let Some(index) = chunk.iter().rposition(|byte| *byte == b'\n') {
            line_start = chunk_start + index as u64 + 1;
            break;
        }
        chunk_end = chunk_start;
    }
    if (start - line_start) % SKIPPED_FILL_LINE_BYTES != 0 {
        return Ok(None);
    }
    file.seek(SeekFrom::Start(start))
        .map_err(|source| read_error(path, source))?;
    let Some(end) = find_line_end(&mut BufReader::new(&mut *file), start)
        .map_err(|source| read_error(path, source))?
    else {
        return Ok(None);
    };
    Ok(Some(SkippedRecord {
        start: line_start,
        end,
    }))
}

fn ensure_lf_boundary(
    path: &Path,
    file: &mut File,
    start_offset: u64,
) -> Result<(), RawRecordError> {
    if start_offset == 0 {
        return Ok(());
    }
    file.seek(SeekFrom::Start(start_offset - 1))
        .map_err(|source| read_error(path, source))?;
    let mut preceding = [0u8; 1];
    file.read_exact(&mut preceding)
        .map_err(|source| read_error(path, source))?;
    if preceding[0] != b'\n' {
        return Err(RawRecordError::UnalignedStart {
            start: start_offset,
        });
    }
    Ok(())
}

fn read_whole_document(
    path: &Path,
    mut file: File,
    start_offset: u64,
    length: u64,
    maximum_record_bytes: usize,
    oversized: OversizedRecords,
) -> Result<Option<RawRecordBatch>, RawRecordError> {
    // A document over the limit is one record too large to ship. Its stand-in
    // (a notice value, then whitespace) is itself a valid JSON document, so it
    // ships across as many envelopes as the limit needs, resuming at a
    // stand-in line boundary like an LF-delimited record does.
    if oversized == OversizedRecords::Substitute && length > maximum_record_bytes as u64 {
        let skipped = SkippedRecord {
            start: 0,
            end: length,
        };
        if skipped.is_line_start(start_offset) {
            return Ok(Some(skipped.batch_from(start_offset, maximum_record_bytes)));
        }
    }
    if start_offset != 0 {
        return Err(RawRecordError::WholeDocumentNonZeroStart);
    }
    if length == 0 {
        return Ok(None);
    }
    if length > maximum_record_bytes as u64 {
        return Err(RawRecordError::RecordTooLarge {
            start: 0,
            maximum: maximum_record_bytes,
        });
    }
    let mut bytes = Vec::with_capacity(length as usize);
    file.read_to_end(&mut bytes)
        .map_err(|source| read_error(path, source))?;
    Ok(Some(RawRecordBatch {
        range_start: 0,
        range_end: length,
        records: vec![RawRecord {
            range_start: 0,
            range_end: length,
            bytes,
        }],
        skipped: None,
    }))
}

fn finish_batch(records: Vec<RawRecord>) -> RawRecordBatch {
    debug_assert!(!records.is_empty());
    RawRecordBatch {
        range_start: records.first().unwrap().range_start,
        range_end: records.last().unwrap().range_end,
        records,
        skipped: None,
    }
}

fn read_error(path: &Path, source: std::io::Error) -> RawRecordError {
    RawRecordError::Read {
        path: path.to_path_buf(),
        source,
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    fn collect_fixture(path: &Path, framing: RawSourceFraming) -> Vec<RawRecordBatch> {
        let mut batches = Vec::new();
        let mut offset = 0;
        while let Some(batch) = read_next_raw_batch(path, framing, offset).unwrap() {
            offset = batch.range_end;
            batches.push(batch);
            if framing == RawSourceFraming::WholeDocument {
                break;
            }
        }
        batches
    }

    #[test]
    fn lf_framing_preserves_crlf_lf_blank_and_unterminated_bytes() {
        let tmp = tempfile::NamedTempFile::new().unwrap();
        let bytes = b"one\r\ntwo\n\nlast\r";
        fs::write(tmp.path(), bytes).unwrap();
        let batches = collect_fixture(tmp.path(), RawSourceFraming::LfDelimited);
        let records: Vec<&[u8]> = batches
            .iter()
            .flat_map(|batch| batch.records.iter().map(|record| record.bytes.as_slice()))
            .collect();
        assert_eq!(
            records,
            vec![
                b"one\r\n".as_slice(),
                b"two\n".as_slice(),
                b"\n".as_slice(),
                b"last\r".as_slice(),
            ]
        );
        assert_eq!(batches[0].range_end, bytes.len() as u64);
    }

    #[test]
    fn large_source_is_consumed_one_batch_at_a_time() {
        let tmp = tempfile::NamedTempFile::new().unwrap();
        let mut bytes = vec![b'x', b'\n'].repeat(MAX_RAW_BATCH_RECORDS * 2);
        bytes.extend_from_slice(b"tail\n");
        fs::write(tmp.path(), &bytes).unwrap();

        let first = read_next_raw_batch(tmp.path(), RawSourceFraming::LfDelimited, 0)
            .unwrap()
            .unwrap();
        assert_eq!(first.records.len(), MAX_RAW_BATCH_RECORDS);
        assert_eq!(first.range_end, (MAX_RAW_BATCH_RECORDS * 2) as u64);

        let second =
            read_next_raw_batch(tmp.path(), RawSourceFraming::LfDelimited, first.range_end)
                .unwrap()
                .unwrap();
        assert_eq!(second.records.len(), MAX_RAW_BATCH_RECORDS);
        assert_eq!(second.range_start, first.range_end);

        let third =
            read_next_raw_batch(tmp.path(), RawSourceFraming::LfDelimited, second.range_end)
                .unwrap()
                .unwrap();
        assert_eq!(third.records.len(), 1);
        assert_eq!(third.records[0].bytes, b"tail\n");
        assert!(
            read_next_raw_batch(tmp.path(), RawSourceFraming::LfDelimited, third.range_end)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn byte_limit_starts_a_new_batch_without_splitting_a_record() {
        let tmp = tempfile::NamedTempFile::new().unwrap();
        let mut bytes = vec![b'a'; MAX_RAW_BATCH_BYTES - 1];
        bytes.push(b'\n');
        bytes.extend_from_slice(b"b\n");
        fs::write(tmp.path(), bytes).unwrap();
        let first = read_next_raw_batch(tmp.path(), RawSourceFraming::LfDelimited, 0)
            .unwrap()
            .unwrap();
        assert_eq!(first.byte_len(), MAX_RAW_BATCH_BYTES as u64);
        let second =
            read_next_raw_batch(tmp.path(), RawSourceFraming::LfDelimited, first.range_end)
                .unwrap()
                .unwrap();
        assert_eq!(second.records[0].bytes, b"b\n");
    }

    #[test]
    fn oversized_record_is_rejected_instead_of_split() {
        let tmp = tempfile::NamedTempFile::new().unwrap();
        fs::write(tmp.path(), vec![b'x'; 17]).unwrap();
        let error =
            read_next_raw_batch_with_limits(tmp.path(), RawSourceFraming::LfDelimited, 0, 8, 16)
                .unwrap_err();
        assert!(matches!(error, RawRecordError::RecordTooLarge { .. }));
    }

    #[test]
    fn one_oversized_record_uses_the_bounded_single_record_escape_hatch() {
        let tmp = tempfile::NamedTempFile::new().unwrap();
        let mut bytes = vec![b'x'; 12];
        bytes.push(b'\n');
        bytes.extend_from_slice(b"next\n");
        fs::write(tmp.path(), &bytes).unwrap();

        let first =
            read_next_raw_batch_with_limits(tmp.path(), RawSourceFraming::LfDelimited, 0, 8, 16)
                .unwrap()
                .unwrap();
        assert_eq!(first.records.len(), 1);
        assert_eq!(first.byte_len(), 13);

        let second = read_next_raw_batch_with_limits(
            tmp.path(),
            RawSourceFraming::LfDelimited,
            first.range_end,
            8,
            16,
        )
        .unwrap()
        .unwrap();
        assert_eq!(second.records[0].bytes, b"next\n");
    }

    #[test]
    fn an_oversized_record_is_substituted_line_by_line_and_resumes_mid_record() {
        let tmp = tempfile::NamedTempFile::new().unwrap();
        let length = 3 * SKIPPED_FILL_LINE_BYTES + 5;
        let mut bytes = b"a\n".to_vec();
        bytes.extend(std::iter::repeat(b'x').take(length as usize - 1));
        bytes.push(b'\n');
        bytes.extend_from_slice(b"b\n");
        fs::write(tmp.path(), &bytes).unwrap();
        let read = |offset| {
            read_next_raw_batch_handling_oversized(
                tmp.path(),
                RawSourceFraming::LfDelimited,
                offset,
                1024,
                2 * SKIPPED_FILL_LINE_BYTES as usize,
                OversizedRecords::Substitute,
            )
        };
        let first = read(0).unwrap().unwrap();
        assert_eq!(
            first.range_end, 2,
            "the oversized record starts its own batch"
        );
        let expected = SkippedRecord {
            start: 2,
            end: 2 + length,
        };

        let mut offset = first.range_end;
        let mut stand_in = Vec::new();
        while offset < expected.end {
            let batch = read(offset).unwrap().unwrap();
            assert_eq!(batch.skipped, Some(expected));
            assert!(batch.byte_len() <= 2 * SKIPPED_FILL_LINE_BYTES);
            for record in &batch.records {
                assert_eq!(record.bytes.last(), Some(&b'\n'));
                assert_eq!(
                    record.bytes.len() as u64,
                    record.range_end - record.range_start
                );
                stand_in.extend_from_slice(&record.bytes);
            }
            offset = batch.range_end;
        }
        assert_eq!(offset, expected.end);
        assert_eq!(stand_in, expected.bytes(expected.start, expected.end));
        assert!(stand_in.starts_with(
            format!("{{\"type\":\"{SKIPPED_RECORD_TYPE}\",\"reason\":\"record_too_large\",\"skipped_bytes\":{length}}}").as_bytes()
        ));
        assert!(!stand_in.contains(&b'x'));
        assert_eq!(stand_in.iter().filter(|byte| **byte == b'\n').count(), 4);

        let after = read(offset).unwrap().unwrap();
        assert_eq!(after.skipped, None);
        assert_eq!(after.records[0].bytes, b"b\n");

        // A start inside the record that is not a stand-in line boundary is
        // still refused, and so is any start with substitution off.
        assert!(matches!(
            read(expected.start + 7).unwrap_err(),
            RawRecordError::UnalignedStart { .. }
        ));
        assert!(matches!(
            read_next_raw_batch_with_limits(
                tmp.path(),
                RawSourceFraming::LfDelimited,
                expected.start + SKIPPED_FILL_LINE_BYTES,
                1024,
                2 * SKIPPED_FILL_LINE_BYTES as usize,
            )
            .unwrap_err(),
            RawRecordError::UnalignedStart { .. }
        ));
    }

    #[test]
    fn whole_document_is_one_exact_record() {
        let tmp = tempfile::NamedTempFile::new().unwrap();
        let bytes = b"{\r\n  \"message\": \"exact\\ntext\"\r\n}";
        fs::write(tmp.path(), bytes).unwrap();
        let batch = read_next_raw_batch(tmp.path(), RawSourceFraming::WholeDocument, 0)
            .unwrap()
            .unwrap();
        assert_eq!(batch.records.len(), 1);
        assert_eq!(batch.records[0].bytes, bytes);
    }

    #[test]
    fn framing_from_offset_preserves_absolute_ranges() {
        let tmp = tempfile::NamedTempFile::new().unwrap();
        fs::write(tmp.path(), b"old\nnew\r\n").unwrap();
        let batch = read_next_raw_batch(tmp.path(), RawSourceFraming::LfDelimited, 4)
            .unwrap()
            .unwrap();
        assert_eq!(batch.range_start, 4);
        assert_eq!(batch.range_end, 9);
        assert_eq!(batch.records[0].bytes, b"new\r\n");
    }

    #[test]
    fn framing_rejects_a_partial_record_start() {
        let tmp = tempfile::NamedTempFile::new().unwrap();
        fs::write(tmp.path(), b"first\nsecond\n").unwrap();
        let error = read_next_raw_batch(tmp.path(), RawSourceFraming::LfDelimited, 2).unwrap_err();
        assert!(matches!(error, RawRecordError::UnalignedStart { start: 2 }));
    }
}
