//! A file source read the way the host holds it: each skipped record's bytes
//! replaced by its stand-in (`raw_records::SkippedRecord`). The parse that
//! builds an envelope's render reads through this, so the Machine Agent and the
//! host parse the same bytes and the giant record is never read into memory.

use std::io::Read;

use anyhow::Result;

use crate::pipeline::source::{SourceBytes, SourceIdentity};
use crate::raw_records::{SkippedRecord, SkippedRecordReader};

pub(super) struct SkippedRecordSource<'a> {
    inner: &'a dyn SourceBytes,
    /// Sorted by start and not overlapping.
    skipped: Vec<SkippedRecord>,
}

impl<'a> SkippedRecordSource<'a> {
    pub(super) fn new(inner: &'a dyn SourceBytes, mut skipped: Vec<SkippedRecord>) -> Self {
        skipped.sort_by_key(|record| record.start);
        skipped.dedup();
        Self { inner, skipped }
    }
}

struct Chained<'a> {
    parts: std::collections::VecDeque<Box<dyn Read + 'a>>,
}

impl Read for Chained<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        while let Some(part) = self.parts.front_mut() {
            let count = part.read(buf)?;
            if count > 0 || buf.is_empty() {
                return Ok(count);
            }
            self.parts.pop_front();
        }
        Ok(0)
    }
}

impl SourceBytes for SkippedRecordSource<'_> {
    fn identity(&self) -> &SourceIdentity {
        self.inner.identity()
    }

    fn len(&self) -> Result<u64> {
        self.inner.len()
    }

    fn reader(&self, start: u64, end: u64) -> Result<Box<dyn Read + '_>> {
        let end = end.min(self.inner.len()?);
        let mut parts: std::collections::VecDeque<Box<dyn Read + '_>> = Default::default();
        let mut position = start;
        for record in &self.skipped {
            if position >= end {
                break;
            }
            if record.end <= position {
                continue;
            }
            if record.start >= end {
                break;
            }
            if position < record.start {
                parts.push_back(self.inner.reader(position, record.start)?);
                position = record.start;
            }
            let stop = record.end.min(end);
            parts.push_back(Box::new(SkippedRecordReader::new(*record, position, stop)));
            position = stop;
        }
        if position < end {
            parts.push_back(self.inner.reader(position, end)?);
        }
        Ok(Box::new(Chained { parts }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pipeline::source::FileSource;

    #[test]
    fn reads_stand_in_bytes_inside_a_skipped_record_and_file_bytes_elsewhere() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.jsonl");
        let big = format!("{}\n", "x".repeat(3000));
        let body = format!("a\n{big}b\n");
        std::fs::write(&path, &body).unwrap();
        let file = FileSource::new(&path);
        let skipped = SkippedRecord {
            start: 2,
            end: 2 + big.len() as u64,
        };
        let source = SkippedRecordSource::new(&file, vec![skipped]);
        let all = source.read_range(0, u64::MAX).unwrap();
        assert_eq!(all.len(), body.len());
        assert!(all.starts_with(b"a\n{\"type\":\"longhouse_skipped_record\""));
        assert!(all.ends_with(b" \nb\n"));
        assert!(!all.contains(&b'x'));
        // A window that starts and ends inside the stand-in.
        assert_eq!(source.read_range(10, 20).unwrap(), skipped.bytes(10, 20));
    }
}
