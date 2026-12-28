//! Parse the captured records directly. Only provider lookbacks (such as a
//! header or a preceding clock) can read the file, with oversized records
//! replaced by the same stand-ins the host received.

use std::io::Read;

use anyhow::Result;

use crate::pipeline::source::{SourceBytes, SourceIdentity};
use crate::raw_records::{RawRecord, RawRecordBatch, SkippedRecord, SkippedRecordReader};

pub(super) struct BatchSource<'a> {
    pub file: &'a dyn SourceBytes,
    pub batch: &'a RawRecordBatch,
    /// Earlier stand-ins ordered by offset.
    pub skipped: Vec<SkippedRecord>,
}

struct Records<'a> {
    records: &'a [RawRecord],
    position: u64,
    end: u64,
}

impl Read for Records<'_> {
    fn read(&mut self, mut buf: &mut [u8]) -> std::io::Result<usize> {
        let start = self.position;
        while self.position < self.end && !buf.is_empty() {
            let Some(record) = self.records.first().filter(|r| {
                (r.range_start..r.range_end).contains(&self.position)
                    && r.range_end - r.range_start == r.bytes.len() as u64
            }) else {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "noncontiguous captured records",
                ));
            };
            let from = (self.position - record.range_start) as usize;
            let to = (self.end.min(record.range_end) - record.range_start) as usize;
            let n = (&record.bytes[from..to]).read(buf)?;
            self.position += n as u64;
            buf = &mut buf[n..];
            if self.position == record.range_end {
                self.records = &self.records[1..];
            }
        }
        Ok((self.position - start) as usize)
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

impl SourceBytes for BatchSource<'_> {
    fn identity(&self) -> &SourceIdentity {
        self.file.identity()
    }

    fn len(&self) -> Result<u64> {
        // Replay sees only the accepted prefix. Never use a future record
        // to infer the identity or context of an earlier range.
        Ok(self.batch.range_end)
    }

    fn reader(&self, start: u64, end: u64) -> Result<Box<dyn Read + '_>> {
        let stop = end.min(self.batch.range_end);
        let records = Records {
            records: &self.batch.records
                [self.batch.records.partition_point(|r| r.range_end <= start)..],
            position: start.max(self.batch.range_start),
            end: stop,
        };
        if start >= self.batch.range_start {
            return Ok(Box::new(records));
        }
        let end = stop.min(self.batch.range_start);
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
                parts.push_back(self.file.reader(position, record.start)?);
                position = record.start;
            }
            let stop = record.end.min(end);
            parts.push_back(Box::new(SkippedRecordReader::new(*record, position, stop)));
            position = stop;
        }
        if position < end {
            parts.push_back(self.file.reader(position, end)?);
        }
        Ok(Box::new(Chained { parts }.chain(records)))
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
        let batch = crate::raw_records::read_next_raw_batch(
            &path,
            crate::raw_records::RawSourceFraming::LfDelimited,
            skipped.end,
        )
        .unwrap()
        .unwrap();
        let source = BatchSource {
            file: &file,
            batch: &batch,
            skipped: vec![skipped],
        };
        let all = source.read_range(0, u64::MAX).unwrap();
        assert_eq!(all.len(), body.len());
        assert!(all.starts_with(b"a\n{\"type\":\"longhouse_skipped_record\""));
        assert!(all.ends_with(b" \nb\n"));
        assert!(!all.contains(&b'x'));
        // A window that starts and ends inside the stand-in.
        assert_eq!(source.read_range(10, 20).unwrap(), skipped.bytes(10, 20));
    }

    #[test]
    fn captured_records_survive_rewrite_and_cross_record_reads() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.jsonl");
        std::fs::write(&path, b"head\nfirst\nsecond\n").unwrap();
        let batch = crate::raw_records::read_next_raw_batch(
            &path,
            crate::raw_records::RawSourceFraming::LfDelimited,
            5,
        )
        .unwrap()
        .unwrap();
        let file = FileSource::new(&path);
        let source = BatchSource {
            file: &file,
            batch: &batch,
            skipped: vec![],
        };
        std::fs::write(&path, b"head\nother\nvalues\nlate\n").unwrap();
        assert_eq!(
            source.read_range(2, u64::MAX).unwrap(),
            b"ad\nfirst\nsecond\n"
        );
        assert_eq!(source.read_range(7, 14).unwrap(), b"rst\nsec");
        assert_eq!(source.read_range(12, 14).unwrap(), b"ec");
        assert!(source.read_range(50, 60).unwrap().is_empty());
    }
}
