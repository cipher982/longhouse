//! Timeline and filter reads share the concurrent WAL read pool.
//! Title searches and machine summaries also run on the reader.

use std::collections::{BTreeSet, HashSet};
use std::sync::Arc;

use longhouse_catalog_core::validation::{is_canonical_uuid, strict_i64};
use longhouse_core::catalog_rpc::{CatalogRpcRequest, CatalogRpcResponse};
use serde_json::{Map, Value};

use crate::dispatch::{error_response, ok_response};
use crate::dispatch_writer::{map_read_err, WriterContext};
use crate::store::CatalogReadStore;
use crate::store_timeline::{TimelineRequest, TimelineView};

fn optional_bounded_str(
    params: &Map<String, Value>,
    field: &str,
    max_len: usize,
) -> Result<Option<String>, String> {
    match params.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) if !s.is_empty() && s.chars().count() <= max_len => {
            Ok(Some(s.clone()))
        }
        _ => Err(format!(
            "{field} must be null or contain 1 to {max_len} characters"
        )),
    }
}

fn require_bool_field(
    params: &Map<String, Value>,
    field: &str,
    default: Option<bool>,
) -> Result<bool, String> {
    match params.get(field) {
        None => default.ok_or_else(|| format!("{field} must be a boolean")),
        Some(Value::Bool(b)) => Ok(*b),
        _ => Err(format!("{field} must be a boolean")),
    }
}

/// Dispatch title searches and machine summaries.
pub fn try_dispatch_timeline_reader(
    store: &CatalogReadStore,
    request: &CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
) -> Option<CatalogRpcResponse> {
    let id = request.id.clone();
    match request.method.as_str() {
        "session.titles.search.v2" => Some(handle_search_session_titles(
            store,
            request,
            deadline_mono_ns,
            id,
        )),
        "machine.activity.summary.v2" => Some(handle_summarize_machine_activity(
            store,
            request,
            deadline_mono_ns,
            id,
        )),
        _ => None,
    }
}

/// Timeline pages and filter choices share the concurrent WAL read pool.
pub async fn try_dispatch_timeline_writer(
    ctx: Arc<WriterContext>,
    request: &CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
) -> Option<CatalogRpcResponse> {
    let parsed = match request.method.as_str() {
        "session.timeline.list.v2" => parse_list_session_timeline(&request.params),
        "session.timeline.filters.read.v2" => parse_timeline_filters(&request.params),
        _ => return None,
    };
    let id = request.id.clone();
    let req = match parsed {
        Ok(r) => r,
        Err(msg) => return Some(error_response(id, "invalid_request", msg, false, None)),
    };
    let ctx_read = Arc::clone(&ctx);
    let req_id = id.clone();
    Some(
        match tokio::task::spawn_blocking(move || {
            ctx_read
                .read_store
                .list_session_timeline(&req, deadline_mono_ns)
        })
        .await
        {
            Ok(Ok(res)) => ok_response(id, res),
            Ok(Err(e)) => map_read_err(id, e),
            Err(e) => error_response(req_id, "internal", e.to_string(), false, None),
        },
    )
}

