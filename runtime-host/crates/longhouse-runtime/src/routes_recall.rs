//! Native Rust recall HTTP routes for `longhouse-runtime`:
//! - `GET /api/agents/recall` (device/agent auth via `verify_agents_caller`)
//! - `GET /api/timeline/recall` (browser auth via `authenticate_headers` + `zdt_` Bearer)
//! - `GET /api/timeline/recall/context` (browser auth wrapper over `routes_search::recall_context_for_owner`)
//!
//! Faithful Rust parity with `server/zerg/routers/agents_search.py` and `timeline.py`:
//! - Strict query-parameter allowlist (unknown params return 422 `unknown_query_parameters`)
//! - Natural-language function-word stripping for lexical FTS queries while passing raw text to dense
//! - Concurrent lexical (`search.query.v2`) + dense (`HostEmbedder::embed_queries` + `search.embedding.query.v2`)
//!   with explicit discovery/hydration budget slicing
//! - Reciprocal rank fusion (`k = 10`, lexical weight `2.0`), post-fusion anchor hydration
//!   (`search.context.v2`), `rr1_` ref encoding compatible with `longhouse_search_core::recall::decode_recall_ref`,
//!   320-byte bounded snippets, 12 KiB serialized response ceiling, honest coverage summaries, and
//!   diagnostic / `Server-Timing` headers.

#![allow(dead_code)]

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::time::{Duration, Instant};

use axum::extract::{Query, Request, State};
use axum::http::header::{HeaderName, HeaderValue, RETRY_AFTER};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use chrono::Utc;
use longhouse_search_core::recall::{
    RECALL_REF_PREFIX, RECALL_SEARCH_SNIPPET_BYTES, RECALL_SERIALIZED_RESPONSE_BYTES,
    RECALL_SNIPPET_TRUNCATION_MARKER,
};
use longhouse_searchd::rpc::RecallContextBatchItem;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use uuid::Uuid;

use crate::agent_auth::{verify_agents_caller, AgentAuthError};
use crate::embedder::EmbedderError;
use crate::search_backend::DenseSearchParams;
use crate::AppState;

// One deadline for the whole route: 5.0 s is a cancellation fuse, not a response
// time (recall should answer in hundreds of milliseconds). Discovery gets the
// remainder minus `HYDRATION_RESERVED_SECONDS`; a queued search that expires
// never runs SQL and an in-flight one is interrupted and returns a typed
// retryable error.
pub const RECALL_ROUTE_TIMEOUT_SECONDS: f64 = 5.0;
pub const HYDRATION_RESERVED_SECONDS: f64 = 1.0;
pub const RECALL_SEARCH_RESULT_LIMIT: usize = 10;
pub const CANDIDATE_DEPTH_FACTOR: usize = 5;
pub const SEARCH_QUERY_MAX_BYTES: usize = 1_000;
// Fusion constants, tuned on the recall eval's 76 answerable queries. k=60 let
// any session both lanes ranked tenth (2/70) beat an identifier lexical ranked
// first (1/61), so exact recall@5 fell from 18 (lexical alone) to 13 fused.
// k=10 with lexical counted double took fused recall@5 from 22 to 29; k 5-10
// and weights 1.5-3 all give 28-29. Tried and not adopted (no gain or a loss):
// OR-relaxed lexical scored by idf, summing a session's episode scores, a
// term-overlap rerank of dense candidates, embedding the stripped query or
// averaging both vectors, a session-digest lane (title plus LLM summary), an
// opening-prompt lane, and cross-encoder rerankers (2.2-17 s CPU for 30 pairs,
// and they scored below the fused order). Lexical cannot reach paraphrase or
// causal queries by design; raising those needs a better session
// representation, not fusion.
pub const RECALL_RRF_K: usize = 10;
pub const RECALL_RRF_LEXICAL_WEIGHT: f64 = 2.0;
pub const SEARCH_CUT_SHORT_CODE: &str = "search_cut_short";
pub const SEARCH_CUT_SHORT_MESSAGE: &str =
    "The search was cut short before it reached every match. Try again.";

/// Function words dropped from natural-language recall queries before FTS.
///
/// Only recall does this: the search box still requires every term, because
/// deleting common user terms changes the request. For recall the walk is
/// bounded anyway, and dropping these cut lexical p50 from 0.93 s to 0.28 s
/// offline and lifted recall@5 from 22 to 23. Must stay sorted (binary search).
const RECALL_FUNCTION_WORDS: &[&str] = &[
    "a", "about", "above", "actually", "after", "again", "against", "all", "also", "am", "an",
    "and", "any", "anything", "are", "as", "at", "be", "because", "been", "before", "being",
    "below", "between", "both", "but", "by", "can", "could", "d", "did", "do", "does", "doing",
    "don", "down", "during", "each", "even", "ever", "every", "few", "for", "from", "further",
    "get", "got", "had", "has", "have", "having", "he", "her", "here", "hers", "herself", "him",
    "himself", "his", "how", "i", "if", "in", "instead", "into", "is", "it", "its", "itself",
    "just", "ll", "m", "me", "more", "most", "my", "myself", "no", "nor", "not", "now", "of",
    "off", "on", "once", "only", "or", "other", "ought", "our", "ours", "ourselves", "out", "over",
    "own", "re", "really", "s", "same", "she", "should", "so", "some", "something", "still",
    "such", "t", "than", "that", "the", "their", "theirs", "them", "themselves", "then", "there",
    "these", "they", "thing", "things", "this", "those", "through", "to", "too", "under", "until",
    "up", "ve", "very", "was", "way", "we", "were", "what", "when", "where", "which", "while",
    "who", "whom", "why", "will", "with", "would", "yet", "you", "your", "yours", "yourself",
    "yourselves",
];

// ---------------------------------------------------------------------------
// Public Router
// ---------------------------------------------------------------------------

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/agents/recall", get(agents_recall_handler))
        .route("/api/timeline/recall", get(timeline_recall_handler))
        .route(
            "/api/timeline/recall/context",
            get(timeline_recall_context_handler),
        )
}

// ---------------------------------------------------------------------------
// Auth helpers (matching routes_read.rs)
// ---------------------------------------------------------------------------

async fn authorize_browser(headers: &HeaderMap, state: &AppState) -> Result<i64, Response> {
    crate::routes_auth::authenticate_user(headers, state)
        .await
        .map(|caller| caller.owner_id)
}

// ---------------------------------------------------------------------------
// Wire & internal data structures
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecallMode {
    Auto,
    Lexical,
    Semantic,
}

#[derive(Debug, Clone)]
struct RecallQueryParams {
    query: String,
    project: Option<String>,
    provider: Option<String>,
    include_test: bool,
    since_days: Option<i64>,
    max_results: usize,
    include_automation: bool,
    mode: RecallMode,
}

