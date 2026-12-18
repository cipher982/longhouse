//! Pure ranking, dense vector scoring (interned session table + flat f32 matrix),
//! and FTS chunked walk state machine.

use crate::visibility::{session_matches_scope, SessionScopeFacts, SessionScopeFilter};
use std::collections::{HashMap, HashSet};

// The lexical walk is bounded and newest-first, with every filter inside the
// walk. Never rank the whole eligible corpus and never filter after ranking.
// Ranking everything is linear in term frequency (a term in 2.2M of 5M events
// spent 3.4 s scoring rows nobody sees and surfaced as a 503); the rowid walk
// took broad terms from 3.1 s to 435 ms and left rare terms near 1 ms. Ranking
// first and filtering after lost valid results (a broad term matched 140,000+
// rows of which few survived the filters), and dropping common user terms
// changes the request, so neither is allowed. A walk that stops early says so:
// `ranking_scope` is `exact` only when it saw every match, else
// `recent_bounded`, and `walk_stop=deadline` becomes a `search_cut_short`
// entry so a short page never reads as absence.

/// Most FTS candidates one search examines. 50,000 looked cheap on a synthetic
/// 5M-event corpus but took 4.8 s cold on a 19 GiB store; 10,000 returned the
/// same page in 0.3 s warm.
pub const CANDIDATE_CEILING: usize = 10_000;
// The walk runs in chunks that double from the first to the last size. A chunk
// starts only if the pace of the previous one says it ends inside
// `WALK_SHARE_OF_DEADLINE` of the time left, so a slow cold disk stops the walk
// on time instead of faulting past the route's fuse (cold walks faulted
// 50-60 MiB per 10K candidates at 1-60 MB/s).
pub const WALK_FIRST_CHUNK: usize = 256;
pub const WALK_CHUNK: usize = 4_096;
pub const WALK_SHARE_OF_DEADLINE: f64 = 0.5;
/// A page holds one row per session (its best event). Without that, a few long
/// sessions filled the whole page of events.
pub const DEDUPE_OVERFETCH: usize = 4;

/// Interned session metadata stored once per session rather than per episode vector.
#[derive(Debug, Clone)]
pub struct DenseSessionMeta {
    pub session_id: String,
    pub generation_id: String,
    pub revision: i64,
    pub owner_id: String,
    pub device_id: Option<String>,
    pub project: Option<String>,
    pub provider: String,
    pub environment: String,
    pub started_at: String,
    pub hidden_from_default_timeline: bool,
    pub test_scope_visible: bool,
    pub user_hidden_from_timeline: bool,
    pub tombstoned: bool,
}

/// `session_idx` of an episode an in-place update replaced. Search skips it and
/// `DenseSnapshot::compact_dead_episodes` drops it.
pub const DEAD_EPISODE_SESSION_IDX: u32 = u32::MAX;

#[derive(Debug, Clone)]
pub struct DenseEpisodeRow {
    pub session_idx: u32,
    pub episode_ordinal: i64,
    pub start_order_time_us: i64,
    pub event_index_start: i64,
    pub event_index_end: i64,
    pub content_hash: String,
}

/// Immutable dense snapshot: flat contiguous f32 matrix + interned session table.
#[derive(Debug, Clone)]
pub struct DenseSnapshot {
    pub dims: usize,
    pub vectors: Vec<f32>, // len == episodes.len() * dims
    pub sessions: Vec<DenseSessionMeta>,
    pub episodes: Vec<DenseEpisodeRow>,
}

#[derive(Debug, Clone)]
pub struct DenseHit {
    pub session_id: String,
    pub episode_ordinal: i64,
    pub generation_id: String,
    pub revision: i64,
    pub start_order_time_us: i64,
    pub event_index_start: i64,
    pub event_index_end: i64,
    pub score: f64,
    pub project: Option<String>,
    pub provider: String,
    pub environment: String,
    pub device_id: Option<String>,
    pub started_at: String,
}

impl DenseSnapshot {
    pub fn empty(dims: usize) -> Self {
        Self {
            dims,
            vectors: Vec::new(),
            sessions: Vec::new(),
            episodes: Vec::new(),
        }
    }

