//! SQLite implementations for title dependency circuit breaker, tenant funnel facts, and machine models.

use chrono::{DateTime, Duration as ChronoDuration, Utc};
use longhouse_catalog_core::models::rank_model_history_for_provider;
use longhouse_catalog_core::time::{
    format_python_utc_iso, format_sqlite_naive_utc, parse_sqlite_utc,
};
use longhouse_catalog_core::title::{
    is_title_anchor_replaceable, MAX_TITLE_ATTEMPTS, TITLE_BACKLOG_DEGRADED_AFTER_SECS,
    TITLE_DEPENDENCY_AVAILABILITY_PROBE_DELAY_SECS, TITLE_DEPENDENCY_LEGACY_REPAIR_VERSION,
    TITLE_DEPENDENCY_PROBE_DELAY_SECS, TITLE_DEPENDENCY_USE_CASE,
};
use rusqlite::{params, OptionalExtension, Row};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use uuid::Uuid;

use crate::store::{CatalogReadStore, StoreError};
use crate::writer_runtime::CatalogWriteStore;

const DEP_SELECT_COLS: &str = "\
    use_case, provider, model, credential_binding, state, incident_id, failure_class, \
    first_failure_at, last_failure_at, next_probe_at, credential_generation, probe_token, \
    probe_expires_at, last_failure_token, last_error, recovered_at, legacy_repair_version, \
    updated_at";

const TITLE_AUTH_FAILURE_SQL: &str = "(\
    LOWER(COALESCE(title_last_error, '')) LIKE '%401%' \
    OR LOWER(COALESCE(title_last_error, '')) LIKE '%403%' \
    OR LOWER(COALESCE(title_last_error, '')) LIKE '%unauthoriz%' \
    OR LOWER(COALESCE(title_last_error, '')) LIKE '%forbidden%' \
    OR LOWER(COALESCE(title_last_error, '')) LIKE '%authentication%' \
    OR LOWER(COALESCE(title_last_error, '')) LIKE '%api key%' \
    OR LOWER(COALESCE(title_last_error, '')) LIKE '%user not found%'\
)";

const TITLE_AVAILABILITY_FAILURE_SQL: &str = "(\
    LOWER(COALESCE(title_last_error, '')) LIKE '%timeout%' \
    OR LOWER(COALESCE(title_last_error, '')) LIKE '%timed out%' \
    OR LOWER(COALESCE(title_last_error, '')) LIKE '%rate limit%' \
    OR LOWER(COALESCE(title_last_error, '')) LIKE '%429%' \
    OR LOWER(COALESCE(title_last_error, '')) LIKE '%500%' \
    OR LOWER(COALESCE(title_last_error, '')) LIKE '%502%' \
    OR LOWER(COALESCE(title_last_error, '')) LIKE '%503%' \
    OR LOWER(COALESCE(title_last_error, '')) LIKE '%504%' \
    OR LOWER(COALESCE(title_last_error, '')) LIKE '%temporarily unavailable%' \
    OR LOWER(COALESCE(title_last_error, '')) LIKE '%connection%'\
)";

const RETRYABLE_TITLE_ROW_SQL: &str =
    "LOWER(COALESCE(title_last_error, '')) IN ('empty_model_response')";

pub(crate) fn title_origin_exclusion_sql(
    alias: &str,
    machine_col: &str,
    is_subagent_sql: Option<&str>,
) -> String {
    let subagent = is_subagent_sql
        .map(|expr| format!("{expr} OR "))
        .unwrap_or_default();
    format!(
        "({subagent}\
         LOWER(COALESCE({alias}.origin_kind, '')) IN ('hatch_automation', 'test_or_canary') \
         OR LOWER(COALESCE({alias}.environment, '')) IN ('test', 'e2e') \
         OR LOWER(COALESCE({alias}.launch_actor, '')) = 'automation' \
         OR LOWER(COALESCE({alias}.launch_surface, '')) IN ('product-e2e', 'e2e', 'test', 'qa', 'ci', 'canary', 'factory_assurance') \
         OR LOWER(COALESCE({alias}.provider, '')) IN ('canary', 'cnary') \
         OR LOWER(COALESCE({alias}.project, '')) IN ('canary', 'cnary') \
         OR LOWER(COALESCE({alias}.project, '')) LIKE 'canary-%' \
         OR LOWER(COALESCE({alias}.project, '')) LIKE 'cnary-%' \
         OR LOWER(COALESCE({alias}.{machine_col}, '')) IN ('canary', 'cnary') \
         OR LOWER(COALESCE({alias}.{machine_col}, '')) LIKE '%-canary' \
         OR LOWER(COALESCE({alias}.{machine_col}, '')) LIKE '%-cnary' \
         OR LOWER(COALESCE({alias}.cwd, '')) LIKE '%/canaries/provider-live/%' \
         OR LOWER(COALESCE({alias}.cwd, '')) LIKE '%longhouse-provider-live-proof%' \
         OR LOWER(COALESCE({alias}.cwd, '')) LIKE '%/provider-factory/artifacts/%' \
         OR LOWER(COALESCE({alias}.cwd, '')) LIKE '/tmp/provider-factory-%' \
         OR LOWER(COALESCE({alias}.cwd, '')) LIKE '/private/tmp/provider-factory-%' \
         OR LOWER(COALESCE({alias}.cwd, '')) LIKE '/tmp/live-cell-run-%' \
         OR LOWER(COALESCE({alias}.cwd, '')) LIKE '/private/tmp/live-cell-run-%' \
         OR LOWER(COALESCE({alias}.cwd, '')) LIKE '/tmp/lhx-claude-coord-%' \
         OR LOWER(COALESCE({alias}.cwd, '')) LIKE '/private/tmp/lhx-claude-coord-%' \
         OR LOWER(COALESCE({alias}.cwd, '')) LIKE '/tmp/%/evidence/raw/%' \
         OR LOWER(COALESCE({alias}.cwd, '')) LIKE '/private/tmp/%/evidence/raw/%' \
         OR LOWER(COALESCE({alias}.{machine_col}, '')) = 'provider-factory-resume')"
    )
}

pub(crate) fn title_obligation_sql() -> String {
    let origin_exclusion =
        title_origin_exclusion_sql("s", "machine_id", Some("COALESCE(s.is_subagent, 0) = 1"));
    format!(
        "s.user_messages > 0 \
         AND (s.provider != 'claude' OR s.semantic_projection_version >= 1) \
         AND (s.anchor_title IS NULL OR s.anchor_title = '' OR s.anchor_title_source = 'provider' \
              OR s.anchor_title LIKE '<｜%' OR s.anchor_title LIKE '<|%') \
         AND s.first_user_message_preview IS NOT NULL \
         AND LENGTH(TRIM(s.first_user_message_preview)) > 0 \
         AND INSTR(s.first_user_message_preview, '_RESUME_SEED_') = 0 \
         AND LOWER(COALESCE(s.project, '')) NOT IN ('longhouse-bench') \
         AND (s.title_last_error IS NULL OR s.title_last_error != 'no_meaningful_user_text') \
         AND NOT {origin_exclusion} \
         AND NOT EXISTS (\
             SELECT 1 FROM live_session_threads t \
             WHERE t.session_id = s.session_id AND t.is_primary = 1 \
               AND t.branch_kind IN ('subagent', 'continuation')\
         )"
    )
}

