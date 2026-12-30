//! SQLite timeline candidate selection and projections for pages, filters,
//! title search and machine activity.

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Duration, TimeZone, Utc};
use longhouse_catalog_core::session_views::subagent_native_variants;
use longhouse_catalog_core::time::{
    format_python_utc_iso, format_sqlite_naive_utc, parse_sqlite_utc,
};
use longhouse_catalog_core::timeline::{
    escape_like_contains, extract_title_terms, summarize_machine_activity_rows, MachineActivityRow,
    CLEAN_EXIT_STATUSES, FAILED_RUN_END_REASONS, WORKING_RAW_PHASES_SORTED,
};
use longhouse_catalog_core::title::sanitize_timeline_title;
use rusqlite::{params_from_iter, types::Value as SqlVal, Connection};
use serde_json::{json, Map, Value};

use crate::store::{CatalogReadStore, StoreError};
use crate::store_session_facts::{
    assemble_session_facts, in_placeholders, SessionFields, SessionSnapshot, AGENT_FORK_SQL,
    BRANCH_KIND_SQL,
};
use crate::store_session_views::enrich_subagent_child_stats;

#[derive(Debug, Clone)]
pub enum TimelineView {
    LegacyPage,
    Page,
    Filters,
    Titles(String),
    MachineActivity {
        utc_offset_minutes: i32,
        timezone: Option<chrono_tz::Tz>,
    },
}

#[derive(Debug, Clone)]
pub struct TimelineRequest {
    pub project: Option<String>,
    pub provider: Option<String>,
    pub environment: Option<String>,
    pub include_test: bool,
    pub hide_autonomous: bool,
    pub include_automation: bool,
    pub include_hidden: bool,
    pub device_id: Option<String>,
    pub days_back: Option<i64>,
    pub limit: i64,
    pub offset: i64,
    pub owner_id: Option<i64>,
    pub view: TimelineView,
    pub session_ids: Option<Vec<String>>,
}

struct SqlBuilder {
    params: Vec<SqlVal>,
}

impl SqlBuilder {
    fn new() -> Self {
        Self { params: Vec::new() }
    }

    fn bind_text(&mut self, s: impl Into<String>) -> String {
        self.params.push(SqlVal::Text(s.into()));
        format!("?{}", self.params.len())
    }

    fn bind_int(&mut self, n: i64) -> String {
        self.params.push(SqlVal::Integer(n));
        format!("?{}", self.params.len())
    }

    fn bind_text_list(&mut self, items: &[String]) -> String {
        items
            .iter()
            .map(|s| self.bind_text(s.clone()))
            .collect::<Vec<_>>()
            .join(", ")
    }
}

fn encode_sqlite_dt(raw: Option<&str>) -> Value {
    match raw.and_then(parse_sqlite_utc) {
        Some(dt) => Value::String(format_python_utc_iso(dt)),
        None => Value::Null,
    }
}

fn working_phases_in_sql() -> String {
    WORKING_RAW_PHASES_SORTED
        .iter()
        .map(|s| format!("'{s}'"))
        .collect::<Vec<_>>()
        .join(", ")
}

fn failed_reasons_in_sql() -> String {
    FAILED_RUN_END_REASONS
        .iter()
        .map(|s| format!("'{s}'"))
        .collect::<Vec<_>>()
        .join(", ")
}