    /// Filter sessions first, score matching episode vectors via dot product,
    /// dedupe by `(session_idx, content_hash)` / best-per-session, and return top `limit`.
    /// Drop episodes marked `DEAD_EPISODE_SESSION_IDX`, keeping order, in place.
    pub fn compact_dead_episodes(&mut self) {
        let dims = self.dims;
        let mut write = 0usize;
        for read in 0..self.episodes.len() {
            if self.episodes[read].session_idx == DEAD_EPISODE_SESSION_IDX {
                continue;
            }
            if write != read {
                self.episodes.swap(write, read);
                self.vectors
                    .copy_within(read * dims..(read + 1) * dims, write * dims);
            }
            write += 1;
        }
        self.episodes.truncate(write);
        self.vectors.truncate(write * dims);
    }

    pub fn search(
        &self,
        query: &[f32],
        filter: &SessionScopeFilter<'_>,
        limit: usize,
    ) -> Vec<DenseHit> {
        if self.episodes.is_empty() || query.len() != self.dims || limit == 0 {
            return Vec::new();
        }
        let session_allowed: Vec<bool> = self
            .sessions
            .iter()
            .map(|s| {
                let facts = SessionScopeFacts {
                    owner_id: &s.owner_id,
                    device_id: s.device_id.as_deref(),
                    project: s.project.as_deref(),
                    provider: &s.provider,
                    environment: &s.environment,
                    started_at: &s.started_at,
                    hidden_from_default_timeline: s.hidden_from_default_timeline,
                    test_scope_visible: s.test_scope_visible,
                    user_hidden_from_timeline: s.user_hidden_from_timeline,
                    tombstoned: s.tombstoned,
                };
                session_matches_scope(&facts, filter)
            })
            .collect();

        let dims = self.dims;
        let mut scored: Vec<(f32, usize)> = Vec::new();
        for (ep_idx, ep) in self.episodes.iter().enumerate() {
            if ep.session_idx == DEAD_EPISODE_SESSION_IDX
                || !session_allowed[ep.session_idx as usize]
            {
                continue;
            }
            let base = ep_idx * dims;
            let vec_slice = &self.vectors[base..base + dims];
            let dot = dot_product(query, vec_slice);
            scored.push((dot, ep_idx));
        }

        if scored.is_empty() {
            return Vec::new();
        }

        let overfetch = (limit.saturating_mul(DEDUPE_OVERFETCH)).min(scored.len());
        let cmp =
            |a: &(f32, usize), b: &(f32, usize)| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1));
        if overfetch < scored.len() {
            scored.select_nth_unstable_by(overfetch, cmp);
            scored.truncate(overfetch);
        }
        scored.sort_unstable_by(cmp);

        let mut seen_hashes: HashSet<&str> = HashSet::with_capacity(limit);
        let mut best_sessions: HashSet<u32> = HashSet::with_capacity(limit);
        let mut hits = Vec::with_capacity(limit);
        for (score, ep_idx) in scored {
            let ep = &self.episodes[ep_idx];
            if !best_sessions.insert(ep.session_idx) {
                continue;
            }
            if !ep.content_hash.is_empty() && !seen_hashes.insert(ep.content_hash.as_str()) {
                continue;
            }
            let s = &self.sessions[ep.session_idx as usize];
            hits.push(DenseHit {
                session_id: s.session_id.clone(),
                episode_ordinal: ep.episode_ordinal,
                generation_id: s.generation_id.clone(),
                revision: s.revision,
                start_order_time_us: ep.start_order_time_us,
                event_index_start: ep.event_index_start,
                event_index_end: ep.event_index_end,
                score: score as f64,
                project: s.project.clone(),
                provider: s.provider.clone(),
                environment: s.environment.clone(),
                device_id: s.device_id.clone(),
                started_at: s.started_at.clone(),
            });
            if hits.len() >= limit {
                break;
            }
        }
        hits
    }
}