#[derive(Debug, Clone)]
pub struct RecallMatch {
    pub session_id: String,
    pub project: Option<String>,
    pub provider: Option<String>,
    pub started_at: Option<String>,
    pub chunk_index: i64,
    pub score: f64,
    pub evidence: Option<String>,
    pub retrieval_lanes: Vec<String>,
    pub lane_ranks: BTreeMap<String, usize>,
    pub event_index_start: Option<i64>,
    pub event_index_end: Option<i64>,
    pub total_events: i64,
    pub matched_role: Option<String>,
    pub matched_tool_name: Option<String>,
    pub match_event_id: Option<i64>,
    pub generation_id: Option<String>,
    pub source_object_id: Option<String>,
    pub record_ordinal: Option<i64>,
    pub evidence_status: String,
    pub evidence_reason: Option<String>,
    pub start_order_time_us: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RecallSearchResult {
    #[serde(rename = "ref")]
    pub ref_token: String,
    pub session_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started_at: Option<String>,
    pub total_events: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub matched_role: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub matched_tool_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snippet: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snippet_unavailable_reason: Option<String>,
    pub matched_by: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RecallLaneFailure {
    pub lane: String,
    pub status_code: u16,
    pub code: String,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RecallCoverageSummary {
    pub complete: bool,
    pub lagging_sessions: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub indexed_sessions: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expected_sessions: Option<i64>,
    pub unpublished_sessions: i64,
    // Always emitted (even as `null` when caught up) to match `RecallCoverageSummary.keep_lag_age`.
    pub oldest_lag_seconds: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RecallResponse {
    pub results: Vec<RecallSearchResult>,
    pub total: usize,
    pub lanes: Vec<String>,
    pub degraded: Vec<RecallLaneFailure>,
    pub partial: Vec<RecallLaneFailure>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub coverage: Option<RecallCoverageSummary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub coverage_unavailable_reason: Option<String>,
}

#[derive(Debug, Clone)]
struct LaneError {
    status_code: StatusCode,
    code: String,
    message: String,
    reason: Option<String>,
    retry_after: Option<&'static str>,
}

impl LaneError {
    fn into_http_response(self) -> Response {
        let mut detail = json!({
            "code": self.code,
            "message": self.message,
        });
        if let Some(reason) = self.reason {
            detail["reason"] = json!(reason);
        }
        let mut resp = (self.status_code, Json(json!({ "detail": detail }))).into_response();
        if let Some(ra) = self.retry_after {
            resp.headers_mut()
                .insert(RETRY_AFTER, HeaderValue::from_static(ra));
        }
        resp
    }

    fn into_lane_failure(self, lane: &str) -> RecallLaneFailure {
        RecallLaneFailure {
            lane: lane.to_string(),
            status_code: self.status_code.as_u16(),
            code: truncate_chars(&self.code, 64),
            message: truncate_chars(&self.message, 300),
            reason: self.reason.map(|r| truncate_chars(&r, 300)),
        }
    }
}

#[derive(Debug, Clone)]
struct ProjectorStoreBinding {
    store_id: String,
    schema_generation: String,
}

#[derive(Debug, Clone)]
struct ProjectorCoverage {
    store_binding: Option<ProjectorStoreBinding>,
    lag_count: i64,
    oldest_lag_seconds: Option<f64>,
}

#[derive(Debug, Clone)]
struct DenseRecallResult {
    matches: Vec<RecallMatch>,
    coverage: RecallCoverageSummary,
}

#[derive(Debug, Clone)]
struct LexicalRecallResult {
    matches: Vec<RecallMatch>,
    cut_short: Option<RecallLaneFailure>,
}

// ---------------------------------------------------------------------------
// Pure recall logic (public for direct unit testing & reuse)
// ---------------------------------------------------------------------------

fn truncate_chars(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn extract_word_tokens(input: &str) -> Vec<&str> {
    let mut tokens = Vec::new();
    let mut start: Option<usize> = None;
    for (idx, ch) in input.char_indices() {
        if is_word_char(ch) {
            if start.is_none() {
                start = Some(idx);
            }
        } else if let Some(s) = start.take() {
            tokens.push(&input[s..idx]);
        }
    }
    if let Some(s) = start {
        tokens.push(&input[s..]);
    }
    tokens
}

/// Strip natural-language function words from a recall question before FTS search.
///
/// Quoted phrases, single identifiers, and questions consisting solely of function words
/// pass through unchanged (`agents_search.py:recall_lexical_query`).
pub fn recall_lexical_query(query: &str) -> String {
    let stripped = query.trim();
    if stripped.len() >= 2 {
        let first = stripped.chars().next().unwrap();
        let last = stripped.chars().last().unwrap();
        if first == last && (first == '"' || first == '\'') {
            return query.to_string();
        }
    }
    if !stripped.chars().any(char::is_whitespace) {
        return query.to_string();
    }
    let tokens = extract_word_tokens(stripped);
    let mut kept: Vec<&str> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for token in tokens {
        let folded = token.to_lowercase();
        if folded.chars().count() < 2
            || RECALL_FUNCTION_WORDS.binary_search(&folded.as_str()).is_ok()
            || seen.contains(&folded)
        {
            continue;
        }
        seen.insert(folded);
        kept.push(token);
    }
    if kept.is_empty() {
        query.to_string()
    } else {
        kept.join(" ")
    }
}

/// Higher-is-better lexical score (`agents_search.py:lexical_match_score`).
pub fn lexical_match_score(rank: f64, title_match: bool) -> f64 {
    let strength = if rank.is_finite() { rank.abs() } else { 0.0 };
    (if title_match { 1.0 } else { 0.0 }) + strength / (1.0 + strength)
}

/// Deterministically rank a single lane by descending score, breaking ties by `session_id`.
pub fn rank_single_lane(
    mut matches: Vec<RecallMatch>,
    limit: usize,
    lane: &str,
) -> Vec<RecallMatch> {
    matches.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then_with(|| a.session_id.cmp(&b.session_id))
    });
    matches.truncate(limit);
    for (idx, m) in matches.iter_mut().enumerate() {
        m.retrieval_lanes = vec![lane.to_string()];
        m.lane_ranks.clear();
        m.lane_ranks.insert(lane.to_string(), idx + 1);
    }
    matches
}

/// Reciprocal rank fusion over lexical and dense ranked lists, keyed by `session_id`.
///
/// Mirrors `agents_search.py:_rrf_merge_recall_matches`:
/// - `k = 10`, lexical weight `2.0`, dense weight `1.0`.
/// - When a session appears in both lanes, the copy with the strictly better individual
///   0-indexed rank wins for evidence display.
pub fn rrf_merge_recall_matches(
    lexical: Vec<RecallMatch>,
    semantic: Vec<RecallMatch>,
    limit: usize,
) -> Vec<RecallMatch> {
    let k = RECALL_RRF_K as f64;
    let mut scores: HashMap<String, f64> = HashMap::new();
    let mut best_rank: HashMap<String, (usize, RecallMatch)> = HashMap::new();
    let mut lexical_ranks: HashMap<String, usize> = HashMap::with_capacity(lexical.len());
    let mut semantic_ranks: HashMap<String, usize> = HashMap::with_capacity(semantic.len());

    for (rank, m) in lexical.into_iter().enumerate() {
        let sid = m.session_id.clone();
        lexical_ranks.entry(sid.clone()).or_insert(rank + 1);
        *scores.entry(sid.clone()).or_insert(0.0) +=
            RECALL_RRF_LEXICAL_WEIGHT / (k + (rank as f64) + 1.0);
        match best_rank.get(&sid) {
            Some((existing_rank, _)) if *existing_rank <= rank => {}
            _ => {
                best_rank.insert(sid, (rank, m));
            }
        }
    }

    for (rank, m) in semantic.into_iter().enumerate() {
        let sid = m.session_id.clone();
        semantic_ranks.entry(sid.clone()).or_insert(rank + 1);
        *scores.entry(sid.clone()).or_insert(0.0) += 1.0 / (k + (rank as f64) + 1.0);
        match best_rank.get(&sid) {
            Some((existing_rank, _)) if *existing_rank <= rank => {}
            _ => {
                best_rank.insert(sid, (rank, m));
            }
        }
    }

    let mut ordered_ids: Vec<String> = Vec::with_capacity(scores.len());
    let mut seen_order: std::collections::HashSet<String> = std::collections::HashSet::new();
    for sid in lexical_ranks.keys().chain(semantic_ranks.keys()) {
        if seen_order.insert(sid.clone()) {
            ordered_ids.push(sid.clone());
        }
    }
    ordered_ids.sort_by(|a, b| {
        let sa = scores.get(a).copied().unwrap_or(0.0);
        let sb = scores.get(b).copied().unwrap_or(0.0);
        sb.total_cmp(&sa)
    });

    let mut merged = Vec::with_capacity(ordered_ids.len().min(limit));
    for sid in ordered_ids.into_iter().take(limit) {
        if let Some((_, mut m)) = best_rank.remove(&sid) {
            m.score = scores.get(&sid).copied().unwrap_or(0.0);
            let mut lanes = Vec::with_capacity(2);
            let mut ranks = BTreeMap::new();
            if let Some(&r) = lexical_ranks.get(&sid) {
                lanes.push("lexical".to_string());
                ranks.insert("lexical".to_string(), r);
            }
            if let Some(&r) = semantic_ranks.get(&sid) {
                lanes.push("dense".to_string());
                ranks.insert("dense".to_string(), r);
            }
            m.retrieval_lanes = lanes;
            m.lane_ranks = ranks;
            merged.push(m);
        }
    }
    merged
}

/// Encode a published recall hit into an `rr1_` token decodable by
/// `longhouse_search_core::recall::decode_recall_ref`.
pub fn encode_recall_ref(
    session_id: &str,
    generation_id: &str,
    search_event_id: Option<i64>,
    start_order_time_us: Option<i64>,
) -> Result<String, &'static str> {
    let s_uuid = Uuid::parse_str(session_id).map_err(|_| "invalid session_id")?;
    let g_uuid = Uuid::parse_str(generation_id).map_err(|_| "invalid generation_id")?;
    let (kind, locator) = match (search_event_id, start_order_time_us) {
        (Some(id), _) if id > 0 => (0u8, id as u64),
        (None, Some(us)) if us > 0 => (1u8, us as u64),
        _ => return Err("recall result is missing its locator"),
    };
    let mut payload = [0u8; 41];
    payload[0] = kind;
    payload[1..17].copy_from_slice(s_uuid.as_bytes());
    payload[17..33].copy_from_slice(g_uuid.as_bytes());
    payload[33..41].copy_from_slice(&locator.to_be_bytes());
    Ok(format!(
        "{RECALL_REF_PREFIX}{}",
        URL_SAFE_NO_PAD.encode(payload)
    ))
}

/// Return one printable, UTF-8 byte-bounded snippet (`<= 320` bytes) with truncation marker.
pub fn bounded_recall_snippet(value: &str) -> Option<String> {
    let printable: String = value
        .chars()
        .map(|ch| {
            let code = ch as u32;
            if code < 32 || code == 127 {
                ' '
            } else {
                ch
            }
        })
        .collect();
    let normalized = printable.split_whitespace().collect::<Vec<_>>().join(" ");
    if normalized.is_empty() {
        return None;
    }
    if normalized.len() <= RECALL_SEARCH_SNIPPET_BYTES {
        return Some(normalized);
    }
    let marker_len = RECALL_SNIPPET_TRUNCATION_MARKER.len();
    let mut end = RECALL_SEARCH_SNIPPET_BYTES.saturating_sub(marker_len);
    end = end.min(normalized.len());
    while end > 0 && !normalized.is_char_boundary(end) {
        end -= 1;
    }
    let prefix = normalized[..end].trim_end();
    Some(format!("{prefix}{RECALL_SNIPPET_TRUNCATION_MARKER}"))
}

/// Evidence status is asserted, never defaulted: a match starts `unavailable` and
/// only a hydrator sets `complete` or `partial`, with a reason when incomplete.
/// An empty result carries the scope it searched (sessions, providers, dates,
/// lanes, degraded lanes) so a caller can say "not found in X, which covers Y"
/// instead of "does not exist"; unavailability is never representable as zero
/// hits.
fn finalize_recall_evidence(matches: &mut [RecallMatch]) {
    for m in matches {
        let has_evidence = m.evidence.as_deref().is_some_and(|s| !s.is_empty());
        if m.evidence_status == "complete" && !has_evidence {
            m.evidence_status = "partial".to_string();
            m.evidence_reason = Some("complete_without_materialized_evidence".to_string());
        }
        if m.evidence_status == "partial" && !has_evidence {
            m.evidence_status = "unavailable".to_string();
            if m.evidence_reason.is_none() {
                m.evidence_reason = Some("partial_without_materialized_evidence".to_string());
            }
        }
        if m.evidence_status == "unavailable" && has_evidence {
            m.evidence_status = "partial".to_string();
            if m.evidence_reason.is_none() {
                m.evidence_reason = Some("context_unavailable".to_string());
            }
        }
        if matches!(m.evidence_status.as_str(), "partial" | "unavailable")
            && m.evidence_reason.is_none()
        {
            m.evidence_reason = Some(format!("{}_without_reason", m.evidence_status));
        }
        if matches!(m.evidence_status.as_str(), "complete" | "not_requested") {
            m.evidence_reason = None;
        }
    }
}

fn project_recall_results(matches: &[RecallMatch]) -> Vec<RecallSearchResult> {
    let mut results = Vec::with_capacity(matches.len());
    for m in matches {
        let Some(ref gen_id) = m.generation_id else {
            tracing::warn!(
                session_id = %m.session_id,
                "Skipping unexpandable recall hit: missing generation_id"
            );
            continue;
        };
        let Ok(ref_token) = encode_recall_ref(
            &m.session_id,
            gen_id,
            m.match_event_id,
            m.start_order_time_us,
        ) else {
            tracing::warn!(
                session_id = %m.session_id,
                "Skipping unexpandable recall hit: invalid ref locator"
            );
            continue;
        };
        let Ok(parsed_sid) = Uuid::parse_str(&m.session_id) else {
            continue;
        };
        let canonical_sid = parsed_sid.hyphenated().to_string();
        let snippet = m
            .evidence
            .as_deref()
            .and_then(bounded_recall_snippet);
        let snippet_unavailable_reason = if snippet.is_some() {
            None
        } else {
            Some(truncate_chars(
                m.evidence_reason
                    .as_deref()
                    .unwrap_or("snippet_unavailable"),
                120,
            ))
        };
        let matched_role = m
            .matched_role
            .as_deref()
            .filter(|r| matches!(*r, "user" | "assistant"))
            .map(String::from);
        if m.retrieval_lanes.is_empty() {
            continue;
        }
        results.push(RecallSearchResult {
            ref_token,
            session_id: canonical_sid,
            project: m.project.as_deref().map(|s| truncate_chars(s, 200)),
            provider: m.provider.as_deref().map(|s| truncate_chars(s, 64)),
            started_at: m.started_at.as_deref().map(|s| truncate_chars(s, 64)),
            total_events: m.total_events.max(0),
            matched_role,
            matched_tool_name: m
                .matched_tool_name
                .as_deref()
                .map(|s| truncate_chars(s, 128)),
            snippet,
            snippet_unavailable_reason,
            matched_by: m.retrieval_lanes.clone(),
        });
    }
    results
}

/// Drop trailing recall cards until serialized JSON fits within `RECALL_SERIALIZED_RESPONSE_BYTES`.
pub fn fit_recall_search_response(mut resp: RecallResponse) -> RecallResponse {
    resp.total = resp.results.len();
    let mut dropped = 0usize;
    while serde_json::to_vec(&resp).map(|v| v.len()).unwrap_or(usize::MAX)
        > RECALL_SERIALIZED_RESPONSE_BYTES
        && !resp.results.is_empty()
    {
        resp.results.pop();
        resp.total = resp.results.len();
        dropped += 1;
    }
    if dropped > 0 {
        tracing::warn!(
            dropped,
            "Dropped trailing recall cards to enforce serialized response ceiling"
        );
    }
    resp
}

// ---------------------------------------------------------------------------
// Query parameter validation
// ---------------------------------------------------------------------------

fn parse_bool_param(raw: &str, name: &str) -> Result<bool, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "t" | "yes" | "y" | "on" => Ok(true),
        "0" | "false" | "f" | "no" | "n" | "off" => Ok(false),
        _ => Err(format!("{name} must be a boolean")),
    }
}