fn clean_exits_in_sql() -> String {
    CLEAN_EXIT_STATUSES
        .iter()
        .map(|s| format!("'{s}'"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Mirrors `_timeline_possibly_open_session_ids`.
fn query_possibly_open_ids(
    conn: &Connection,
    observed_ts: &str,
    session_ids: Option<&[String]>,
) -> Result<Vec<String>, StoreError> {
    if let Some(sids) = session_ids {
        if sids.is_empty() {
            return Ok(Vec::new());
        }
    }
    let mut b = SqlBuilder::new();
    let obs_p = b.bind_text(observed_ts.to_string());
    let phases = working_phases_in_sql();

    let only_clause = |b: &mut SqlBuilder, col: &str| -> String {
        match session_ids {
            None => "1=1".to_string(),
            Some(sids) => format!("{col} IN ({})", b.bind_text_list(sids)),
        }
    };

    let c1 = only_clause(&mut b, "a.session_id");
    let c2 = only_clause(&mut b, "ct.session_id");
    let c3 = only_clause(&mut b, "i.session_id");
    let c4 = only_clause(&mut b, "d.session_id");
    let c5 = only_clause(&mut b, "t.session_id");
    let c6 = only_clause(&mut b, "cd.session_id");
    let c7 = only_clause(&mut b, "cr.session_id");

    let sql = format!(
        "SELECT a.session_id FROM live_session_state a \
           WHERE {c1} AND a.activity_valid_until > {obs_p} AND a.activity_kind IN ({phases}) \
         UNION \
         SELECT ct.session_id FROM live_session_connections c \
           JOIN live_session_runs r ON r.id = c.run_id \
           JOIN live_session_threads ct ON ct.id = r.thread_id \
           WHERE {c2} AND c.released_at IS NULL AND c.control_observed_at IS NOT NULL \
             AND c.control_valid_until > {obs_p} AND c.control_terminal_attached = 1 \
         UNION \
         SELECT i.session_id FROM live_interaction_requests i \
           WHERE {c3} AND i.status = 'pending' AND (i.expires_at IS NULL OR i.expires_at > {obs_p}) \
         UNION \
         SELECT d.session_id FROM live_session_state d \
           WHERE {c4} AND d.delegation_valid_until > {obs_p} AND d.delegation_count > 0 \
         UNION \
         SELECT t.session_id FROM live_console_turns t \
           WHERE {c5} AND t.state IN ('queued', 'starting', 'active', 'draining') \
             AND t.terminal_at IS NULL \
         UNION \
         SELECT cd.session_id FROM live_session_catalog cd \
           WHERE {c6} AND cd.origin_kind = 'console' AND cd.closed_at IS NULL AND cd.done_at IS NULL \
         UNION \
         SELECT cr.session_id FROM live_session_catalog cr \
           WHERE {c7} AND cr.last_console_result_at IS NOT NULL AND cr.closed_at IS NULL \
             AND (cr.done_at IS NULL OR cr.last_console_result_at > cr.done_at)"
    );

    let mut stmt = conn.prepare(&sql).map_err(StoreError::from)?;
    let rows = stmt
        .query_map(params_from_iter(b.params.iter()), |r| r.get::<_, String>(0))
        .map_err(StoreError::from)?;
    let mut ids = Vec::new();
    for r in rows {
        ids.push(r.map_err(StoreError::from)?);
    }
    Ok(ids)
}

/// Longest window the activity seek below is used for. On david010
/// (2026-12-14: 45k storage sessions, 25k legacy cards) it cut the page query
/// from 150-170 ms to 7 ms (1 day), 16 ms (14 days, the timeline default) and
/// 23 ms (30 days); at 365 days the seek touches most rows and the scan is
/// faster (510 ms against 650 ms).
const SEEK_WINDOW_MAX_DAYS: i64 = 31;

/// An index-usable copy of the window predicate
/// `COALESCE(last_activity_at, started_at) >= since OR <open now>`. Open now
/// implies `session_id IN (possibly open)`, so this is implied by the
/// predicate it sits beside and changes no result, but SQLite can serve it as
/// a multi-index OR (the activity indexes and the primary key) instead of
/// scanning every session ever recorded and running each one's correlated
/// subqueries.
fn activity_window_seek_sql(
    b: &mut SqlBuilder,
    alias: &str,
    since_p: &str,
    possibly_open_ids: &[String],
) -> String {
    let mut arms = vec![
        format!("{alias}.last_activity_at >= {since_p}"),
        format!("({alias}.last_activity_at IS NULL AND {alias}.started_at >= {since_p})"),
    ];
    if !possibly_open_ids.is_empty() {
        let in_list = b.bind_text_list(possibly_open_ids);
        arms.push(format!("{alias}.session_id IN ({in_list})"));
    }
    format!("({})", arms.join(" OR "))
}

fn run_bound_activity_sql(sid_expr: &str, tid_expr: &str, obs_p: &str) -> String {
    let phases = working_phases_in_sql();
    format!(
        "EXISTS (SELECT 1 FROM live_session_runs r \
           JOIN live_session_threads th ON th.id = r.thread_id \
             AND th.session_id = {sid_expr} AND th.branch_kind = 'root' AND th.is_primary = 1 \
           JOIN live_session_state st ON st.session_id = {sid_expr} \
           WHERE ({tid_expr} IS NULL OR r.thread_id = {tid_expr}) \
             AND r.ended_at IS NULL \
             AND st.activity_run_id = r.id \
             AND st.activity_valid_until > {obs_p} \
             AND st.activity_kind IN ({phases}))"
    )
}

fn attached_terminal_sql(sid_expr: &str, tid_expr: &str, obs_p: &str) -> String {
    format!(
        "EXISTS (SELECT 1 FROM live_session_runs r \
           JOIN live_session_threads th ON th.id = r.thread_id \
             AND th.session_id = {sid_expr} AND th.branch_kind = 'root' AND th.is_primary = 1 \
           JOIN live_session_connections ctrl ON ctrl.run_id = r.id \
           WHERE ({tid_expr} IS NULL OR r.thread_id = {tid_expr}) \
             AND r.ended_at IS NULL \
             AND ctrl.released_at IS NULL \
             AND ctrl.state NOT IN ('released', 'ended') \
             AND ctrl.adapter_connection_id IS NOT NULL \
             AND ctrl.lease_generation IS NOT NULL \
             AND ctrl.control_observed_at IS NOT NULL \
             AND ctrl.control_valid_until > {obs_p} \
             AND ctrl.control_terminal_attached = 1)"
    )
}

fn console_session_is_desk_open_sql(sid_expr: &str) -> String {
    format!(
        "EXISTS (SELECT 1 FROM live_session_catalog cdesk \
           WHERE cdesk.session_id = {sid_expr} AND cdesk.closed_at IS NULL \
             AND ((cdesk.origin_kind = 'console' AND cdesk.done_at IS NULL) \
                  OR (cdesk.last_console_result_at IS NOT NULL \
                      AND (cdesk.done_at IS NULL OR cdesk.last_console_result_at > cdesk.done_at))))"
    )
}

fn timeline_current_work_is_open_sql(
    b: &mut SqlBuilder,
    sid_expr: &str,
    tid_expr: &str,
    obs_p: &str,
    possibly_open_ids: &[String],
) -> String {
    if possibly_open_ids.is_empty() {
        return "0".to_string();
    }
    let in_list = b.bind_text_list(possibly_open_ids);
    let act = run_bound_activity_sql(sid_expr, tid_expr, obs_p);
    let term = attached_terminal_sql(sid_expr, tid_expr, obs_p);
    let inter = format!(
        "EXISTS (SELECT 1 FROM live_interaction_requests ir \
           WHERE ir.session_id = {sid_expr} AND ir.status = 'pending' \
             AND (ir.expires_at IS NULL OR ir.expires_at > {obs_p}))"
    );
    let deleg = format!(
        "EXISTS (SELECT 1 FROM live_session_state ds \
           WHERE ds.session_id = {sid_expr} AND ds.delegation_valid_until > {obs_p} \
             AND ds.delegation_count > 0)"
    );
    let cturn = format!(
        "EXISTS (SELECT 1 FROM live_console_turns ct \
           WHERE ct.session_id = {sid_expr} \
             AND ct.state IN ('queued', 'starting', 'active', 'draining') \
             AND ct.terminal_at IS NULL)"
    );
    let cdesk = console_session_is_desk_open_sql(sid_expr);
    format!("({sid_expr} IN ({in_list}) AND ({act} OR {term} OR {inter} OR {deleg} OR {cturn} OR {cdesk}))")
}

fn empty_human_helm_is_shown_sql(
    b: &mut SqlBuilder,
    sid_expr: &str,
    tid_expr: &str,
    obs_p: &str,
    possibly_open_ids: &[String],
) -> String {
    let failed_reasons = failed_reasons_in_sql();
    let clean_exits = clean_exits_in_sql();
    let failed_sql = format!(
        "EXISTS (SELECT 1 FROM live_session_runs fr \
           WHERE fr.thread_id = {tid_expr} AND fr.ended_at IS NOT NULL \
             AND (fr.exit_status IN ({failed_reasons}) \
                  OR (fr.exit_status LIKE 'exit\\_%' ESCAPE '\\' AND fr.exit_status NOT IN ({clean_exits}))))"
    );
    if possibly_open_ids.is_empty() {
        return failed_sql;
    }
    let in_list = b.bind_text_list(possibly_open_ids);
    let act = run_bound_activity_sql(sid_expr, tid_expr, obs_p);
    let term = attached_terminal_sql(sid_expr, tid_expr, obs_p);
    format!("(({sid_expr} IN ({in_list}) AND ({act} OR {term})) OR {failed_sql})")
}

fn sent_console_session_is_shown_sql(sid_expr: &str) -> String {
    let desk = console_session_is_desk_open_sql(sid_expr);
    format!(
        "({desk} AND EXISTS (SELECT 1 FROM live_console_turns sct WHERE sct.session_id = {sid_expr}))"
    )
}

/// Mirrors `effective_system_hidden_clause` for a table alias with known columns.
fn effective_system_hidden_sql(
    alias: &str,
    machine_col: &str,
    has_is_subagent: bool,
    has_cwd: bool,
    include_test: bool,
    worker_only_sql: &str,
) -> String {
    let mut ev: Vec<String> = Vec::new();
    if has_is_subagent {
        ev.push(format!("COALESCE({alias}.is_subagent, 0) = 1"));
    }
    ev.push(format!(
        "LOWER(COALESCE({alias}.origin_kind, '')) IN ('hatch_automation', 'test_or_canary')"
    ));
    if !include_test {
        ev.push(format!(
            "LOWER(COALESCE({alias}.environment, '')) IN ('test', 'e2e')"
        ));
    }
    ev.push(format!(
        "LOWER(COALESCE({alias}.launch_actor, '')) = 'automation'"
    ));
    if !include_test {
        ev.push(format!(
            "LOWER(COALESCE({alias}.launch_surface, '')) IN ('product-e2e', 'e2e', 'test', 'qa', 'ci', 'canary', 'factory_assurance')"
        ));
    }
    ev.push(format!(
        "LOWER(COALESCE({alias}.provider, '')) IN ('canary', 'cnary')"
    ));
    for p in ["canary", "cnary"] {
        ev.push(format!("LOWER(COALESCE({alias}.project, '')) = '{p}'"));
        ev.push(format!("LOWER(COALESCE({alias}.project, '')) LIKE '{p}-%'"));
        ev.push(format!(
            "LOWER(COALESCE({alias}.{machine_col}, '')) = '{p}'"
        ));
        ev.push(format!(
            "LOWER(COALESCE({alias}.{machine_col}, '')) LIKE '%-{p}'"
        ));
    }
    if has_cwd {
        let cwd = format!("LOWER(COALESCE({alias}.cwd, ''))");
        let mach = format!("LOWER(COALESCE({alias}.{machine_col}, ''))");
        ev.push(format!(
            "({cwd} LIKE '%/canaries/provider-live/%' \
              OR {cwd} LIKE '%longhouse-provider-live-proof%' \
              OR {cwd} LIKE '%/provider-factory/artifacts/%' \
              OR {cwd} LIKE '/tmp/provider-factory-%' \
              OR {cwd} LIKE '/private/tmp/provider-factory-%' \
              OR {cwd} LIKE '/tmp/live-cell-run-%' \
              OR {cwd} LIKE '/private/tmp/live-cell-run-%' \
              OR {cwd} LIKE '/tmp/lhx-claude-coord-%' \
              OR {cwd} LIKE '/private/tmp/lhx-claude-coord-%' \
              OR {cwd} LIKE '/tmp/%/evidence/raw/%' \
              OR {cwd} LIKE '/private/tmp/%/evidence/raw/%' \
              OR {mach} = 'provider-factory-resume')"
        ));
    }
    ev.push(worker_only_sql.to_string());
    let evidence = format!("({})", ev.join(" OR "));

    let persisted = if !include_test {
        format!("COALESCE({alias}.hidden_from_default_timeline, 0) != 0")
    } else {
        format!(
            "(COALESCE({alias}.hidden_from_default_timeline, 0) != 0 \
              AND LOWER(COALESCE({alias}.environment, '')) NOT IN ('test', 'e2e') \
              AND LOWER(COALESCE({alias}.launch_surface, '')) NOT IN ('product-e2e', 'e2e', 'test', 'qa', 'ci', 'canary', 'factory_assurance'))"
        )
    };
    format!("({persisted} OR {evidence})")
}

struct DelegationChild {
    tool_call_id: Option<String>,
    session_id: String,
    provider_session_id: Option<String>,
    summary_title: Option<String>,
    started_at: Option<String>,
    last_activity_at: Option<String>,
    ended_at: Option<String>,
    user_messages: Option<i64>,
    assistant_messages: Option<i64>,
    tool_calls: Option<i64>,
}

struct DelegationRequests {
    tools: HashMap<String, HashSet<String>>,
    native_ids: HashMap<String, HashSet<String>>,
    boundaries: HashSet<String>,
}

fn delegation_requests(
    facts: &[Value],
    heads_by_session: &HashMap<String, Vec<Value>>,
) -> DelegationRequests {
    let mut requested: HashMap<String, HashSet<String>> = HashMap::new();
    let mut native_id_requested: HashMap<String, HashSet<String>> = HashMap::new();
    // Keep separately listed open sessions as traversal boundaries, even
    // when they have no delegation to resolve themselves.
    let mut boundaries = HashSet::new();

    for fact in facts.iter() {
        let Some(sid) = fact
            .get("catalog")
            .and_then(|c| c.get("session_id"))
            .and_then(Value::as_str)
            .map(str::to_string)
        else {
            continue;
        };
        let latest_run = fact.get("latest_run");
        let run_id = latest_run
            .and_then(|r| r.get("id"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        let catalog = fact.get("catalog");
        let readiness = fact.get("readiness");
        let is_console = latest_run
            .and_then(|r| r.get("launch_origin"))
            .and_then(Value::as_str)
            == Some("console_turn")
            || catalog
                .and_then(|c| c.get("origin_kind"))
                .and_then(Value::as_str)
                == Some("console")
            || readiness
                .and_then(|r| r.get("execution_lifetime"))
                .and_then(Value::as_str)
                == Some("one_shot")
            || matches!(
                catalog
                    .and_then(|c| c.get("launch_surface"))
                    .and_then(Value::as_str),
                Some("web" | "ios" | "api")
            );
        let session_heads = heads_by_session.get(&sid).map(Vec::as_slice).unwrap_or(&[]);
        let has_delegation_head = session_heads
            .iter()
            .any(|h| h.get("family").and_then(Value::as_str) == Some("delegation"));
        if catalog
            .and_then(|c| c.get("ended_at"))
            .map(Value::is_null)
            .unwrap_or(true)
            && !has_delegation_head
        {
            boundaries.insert(sid.clone());
        }
        let Some(rid) = run_id else {
            continue;
        };
        if latest_run
            .and_then(|r| r.get("ended_at"))
            .map(|v| !v.is_null())
            .unwrap_or(false)
            && !is_console
        {
            continue;
        }
        for head in session_heads {
            let fam = head.get("family").and_then(Value::as_str).unwrap_or("");
            if fam != "delegation" && fam != "delegation_lifecycle" {
                continue;
            }
            let Some(val) = head.get("value").and_then(Value::as_object) else {
                continue;
            };
            if val.get("run_id").and_then(Value::as_str) != Some(rid) {
                continue;
            }
            let mut items: Vec<&Value> = Vec::new();
            if fam == "delegation" {
                if let Some(arr) = val.get("items").and_then(Value::as_array) {
                    items.extend(arr.iter());
                }
                if let Some(arr) = val.get("recent_items").and_then(Value::as_array) {
                    items.extend(arr.iter());
                }
            } else if let Some(item) = val.get("item") {
                items.push(item);
            }
            for item in items {
                let Some(obj) = item.as_object() else {
                    continue;
                };
                let kind = obj.get("kind").and_then(Value::as_str).unwrap_or("");
                if matches!(
                    kind,
                    "subagent" | "agent" | "teammate" | "workflow" | "other"
                ) {
                    if let Some(tid) = obj
                        .get("parent_tool_call_id")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    {
                        requested
                            .entry(sid.clone())
                            .or_default()
                            .insert(tid.to_string());
                    }
                    let native_id = obj.get("native_child_id").and_then(Value::as_str);
                    let native_path = obj.get("native_child_source_path").and_then(Value::as_str);
                    if !(matches!(kind, "subagent" | "agent" | "teammate" | "workflow")
                        && native_id.map(|s| !s.is_empty()).unwrap_or(false)
                        && native_path.is_some())
                    {
                        for cand in [native_id, obj.get("id").and_then(Value::as_str)]
                            .into_iter()
                            .flatten()
                        {
                            let trimmed = cand.trim();
                            if !trimmed.is_empty() {
                                native_id_requested
                                    .entry(sid.clone())
                                    .or_default()
                                    .insert(trimmed.to_string());
                            }
                        }
                    }
                }
            }
        }
    }

    DelegationRequests {
        tools: requested,
        native_ids: native_id_requested,
        boundaries,
    }
}

fn delegation_descendants(
    conn: &Connection,
    requests: &DelegationRequests,
) -> Result<HashMap<String, Vec<DelegationChild>>, StoreError> {
    let mut roots: Vec<_> = requests
        .tools
        .keys()
        .chain(requests.native_ids.keys())
        .collect();
    roots.sort_unstable();
    roots.dedup();
    if roots.is_empty() {
        return Ok(HashMap::new());
    }

    let mut parent_scope: HashMap<String, (String, String, Option<String>)> = HashMap::new();
    {
        let ph = in_placeholders(1, roots.len());
        let sql = format!(
            "SELECT session_id, owner_id, provider, machine_id FROM sessions \
             WHERE session_id IN ({ph})"
        );
        let mut stmt = conn.prepare(&sql).map_err(StoreError::from)?;
        let rows = stmt
            .query_map(params_from_iter(roots), |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                    r.get::<_, String>(2)?,
                    r.get::<_, Option<String>>(3)?,
                ))
            })
            .map_err(StoreError::from)?;
        for r in rows {
            let (sid, oid, prov, mid) = r.map_err(StoreError::from)?;
            parent_scope.insert(sid, (oid, prov, mid));
        }
    }

    let mut descendants_by_root: HashMap<String, Vec<DelegationChild>> = parent_scope
        .keys()
        .map(|k| (k.clone(), Vec::new()))
        .collect();
    let mut frontier_to_root: HashMap<String, String> = parent_scope
        .keys()
        .map(|k| (k.clone(), k.clone()))
        .collect();
    let mut visited: HashSet<_> = parent_scope.keys().cloned().collect();

    for _ in 0..6 {
        if frontier_to_root.is_empty() {
            break;
        }
        let ph = in_placeholders(1, frontier_to_root.len());
        let sql = format!(
            "SELECT subagent_parent_session_id, subagent_parent_tool_call_id, session_id, \
                    owner_id, provider, machine_id, provider_session_id, summary_title, \
                    started_at, last_activity_at, ended_at, \
                    CASE WHEN render_state = 'ready' AND current_render_generation IS NOT NULL THEN user_messages ELSE NULL END, \
                    CASE WHEN render_state = 'ready' AND current_render_generation IS NOT NULL THEN assistant_messages ELSE NULL END, \
                    CASE WHEN render_state = 'ready' AND current_render_generation IS NOT NULL THEN tool_calls ELSE NULL END \
             FROM sessions \
             WHERE subagent_parent_session_id IN ({ph}) \
               AND COALESCE(raw_state, '') != 'retired' \
               AND COALESCE(render_state, '') != 'retired' \
               AND is_subagent = 1"
        );
        let mut next_frontier = HashMap::new();
        let mut stmt = conn.prepare(&sql)?;
        let mut rows = stmt.query(params_from_iter(frontier_to_root.keys()))?;
        while let Some(row) = rows.next()? {
            let parent: String = row.get(0)?;
            let child: String = row.get(2)?;
            if requests.boundaries.contains(&child) || visited.contains(&child) {
                continue;
            }
            let Some(root) = frontier_to_root.get(&parent) else {
                continue;
            };
            let scope = (
                row.get::<_, Option<String>>(3)?.unwrap_or_default(),
                row.get::<_, String>(4)?,
                row.get::<_, Option<String>>(5)?,
            );
            if parent_scope.get(root) != Some(&scope) {
                continue;
            }
            visited.insert(child.clone());
            descendants_by_root
                .entry(root.clone())
                .or_default()
                .push(DelegationChild {
                    tool_call_id: row.get(1)?,
                    session_id: child.clone(),
                    provider_session_id: row.get(6)?,
                    summary_title: row.get(7)?,
                    started_at: row.get(8)?,
                    last_activity_at: row.get(9)?,
                    ended_at: row.get(10)?,
                    user_messages: row.get(11)?,
                    assistant_messages: row.get(12)?,
                    tool_calls: row.get(13)?,
                });
            next_frontier.insert(child, root.clone());
        }
        frontier_to_root = next_frontier;
    }
    Ok(descendants_by_root)
}

fn delegation_aliases(
    conn: &Connection,
    requests: &DelegationRequests,
    descendants_by_root: &HashMap<String, Vec<DelegationChild>>,
) -> Result<HashMap<String, HashSet<String>>, StoreError> {
    let mut aliases_by_child: HashMap<String, HashSet<String>> = HashMap::new();
    let alias_ids: Vec<_> = requests
        .native_ids
        .keys()
        .filter_map(|root| descendants_by_root.get(root))
        .flatten()
        .map(|row| &row.session_id)
        .collect();
    if !alias_ids.is_empty() {
        let ph = in_placeholders(1, alias_ids.len());
        let sql = format!(
            "SELECT t.session_id, a.alias_value FROM live_session_thread_aliases a \
             JOIN live_session_threads t ON t.id = a.thread_id \
             WHERE t.session_id IN ({ph}) AND a.alias_kind = 'provider_session_id'"
        );
        let mut stmt = conn.prepare(&sql).map_err(StoreError::from)?;
        let rows = stmt
            .query_map(params_from_iter(alias_ids), |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })
            .map_err(StoreError::from)?;
        for r in rows {
            let (cid, val) = r.map_err(StoreError::from)?;
            let entry = aliases_by_child.entry(cid).or_default();
            for v in subagent_native_variants(Some(&val)) {
                entry.insert(v);
            }
        }
    }

    Ok(aliases_by_child)
}

pub(crate) fn attach_delegation_children(
    conn: &Connection,
    facts: &mut [Value],
    heads_by_session: &HashMap<String, Vec<Value>>,
) -> Result<(), StoreError> {
    let requests = delegation_requests(facts, heads_by_session);
    let descendants_by_root = delegation_descendants(conn, &requests)?;
    if descendants_by_root.values().all(Vec::is_empty) {
        return Ok(());
    }
    let mut aliases_by_child = delegation_aliases(conn, &requests, &descendants_by_root)?;

    // Resolve keys before loading usage, live status and metadata. None
    // marks a collision permanently, even if a third child shares the key.
    let mut matches_by_root = HashMap::new();
    let mut matched_ids = HashSet::new();
    for (root, rows) in &descendants_by_root {
        let mut matches: HashMap<String, Option<&DelegationChild>> = HashMap::new();
        let tools = requests.tools.get(root);
        let native = requests.native_ids.get(root);
        for row in rows {
            let mut record = |key: String| {
                matches
                    .entry(key)
                    .and_modify(|existing| {
                        if existing.is_some_and(|other| other.session_id != row.session_id) {
                            *existing = None;
                        }
                    })
                    .or_insert(Some(row));
            };
            if let (Some(tools), Some(id)) = (tools, row.tool_call_id.as_deref()) {
                if tools.contains(id.trim()) {
                    record(id.trim().to_owned());
                }
            }
            if let Some(native) = native {
                let mut variants = aliases_by_child.remove(&row.session_id).unwrap_or_default();
                variants.extend(subagent_native_variants(row.provider_session_id.as_deref()));
                for id in variants.intersection(native) {
                    record(format!("native:{id}"));
                }
            }
        }
        matched_ids.extend(matches.values().flatten().map(|row| row.session_id.clone()));
        matches_by_root.insert(root.as_str(), matches);
    }

    let child_ids: Vec<_> = matched_ids.into_iter().collect();
    let enriched_map = enrich_subagent_child_stats(conn, &child_ids, Utc::now())?;
    let enrichment_keys = [
        "agent_type",
        "description",
        "model",
        "is_fork",
        "parent_agent_id",
        "spawn_depth",
        "finished",
        "live_status",
        "live_observed_at",
        "live_valid_until",
        "live_current_tool",
        "live_step_label",
        "tokens",
        "context_tokens",
        "context_window",
        "duration_ms",
    ];

    for fact in facts {
        let Some(root) = fact["catalog"]["session_id"].as_str() else {
            continue;
        };
        let Some(matches) = matches_by_root.remove(root) else {
            continue;
        };
        let mut children = Map::new();
        for (key, row) in matches {
            let Some(row) = row else { continue };
            let mut child = json!({
                "session_id": row.session_id,
                "summary_title": row.summary_title.as_deref().map(str::trim).filter(|s| !s.is_empty()),
                "started_at": encode_sqlite_dt(row.started_at.as_deref()),
                "last_activity_at": encode_sqlite_dt(row.last_activity_at.as_deref()),
                "ended_at": encode_sqlite_dt(row.ended_at.as_deref()),
                "user_messages": row.user_messages,
                "assistant_messages": row.assistant_messages,
                "tool_calls": row.tool_calls,
            });
            let child_obj = child.as_object_mut().unwrap();
            if let Some(extra) = enriched_map.get(&row.session_id) {
                for key in enrichment_keys {
                    if let Some(v) = extra.get(key) {
                        if !v.is_null() {
                            child_obj.insert(key.to_string(), v.clone());
                        }
                    }
                }
            }
            if !child_obj.contains_key("duration_ms") {
                if let (Some(st), Some(en)) = (
                    row.started_at.as_deref().and_then(parse_sqlite_utc),
                    row.ended_at.as_deref().and_then(parse_sqlite_utc),
                ) {
                    let delta = (en - st).num_milliseconds();
                    if delta >= 0 {
                        child_obj.insert("duration_ms".to_string(), Value::from(delta));
                    }
                }
            }
            children.insert(key, child);
        }
        fact["delegation_children"] = Value::Object(children);
    }
    Ok(())
}

// Rank the same window as the first three 100-row pages in one snapshot.
// Keep the catalog/storage precedence from assemble_session_facts: storage
// owns activity, live identity wins even when the device is unknown, and a
// missing project falls back to storage. Never hydrate transcripts or heads.
fn timeline_filters(
    conn: &Connection,
    candidates_sql: &str,
    b: &mut SqlBuilder,
    limit: i64,
) -> Result<Value, StoreError> {
    use crate::store_session_facts::opt_trunc;
    let limit = b.bind_int(limit);
    let sql = format!(
        "WITH page AS (
            SELECT session_id, open_now, order_at FROM ({candidates_sql})
            ORDER BY open_now DESC, order_at DESC, session_id DESC LIMIT {limit}
         )
         SELECT COALESCE(c.project, s.project), COALESCE(c.provider, s.provider),
                CASE WHEN c.session_id IS NULL THEN s.machine_id ELSE c.device_id END,
                CASE WHEN s.session_id IS NULL THEN c.last_activity_at ELSE s.last_activity_at END,
                COALESCE(c.started_at, s.started_at)
         FROM page p
         LEFT JOIN live_session_catalog c ON c.session_id = p.session_id
         LEFT JOIN sessions s ON s.session_id = p.session_id
         WHERE NOT EXISTS (SELECT 1 FROM session_tombstones t WHERE t.session_id = p.session_id)
         ORDER BY p.open_now DESC, p.order_at DESC, p.session_id DESC"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(params_from_iter(b.params.iter()), |row| {
        let text = |i: usize| row.get::<_, Option<String>>(i);
        Ok(json!({"facts": {"catalog": {
            "project": opt_trunc(text(0)?.as_deref(), 255),
            "provider": opt_trunc(text(1)?.as_deref(), 64),
            "device_id": opt_trunc(text(2)?.as_deref(), 255),
            "last_activity_at": encode_sqlite_dt(text(3)?.as_deref()),
            "started_at": encode_sqlite_dt(text(4)?.as_deref()),
        }}}))
    })?;
    let rows = rows.collect::<Result<Vec<_>, _>>()?;
    Ok(longhouse_catalog_core::turn_index::rank_timeline_filters(
        &rows,
    ))
}

