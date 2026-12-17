//! Where Longhouse inputs stand among a session's transcript rows.
//!
//! An input stands right after the newest transcript row the server had
//! committed when it accepted it: the greatest `last_order_key` among the
//! generation's render objects committed at or before that server time. A
//! steer (`next_step`) stands after the newest row as of the first commit
//! after it, the step it arrived during. Both clocks are the server's own (a
//! render object's `created_at` is its commit's time), so no machine or
//! provider clock decides where an input sits.
//!
//! The anchor is one key for the whole session, the same on every page a
//! client reads, so exactly one page holds the input. Rows can commit out of
//! transcript order (a subagent's file or a resumed import ships rows older
//! than ones already shown), so the newest row as of a commit is a running
//! maximum over the commit log, not the row that commit wrote. [`AnchorIndex`]
//! keeps that maximum for each commit of a generation and extends it as
//! commits land, so a read costs a binary search per input, not a walk.

use std::collections::HashMap;

use longhouse_catalog_core::time::parse_sqlite_utc;
use longhouse_catalog_core::transcript::ANCHOR_AFTER_ALL;
use rusqlite::{params, OptionalExtension};
use serde_json::{json, Value};

use crate::store::{CatalogReadStore, StoreError};

/// One anchored input's place request (`input_anchor_requests` in
/// catalog-core): its server time, and whether it is a steer that stands
/// after the step running at that time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InputAnchorRequest {
    pub at: String,
    pub next_step: bool,
}

type KeyTuple = (i64, String, String, String, String, i64, i64);

const KEY_COLS: &str = "last_order_time_us, last_machine_id, last_provider, \
     last_opaque_source_id, last_source_epoch, last_source_position, last_event_subordinal";

/// Commits the cache holds across generations before it drops the least
/// recently read (16 bytes each; the longest session on the dogfood host has
/// about 23,500).
const MAX_CACHED_COMMITS: usize = 1_000_000;

/// One render generation's commits that hold rows, in commit order.
#[derive(Debug, Default)]
struct AnchorIndex {
    /// The highest commit walked.
    through_seq: i64,
    /// The newest row so far, and the commit that holds it.
    newest: Option<(KeyTuple, i64)>,
    /// Each commit: its server time (microseconds, never decreasing) and the
    /// commit that holds the newest row as of it.
    commits: Vec<(i64, i64)>,
    /// When it was last read, for eviction.
    used: u64,
}

fn key_from_row(row: &rusqlite::Row<'_>, at: usize) -> rusqlite::Result<KeyTuple> {
    Ok((
        row.get(at)?,
        row.get(at + 1)?,
        row.get(at + 2)?,
        row.get(at + 3)?,
        row.get(at + 4)?,
        row.get(at + 5)?,
        row.get(at + 6)?,
    ))
}

fn key_json(key: &KeyTuple) -> Value {
    json!([key.0, key.1, key.2, key.3, key.4, key.5, key.6])
}

fn micros(at: &str) -> Option<i64> {
    parse_sqlite_utc(at).map(|t| t.timestamp_micros())
}

impl AnchorIndex {
    /// Walk the commits after `through_seq`. Retired rows count: they were on
    /// screen when they were committed, and counting them keeps the log
    /// append-only.
    fn extend(
        &mut self,
        conn: &rusqlite::Connection,
        generation_id: &str,
    ) -> Result<(), StoreError> {
        let mut stmt = conn.prepare_cached(&format!(
            "SELECT commit_seq, created_at, {KEY_COLS} FROM render_objects \
             WHERE generation_id = ?1 AND commit_seq > ?2 AND event_count > 0 \
               AND last_order_time_us IS NOT NULL \
             ORDER BY commit_seq"
        ))?;
        let mut rows = stmt.query(params![generation_id, self.through_seq])?;
        while let Some(row) = rows.next()? {
            let seq: i64 = row.get(0)?;
            let at: String = row.get(1)?;
            let key = key_from_row(row, 2)?;
            if self.newest.as_ref().is_none_or(|(newest, _)| key > *newest) {
                self.newest = Some((key, seq));
            }
            let newest_seq = self.newest.as_ref().map_or(seq, |(_, s)| *s);
            match self.commits.last_mut() {
                // Another row of the same commit.
                Some(last) if seq == self.through_seq => last.1 = newest_seq,
                last => {
                    // A repair can move a row to a later commit with its old
                    // time; keep times in commit order for the search.
                    let floor = last.map_or(i64::MIN, |l| l.0);
                    let at = micros(&at).unwrap_or(floor).max(floor);
                    self.commits.push((at, newest_seq));
                }
            }
            self.through_seq = seq;
        }
        Ok(())
    }

