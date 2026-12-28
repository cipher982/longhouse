//! Wire-level validation & dispatch for `session.runtime.apply.v2`
//! (Cut W8k-b2-b — the 158th and final catalogd RPC).

use std::sync::Arc;

use chrono::Utc;
use longhouse_catalog_core::runtime_events::{RuntimeEventInput, CATALOG_RUNTIME_APPLY_LIMIT};
use longhouse_catalog_core::time::parse_sqlite_utc as parse_iso_utc;
use longhouse_core::catalog_rpc::{CatalogRpcRequest, CatalogRpcResponse};
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::dispatch::{error_response, ok_response};
use crate::dispatch_writer::{map_writer_err, WriterContext};
use crate::store_runtime::JournalBatch;

fn req_nonempty_str(obj: &Map<String, Value>, key: &str, max_len: usize) -> Result<String, String> {
    let raw = obj
        .get(key)
        .and_then(|v| v.as_str())
        .map(str::trim)
        .unwrap_or("");
    if raw.is_empty() || raw.len() > max_len {
        return Err(format!("invalid or missing {key}"));
    }
    Ok(raw.to_string())
}

fn opt_uuid_str(obj: &Map<String, Value>, key: &str) -> Result<Option<String>, String> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return Ok(None);
            }
            let u = Uuid::parse_str(trimmed).map_err(|_| format!("{key} must be a valid UUID"))?;
            Ok(Some(u.to_string()))
        }
        _ => Err(format!("{key} must be a UUID string")),
    }
}

fn opt_str_max(
    obj: &Map<String, Value>,
    key: &str,
    max_len: usize,
) -> Result<Option<String>, String> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => {
            if s.len() > max_len {
                return Err(format!("{key} exceeds max length {max_len}"));
            }
            Ok(Some(s.clone()))
        }
        _ => Err(format!("{key} must be a string")),
    }
}

fn parse_runtime_event(raw: &Value) -> Result<RuntimeEventInput, String> {
    let Some(obj) = raw.as_object() else {
        return Err("runtime event must be an object".to_string());
    };
    let runtime_key = req_nonempty_str(obj, "runtime_key", 255)?;
    let session_id = opt_uuid_str(obj, "session_id")?;
    let thread_id = opt_uuid_str(obj, "thread_id")?;
    let run_id = opt_uuid_str(obj, "run_id")?;
    let provider = req_nonempty_str(obj, "provider", 64)?;
    let device_id = opt_str_max(obj, "device_id", 255)?;
    let source = req_nonempty_str(obj, "source", 64)?;
    let kind = req_nonempty_str(obj, "kind", 64)?;
    let phase = opt_str_max(obj, "phase", 64)?;
    let tool_name = opt_str_max(obj, "tool_name", 255)?;
    let occurred_at = match obj.get("occurred_at") {
        None | Some(Value::Null) => Utc::now(),
        Some(Value::String(s)) => {
            parse_iso_utc(s).ok_or_else(|| "occurred_at must be ISO-8601 UTC".to_string())?
        }
        _ => return Err("occurred_at must be a string".to_string()),
    };
    let freshness_ms = match obj.get("freshness_ms") {
        None | Some(Value::Null) => None,
        Some(Value::Number(n)) => {
            let v = n
                .as_i64()
                .ok_or_else(|| "freshness_ms must be an integer".to_string())?;
            if v < 0 {
                return Err("freshness_ms must be >= 0".to_string());
            }
            Some(v)
        }
        _ => return Err("freshness_ms must be an integer".to_string()),
    };
    let dedupe_key = req_nonempty_str(obj, "dedupe_key", 255)?;
    let payload = match obj.get("payload") {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(m)) => m.clone(),
        _ => return Err("payload must be an object".to_string()),
    };
    Ok(RuntimeEventInput {
        runtime_key,
        session_id,
        thread_id,
        run_id,
        provider,
        device_id,
        source,
        kind,
        phase,
        tool_name,
        occurred_at,
        freshness_ms,
        dedupe_key,
        payload,
    })
}

