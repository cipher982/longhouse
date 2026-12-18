//! Pure FTS5 structure blob decoder (`events_fts_data` row `id = 10`) and merge policy.

use thiserror::Error;

#[derive(Debug, Error)]
pub enum FtsStructureError {
    #[error("truncated FTS5 structure blob")]
    Truncated,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FtsStructure {
    pub segments: u64,
    pub merging: bool,
    pub leaf_pages: u64,
    pub largest_segment_pages: u64,
}

fn read_varint(block: &[u8], at: &mut usize) -> Result<u64, FtsStructureError> {
    let mut value: u64 = 0;
    for index in 0..9 {
        let byte = *block.get(*at).ok_or(FtsStructureError::Truncated)?;
        *at += 1;
        if index == 8 {
            return Ok((value << 8) | (byte as u64));
        }
        value = (value << 7) | ((byte & 0x7F) as u64);
        if byte < 0x80 {
            break;
        }
    }
    Ok(value)
}

/// Decode SQLite's `fts5StructureDecode` layout from `events_fts_data` row `id = 10`.
pub fn decode_fts_structure(block: &[u8]) -> Result<FtsStructure, FtsStructureError> {
    if block.len() < 8 {
        return Err(FtsStructureError::Truncated);
    }
    let v2 = &block[4..8] == b"\xff\x00\x00\x01";
    let mut at = if v2 { 8 } else { 4 };
    let levels = read_varint(block, &mut at)?;
    let segments = read_varint(block, &mut at)?;
    let _write_counter = read_varint(block, &mut at)?;
    let mut merging = false;
    let mut leaf_pages = 0u64;
    let mut largest = 0u64;
    let field_count = if v2 { 8 } else { 3 };
    for _ in 0..levels {
        let level_merge = read_varint(block, &mut at)?;
        let level_segments = read_varint(block, &mut at)?;
        if level_merge > 0 {
            merging = true;
        }
        for _ in 0..level_segments {
            let mut fields = [0u64; 8];
            for slot in fields.iter_mut().take(field_count) {
                *slot = read_varint(block, &mut at)?;
            }
            let pages = if fields[2] >= fields[1] {
                fields[2] - fields[1] + 1
            } else {
                0
            };
            leaf_pages = leaf_pages.saturating_add(pages);
            largest = largest.max(pages);
        }
    }
    Ok(FtsStructure {
        segments,
        merging,
        leaf_pages,
        largest_segment_pages: largest,
    })
}

/// Whether a background FTS5 full merge should be started.
///
/// Merged into one segment, the recall eval's cold lexical search read 25.7 MB
/// to 16.1 MB at p50 and took 0.89 s to 0.46 s, so a fragmented index is worth
/// merging. But a merge rewrites the whole index: when it started whenever
/// segments passed a count, a 3.5 GB segment was rewritten to fold in about
/// 1 MB of small ones, at every start. Hence a full merge only when the
/// trailing segments hold a quarter of the largest. `automerge` and
/// `crisismerge` stay at their defaults: they decide when small segments
/// merge, not how many large ones a walk reads. An already-open merge must be
/// resumed, never restarted: restarting threw the finished part back in as
/// input and let small segments pile up from 9 to 45.
pub fn fts_full_merge_due(s: &FtsStructure) -> bool {
    if s.merging || s.segments <= 1 {
        return false;
    }
    let trailing = s.leaf_pages.saturating_sub(s.largest_segment_pages);
    trailing * 4 >= s.largest_segment_pages
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_merge_policy_thresholds() {
        let one = FtsStructure {
            segments: 1,
            merging: false,
            leaf_pages: 100,
            largest_segment_pages: 100,
        };
        assert!(!fts_full_merge_due(&one));

        let small_tail = FtsStructure {
            segments: 3,
            merging: false,
            leaf_pages: 120,
            largest_segment_pages: 100,
        };
        assert!(!fts_full_merge_due(&small_tail));

        let due = FtsStructure {
            segments: 3,
            merging: false,
            leaf_pages: 125,
            largest_segment_pages: 100,
        };
        assert!(fts_full_merge_due(&due));

        let already_merging = FtsStructure {
            merging: true,
            ..due
        };
        assert!(!fts_full_merge_due(&already_merging));
    }
}
