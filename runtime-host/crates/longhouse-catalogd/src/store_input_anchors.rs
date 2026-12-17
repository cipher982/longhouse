//! Where Longhouse inputs stand among a session's transcript rows.
//!
//! An input stands right after the newest transcript row the server had
//! committed when it accepted it: the greatest `last_order_key` among the
//! generation's render objects whose raw envelope was committed at or before
//! that server time. A steer (`next_step`) stands after the newest row as of
//! the first commit after it, the step it arrived during. Both clocks are the
//! server's own (`raw_objects.created_at`, the input's `created_at`), so no
//! machine or provider clock decides where an input sits. The raw commit is
//! the one that counts: a render rebuild writes its rows into a new
//! generation long after their bytes arrived.
//!
//! The anchor is one key for the whole session, the same on every page a
//! client reads, so exactly one page holds the input. Rows can commit out of
//! transcript order (a subagent's file or a resumed import ships rows older
//! than ones already shown), so the newest row as of a commit is a running
//! maximum over the commit log, not the row that commit wrote. [`AnchorIndex`]
//! keeps that maximum for each raw commit of a generation and extends it as
//! commits land, so a read costs a binary search per input, not a walk.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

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

const KEY_COLS: &str = "ro.last_order_time_us, ro.last_machine_id, ro.last_provider, \
     ro.last_opaque_source_id, ro.last_source_epoch, ro.last_source_position, \
     ro.last_event_subordinal";

/// A generation's rendered rows, by the raw commit that brought their bytes.
/// `CROSS JOIN` keeps SQLite on the `(session_id, commit_seq)` index with one
/// unique lookup per row; its own choice (render rows by key, then a sort)
/// took 1.8 s cold on the dogfood host's longest session, this about 0.2 s.
const RENDERED_BY_COMMIT: &str = "FROM raw_objects r CROSS JOIN render_objects ro \
       ON ro.generation_id = ?2 AND ro.source_envelope_id = r.envelope_id \
     WHERE r.session_id = ?1 AND ro.event_count > 0 AND ro.last_order_time_us IS NOT NULL";

/// Commits the cache holds across generations before it drops the least
/// recently read (16 bytes each; the longest session on the dogfood host has
/// about 23,500).
const MAX_CACHED_COMMITS: usize = 1_000_000;

/// One render generation's raw commits that hold rows, in commit order.
#[derive(Debug, Default)]
struct AnchorIndex {
    /// The highest raw commit walked.
    through_seq: i64,
    /// The highest `render_objects.commit_seq` of the generation when walked:
    /// a render row written later for a raw commit already walked (a deferred
    /// render, a repair) means walking again from the start.
    render_seq: i64,
    /// The newest row so far.
    newest: Option<KeyTuple>,
    /// Each raw commit: its server time (microseconds, never decreasing) and
    /// the raw commit that holds the newest row as of it.
    commits: Vec<(i64, i64)>,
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
    /// Walk the raw commits after `through_seq`. Retired rows count: they were
    /// on screen when they were committed, and counting them keeps the log
    /// append-only.
    fn extend(
        &mut self,
        conn: &rusqlite::Connection,
        session_id: &str,
        generation_id: &str,
    ) -> Result<(), StoreError> {
        let render_seq: i64 = conn
            .prepare_cached("SELECT MAX(commit_seq) FROM render_objects WHERE generation_id = ?1")?
            .query_row([generation_id], |row| row.get::<_, Option<i64>>(0))?
            .unwrap_or(0);
        if render_seq > self.render_seq && self.through_seq > 0 {
            let late: Option<i64> = conn
                .prepare_cached(
                    "SELECT MIN(r.commit_seq) FROM render_objects ro CROSS JOIN raw_objects r \
                       ON r.envelope_id = ro.source_envelope_id \
                     WHERE ro.generation_id = ?1 AND ro.commit_seq > ?2",
                )?
                .query_row(params![generation_id, self.render_seq], |row| row.get(0))?;
            if late.is_some_and(|seq| seq <= self.through_seq) {
                *self = AnchorIndex::default();
            }
        }
        // Stage the new commits and take them only once the read finished: a
        // read that fails part way leaves the index as it was. Rows stream
        // through; only their compact commit entries wait.
        let mut stmt = conn.prepare_cached(&format!(
            "SELECT r.commit_seq, r.created_at, {KEY_COLS} {RENDERED_BY_COMMIT} \
               AND r.commit_seq > ?3 \
             ORDER BY r.commit_seq"
        ))?;
        let mut rows = stmt.query(params![session_id, generation_id, self.through_seq])?;
        let mut newest = self.newest.clone();
        let mut through = self.through_seq;
        let mut added: Vec<(i64, i64)> = Vec::new();
        while let Some(row) = rows.next()? {
            let seq: i64 = row.get(0)?;
            let at: String = row.get(1)?;
            let key = key_from_row(row, 2)?;
            let newer = newest.as_ref().is_none_or(|n| key > *n);
            if newer {
                newest = Some(key);
            }
            if let Some(last) = added.last_mut().filter(|_| seq == through) {
                // Another row of the same commit.
                if newer {
                    last.1 = seq;
                }
            } else {
                let previous = added.last().or(self.commits.last()).copied();
                // Keep times in commit order for the search, whatever a clock did.
                let floor = previous.map_or(i64::MIN, |p| p.0);
                let at = micros(&at).unwrap_or(floor).max(floor);
                let newest_seq = if newer { seq } else { previous.map_or(seq, |p| p.1) };
                added.push((at, newest_seq));
            }
            through = seq;
        }
        self.commits.extend(added);
        self.newest = newest;
        self.through_seq = through;
        // A read on an older snapshot sees a lower one; never step back, or
        // the next read would take this index's own rows for late renders.
        self.render_seq = self.render_seq.max(render_seq);
        Ok(())
    }