fn parse_recall_query_params(
    raw_pairs: &[(String, String)],
) -> Result<RecallQueryParams, (StatusCode, Value)> {
    const ALLOWED: &[&str] = &[
        "query",
        "project",
        "provider",
        "include_test",
        "since_days",
        "max_results",
        "include_automation",
        "mode",
    ];
    let mut unknown: BTreeSet<String> = BTreeSet::new();
    let mut map: HashMap<&str, &str> = HashMap::new();
    for (k, v) in raw_pairs {
        if !ALLOWED.contains(&k.as_str()) {
            unknown.insert(k.clone());
        } else {
            map.insert(k.as_str(), v.as_str());
        }
    }
    if !unknown.is_empty() {
        let params_list: Vec<String> = unknown.into_iter().collect();
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            json!({
                "detail": {
                    "code": "unknown_query_parameters",
                    "message": "Recall request contains unsupported query parameters.",
                    "parameters": params_list,
                }
            }),
        ));
    }

    let Some(query) = map.get("query").map(|s| (*s).to_string()) else {
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            json!({"detail": "query parameter is required"}),
        ));
    };

    let project = map
        .get("project")
        .map(|s| (*s).to_string())
        .filter(|s| !s.is_empty());
    let provider = map
        .get("provider")
        .map(|s| (*s).to_string())
        .filter(|s| !s.is_empty());

    let include_test = match map.get("include_test") {
        None => false,
        Some(raw) => parse_bool_param(raw, "include_test")
            .map_err(|msg| (StatusCode::UNPROCESSABLE_ENTITY, json!({"detail": msg})))?,
    };
    let include_automation = match map.get("include_automation") {
        None => false,
        Some(raw) => parse_bool_param(raw, "include_automation")
            .map_err(|msg| (StatusCode::UNPROCESSABLE_ENTITY, json!({"detail": msg})))?,
    };
    let since_days = match map.get("since_days") {
        None | Some(&"") => None,
        Some(raw) => match raw.trim().parse::<i64>() {
            Ok(v) if (1..=3650).contains(&v) => Some(v),
            _ => {
                return Err((
                    StatusCode::UNPROCESSABLE_ENTITY,
                    json!({"detail": "since_days must be an integer between 1 and 3650"}),
                ));
            }
        },
    };
    let max_results = match map.get("max_results") {
        None | Some(&"") => 5,
        Some(raw) => match raw.trim().parse::<usize>() {
            Ok(v) if (1..=RECALL_SEARCH_RESULT_LIMIT).contains(&v) => v,
            _ => {
                return Err((
                    StatusCode::UNPROCESSABLE_ENTITY,
                    json!({
                        "detail": format!(
                            "max_results must be an integer between 1 and {RECALL_SEARCH_RESULT_LIMIT}"
                        )
                    }),
                ));
            }
        },
    };
    let mode = match map.get("mode").map(|s| s.trim()) {
        None | Some("") | Some("auto") => RecallMode::Auto,
        Some("lexical") => RecallMode::Lexical,
        Some("semantic") => RecallMode::Semantic,
        Some(_) => {
            return Err((
                StatusCode::UNPROCESSABLE_ENTITY,
                json!({"detail": "mode must be one of: auto, lexical, semantic"}),
            ));
        }
    };

    Ok(RecallQueryParams {
        query,
        project,
        provider,
        include_test,
        since_days,
        max_results,
        include_automation,
        mode,
    })
}

// ---------------------------------------------------------------------------
// Catalog & Search RPC helpers
// ---------------------------------------------------------------------------

fn parse_projector_coverage(val: &Value) -> Result<ProjectorCoverage, &'static str> {
    let lag_count = val
        .get("lag_count")
        .and_then(Value::as_i64)
        .filter(|&n| n >= 0)
        .ok_or("invalid lag_count")?;
    let indexed_through = val
        .get("indexed_through")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
        .ok_or("invalid indexed_through")?;
    let commit_seq = val
        .get("commit_seq")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
        .ok_or("invalid commit_seq")?;
    let oldest_lag_at = val.get("oldest_lag_at").and_then(Value::as_str);
    let oldest_lag_seconds = val
        .get("oldest_lag_seconds")
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite() && *v >= 0.0);

    if lag_count == 0 {
        if oldest_lag_at.is_some() || oldest_lag_seconds.is_some() {
            return Err("zero projector lag cannot have oldest lag");
        }
        if indexed_through != commit_seq {
            return Err("zero projector lag requires current watermark");
        }
    } else if oldest_lag_at.is_none() || oldest_lag_seconds.is_none() {
        return Err("nonzero projector lag requires oldest age");
    }

    let store_binding = match val.get("store_binding") {
        None | Some(Value::Null) => None,
        Some(obj) => {
            let sid = obj
                .get("store_id")
                .and_then(Value::as_str)
                .ok_or("invalid store_id")?;
            let parsed = Uuid::parse_str(sid).map_err(|_| "store_id must be UUID")?;
            if parsed.hyphenated().to_string() != sid {
                return Err("store_id must be canonical UUID");
            }
            let sg = obj
                .get("schema_generation")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .ok_or("invalid schema_generation")?;
            Some(ProjectorStoreBinding {
                store_id: sid.to_string(),
                schema_generation: sg.to_string(),
            })
        }
    };

    Ok(ProjectorCoverage {
        store_binding,
        lag_count,
        oldest_lag_seconds,
    })
}

async fn require_embedding_projection_coverage(
    state: &AppState,
    projector: &str,
    timeout: Duration,
) -> Result<ProjectorCoverage, LaneError> {
    let raw = tokio::time::timeout(timeout, state.catalog.read_projector_coverage(projector))
        .await
    .map_err(|_| LaneError {
        status_code: StatusCode::SERVICE_UNAVAILABLE,
        code: "coverage_status_unavailable".to_string(),
        message: "Embedding coverage status is unavailable.".to_string(),
        reason: Some("catalogd_timeout".to_string()),
        retry_after: None,
    })?
    .map_err(|err| LaneError {
        status_code: StatusCode::SERVICE_UNAVAILABLE,
        code: "coverage_status_unavailable".to_string(),
        message: "Embedding coverage status is unavailable.".to_string(),
        reason: Some(err.code),
        retry_after: None,
    })?;

    let coverage = parse_projector_coverage(&raw).map_err(|_| LaneError {
        status_code: StatusCode::SERVICE_UNAVAILABLE,
        code: "coverage_status_unavailable".to_string(),
        message: "Embedding coverage status is malformed.".to_string(),
        reason: Some("invalid_catalog_response".to_string()),
        retry_after: None,
    })?;

    if coverage.store_binding.is_none() {
        return Err(LaneError {
            status_code: StatusCode::SERVICE_UNAVAILABLE,
            code: "embedding_coverage_unproven".to_string(),
            message: "No derived store is bound for the embedding corpus.".to_string(),
            reason: Some("store_binding_missing".to_string()),
            retry_after: None,
        });
    }
    Ok(coverage)
}

async fn read_projection_coverage_best_effort(
    state: &AppState,
    projector: &str,
    timeout: Duration,
) -> Option<ProjectorCoverage> {
    let raw = tokio::time::timeout(timeout, state.catalog.read_projector_coverage(projector))
        .await
        .ok()?
        .ok()?;
    parse_projector_coverage(&raw).ok()
}

async fn read_lexical_coverage_summary(
    state: &AppState,
    owner_id: i64,
) -> Option<RecallCoverageSummary> {
    let timeout = Duration::from_millis(1500);
    let search_cov = tokio::time::timeout(
        timeout,
        state
            .search
            .call("search.coverage.v2", json!({ "owner_id": owner_id.to_string() })),
    )
    .await
    .ok()
    .and_then(Result::ok);

    let proj_cov = read_projection_coverage_best_effort(state, "search-v2", timeout).await;

    if let (Some(sc), Some(pc)) = (search_cov, proj_cov.as_ref()) {
        if let Some(indexed) = sc
            .get("indexed_sessions")
            .and_then(Value::as_i64)
            .filter(|&n| n >= 0)
        {
            let complete = pc.lag_count == 0;
            return Some(RecallCoverageSummary {
                complete,
                lagging_sessions: pc.lag_count,
                indexed_sessions: Some(indexed),
                expected_sessions: Some(indexed + pc.lag_count),
                unpublished_sessions: pc.lag_count,
                oldest_lag_seconds: if complete {
                    None
                } else {
                    Some(pc.oldest_lag_seconds.unwrap_or(0.0))
                },
            });
        }
    }

    proj_cov.map(|pc| RecallCoverageSummary {
        complete: pc.lag_count == 0,
        lagging_sessions: pc.lag_count,
        indexed_sessions: None,
        expected_sessions: None,
        unpublished_sessions: pc.lag_count,
        oldest_lag_seconds: pc.oldest_lag_seconds,
    })
}

// ---------------------------------------------------------------------------
// Lexical & Dense lane execution
// ---------------------------------------------------------------------------