fn handle_search_session_titles(
    store: &CatalogReadStore,
    request: &CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
    id: String,
) -> CatalogRpcResponse {
    let Some(raw) = request.params.as_object() else {
        return error_response(
            id,
            "invalid_request",
            "session.titles.search.v2 has invalid parameters",
            false,
            None,
        );
    };
    let mut params = raw.clone();
    params.entry("device_id".to_string()).or_insert(Value::Null);
    const EXPECTED: &[&str] = &[
        "owner_id",
        "query",
        "project",
        "provider",
        "environment",
        "device_id",
        "include_test",
        "include_automation",
        "days_back",
        "limit",
    ];
    let expected: HashSet<&str> = EXPECTED.iter().copied().collect();
    let actual: HashSet<&str> = params.keys().map(String::as_str).collect();
    if actual != expected {
        return error_response(
            id,
            "invalid_request",
            "session.titles.search.v2 has invalid parameters",
            false,
            None,
        );
    }
    let Some(owner_id) = params
        .get("owner_id")
        .and_then(strict_i64)
        .filter(|&n| n > 0)
    else {
        return error_response(
            id,
            "invalid_request",
            "owner_id must be a positive integer",
            false,
            None,
        );
    };
    let Some(query) = params
        .get("query")
        .and_then(Value::as_str)
        .map(str::to_string)
    else {
        return error_response(id, "invalid_request", "query must be a string", false, None);
    };
    let project = match optional_bounded_str(&params, "project", 255) {
        Ok(v) => v,
        Err(msg) => return error_response(id, "invalid_request", msg, false, None),
    };
    let provider = match optional_bounded_str(&params, "provider", 64) {
        Ok(v) => v,
        Err(msg) => return error_response(id, "invalid_request", msg, false, None),
    };
    let environment = match optional_bounded_str(&params, "environment", 32) {
        Ok(v) => v,
        Err(msg) => return error_response(id, "invalid_request", msg, false, None),
    };
    let device_id = match optional_bounded_str(&params, "device_id", 255) {
        Ok(v) => v,
        Err(msg) => return error_response(id, "invalid_request", msg, false, None),
    };
    let include_test = match require_bool_field(&params, "include_test", None) {
        Ok(v) => v,
        Err(msg) => return error_response(id, "invalid_request", msg, false, None),
    };
    let include_automation = match require_bool_field(&params, "include_automation", None) {
        Ok(v) => v,
        Err(msg) => return error_response(id, "invalid_request", msg, false, None),
    };
    let days_back = match params.get("days_back") {
        Some(Value::Null) => None,
        Some(v) => match strict_i64(v).filter(|&n| (1..=3_650).contains(&n)) {
            Some(n) => Some(n),
            None => {
                return error_response(
                    id,
                    "invalid_request",
                    "days_back must be null or an integer from 1 through 3650",
                    false,
                    None,
                );
            }
        },
        None => None,
    };
    let Some(limit) = params
        .get("limit")
        .and_then(strict_i64)
        .filter(|&n| (1..=200).contains(&n))
    else {
        return error_response(
            id,
            "invalid_request",
            "limit must be an integer from 1 through 200",
            false,
            None,
        );
    };

    let req = TimelineRequest {
        project,
        provider,
        environment,
        include_test,
        hide_autonomous: true,
        include_automation,
        include_hidden: false,
        device_id,
        days_back,
        limit,
        offset: 0,
        owner_id: Some(owner_id),
        view: TimelineView::Titles(query),
        session_ids: None,
    };
    match store.list_session_timeline(&req, deadline_mono_ns) {
        Ok(res) => ok_response(id, res),
        Err(e) => map_read_err(id, e),
    }
}

fn handle_summarize_machine_activity(
    store: &CatalogReadStore,
    request: &CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
    id: String,
) -> CatalogRpcResponse {
    let Some(params) = request.params.as_object() else {
        return error_response(
            id,
            "invalid_request",
            "machine.activity.summary.v2 has invalid parameters",
            false,
            None,
        );
    };
    if params.len() != 3 + usize::from(params.contains_key("timezone"))
        || !params.contains_key("owner_id")
        || !params.contains_key("days_back")
        || !params.contains_key("utc_offset_minutes")
    {
        return error_response(
            id,
            "invalid_request",
            "machine.activity.summary.v2 has invalid parameters",
            false,
            None,
        );
    }
    let Some(owner_id) = params
        .get("owner_id")
        .and_then(strict_i64)
        .filter(|&n| n > 0)
    else {
        return error_response(
            id,
            "invalid_request",
            "owner_id must be a positive integer",
            false,
            None,
        );
    };
    let Some(days_back) = params
        .get("days_back")
        .and_then(strict_i64)
        .filter(|&n| (1..=30).contains(&n))
    else {
        return error_response(
            id,
            "invalid_request",
            "days_back must be an integer from 1 through 30",
            false,
            None,
        );
    };
    let Some(utc_offset) = params
        .get("utc_offset_minutes")
        .and_then(strict_i64)
        .filter(|&n| (-840..=840).contains(&n))
    else {
        return error_response(
            id,
            "invalid_request",
            "utc_offset_minutes must be an integer from -840 through 840",
            false,
            None,
        );
    };

    let timezone = match params.get("timezone") {
        None | Some(Value::Null) => None,
        Some(value) => match value.as_str().and_then(|s| s.parse::<chrono_tz::Tz>().ok()) {
            Some(zone) => Some(zone),
            None => return error_response(id, "invalid_request", "Unknown timezone", false, None),
        },
    };
    let req = TimelineRequest {
        project: None,
        provider: None,
        environment: None,
        include_test: false,
        hide_autonomous: true,
        include_automation: false,
        include_hidden: false,
        device_id: None,
        days_back: Some(days_back),
        limit: 1,
        offset: 0,
        owner_id: Some(owner_id),
        view: TimelineView::MachineActivity {
            utc_offset_minutes: utc_offset as i32,
            timezone,
        },
        session_ids: None,
    };
    match store.list_session_timeline(&req, deadline_mono_ns) {
        Ok(res) => ok_response(id, res),
        Err(e) => map_read_err(id, e),
    }
}