    /// The newest row of raw commit `seq`, which is the newest as of it
    /// whenever the index points there. `None` once reclaim removed it.
    fn key_at(
        &self,
        conn: &rusqlite::Connection,
        session_id: &str,
        generation_id: &str,
        seq: i64,
    ) -> Result<Option<KeyTuple>, StoreError> {
        let desc = KEY_COLS.replace(',', " DESC,") + " DESC";
        Ok(conn
            .prepare_cached(&format!(
                "SELECT {KEY_COLS} {RENDERED_BY_COMMIT} AND r.commit_seq = ?3 \
                 ORDER BY {desc} LIMIT 1"
            ))?
            .query_row(params![session_id, generation_id, seq], |row| {
                key_from_row(row, 0)
            })
            .optional()?)
    }

    /// Each request's anchor: a key, `null` (nothing committed by then) or
    /// `"after"` (a steer with no commit after it yet). `None` when a commit
    /// the index points at no longer holds a row.
    ///
    /// A read on an older snapshot than the index's newest walk cannot see
    /// the newest commits. An input whose anchor is one of those came after
    /// every commit that snapshot holds, so it stands after every row there.
    fn resolve(
        &self,
        conn: &rusqlite::Connection,
        session_id: &str,
        generation_id: &str,
        requests: &[InputAnchorRequest],
    ) -> Result<Option<Vec<Value>>, StoreError> {
        let mut keys: HashMap<i64, Value> = HashMap::new();
        let mut visible: Option<i64> = None;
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
            let Some(key) = self.key_at(conn, session_id, generation_id, seq)? else {
                let visible = match visible {
                    Some(seq) => seq,
                    None => {
                        let seq = conn
                            .prepare_cached(
                                "SELECT MAX(commit_seq) FROM raw_objects WHERE session_id = ?1",
                            )?
                            .query_row([session_id], |row| row.get::<_, Option<i64>>(0))?
                            .unwrap_or(0);
                        *visible.insert(seq)
                    }
                };
                if seq > visible {
                    out.push(json!(ANCHOR_AFTER_ALL));
                    continue;
                }
                return Ok(None);
            };
            let key = key_json(&key);
            keys.insert(seq, key.clone());
            out.push(key);
        }
        Ok(Some(out))
    }

    /// Extend, then resolve; walk again from the start when a commit the
    /// index points at no longer holds a row.
    fn anchors(
        &mut self,
        conn: &rusqlite::Connection,
        session_id: &str,
        generation_id: &str,
        requests: &[InputAnchorRequest],
    ) -> Result<Vec<Value>, StoreError> {
        self.extend(conn, session_id, generation_id)?;
        if let Some(anchors) = self.resolve(conn, session_id, generation_id, requests)? {
            return Ok(anchors);
        }
        *self = AnchorIndex::default();
        self.extend(conn, session_id, generation_id)?;
        Ok(self
            .resolve(conn, session_id, generation_id, requests)?
            .unwrap_or_else(|| vec![Value::Null; requests.len()]))
    }
}