const SYSTEM_HIDDEN_SESSIONS_SQL: &str = "(\
    COALESCE(s.hidden_from_default_timeline, 0) != 0 \
    OR COALESCE(s.is_subagent, 0) = 1 \
    OR LOWER(COALESCE(s.origin_kind, '')) IN ('hatch_automation', 'test_or_canary') \
    OR LOWER(COALESCE(s.environment, '')) IN ('test', 'e2e') \
    OR LOWER(COALESCE(s.launch_actor, '')) = 'automation' \
    OR LOWER(COALESCE(s.launch_surface, '')) IN ('product-e2e', 'e2e', 'test', 'qa', 'ci', 'canary', 'factory_assurance') \
    OR LOWER(COALESCE(s.provider, '')) IN ('canary', 'cnary') \
    OR LOWER(COALESCE(s.project, '')) IN ('canary', 'cnary') \
    OR LOWER(COALESCE(s.project, '')) LIKE 'canary-%' \
    OR LOWER(COALESCE(s.project, '')) LIKE 'cnary-%' \
    OR LOWER(COALESCE(s.machine_id, '')) IN ('canary', 'cnary') \
    OR LOWER(COALESCE(s.machine_id, '')) LIKE '%-canary' \
    OR LOWER(COALESCE(s.machine_id, '')) LIKE '%-cnary' \
    OR LOWER(COALESCE(s.cwd, '')) LIKE '%/canaries/provider-live/%' \
    OR LOWER(COALESCE(s.cwd, '')) LIKE '%longhouse-provider-live-proof%' \
    OR LOWER(COALESCE(s.cwd, '')) LIKE '%/provider-factory/artifacts/%' \
    OR LOWER(COALESCE(s.cwd, '')) LIKE '/tmp/provider-factory-%' \
    OR LOWER(COALESCE(s.cwd, '')) LIKE '/private/tmp/provider-factory-%' \
    OR LOWER(COALESCE(s.cwd, '')) LIKE '/tmp/live-cell-run-%' \
    OR LOWER(COALESCE(s.cwd, '')) LIKE '/private/tmp/live-cell-run-%' \
    OR LOWER(COALESCE(s.cwd, '')) LIKE '/tmp/lhx-claude-coord-%' \
    OR LOWER(COALESCE(s.cwd, '')) LIKE '/private/tmp/lhx-claude-coord-%' \
    OR LOWER(COALESCE(s.cwd, '')) LIKE '/tmp/%/evidence/raw/%' \
    OR LOWER(COALESCE(s.cwd, '')) LIKE '/private/tmp/%/evidence/raw/%' \
    OR LOWER(COALESCE(s.machine_id, '')) = 'provider-factory-resume' \
    OR EXISTS (\
        SELECT 1 FROM live_session_threads t \
        WHERE t.session_id = s.session_id AND t.is_primary = 1 AND t.branch_kind = 'subagent'\
    )\
)";

fn enc_opt_ts(raw: Option<String>) -> Value {
    match raw.and_then(|s| parse_sqlite_utc(&s)) {
        Some(dt) => Value::String(format_python_utc_iso(dt)),
        None => Value::Null,
    }
}

struct DepRow {
    state: String,
    incident_id: Option<String>,
    failure_class: Option<String>,
    first_failure_at: Option<String>,
    next_probe_at: Option<String>,
    credential_generation: String,
    probe_token: Option<String>,
    probe_expires_at: Option<String>,
    last_failure_token: Option<String>,
    recovered_at: Option<String>,
    legacy_repair_version: i64,
    dto: Value,
}

fn read_dep_row(row: &Row<'_>) -> rusqlite::Result<DepRow> {
    let use_case: String = row.get("use_case")?;
    let provider: String = row.get("provider")?;
    let model: String = row.get("model")?;
    let credential_binding: String = row.get("credential_binding")?;
    let state: String = row.get("state")?;
    let incident_id: Option<String> = row.get("incident_id")?;
    let failure_class: Option<String> = row.get("failure_class")?;
    let first_failure_at: Option<String> = row.get("first_failure_at")?;
    let last_failure_at: Option<String> = row.get("last_failure_at")?;
    let next_probe_at: Option<String> = row.get("next_probe_at")?;
    let credential_generation: String = row.get("credential_generation")?;
    let probe_token: Option<String> = row.get("probe_token")?;
    let probe_expires_at: Option<String> = row.get("probe_expires_at")?;
    let last_failure_token: Option<String> = row.get("last_failure_token")?;
    let last_error: Option<String> = row.get("last_error")?;
    let recovered_at: Option<String> = row.get("recovered_at")?;
    let legacy_repair_version: i64 = row
        .get::<_, Option<i64>>("legacy_repair_version")?
        .unwrap_or(0);
    let updated_at: Option<String> = row.get("updated_at")?;

    let dto = json!({
        "use_case": use_case,
        "provider": provider,
        "model": model,
        "credential_binding": credential_binding,
        "state": state,
        "incident_id": incident_id,
        "failure_class": failure_class,
        "first_failure_at": enc_opt_ts(first_failure_at.clone()),
        "last_failure_at": enc_opt_ts(last_failure_at),
        "next_probe_at": enc_opt_ts(next_probe_at.clone()),
        "credential_generation": credential_generation,
        "probe_expires_at": enc_opt_ts(probe_expires_at.clone()),
        "last_error": last_error,
        "recovered_at": enc_opt_ts(recovered_at.clone()),
        "legacy_repair_version": legacy_repair_version,
        "updated_at": enc_opt_ts(updated_at),
    });

    Ok(DepRow {
        state,
        incident_id,
        failure_class,
        first_failure_at,
        next_probe_at,
        credential_generation,
        probe_token,
        probe_expires_at,
        last_failure_token,
        recovered_at,
        legacy_repair_version,
        dto,
    })
}

fn fetch_dep(
    conn: &rusqlite::Connection,
    provider: &str,
    model: &str,
    credential_binding: &str,
) -> Result<Option<DepRow>, StoreError> {
    let sql = format!(
        "SELECT {DEP_SELECT_COLS} FROM runtime_dependency_state \
         WHERE use_case = ?1 AND provider = ?2 AND model = ?3 AND credential_binding = ?4 LIMIT 1"
    );
    conn.query_row(
        &sql,
        params![
            TITLE_DEPENDENCY_USE_CASE,
            provider,
            model,
            credential_binding
        ],
        read_dep_row,
    )
    .optional()
    .map_err(StoreError::from)
}