    /// The newest row in commit `seq`, which is the newest as of it whenever
    /// the index points there. `None` once a repair or reclaim moved it.
    fn key_at(
        &self,
        conn: &rusqlite::Connection,
        generation_id: &str,
        seq: i64,
    ) -> Result<Option<KeyTuple>, StoreError> {
        if let Some((key, newest_seq)) = &self.newest {
            if *newest_seq == seq {
                return Ok(Some(key.clone()));
            }
        }
        let desc = KEY_COLS.replace(',', " DESC,") + " DESC";
        Ok(conn
            .prepare_cached(&format!(
                "SELECT {KEY_COLS} FROM render_objects \
                 WHERE generation_id = ?1 AND commit_seq = ?2 AND event_count > 0 \
                   AND last_order_time_us IS NOT NULL \
                 ORDER BY {desc} LIMIT 1"
            ))?
            .query_row(params![generation_id, seq], |row| key_from_row(row, 0))
            .optional()?)
    }

    /// Each request's anchor: a key, `null` (nothing committed by then) or
    /// `"after"` (a steer with no commit after it yet). `None` when a commit
    /// the index points at no longer holds a row.
    fn resolve(
        &self,
        conn: &rusqlite::Connection,
        generation_id: &str,
        requests: &[InputAnchorRequest],
    ) -> Result<Option<Vec<Value>>, StoreError> {
        let mut keys: HashMap<i64, Value> = HashMap::new();
        let mut out = Vec::with_capacity(requests.len());
        for req in requests {
            let at = micros(&req.at).unwrap_or(i64::MIN);
            // Commits at or before the input's time.
            let done = self.commits.partition_point(|&(t, _)| t <= at);
            let seq = if req.next_step {
                // The step running then ended at the next commit.
                match self.commits.get(done) {
                    Some(&(_, seq)) => seq,
                    None => {
                        out.push(json!(ANCHOR_AFTER_ALL));
                        continue;
                    }
                }
            } else {
                match done {
                    0 => {
                        out.push(Value::Null);
                        continue;
                    }
                    n => self.commits[n - 1].1,
                }
            };
            if let Some(key) = keys.get(&seq) {
                out.push(key.clone());
                continue;
            }
            let Some(key) = self.key_at(conn, generation_id, seq)? else {
                return Ok(None);
            };
            let key = key_json(&key);
            keys.insert(seq, key.clone());
            out.push(key);
        }
        Ok(Some(out))
    }
}

/// [`AnchorIndex`] per render generation, least recently read dropped first.
#[derive(Debug, Default)]
pub(crate) struct InputAnchorCache {
    by_generation: HashMap<String, AnchorIndex>,
    commits: usize,
    tick: u64,
}

impl InputAnchorCache {
    fn anchors(
        &mut self,
        conn: &rusqlite::Connection,
        generation_id: &str,
        requests: &[InputAnchorRequest],
    ) -> Result<Vec<Value>, StoreError> {
        self.tick += 1;
        // Out of the map while it changes: a failed read leaves no half-walked
        // commit behind.
        let mut index = self.by_generation.remove(generation_id).unwrap_or_default();
        self.commits -= index.commits.len();
        index.extend(conn, generation_id)?;
        let anchors = match index.resolve(conn, generation_id, requests)? {
            Some(anchors) => anchors,
            None => {
                index = AnchorIndex::default();
                index.extend(conn, generation_id)?;
                index
                    .resolve(conn, generation_id, requests)?
                    .unwrap_or_else(|| vec![Value::Null; requests.len()])
            }
        };
        index.used = self.tick;
        self.commits += index.commits.len();
        self.by_generation.insert(generation_id.to_string(), index);
        while self.commits > MAX_CACHED_COMMITS && self.by_generation.len() > 1 {
            let Some(oldest) = self
                .by_generation
                .iter()
                .min_by_key(|(_, index)| index.used)
                .map(|(generation, _)| generation.clone())
            else {
                break;
            };
            if let Some(index) = self.by_generation.remove(&oldest) {
                self.commits -= index.commits.len();
            }
        }
        Ok(anchors)
    }
}