/// `journal: {id, seq}` beside the events it numbers. `seq` is a list, or the
/// bare number a one-event request sends.
fn parse_journal(key: &Value, owner: Option<i64>, events: &[Value]) -> Option<JournalBatch> {
    let id = Uuid::parse_str(key.get("id")?.as_str()?).ok()?;
    let seqs: Vec<i64> = match key.get("seq")? {
        Value::Array(items) => items.iter().map(Value::as_i64).collect::<Option<_>>()?,
        one => vec![one.as_i64()?],
    };
    let device = |event: &Value| {
        let device = event.get("device_id").and_then(Value::as_str);
        device.is_some_and(|d| !d.trim().is_empty())
    };
    let numbered = seqs.len() == events.len()
        && seqs.first().is_some_and(|first| *first > 0)
        && seqs.windows(2).all(|pair| pair[0] < pair[1]);
    (numbered && events.iter().all(device)).then_some(JournalBatch {
        id,
        owner: owner?,
        rows: seqs
            .into_iter()
            .zip(events.iter().map(Value::to_string))
            .collect(),
    })
}

pub async fn try_dispatch_runtime_request(
    ctx: Arc<WriterContext>,
    request: &CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
) -> Option<CatalogRpcResponse> {
    if request.method != "session.runtime.apply.v2" {
        return None;
    }
    let id = request.id.clone();
    let Some(obj) = request.params.as_object() else {
        return Some(error_response(
            id,
            "invalid_request",
            "params must be an object",
            false,
            None,
        ));
    };
    let Some(raw_events) = obj.get("events").and_then(|v| v.as_array()) else {
        return Some(error_response(
            id,
            "invalid_request",
            "events must be a list",
            false,
            None,
        ));
    };
    if raw_events.len() > CATALOG_RUNTIME_APPLY_LIMIT {
        return Some(error_response(
            id,
            "invalid_request",
            format!("events batch exceeds limit of {CATALOG_RUNTIME_APPLY_LIMIT}"),
            false,
            None,
        ));
    }
    let owner_id: Option<i64> = match obj.get("owner_id") {
        None | Some(Value::Null) => None,
        Some(Value::Number(n)) => match n.as_i64().filter(|&v| v > 0) {
            Some(v) => Some(v),
            None => {
                return Some(error_response(
                    id,
                    "invalid_request",
                    "owner_id must be a positive integer",
                    false,
                    None,
                ));
            }
        },
        Some(Value::String(s)) => match s.trim().parse::<i64>().ok().filter(|&v| v > 0) {
            Some(v) => Some(v),
            None => {
                return Some(error_response(
                    id,
                    "invalid_request",
                    "owner_id must be a positive integer",
                    false,
                    None,
                ));
            }
        },
        _ => {
            return Some(error_response(
                id,
                "invalid_request",
                "owner_id must be a positive integer",
                false,
                None,
            ));
        }
    };
    let journal = match obj.get("journal") {
        None => None,
        Some(key) => match parse_journal(key, owner_id, raw_events) {
            Some(journal) => Some(journal),
            None => {
                return Some(error_response(
                    id,
                    "invalid_request",
                    "expected a journal id and one rising sequence per device event",
                    false,
                    None,
                ))
            }
        },
    };
    let mut events = Vec::with_capacity(raw_events.len());
    for raw in raw_events {
        match parse_runtime_event(raw) {
            Ok(ev) => events.push(ev),
            Err(msg) => return Some(error_response(id, "invalid_request", msg, false, None)),
        }
    }
    let res = ctx
        .writer
        .submit_runtime(deadline_mono_ns, move |conn| {
            if let Some(journal) = journal {
                return crate::store_runtime::apply_journal_batch(conn, &events, &journal);
            }
            crate::writer_runtime::CatalogWriteStore::apply_session_runtime(conn, &events, owner_id)
        })
        .await;
    Some(match res {
        Ok(v) => ok_response(id, v),
        Err(e) => map_writer_err(id, e),
    })
}