fn parse_timeline_filters(raw: &Value) -> Result<TimelineRequest, String> {
    let params = raw
        .as_object()
        .filter(|p| p.len() == 3)
        .ok_or("expected owner_id, days_back and include_hidden")?;
    let owner_id = params
        .get("owner_id")
        .and_then(strict_i64)
        .filter(|&n| n > 0)
        .ok_or("owner_id must be a positive integer")?;
    let days_back = params
        .get("days_back")
        .and_then(strict_i64)
        .filter(|n| (1..=3650).contains(n))
        .ok_or("days_back must be between 1 and 3650")?;
    let include_hidden = require_bool_field(params, "include_hidden", None)?;
    Ok(TimelineRequest {
        view: TimelineView::Filters,
        owner_id: Some(owner_id),
        days_back: Some(days_back),
        include_hidden,
        include_test: include_hidden,
        hide_autonomous: !include_hidden,
        include_automation: include_hidden,
        project: None,
        provider: None,
        device_id: None,
        environment: None,
        limit: 300,
        offset: 0,
        session_ids: None,
    })
}

fn parse_list_session_timeline(raw: &Value) -> Result<TimelineRequest, String> {
    let Some(obj) = raw.as_object() else {
        return Err("session.timeline.list.v2 has invalid parameters".to_string());
    };
    let mut params = obj.clone();
    params
        .entry("include_hidden".to_string())
        .or_insert(Value::Bool(false));
    let raw_session_ids = params.remove("session_ids");

    const BASE: &[&str] = &[
        "project",
        "provider",
        "environment",
        "include_test",
        "hide_autonomous",
        "include_automation",
        "include_hidden",
        "device_id",
        "days_back",
        "limit",
        "offset",
    ];
    let base_set: HashSet<&str> = BASE.iter().copied().collect();
    let mut canonical_set = base_set.clone();
    canonical_set.insert("owner_id");
    canonical_set.insert("include_state_heads");

    let actual: HashSet<&str> = params.keys().map(String::as_str).collect();
    let is_canonical = if actual == canonical_set {
        true
    } else if actual == base_set {
        false
    } else {
        return Err("session.timeline.list.v2 has invalid parameters".to_string());
    };

    let session_ids = match raw_session_ids {
        None | Some(Value::Null) => None,
        Some(v) => {
            if !is_canonical {
                return Err("session_ids requires an owner-scoped canonical read".to_string());
            }
            let Some(arr) = v.as_array() else {
                return Err("session_ids must list 1 to 200 session ids".to_string());
            };
            if arr.is_empty() || arr.len() > 200 {
                return Err("session_ids must list 1 to 200 session ids".to_string());
            }
            let mut dedup: BTreeSet<String> = BTreeSet::new();
            for item in arr {
                let Some(s) = item.as_str() else {
                    return Err("session_ids must be canonical UUIDs".to_string());
                };
                if !is_canonical_uuid(s) {
                    return Err("session_ids must be canonical UUIDs".to_string());
                }
                dedup.insert(s.to_string());
            }
            Some(dedup.into_iter().collect::<Vec<_>>())
        }
    };

    let project = optional_bounded_str(&params, "project", 255)?;
    let provider = optional_bounded_str(&params, "provider", 64)?;
    let environment = optional_bounded_str(&params, "environment", 32)?;
    let device_id = optional_bounded_str(&params, "device_id", 255)?;
    let include_test = require_bool_field(&params, "include_test", None)?;
    let hide_autonomous = require_bool_field(&params, "hide_autonomous", None)?;
    let include_automation = require_bool_field(&params, "include_automation", None)?;
    let include_hidden = require_bool_field(&params, "include_hidden", Some(false))?;

    let Some(days_back) = params
        .get("days_back")
        .and_then(strict_i64)
        .filter(|&n| (1..=3_650).contains(&n))
    else {
        return Err("days_back must be an integer from 1 through 3650".to_string());
    };
    let Some(limit) = params
        .get("limit")
        .and_then(strict_i64)
        .filter(|&n| (1..=200).contains(&n))
    else {
        return Err("limit must be an integer from 1 through 200".to_string());
    };
    let Some(offset) = params
        .get("offset")
        .and_then(strict_i64)
        .filter(|&n| (0..=1_000_000).contains(&n))
    else {
        return Err("offset must be an integer from 0 through 1000000".to_string());
    };

    let (owner_id, include_state_heads) = if is_canonical {
        let Some(oid) = params
            .get("owner_id")
            .and_then(strict_i64)
            .filter(|&n| n > 0)
        else {
            return Err("owner_id must be a positive integer".to_string());
        };
        if params.get("include_state_heads") != Some(&Value::Bool(true)) {
            return Err("include_state_heads must be true".to_string());
        }
        (Some(oid), true)
    } else {
        (None, false)
    };

    Ok(TimelineRequest {
        project,
        provider,
        environment,
        include_test,
        hide_autonomous,
        include_automation,
        include_hidden,
        device_id,
        days_back: Some(days_back),
        limit,
        offset,
        owner_id,
        view: if include_state_heads {
            TimelineView::Page
        } else {
            TimelineView::LegacyPage
        },
        session_ids,
    })
}