#[inline]
fn dot_product(a: &[f32], b: &[f32]) -> f32 {
    // 4-way unrolled accumulation so LLVM auto-vectorizes cleanly with SIMD.
    let mut s0 = 0.0f32;
    let mut s1 = 0.0f32;
    let mut s2 = 0.0f32;
    let mut s3 = 0.0f32;
    let mut chunks_a = a.chunks_exact(4);
    let mut chunks_b = b.chunks_exact(4);
    for (ca, cb) in (&mut chunks_a).zip(&mut chunks_b) {
        s0 += ca[0] * cb[0];
        s1 += ca[1] * cb[1];
        s2 += ca[2] * cb[2];
        s3 += ca[3] * cb[3];
    }
    let mut sum = (s0 + s1) + (s2 + s3);
    for (&x, &y) in chunks_a.remainder().iter().zip(chunks_b.remainder()) {
        sum += x * y;
    }
    sum
}

/// Pure chunked-walk state machine for `search.query.v2`.
#[derive(Debug, Clone)]
pub struct WalkState {
    pub cursor_high: i64,
    pub floor_low: i64,
    pub examined: usize,
    pub chunk_size: usize,
    pub walk_stop: &'static str,
    pub walk_budget_ns: i64,
}

impl WalkState {
    pub fn new(floor_low: i64, cursor_high: i64, remaining_deadline_ns: i64) -> Self {
        let budget = ((remaining_deadline_ns.max(0) as f64) * WALK_SHARE_OF_DEADLINE) as i64;
        Self {
            cursor_high,
            floor_low,
            examined: 0,
            chunk_size: WALK_FIRST_CHUNK,
            walk_stop: "exhausted",
            walk_budget_ns: budget,
        }
    }

    pub fn next_chunk_limit(&self) -> usize {
        self.chunk_size
            .min(CANDIDATE_CEILING.saturating_sub(self.examined))
    }

    /// Advance walk state after a chunk; returns `true` if another chunk should run.
    pub fn absorb_chunk(
        &mut self,
        chunk_candidates: usize,
        chunk_limit: usize,
        walk_floor: Option<i64>,
        elapsed_ns: i64,
    ) -> bool {
        self.examined += chunk_candidates;
        if chunk_candidates < chunk_limit {
            self.walk_stop = "exhausted";
            return false;
        }
        if self.examined >= CANDIDATE_CEILING {
            self.walk_stop = "candidate_ceiling";
            return false;
        }
        let Some(floor) = walk_floor else {
            self.walk_stop = "exhausted";
            return false;
        };
        if floor <= self.floor_low {
            self.walk_stop = "exhausted";
            return false;
        }
        self.cursor_high = floor;
        self.chunk_size = (self.chunk_size * 2).min(WALK_CHUNK);
        if self.walk_budget_ns > 0 && elapsed_ns >= self.walk_budget_ns {
            self.walk_stop = "deadline";
            return false;
        }
        true
    }

    pub fn ranking_scope(&self) -> &'static str {
        if self.walk_stop == "exhausted" {
            "exact"
        } else {
            "recent_bounded"
        }
    }
}