async fn run_lexical_lane(
    state: &AppState,
    owner_id: i64,
    params: &RecallQueryParams,
    candidate_depth: usize,
    timeout: Duration,
) -> Result<LexicalRecallResult, LaneError> {
    let lexical_q = recall_lexical_query(&params.query);
    if lexical_q.len() > SEARCH_QUERY_MAX_BYTES {
        return Err(LaneError {
            status_code: StatusCode::UNPROCESSABLE_ENTITY,
            code: "search_query_too_long".to_string(),
            message: format!("Search text is limited to {SEARCH_QUERY_MAX_BYTES} bytes."),
            reason: None,
            retry_after: None,
        });
    }
    if !lexical_q.chars().any(is_word_char) {
        return Ok(LexicalRecallResult {
            matches: Vec::new(),
            cut_short: None,
        });
    }
    // Unavailability is never an empty page: an empty result reads as "no match".
    // searchd is down for about 12 s per deploy, so this is a retryable 503 with
    // `Retry-After`, and the recall eval retries such a query once.
    if !state.search.is_enabled() {
        return Err(LaneError {
            status_code: StatusCode::SERVICE_UNAVAILABLE,
            code: "search_unavailable".to_string(),
            message: "The derived search index is unavailable.".to_string(),
            reason: None,
            retry_after: Some("5"),
        });
    }

    let window_start_us = params
        .since_days
        .map(|d| (Utc::now() - chrono::Duration::days(d)).timestamp_micros());

    let rpc_params = json!({
        "owner_id": owner_id.to_string(),
        "query": lexical_q,
        "project": params.project,
        "provider": params.provider,
        "environment": Value::Null,
        "device_id": Value::Null,
        "window_start_us": window_start_us,
        "window_end_us": Value::Null,
        "limit": candidate_depth.clamp(1, 200),
        "include_snippets": false,
        "include_origin_hidden": params.include_automation,
        "include_test": params.include_test,
    });

    let result = tokio::time::timeout(timeout, state.search.call("search.query.v2", rpc_params))
        .await
        .map_err(|_| LaneError {
            status_code: StatusCode::SERVICE_UNAVAILABLE,
            code: "search_unavailable".to_string(),
            message: "The derived search index is unavailable.".to_string(),
            reason: Some("deadline_exceeded".to_string()),
            retry_after: Some("5"),
        })?
        .map_err(|err| LaneError {
            status_code: StatusCode::SERVICE_UNAVAILABLE,
            code: "search_unavailable".to_string(),
            message: "The derived search index is unavailable.".to_string(),
            reason: Some(err.code().to_string()),
            retry_after: Some("5"),
        })?;

    let cut_short = if result.get("walk_stop").and_then(Value::as_str) == Some("deadline") {
        let examined = result
            .get("candidates_examined")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        Some(RecallLaneFailure {
            lane: "lexical".to_string(),
            status_code: StatusCode::SERVICE_UNAVAILABLE.as_u16(),
            code: SEARCH_CUT_SHORT_CODE.to_string(),
            message: SEARCH_CUT_SHORT_MESSAGE.to_string(),
            reason: Some(format!("stopped after {examined} matches, newest first")),
        })
    } else {
        None
    };

    let empty = Vec::new();
    let rows = result
        .get("results")
        .and_then(Value::as_array)
        .unwrap_or(&empty);

    let mut matches = Vec::with_capacity(rows.len().min(candidate_depth));
    let mut seen = HashSet::new();
    for row in rows {
        let Some(sid) = row
            .get("session_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        if !seen.insert(sid.to_string()) {
            continue;
        }
        let row_env = row
            .get("environment")
            .and_then(Value::as_str)
            .unwrap_or("");
        if !params.include_test && matches!(row_env, "test" | "e2e") {
            continue;
        }
        if !params.include_automation && row_env == "automation" {
            continue;
        }
        let rank = row.get("rank").and_then(Value::as_f64).unwrap_or(0.0);
        let title_match = row
            .get("title_match")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let snippet = row
            .get("content_snippet")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                row.get("tool_output_snippet")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
            })
            .map(String::from);

        matches.push(RecallMatch {
            session_id: sid.to_string(),
            project: row
                .get("project")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(String::from),
            provider: row
                .get("provider")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(String::from),
            started_at: row
                .get("started_at")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(String::from),
            chunk_index: row
                .get("record_ordinal")
                .and_then(Value::as_i64)
                .unwrap_or(0),
            score: lexical_match_score(rank, title_match),
            evidence: snippet,
            retrieval_lanes: Vec::new(),
            lane_ranks: BTreeMap::new(),
            event_index_start: None,
            event_index_end: None,
            total_events: row.get("event_count").and_then(Value::as_i64).unwrap_or(0),
            matched_role: None,
            matched_tool_name: None,
            match_event_id: row.get("search_event_id").and_then(Value::as_i64),
            generation_id: row
                .get("generation_id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(String::from),
            source_object_id: row
                .get("source_object_id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(String::from),
            record_ordinal: row.get("record_ordinal").and_then(Value::as_i64),
            evidence_status: "unavailable".to_string(),
            evidence_reason: None,
            start_order_time_us: None,
        });
        if matches.len() >= candidate_depth {
            break;
        }
    }

    Ok(LexicalRecallResult { matches, cut_short })
}

