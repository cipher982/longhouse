#![forbid(unsafe_code)]

//! Pure domain rules for timeline admission, title search term extraction, and
//! machine activity summaries (Slice 2b-W8j-c).
//!
//! Mirrors:
//! - `zerg.catalogd.store_mixins._timeline_visibility._summarize_machine_activity_rows`
//! - `zerg.catalogd.store_mixins.sessions.list_session_timeline` (term extraction, SQL filter constants)
//! - `zerg.services.session_runtime.{FAILED_RUN_END_REASONS, CLEAN_EXIT_STATUSES}`

use std::collections::{BTreeMap, HashSet};

use chrono::{DateTime, NaiveDate, Utc};
use serde_json::{json, Map, Value};

use crate::time::format_python_utc_iso;
use crate::title::sanitize_timeline_title;

pub const MACHINE_ACTIVITY_TOP_PROJECTS: usize = 3;

/// Mirrors `zerg.managed_phase_contract.working_raw_phases()`.
pub const WORKING_RAW_PHASES_SORTED: &[&str] =
    &["running", "streaming", "thinking", "tool_calling"];

/// Mirrors `zerg.services.session_runtime.FAILED_RUN_END_REASONS`.
pub const FAILED_RUN_END_REASONS: &[&str] = &[
    "adapter_unavailable",
    "failed",
    "machine_slept",
    "provider_auth_helper_failed",
    "provider_auth_invalid",
    "provider_auth_missing",
    "provider_auth_required",
    "provider_crashed",
    "provider_error",
    "provider_launch_failed",
    "provider_model_unavailable",
    "provider_quota_exceeded",
    "provider_rate_limited",
    "provider_unavailable",
    "provider_unreachable",
    "provider_update_required",
    "run_failed",
    "turn_start_ambiguous",
    "turn_start_outcome_unknown",
    "turn_start_process_gone",
];

/// Mirrors `zerg.services.session_runtime.CLEAN_EXIT_STATUSES` (`exit_0`, `exit_129`, `exit_130`, `exit_141`, `exit_143`).
pub const CLEAN_EXIT_STATUSES: &[&str] =
    &["exit_0", "exit_129", "exit_130", "exit_141", "exit_143"];

/// Mirrors Python `list(dict.fromkeys(re.findall(r"\w+", query, flags=re.UNICODE)))`.
pub fn extract_title_terms(query: &str) -> Vec<String> {
    let mut terms: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut cur = String::new();
    for ch in query.chars() {
        if ch.is_alphanumeric() || ch == '_' {
            cur.push(ch);
        } else if !cur.is_empty() {
            let term = std::mem::take(&mut cur);
            if seen.insert(term.clone()) {
                terms.push(term);
            }
        }
    }
    if !cur.is_empty() && seen.insert(cur.clone()) {
        terms.push(cur);
    }
    terms
}

/// Escape a lowercase search term for SQLite `LIKE '%' || ? || '%' ESCAPE '\'`.
pub fn escape_like_contains(term: &str) -> String {
    let lower = term.to_lowercase();
    let mut out = String::with_capacity(lower.len() + 2);
    out.push('%');
    for ch in lower.chars() {
        if matches!(ch, '\\' | '%' | '_') {
            out.push('\\');
        }
        out.push(ch);
    }
    out.push('%');
    out
}

/// One candidate row for `summarize_machine_activity_rows`.
#[derive(Debug, Clone)]
pub struct MachineActivityRow {
    pub session_id: String,
    pub device_id: String,
    pub order_at: Option<DateTime<Utc>>,
    pub title: Option<String>,
    pub project: Option<String>,
    pub provider: Option<String>,
    pub started_at: Option<DateTime<Utc>>,
    pub open_now: bool,
}