/// Merge best-per-session candidates across chunks in `(rank ASC, search_event_id DESC)` order.
pub fn merge_session_best<T>(
    best: &mut HashMap<String, (f64, i64, T)>,
    session_id: String,
    rank: f64,
    search_event_id: i64,
    payload: T,
) {
    let replace = match best.get(&session_id) {
        None => true,
        Some((cur_rank, cur_id, _)) => {
            rank.total_cmp(cur_rank).is_lt()
                || (rank.total_cmp(cur_rank).is_eq() && search_event_id > *cur_id)
        }
    };
    if replace {
        best.insert(session_id, (rank, search_event_id, payload));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dense_search_filters_and_ranks_top_k() {
        let snap = DenseSnapshot {
            dims: 4,
            vectors: vec![
                1.0, 0.0, 0.0, 0.0, // s0 ep0
                0.0, 1.0, 0.0, 0.0, // s1 ep0
            ],
            sessions: vec![
                DenseSessionMeta {
                    session_id: "s0".into(),
                    generation_id: "g0".into(),
                    revision: 1,
                    owner_id: "1".into(),
                    device_id: Some("d0".into()),
                    project: Some("p0".into()),
                    provider: "claude".into(),
                    environment: "dev".into(),
                    started_at: "2026-12-11T00:00:00Z".into(),
                    hidden_from_default_timeline: false,
                    test_scope_visible: false,
                    user_hidden_from_timeline: false,
                    tombstoned: false,
                },
                DenseSessionMeta {
                    session_id: "s1".into(),
                    generation_id: "g1".into(),
                    revision: 1,
                    owner_id: "1".into(),
                    device_id: Some("d1".into()),
                    project: Some("p1".into()),
                    provider: "codex".into(),
                    environment: "dev".into(),
                    started_at: "2026-12-11T00:00:00Z".into(),
                    hidden_from_default_timeline: false,
                    test_scope_visible: false,
                    user_hidden_from_timeline: false,
                    tombstoned: false,
                },
            ],
            episodes: vec![
                DenseEpisodeRow {
                    session_idx: 0,
                    episode_ordinal: 0,
                    start_order_time_us: 100,
                    event_index_start: 0,
                    event_index_end: 5,
                    content_hash: "h0".into(),
                },
                DenseEpisodeRow {
                    session_idx: 1,
                    episode_ordinal: 0,
                    start_order_time_us: 200,
                    event_index_start: 0,
                    event_index_end: 5,
                    content_hash: "h1".into(),
                },
            ],
        };
        let filter = SessionScopeFilter {
            owner_id: "1",
            ..Default::default()
        };
        let hits = snap.search(&[0.9, 0.1, 0.0, 0.0], &filter, 10);
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].session_id, "s0");
        assert!(hits[0].score > hits[1].score);
    }

    fn meta(id: &str) -> DenseSessionMeta {
        DenseSessionMeta {
            session_id: id.into(),
            generation_id: "g".into(),
            revision: 1,
            owner_id: "1".into(),
            device_id: None,
            project: None,
            provider: "codex".into(),
            environment: "dev".into(),
            started_at: "2026-12-11T00:00:00Z".into(),
            hidden_from_default_timeline: false,
            test_scope_visible: false,
            user_hidden_from_timeline: false,
            tombstoned: false,
        }
    }

    fn episode(session_idx: u32, ordinal: i64) -> DenseEpisodeRow {
        DenseEpisodeRow {
            session_idx,
            episode_ordinal: ordinal,
            start_order_time_us: 100,
            event_index_start: 0,
            event_index_end: 1,
            content_hash: format!("h{session_idx}-{ordinal}"),
        }
    }

    #[test]
    fn dead_episodes_are_skipped_and_compaction_keeps_order_and_vectors() {
        let mut snap = DenseSnapshot {
            dims: 2,
            vectors: vec![1.0, 0.0, 0.6, 0.8, 0.0, 1.0, 0.8, 0.6],
            sessions: vec![meta("s0"), meta("s1")],
            episodes: vec![episode(0, 0), episode(1, 0), episode(1, 1), episode(0, 1)],
        };
        // s1's episodes were replaced: mark them dead as an in-place update does.
        snap.episodes[1].session_idx = DEAD_EPISODE_SESSION_IDX;
        snap.episodes[2].session_idx = DEAD_EPISODE_SESSION_IDX;
        let filter = SessionScopeFilter {
            owner_id: "1",
            ..Default::default()
        };
        let hits = snap.search(&[0.0, 1.0], &filter, 10);
        assert_eq!(hits.len(), 1, "only s0 is live");
        assert_eq!(hits[0].session_id, "s0");
        assert_eq!(hits[0].episode_ordinal, 1, "s0's best live episode");

        snap.compact_dead_episodes();
        assert_eq!(snap.episodes.len(), 2);
        assert_eq!(
            snap.episodes
                .iter()
                .map(|e| (e.session_idx, e.episode_ordinal))
                .collect::<Vec<_>>(),
            vec![(0, 0), (0, 1)]
        );
        assert_eq!(snap.vectors, vec![1.0, 0.0, 0.8, 0.6]);
        assert_eq!(snap.search(&[0.0, 1.0], &filter, 10)[0].episode_ordinal, 1);
    }

    #[test]
    fn walk_state_tracks_exact_vs_recent_bounded() {
        let mut w = WalkState::new(i64::MIN, i64::MAX, 5_000_000_000);
        assert_eq!(w.next_chunk_limit(), 256);
        assert!(!w.absorb_chunk(100, 256, Some(500), 1_000_000));
        assert_eq!(w.ranking_scope(), "exact");
    }
}