async fn run_dense_lane(
    state: &AppState,
    owner_id: i64,
    params: &RecallQueryParams,
    max_results: usize,
    timeout: Duration,
) -> Result<DenseRecallResult, LaneError> {
    if timeout.is_zero() {
        return Err(LaneError {
            status_code: StatusCode::SERVICE_UNAVAILABLE,
            code: "dense_timed_out".to_string(),
            message: "Dense recall had no execution budget.".to_string(),
            reason: None,
            retry_after: None,
        });
    }
    if params.query.is_empty() {
        return Err(LaneError {
            status_code: StatusCode::BAD_REQUEST,
            code: "invalid_dense_request".to_string(),
            message: "Dense recall requires an owner and query.".to_string(),
            reason: None,
            retry_after: None,
        });
    }
    if !state.search.is_enabled() {
        return Err(LaneError {
            status_code: StatusCode::SERVICE_UNAVAILABLE,
            code: "searchd_unavailable".to_string(),
            message: "The resident dense index is unavailable.".to_string(),
            reason: None,
            retry_after: None,
        });
    }

    let embedder = &state.host.embedder;
    let projector_id = embedder.projector_id().to_string();

    let inner = async {
        let q_slice = [params.query.clone()];
        let (embed_res, cov_res) = tokio::join!(
            embedder.embed_queries(&q_slice),
            require_embedding_projection_coverage(state, &projector_id, timeout)
        );
        let query_vecs = embed_res.map_err(|err| match err {
            EmbedderError::InvalidInput(msg) => LaneError {
                status_code: StatusCode::BAD_REQUEST,
                code: "invalid_dense_request".to_string(),
                message: msg,
                reason: None,
                retry_after: None,
            },
            other => {
                tracing::error!(error = %other, "Dense recall unavailable: embedder failed");
                LaneError {
                    status_code: StatusCode::SERVICE_UNAVAILABLE,
                    code: "embedder_unavailable".to_string(),
                    message: "The local embedding model is not loaded.".to_string(),
                    reason: Some(other.to_string()),
                    retry_after: None,
                }
            }
        })?;
        let mut catalog_coverage = cov_res?;

        let Some(query_vec) = query_vecs.first() else {
            return Err(LaneError {
                status_code: StatusCode::SERVICE_UNAVAILABLE,
                code: "embedder_unavailable".to_string(),
                message: "The local embedding model is not loaded.".to_string(),
                reason: Some("empty embedding response".to_string()),
                retry_after: None,
            });
        };

        let mut exclude_envs: Vec<String> = Vec::new();
        if !params.include_test {
            exclude_envs.push("test".to_string());
            exclude_envs.push("e2e".to_string());
        }
        if !params.include_automation {
            exclude_envs.push("automation".to_string());
        }
        let since_iso = params
            .since_days
            .map(|d| (Utc::now() - chrono::Duration::days(d)).to_rfc3339());
        let owner_id_str = owner_id.to_string();

        let dense_payload = state
            .search
            .dense_search_direct(DenseSearchParams {
                model: embedder.model_name(),
                dims: embedder.dims(),
                query_vec,
                owner_id: &owner_id_str,
                device_id: None,
                project: params.project.as_deref(),
                provider: params.provider.as_deref(),
                environment: None,
                exclude_environments: if exclude_envs.is_empty() {
                    None
                } else {
                    Some(exclude_envs.as_slice())
                },
                since_iso: since_iso.as_deref(),
                include_origin_hidden: params.include_automation,
                include_test: params.include_test,
                limit: (max_results.saturating_mul(3)).clamp(1, 200),
            })
            .await
            .map_err(|err| LaneError {
                status_code: StatusCode::SERVICE_UNAVAILABLE,
                code: err.code().to_string(),
                message: "The resident dense index is unavailable.".to_string(),
                reason: None,
                retry_after: None,
            })?;

        let cov_val = dense_payload.get("coverage").ok_or_else(|| LaneError {
            status_code: StatusCode::SERVICE_UNAVAILABLE,
            code: "embedding_coverage_incomplete".to_string(),
            message: "The active embedding corpus is incomplete.".to_string(),
            reason: Some("missing_resident_coverage".to_string()),
            retry_after: None,
        })?;

        let integrity_ready = cov_val
            .get("integrity_ready")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let invalid_vectors = cov_val
            .get("invalid_vectors")
            .and_then(Value::as_u64)
            .unwrap_or(1);
        let unnormalized_vectors = cov_val
            .get("unnormalized_vectors")
            .and_then(Value::as_u64)
            .unwrap_or(1);
        let unlocatable_episodes = cov_val
            .get("unlocatable_episodes")
            .and_then(Value::as_u64)
            .unwrap_or(1);
        let episode_count_mismatches = cov_val
            .get("episode_count_mismatches")
            .and_then(Value::as_u64)
            .unwrap_or(1);
        if !integrity_ready
            || invalid_vectors != 0
            || unnormalized_vectors != 0
            || unlocatable_episodes != 0
            || episode_count_mismatches != 0
        {
            return Err(LaneError {
                status_code: StatusCode::SERVICE_UNAVAILABLE,
                code: "embedding_coverage_incomplete".to_string(),
                message: "The active embedding corpus is incomplete.".to_string(),
                reason: Some("resident_integrity_check_failed".to_string()),
                retry_after: None,
            });
        }

        let resident_stale = cov_val
            .get("stale")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if resident_stale {
            catalog_coverage =
                require_embedding_projection_coverage(state, &projector_id, timeout).await?;
        }

        let store_id = dense_payload
            .get("store_id")
            .and_then(Value::as_str)
            .unwrap_or("");
        let schema_generation = dense_payload
            .get("schema_generation")
            .and_then(Value::as_str)
            .unwrap_or("");
        let binding = catalog_coverage.store_binding.as_ref().ok_or_else(|| LaneError {
            status_code: StatusCode::SERVICE_UNAVAILABLE,
            code: "embedding_coverage_incomplete".to_string(),
            message: "The active embedding corpus is incomplete.".to_string(),
            reason: Some("store_binding_mismatch".to_string()),
            retry_after: None,
        })?;
        if store_id != binding.store_id || schema_generation != binding.schema_generation {
            return Err(LaneError {
                status_code: StatusCode::SERVICE_UNAVAILABLE,
                code: "embedding_coverage_incomplete".to_string(),
                message: "The active embedding corpus is incomplete.".to_string(),
                reason: Some("store_binding_mismatch".to_string()),
                retry_after: None,
            });
        }

        let empty = Vec::new();
        let raw_results = dense_payload
            .get("results")
            .and_then(Value::as_array)
            .unwrap_or(&empty);
        let mut matches = Vec::with_capacity(raw_results.len().min(max_results));
        let mut seen = HashSet::new();
        for row in raw_results {
            let Some(sid) = row
                .get("session_id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            if !seen.insert(sid.to_string()) {
                continue;
            }
            let Some(gen_id) = row
                .get("generation_id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            let score = row.get("score").and_then(Value::as_f64).unwrap_or(0.0);
            if !score.is_finite() {
                continue;
            }
            matches.push(RecallMatch {
                session_id: sid.to_string(),
                project: row
                    .get("project")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(String::from),
                provider: row
                    .get("provider")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(String::from),
                started_at: row
                    .get("started_at")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(String::from),
                chunk_index: row
                    .get("episode_ordinal")
                    .and_then(Value::as_i64)
                    .unwrap_or(0),
                score,
                evidence: None,
                retrieval_lanes: Vec::new(),
                lane_ranks: BTreeMap::new(),
                event_index_start: row.get("event_index_start").and_then(Value::as_i64),
                event_index_end: row.get("event_index_end").and_then(Value::as_i64),
                total_events: 0,
                matched_role: None,
                matched_tool_name: None,
                match_event_id: None,
                generation_id: Some(gen_id.to_string()),
                source_object_id: None,
                record_ordinal: None,
                evidence_status: "unavailable".to_string(),
                evidence_reason: None,
                start_order_time_us: row.get("start_order_time_us").and_then(Value::as_i64),
            });
            if matches.len() >= max_results {
                break;
            }
        }

        let unpublished = cov_val
            .get("unpublished_sessions")
            .and_then(Value::as_i64)
            .unwrap_or(0)
            .max(0);
        let coverage = RecallCoverageSummary {
            complete: catalog_coverage.lag_count == 0,
            lagging_sessions: catalog_coverage.lag_count,
            indexed_sessions: None,
            expected_sessions: None,
            unpublished_sessions: unpublished,
            oldest_lag_seconds: catalog_coverage.oldest_lag_seconds,
        };
        Ok(DenseRecallResult { matches, coverage })
    };

    match tokio::time::timeout(timeout, inner).await {
        Ok(res) => res,
        Err(_) => {
            tracing::warn!(
                timeout_secs = timeout.as_secs_f64(),
                "Dense recall exceeded its execution budget"
            );
            Err(LaneError {
                status_code: StatusCode::SERVICE_UNAVAILABLE,
                code: "dense_timed_out".to_string(),
                message: "Dense recall exceeded its execution budget.".to_string(),
                reason: None,
                retry_after: None,
            })
        }
    }
}

// ---------------------------------------------------------------------------
// Anchor hydration (single-batch in-process reader pass)
// ---------------------------------------------------------------------------

fn apply_hydrated_context(
    m: &mut RecallMatch,
    raw: Result<Value, crate::search_backend::SearchBackendError>,
) {
    let raw = match raw {
        Ok(v) => v,
        Err(_) => {
            m.evidence_status = "partial".to_string();
            m.evidence_reason = Some("search_evidence_unavailable".to_string());
            return;
        }
    };

    let anchor_event_id = raw.get("anchor_event_id").and_then(Value::as_i64);
    if let Some(aid) = anchor_event_id {
        m.match_event_id = Some(aid);
    }
    if let Some(te) = raw.get("total_events").and_then(Value::as_i64) {
        m.total_events = te;
    }

    let context_arr = raw
        .get("context")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let target_event_id = m.match_event_id.or(anchor_event_id);
    let anchor_turn = target_event_id.and_then(|aid| {
        context_arr
            .iter()
            .find(|t| t.get("search_event_id").and_then(Value::as_i64) == Some(aid))
    });
    if let Some(anchor) = anchor_turn {
        m.matched_role = anchor
            .get("role")
            .and_then(Value::as_str)
            .map(String::from);
        m.matched_tool_name = anchor
            .get("tool_name")
            .and_then(Value::as_str)
            .map(String::from);
    }

    let reported_status = raw
        .get("evidence_status")
        .and_then(Value::as_str)
        .unwrap_or("unavailable");
    m.evidence_status = reported_status.to_string();
    m.evidence_reason = raw
        .get("evidence_reason")
        .and_then(Value::as_str)
        .map(String::from);

    if m.evidence.is_none() {
        let excerpt = if target_event_id.is_some() {
            anchor_turn
                .and_then(|t| t.get("content_text").and_then(Value::as_str))
                .map(str::trim)
                .filter(|s| !s.is_empty())
        } else {
            m.start_order_time_us.and_then(|start_us| {
                context_arr.iter().find_map(|t| {
                    let order_us = t.get("order_time_us").and_then(Value::as_i64)?;
                    if order_us < start_us {
                        return None;
                    }
                    t.get("content_text")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                })
            })
        };
        if let Some(text) = excerpt {
            m.evidence = Some(truncate_chars(text, RECALL_SEARCH_SNIPPET_BYTES));
        }
    }

    if m.evidence.as_deref().is_some_and(|s| !s.is_empty()) {
        m.evidence_status = "not_requested".to_string();
        m.evidence_reason = None;
    }
}

async fn hydrate_recall_matches_batch(
    state: &AppState,
    owner_id: i64,
    matches: &mut [RecallMatch],
    query: &str,
    timeout: Duration,
) {
    let owner_str = owner_id.to_string();
    let lexical_query = recall_lexical_query(query);
    let mut batch_indices: Vec<usize> = Vec::with_capacity(matches.len());
    let mut batch_items: Vec<RecallContextBatchItem> = Vec::with_capacity(matches.len());

    for (idx, m) in matches.iter_mut().enumerate() {
        let Some(ref gen_id) = m.generation_id else {
            m.evidence_status = "unavailable".to_string();
            m.evidence_reason = Some("search_hit_missing_locator".to_string());
            continue;
        };
        if m.match_event_id.is_none() && m.start_order_time_us.is_none() {
            m.evidence_status = "unavailable".to_string();
            m.evidence_reason = Some("search_hit_missing_locator".to_string());
            continue;
        }
        let (search_event_id, start_order_time_us) = if let Some(ev_id) = m.match_event_id {
            (Some(ev_id), None)
        } else {
            (None, m.start_order_time_us)
        };
        batch_indices.push(idx);
        batch_items.push(RecallContextBatchItem {
            owner_id: owner_str.clone(),
            session_id: m.session_id.clone(),
            generation_id: gen_id.clone(),
            search_event_id,
            start_order_time_us,
            before_turns: 0,
            after_turns: 0,
            max_content_bytes: RECALL_SEARCH_SNIPPET_BYTES,
            preview_query: search_event_id.map(|_| lexical_query.clone()),
        });
    }

    if batch_items.is_empty() {
        return;
    }

    let results = state.search.recall_context_batch(batch_items, timeout).await;
    for (idx, res) in batch_indices.into_iter().zip(results) {
        apply_hydrated_context(&mut matches[idx], res);
    }
}

// ---------------------------------------------------------------------------
// Core recall handler execution (shared between /api/agents/recall & /api/timeline/recall)
// ---------------------------------------------------------------------------

fn remaining_budget(started: Instant) -> Duration {
    let rem = (RECALL_ROUTE_TIMEOUT_SECONDS - started.elapsed().as_secs_f64() - 0.1).max(0.05);
    Duration::from_secs_f64(rem)
}

fn discovery_budget(started: Instant) -> Duration {
    let rem = remaining_budget(started).as_secs_f64();
    Duration::from_secs_f64((rem - HYDRATION_RESERVED_SECONDS).max(0.05))
}

fn apply_recall_headers(
    resp: &mut Response,
    state: &AppState,
    include_dense: bool,
    lexical_ms: Option<f64>,
    dense_ms: Option<f64>,
    hydrate_ms: f64,
    total_ms: f64,
) {
    let headers = resp.headers_mut();
    let commit = state.host.build_info.commit.trim();
    if !commit.is_empty() && commit != "unknown" {
        if let Ok(hv) = HeaderValue::from_str(commit) {
            headers.insert(HeaderName::from_static("x-longhouse-commit"), hv);
        }
    }
    if include_dense {
        let emb = &state.host.embedder;
        if let Ok(hv) = HeaderValue::from_str(emb.model_name()) {
            headers.insert(HeaderName::from_static("x-recall-embedding-model"), hv);
        }
        if let Ok(hv) = HeaderValue::from_str(&emb.dims().to_string()) {
            headers.insert(HeaderName::from_static("x-recall-embedding-dims"), hv);
        }
        if let Ok(hv) = HeaderValue::from_str(emb.artifact_revision()) {
            headers.insert(HeaderName::from_static("x-recall-embedding-revision"), hv);
        }
        if let Ok(hv) = HeaderValue::from_str(emb.projector_id()) {
            headers.insert(HeaderName::from_static("x-recall-projector"), hv);
        }
    }

    let mut timing_parts = Vec::with_capacity(4);
    if let Some(ms) = lexical_ms {
        timing_parts.push(format!("lexical;dur={ms:.1}"));
    }
    if let Some(ms) = dense_ms {
        timing_parts.push(format!("dense;dur={ms:.1}"));
    }
    timing_parts.push(format!("hydrate;dur={hydrate_ms:.1}"));
    timing_parts.push(format!("total;dur={total_ms:.1}"));
    if let Ok(hv) = HeaderValue::from_str(&timing_parts.join(", ")) {
        headers.insert(HeaderName::from_static("server-timing"), hv);
    }
}

async fn execute_recall_for_owner(
    state: &AppState,
    owner_id: i64,
    raw_pairs: &[(String, String)],
) -> Response {
    let handler_started = Instant::now();
    let mut params = match parse_recall_query_params(raw_pairs) {
        Ok(p) => p,
        Err((code, body)) => return (code, Json(body)).into_response(),
    };

    if !state.host.embedder.is_configured() {
        if params.mode == RecallMode::Semantic {
            return (StatusCode::BAD_REQUEST, Json(json!({"detail": {
                "code": "semantic_search_disabled",
                "message": "Semantic search is disabled. Use auto or lexical search."
            }}))).into_response();
        }
        params.mode = RecallMode::Lexical;
    }

    let candidate_depth = (params.max_results * CANDIDATE_DEPTH_FACTOR)
        .max(params.max_results)
        .min(200);
    let discovery_deadline = discovery_budget(handler_started);

    let mut degraded: Vec<RecallLaneFailure> = Vec::new();
    let mut partial: Vec<RecallLaneFailure> = Vec::new();
    let mut lexical_ms: Option<f64> = None;
    let mut dense_ms: Option<f64> = None;
    let dense_coverage: Option<RecallCoverageSummary>;
    let lanes: Vec<String>;
    let mut matches: Vec<RecallMatch>;

    match params.mode {
        RecallMode::Lexical => {
            let t0 = Instant::now();
            let res =
                run_lexical_lane(state, owner_id, &params, candidate_depth, discovery_deadline)
                    .await;
            lexical_ms = Some(t0.elapsed().as_secs_f64() * 1000.0);
            let lex = match res {
                Ok(l) => l,
                Err(err) => return err.into_http_response(),
            };
            if let Some(note) = lex.cut_short {
                partial.push(note);
            }
            matches = rank_single_lane(lex.matches, params.max_results, "lexical");
            lanes = vec!["lexical".to_string()];
            dense_coverage = None;
        }
        RecallMode::Semantic => {
            let t0 = Instant::now();
            let res =
                run_dense_lane(state, owner_id, &params, candidate_depth, discovery_deadline).await;
            dense_ms = Some(t0.elapsed().as_secs_f64() * 1000.0);
            let dense = match res {
                Ok(d) => d,
                Err(err) => return err.into_http_response(),
            };
            matches = rank_single_lane(dense.matches, params.max_results, "dense");
            lanes = vec!["dense".to_string()];
            dense_coverage = Some(dense.coverage);
        }
        RecallMode::Auto => {
            let lex_fut = async {
                let t0 = Instant::now();
                let res =
                    run_lexical_lane(state, owner_id, &params, candidate_depth, discovery_deadline)
                        .await;
                (res, t0.elapsed().as_secs_f64() * 1000.0)
            };
            let dense_fut = async {
                let t0 = Instant::now();
                let res =
                    run_dense_lane(state, owner_id, &params, candidate_depth, discovery_deadline)
                        .await;
                (res, t0.elapsed().as_secs_f64() * 1000.0)
            };
            let ((lex_res, l_ms), (dense_res, d_ms)) = tokio::join!(lex_fut, dense_fut);
            lexical_ms = Some(l_ms);
            dense_ms = Some(d_ms);

            match (lex_res, dense_res) {
                (Err(lex_err), Err(_dense_err)) => {
                    // Both lanes failed: surface the lexical fault directly.
                    return lex_err.into_http_response();
                }
                (Ok(lex), Ok(dense)) => {
                    if let Some(note) = lex.cut_short {
                        partial.push(note);
                    }
                    lanes = vec!["lexical".to_string(), "dense".to_string()];
                    matches =
                        rrf_merge_recall_matches(lex.matches, dense.matches, params.max_results);
                    dense_coverage = Some(dense.coverage);
                }
                (Ok(lex), Err(dense_err)) => {
                    tracing::warn!(code = %dense_err.code, "Recall dense lane degraded");
                    degraded.push(dense_err.into_lane_failure("dense"));
                    if let Some(note) = lex.cut_short {
                        partial.push(note);
                    }
                    lanes = vec!["lexical".to_string()];
                    matches =
                        rrf_merge_recall_matches(lex.matches, Vec::new(), params.max_results);
                    dense_coverage = None;
                }
                (Err(lex_err), Ok(dense)) => {
                    tracing::warn!(code = %lex_err.code, "Recall lexical lane degraded");
                    degraded.push(lex_err.into_lane_failure("lexical"));
                    lanes = vec!["dense".to_string()];
                    matches =
                        rrf_merge_recall_matches(Vec::new(), dense.matches, params.max_results);
                    dense_coverage = Some(dense.coverage);
                }
            }
        }
    }

    // Hydrate after fusion in a single batch so every surviving card carries bounded anchor evidence.
    let hydrate_started = Instant::now();
    let hydrate_timeout = remaining_budget(handler_started);
    hydrate_recall_matches_batch(
        state,
        owner_id,
        &mut matches,
        &params.query,
        hydrate_timeout,
    )
    .await;
    let hydrate_ms = hydrate_started.elapsed().as_secs_f64() * 1000.0;

    finalize_recall_evidence(&mut matches);
    let results = project_recall_results(&matches);
    let include_dense = lanes.iter().any(|l| l == "dense");

    let (coverage, coverage_unavailable_reason) =
        if include_dense && params.mode == RecallMode::Semantic {
            (dense_coverage, None)
        } else {
            let cov = read_lexical_coverage_summary(state, owner_id).await;
            let reason = if cov.is_none() {
                Some("search_coverage_unavailable".to_string())
            } else {
                None
            };
            (cov, reason)
        };

    let response_payload = fit_recall_search_response(RecallResponse {
        total: results.len(),
        results,
        lanes,
        degraded,
        partial,
        coverage,
        coverage_unavailable_reason,
    });

    let total_ms = handler_started.elapsed().as_secs_f64() * 1000.0;
    let mut resp = (StatusCode::OK, Json(response_payload)).into_response();
    apply_recall_headers(
        &mut resp,
        state,
        include_dense,
        lexical_ms,
        dense_ms,
        hydrate_ms,
        total_ms,
    );
    resp
}

// ---------------------------------------------------------------------------
// Axum HTTP handlers
// ---------------------------------------------------------------------------

pub async fn agents_recall_handler(
    State(state): State<AppState>,
    Query(raw_pairs): Query<Vec<(String, String)>>,
    req: Request,
) -> Response {
    let principal = match verify_agents_caller(req.headers(), &state).await {
        Ok(p) => p,
        Err(AgentAuthError::Http(code, body)) => return (code, Json(body)).into_response(),
    };
    execute_recall_for_owner(&state, principal.owner_id, &raw_pairs).await
}

pub async fn timeline_recall_handler(
    State(state): State<AppState>,
    Query(raw_pairs): Query<Vec<(String, String)>>,
    req: Request,
) -> Response {
    if !state.utility.config.single_tenant && !state.utility.config.testing {
        return (
            StatusCode::NOT_IMPLEMENTED,
            Json(json!({"detail": "Multi-tenant agents API is not implemented"})),
        )
            .into_response();
    }
    let owner_id = match authorize_browser(req.headers(), &state).await {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    if let Err(resp) = crate::routes_utility::enforce_account_rate_limit(
        &state,
        "browser-search",
        owner_id,
        120,
        60,
    ) {
        return resp;
    }
    execute_recall_for_owner(&state, owner_id, &raw_pairs).await
}

pub async fn timeline_recall_context_handler(
    State(state): State<AppState>,
    Query(raw_params): Query<HashMap<String, String>>,
    req: Request,
) -> Response {
    if !state.utility.config.single_tenant && !state.utility.config.testing {
        return (
            StatusCode::NOT_IMPLEMENTED,
            Json(json!({"detail": "Multi-tenant agents API is not implemented"})),
        )
            .into_response();
    }
    let owner_id = match authorize_browser(req.headers(), &state).await {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    if let Err(resp) = crate::routes_utility::enforce_account_rate_limit(
        &state,
        "browser-search",
        owner_id,
        120,
        60,
    ) {
        return resp;
    }
    crate::routes_search::recall_context_for_owner(&state, owner_id, raw_params).await
}

// ---------------------------------------------------------------------------
// Unit tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use std::sync::Arc;

    use axum::body::{to_bytes, Body};
    use axum::http::Method;
    use futures_util::future::BoxFuture;
    use longhouse_search_core::episodes::{ACTIVE_EMBEDDING_DIMS, ACTIVE_EMBEDDING_MODEL};
    use longhouse_search_core::recall::decode_recall_ref;
    use sha2::{Digest, Sha256};
    use tower::ServiceExt;

    use crate::auth::AuthConfig;
    use crate::context::{
        CatalogConfig, HostContext, HostContextConfig, SearchConfig, TenantConfig, TenantContext,
    };
    use crate::embedder::{EmbedderBackend, EmbedderConfig, HostEmbedder};
    use crate::normalizer_pool::NormalizerPoolConfig;
    use crate::routes_health::BuildInfo;

    struct FixedVecBackend {
        vec: Vec<f32>,
    }

    impl EmbedderBackend for FixedVecBackend {
        fn mode(&self) -> &'static str {
            "mock"
        }

        fn is_ready(&self) -> bool {
            true
        }

        fn embed_queries<'a>(
            &'a self,
            texts: &'a [String],
        ) -> BoxFuture<'a, Result<Vec<Vec<f32>>, EmbedderError>> {
            Box::pin(async move { Ok(vec![self.vec.clone(); texts.len()]) })
        }

        fn embed_documents<'a>(
            &'a self,
            texts: &'a [String],
        ) -> BoxFuture<'a, Result<Vec<Vec<f32>>, EmbedderError>> {
            Box::pin(async move { Ok(vec![self.vec.clone(); texts.len()]) })
        }

        fn truncate_document<'a>(
            &'a self,
            text: &'a str,
        ) -> BoxFuture<'a, Result<(String, bool), EmbedderError>> {
            Box::pin(async move { Ok((text.to_string(), false)) })
        }
    }

    fn unit_basis_vec(dims: usize, hot_index: usize) -> Vec<f32> {
        let mut v = vec![0.0f32; dims];
        v[hot_index] = 1.0;
        v
    }

    fn vec_to_b64(v: &[f32]) -> String {
        let mut bytes = Vec::with_capacity(v.len() * 4);
        for &x in v {
            bytes.extend_from_slice(&x.to_le_bytes());
        }
        base64::engine::general_purpose::STANDARD.encode(bytes)
    }

    fn sample_match(sid: &str, score: f64, event_id: Option<i64>, start_us: Option<i64>) -> RecallMatch {
        RecallMatch {
            session_id: sid.to_string(),
            project: Some("longhouse".to_string()),
            provider: Some("claude".to_string()),
            started_at: Some("2026-12-14T12:00:00Z".to_string()),
            chunk_index: 0,
            score,
            evidence: Some(format!("evidence for {sid}")),
            retrieval_lanes: Vec::new(),
            lane_ranks: BTreeMap::new(),
            event_index_start: None,
            event_index_end: None,
            total_events: 4,
            matched_role: Some("assistant".to_string()),
            matched_tool_name: None,
            match_event_id: event_id,
            generation_id: Some("aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee".to_string()),
            source_object_id: None,
            record_ordinal: Some(0),
            evidence_status: "not_requested".to_string(),
            evidence_reason: None,
            start_order_time_us: start_us,
        }
    }

    #[test]
    fn recall_function_words_stay_sorted_for_binary_search() {
        assert!(RECALL_FUNCTION_WORDS.windows(2).all(|w| w[0] < w[1]));
    }

    #[test]
    fn stopword_stripping_matches_python_semantics() {
        assert_eq!(
            recall_lexical_query("how do I connect to the tablet"),
            "connect tablet"
        );
        // Single identifier passes through untouched.
        assert_eq!(recall_lexical_query("search_query_v2"), "search_query_v2");
        // Quoted phrase passes through untouched.
        assert_eq!(
            recall_lexical_query("\"how do I connect\""),
            "\"how do I connect\""
        );
        // All-stopword query passes through untouched.
        assert_eq!(recall_lexical_query("how do I do it"), "how do I do it");
        // Deduplicates case-insensitively while preserving first casing.
        assert_eq!(
            recall_lexical_query("Redis redis connection pool"),
            "Redis connection pool"
        );
    }

    #[test]
    fn recall_ref_encodes_compatible_with_search_core_decoder() {
        let sid = "11111111-2222-4333-8444-555555555555";
        let gid = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";

        let r0 = encode_recall_ref(sid, gid, Some(77), None).unwrap();
        let d0 = decode_recall_ref(&r0).unwrap();
        assert_eq!(d0.session_id, sid);
        assert_eq!(d0.generation_id, gid);
        assert_eq!(d0.search_event_id, Some(77));
        assert_eq!(d0.start_order_time_us, None);

        let r1 = encode_recall_ref(sid, gid, None, Some(1_700_000_000_000_000)).unwrap();
        let d1 = decode_recall_ref(&r1).unwrap();
        assert_eq!(d1.session_id, sid);
        assert_eq!(d1.generation_id, gid);
        assert_eq!(d1.search_event_id, None);
        assert_eq!(d1.start_order_time_us, Some(1_700_000_000_000_000));
    }

    #[test]
    fn hybrid_rrf_fusion_boosts_agreement_and_picks_better_rank_evidence() {
        let s1 = "11111111-1111-4111-8111-111111111111";
        let s2 = "22222222-2222-4222-8222-222222222222";
        let s3 = "33333333-3333-4333-8333-333333333333";

        let mut lex_s2 = sample_match(s2, 0.5, Some(10), None);
        lex_s2.evidence = Some("lexical rank 1 evidence".to_string());
        let mut dense_s2 = sample_match(s2, 0.99, None, Some(500));
        dense_s2.evidence = Some("dense rank 0 evidence".to_string());

        let lexical = vec![sample_match(s1, 0.9, Some(1), None), lex_s2];
        let semantic = vec![dense_s2, sample_match(s3, 0.8, None, Some(600))];

        // s2 is rank 1 in lexical (2/12 = 0.1667) + rank 0 in dense (1/11 = 0.0909) = 0.2576
        // s1 is rank 0 in lexical (2/11 = 0.1818)
        // s3 is rank 1 in dense (1/12 = 0.0833)
        let fused = rrf_merge_recall_matches(lexical, semantic, 5);
        assert_eq!(fused.len(), 3);
        assert_eq!(fused[0].session_id, s2);
        assert_eq!(fused[0].retrieval_lanes, vec!["lexical", "dense"]);
        // Dense had strictly better individual rank (0 vs 1), so dense copy wins for evidence.
        assert_eq!(fused[0].evidence.as_deref(), Some("dense rank 0 evidence"));
        assert_eq!(fused[1].session_id, s1);
        assert_eq!(fused[1].retrieval_lanes, vec!["lexical"]);
        assert_eq!(fused[2].session_id, s3);
        assert_eq!(fused[2].retrieval_lanes, vec!["dense"]);
    }

    #[test]
    fn bounded_snippet_and_serialized_ceiling_enforcement() {
        let noisy = format!("hello\x00\x07\tworld\n{}", "x".repeat(500));
        let snippet = bounded_recall_snippet(&noisy).unwrap();
        assert!(snippet.len() <= RECALL_SEARCH_SNIPPET_BYTES);
        assert!(snippet.ends_with(RECALL_SNIPPET_TRUNCATION_MARKER));
        assert!(!snippet.contains('\x00'));

        // Build >12 KiB RecallResponse and verify ceiling fitting trims trailing cards.
        let mut cards = Vec::new();
        for i in 0..40 {
            let sid = format!("11111111-1111-4111-8111-{i:012}");
            let gid = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";
            cards.push(RecallSearchResult {
                ref_token: encode_recall_ref(&sid, gid, Some((i + 1) as i64), None).unwrap(),
                session_id: sid,
                project: Some("project-long-name".to_string()),
                provider: Some("claude".to_string()),
                started_at: Some("2026-12-14T12:00:00Z".to_string()),
                total_events: 12,
                matched_role: Some("assistant".to_string()),
                matched_tool_name: None,
                snippet: Some("a".repeat(310)),
                snippet_unavailable_reason: None,
                matched_by: vec!["lexical".to_string()],
            });
        }
        let fitted = fit_recall_search_response(RecallResponse {
            total: cards.len(),
            results: cards,
            lanes: vec!["lexical".to_string()],
            degraded: Vec::new(),
            partial: Vec::new(),
            coverage: None,
            coverage_unavailable_reason: Some("search_coverage_unavailable".to_string()),
        });
        assert!(serde_json::to_vec(&fitted).unwrap().len() <= RECALL_SERIALIZED_RESPONSE_BYTES);
        assert_eq!(fitted.total, fitted.results.len());
        assert!(fitted.total < 40);
    }

    #[test]
    fn unknown_query_params_return_422_with_exact_code() {
        let pairs = vec![
            ("query".to_string(), "hello".to_string()),
            ("days_back".to_string(), "7".to_string()),
            ("limit".to_string(), "5".to_string()),
        ];
        let (code, body) = parse_recall_query_params(&pairs).unwrap_err();
        assert_eq!(code, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(body["detail"]["code"], "unknown_query_parameters");
        assert_eq!(body["detail"]["parameters"], json!(["days_back", "limit"]));
    }

    fn write_test_object_zst(objects_root: &Path, records: &[Value]) -> String {
        let payload = serde_json::to_vec(&json!({ "records": records })).unwrap();
        let compressed = zstd::encode_all(&payload[..], 1).unwrap();
        let mut hasher = Sha256::new();
        hasher.update(&compressed);
        let obj_id = format!("{:x}", hasher.finalize());
        let dir = objects_root.join("render").join("v2").join(&obj_id[..2]);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(format!("{obj_id}.zst")), &compressed).unwrap();
        obj_id
    }

    async fn seed_searchable_session(
        state: &AppState,
        session_id: &str,
        generation_id: &str,
        project: &str,
        user_text: &str,
        assistant_text: &str,
        embed_vec: Option<&[f32]>,
    ) {
        let base_us: i64 = 1_765_000_000_000_000;
        let records = vec![
            json!({
                "event_id": "ev-0",
                "record_ordinal": 0,
                "order_time_us": base_us,
                "source_position": 0,
                "event_subordinal": 0,
                "role": "user",
                "interaction_kind": "user_content",
                "content_text": user_text,
            }),
            json!({
                "event_id": "ev-1",
                "record_ordinal": 1,
                "order_time_us": base_us + 1_000_000,
                "source_position": 1,
                "event_subordinal": 0,
                "role": "assistant",
                "interaction_kind": "assistant_content",
                "content_text": assistant_text,
            }),
        ];
        let obj_id = write_test_object_zst(&state.objects_root, &records);

        state
            .search
            .call(
                "search.index.object.v2",
                json!({
                    "session_id": session_id,
                    "generation_id": generation_id,
                    "object_id": obj_id,
                    "desired_revision": "1",
                    "provider": "claude",
                    "machine_id": "dev-a",
                    "environment": "production",
                    "opaque_source_id": format!("src-{session_id}"),
                    "source_epoch": "epoch-1",
                    "records": records,
                }),
            )
            .await
            .unwrap();

        let obj_set_hash = longhouse_search_core::publish::object_set_hash(&[obj_id.clone()]);
        let pub_res = state
            .search
            .call(
                "search.index.publish.v2",
                json!({
                    "session_id": session_id,
                    "owner_id": "1",
                    "generation_id": generation_id,
                    "desired_revision": "1",
                    "object_count": 1,
                    "object_set_hash": obj_set_hash,
                    "event_count": 2,
                    "provider": "claude",
                    "project": project,
                    "environment": "production",
                    "device_id": "dev-a",
                    "started_at": "2026-12-14T12:00:00Z",
                    "hidden_from_default_timeline": false,
                    "origin_kind": "managed",
                    "test_scope_visible": false,
                    "user_hidden_from_timeline": false,
                    "source_commit_seq": 1,
                }),
            )
            .await
            .unwrap();
        assert_eq!(pub_res["published"], json!(true), "publish failed: {pub_res}");

        if let Some(vec) = embed_vec {
            let ping = state.search.call("search.ping.v2", json!({})).await.unwrap();
            let store_id = ping["store_id"].as_str().unwrap().to_string();
            let schema_gen = ping["schema_generation"].as_str().unwrap().to_string();

            state
                .search
                .call(
                    "search.embedding.write.v2",
                    json!({
                        "session_id": session_id,
                        "owner_id": "1",
                        "generation_id": generation_id,
                        "revision": "1",
                        "model": ACTIVE_EMBEDDING_MODEL,
                        "dims": ACTIVE_EMBEDDING_DIMS,
                        "complete": true,
                        "desired_episode_ordinals": [0],
                        "episodes": [{
                            "episode_ordinal": 0,
                            "event_index_start": 0,
                            "event_index_end": 1,
                            "start_order_time_us": base_us,
                            "content_hash": "a".repeat(64),
                            "embedding": vec_to_b64(vec),
                        }],
                        "reused_episodes": [],
                    }),
                )
                .await
                .unwrap();

            // Bind projector store in catalogd so coverage validation passes.
            let projector_id = state.host.embedder.projector_id().to_string();
            state
                .catalog
                .call(
                    "projector.store.bind.v2",
                    json!({
                        "projector": projector_id,
                        "store_id": store_id,
                        "schema_generation": schema_gen,
                        "observed_at": "2026-12-14T12:00:00Z",
                    }),
                )
                .await
                .unwrap();
        }
    }

    fn make_test_host(embedder: Arc<HostEmbedder>) -> Arc<HostContext> {
        let mut cfg = HostContextConfig {
            build_info: BuildInfo {
                version: "0.2.0-test".to_string(),
                commit: "deadbeef1234".to_string(),
                commit_short: "deadbeef".to_string(),
                dirty: false,
                built_at: "2026-12-14T12:00:00Z".to_string(),
                channel: "dev".to_string(),
            },
            frontend_dist_dir: None,
            static_dir: None,
            normalizer: NormalizerPoolConfig::default(),
            embedder: embedder.config().clone(),
        };
        cfg.embedder.remote_url = None;
        cfg.embedder.model_dir = None;
        let mut host = HostContext::new(cfg).unwrap();
        host.embedder = embedder;
        Arc::new(host)
    }

    fn make_tenant_cfg(root: &Path, tenant_id: &str) -> TenantConfig {
        let dir = root.join(tenant_id);
        std::fs::create_dir_all(&dir).unwrap();
        let objects_root = dir.join("objects-v2");
        std::fs::create_dir_all(&objects_root).unwrap();
        let data_dir = dir.join("data");
        std::fs::create_dir_all(&data_dir).unwrap();
        TenantConfig {
            shares_process: false,
            tenant_id: tenant_id.to_string(),
            stored_bytes_ceiling: 0,
            catalog: CatalogConfig::InProcess {
                database_path: dir.join("live.db"),
                runtime_boot_id: Some(format!("boot-{tenant_id}")),
                embedding_projector_id: None,
                writer_max_depth: 64,
                writer_derived_max_depth: 16,
                e2e_reset_enabled: false,
            },
            search: SearchConfig::InProcess {
                database_path: dir.join("search.db"),
                objects_root: objects_root.clone(),
                e2e_reset_enabled: false,
            },
            objects_root,
            data_dir,
            auth: AuthConfig {
                auth_disabled: true,
                jwt_secret: Some(["test", "jwt", tenant_id].join("-")),
                default_owner_id: 1,
                control_plane_auth: false,
            },
            agents_rate_limit_max_requests: 600,
            default_list_days_back: 14,
            internal_api_secret: Some(["test", "internal", tenant_id].join("-")),
            public_origin_configured: false,
            projectors: crate::projectors::ProjectorsConfig::default(),
            utility: crate::routes_utility::UtilityConfig::default(),
            auth_runtime: crate::routes_auth::AuthRuntimeConfig::default(),
            frontend: crate::routes_frontend::FrontendConfig::default(),
            storage: crate::routes_storage::StorageConfig::default(),
            client_ws_hub: crate::routes_streams::ClientWsHubConfig::default(),
        }
    }

    async fn get_json_with_headers(router: &Router, uri: &str) -> (StatusCode, HeaderMap, Value) {
        let resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri(uri)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = resp.status();
        let headers = resp.headers().clone();
        let bytes = to_bytes(resp.into_body(), 1024 * 1024).await.unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap_or(json!({}));
        (status, headers, body)
    }

    #[tokio::test]
    async fn hybrid_recall_and_context_roundtrip_plus_multi_tenant_isolation() {
        let tmp_root = std::env::temp_dir().join(format!(
            "longhouse-recall-e2e-{}",
            Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&tmp_root).unwrap();

        let query_vec = unit_basis_vec(ACTIVE_EMBEDDING_DIMS, 3);
        let mock_backend = Arc::new(FixedVecBackend {
            vec: query_vec.clone(),
        });
        let embedder = Arc::new(HostEmbedder::with_mock_backend(
            EmbedderConfig::default(),
            mock_backend,
        ));
        let host = make_test_host(embedder);

        let tenant_a = TenantContext::open(Arc::clone(&host), make_tenant_cfg(&tmp_root, "ta"))
            .unwrap();
        let tenant_b = TenantContext::open(Arc::clone(&host), make_tenant_cfg(&tmp_root, "tb"))
            .unwrap();

        let sid_lex = "11111111-1111-4111-8111-111111111111";
        let sid_dense = "22222222-2222-4222-8222-222222222222";
        let sid_b = "33333333-3333-4333-8333-333333333333";
        let gid = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";

        // Tenant A has one lexical hit and one semantic-only hit (no shared keywords!).
        seed_searchable_session(
            &tenant_a.app_state(),
            sid_lex,
            gid,
            "alpha-project",
            &format!(
                "{}How do I configure wireguard tunnel routing?",
                "earlier details. ".repeat(400)
            ),
            "Set AllowedIPs in wg0.conf and reload systemd.",
            Some(&unit_basis_vec(ACTIVE_EMBEDDING_DIMS, 7)),
        )
        .await;
        seed_searchable_session(
            &tenant_a.app_state(),
            sid_dense,
            gid,
            "alpha-project",
            "Mesh VPN peer configuration on Linux",
            "Verify peer endpoint reachability over UDP 51820.",
            Some(&query_vec),
        )
        .await;

        // Tenant B has completely different content under the same owner_id=1.
        seed_searchable_session(
            &tenant_b.app_state(),
            sid_b,
            gid,
            "beta-project",
            "Wireguard tunnel routing for beta tenant only",
            "Beta private response never visible to tenant A.",
            Some(&query_vec),
        )
        .await;

        let router_a = router().with_state(tenant_a.app_state());
        let router_b = router().with_state(tenant_b.app_state());

        // 1. Unknown query param -> 422
        let (st_unk, _, body_unk) =
            get_json_with_headers(&router_a, "/api/agents/recall?query=wireguard&bogus=1").await;
        assert_eq!(st_unk, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(body_unk["detail"]["code"], "unknown_query_parameters");

        // 2. Hybrid recall on Tenant A returns both lexical and dense hits, never Tenant B.
        let (st_a, hdr_a, body_a) = get_json_with_headers(
            &router_a,
            "/api/agents/recall?query=how+do+I+configure+wireguard+tunnel&mode=auto",
        )
        .await;
        assert_eq!(st_a, StatusCode::OK, "body_a={body_a}");
        assert_eq!(body_a["lanes"], json!(["lexical", "dense"]));
        assert_eq!(body_a["degraded"], json!([]));
        let ids_a: Vec<&str> = body_a["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["session_id"].as_str().unwrap())
            .collect();
        assert!(ids_a.contains(&sid_lex), "ids_a={ids_a:?}");
        assert!(ids_a.contains(&sid_dense), "ids_a={ids_a:?}");
        assert!(!ids_a.contains(&sid_b), "tenant leakage detected!");
        assert_eq!(
            hdr_a
                .get("x-recall-embedding-model")
                .and_then(|v| v.to_str().ok()),
            Some(ACTIVE_EMBEDDING_MODEL)
        );
        assert_eq!(
            hdr_a
                .get("x-longhouse-commit")
                .and_then(|v| v.to_str().ok()),
            Some("deadbeef1234")
        );

        // 3. Timeline recall + timeline recall/context expansion round-trip
        let first_ref = body_a["results"][0]["ref"].as_str().unwrap().to_string();
        let (st_tl, _, body_tl) =
            get_json_with_headers(&router_a, "/api/timeline/recall?query=wireguard&mode=lexical")
                .await;
        assert_eq!(st_tl, StatusCode::OK, "body_tl={body_tl}");
        assert_eq!(body_tl["lanes"], json!(["lexical"]));
        // The search result previews the actual hit even beyond the expansion cap.
        let card = &body_tl["results"][0];
        assert_eq!(card["session_id"], sid_lex);
        let snippet = card["snippet"].as_str().unwrap();
        assert!(
            snippet.contains("wireguard"),
            "preview lost the match: {snippet}"
        );
        assert!(snippet.len() <= RECALL_SEARCH_SNIPPET_BYTES);
        let lexical_ref = card["ref"].as_str().unwrap();
        // The socket backend dispatches the same preview through search.context.v2.
        let event = decode_recall_ref(lexical_ref)
            .unwrap()
            .search_event_id
            .unwrap();
        for (owner, session, generation, allowed) in [
            ("1", sid_lex, gid, true),
            ("2", sid_lex, gid, false),
            ("1", sid_dense, gid, false),
            ("1", sid_lex, "cccccccc-cccc-4ccc-8ccc-cccccccccccc", false),
        ] {
            let preview = tenant_a
                .app_state()
                .search
                .call(
                    "search.context.v2",
                    json!({
                        "owner_id": owner, "session_id": session, "generation_id": generation,
                        "search_event_id": event, "preview_query": "wireguard",
                        "max_content_bytes": RECALL_SEARCH_SNIPPET_BYTES,
                    }),
                )
                .await
                .unwrap();
            if allowed {
                assert_eq!(preview["context"][0]["content_text"], snippet);
            } else {
                assert_eq!(preview["context"], json!([]));
                assert_eq!(preview["evidence_status"], "unavailable");
            }
        }
        let (status, _, expanded) = get_json_with_headers(
            &router_a,
            &format!("/api/timeline/recall/context?ref={lexical_ref}&before=0&after=0"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(expanded["session_id"], sid_lex);
        assert_eq!(expanded["turns"][0]["role"], "user");
        assert_eq!(expanded["turns"][0]["is_match"], true);
        assert_eq!(expanded["turns"][0]["content_text_truncated"], true);

        let (st_ctx, _, body_ctx) = get_json_with_headers(
            &router_a,
            &format!("/api/timeline/recall/context?ref={first_ref}&before=1&after=1"),
        )
        .await;
        assert_eq!(st_ctx, StatusCode::OK, "body_ctx={body_ctx}");
        assert!(body_ctx["turns"].as_array().unwrap().iter().any(|t| t["is_match"] == true));

        // 4. Tenant B sees ONLY sid_b.
        let (st_b, _, body_b) =
            get_json_with_headers(&router_b, "/api/agents/recall?query=wireguard&mode=auto").await;
        assert_eq!(st_b, StatusCode::OK, "body_b={body_b}");
        let ids_b: Vec<&str> = body_b["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["session_id"].as_str().unwrap())
            .collect();
        assert_eq!(ids_b, vec![sid_b]);

        drop(router_a);
        drop(router_b);
        drop(tenant_a);
        drop(tenant_b);
        let _ = std::fs::remove_dir_all(&tmp_root);
    }

    #[tokio::test]
    async fn disabled_embeddings_use_lexical_only_and_reject_explicit_semantic() {
        let tmp_root = std::env::temp_dir().join(format!(
            "longhouse-recall-unconfigured-{}",
            Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&tmp_root).unwrap();

        let unconfigured_embedder = Arc::new(HostEmbedder::new(
            EmbedderConfig::default(),
            reqwest::Client::new(),
        ));
        let host = make_test_host(unconfigured_embedder);
        let tenant =
            TenantContext::open(Arc::clone(&host), make_tenant_cfg(&tmp_root, "t1")).unwrap();
        let sid = "44444444-4444-4444-8444-444444444444";
        let gid = "bbbbbbbb-cccc-4ddd-8eee-ffffffffffff";
        seed_searchable_session(
            &tenant.app_state(),
            sid,
            gid,
            "proj",
            "Find my nginx reverse proxy config",
            "It lives in /etc/nginx/sites-enabled.",
            None,
        )
        .await;

        let app = router().with_state(tenant.app_state());

        // Keyword-only operation is healthy.
        let (st_auto, _, body_auto) =
            get_json_with_headers(&app, "/api/agents/recall?query=nginx+reverse+proxy&mode=auto")
                .await;
        assert_eq!(st_auto, StatusCode::OK, "body_auto={body_auto}");
        assert_eq!(body_auto["lanes"], json!(["lexical"]));
        assert_eq!(body_auto["results"][0]["session_id"], sid);
        assert_eq!(body_auto["degraded"], json!([]));
        let (status, headers, body) =
            get_json_with_headers(&app, "/api/timeline/recall?query=nginx").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["lanes"], json!(["lexical"]));
        assert!(headers.get("x-recall-embedding-model").is_none());
        let (st_sem, _, body_sem) =
            get_json_with_headers(&app, "/api/agents/recall?query=nginx&mode=semantic").await;
        assert_eq!(st_sem, StatusCode::BAD_REQUEST, "body_sem={body_sem}");
        assert_eq!(body_sem["detail"]["code"], "semantic_search_disabled");

        drop(app);
        drop(tenant);
        let _ = std::fs::remove_dir_all(&tmp_root);
    }
}