/// Mirrors `zerg.catalogd.store_mixins._timeline_visibility._summarize_machine_activity_rows`.
pub fn summarize_machine_activity_rows(
    rows: &[MachineActivityRow],
    window_start: DateTime<Utc>,
    calendar_day: impl Fn(DateTime<Utc>) -> NaiveDate,
) -> Vec<Value> {
    struct MachineAcc {
        device_id: String,
        sessions_started: i64,
        daily: BTreeMap<String, BTreeMap<String, i64>>,
        projects: BTreeMap<String, i64>,
        latest: Option<Value>,
        latest_at: Option<DateTime<Utc>>,
        latest_sid: Option<String>,
        open_candidates: i64,
        open: Vec<(DateTime<Utc>, String)>,
    }

    let mut machines: BTreeMap<String, MachineAcc> = BTreeMap::new();
    for row in rows {
        let entry = machines
            .entry(row.device_id.clone())
            .or_insert_with(|| MachineAcc {
                device_id: row.device_id.clone(),
                sessions_started: 0,
                daily: BTreeMap::new(),
                projects: BTreeMap::new(),
                latest: None,
                latest_at: None,
                latest_sid: None,
                open_candidates: 0,
                open: Vec::new(),
            });

        if row.open_now {
            entry.open_candidates += 1;
            entry
                .open
                .push((row.order_at.unwrap_or(window_start), row.session_id.clone()));
        }

        if let Some(order_at) = row.order_at {
            let is_newer = match (entry.latest_at, entry.latest_sid.as_deref()) {
                (None, _) => true,
                (Some(prev_at), Some(prev_sid)) => {
                    order_at > prev_at
                        || (order_at == prev_at && row.session_id.as_str() > prev_sid)
                }
                (Some(prev_at), None) => order_at >= prev_at,
            };
            if is_newer {
                entry.latest_at = Some(order_at);
                entry.latest_sid = Some(row.session_id.clone());
                entry.latest = Some(json!({
                    "session_id": row.session_id,
                    "title": sanitize_timeline_title(row.title.as_deref(), 8),
                    "project": row.project,
                    "provider": row.provider,
                    "last_activity_at": format_python_utc_iso(order_at),
                }));
            }
        }

        let Some(started_at) = row.started_at else {
            continue;
        };
        if started_at < window_start {
            continue;
        }
        entry.sessions_started += 1;
        let local_day = calendar_day(started_at).format("%Y-%m-%d").to_string();
        let provider = row
            .provider
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or("unknown")
            .to_string();
        *entry
            .daily
            .entry(local_day)
            .or_default()
            .entry(provider)
            .or_insert(0) += 1;
        if let Some(ref proj) = row.project {
            if !proj.is_empty() {
                *entry.projects.entry(proj.clone()).or_insert(0) += 1;
            }
        }
    }

    let mut result: Vec<Value> = Vec::with_capacity(machines.len());
    for (_device_id, mut entry) in machines {
        let mut projects: Vec<(String, i64)> = entry.projects.into_iter().collect();
        projects.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        let top_projects: Vec<Value> = projects
            .into_iter()
            .take(MACHINE_ACTIVITY_TOP_PROJECTS)
            .map(|(name, count)| json!({"project": name, "sessions": count}))
            .collect();

        entry
            .open
            .sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
        let open_session_ids: Vec<String> = entry.open.into_iter().map(|(_, sid)| sid).collect();

        let daily: Vec<Value> = entry
            .daily
            .into_iter()
            .map(|(day, counts)| {
                let mut by_provider = Map::new();
                for (prov, cnt) in counts {
                    by_provider.insert(prov, Value::from(cnt));
                }
                json!({
                    "date": day,
                    "by_provider": Value::Object(by_provider),
                })
            })
            .collect();

        result.push(json!({
            "device_id": entry.device_id,
            "sessions_started": entry.sessions_started,
            "daily": daily,
            "top_projects": top_projects,
            "latest": entry.latest,
            "open_candidates": entry.open_candidates,
            "open_session_ids": open_session_ids,
        }));
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn test_extract_title_terms_dedupes_preserving_order() {
        assert_eq!(
            extract_title_terms("rust catalogd, Rust! catalogd_v2"),
            vec!["rust", "catalogd", "Rust", "catalogd_v2"]
        );
        assert!(extract_title_terms("   ---   ").is_empty());
    }

    #[test]
    fn test_escape_like_contains() {
        assert_eq!(escape_like_contains("a_b%c\\d"), "%a\\_b\\%c\\\\d%");
    }

    #[test]
    fn test_summarize_machine_activity_rows() {
        let ws = Utc.with_ymd_and_hms(2026, 12, 10, 0, 0, 0).unwrap();
        let t1 = Utc.with_ymd_and_hms(2026, 12, 10, 12, 0, 0).unwrap();
        let t2 = Utc.with_ymd_and_hms(2026, 12, 11, 2, 0, 0).unwrap();
        let rows = vec![
            MachineActivityRow {
                session_id: "s1".to_string(),
                device_id: "cinder".to_string(),
                order_at: Some(t1),
                title: Some("First".to_string()),
                project: Some("zerg".to_string()),
                provider: Some("claude".to_string()),
                started_at: Some(t1),
                open_now: true,
            },
            MachineActivityRow {
                session_id: "s2".to_string(),
                device_id: "cinder".to_string(),
                order_at: Some(t2),
                title: Some("Second".to_string()),
                project: Some("zerg".to_string()),
                provider: Some("codex".to_string()),
                started_at: Some(t2),
                open_now: false,
            },
        ];
        // UTC-5 puts 2026-12-11T02:00Z on local day 2026-12-10
        let out = summarize_machine_activity_rows(&rows, ws, |at| {
            (at - chrono::Duration::hours(5)).date_naive()
        });
        assert_eq!(out.len(), 1);
        assert_eq!(out[0]["sessions_started"], 2);
        assert_eq!(out[0]["open_candidates"], 1);
        assert_eq!(out[0]["open_session_ids"], json!(["s1"]));
        assert_eq!(out[0]["latest"]["session_id"], "s2");
        assert_eq!(out[0]["daily"].as_array().unwrap().len(), 1);
        assert_eq!(out[0]["daily"][0]["date"], "2026-12-10");
    }
}
