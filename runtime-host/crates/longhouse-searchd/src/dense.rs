//! Resident dense vector index: lock-free `Arc<DenseSnapshot>` reads + SQLite refresh.

use anyhow::Result;
use longhouse_search_core::episodes::{
    decode_f32_le, validate_unit_vector, EmbeddingCoverage, VectorValidity,
};
use longhouse_search_core::ranking::{
    DenseEpisodeRow, DenseHit, DenseSessionMeta, DenseSnapshot, DEAD_EPISODE_SESSION_IDX,
};
use longhouse_search_core::visibility::SessionScopeFilter;
use parking_lot::RwLock;
use rusqlite::Connection;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Instant;

struct DenseInner {
    loaded: bool,
    snapshot: Arc<DenseSnapshot>,
    coverage: EmbeddingCoverage,
    /// Episodes marked dead by in-place session updates and not yet compacted away.
    dead_episodes: usize,
    last_accessed: Option<Instant>,
}

fn snapshot_resident_bytes(snap: &DenseSnapshot) -> usize {
    let vectors_bytes = snap.vectors.capacity() * std::mem::size_of::<f32>();
    let episodes_bytes = snap.episodes.capacity() * std::mem::size_of::<DenseEpisodeRow>()
        + snap
            .episodes
            .iter()
            .map(|e| e.content_hash.capacity())
            .sum::<usize>();
    let sessions_bytes = snap.sessions.capacity() * std::mem::size_of::<DenseSessionMeta>()
        + snap
            .sessions
            .iter()
            .map(|s| {
                s.session_id.capacity()
                    + s.generation_id.capacity()
                    + s.owner_id.capacity()
                    + s.device_id.as_ref().map_or(0, String::capacity)
                    + s.project.as_ref().map_or(0, String::capacity)
                    + s.provider.capacity()
                    + s.environment.capacity()
                    + s.started_at.capacity()
            })
            .sum::<usize>();
    vectors_bytes + episodes_bytes + sessions_bytes
}

/// Compact once dead episodes reach this many and at least 1/DIVISOR of the snapshot.
const DEAD_EPISODE_COMPACT_MIN: usize = 4_096;
const DEAD_EPISODE_COMPACT_DIVISOR: usize = 8;

/// Serving and standalone search processes must agree on the opt-in.
pub fn embeddings_enabled_from_env() -> bool {
    std::env::var("LONGHOUSE_EMBEDDINGS_ENABLED").as_deref() == Ok("1")
}

pub struct ResidentDenseIndex {
    enabled: bool,
    pub model: String,
    pub dims: usize,
    inner: RwLock<DenseInner>,
}

impl ResidentDenseIndex {
    pub fn for_store(store: &mut crate::store::SearchStore, enabled: bool) -> Self {
        use longhouse_search_core::episodes::{ACTIVE_EMBEDDING_DIMS, ACTIVE_EMBEDDING_MODEL};
        if !enabled {
            return Self::disabled();
        }
        let _ = store.prune_inactive_embedding_spaces(ACTIVE_EMBEDDING_MODEL);
        Self::new(ACTIVE_EMBEDDING_MODEL, ACTIVE_EMBEDDING_DIMS)
    }

    pub(crate) fn enabled(&self) -> bool {
        self.enabled
    }

    /// Search publications also refresh dense metadata. A disabled index must stay
    /// empty across startup, session changes and lazy reloads, even on a reused DB.
    pub fn disabled() -> Self {
        Self {
            enabled: false,
            ..Self::new("", 0)
        }
    }

    pub fn new(model: impl Into<String>, dims: usize) -> Self {
        Self {
            enabled: true,
            model: model.into(),
            dims,
            inner: RwLock::new(DenseInner {
                loaded: false,
                snapshot: Arc::new(DenseSnapshot::empty(dims)),
                coverage: EmbeddingCoverage::empty(),
                dead_episodes: 0,
                last_accessed: None,
            }),
        }
    }

    pub fn ready(&self) -> bool {
        self.inner.read().loaded
    }

    pub fn coverage(&self) -> EmbeddingCoverage {
        self.inner.read().coverage.clone()
    }

