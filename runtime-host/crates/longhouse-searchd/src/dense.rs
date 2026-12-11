//! Resident dense vector index: lock-free `Arc<DenseSnapshot>` reads + SQLite refresh.

use anyhow::Result;
use longhouse_search_core::episodes::{
    decode_f32_le, validate_unit_vector, EmbeddingCoverage, VectorValidity,
};
use longhouse_search_core::ranking::{DenseEpisodeRow, DenseHit, DenseSessionMeta, DenseSnapshot};
use longhouse_search_core::visibility::SessionScopeFilter;
use parking_lot::RwLock;
use rusqlite::Connection;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

struct DenseInner {
    loaded: bool,
    snapshot: Arc<DenseSnapshot>,
    coverage: EmbeddingCoverage,
}

pub struct ResidentDenseIndex {
    pub model: String,
    pub dims: usize,
    inner: RwLock<DenseInner>,
}

impl ResidentDenseIndex {
    pub fn new(model: impl Into<String>, dims: usize) -> Self {
        Self {
            model: model.into(),
            dims,
            inner: RwLock::new(DenseInner {
                loaded: false,
                snapshot: Arc::new(DenseSnapshot::empty(dims)),
                coverage: EmbeddingCoverage::empty(),
            }),
        }
    }

    pub fn ready(&self) -> bool {
        self.inner.read().loaded
    }

    pub fn coverage(&self) -> EmbeddingCoverage {
        self.inner.read().coverage.clone()
    }

    pub fn search(
        &self,
        query: &[f32],
        filter: &SessionScopeFilter<'_>,
        limit: usize,
    ) -> Result<Vec<DenseHit>, &'static str> {
        let (loaded, integrity_ready, snap) = {
            let g = self.inner.read();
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

        // Copy-on-write update of the snapshot (fast memcpy of flat Vec<f32>, zero SQLite full-table scan)
        let old = &*g.snapshot;
        let dims = self.dims;
        let old_s_idx = old
            .sessions
            .iter()
            .position(|s| s.session_id == session_id)
            .map(|i| i as u32);

        let mut sessions = old.sessions.clone();
        let mut episodes = Vec::with_capacity(old.episodes.len() + new_eps.len());
        let mut vectors = Vec::with_capacity((old.episodes.len() + new_eps.len()) * dims);
        let mut removed_eps = 0usize;

        for (ep_i, ep) in old.episodes.iter().enumerate() {
            if Some(ep.session_idx) == old_s_idx {
                removed_eps += 1;
                continue;
            }
            episodes.push(ep.clone());
            let base = ep_i * dims;
            vectors.extend_from_slice(&old.vectors[base..base + dims]);
        }

        let added_eps = new_eps.len();
        if let Some(meta) = new_meta {
            let s_idx = match old_s_idx {
                Some(idx) => {
                    sessions[idx as usize] = meta;
                    idx
                }
                None => {
                    let idx = sessions.len() as u32;
                    sessions.push(meta);
                    idx
                }
            };
            for (mut ep, vec) in new_eps {
                ep.session_idx = s_idx;
                episodes.push(ep);
                vectors.extend_from_slice(&vec);
            }
        } else if let Some(idx) = old_s_idx {
            sessions[idx as usize].tombstoned = true;
        }

        let mut cov = g.coverage.clone();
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

        g.snapshot = Arc::new(DenseSnapshot {
            dims,
            vectors,
            sessions,
            episodes,
        });
        g.coverage = cov.clone();
        Ok(cov)
    }

    /// Rebuild the resident snapshot from SQLite, fenced strictly to
    /// `s.generation_id = e.generation_id AND s.indexed_through = e.revision`.
    pub fn refresh_from_db(&self, conn: &Connection) -> Result<EmbeddingCoverage> {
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
        }
        Ok(coverage)
    }
}
