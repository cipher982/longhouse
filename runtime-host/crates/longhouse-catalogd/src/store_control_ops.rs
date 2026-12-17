//! SQLite implementations for control grants, control command prepare/result,
//! and CAS-protected interaction repair expiration.

use chrono::{DateTime, Duration, Utc};
use longhouse_catalog_core::control::{
    authorize_exact_control_heads, bounded_pause_projection, canonical_operation_for_capability,
    is_canonical_auth_provider, is_receipt_recorded_command, is_terminal_operation_status,
    managed_control_command_id, parse_console_steer_command_id, parse_managed_control_command_id,
    receipt_command_seeds, send_reply_outcome, stored_live_control_grant_matches, ControlHeadObs,
    LATE_REPLY_RECEIPT_WINDOW_SECS, MACHINE_OPERATION_TIMEOUT_GRACE_SECS,
};
use longhouse_catalog_core::time::{
    format_python_utc_iso, format_sqlite_naive_utc, parse_sqlite_utc,
};
use rusqlite::{params, Connection, OptionalExtension, Row};
use serde_json::{json, Value};

use crate::store::{CatalogReadStore, StoreError};
use crate::writer_runtime::CatalogWriteStore;

fn enc_opt_ts(raw: Option<String>) -> Value {
    match raw.and_then(|s| parse_sqlite_utc(&s)) {
        Some(dt) => Value::String(format_python_utc_iso(dt)),
        None => Value::Null,
    }
}