    /// Approximate resident heap bytes held by the current dense snapshot (`0` when unloaded).
    pub fn resident_bytes(&self) -> usize {
        let g = self.inner.read();
        if !g.loaded {
            return 0;
        }
        snapshot_resident_bytes(&g.snapshot)
    }

    pub fn last_accessed(&self) -> Option<Instant> {
        self.inner.read().last_accessed
    }

    /// Drop the resident vector snapshot to reclaim memory when idle, returning
    /// the previously resident byte estimate (`0` if already unloaded).
    pub fn evict(&self) -> usize {
        let mut g = self.inner.write();
        if !g.loaded {
            return 0;
        }
        let prev_bytes = snapshot_resident_bytes(&g.snapshot);
        g.snapshot = Arc::new(DenseSnapshot::empty(self.dims));
        g.loaded = false;
        g.dead_episodes = 0;
        g.last_accessed = None;
        prev_bytes
    }

    pub fn search(
        &self,
        query: &[f32],
        filter: &SessionScopeFilter<'_>,
        limit: usize,
    ) -> Result<Vec<DenseHit>, &'static str> {
        let (loaded, integrity_ready, snap) = {
            let mut g = self.inner.write();
            if g.loaded {
                g.last_accessed = Some(Instant::now());
            }
            (
                g.loaded,
                g.coverage.integrity_ready,
                Arc::clone(&g.snapshot),
            )
        };
        if !loaded {
            return Err("dense_index_unavailable");
        }
        if !integrity_ready {
            return Err("embedding_coverage_incomplete");
        }
        Ok(snap.search(query, filter, limit))
    }

    /// Incremental O(session) update for one session's vectors & metadata.
    /// Falls back to a full rebuild only if the index has not been loaded yet
    /// or if the session introduces integrity errors that require full recount.
    pub fn refresh_session_from_db(
        &self,
        conn: &Connection,
        session_id: &str,
    ) -> Result<EmbeddingCoverage> {
        if !self.enabled {
            return Ok(EmbeddingCoverage::empty());
        }
        let already_loaded = self.inner.read().loaded;
        if !already_loaded {
            return self.refresh_from_db(conn);
        }

        // Load this session's current published metadata + expected count (if published & non-tombstoned).
        let sess_row: Option<(
            String,
            i64,
            String,
            Option<String>,
            Option<String>,
            String,
            String,
            bool,
            bool,
            bool,
            bool,
            String,
            i64,
        )> = conn
            .prepare_cached(
                "SELECT s.generation_id, s.indexed_through, s.owner_id, s.device_id,
                        s.project, s.provider, s.environment,
                        COALESCE(s.hidden_from_default_timeline, 0), s.test_scope_visible,
                        s.user_hidden_from_timeline, s.tombstoned, s.started_at, s.event_count
                 FROM sessions s
                 WHERE s.session_id = ?1 AND s.generation_id != '' AND COALESCE(s.tombstoned, 0) = 0",
            )?
            .query_row(rusqlite::params![session_id], |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                    r.get::<_, i64>(7)? != 0,
                    r.get::<_, i64>(8)? != 0,
                    r.get::<_, i64>(9)? != 0,
                    r.get::<_, i64>(10)? != 0,
                    r.get(11)?,
                    r.get(12)?,
                ))
            })
            .ok();

        let mut new_meta: Option<DenseSessionMeta> = None;
        let mut new_eps: Vec<(DenseEpisodeRow, Vec<f32>)> = Vec::new();
        let mut new_expected_eps: Option<usize> = None;

        if let Some((
            gen_id,
            rev,
            owner_id,
            device_id,
            project,
            provider,
            environment,
            hidden,
            test_vis,
            user_hidden,
            tombstoned,
            started_at,
            event_count,
        )) = sess_row
        {
            let pub_cnt: Option<i64> = conn
                .prepare_cached(
                    "SELECT expected_episode_count
                     FROM embedding_publications
                     WHERE session_id = ?1 AND model = ?2 AND dims = ?3
                       AND generation_id = ?4 AND revision = ?5",
                )?
                .query_row(
                    rusqlite::params![session_id, &self.model, self.dims as i64, &gen_id, rev],
                    |r| r.get(0),
                )
                .ok();

            if let Some(exp_cnt) = pub_cnt {
                new_expected_eps = Some(exp_cnt.max(0) as usize);
                let mut stmt = conn.prepare_cached(
                    "SELECT episode_ordinal, start_order_time_us, event_index_start,
                            event_index_end, content_hash, embedding
                     FROM episode_embeddings
                     WHERE session_id = ?1 AND model = ?2 AND dims = ?3
                       AND generation_id = ?4 AND revision = ?5
                     ORDER BY episode_ordinal ASC",
                )?;
                let rows = stmt.query_map(
                    rusqlite::params![session_id, &self.model, self.dims as i64, &gen_id, rev],
                    |r| {
                        Ok((
                            r.get::<_, i64>(0)?,
                            r.get::<_, Option<i64>>(1)?,
                            r.get::<_, Option<i64>>(2)?,
                            r.get::<_, Option<i64>>(3)?,
                            r.get::<_, String>(4)?,
                            r.get::<_, Vec<u8>>(5)?,
                        ))
                    },
                )?;
                for (i, row) in rows.flatten().enumerate() {
                    let (ord, start_us, ev_s, ev_e, hash, blob) = row;
                    let Some(start_us) = start_us else {
                        return self.refresh_from_db(conn);
                    };
                    let Some(vec) = decode_f32_le(&blob, self.dims) else {
                        return self.refresh_from_db(conn);
                    };
                    if validate_unit_vector(&vec) != VectorValidity::Valid || ord != i as i64 {
                        return self.refresh_from_db(conn);
                    }
                    new_eps.push((
                        DenseEpisodeRow {
                            session_idx: 0, // patched below
                            episode_ordinal: ord,
                            start_order_time_us: start_us,
                            event_index_start: ev_s.unwrap_or(-1),
                            event_index_end: ev_e.unwrap_or(-1),
                            content_hash: hash,
                        },
                        vec,
                    ));
                }
                if new_eps.len() != new_expected_eps.unwrap_or(0) {
                    return self.refresh_from_db(conn);
                }
                new_meta = Some(DenseSessionMeta {
                    session_id: session_id.to_string(),
                    generation_id: gen_id,
                    revision: rev,
                    owner_id,
                    device_id,
                    project,
                    provider,
                    environment,
                    started_at,
                    hidden_from_default_timeline: hidden,
                    test_scope_visible: test_vis,
                    user_hidden_from_timeline: user_hidden,
                    tombstoned,
                });
            } else if event_count == 0 {
                // Session has no events; remove if present
            }
        }

        let mut g = self.inner.write();
        if !g.coverage.integrity_ready {
            drop(g);
            return self.refresh_from_db(conn);
        }

        // Update the snapshot in place: mark this session's old episodes dead and
        // append its new ones, O(session) instead of copying every vector (106k
        // episodes, about 109 MB on david010, took about 200 ms per embedding write).
        // `make_mut` still copies when a search holds the current snapshot, so a
        // running search never sees a half-applied update.
        let dims = self.dims;
        let inner = &mut *g;
        let snap = Arc::make_mut(&mut inner.snapshot);
        let old_s_idx = snap
            .sessions
            .iter()
            .position(|s| s.session_id == session_id)
            .map(|i| i as u32);

        let mut removed_eps = 0usize;
        if let Some(idx) = old_s_idx {
            for ep in snap.episodes.iter_mut() {
                if ep.session_idx == idx {
                    ep.session_idx = DEAD_EPISODE_SESSION_IDX;
                    removed_eps += 1;
                }
            }
        }
        inner.dead_episodes += removed_eps;

        let added_eps = new_eps.len();
        if let Some(meta) = new_meta {
            let s_idx = match old_s_idx {
                Some(idx) => {
                    snap.sessions[idx as usize] = meta;
                    idx
                }
                None => {
                    let idx = snap.sessions.len() as u32;
                    snap.sessions.push(meta);
                    idx
                }
            };
            snap.episodes.reserve(added_eps);
            snap.vectors.reserve(added_eps * dims);
            for (mut ep, vec) in new_eps {
                ep.session_idx = s_idx;
                snap.episodes.push(ep);
                snap.vectors.extend_from_slice(&vec);
            }
        } else if let Some(idx) = old_s_idx {
            snap.sessions[idx as usize].tombstoned = true;
        }
        if inner.dead_episodes >= DEAD_EPISODE_COMPACT_MIN
            && inner.dead_episodes * DEAD_EPISODE_COMPACT_DIVISOR >= snap.episodes.len()
        {
            snap.compact_dead_episodes();
            inner.dead_episodes = 0;
        }

        let mut cov = inner.coverage.clone();
        let was_missing = cov.missing_session_ids.iter().position(|s| s == session_id);
        if new_expected_eps.is_some() {
            if let Some(pos) = was_missing {
                cov.missing_session_ids.remove(pos);
                cov.published_sessions += 1;
            } else if old_s_idx.is_none() {
                cov.expected_sessions += 1;
                cov.published_sessions += 1;
            }
        }
        cov.current_episodes = cov.current_episodes.saturating_sub(removed_eps) + added_eps;
        cov.expected_episodes = cov.current_episodes;
        cov.unpublished_sessions = cov.expected_sessions.saturating_sub(cov.published_sessions);
        cov.complete = cov.integrity_ready && cov.missing_session_ids.is_empty();

        inner.coverage = cov.clone();
        inner.last_accessed = Some(Instant::now());
        Ok(cov)
    }

    /// Rebuild the resident snapshot from SQLite, fenced strictly to
    /// `s.generation_id = e.generation_id AND s.indexed_through = e.revision`.
    pub fn refresh_from_db(&self, conn: &Connection) -> Result<EmbeddingCoverage> {
        if !self.enabled {
            return Ok(EmbeddingCoverage::empty());
        }
        // 1. Expected published sessions (non-tombstoned, with events).
        let mut expected_sessions_map: HashMap<String, (String, i64)> = HashMap::new();
        {
            let mut stmt = conn.prepare_cached(
                "SELECT session_id, generation_id, indexed_through
                 FROM sessions
                 WHERE generation_id != '' AND COALESCE(tombstoned, 0) = 0 AND event_count > 0",
            )?;
            let rows = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?,
                ))
            })?;
            for row in rows.flatten() {
                expected_sessions_map.insert(row.0, (row.1, row.2));
            }
        }

        // 2. Current embedding publications matching published session (generation_id, indexed_through).
        let mut published_expected: HashMap<String, usize> = HashMap::new();
        {
            let mut stmt = conn.prepare_cached(
                "SELECT p.session_id, p.expected_episode_count
                 FROM embedding_publications p
                 JOIN sessions s ON s.session_id = p.session_id
                 WHERE p.model = ?1 AND p.dims = ?2
                   AND s.generation_id != ''
                   AND COALESCE(s.tombstoned, 0) = 0
                   AND p.generation_id = s.generation_id
                   AND p.revision = s.indexed_through",
            )?;
            let rows = stmt.query_map(rusqlite::params![&self.model, self.dims as i64], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
            })?;
            for (sid, cnt) in rows.flatten() {
                published_expected.insert(sid, cnt.max(0) as usize);
            }
        }

        // 3. Load fenced episode embeddings joined with sessions.
        let mut sessions: Vec<DenseSessionMeta> = Vec::new();
        let mut session_idx_map: HashMap<String, u32> = HashMap::new();
        let mut episodes: Vec<DenseEpisodeRow> = Vec::new();
        let mut vectors: Vec<f32> = Vec::new();
        let mut per_session_ordinals: HashMap<String, Vec<i64>> = HashMap::new();

        let mut invalid_vectors = 0usize;
        let mut unnormalized_vectors = 0usize;
        let mut unlocatable_episodes = 0usize;

        {
            let mut stmt = conn.prepare_cached(
                "SELECT e.session_id, e.episode_ordinal, e.generation_id, e.revision,
                        e.start_order_time_us, e.event_index_start, e.event_index_end,
                        e.content_hash, e.embedding,
                        s.owner_id, s.device_id, s.project, s.provider, s.environment,
                        s.hidden_from_default_timeline, s.test_scope_visible,
                        s.user_hidden_from_timeline, s.tombstoned, s.started_at
                 FROM episode_embeddings e
                 JOIN sessions s ON s.session_id = e.session_id
                 JOIN embedding_publications p
                   ON p.session_id = e.session_id AND p.model = e.model AND p.dims = e.dims
                  AND p.generation_id = s.generation_id AND p.revision = s.indexed_through
                 WHERE e.model = ?1 AND e.dims = ?2
                   AND s.generation_id != ''
                   AND COALESCE(s.tombstoned, 0) = 0
                   AND e.generation_id = s.generation_id
                   AND e.revision = s.indexed_through
                 ORDER BY e.session_id ASC, e.episode_ordinal ASC",
            )?;
            let rows = stmt.query_map(rusqlite::params![&self.model, self.dims as i64], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, Option<i64>>(4)?,
                    r.get::<_, Option<i64>>(5)?,
                    r.get::<_, Option<i64>>(6)?,
                    r.get::<_, String>(7)?,
                    r.get::<_, Vec<u8>>(8)?,
                    r.get::<_, String>(9)?,
                    r.get::<_, Option<String>>(10)?,
                    r.get::<_, Option<String>>(11)?,
                    r.get::<_, String>(12)?,
                    r.get::<_, String>(13)?,
                    r.get::<_, Option<i64>>(14)?.unwrap_or(0) != 0,
                    r.get::<_, i64>(15)? != 0,
                    r.get::<_, i64>(16)? != 0,
                    r.get::<_, i64>(17)? != 0,
                    r.get::<_, String>(18)?,
                ))
            })?;

            for row in rows.flatten() {
                let (
                    session_id,
                    episode_ordinal,
                    generation_id,
                    revision,
                    start_order_time_us,
                    event_index_start,
                    event_index_end,
                    content_hash,
                    blob,
                    owner_id,
                    device_id,
                    project,
                    provider,
                    environment,
                    hidden_from_default_timeline,
                    test_scope_visible,
                    user_hidden_from_timeline,
                    tombstoned,
                    started_at,
                ) = row;

                per_session_ordinals
                    .entry(session_id.clone())
                    .or_default()
                    .push(episode_ordinal);

                let Some(start_us) = start_order_time_us else {
                    unlocatable_episodes += 1;
                    continue;
                };
                let Some(vec) = decode_f32_le(&blob, self.dims) else {
                    invalid_vectors += 1;
                    continue;
                };
                match validate_unit_vector(&vec) {
                    VectorValidity::Valid => {}
                    VectorValidity::NonFinite => {
                        invalid_vectors += 1;
                        continue;
                    }
                    VectorValidity::Unnormalized => {
                        unnormalized_vectors += 1;
                        continue;
                    }
                }

                let s_idx = match session_idx_map.get(&session_id) {
                    Some(&idx) => idx,
                    None => {
                        let idx = sessions.len() as u32;
                        session_idx_map.insert(session_id.clone(), idx);
                        sessions.push(DenseSessionMeta {
                            session_id,
                            generation_id,
                            revision,
                            owner_id,
                            device_id,
                            project,
                            provider,
                            environment,
                            started_at,
                            hidden_from_default_timeline,
                            test_scope_visible,
                            user_hidden_from_timeline,
                            tombstoned,
                        });
                        idx
                    }
                };

                vectors.extend_from_slice(&vec);
                episodes.push(DenseEpisodeRow {
                    session_idx: s_idx,
                    episode_ordinal,
                    start_order_time_us: start_us,
                    event_index_start: event_index_start.unwrap_or(-1),
                    event_index_end: event_index_end.unwrap_or(-1),
                    content_hash,
                });
            }
        }

        let mut episode_count_mismatches = 0usize;
        for (sid, &expected_count) in &published_expected {
            let ords = per_session_ordinals.get(sid);
            let actual = ords.map_or(0, Vec::len);
            let contiguous = ords.map_or(expected_count == 0, |v| {
                v.len() == expected_count && v.iter().enumerate().all(|(i, &o)| o == i as i64)
            });
            if actual != expected_count || !contiguous {
                episode_count_mismatches += 1;
            }
        }

        let published_set: HashSet<&String> = published_expected.keys().collect();
        let mut missing_session_ids: Vec<String> = expected_sessions_map
            .keys()
            .filter(|sid| !published_set.contains(sid))
            .cloned()
            .collect();
        missing_session_ids.sort();

        let expected_sessions = expected_sessions_map.len();
        let published_sessions = expected_sessions_map
            .keys()
            .filter(|sid| published_set.contains(sid))
            .count();
        let expected_episodes: usize = published_expected.values().sum();
        let current_episodes = episodes.len();
        let integrity_ready = invalid_vectors == 0
            && unnormalized_vectors == 0
            && unlocatable_episodes == 0
            && episode_count_mismatches == 0;
        let complete = integrity_ready && missing_session_ids.is_empty();

        let coverage = EmbeddingCoverage {
            integrity_ready,
            complete,
            unpublished_sessions: expected_sessions.saturating_sub(published_sessions),
            expected_sessions,
            published_sessions,
            expected_episodes,
            current_episodes,
            invalid_vectors,
            unnormalized_vectors,
            unlocatable_episodes,
            episode_count_mismatches,
            missing_session_ids,
            stale: false,
        };

        let snapshot = Arc::new(DenseSnapshot {
            dims: self.dims,
            vectors,
            sessions,
            episodes,
        });

        {
            let mut g = self.inner.write();
            g.loaded = true;
            g.snapshot = snapshot;
            g.coverage = coverage.clone();
            g.dead_episodes = 0;
            g.last_accessed = Some(Instant::now());
        }
        Ok(coverage)
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn disabled_index_never_reads_even_when_refreshing_a_session() {
        // No schema: any attempt to load or refresh from SQLite would fail.
        let db = rusqlite::Connection::open_in_memory().unwrap();
        let index = super::ResidentDenseIndex::disabled();
        index.refresh_from_db(&db).unwrap();
        index.refresh_session_from_db(&db, "changed").unwrap();
        assert!(!index.ready());
        assert_eq!(index.resident_bytes(), 0);
    }

    use super::*;
    use crate::db::open_writer_database;
    use longhouse_search_core::visibility::SessionScopeFilter;

    const MODEL: &str = "test-model";

    fn put_session(conn: &Connection, sid: &str, revision: i64, vectors: &[[f32; 2]]) {
        conn.execute(
            "INSERT INTO sessions (session_id, generation_id, owner_id, desired_revision,
                 indexed_through, object_count, object_set_hash, event_count, user_messages,
                 assistant_messages, tool_calls, is_sidechain, provider, environment,
                 started_at, published_at)
             VALUES (?1, 'gen', '1', ?2, ?2, 1, 'h', 10, 1, 1, 0, 0, 'codex', 'dev',
                 '2026-12-11T00:00:00Z', '2026-12-11T00:00:00Z')
             ON CONFLICT(session_id) DO UPDATE SET
                 desired_revision = excluded.desired_revision,
                 indexed_through = excluded.indexed_through",
            rusqlite::params![sid, revision],
        )
        .unwrap();
        conn.execute(
            "DELETE FROM episode_embeddings WHERE session_id = ?1",
            [sid],
        )
        .unwrap();
        for (ordinal, v) in vectors.iter().enumerate() {
            let blob: Vec<u8> = v.iter().flat_map(|x| x.to_le_bytes()).collect();
            conn.execute(
                "INSERT INTO episode_embeddings (session_id, owner_id, generation_id, revision,
                     episode_ordinal, event_index_start, event_index_end, start_order_time_us,
                     model, dims, content_hash, embedding, updated_at)
                 VALUES (?1, '1', 'gen', ?2, ?3, 0, 1, 100, ?4, 2, ?5, ?6, 'now')",
                rusqlite::params![
                    sid,
                    revision,
                    ordinal as i64,
                    MODEL,
                    format!("{sid}-{revision}-{ordinal}"),
                    blob
                ],
            )
            .unwrap();
        }
        conn.execute(
            "INSERT INTO embedding_publications (session_id, model, dims, generation_id,
                 revision, expected_episode_count, completed_at)
             VALUES (?1, ?2, 2, 'gen', ?3, ?4, 'now')
             ON CONFLICT(session_id, model) DO UPDATE SET
                 revision = excluded.revision,
                 expected_episode_count = excluded.expected_episode_count",
            rusqlite::params![sid, MODEL, revision, vectors.len() as i64],
        )
        .unwrap();
    }

    fn hits(index: &ResidentDenseIndex, query: [f32; 2]) -> Vec<(String, i64, i64, i32)> {
        let filter = SessionScopeFilter {
            owner_id: "1",
            ..Default::default()
        };
        let mut out: Vec<_> = index
            .search(&query, &filter, 10)
            .expect("search")
            .into_iter()
            .map(|h| {
                (
                    h.session_id,
                    h.episode_ordinal,
                    h.revision,
                    (h.score * 1000.0).round() as i32,
                )
            })
            .collect();
        out.sort();
        out
    }

    /// An in-place session update must leave the index exactly as a full rebuild would.
    #[test]
    fn session_update_in_place_matches_a_full_rebuild() {
        let dir = std::env::temp_dir().join(format!("searchd-dense-{}", uuid::Uuid::new_v4()));
        let conn = open_writer_database(&dir.join("search.db")).expect("open");
        let a = "00000000-0000-4000-8000-00000000000a";
        let b = "00000000-0000-4000-8000-00000000000b";
        put_session(&conn, a, 1, &[[1.0, 0.0], [0.6, 0.8]]);
        put_session(&conn, b, 1, &[[0.0, 1.0]]);

        let live = ResidentDenseIndex::new(MODEL, 2);
        live.refresh_from_db(&conn).expect("initial load");

        // a grows and changes, b is replaced, a changes again: each in place.
        put_session(&conn, a, 2, &[[0.8, 0.6], [0.0, 1.0], [1.0, 0.0]]);
        live.refresh_session_from_db(&conn, a).expect("update a");
        put_session(&conn, b, 2, &[[0.6, 0.8], [0.8, 0.6]]);
        live.refresh_session_from_db(&conn, b).expect("update b");
        put_session(&conn, a, 3, &[[0.0, 1.0]]);
        let coverage = live
            .refresh_session_from_db(&conn, a)
            .expect("update a again");

        let rebuilt = ResidentDenseIndex::new(MODEL, 2);
        let rebuilt_coverage = rebuilt.refresh_from_db(&conn).expect("rebuild");
        for q in [[1.0, 0.0], [0.0, 1.0], [0.6, 0.8]] {
            assert_eq!(hits(&live, q), hits(&rebuilt, q), "query {q:?}");
        }
        assert_eq!(
            serde_json::to_value(&coverage).unwrap(),
            serde_json::to_value(&rebuilt_coverage).unwrap()
        );
        assert_eq!(live.inner.read().dead_episodes, 2 + 1 + 3);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn evict_reclaims_resident_bytes_and_lazy_reload_restores_identical_hits() {
        let dir = std::env::temp_dir().join(format!("searchd-dense-evict-{}", uuid::Uuid::new_v4()));
        let conn = open_writer_database(&dir.join("search.db")).expect("open");
        let a = "00000000-0000-4000-8000-00000000000a";
        let b = "00000000-0000-4000-8000-00000000000b";
        put_session(&conn, a, 1, &[[1.0, 0.0], [0.6, 0.8]]);
        put_session(&conn, b, 1, &[[0.0, 1.0]]);

        let index = ResidentDenseIndex::new(MODEL, 2);
        assert!(!index.ready());
        assert_eq!(index.resident_bytes(), 0);
        assert!(index.last_accessed().is_none());

        index.refresh_from_db(&conn).expect("initial load");
        assert!(index.ready());
        assert!(index.last_accessed().is_some());
        let loaded_bytes = index.resident_bytes();
        assert!(loaded_bytes > 0, "loaded dense index must report > 0 resident bytes");

        let before_q1 = hits(&index, [1.0, 0.0]);
        let before_q2 = hits(&index, [0.0, 1.0]);
        assert!(!before_q1.is_empty());

        let reclaimed = index.evict();
        assert_eq!(reclaimed, loaded_bytes);
        assert!(!index.ready());
        assert_eq!(index.resident_bytes(), 0);
        assert!(index.last_accessed().is_none());
        assert_eq!(index.evict(), 0, "second evict on unloaded index must return 0");

        let filter = SessionScopeFilter {
            owner_id: "1",
            ..Default::default()
        };
        assert_eq!(
            index.search(&[1.0, 0.0], &filter, 10).unwrap_err(),
            "dense_index_unavailable"
        );

        // Reload from SQLite and verify search results are identical.
        index.refresh_from_db(&conn).expect("reload");
        assert!(index.ready());
        assert!(index.resident_bytes() > 0);
        assert!(index.last_accessed().is_some());
        assert_eq!(hits(&index, [1.0, 0.0]), before_q1);
        assert_eq!(hits(&index, [0.0, 1.0]), before_q2);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