fn activity_day(at: DateTime<Utc>, minutes: i32, zone: Option<chrono_tz::Tz>) -> chrono::NaiveDate {
    zone.map_or_else(
        || (at + Duration::minutes(i64::from(minutes))).date_naive(),
        |tz| at.with_timezone(&tz).date_naive(),
    )
}

fn activity_window_start(
    now: DateTime<Utc>,
    days: i64,
    minutes: i32,
    zone: Option<chrono_tz::Tz>,
) -> DateTime<Utc> {
    let first = activity_day(now, minutes, zone) - Duration::days(days - 1);
    let midnight = first.and_hms_opt(0, 0, 0).unwrap();
    if let Some(tz) = zone {
        // Midnight can repeat or be skipped. Include the first real instant.
        for minute in 0..=1440 {
            if let Some(start) = tz
                .from_local_datetime(&(midnight + Duration::minutes(minute)))
                .earliest()
            {
                return start.with_timezone(&Utc);
            }
        }
    }
    Utc.from_utc_datetime(&midnight) - Duration::minutes(i64::from(minutes))
}

#[test]
fn new_york_activity_uses_the_offset_of_each_day() {
    let tz = Some(chrono_tz::America::New_York);
    let now = Utc.with_ymd_and_hms(2026, 11, 2, 12, 0, 0).unwrap();
    let first = activity_window_start(now, 2, -300, tz);
    assert_eq!(first, Utc.with_ymd_and_hms(2026, 11, 1, 4, 0, 0).unwrap());
    assert_eq!(
        activity_day(first + Duration::minutes(30), -300, tz).to_string(),
        "2026-11-01"
    );
    assert_eq!(
        activity_window_start(now, 1, -300, tz) - first,
        Duration::hours(25)
    );
}