/// Mirrors `zerg.services.live_control_catalog.get_canonical_live_control_grant`.
pub(crate) fn resolve_canonical_live_control_grant(
    conn: &Connection,
    session_id: &str,
    provider: &str,
    device_id: &str,
    capability: &str,
    now: DateTime<Utc>,
) -> Result<Result<Value, &'static str>, StoreError> {
    let Some(operation) = canonical_operation_for_capability(capability) else {
        return Ok(Err("unsupported"));
    };
    let norm_provider = provider.trim().to_ascii_lowercase();
    if !is_canonical_auth_provider(&norm_provider) {
        return Ok(Err("unsupported"));
    }

    let session_row: Option<(Option<String>, Option<String>, Option<String>)> = conn
        .query_row(
            "SELECT closed_at, provider, device_id FROM live_session_catalog \
             WHERE session_id = ?1 LIMIT 1",
            [session_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()
        .map_err(StoreError::from)?;
    let Some((closed_raw, sess_provider, sess_device_id)) = session_row else {
        return Ok(Err("control_unavailable"));
    };
    if closed_raw.as_deref().and_then(parse_sqlite_utc).is_some() {
        return Ok(Err("session_closed"));
    }

    let latest_run_ended: Option<Option<String>> = conn
        .query_row(
            "SELECT r.ended_at FROM live_session_runs r \
             JOIN live_session_threads t ON t.id = r.thread_id \
             WHERE t.session_id = ?1 AND t.is_primary = 1 \
             ORDER BY r.started_at DESC, r.id DESC LIMIT 1",
            [session_id],
            |r| r.get(0),
        )
        .optional()
        .map_err(StoreError::from)?;
    if let Some(Some(ended_str)) = latest_run_ended {
        if parse_sqlite_utc(&ended_str).is_some() {
            return Ok(Err("run_ended"));
        }
    }

    if sess_provider
        .as_deref()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase()
        != norm_provider
    {
        return Ok(Err("identity_diverged"));
    }
    if !device_id.is_empty()
        && sess_device_id.as_deref().unwrap_or("").trim() != device_id.trim()
    {
        return Ok(Err("identity_diverged"));
    }

    let latest_open_run: Option<String> = conn
        .query_row(
            "SELECT r.id FROM live_session_runs r \
             JOIN live_session_threads t ON t.id = r.thread_id \
             WHERE t.session_id = ?1 AND t.is_primary = 1 AND r.ended_at IS NULL \
             ORDER BY r.started_at DESC, r.id DESC LIMIT 1",
            [session_id],
            |r| r.get(0),
        )
        .optional()
        .map_err(StoreError::from)?;
    let Some(open_run_id) = latest_open_run else {
        return Ok(Err("identity_unbound"));
    };

    let bound_row: Option<(i64, String, Option<String>, Option<String>, Option<String>)> = conn
        .query_row(
            "SELECT id, run_id, adapter_connection_id, lease_generation, last_health_at \
             FROM live_session_connections \
             WHERE run_id = ?1 \
               AND acquisition_kind IN ('adopted_control', 'spawned_control') \
               AND state = 'attached' \
               AND released_at IS NULL \
               AND adapter_connection_id IS NOT NULL \
               AND lease_generation IS NOT NULL \
             ORDER BY last_health_at DESC, id DESC LIMIT 1",
            [&open_run_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .optional()
        .map_err(StoreError::from)?;
    let Some((cat_conn_id, run_id, raw_cid, raw_gen, raw_health)) = bound_row else {
        return Ok(Err("identity_unbound"));
    };
    let conn_id = raw_cid.as_deref().unwrap_or("").trim().to_string();
    let lease_gen = raw_gen.as_deref().unwrap_or("").trim().to_string();
    if conn_id.is_empty() || lease_gen.is_empty() {
        return Ok(Err("identity_unbound"));
    }
    let asserted_at = raw_health.as_deref().and_then(parse_sqlite_utc);

    let mut heads: Vec<ControlHeadObs> = Vec::new();
    {
        let mut stmt = conn
            .prepare(
                "SELECT c.run_id, r.provider, c.adapter_connection_id, c.lease_generation, \
                        c.control_state, c.state, c.control_lease_ttl_ms, \
                        c.control_granted_ops_json, c.control_observed_at, c.control_source \
                 FROM live_session_connections c \
                 JOIN live_session_runs r ON r.id = c.run_id \
                 JOIN live_session_threads t ON t.id = r.thread_id \
                 WHERE c.adapter_connection_id = ?1 \
                   AND c.lease_generation = ?2 \
                   AND c.released_at IS NULL \
                   AND c.control_observed_at IS NOT NULL \
                 ORDER BY c.id ASC",
            )
            .map_err(StoreError::from)?;
        let rows = stmt
            .query_map(params![conn_id, lease_gen], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, Option<String>>(3)?,
                    r.get::<_, Option<String>>(4)?,
                    r.get::<_, String>(5)?,
                    r.get::<_, Option<i64>>(6)?,
                    r.get::<_, Option<String>>(7)?,
                    r.get::<_, Option<String>>(8)?,
                    r.get::<_, Option<String>>(9)?,
                ))
            })
            .map_err(StoreError::from)?;
        for row in rows {
            let (
                h_run_id,
                h_provider,
                h_cid,
                h_gen,
                h_cstate,
                h_state,
                h_ttl,
                h_ops_json,
                h_obs_raw,
                h_source,
            ) = row.map_err(StoreError::from)?;
            let Some(ttl_ms) = h_ttl.filter(|&v| v > 0) else {
                continue;
            };
            let Some(obs_dt) = h_obs_raw.as_deref().and_then(parse_sqlite_utc) else {
                continue;
            };
            let cid_s = h_cid.as_deref().unwrap_or("").trim().to_string();
            let gen_s = h_gen.as_deref().unwrap_or("").trim().to_string();
            if cid_s.is_empty() || gen_s.is_empty() || h_run_id.trim().is_empty() {
                continue;
            }
            let granted_ops: Vec<String> = h_ops_json
                .as_deref()
                .and_then(|s| serde_json::from_str::<Value>(s).ok())
                .and_then(|v| v.as_array().cloned())
                .map(|arr| {
                    arr.into_iter()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default();
            heads.push(ControlHeadObs {
                run_id: h_run_id,
                provider: h_provider,
                connection_id: cid_s,
                lease_generation: gen_s,
                state: h_cstate.filter(|s| !s.is_empty()).unwrap_or(h_state),
                lease_ttl_ms: ttl_ms,
                granted_operations: granted_ops,
                observed_at: obs_dt,
                source: h_source
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "provider_control".to_string()),
            });
        }
    }

    match authorize_exact_control_heads(
        &run_id,
        &norm_provider,
        &conn_id,
        &lease_gen,
        operation,
        &heads,
        now,
        asserted_at,
    ) {
        Ok(()) => Ok(Ok(json!({
            "connection_id": conn_id,
            "catalog_connection_id": cat_conn_id,
            "run_id": run_id,
            "lease_generation": lease_gen,
            "identity_source": "adapter_bound",
        }))),
        Err(reason) => Ok(Err(reason)),
    }
}

pub(crate) fn interaction_dto_from_row(row: &Row<'_>) -> rusqlite::Result<Value> {
    let proj_raw: Option<String> = row.get("projection_json")?;
    let projection = proj_raw
        .as_deref()
        .and_then(|s| serde_json::from_str::<Value>(s).ok())
        .and_then(|v| bounded_pause_projection(&v, false))
        .unwrap_or(Value::Null);
    let resp_raw: Option<String> = row.get("response_payload_json")?;
    let response_payload = resp_raw
        .as_deref()
        .and_then(|s| serde_json::from_str::<Value>(s).ok())
        .filter(|v| v.is_object())
        .unwrap_or(Value::Null);
    let can_respond: i64 = row.get::<_, Option<i64>>("can_respond")?.unwrap_or(0);
    let occurred_at: Option<String> = row.get("occurred_at")?;
    let last_seen_at: Option<String> = row.get("last_seen_at")?;
    let resolved_at: Option<String> = row.get("resolved_at")?;
    let expires_at: Option<String> = row.get("expires_at")?;
    Ok(json!({
        "id": row.get::<_, String>("id")?,
        "session_id": row.get::<_, String>("session_id")?,
        "runtime_key": row.get::<_, String>("runtime_key")?,
        "run_id": row.get::<_, Option<String>>("run_id")?,
        "provider": row.get::<_, String>("provider")?,
        "request_key": row.get::<_, String>("request_key")?,
        "provider_request_id": row.get::<_, Option<String>>("provider_request_id")?,
        "source": row.get::<_, Option<String>>("source")?,
        "reply_transport": row.get::<_, Option<String>>("reply_transport")?,
        "kind": row.get::<_, String>("kind")?,
        "status": row.get::<_, String>("status")?,
        "can_respond": can_respond != 0,
        "projection": projection,
        "response_payload": response_payload,
        "response_text": row.get::<_, Option<String>>("response_text")?,
        "occurred_at": enc_opt_ts(occurred_at),
        "last_seen_at": enc_opt_ts(last_seen_at),
        "resolved_at": enc_opt_ts(resolved_at),
        "expires_at": enc_opt_ts(expires_at),
    }))
}

const INTERACTION_COLS: &str = "\
    id, session_id, runtime_key, run_id, provider, request_key, provider_request_id, \
    source, reply_transport, kind, status, can_respond, projection_json, \
    response_payload_json, response_text, occurred_at, last_seen_at, resolved_at, expires_at";

#[derive(Debug, Clone)]
pub struct PrepareControlCommandInput {
    pub operation_id: String,
    pub owner_id: i64,
    pub session_id: String,
    pub device_id: String,
    pub provider: String,
    pub command_type: String,
    pub command_id: String,
    pub capability: String,
    pub request_payload: Value,
    pub timeout_secs: i64,
}

#[derive(Debug, Clone)]
pub struct ControlCommandResultMessage {
    pub command_id: String,
    pub ok: bool,
    pub result: Value,
    pub error: Value,
    pub session_id: Option<String>,
}

impl CatalogReadStore {
    pub fn read_control_grant(
        &self,
        session_id: &str,
        device_id: &str,
        provider: &str,
        capability: &str,
        deadline_mono_ns: Option<u128>,
    ) -> Result<Value, StoreError> {
        let now = Utc::now();
        self.with_snapshot(deadline_mono_ns, |conn| {
            match resolve_canonical_live_control_grant(
                conn, session_id, provider, device_id, capability, now,
            )? {
                Ok(grant) => Ok(json!({
                    "allowed": true,
                    "reason": Value::Null,
                    "grant": grant,
                })),
                Err(reason) => Ok(json!({
                    "allowed": false,
                    "reason": reason,
                    "grant": Value::Null,
                })),
            }
        })
    }
}

impl CatalogWriteStore {
    pub fn prepare_control_command(
        &mut self,
        input: &PrepareControlCommandInput,
    ) -> Result<Value, StoreError> {
        let observed_at = Utc::now();
        let obs_ts = format_sqlite_naive_utc(observed_at);
        let exp_ts = format_sqlite_naive_utc(
            observed_at + Duration::seconds(input.timeout_secs + MACHINE_OPERATION_TIMEOUT_GRACE_SECS),
        );
        self.with_write_tx(|conn| {
            let existing: Option<(
                String,
                i64,
                Option<String>,
                String,
                Option<String>,
                String,
                String,
                i64,
                String,
            )> = conn
                .query_row(
                    "SELECT id, owner_id, session_id, device_id, provider, command_type, \
                            status, timeout_secs, request_json \
                     FROM live_machine_control_operations \
                     WHERE command_id = ?1 LIMIT 1",
                    [&input.command_id],
                    |r| {
                        Ok((
                            r.get(0)?,
                            r.get(1)?,
                            r.get(2)?,
                            r.get(3)?,
                            r.get(4)?,
                            r.get(5)?,
                            r.get(6)?,
                            r.get(7)?,
                            r.get(8)?,
                        ))
                    },
                )
                .optional()
                .map_err(StoreError::from)?;

            if let Some((
                ex_id,
                ex_oid,
                ex_sid,
                ex_dev,
                ex_prov,
                ex_ctype,
                ex_status,
                ex_timeout,
                ex_req_json,
            )) = existing
            {
                let mut stored_req = serde_json::from_str::<Value>(&ex_req_json)
                    .ok()
                    .and_then(|v| v.as_object().cloned())
                    .unwrap_or_default();
                let stored_grant = stored_req.remove("longhouse_control_grant");
                let req_matches = ex_id == input.operation_id
                    && ex_oid == input.owner_id
                    && ex_sid.as_deref().unwrap_or("") == input.session_id
                    && ex_dev == input.device_id
                    && ex_prov.as_deref().unwrap_or("") == input.provider
                    && ex_ctype == input.command_type
                    && ex_timeout == input.timeout_secs
                    && Value::Object(stored_req) == input.request_payload
                    && stored_grant.as_ref().map(|v| v.is_object()).unwrap_or(false);
                let cseq = Self::current_commit_seq(conn)?;
                if !req_matches {
                    return Ok(json!({
                        "allowed": false,
                        "reason": "idempotency_conflict",
                        "operation_id": Value::Null,
                        "grant": Value::Null,
                        "exact_replay": false,
                        "commit_seq": cseq.to_string(),
                    }));
                }
                if ex_status != "running" {
                    return Ok(json!({
                        "allowed": false,
                        "reason": "operation_finished",
                        "operation_id": Value::Null,
                        "grant": Value::Null,
                        "exact_replay": false,
                        "commit_seq": cseq.to_string(),
                    }));
                }
                let grant_res = resolve_canonical_live_control_grant(
                    conn,
                    &input.session_id,
                    &input.provider,
                    &input.device_id,
                    &input.capability,
                    observed_at,
                )?;
                let (current_grant, denial_reason) = match grant_res {
                    Ok(g) => (Some(g), None),
                    Err(r) => (None, Some(r)),
                };
                let exact_replay = match (&stored_grant, &current_grant) {
                    (Some(sg), Some(cg)) => stored_live_control_grant_matches(sg, cg),
                    _ => false,
                };
                return Ok(json!({
                    "allowed": exact_replay,
                    "reason": if exact_replay { Value::Null } else { Value::String(denial_reason.unwrap_or("grant_revoked").to_string()) },
                    "operation_id": if exact_replay { Value::String(ex_id) } else { Value::Null },
                    "grant": if exact_replay { current_grant.unwrap_or(Value::Null) } else { Value::Null },
                    "exact_replay": exact_replay,
                    "commit_seq": cseq.to_string(),
                }));
            }

            let grant = match resolve_canonical_live_control_grant(
                conn,
                &input.session_id,
                &input.provider,
                &input.device_id,
                &input.capability,
                observed_at,
            )? {
                Ok(g) => g,
                Err(reason) => {
                    let cseq = Self::current_commit_seq(conn)?;
                    return Ok(json!({
                        "allowed": false,
                        "reason": reason,
                        "commit_seq": cseq.to_string(),
                    }));
                }
            };

            let mut stored_map = input
                .request_payload
                .as_object()
                .cloned()
                .unwrap_or_default();
            stored_map.insert("longhouse_control_grant".to_string(), grant.clone());
            let req_json =
                serde_json::to_string(&Value::Object(stored_map)).unwrap_or_else(|_| "{}".into());

            conn.execute(
                "INSERT INTO live_machine_control_operations (\
                    id, owner_id, session_id, device_id, provider, command_type, command_id, \
                    status, request_json, timeout_secs, started_at, created_at, updated_at, expires_at\
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'running', ?8, ?9, ?10, ?10, ?10, ?11)",
                params![
                    input.operation_id,
                    input.owner_id,
                    input.session_id,
                    input.device_id,
                    input.provider,
                    input.command_type,
                    input.command_id,
                    req_json,
                    input.timeout_secs,
                    obs_ts,
                    exp_ts,
                ],
            )
            .map_err(StoreError::from)?;

            let commit_seq = Self::advance_commit_seq(conn, observed_at)?;
            Ok(json!({
                "allowed": true,
                "reason": Value::Null,
                "operation_id": input.operation_id,
                "grant": grant,
                "exact_replay": false,
                "commit_seq": commit_seq.to_string(),
            }))
        })
    }

    pub fn apply_control_command_result(
        &mut self,
        owner_id: i64,
        device_id: &str,
        message: &ControlCommandResultMessage,
    ) -> Result<Value, StoreError> {
        let observed_at = Utc::now();
        let obs_ts = format_sqlite_naive_utc(observed_at);

        let (matched, commit_seq) = self.with_write_tx(|conn| {
            let existing: Option<(String, String)> = conn
                .query_row(
                    "SELECT id, status FROM live_machine_control_operations \
                     WHERE command_id = ?1 AND owner_id = ?2 AND device_id = ?3 LIMIT 1",
                    params![message.command_id, owner_id, device_id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()
                .map_err(StoreError::from)?;

            let Some((op_id, op_status)) = existing else {
                let cseq = Self::current_commit_seq(conn)?;
                return Ok((false, cseq));
            };

            let mut changed = false;
            if !is_terminal_operation_status(&op_status) {
                if message.ok {
                    let res_json = serde_json::to_string(&message.result)
                        .unwrap_or_else(|_| "{}".to_string());
                    conn.execute(
                        "UPDATE live_machine_control_operations \
                         SET status = 'succeeded', result_json = ?1, error_json = NULL, \
                             finished_at = ?2, updated_at = ?2, expires_at = NULL \
                         WHERE id = ?3",
                        params![res_json, obs_ts, op_id],
                    )
                    .map_err(StoreError::from)?;
                } else {
                    let err_obj = message.error.as_object();
                    let code = err_obj
                        .and_then(|m| m.get("code"))
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                        .unwrap_or("machine_control_operation_failed");
                    let msg = err_obj
                        .and_then(|m| m.get("message"))
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                        .unwrap_or("Machine Agent control command failed");
                    let err_json = serde_json::to_string(&json!({
                        "code": code,
                        "message": msg,
                    }))
                    .unwrap_or_else(|_| "{}".to_string());
                    conn.execute(
                        "UPDATE live_machine_control_operations \
                         SET status = 'failed', error_json = ?1, \
                             finished_at = ?2, updated_at = ?2, expires_at = NULL \
                         WHERE id = ?3",
                        params![err_json, obs_ts, op_id],
                    )
                    .map_err(StoreError::from)?;
                }
                changed = true;
            }
            let cseq = if changed {
                Self::advance_commit_seq(conn, observed_at)?
            } else {
                Self::current_commit_seq(conn)?
            };
            Ok((true, cseq))
        })?;

        if matched {
            return Ok(json!({
                "matched": true,
                "match_kind": "operation",
                "commit_seq": commit_seq.to_string(),
            }));
        }

        // Fall back to settling an input receipt from a late reply.
        if let Some(settled) = self.settle_input_receipt_from_reply(owner_id, device_id, message)? {
            return Ok(json!({
                "matched": true,
                "match_kind": "input_receipt",
                "commit_seq": settled["commit_seq"],
            }));
        }

        Ok(json!({
            "matched": false,
            "match_kind": Value::Null,
            "commit_seq": commit_seq.to_string(),
        }))
    }

    fn settle_input_receipt_from_reply(
        &mut self,
        owner_id: i64,
        device_id: &str,
        message: &ControlCommandResultMessage,
    ) -> Result<Option<Value>, StoreError> {
        let observed_at = Utc::now();
        let window_floor = format_sqlite_naive_utc(
            observed_at - Duration::seconds(LATE_REPLY_RECEIPT_WINDOW_SECS),
        );
        let managed = parse_managed_control_command_id(&message.command_id);

        let matched_receipt: Option<(String, String)> = self.with_write_tx(|conn| {
            if let Some((session_id, command_type)) = managed {
                if !is_receipt_recorded_command(command_type) {
                    return Ok(None);
                }
                let mut stmt = conn
                    .prepare(
                        "SELECT id, delivery_request_id, error_json, delivery_attempts \
                         FROM live_session_input_receipts \
                         WHERE session_id = ?1 AND owner_id = ?2 \
                           AND (device_id IS NULL OR device_id = ?3) \
                           AND delivery_request_id IS NOT NULL \
                           AND status IN ('delivering', 'failed', 'delivered') \
                           AND created_at >= ?4",
                    )
                    .map_err(StoreError::from)?;
                let rows = stmt
                    .query_map(params![session_id, owner_id, device_id, window_floor], |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, Option<String>>(2)?,
                            r.get::<_, Option<i64>>(3)?,
                        ))
                    })
                    .map_err(StoreError::from)?;
                let mut matches = Vec::new();
                for r in rows {
                    let (rid, drid, err_json, attempts) = r.map_err(StoreError::from)?;
                    let seeds = receipt_command_seeds(
                        &rid,
                        Some(&drid),
                        err_json.as_deref(),
                        attempts,
                    );
                    if seeds
                        .iter()
                        .any(|s| managed_control_command_id(session_id, command_type, s) == message.command_id)
                    {
                        matches.push((rid, drid));
                    }
                }
                if matches.len() == 1 {
                    return Ok(matches.into_iter().next());
                }
                return Ok(None);
            }

            let Some(client_request_id) = parse_console_steer_command_id(&message.command_id)
            else {
                return Ok(None);
            };
            let mut matches = Vec::new();
            if let Some(ref sid) = message.session_id.as_deref().filter(|s| !s.is_empty()) {
                let mut stmt = conn
                    .prepare(
                        "SELECT id, delivery_request_id FROM live_session_input_receipts \
                         WHERE client_request_id = ?1 AND intent = 'steer' AND session_id = ?2 \
                           AND owner_id = ?3 AND (device_id IS NULL OR device_id = ?4) \
                           AND delivery_request_id IS NOT NULL \
                           AND status IN ('delivering', 'failed', 'delivered') \
                           AND created_at >= ?5",
                    )
                    .map_err(StoreError::from)?;
                let rows = stmt
                    .query_map(
                        params![client_request_id, sid, owner_id, device_id, window_floor],
                        |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
                    )
                    .map_err(StoreError::from)?;
                for r in rows {
                    matches.push(r.map_err(StoreError::from)?);
                }
            } else {
                let mut stmt = conn
                    .prepare(
                        "SELECT id, delivery_request_id FROM live_session_input_receipts \
                         WHERE client_request_id = ?1 AND intent = 'steer' \
                           AND owner_id = ?2 AND (device_id IS NULL OR device_id = ?3) \
                           AND delivery_request_id IS NOT NULL \
                           AND status IN ('delivering', 'failed', 'delivered') \
                           AND created_at >= ?4",
                    )
                    .map_err(StoreError::from)?;
                let rows = stmt
                    .query_map(
                        params![client_request_id, owner_id, device_id, window_floor],
                        |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
                    )
                    .map_err(StoreError::from)?;
                for r in rows {
                    matches.push(r.map_err(StoreError::from)?);
                }
            }
            if matches.len() == 1 {
                Ok(matches.into_iter().next())
            } else {
                Ok(None)
            }
        })?;

        let Some((receipt_id, delivery_request_id)) = matched_receipt else {
            return Ok(None);
        };

        let Some(outcome) = send_reply_outcome(
            message.ok,
            &message.result,
            &message.error,
            managed.is_some(),
        ) else {
            let cseq = self.with_write_tx(Self::current_commit_seq)?;
            return Ok(Some(json!({
                "changed": false,
                "receipt_id": receipt_id,
                "commit_seq": cseq.to_string(),
            })));
        };

        let status = if outcome.delivered {
            "delivered"
        } else if outcome.requeue {
            "queued"
        } else {
            "failed"
        };
        let err_truncated: Option<String> = if outcome.delivered {
            None
        } else {
            let raw = outcome
                .error
                .as_deref()
                .unwrap_or("session input delivery failed");
            Some(raw.chars().take(500).collect())
        };
        let finished = self.finish_queued_input(
            &receipt_id,
            &delivery_request_id,
            status,
            err_truncated.as_deref(),
            outcome.transcript_event_id.as_deref(),
            None,
        )?;
        Ok(Some(json!({
            "changed": finished.get("changed").and_then(|v| v.as_bool()).unwrap_or(false),
            "receipt_id": receipt_id,
            "commit_seq": finished["commit_seq"],
        })))
    }

    pub fn repair_expire_interaction(
        &mut self,
        session_id: &str,
        interaction_id: &str,
        expected_updated_at: DateTime<Utc>,
        expected_source: &str,
        expected_reply_transport: &str,
        now: DateTime<Utc>,
        dry_run: bool,
    ) -> Result<Value, StoreError> {
        const REASON: &str = "legacy_provider_gate_contract_invalid";
        let now_ts = format_sqlite_naive_utc(now);

        self.with_write_tx(|conn| {
            let q = format!(
                "SELECT {INTERACTION_COLS}, updated_at FROM live_interaction_requests \
                 WHERE id = ?1 AND session_id = ?2 AND status = 'pending' \
                   AND source = ?3 AND reply_transport = ?4 LIMIT 1"
            );
            let found: Option<(Value, Option<String>, String, String, Option<String>)> = conn
                .query_row(
                    &q,
                    params![
                        interaction_id,
                        session_id,
                        expected_source,
                        expected_reply_transport
                    ],
                    |r| {
                        Ok((
                            interaction_dto_from_row(r)?,
                            r.get::<_, Option<String>>("updated_at")?,
                            r.get::<_, String>("runtime_key")?,
                            r.get::<_, String>("request_key")?,
                            r.get::<_, Option<String>>("last_seen_at")?,
                        ))
                    },
                )
                .optional()
                .map_err(StoreError::from)?;

            let Some((dto, upd_raw, runtime_key, request_key, last_seen_raw)) = found else {
                let cseq = Self::current_commit_seq(conn)?;
                return Ok(json!({
                    "repaired": false,
                    "reason": "compare_and_set_failed",
                    "commit_seq": cseq.to_string(),
                }));
            };
            let upd_dt = upd_raw.as_deref().and_then(parse_sqlite_utc);
            if upd_dt != Some(expected_updated_at) {
                let cseq = Self::current_commit_seq(conn)?;
                return Ok(json!({
                    "repaired": false,
                    "reason": "compare_and_set_failed",
                    "commit_seq": cseq.to_string(),
                }));
            }
            if dry_run {
                let cseq = Self::current_commit_seq(conn)?;
                return Ok(json!({
                    "repaired": false,
                    "dry_run": true,
                    "reason": "would_expire_legacy_provider_gate_contract_invalid",
                    "interaction": dto,
                    "commit_seq": cseq.to_string(),
                }));
            }

            let new_last_seen = match last_seen_raw.as_deref().and_then(parse_sqlite_utc) {
                Some(dt) if dt > now => format_sqlite_naive_utc(dt),
                _ => now_ts.clone(),
            };
            let resp_payload = serde_json::to_string(&json!({
                "permissionDecision": "deny",
                "permissionDecisionReason": REASON,
            }))
            .unwrap_or_default();

            conn.execute(
                "UPDATE live_interaction_requests \
                 SET status = 'expired', can_respond = 0, resolved_at = ?1, \
                     last_seen_at = ?2, updated_at = ?1, \
                     response_payload_json = ?3, response_text = ?4 \
                 WHERE id = ?5 AND status = 'pending'",
                params![now_ts, new_last_seen, resp_payload, REASON, interaction_id],
            )
            .map_err(StoreError::from)?;

            // Clear matching pending_interaction_id pointer on live_runtime_state.
            let rt_row: Option<(Option<String>, Option<String>, Option<i64>)> = conn
                .query_row(
                    "SELECT pending_interaction_updated_at, updated_at, runtime_version \
                     FROM live_runtime_state \
                     WHERE runtime_key = ?1 AND pending_interaction_id = ?2 LIMIT 1",
                    params![runtime_key, request_key],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()
                .map_err(StoreError::from)?;
            if let Some((pi_upd, rt_upd, rt_ver)) = rt_row {
                let next_pi_upd = match pi_upd.as_deref().and_then(parse_sqlite_utc) {
                    Some(dt) if dt > now => format_sqlite_naive_utc(dt),
                    _ => now_ts.clone(),
                };
                let next_rt_upd = match rt_upd.as_deref().and_then(parse_sqlite_utc) {
                    Some(dt) if dt > now => format_sqlite_naive_utc(dt),
                    _ => now_ts.clone(),
                };
                let next_ver = rt_ver.unwrap_or(0) + 1;
                conn.execute(
                    "UPDATE live_runtime_state \
                     SET pending_interaction_id = NULL, pending_interaction_kind = NULL, \
                         pending_interaction_opened_at = NULL, \
                         pending_interaction_projection_json = NULL, \
                         pending_interaction_can_respond = 0, \
                         pending_interaction_updated_at = ?1, \
                         runtime_version = ?2, updated_at = ?3 \
                     WHERE runtime_key = ?4 AND pending_interaction_id = ?5",
                    params![next_pi_upd, next_ver, next_rt_upd, runtime_key, request_key],
                )
                .map_err(StoreError::from)?;
            }

            let sel = format!(
                "SELECT {INTERACTION_COLS} FROM live_interaction_requests WHERE id = ?1 LIMIT 1"
            );
            let repaired = conn
                .query_row(&sel, [interaction_id], interaction_dto_from_row)
                .map_err(StoreError::from)?;
            let commit_seq = Self::advance_commit_seq(conn, now)?;
            Ok(json!({
                "repaired": true,
                "reason": REASON,
                "interaction": repaired,
                "commit_seq": commit_seq.to_string(),
            }))
        })
    }
}