impl CatalogWriteStore {
    pub fn reconcile_storage_title_dependency(
        &mut self,
        provider: &str,
        model: &str,
        credential_binding: &str,
        credential_generation: &str,
        observed_at: DateTime<Utc>,
    ) -> Result<Value, StoreError> {
        let obs_ts = format_sqlite_naive_utc(observed_at);
        let legacy_where = format!(
            "(anchor_title IS NULL OR anchor_title = '') \
             AND title_attempt_count >= {MAX_TITLE_ATTEMPTS} \
             AND ({TITLE_AUTH_FAILURE_SQL} OR {TITLE_AVAILABILITY_FAILURE_SQL})"
        );
        self.with_write_tx(|conn| {
            let row = fetch_dep(conn, provider, model, credential_binding)?;
            let needs_legacy_repair = match &row {
                None => true,
                Some(r) => r.legacy_repair_version < TITLE_DEPENDENCY_LEGACY_REPAIR_VERSION,
            };

            let legacy_count: i64 = if needs_legacy_repair {
                let q = format!("SELECT COUNT(*) FROM sessions WHERE {legacy_where}");
                conn.query_row(&q, [], |r| r.get(0)).map_err(StoreError::from)?
            } else {
                0
            };

            let has_legacy_auth = if legacy_count > 0 {
                let q = format!(
                    "SELECT session_id FROM sessions \
                     WHERE (anchor_title IS NULL OR anchor_title = '') \
                       AND title_attempt_count >= {MAX_TITLE_ATTEMPTS} \
                       AND {TITLE_AUTH_FAILURE_SQL} LIMIT 1"
                );
                conn.query_row(&q, [], |r| r.get::<_, String>(0))
                    .optional()
                    .map_err(StoreError::from)?
                    .is_some()
            } else {
                false
            };

            let selected_failure_class: Option<String> = match &row {
                Some(r) if r.state != "healthy" => {
                    Some(r.failure_class.clone().unwrap_or_else(|| "availability".into()))
                }
                _ if has_legacy_auth => Some("authentication".into()),
                _ if legacy_count > 0 => Some("availability".into()),
                _ => None,
            };

            let mut commit_seq = Self::current_commit_seq(conn)?;
            let mut incident_id: Option<String> = row
                .as_ref()
                .and_then(|r| r.incident_id.clone())
                .filter(|s| !s.is_empty());
            let mut changed = false;

            if row.is_none() {
                incident_id = if legacy_count > 0 {
                    Some(Uuid::new_v4().to_string())
                } else {
                    None
                };
                let state = if incident_id.is_some() { "open" } else { "healthy" };
                let last_err = incident_id.as_ref().map(|_| {
                    format!(
                        "adopted_legacy_{}_debt",
                        selected_failure_class.as_deref().unwrap_or("availability")
                    )
                });
                let fc = if incident_id.is_some() {
                    selected_failure_class.as_deref()
                } else {
                    None
                };
                let fail_ts: Option<&str> = if incident_id.is_some() { Some(&obs_ts) } else { None };
                commit_seq = Self::advance_commit_seq(conn, observed_at)?;
                conn.execute(
                    "INSERT INTO runtime_dependency_state (\
                        use_case, provider, model, credential_binding, state, incident_id, \
                        failure_class, first_failure_at, last_failure_at, next_probe_at, \
                        credential_generation, last_error, legacy_repair_version, \
                        commit_seq, created_at, updated_at\
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?8, ?8, ?9, ?10, ?11, ?12, ?13, ?13)",
                    params![
                        TITLE_DEPENDENCY_USE_CASE,
                        provider,
                        model,
                        credential_binding,
                        state,
                        incident_id,
                        fc,
                        fail_ts,
                        credential_generation,
                        last_err,
                        TITLE_DEPENDENCY_LEGACY_REPAIR_VERSION,
                        commit_seq,
                        obs_ts,
                    ],
                )
                .map_err(StoreError::from)?;
                changed = true;
            } else if let Some(ref r) = row {
                if r.state == "healthy" && legacy_count > 0 {
                    let new_inc = Uuid::new_v4().to_string();
                    incident_id = Some(new_inc.clone());
                    let last_err = format!(
                        "adopted_legacy_{}_debt",
                        selected_failure_class.as_deref().unwrap_or("availability")
                    );
                    commit_seq = Self::advance_commit_seq(conn, observed_at)?;
                    conn.execute(
                        "UPDATE runtime_dependency_state \
                         SET state = 'open', incident_id = ?1, failure_class = ?2, \
                             first_failure_at = ?3, last_failure_at = ?3, next_probe_at = ?3, \
                             credential_generation = ?4, last_error = ?5, \
                             legacy_repair_version = ?6, commit_seq = ?7, updated_at = ?3 \
                         WHERE use_case = ?8 AND provider = ?9 AND model = ?10 AND credential_binding = ?11",
                        params![
                            new_inc,
                            selected_failure_class.as_deref(),
                            obs_ts,
                            credential_generation,
                            last_err,
                            TITLE_DEPENDENCY_LEGACY_REPAIR_VERSION,
                            commit_seq,
                            TITLE_DEPENDENCY_USE_CASE,
                            provider,
                            model,
                            credential_binding,
                        ],
                    )
                    .map_err(StoreError::from)?;
                    changed = true;
                } else if r.state != "healthy" && r.credential_generation != credential_generation {
                    commit_seq = Self::advance_commit_seq(conn, observed_at)?;
                    conn.execute(
                        "UPDATE runtime_dependency_state \
                         SET state = 'open', credential_generation = ?1, next_probe_at = ?2, \
                             probe_token = NULL, probe_expires_at = NULL, commit_seq = ?3, updated_at = ?2 \
                         WHERE use_case = ?4 AND provider = ?5 AND model = ?6 AND credential_binding = ?7",
                        params![
                            credential_generation,
                            obs_ts,
                            commit_seq,
                            TITLE_DEPENDENCY_USE_CASE,
                            provider,
                            model,
                            credential_binding,
                        ],
                    )
                    .map_err(StoreError::from)?;
                    if let Some(ref inc) = incident_id {
                        conn.execute(
                            "UPDATE sessions \
                             SET title_retry_at = ?1, commit_seq = ?2, updated_at = ?1 \
                             WHERE title_dependency_incident_id = ?3",
                            params![obs_ts, commit_seq, inc],
                        )
                        .map_err(StoreError::from)?;
                        conn.execute(
                            "UPDATE live_session_catalog \
                             SET title_retry_at = ?1, updated_at = ?1 \
                             WHERE session_id IN (\
                                 SELECT session_id FROM sessions WHERE title_dependency_incident_id = ?2\
                             )",
                            params![obs_ts, inc],
                        )
                        .map_err(StoreError::from)?;
                    }
                    changed = true;
                }
            }

            if row.is_some() && needs_legacy_repair {
                if !changed {
                    commit_seq = Self::advance_commit_seq(conn, observed_at)?;
                }
                conn.execute(
                    "UPDATE runtime_dependency_state \
                     SET legacy_repair_version = ?1, commit_seq = ?2, updated_at = ?3 \
                     WHERE use_case = ?4 AND provider = ?5 AND model = ?6 AND credential_binding = ?7",
                    params![
                        TITLE_DEPENDENCY_LEGACY_REPAIR_VERSION,
                        commit_seq,
                        obs_ts,
                        TITLE_DEPENDENCY_USE_CASE,
                        provider,
                        model,
                        credential_binding,
                    ],
                )
                .map_err(StoreError::from)?;
                changed = true;
            }

            let mut bound: usize = 0;
            let unbound_legacy_count: i64 = if needs_legacy_repair {
                let q = format!(
                    "SELECT COUNT(*) FROM sessions \
                     WHERE {legacy_where} AND title_dependency_incident_id IS NULL"
                );
                conn.query_row(&q, [], |r| r.get(0)).map_err(StoreError::from)?
            } else {
                0
            };
            if let Some(ref inc) = incident_id {
                if unbound_legacy_count > 0 {
                    let dep_row = fetch_dep(conn, provider, model, credential_binding)?
                        .ok_or_else(|| StoreError::Sqlite("dependency disappeared".into()))?;
                    let retry_ts = dep_row.next_probe_at.as_deref().unwrap_or(&obs_ts);
                    if !changed {
                        commit_seq = Self::advance_commit_seq(conn, observed_at)?;
                    }
                    let uq = format!(
                        "UPDATE sessions \
                         SET title_dependency_incident_id = ?1, title_retry_at = ?2, \
                             commit_seq = ?3, updated_at = ?4 \
                         WHERE {legacy_where} AND title_dependency_incident_id IS NULL"
                    );
                    bound = conn
                        .execute(&uq, params![inc, retry_ts, commit_seq, obs_ts])
                        .map_err(StoreError::from)?;
                    changed = changed || bound > 0;
                }
            }

            let current = fetch_dep(conn, provider, model, credential_binding)?
                .ok_or_else(|| StoreError::Sqlite("dependency missing after reconcile".into()))?;
            Ok(json!({
                "changed": changed,
                "adopted_sessions": bound,
                "dependency": current.dto,
                "commit_seq": commit_seq.to_string(),
            }))
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub fn acquire_storage_title_dependency(
        &mut self,
        session_id: &str,
        provider: &str,
        model: &str,
        credential_binding: &str,
        credential_generation: &str,
        probe_token: &str,
        observed_at: DateTime<Utc>,
        lease_seconds: i64,
    ) -> Result<Value, StoreError> {
        let obs_ts = format_sqlite_naive_utc(observed_at);
        self.with_write_tx(|conn| {
            let Some(dep) = fetch_dep(conn, provider, model, credential_binding)? else {
                let cseq = Self::current_commit_seq(conn)?;
                return Ok(json!({
                    "dependency_missing": true,
                    "allowed": false,
                    "commit_seq": cseq.to_string(),
                }));
            };
            let sess = conn
                .query_row(
                    "SELECT anchor_title, anchor_title_source FROM sessions WHERE session_id = ?1 LIMIT 1",
                    [session_id],
                    |r| Ok((r.get::<_, Option<String>>(0)?, r.get::<_, Option<String>>(1)?)),
                )
                .optional()
                .map_err(StoreError::from)?;
            let live_only = sess.is_none();
            let (anchor_title, anchor_source) = if let Some(found) = sess {
                found
            } else {
                let live: Option<(Option<String>, Option<String>, String)> = conn
                    .query_row(
                        "SELECT c.anchor_title, c.anchor_title_source, \
                                COALESCE(t.branch_kind, 'root') \
                         FROM live_session_catalog c \
                         LEFT JOIN live_session_threads t \
                           ON t.session_id = c.session_id AND t.is_primary = 1 \
                         WHERE c.session_id = ?1 AND COALESCE(c.origin_kind, '') = 'console' \
                         LIMIT 1",
                        [session_id],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                    )
                    .optional()
                    .map_err(StoreError::from)?;
                let Some((anchor_title, anchor_source, branch_kind)) = live else {
                    let cseq = Self::current_commit_seq(conn)?;
                    return Ok(json!({
                        "session_missing": true,
                        "allowed": false,
                        "commit_seq": cseq.to_string(),
                    }));
                };
                if branch_kind != "root" {
                    let cseq = Self::current_commit_seq(conn)?;
                    return Ok(json!({
                        "allowed": false,
                        "ineligible": true,
                        "commit_seq": cseq.to_string(),
                    }));
                }
                (anchor_title, anchor_source)
            };
            if !is_title_anchor_replaceable(anchor_title.as_deref(), anchor_source.as_deref()) {
                let cseq = Self::current_commit_seq(conn)?;
                return Ok(json!({
                    "allowed": false,
                    "already_complete": true,
                    "commit_seq": cseq.to_string(),
                }));
            }
            if dep.state == "healthy" {
                let cseq = Self::current_commit_seq(conn)?;
                return Ok(json!({
                    "allowed": true,
                    "probe": false,
                    "incident_id": Value::Null,
                    "commit_seq": cseq.to_string(),
                }));
            }

            let incident_id = dep.incident_id.clone().unwrap_or_default();
            if dep.probe_token.as_deref() == Some(probe_token) {
                let cseq = Self::current_commit_seq(conn)?;
                return Ok(json!({
                    "allowed": true,
                    "probe": true,
                    "incident_id": incident_id,
                    "commit_seq": cseq.to_string(),
                }));
            }

            let generation_changed = dep.credential_generation != credential_generation;
            let probe_expires_dt = dep.probe_expires_at.as_deref().and_then(parse_sqlite_utc);
            let next_probe_dt = dep.next_probe_at.as_deref().and_then(parse_sqlite_utc);
            let lease_expired = probe_expires_dt.map(|d| d <= observed_at).unwrap_or(true);
            let probe_due = next_probe_dt.map(|d| d <= observed_at).unwrap_or(true);
            let allowed = generation_changed
                || (dep.state == "open" && probe_due)
                || (dep.state == "probing" && lease_expired);

            if live_only && !allowed {
                let cseq = Self::current_commit_seq(conn)?;
                return Ok(json!({
                    "allowed": false,
                    "probe": false,
                    "commit_seq": cseq.to_string(),
                }));
            }
            let commit_seq = Self::advance_commit_seq(conn, observed_at)?;
            let retry_dt = if allowed {
                let exp = observed_at + ChronoDuration::seconds(lease_seconds);
                let exp_ts = format_sqlite_naive_utc(exp);
                conn.execute(
                    "UPDATE runtime_dependency_state \
                     SET state = 'probing', credential_generation = ?1, probe_token = ?2, \
                         probe_expires_at = ?3, commit_seq = ?4, updated_at = ?5 \
                     WHERE use_case = ?6 AND provider = ?7 AND model = ?8 AND credential_binding = ?9",
                    params![
                        credential_generation,
                        probe_token,
                        exp_ts,
                        commit_seq,
                        obs_ts,
                        TITLE_DEPENDENCY_USE_CASE,
                        provider,
                        model,
                        credential_binding,
                    ],
                )
                .map_err(StoreError::from)?;
                exp
            } else if dep.state == "probing" {
                probe_expires_dt
                    .or(next_probe_dt)
                    .unwrap_or_else(|| observed_at + ChronoDuration::seconds(TITLE_DEPENDENCY_PROBE_DELAY_SECS))
            } else {
                next_probe_dt
                    .unwrap_or_else(|| observed_at + ChronoDuration::seconds(TITLE_DEPENDENCY_PROBE_DELAY_SECS))
            };
            if !live_only {
                let retry_ts = format_sqlite_naive_utc(retry_dt);
                conn.execute(
                    "UPDATE sessions \
                     SET title_dependency_incident_id = ?1, title_retry_at = ?2, \
                         commit_seq = ?3, updated_at = ?4 \
                     WHERE session_id = ?5",
                    params![incident_id, retry_ts, commit_seq, obs_ts, session_id],
                )
                .map_err(StoreError::from)?;
            }

            Ok(json!({
                "allowed": allowed,
                "probe": allowed,
                "incident_id": incident_id,
                "retry_at": format_python_utc_iso(retry_dt),
                "commit_seq": commit_seq.to_string(),
            }))
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub fn fail_storage_title_dependency(
        &mut self,
        session_id: &str,
        provider: &str,
        model: &str,
        credential_binding: &str,
        credential_generation: &str,
        probe_token: &str,
        failure_class: &str,
        reason: &str,
        failed_at: DateTime<Utc>,
    ) -> Result<Value, StoreError> {
        let failed_ts = format_sqlite_naive_utc(failed_at);
        let reason_255: String = reason.chars().take(255).collect();
        let reason_128: String = reason.chars().take(128).collect();
        self.with_write_tx(|conn| {
            let Some(dep) = fetch_dep(conn, provider, model, credential_binding)? else {
                let cseq = Self::current_commit_seq(conn)?;
                return Ok(json!({
                    "dependency_missing": true,
                    "commit_seq": cseq.to_string(),
                }));
            };
            if dep.last_failure_token.as_deref() == Some(probe_token) {
                if let Some(ref inc) = dep.incident_id {
                    if !inc.is_empty() {
                        let cseq = Self::current_commit_seq(conn)?;
                        return Ok(json!({
                            "changed": false,
                            "new_incident": false,
                            "incident_id": inc,
                            "affected_sessions": 0,
                            "attempt_consumed": false,
                            "next_probe_at": enc_opt_ts(dep.next_probe_at),
                            "commit_seq": cseq.to_string(),
                        }));
                    }
                }
            }
            if dep.state == "healthy" {
                if let Some(rec_dt) = dep.recovered_at.as_deref().and_then(parse_sqlite_utc) {
                    if failed_at <= rec_dt {
                        let cseq = Self::current_commit_seq(conn)?;
                        return Ok(json!({
                            "changed": false,
                            "stale_failure": true,
                            "attempt_consumed": false,
                            "commit_seq": cseq.to_string(),
                        }));
                    }
                }
            }

            let newly_opened =
                dep.state == "healthy" || dep.incident_id.as_deref().unwrap_or("").is_empty();
            let incident_id = if newly_opened {
                Uuid::new_v4().to_string()
            } else {
                dep.incident_id.clone().unwrap_or_default()
            };
            let effective_fc = if newly_opened {
                failure_class.to_string()
            } else {
                dep.failure_class
                    .clone()
                    .unwrap_or_else(|| failure_class.to_string())
            };
            let delay_secs = if effective_fc == "availability" {
                TITLE_DEPENDENCY_AVAILABILITY_PROBE_DELAY_SECS
            } else {
                TITLE_DEPENDENCY_PROBE_DELAY_SECS
            };
            let next_probe_dt = failed_at + ChronoDuration::seconds(delay_secs);
            let next_probe_ts = format_sqlite_naive_utc(next_probe_dt);
            let first_fail_ts = if newly_opened {
                Some(failed_ts.as_str())
            } else {
                dep.first_failure_at.as_deref()
            };
            let commit_seq = Self::advance_commit_seq(conn, failed_at)?;

            conn.execute(
                "UPDATE runtime_dependency_state \
                 SET state = 'open', incident_id = ?1, failure_class = ?2, \
                     first_failure_at = ?3, last_failure_at = ?4, next_probe_at = ?5, \
                     credential_generation = ?6, probe_token = NULL, probe_expires_at = NULL, \
                     last_failure_token = ?7, last_error = ?8, recovered_at = NULL, \
                     commit_seq = ?9, updated_at = ?4 \
                 WHERE use_case = ?10 AND provider = ?11 AND model = ?12 AND credential_binding = ?13",
                params![
                    incident_id,
                    effective_fc,
                    first_fail_ts,
                    failed_ts,
                    next_probe_ts,
                    credential_generation,
                    probe_token,
                    reason_255,
                    commit_seq,
                    TITLE_DEPENDENCY_USE_CASE,
                    provider,
                    model,
                    credential_binding,
                ],
            )
            .map_err(StoreError::from)?;

            let affected: Option<String> = conn
                .query_row(
                    "SELECT session_id FROM sessions \
                     WHERE session_id = ?1 AND (anchor_title IS NULL OR anchor_title = '') LIMIT 1",
                    [session_id],
                    |r| r.get(0),
                )
                .optional()
                .map_err(StoreError::from)?;
            let affected_count = if affected.is_some() {
                conn.execute(
                    "UPDATE sessions \
                     SET title_dependency_incident_id = ?1, title_last_attempt_at = ?2, \
                         title_retry_at = ?3, title_last_error = ?4, \
                         commit_seq = ?5, updated_at = ?2 \
                     WHERE session_id = ?6",
                    params![
                        incident_id,
                        failed_ts,
                        next_probe_ts,
                        reason_128,
                        commit_seq,
                        session_id,
                    ],
                )
                .map_err(StoreError::from)?;
                conn.execute(
                    "UPDATE live_session_catalog \
                     SET title_retry_at = ?1, title_last_error = ?2, updated_at = ?3 \
                     WHERE session_id = ?4",
                    params![next_probe_ts, reason_128, failed_ts, session_id],
                )
                .map_err(StoreError::from)?;
                1
            } else {
                let live_affected: Option<i64> = conn
                    .query_row(
                        "SELECT 1 FROM live_session_catalog c \
                         WHERE c.session_id = ?1 \
                           AND NOT EXISTS (SELECT 1 FROM sessions s WHERE s.session_id = c.session_id) \
                           AND COALESCE(c.origin_kind, '') = 'console' \
                           AND (c.anchor_title IS NULL OR c.anchor_title = '' \
                                OR c.anchor_title_source = 'provider' \
                                OR c.anchor_title LIKE '<｜%' OR c.anchor_title LIKE '<|%') \
                         LIMIT 1",
                        [session_id],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(StoreError::from)?;
                if live_affected.is_some() {
                    conn.execute(
                        "UPDATE live_session_catalog \
                         SET title_retry_at = ?1, title_last_error = ?2, updated_at = ?3 \
                         WHERE session_id = ?4",
                        params![next_probe_ts, reason_128, failed_ts, session_id],
                    )
                    .map_err(StoreError::from)?;
                    1
                } else {
                    0
                }
            };

            Ok(json!({
                "changed": true,
                "new_incident": newly_opened,
                "incident_id": incident_id,
                "affected_sessions": affected_count,
                "attempt_consumed": false,
                "next_probe_at": format_python_utc_iso(next_probe_dt),
                "commit_seq": commit_seq.to_string(),
            }))
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub fn recover_storage_title_dependency(
        &mut self,
        provider: &str,
        model: &str,
        credential_binding: &str,
        credential_generation: &str,
        incident_id: &str,
        probe_token: &str,
        recovered_at: DateTime<Utc>,
    ) -> Result<Value, StoreError> {
        let rec_ts = format_sqlite_naive_utc(recovered_at);
        self.with_write_tx(|conn| {
            let Some(dep) = fetch_dep(conn, provider, model, credential_binding)? else {
                let cseq = Self::current_commit_seq(conn)?;
                return Ok(json!({
                    "dependency_missing": true,
                    "commit_seq": cseq.to_string(),
                }));
            };
            if dep.state == "healthy" && dep.incident_id.is_none() {
                let cseq = Self::current_commit_seq(conn)?;
                return Ok(json!({
                    "changed": false,
                    "rearmed_sessions": 0,
                    "commit_seq": cseq.to_string(),
                }));
            }
            if dep.incident_id.as_deref().unwrap_or("") != incident_id
                || dep.probe_token.as_deref().unwrap_or("") != probe_token
            {
                let cseq = Self::current_commit_seq(conn)?;
                return Ok(json!({
                    "claim_conflict": true,
                    "commit_seq": cseq.to_string(),
                }));
            }

            let rearmed_count: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM sessions WHERE title_dependency_incident_id = ?1",
                    [incident_id],
                    |r| r.get(0),
                )
                .map_err(StoreError::from)?;

            let commit_seq = Self::advance_commit_seq(conn, recovered_at)?;
            conn.execute(
                "UPDATE runtime_dependency_state \
                 SET state = 'healthy', incident_id = NULL, failure_class = NULL, \
                     first_failure_at = NULL, last_failure_at = NULL, next_probe_at = NULL, \
                     credential_generation = ?1, probe_token = NULL, probe_expires_at = NULL, \
                     last_failure_token = NULL, last_error = NULL, recovered_at = ?2, \
                     commit_seq = ?3, updated_at = ?2 \
                 WHERE use_case = ?4 AND provider = ?5 AND model = ?6 AND credential_binding = ?7",
                params![
                    credential_generation,
                    rec_ts,
                    commit_seq,
                    TITLE_DEPENDENCY_USE_CASE,
                    provider,
                    model,
                    credential_binding,
                ],
            )
            .map_err(StoreError::from)?;

            if rearmed_count > 0 {
                // Bulk-update live_session_catalog BEFORE clearing title_dependency_incident_id on sessions.
                let cat_retryable = format!(
                    "UPDATE live_session_catalog \
                     SET title_retry_at = ?1, updated_at = ?1 \
                     WHERE session_id IN (\
                         SELECT session_id FROM sessions \
                         WHERE title_dependency_incident_id = ?2 AND {RETRYABLE_TITLE_ROW_SQL}\
                     )"
                );
                conn.execute(&cat_retryable, params![rec_ts, incident_id])
                    .map_err(StoreError::from)?;

                let cat_shared = format!(
                    "UPDATE live_session_catalog \
                     SET title_retry_at = ?1, title_last_error = NULL, updated_at = ?1 \
                     WHERE session_id IN (\
                         SELECT session_id FROM sessions \
                         WHERE title_dependency_incident_id = ?2 AND NOT ({RETRYABLE_TITLE_ROW_SQL})\
                     )"
                );
                conn.execute(&cat_shared, params![rec_ts, incident_id])
                    .map_err(StoreError::from)?;

                let sess_retryable = format!(
                    "UPDATE sessions \
                     SET title_retry_at = ?1, title_dependency_incident_id = NULL, \
                         commit_seq = ?2, updated_at = ?1 \
                     WHERE title_dependency_incident_id = ?3 AND {RETRYABLE_TITLE_ROW_SQL}"
                );
                conn.execute(&sess_retryable, params![rec_ts, commit_seq, incident_id])
                    .map_err(StoreError::from)?;

                let sess_shared = format!(
                    "UPDATE sessions \
                     SET title_attempt_count = 0, title_retry_at = ?1, \
                         title_last_error = NULL, title_dependency_incident_id = NULL, \
                         commit_seq = ?2, updated_at = ?1 \
                     WHERE title_dependency_incident_id = ?3 AND NOT ({RETRYABLE_TITLE_ROW_SQL})"
                );
                conn.execute(&sess_shared, params![rec_ts, commit_seq, incident_id])
                    .map_err(StoreError::from)?;
            }

            Ok(json!({
                "changed": true,
                "rearmed_sessions": rearmed_count,
                "incident_id": incident_id,
                "commit_seq": commit_seq.to_string(),
            }))
        })
    }
}

impl CatalogReadStore {
    pub fn read_storage_title_dependency_health(
        &self,
        deadline_mono_ns: Option<u128>,
    ) -> Result<Value, StoreError> {
        let observed_at = Utc::now();
        let obs_ts = format_sqlite_naive_utc(observed_at);
        self.with_snapshot(deadline_mono_ns, |conn| {
            let dep_sql = format!(
                "SELECT {DEP_SELECT_COLS} FROM runtime_dependency_state \
                 WHERE use_case = ?1 \
                 ORDER BY provider, model, credential_binding"
            );
            let mut dep_rows: Vec<DepRow> = Vec::new();
            {
                let mut stmt = conn.prepare(&dep_sql).map_err(StoreError::from)?;
                let rows = stmt
                    .query_map([TITLE_DEPENDENCY_USE_CASE], read_dep_row)
                    .map_err(StoreError::from)?;
                for r in rows {
                    dep_rows.push(r.map_err(StoreError::from)?);
                }
            }

            let mut blocked_map: HashMap<String, i64> = HashMap::new();
            {
                let mut stmt = conn
                    .prepare(
                        "SELECT title_dependency_incident_id, COUNT(*) FROM sessions \
                         WHERE title_dependency_incident_id IS NOT NULL \
                         GROUP BY title_dependency_incident_id",
                    )
                    .map_err(StoreError::from)?;
                let rows = stmt
                    .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))
                    .map_err(StoreError::from)?;
                for r in rows {
                    let (inc, cnt) = r.map_err(StoreError::from)?;
                    blocked_map.insert(inc, cnt);
                }
            }

            let mut dependencies = Vec::with_capacity(dep_rows.len());
            let mut open_count: i64 = 0;
            let mut blocked_total: i64 = 0;
            for dep in dep_rows {
                if dep.state != "healthy" {
                    open_count += 1;
                }
                let blk = dep
                    .incident_id
                    .as_deref()
                    .and_then(|inc| blocked_map.get(inc).copied())
                    .unwrap_or(0);
                blocked_total += blk;
                let mut item = dep.dto;
                if let Some(obj) = item.as_object_mut() {
                    obj.insert("blocked_sessions".into(), json!(blk));
                }
                dependencies.push(item);
            }

            let pending_cond = format!(
                "(s.title_attempt_count < {MAX_TITLE_ATTEMPTS} \
                  OR s.title_dependency_incident_id IS NOT NULL \
                  OR LOWER(COALESCE(s.title_last_error, '')) IN ('empty_model_response'))"
            );
            let overdue_cond = format!(
                "({pending_cond} AND (s.title_retry_at IS NULL OR s.title_retry_at <= ?1))"
            );
            let terminal_cond = format!(
                "(s.title_attempt_count >= {MAX_TITLE_ATTEMPTS} \
                  AND s.title_dependency_incident_id IS NULL \
                  AND NOT (LOWER(COALESCE(s.title_last_error, '')) IN ('empty_model_response')))"
            );
            let legacy_shared = format!(
                "(s.title_attempt_count >= {MAX_TITLE_ATTEMPTS} \
                  AND ({TITLE_AUTH_FAILURE_SQL} OR {TITLE_AVAILABILITY_FAILURE_SQL}))"
            );

            let obligation_sql = title_obligation_sql();
            let counts_sql = format!(
                "SELECT \
                    COALESCE(SUM(CASE WHEN {pending_cond} THEN 1 ELSE 0 END), 0), \
                    COALESCE(SUM(CASE WHEN {overdue_cond} THEN 1 ELSE 0 END), 0), \
                    COALESCE(SUM(CASE WHEN {terminal_cond} THEN 1 ELSE 0 END), 0), \
                    COALESCE(SUM(CASE WHEN {terminal_cond} AND {legacy_shared} THEN 1 ELSE 0 END), 0), \
                    MIN(CASE WHEN {pending_cond} THEN s.last_activity_at END), \
                    MIN(CASE WHEN {overdue_cond} THEN s.last_activity_at END) \
                 FROM sessions s WHERE {obligation_sql}"
            );
            let (pending, overdue, terminal, terminal_shared, oldest_pending_raw, oldest_overdue_raw): (
                i64,
                i64,
                i64,
                i64,
                Option<String>,
                Option<String>,
            ) = conn
                .query_row(&counts_sql, [&obs_ts], |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                    ))
                })
                .map_err(StoreError::from)?;

            let oldest_pending_dt = oldest_pending_raw.as_deref().and_then(parse_sqlite_utc);
            let oldest_overdue_dt = oldest_overdue_raw.as_deref().and_then(parse_sqlite_utc);
            let oldest_pending_age =
                oldest_pending_dt.map(|d| (observed_at - d).num_seconds().max(0));
            let oldest_overdue_age =
                oldest_overdue_dt.map(|d| (observed_at - d).num_seconds().max(0));
            let backlog_degraded = terminal > 0
                || oldest_pending_age
                    .map(|a| a >= TITLE_BACKLOG_DEGRADED_AFTER_SECS)
                    .unwrap_or(false);
            let status = if open_count > 0 || backlog_degraded {
                "degraded"
            } else {
                "healthy"
            };

            let commit_seq = Self::current_commit_seq(conn)?;
            Ok(json!({
                "status": status,
                "open_dependencies": open_count,
                "blocked_sessions": blocked_total,
                "pending_sessions": pending,
                "overdue_sessions": overdue,
                "terminal_sessions": terminal,
                "terminal_shared_failure_sessions": terminal_shared,
                "oldest_pending_at": oldest_pending_dt.map(format_python_utc_iso),
                "oldest_pending_age_seconds": oldest_pending_age,
                "oldest_overdue_at": oldest_overdue_dt.map(format_python_utc_iso),
                "oldest_overdue_age_seconds": oldest_overdue_age,
                "backlog_degraded_after_seconds": TITLE_BACKLOG_DEGRADED_AFTER_SECS,
                "dependencies": dependencies,
                "observed_at": format_python_utc_iso(observed_at),
                "commit_seq": commit_seq.to_string(),
            }))
        })
    }

    pub fn read_tenant_funnel_facts(
        &self,
        owner_id: &str,
        deadline_mono_ns: Option<u128>,
    ) -> Result<Value, StoreError> {
        let owner_int: i64 = owner_id
            .parse()
            .map_err(|_| StoreError::Sqlite("invalid numeric owner_id".into()))?;
        self.with_snapshot(deadline_mono_ns, |conn| {
            let q = format!(
                "SELECT s.provider, COUNT(s.session_id), MIN(s.created_at) \
                 FROM sessions s \
                 WHERE s.owner_id = ?1 \
                   AND NOT EXISTS (SELECT 1 FROM session_tombstones tb WHERE tb.session_id = s.session_id) \
                   AND NOT {SYSTEM_HIDDEN_SESSIONS_SQL} \
                 GROUP BY s.provider \
                 ORDER BY s.provider"
            );
            let mut providers = Vec::new();
            {
                let mut stmt = conn.prepare(&q).map_err(StoreError::from)?;
                let rows = stmt
                    .query_map([owner_id], |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, i64>(1)?,
                            r.get::<_, Option<String>>(2)?,
                        ))
                    })
                    .map_err(StoreError::from)?;
                for r in rows {
                    let (prov, cnt, first_at) = r.map_err(StoreError::from)?;
                    providers.push(json!({
                        "provider": prov,
                        "sessions": cnt,
                        "first_shipped_at": enc_opt_ts(first_at),
                    }));
                }
            }
            // A successful input request can still end in a failed turn. Read the
            // durable outcome, excluding automated wakes and deleted sessions.
            let mut console_turns = Vec::new();
            let turn_sql = format!(
                "SELECT date(t.terminal_at), t.state, COUNT(*), \
                        MIN(t.terminal_at), MAX(t.terminal_at) \
                 FROM live_console_turns t JOIN sessions s ON s.session_id = t.session_id \
                 WHERE s.owner_id = ?1 AND t.origin = 'user' \
                   AND t.state IN ('completed', 'failed', 'cancelled') \
                   AND date(t.terminal_at) IS NOT NULL \
                   AND NOT EXISTS (SELECT 1 FROM session_tombstones tb WHERE tb.session_id = s.session_id) \
                   AND NOT {SYSTEM_HIDDEN_SESSIONS_SQL} \
                 GROUP BY 1, 2 ORDER BY 1, 2"
            );
            let mut stmt = conn.prepare(&turn_sql).map_err(StoreError::from)?;
            let rows = stmt
                .query_map([owner_id], |r| {
                    Ok(json!({
                        "day": r.get::<_, String>(0)?,
                        "outcome": r.get::<_, String>(1)?,
                        "count": r.get::<_, i64>(2)?,
                        "first_at": enc_opt_ts(r.get(3)?),
                        "last_at": enc_opt_ts(r.get(4)?),
                    }))
                })
                .map_err(StoreError::from)?;
            for row in rows {
                console_turns.push(row.map_err(StoreError::from)?);
            }
            let first_created_at: Option<String> = conn
                .query_row(
                    "SELECT MIN(created_at) FROM device_tokens WHERE owner_id = ?1",
                    [owner_int],
                    |r| r.get(0),
                )
                .map_err(StoreError::from)?;

            Ok(json!({
                "providers": providers,
                "console_turns": console_turns,
                "devices": {
                    "first_created_at": enc_opt_ts(first_created_at),
                },
                "observed_at": format_python_utc_iso(Utc::now()),
            }))
        })
    }

    pub fn list_machine_models(
        &self,
        owner_id: i64,
        device_id: &str,
        limit: usize,
        deadline_mono_ns: Option<u128>,
    ) -> Result<Value, StoreError> {
        const SESSION_CAP: i64 = 100;
        const FACTS_PER_SESSION: i64 = 20;
        let observed_at = Utc::now();

        self.with_snapshot(deadline_mono_ns, |conn| {
            let mut owner_device_set: HashSet<String> = HashSet::new();
            {
                let mut stmt = conn
                    .prepare(
                        "SELECT device_id FROM device_tokens \
                         WHERE owner_id = ?1 AND revoked_at IS NULL",
                    )
                    .map_err(StoreError::from)?;
                let rows = stmt
                    .query_map([owner_id], |r| r.get::<_, Option<String>>(0))
                    .map_err(StoreError::from)?;
                for r in rows {
                    if let Some(d) = r.map_err(StoreError::from)? {
                        if !d.trim().is_empty() {
                            owner_device_set.insert(d);
                        }
                    }
                }
            }
            let mut owner_device_ids: Vec<String> = owner_device_set.into_iter().collect();
            owner_device_ids.sort();

            let mut used: BTreeMap<String, Vec<(String, DateTime<Utc>, String)>> = BTreeMap::new();
            if owner_device_ids.iter().any(|d| d == device_id) {
                let dev_ph_1: String = (0..owner_device_ids.len())
                    .map(|i| format!("?{}", i + 1))
                    .collect::<Vec<_>>()
                    .join(", ");
                let mut providers: Vec<String> = Vec::new();
                {
                    let prov_sql = format!(
                        "SELECT DISTINCT provider FROM live_session_catalog \
                         WHERE device_id IN ({dev_ph_1}) \
                           AND provider IS NOT NULL AND provider != ''"
                    );
                    let mut pbinds: Vec<&dyn rusqlite::ToSql> =
                        Vec::with_capacity(owner_device_ids.len());
                    for d in &owner_device_ids {
                        pbinds.push(d);
                    }
                    let mut stmt = conn.prepare(&prov_sql).map_err(StoreError::from)?;
                    let rows = stmt
                        .query_map(rusqlite::params_from_iter(pbinds), |r| r.get::<_, String>(0))
                        .map_err(StoreError::from)?;
                    for r in rows {
                        providers.push(r.map_err(StoreError::from)?);
                    }
                }
                providers.sort();

                let dev_ph: String = (0..owner_device_ids.len())
                    .map(|i| format!("?{}", i + 2))
                    .collect::<Vec<_>>()
                    .join(", ");
                let sess_sql = format!(
                    "SELECT session_id, device_id FROM live_session_catalog \
                     WHERE provider = ?1 AND device_id IN ({dev_ph}) \
                       AND (environment IS NULL OR LOWER(environment) NOT IN ('test', 'e2e')) \
                     ORDER BY COALESCE(last_activity_at, started_at) DESC \
                     LIMIT {SESSION_CAP}"
                );
                let mut fact_stmt = conn
                    .prepare(
                        "SELECT CASE WHEN json_valid(payload_json) THEN json_extract(payload_json, '$.model') END, \
                                CASE WHEN json_valid(payload_json) THEN json_extract(payload_json, '$.native_provider') END, \
                                at \
                         FROM session_provider_facts \
                         WHERE session_id = ?1 AND kind = 'step.usage' \
                         ORDER BY at DESC LIMIT ?2",
                    )
                    .map_err(StoreError::from)?;

                for prov in &providers {
                    let multi_upstream = matches!(
                        prov.trim().to_ascii_lowercase().as_str(),
                        "omp" | "pi" | "opencode"
                    );
                    let mut binds: Vec<&dyn rusqlite::ToSql> =
                        Vec::with_capacity(owner_device_ids.len() + 1);
                    binds.push(prov);
                    for d in &owner_device_ids {
                        binds.push(d);
                    }
                    let mut sess_rows: Vec<(String, String)> = Vec::new();
                    {
                        let mut stmt = conn.prepare(&sess_sql).map_err(StoreError::from)?;
                        let rows = stmt
                            .query_map(rusqlite::params_from_iter(binds), |r| {
                                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                            })
                            .map_err(StoreError::from)?;
                        for r in rows {
                            sess_rows.push(r.map_err(StoreError::from)?);
                        }
                    }
                    for (sid, sdev) in sess_rows {
                        let frows = fact_stmt
                            .query_map(params![sid, FACTS_PER_SESSION], |r| {
                                Ok((
                                    r.get::<_, Option<String>>(0)?,
                                    r.get::<_, Option<String>>(1)?,
                                    r.get::<_, Option<String>>(2)?,
                                ))
                            })
                            .map_err(StoreError::from)?;
                        for fr in frows {
                            let (m_opt, np_opt, at_opt) = fr.map_err(StoreError::from)?;
                            if let (Some(m), Some(at_dt)) =
                                (m_opt, at_opt.as_deref().and_then(parse_sqlite_utc))
                            {
                                let trimmed = m.trim();
                                if trimmed.is_empty() {
                                    continue;
                                }
                                let wire_model = if multi_upstream {
                                    if let Some(np) = np_opt.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                                        let prefix = format!("{}/", np.to_ascii_lowercase());
                                        if !trimmed.to_ascii_lowercase().starts_with(&prefix) {
                                            format!("{np}/{trimmed}")
                                        } else {
                                            trimmed.to_string()
                                        }
                                    } else {
                                        trimmed.to_string()
                                    }
                                } else {
                                    trimmed.to_string()
                                };
                                used.entry(prov.clone())
                                    .or_default()
                                    .push((wire_model, at_dt, sdev.clone()));
                            }
                        }
                    }
                }

                // Also include explicit models from live_console_turns (catalogd
                // writes created_at in uniform naive UTC format).
                let turn_ph: String = (0..owner_device_ids.len())
                    .map(|i| format!("?{}", i + 1))
                    .collect::<Vec<_>>()
                    .join(", ");
                let turn_sql = format!(
                    "SELECT provider, model, MAX(created_at), device_id \
                     FROM live_console_turns \
                     WHERE device_id IN ({turn_ph}) AND model IS NOT NULL \
                     GROUP BY provider, model, device_id"
                );
                let mut tbinds: Vec<&dyn rusqlite::ToSql> =
                    Vec::with_capacity(owner_device_ids.len());
                for d in &owner_device_ids {
                    tbinds.push(d);
                }
                let mut tstmt = conn.prepare(&turn_sql).map_err(StoreError::from)?;
                let trows = tstmt
                    .query_map(rusqlite::params_from_iter(tbinds), |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, Option<String>>(2)?,
                            r.get::<_, String>(3)?,
                        ))
                    })
                    .map_err(StoreError::from)?;
                for tr in trows {
                    let (prov, m, last_at_opt, dev) = tr.map_err(StoreError::from)?;
                    if let Some(dt) = last_at_opt.as_deref().and_then(parse_sqlite_utc) {
                        used.entry(prov).or_default().push((m, dt, dev));
                    }
                }
            }

            let mut providers_out = serde_json::Map::new();
            for (prov, rows) in used {
                providers_out.insert(
                    prov.clone(),
                    Value::Array(rank_model_history_for_provider(&prov, &rows, device_id, limit)),
                );
            }
            let commit_seq = Self::current_commit_seq(conn)?;
            Ok(json!({
                "commit_seq": commit_seq.to_string(),
                "observed_at": format_python_utc_iso(observed_at),
                "device_id": device_id,
                "providers": Value::Object(providers_out),
            }))
        })
    }
}