impl CatalogReadStore {
    /// Where each anchored input stands in render generation `generation_id`,
    /// in request order (see the module docs).
    pub(crate) fn input_anchor_keys(
        &self,
        conn: &rusqlite::Connection,
        generation_id: &str,
        requests: &[InputAnchorRequest],
    ) -> Result<Vec<Value>, StoreError> {
        if requests.is_empty() {
            return Ok(Vec::new());
        }
        self.input_anchors
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .anchors(conn, generation_id, requests)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn conn() -> rusqlite::Connection {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE render_objects ( \
                generation_id TEXT, commit_seq INTEGER, created_at TEXT, event_count INTEGER, \
                last_order_time_us INTEGER, last_machine_id TEXT, last_provider TEXT, \
                last_opaque_source_id TEXT, last_source_epoch TEXT, last_source_position INTEGER, \
                last_event_subordinal INTEGER)",
        )
        .unwrap();
        conn
    }

    /// Commit a row at transcript position `position` as commit `seq`, at
    /// server second `second`.
    fn commit(conn: &rusqlite::Connection, seq: i64, second: u32, position: i64) {
        conn.execute(
            "INSERT INTO render_objects VALUES ('g', ?1, ?2, 1, ?3, 'm', 'claude', 'src', 'e', ?3, 0)",
            params![seq, format!("2026-12-16 21:00:{second:02}.000000"), position],
        )
        .unwrap();
    }

    fn at(second: u32) -> InputAnchorRequest {
        InputAnchorRequest {
            at: format!("2026-12-16 21:00:{second:02}.000000"),
            next_step: false,
        }
    }

    fn steer(second: u32) -> InputAnchorRequest {
        InputAnchorRequest {
            next_step: true,
            ..at(second)
        }
    }

    fn position(anchor: &Value) -> Option<i64> {
        anchor.get(5).and_then(Value::as_i64)
    }

    #[test]
    fn an_input_stands_after_the_newest_row_even_when_rows_commit_out_of_order() {
        let conn = conn();
        // Transcript positions 30, 10, 20 commit in that order; a send comes
        // between the second and third commits.
        commit(&conn, 1, 1, 30);
        commit(&conn, 2, 2, 10);
        commit(&conn, 3, 4, 20);
        let mut cache = InputAnchorCache::default();
        let anchors = cache.anchors(&conn, "g", &[at(3), at(0), steer(3), steer(5)]).unwrap();
        assert_eq!(position(&anchors[0]), Some(30));
        assert_eq!(anchors[1], Value::Null);
        assert_eq!(position(&anchors[2]), Some(30));
        assert_eq!(anchors[3], json!(ANCHOR_AFTER_ALL));
    }

    #[test]
    fn the_index_follows_new_commits_and_rebuilds_when_a_row_is_gone() {
        let conn = conn();
        commit(&conn, 1, 1, 10);
        let mut cache = InputAnchorCache::default();
        assert_eq!(position(&cache.anchors(&conn, "g", &[at(9)]).unwrap()[0]), Some(10));
        commit(&conn, 2, 2, 20);
        commit(&conn, 3, 3, 15);
        commit(&conn, 4, 4, 30);
        let anchors = cache.anchors(&conn, "g", &[at(9), at(3), at(1)]).unwrap();
        assert_eq!(
            anchors.iter().map(position).collect::<Vec<_>>(),
            [Some(30), Some(20), Some(10)]
        );
        assert_eq!(cache.commits, 4);
        // Reclaim deletes the row the index points at for 3s.
        conn.execute("DELETE FROM render_objects WHERE commit_seq = 2", []).unwrap();
        let anchors = cache.anchors(&conn, "g", &[at(3)]).unwrap();
        assert_eq!(position(&anchors[0]), Some(15));
        assert_eq!(cache.commits, 3);
    }

    #[test]
    fn rows_of_one_commit_share_its_newest() {
        let conn = conn();
        commit(&conn, 1, 1, 10);
        commit(&conn, 1, 1, 40);
        commit(&conn, 1, 1, 30);
        let mut cache = InputAnchorCache::default();
        assert_eq!(position(&cache.anchors(&conn, "g", &[at(1)]).unwrap()[0]), Some(40));
        assert_eq!(cache.commits, 1);
    }
}