/// [`AnchorIndex`] per render generation, least recently read dropped first.
/// Each generation has its own lock: a cold walk of a long session holds no
/// other session up, and a second read of the same session waits for the
/// first and reuses its walk instead of walking again.
#[derive(Debug, Default)]
pub(crate) struct InputAnchorCache {
    by_generation: HashMap<String, CachedIndex>,
    commits: usize,
    tick: u64,
}

#[derive(Debug, Default)]
struct CachedIndex {
    index: Arc<Mutex<AnchorIndex>>,
    /// Its commits when last read, for the cache's size.
    commits: usize,
    used: u64,
}

impl InputAnchorCache {
    fn index(&mut self, generation_id: &str) -> Arc<Mutex<AnchorIndex>> {
        self.by_generation
            .entry(generation_id.to_string())
            .or_default()
            .index
            .clone()
    }

    /// A read of `generation_id` left its index at `commits` commits.
    fn note(&mut self, generation_id: &str, commits: usize) {
        self.tick += 1;
        let Some(cached) = self.by_generation.get_mut(generation_id) else {
            return;
        };
        self.commits = self.commits - cached.commits + commits;
        cached.commits = commits;
        cached.used = self.tick;
        while self.commits > MAX_CACHED_COMMITS && self.by_generation.len() > 1 {
            let Some(oldest) = self
                .by_generation
                .iter()
                .min_by_key(|(_, cached)| cached.used)
                .map(|(generation, _)| generation.clone())
            else {
                break;
            };
            if let Some(cached) = self.by_generation.remove(&oldest) {
                self.commits -= cached.commits;
            }
        }
    }

    /// Resolve `requests` against `generation_id`'s index, holding only that
    /// generation's lock while it walks and reads.
    fn anchors(
        cache: &Mutex<InputAnchorCache>,
        conn: &rusqlite::Connection,
        session_id: &str,
        generation_id: &str,
        requests: &[InputAnchorRequest],
    ) -> Result<Vec<Value>, StoreError> {
        let lock = || cache.lock().unwrap_or_else(|e| e.into_inner());
        let index = lock().index(generation_id);
        let (anchors, commits) = {
            let mut index = index.lock().unwrap_or_else(|e| e.into_inner());
            let anchors = index.anchors(conn, session_id, generation_id, requests)?;
            (anchors, index.commits.len())
        };
        lock().note(generation_id, commits);
        Ok(anchors)
    }
}

impl CatalogReadStore {
    /// Where each anchored input stands in `session_id`'s render generation
    /// `generation_id`, in request order (see the module docs).
    pub(crate) fn input_anchor_keys(
        &self,
        conn: &rusqlite::Connection,
        session_id: &str,
        generation_id: &str,
        requests: &[InputAnchorRequest],
    ) -> Result<Vec<Value>, StoreError> {
        if requests.is_empty() {
            return Ok(Vec::new());
        }
        InputAnchorCache::anchors(&self.input_anchors, conn, session_id, generation_id, requests)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn conn() -> rusqlite::Connection {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE raw_objects ( \
                envelope_id TEXT PRIMARY KEY, session_id TEXT, commit_seq INTEGER, created_at TEXT); \
             CREATE TABLE render_objects ( \
                generation_id TEXT, source_envelope_id TEXT, commit_seq INTEGER, \
                created_at TEXT, event_count INTEGER, \
                last_order_time_us INTEGER, last_machine_id TEXT, last_provider TEXT, \
                last_opaque_source_id TEXT, last_source_epoch TEXT, last_source_position INTEGER, \
                last_event_subordinal INTEGER, \
                UNIQUE (generation_id, source_envelope_id))",
        )
        .unwrap();
        conn
    }