impl CatalogReadStore {
    /// Mirrors `SessionsMixin.list_session_timeline`.
    pub fn list_session_timeline(
        &self,
        req: &TimelineRequest,
        deadline_mono_ns: Option<u128>,
    ) -> Result<Value, StoreError> {
        let observed_at = Utc::now();
        let observed_iso = format_python_utc_iso(observed_at);

        let mut since: Option<DateTime<Utc>> =
            req.days_back.map(|d| observed_at - Duration::days(d));
        let mut machine_window_start: Option<DateTime<Utc>> = None;
        if let TimelineView::MachineActivity {
            utc_offset_minutes,
            timezone,
        } = req.view
        {
            let days_back = req.days_back.ok_or_else(|| {
                StoreError::Sqlite("machine activity requires days_back and owner_id".to_string())
            })?;
            if req.owner_id.is_none() {
                return Err(StoreError::Sqlite(
                    "machine activity requires days_back and owner_id".to_string(),
                ));
            }
            let local_midnight_utc =
                activity_window_start(observed_at, days_back, utc_offset_minutes, timezone);
            machine_window_start = Some(local_midnight_utc);
            since = Some(local_midnight_utc);
        }

        let title_terms: Vec<String> = match &req.view {
            TimelineView::Titles(q) => {
                let terms = extract_title_terms(q);
                if terms.is_empty() {
                    return Ok(json!({"matches": []}));
                }
                terms
            }
            _ => Vec::new(),
        };

        let owner_scoped = !matches!(req.view, TimelineView::LegacyPage);
        if owner_scoped && req.owner_id.is_none() {
            return Err(StoreError::Sqlite(
                "canonical timeline projection requires owner_id".to_string(),
            ));
        }

        let (eff_limit, eff_offset) = if let Some(ref sids) = req.session_ids {
            ((sids.len().max(1)) as i64, 0i64)
        } else {
            (req.limit, req.offset)
        };

        self.with_snapshot(deadline_mono_ns, |conn| {
            let obs_ts = format_sqlite_naive_utc(observed_at);
            let possibly_open_ids = query_possibly_open_ids(
                conn,
                &obs_ts,
                req.session_ids.as_deref(),
            )?;

            let mut b = SqlBuilder::new();
            let obs_p = b.bind_text(obs_ts.clone());
            let since_p = since.map(|dt| b.bind_text(format_sqlite_naive_utc(dt)));

            let legacy_activity = "COALESCE(card.last_activity_at, card.started_at)";
            let storage_activity = "COALESCE(storage.last_activity_at, storage.started_at)";
            // Clients put a just-Done session on top of History, so a page must
            // hold it however long it sat idle. Title search and machine
            // activity are about work, which Done is not.
            let by_done = matches!(
                req.view,
                TimelineView::LegacyPage | TimelineView::Page | TimelineView::Filters
            );
            let order_at = |activity: &str| {
                if by_done {
                    format!("MAX({activity}, COALESCE(catalog.done_at, ''))")
                } else {
                    activity.to_string()
                }
            };
            let done_since = |source: &str, sp: &str| {
                if by_done {
                    format!(
                        " OR {source}.session_id IN (SELECT d.session_id \
                           FROM live_session_catalog d WHERE d.done_at >= {sp})"
                    )
                } else {
                    String::new()
                }
            };

            let legacy_open = timeline_current_work_is_open_sql(
                &mut b,
                "card.session_id",
                "catalog.primary_thread_id",
                &obs_p,
                &possibly_open_ids,
            );
            let storage_open = timeline_current_work_is_open_sql(
                &mut b,
                "storage.session_id",
                "catalog.primary_thread_id",
                &obs_p,
                &possibly_open_ids,
            );

            let mut legacy_where: Vec<String> = Vec::new();
            let mut storage_where: Vec<String> = Vec::new();

            if let Some(ref sp) = since_p {
                let legacy_done = done_since("card", sp);
                let storage_done = done_since("storage", sp);
                legacy_where.push(format!(
                    "({legacy_activity} >= {sp} OR {legacy_open}{legacy_done})"
                ));
                storage_where.push(format!(
                    "({storage_activity} >= {sp} OR {storage_open}{storage_done})"
                ));
                if since.is_some_and(|dt| observed_at - dt <= Duration::days(SEEK_WINDOW_MAX_DAYS)) {
                    let seek = activity_window_seek_sql(&mut b, "card", sp, &possibly_open_ids);
                    legacy_where.push(format!("({seek}{legacy_done})"));
                    let seek = activity_window_seek_sql(&mut b, "storage", sp, &possibly_open_ids);
                    storage_where.push(format!("({seek}{storage_done})"));
                }
            }
            legacy_where.push(
                "NOT EXISTS (SELECT 1 FROM sessions s_dup WHERE s_dup.session_id = card.session_id)"
                    .to_string(),
            );
            storage_where.push(
                "NOT EXISTS (SELECT 1 FROM session_tombstones tb WHERE tb.session_id = storage.session_id)"
                    .to_string(),
            );

            if !matches!(req.view, TimelineView::MachineActivity { .. }) {
                let is_head = |source: &str| format!(
                    "NOT EXISTS (SELECT 1 FROM live_session_threads t \
                       WHERE t.parent_session_id = {source}.session_id \
                         AND t.is_primary = 1 AND ({BRANCH_KIND_SQL}) = 'continuation' \
                         AND NOT EXISTS (SELECT 1 FROM session_tombstones tb2 WHERE tb2.session_id = t.session_id))"
                );
                legacy_where.push(is_head("card"));
                storage_where.push(is_head("storage"));
            }

            if !req.include_hidden {
                legacy_where.push("card.user_hidden_from_timeline = 0".to_string());
                storage_where.push("storage.user_hidden_from_timeline = 0".to_string());
            }

            if let Some(ref sids) = req.session_ids {
                if sids.is_empty() {
                    legacy_where.push("0".to_string());
                    storage_where.push("0".to_string());
                } else {
                    let l_in = b.bind_text_list(sids);
                    let s_in = b.bind_text_list(sids);
                    legacy_where.push(format!("card.session_id IN ({l_in})"));
                    storage_where.push(format!("storage.session_id IN ({s_in})"));
                }
            }

            let storage_project = "COALESCE(catalog.project, storage.project)";
            let storage_provider = "COALESCE(catalog.provider, storage.provider)";
            let storage_environment = "COALESCE(catalog.environment, storage.environment)";
            let storage_device = "COALESCE(catalog.device_id, storage.machine_id)";
            let storage_launch_actor = "COALESCE(catalog.launch_actor, storage.launch_actor)";
            let storage_launch_surface =
                "COALESCE(catalog.launch_surface, storage.launch_surface)";

            let legacy_empty_inner = empty_human_helm_is_shown_sql(
                &mut b,
                "card.session_id",
                "catalog.primary_thread_id",
                &obs_p,
                &possibly_open_ids,
            );
            let legacy_empty_shown = format!(
                "(catalog.launch_actor = 'human_shell' AND catalog.launch_surface = 'terminal' AND {legacy_empty_inner})"
            );
            let storage_empty_inner = empty_human_helm_is_shown_sql(
                &mut b,
                "storage.session_id",
                "catalog.primary_thread_id",
                &obs_p,
                &possibly_open_ids,
            );
            let storage_empty_shown = format!(
                "({storage_launch_actor} = 'human_shell' AND {storage_launch_surface} = 'terminal' AND {storage_empty_inner})"
            );

            let legacy_sent_console = sent_console_session_is_shown_sql("card.session_id");
            let storage_sent_console = sent_console_session_is_shown_sql("storage.session_id");

            legacy_where.push(format!(
                "((card.user_messages > 0 OR card.assistant_messages > 0 OR card.tool_calls > 0) \
                  OR {legacy_empty_shown} OR {legacy_sent_console})"
            ));
            storage_where.push(format!(
                "((storage.user_messages > 0 OR storage.assistant_messages > 0 OR storage.tool_calls > 0) \
                  OR {storage_empty_shown} OR {storage_sent_console})"
            ));

            if let Some(ref proj) = req.project {
                let p1 = b.bind_text(proj.clone());
                let p2 = b.bind_text(proj.clone());
                legacy_where.push(format!("card.project = {p1}"));
                storage_where.push(format!("{storage_project} = {p2}"));
            }
            if let Some(ref prov) = req.provider {
                let p1 = b.bind_text(prov.clone());
                let p2 = b.bind_text(prov.clone());
                legacy_where.push(format!("card.provider = {p1}"));
                storage_where.push(format!("{storage_provider} = {p2}"));
            }
            if let Some(ref env) = req.environment {
                let p1 = b.bind_text(env.clone());
                let p2 = b.bind_text(env.clone());
                legacy_where.push(format!("card.environment = {p1}"));
                storage_where.push(format!("{storage_environment} = {p2}"));
            } else if !req.include_test && !req.include_automation && !req.include_hidden {
                legacy_where.push("card.environment NOT IN ('test', 'e2e')".to_string());
                storage_where.push(format!("{storage_environment} NOT IN ('test', 'e2e')"));
            }
            if let Some(ref dev) = req.device_id {
                let p1 = b.bind_text(dev.clone());
                let p2 = b.bind_text(dev.clone());
                legacy_where.push(format!("card.device_id = {p1}"));
                storage_where.push(format!("{storage_device} = {p2}"));
            }

            if req.hide_autonomous && !req.include_hidden {
                legacy_where.push(format!(
                    "(card.user_messages > 0 OR card.archive_state = 'pending' \
                      OR card.launch_actor = 'human_ui' \
                      OR card.launch_surface IN ('web', 'ios', 'api') \
                      OR {legacy_empty_shown})"
                ));
                storage_where.push(format!(
                    "(storage.user_messages > 0 \
                      OR {storage_launch_actor} = 'human_ui' \
                      OR {storage_launch_surface} IN ('web', 'ios', 'api') \
                      OR {storage_empty_shown})"
                ));
            }

            if !req.include_automation && !req.include_hidden {
                let legacy_worker =
                    "EXISTS (SELECT 1 FROM live_session_threads th_w \
                       WHERE th_w.session_id = card.session_id AND th_w.is_primary = 1 AND th_w.branch_kind = 'subagent')";
                let storage_worker =
                    "EXISTS (SELECT 1 FROM live_session_threads th_w \
                       WHERE th_w.session_id = storage.session_id AND th_w.is_primary = 1 AND th_w.branch_kind = 'subagent')";
                let card_hid = effective_system_hidden_sql(
                    "card",
                    "device_id",
                    false,
                    true,
                    req.include_test,
                    legacy_worker,
                );
                let cat_l_hid = effective_system_hidden_sql(
                    "catalog",
                    "device_id",
                    false,
                    true,
                    req.include_test,
                    legacy_worker,
                );
                legacy_where.push(format!("NOT ({card_hid} OR {cat_l_hid})"));

                let st_hid = effective_system_hidden_sql(
                    "storage",
                    "machine_id",
                    true,
                    true,
                    req.include_test,
                    storage_worker,
                );
                let cat_s_hid = effective_system_hidden_sql(
                    "catalog",
                    "device_id",
                    false,
                    true,
                    req.include_test,
                    storage_worker,
                );
                storage_where.push(format!("NOT ({st_hid} OR {cat_s_hid})"));
            }

            if owner_scoped {
                let oid = req.owner_id.unwrap();
                let oid_txt = oid.to_string();
                let p_ot1 = b.bind_text(oid_txt.clone());
                let p_oi1 = b.bind_int(oid);
                let p_oi2 = b.bind_int(oid);
                let p_ot2 = b.bind_text(oid_txt);
                legacy_where.push(format!(
                    "(EXISTS (SELECT 1 FROM live_sessions ls_o WHERE ls_o.session_id = card.session_id AND ls_o.owner_id = {p_ot1}) \
                      OR (NOT EXISTS (SELECT 1 FROM live_sessions ls_b WHERE ls_b.session_id = card.session_id AND ls_b.owner_id IS NOT NULL) \
                          AND EXISTS (SELECT 1 FROM live_session_launch_attempts la1 WHERE la1.session_id = card.session_id AND la1.owner_id = {p_oi1}) \
                          AND NOT EXISTS (SELECT 1 FROM live_session_launch_attempts la2 WHERE la2.session_id = card.session_id AND la2.owner_id IS NOT NULL AND la2.owner_id != {p_oi2})))"
                ));
                storage_where.push(format!(
                    "COALESCE(live_sessions.owner_id, storage.owner_id) = {p_ot2}"
                ));
            }

            let legacy_title =
                "COALESCE(NULLIF(catalog.anchor_title, ''), NULLIF(card.summary_title, ''), card.first_user_message_preview, '')";
            let storage_title = format!(
                "COALESCE(NULLIF(storage.anchor_title, ''), \
                    CASE WHEN catalog.primary_thread_id IS NOT NULL AND {AGENT_FORK_SQL} \
                        THEN COALESCE(NULLIF(catalog.anchor_title, ''), catalog.first_user_message_preview) END, \
                    NULLIF(storage.summary_title, ''), storage.first_user_message_preview, '')"
            );

            if matches!(req.view, TimelineView::Titles(_)) {
                for term in &title_terms {
                    let pat = escape_like_contains(term);
                    let p1 = b.bind_text(pat.clone());
                    let p2 = b.bind_text(pat);
                    legacy_where.push(format!("LOWER({legacy_title}) LIKE {p1} ESCAPE '\\'"));
                    storage_where.push(format!("LOWER({storage_title}) LIKE {p2} ESCAPE '\\'"));
                }
                if let Some(ref sp) = since_p {
                    legacy_where.push(format!("{legacy_activity} >= {sp}"));
                    storage_where.push(format!("{storage_activity} >= {sp}"));
                }
            }

            let candidates_sql = format!(
                "SELECT card.session_id AS session_id, \
                        {legacy_order} AS order_at, \
                        {legacy_title} AS title, \
                        card.project AS project, \
                        card.provider AS provider, \
                        card.device_id AS device_id, \
                        card.environment AS environment, \
                        card.started_at AS started_at, \
                        card.user_messages AS user_messages, \
                        CASE WHEN {legacy_open} THEN 1 ELSE 0 END AS open_now \
                 FROM live_timeline_cards card \
                 JOIN live_session_catalog catalog ON catalog.session_id = card.session_id \
                 WHERE {lw} \
                 UNION ALL \
                 SELECT storage.session_id AS session_id, \
                        {storage_order} AS order_at, \
                        {storage_title} AS title, \
                        {storage_project} AS project, \
                        {storage_provider} AS provider, \
                        {storage_device} AS device_id, \
                        {storage_environment} AS environment, \
                        storage.started_at AS started_at, \
                        storage.user_messages AS user_messages, \
                        CASE WHEN {storage_open} THEN 1 ELSE 0 END AS open_now \
                 FROM sessions storage \
                 LEFT JOIN live_session_catalog catalog ON catalog.session_id = storage.session_id \
                 LEFT JOIN live_sessions ON live_sessions.session_id = storage.session_id \
                 WHERE {sw}",
                legacy_order = order_at(legacy_activity),
                storage_order = order_at(storage_activity),
                lw = legacy_where.join(" AND "),
                sw = storage_where.join(" AND "),
            );

            if matches!(req.view, TimelineView::Titles(_)) {
                let lim_p = b.bind_int(eff_limit);
                let sql = format!(
                    "SELECT session_id, title, project, provider, device_id, environment, started_at, user_messages \
                     FROM ({candidates_sql}) c \
                     ORDER BY c.order_at DESC, c.session_id ASC \
                     LIMIT {lim_p}"
                );
                let mut stmt = conn.prepare(&sql).map_err(StoreError::from)?;
                let rows = stmt
                    .query_map(params_from_iter(b.params.iter()), |r| {
                        let raw_title: Option<String> = r.get(1)?;
                        let raw_started: Option<String> = r.get(6)?;
                        let um: Option<i64> = r.get(7)?;
                        Ok(json!({
                            "session_id": r.get::<_, String>(0)?,
                            "title": sanitize_timeline_title(raw_title.as_deref(), 8),
                            "project": r.get::<_, Option<String>>(2)?,
                            "provider": r.get::<_, Option<String>>(3)?,
                            "device_id": r.get::<_, Option<String>>(4)?,
                            "environment": r.get::<_, Option<String>>(5)?,
                            "started_at": encode_sqlite_dt(raw_started.as_deref()),
                            "user_messages": um.unwrap_or(0),
                        }))
                    })
                    .map_err(StoreError::from)?;
                let mut matches = Vec::new();
                for r in rows {
                    matches.push(r.map_err(StoreError::from)?);
                }
                return Ok(json!({"matches": matches}));
            }

            if let TimelineView::MachineActivity { utc_offset_minutes, timezone } = req.view {
                let win_start = machine_window_start.unwrap();
                let sql = format!(
                    "SELECT session_id, device_id, order_at, title, project, provider, started_at, open_now \
                     FROM ({candidates_sql}) c \
                     WHERE c.device_id IS NOT NULL AND c.device_id != ''"
                );
                let mut stmt = conn.prepare(&sql).map_err(StoreError::from)?;
                let rows = stmt
                    .query_map(params_from_iter(b.params.iter()), |r| {
                        let order_raw: Option<String> = r.get(2)?;
                        let started_raw: Option<String> = r.get(6)?;
                        let open_int: i64 = r.get::<_, Option<i64>>(7)?.unwrap_or(0);
                        Ok(MachineActivityRow {
                            session_id: r.get(0)?,
                            device_id: r.get(1)?,
                            order_at: order_raw.as_deref().and_then(parse_sqlite_utc),
                            title: r.get(3)?,
                            project: r.get(4)?,
                            provider: r.get(5)?,
                            started_at: started_raw.as_deref().and_then(parse_sqlite_utc),
                            open_now: open_int != 0,
                        })
                    })
                    .map_err(StoreError::from)?;
                let mut act_rows = Vec::new();
                for r in rows {
                    act_rows.push(r.map_err(StoreError::from)?);
                }
                let machines = summarize_machine_activity_rows(
                    &act_rows,
                    win_start,
                    |at| activity_day(at, utc_offset_minutes, timezone),
                );
                return Ok(json!({
                    "observed_at": observed_iso,
                    "window_start": format_python_utc_iso(win_start),
                    "machines": machines,
                }));
            }

            if matches!(req.view, TimelineView::Filters) {
                return timeline_filters(conn, &candidates_sql, &mut b, eff_limit);
            }

            // Page mode
            let count_params = b.params.clone();
            let lim_p = b.bind_int(eff_limit);
            let off_p = b.bind_int(eff_offset);
            let page_sql = format!(
                "SELECT session_id, COUNT(*) OVER () AS total \
                 FROM ({candidates_sql}) c \
                 ORDER BY c.open_now DESC, c.order_at DESC, c.session_id DESC \
                 LIMIT {lim_p} OFFSET {off_p}"
            );
            let mut page_ids: Vec<String> = Vec::new();
            let mut total: Option<i64> = None;
            {
                let mut stmt = conn.prepare(&page_sql).map_err(StoreError::from)?;
                let rows = stmt
                    .query_map(params_from_iter(b.params.iter()), |r| {
                        Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
                    })
                    .map_err(StoreError::from)?;
                for r in rows {
                    let (sid, tot) = r.map_err(StoreError::from)?;
                    if total.is_none() {
                        total = Some(tot);
                    }
                    page_ids.push(sid);
                }
            }
            let total_count = match total {
                Some(t) => t,
                None => {
                    let count_sql = format!("SELECT COUNT(*) FROM ({candidates_sql}) c");
                    conn.query_row(
                        &count_sql,
                        params_from_iter(count_params.iter()),
                        |r| r.get::<_, i64>(0),
                    )
                    .map_err(StoreError::from)?
                }
            };

            let include_heads = matches!(req.view, TimelineView::Page);
            let SessionSnapshot { mut facts, heads: mut heads_by_session } =
                assemble_session_facts(conn, &page_ids, observed_at, SessionFields { required_owner: None, compact: true, include_heads })?;
            let commit_seq = Self::current_commit_seq(conn)?;
            if include_heads {
                attach_delegation_children(conn, &mut facts, &heads_by_session)?;
            }

            let has_real_sessions = total_count == 0
                || facts.iter().any(|item| {
                    item.get("catalog")
                        .and_then(|c| c.get("device_id"))
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        != "demo-mac"
                });

            let rows_out: Vec<Value> = facts
                .into_iter()
                .map(|item| {
                    let thread_id = item
                        .get("primary_thread")
                        .and_then(|t| t.get("id"))
                        .cloned()
                        .unwrap_or(Value::Null);
                    let sid = item
                        .get("catalog")
                        .and_then(|c| c.get("session_id"))
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    let mut row = Map::new();
                    row.insert("thread_id".to_string(), thread_id);
                    row.insert("facts".to_string(), item);
                    if matches!(req.view, TimelineView::Page) {
                        let heads = heads_by_session.remove(&sid).unwrap_or_default();
                        row.insert("heads_truncated".to_string(), Value::Bool(false));
                        row.insert("heads".to_string(), Value::Array(heads));
                    }
                    Value::Object(row)
                })
                .collect();

            let mut response = json!({
                "commit_seq": commit_seq.to_string(),
                "observed_at": observed_iso,
                "total": total_count,
                "has_real_sessions": has_real_sessions,
            });
            response["rows"] = Value::Array(rows_out);
            Ok(response)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unrelated_or_stale_heads_need_no_child_queries() {
        // No schema: even a parent lookup would fail.
        let conn = Connection::open_in_memory().unwrap();
        let mut facts = [
            json!({"catalog":{"session_id":"a"}}),
            json!({"catalog":{"session_id":"b"}, "latest_run":{"id":"new"}}),
        ];
        let heads = HashMap::from([(
            "b".into(),
            vec![json!({
                "family":"delegation_lifecycle",
                "value":{"run_id":"old", "item":{"kind":"agent","parent_tool_call_id":"call"}}
            })],
        )]);
        attach_delegation_children(&conn, &mut facts, &heads).unwrap();
        assert!(facts.iter().all(|f| f.get("delegation_children").is_none()));
    }

    #[test]
    fn delegation_matches_only_unambiguous_scoped_descendants() {
        let conn = Connection::open_in_memory().unwrap();
        crate::schema::initialize_catalog_schema_on_conn(&conn).unwrap();
        conn.execute_batch(
            "WITH tree(id, parent, tool, owner, machine) AS (VALUES
                ('root', NULL, NULL, '1', 'dev'),
                ('a', 'root', 'dup', '1', 'dev'),
                ('b', 'root', 'dup', '1', 'dev'),
                ('c', 'root', 'dup', '1', 'dev'),
                ('leaf', 'a', 'winner', '1', 'dev'),
                ('foreign', 'root', 'winner', '2', 'dev'),
                ('remote', 'root', 'winner', '1', 'other'),
                ('separate', 'root', 'winner', '1', 'dev'))
             INSERT INTO sessions (
                session_id, tenant_id, owner_id, provider, machine_id, environment, project, cwd,
                render_state, user_messages, started_at, last_activity_at, commit_seq, created_at,
                updated_at, is_subagent, subagent_parent_session_id, subagent_parent_tool_call_id,
                provider_session_id, ended_at)
             SELECT id, 'default', owner, 'test', machine, 'production', 'project', '/', 'ready',
                    1, '2026-01-01 00:00:00', '2026-01-01', 1, '2026-01-01', '2026-01-01',
                    parent IS NOT NULL, parent, tool, 'agent-'||id,
                    CASE WHEN id='leaf' THEN '2026-01-01 00:00:02' END FROM tree;
             INSERT INTO live_session_threads (id, session_id, provider, created_at, updated_at)
             VALUES ('t','leaf','test','2026-01-01','2026-01-01');
             INSERT INTO live_session_thread_aliases
                (thread_id, provider, alias_kind, alias_value, first_seen_at, last_seen_at)
             VALUES ('t','test','provider_session_id','agent-alias','2026-01-01','2026-01-01');
             INSERT INTO session_provider_facts
                (session_id, kind, at, source_epoch, source_position, payload_json, commit_seq, created_at)
             VALUES ('leaf','delegation.metadata','2026-01-01','epoch',1,'{\"finished\":true}',1,'2026-01-01');"
        ).unwrap();
        let mut facts = [
            json!({"catalog":{"session_id":"root"},"latest_run":{"id":"run"}}),
            json!({"catalog":{"session_id":"separate"}}),
        ];
        let heads = HashMap::from([(
            "root".into(),
            vec![
                json!({
                    "family":"delegation", "value":{"run_id":"run","items":[
                        {"kind":"agent","parent_tool_call_id":"dup"},
                        {"kind":"agent","parent_tool_call_id":"winner","native_child_id":"leaf"}
                    ]}
                }),
                json!({
                    "family":"delegation_lifecycle",
                    "value":{"run_id":"run","item":{"kind":"agent","native_child_id":"alias"}}
                }),
            ],
        )]);
        attach_delegation_children(&conn, &mut facts, &heads).unwrap();
        let children = facts[0]["delegation_children"].as_object().unwrap();
        assert_eq!(children.len(), 3);
        for key in ["winner", "native:leaf", "native:alias"] {
            assert_eq!(children[key]["session_id"], "leaf");
            assert_eq!(children[key]["duration_ms"], 2000);
            assert_eq!(children[key]["finished"], true);
        }
    }
}