    fn time(second: u32) -> String {
        format!("2026-12-16 21:00:{second:02}.000000")
    }

    /// Raw commit `seq` brings a row at transcript position `position` at
    /// server second `second`, rendered into generation `g` at once.
    fn commit(conn: &rusqlite::Connection, seq: i64, second: u32, position: i64) {
        let envelope = format!("env-{seq}-{position}");
        conn.execute(
            "INSERT INTO raw_objects VALUES (?1, 's', ?2, ?3)",
            params![envelope, seq, time(second)],
        )
        .unwrap();
        render(conn, "g", &envelope, seq, second, position);
    }

    fn render(
        conn: &rusqlite::Connection,
        generation: &str,
        envelope: &str,
        seq: i64,
        second: u32,
        position: i64,
    ) {
        conn.execute(
            "INSERT INTO render_objects VALUES \
             (?1, ?2, ?3, ?4, 1, ?5, 'm', 'claude', 'src', 'e', ?5, 0)",
            params![generation, envelope, seq, time(second), position],
        )
        .unwrap();
    }

    fn at(second: u32) -> InputAnchorRequest {
        InputAnchorRequest {
            at: time(second),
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

    struct Cache(Mutex<InputAnchorCache>);

    impl Cache {
        fn new() -> Self {
            Cache(Mutex::default())
        }

        fn anchors(
            &self,
            conn: &rusqlite::Connection,
            generation_id: &str,
            requests: &[InputAnchorRequest],
        ) -> Result<Vec<Value>, StoreError> {
            InputAnchorCache::anchors(&self.0, conn, "s", generation_id, requests)
        }

        fn commits(&self) -> usize {
            self.0.lock().unwrap().commits
        }
    }

    #[test]
    fn an_input_stands_after_the_newest_row_even_when_rows_commit_out_of_order() {
        let conn = conn();
        // Transcript positions 30, 10, 20 commit in that order; a send comes
        // between the second and third commits.
        commit(&conn, 1, 1, 30);
        commit(&conn, 2, 2, 10);
        commit(&conn, 3, 4, 20);
        let cache = Cache::new();
        let anchors = cache
            .anchors(&conn, "g", &[at(3), at(0), steer(3), steer(5)])
            .unwrap();
        assert_eq!(position(&anchors[0]), Some(30));
        assert_eq!(anchors[1], Value::Null);
        assert_eq!(position(&anchors[2]), Some(30));
        assert_eq!(anchors[3], json!(ANCHOR_AFTER_ALL));
    }

    #[test]
    fn the_index_follows_new_commits_and_rebuilds_when_a_row_is_gone() {
        let conn = conn();
        commit(&conn, 1, 1, 10);
        let cache = Cache::new();
        assert_eq!(position(&cache.anchors(&conn, "g", &[at(9)]).unwrap()[0]), Some(10));
        commit(&conn, 2, 2, 20);
        commit(&conn, 3, 3, 15);
        commit(&conn, 4, 4, 30);
        let anchors = cache.anchors(&conn, "g", &[at(9), at(3), at(1)]).unwrap();
        assert_eq!(
            anchors.iter().map(position).collect::<Vec<_>>(),
            [Some(30), Some(20), Some(10)]
        );
        assert_eq!(cache.commits(), 4);
        // Reclaim deletes the row the index points at for 3s.
        conn.execute("DELETE FROM render_objects WHERE commit_seq = 2", []).unwrap();
        let anchors = cache.anchors(&conn, "g", &[at(3)]).unwrap();
        assert_eq!(position(&anchors[0]), Some(15));
        assert_eq!(cache.commits(), 3);
    }

    #[test]
    fn a_rebuilt_generation_keeps_the_time_each_row_arrived() {
        let conn = conn();
        commit(&conn, 1, 1, 10);
        commit(&conn, 2, 3, 20);
        // A rebuild renders both envelopes into g2 much later, as commits 8
        // and 9.
        render(&conn, "g2", "env-1-10", 8, 50, 10);
        render(&conn, "g2", "env-2-20", 9, 50, 20);
        let cache = Cache::new();
        let anchors = cache.anchors(&conn, "g2", &[at(2), at(4)]).unwrap();
        assert_eq!(anchors.iter().map(position).collect::<Vec<_>>(), [Some(10), Some(20)]);
    }

    #[test]
    fn a_row_rendered_late_into_a_walked_commit_is_counted() {
        let conn = conn();
        commit(&conn, 1, 1, 10);
        // Commit 2's bytes arrive at 2s with no render yet.
        conn.execute(
            "INSERT INTO raw_objects VALUES ('env-2-40', 's', 2, ?1)",
            [time(2)],
        )
        .unwrap();
        commit(&conn, 3, 3, 20);
        let cache = Cache::new();
        assert_eq!(position(&cache.anchors(&conn, "g", &[at(4)]).unwrap()[0]), Some(20));
        // Its render lands later, as commit 5.
        render(&conn, "g", "env-2-40", 5, 9, 40);
        assert_eq!(position(&cache.anchors(&conn, "g", &[at(2)]).unwrap()[0]), Some(40));
    }

    #[test]
    fn reads_of_one_generation_share_its_index() {
        let conn = conn();
        commit(&conn, 1, 1, 10);
        let cache = Cache::new();
        cache.anchors(&conn, "g", &[at(9)]).unwrap();
        let first = cache.0.lock().unwrap().index("g");
        commit(&conn, 2, 2, 20);
        cache.anchors(&conn, "g", &[at(9)]).unwrap();
        let second = cache.0.lock().unwrap().index("g");
        assert!(Arc::ptr_eq(&first, &second));
        assert_eq!(second.lock().unwrap().through_seq, 2);
        assert_eq!(cache.commits(), 2);
    }

    #[test]
    fn a_read_on_an_older_snapshot_answers_from_it_and_keeps_the_index() {
        let path = std::env::temp_dir().join(format!(
            "anchors-{}-{:?}.db",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_file(&path);
        let newer = rusqlite::Connection::open(&path).unwrap();
        newer.execute_batch("PRAGMA journal_mode=WAL").unwrap();
        let schema = conn();
        let sql: Vec<String> = schema
            .prepare("SELECT sql FROM sqlite_master WHERE sql IS NOT NULL")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        newer.execute_batch(&sql.join(";")).unwrap();
        commit(&newer, 1, 1, 10);
        let older = rusqlite::Connection::open(&path).unwrap();
        older.execute_batch("BEGIN; SELECT COUNT(*) FROM raw_objects;").unwrap();
        commit(&newer, 2, 2, 20);
        let cache = Cache::new();
        cache.anchors(&newer, "g", &[at(9)]).unwrap();
        // The older snapshot sees commit 1 only: inputs anchored at commit 2
        // stand after every row it holds, and the index is not walked again.
        let anchors = cache.anchors(&older, "g", &[at(1), at(9), steer(1)]).unwrap();
        assert_eq!(position(&anchors[0]), Some(10));
        assert_eq!(anchors[1], json!(ANCHOR_AFTER_ALL));
        assert_eq!(anchors[2], json!(ANCHOR_AFTER_ALL));
        let index = cache.0.lock().unwrap().index("g");
        assert_eq!(index.lock().unwrap().render_seq, 2);
        assert_eq!(index.lock().unwrap().through_seq, 2);
        older.execute_batch("COMMIT").unwrap();
        drop((older, newer));
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
    }

    #[test]
    fn rows_of_one_commit_share_its_newest() {
        let conn = conn();
        for (envelope, position) in [("a", 10), ("b", 40), ("c", 30)] {
            conn.execute(
                "INSERT INTO raw_objects VALUES (?1, 's', 1, ?2)",
                params![envelope, time(1)],
            )
            .unwrap();
            render(&conn, "g", envelope, 1, 1, position);
        }
        let cache = Cache::new();
        assert_eq!(position(&cache.anchors(&conn, "g", &[at(1)]).unwrap()[0]), Some(40));
        assert_eq!(cache.commits(), 1);
    }
}
