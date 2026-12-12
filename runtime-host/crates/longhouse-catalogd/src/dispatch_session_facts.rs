//! Read-side RPC dispatcher for session fact reads & shadow state:
//! - `session.read.v2`
//! - `session.read.batch.v2`
//! - `session.shadow_state.read.v2`
//! - `session.shadow_state.read.batch.v2`
//! - `session.shadow_state.health.v2`

use longhouse_catalog_core::validation::{is_canonical_uuid, require_exact_keys, strict_i64};
use longhouse_core::catalog_rpc::{CatalogRpcRequest, CatalogRpcResponse};
use serde_json::Value;
use std::collections::HashSet;

use crate::dispatch::{error_response, ok_response};
use crate::dispatch_writer::map_read_err;
use crate::store::CatalogReadStore;

fn is_uuid_val(v: &Value) -> bool {
    v.as_str().map(is_canonical_uuid).unwrap_or(false)
}

pub fn try_dispatch_session_facts_read(
    store: &CatalogReadStore,
    request: &CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
) -> Option<CatalogRpcResponse> {
    let id = request.id.clone();

    match request.method.as_str() {
        "session.read.v2" => {
            let Some(obj) = request.params.as_object() else {
                return Some(error_response(
                    id,
                    "invalid_request",
                    "session.read.v2 requires session_id and optional owner_id",
                    false,
                    None,
                ));
            };
            let allowed: HashSet<&str> = ["session_id", "owner_id"].into_iter().collect();
            if !obj.contains_key("session_id")
                || obj.keys().any(|k| !allowed.contains(k.as_str()))
            {
                return Some(error_response(
                    id,
                    "invalid_request",
                    "session.read.v2 requires session_id and optional owner_id",
                    false,
                    None,
                ));
            }
            if !is_uuid_val(&obj["session_id"]) {
                return Some(error_response(
                    id,
                    "invalid_request",
                    "session_id must be a canonical UUID",
                    false,
                    None,
                ));
            }
            let owner_id = match obj.get("owner_id") {
                None | Some(Value::Null) => None,
                Some(v) => match strict_i64(v).filter(|&n| n > 0) {
                    Some(n) => Some(n),
                    None => {
                        return Some(error_response(
                            id,
                            "invalid_request",
                            "owner_id must be a positive integer",
                            false,
                            None,
                        ))
                    }
                },
            };
            let sid = obj["session_id"].as_str().unwrap_or("");
            Some(match store.read_session(sid, owner_id, deadline_mono_ns) {
                Ok(v) => ok_response(id, v),
                Err(e) => map_read_err(id, e),
            })
        }

        "session.read.batch.v2" => {
            let Some(obj) = request.params.as_object() else {
                return Some(error_response(
                    id,
                    "invalid_request",
                    "session.read.batch.v2 has invalid parameters",
                    false,
                    None,
                ));
            };
            let allowed: HashSet<&str> = ["session_ids", "owner_id"].into_iter().collect();
            if !obj.contains_key("session_ids")
                || obj.keys().any(|k| !allowed.contains(k.as_str()))
            {
                return Some(error_response(
                    id,
                    "invalid_request",
                    "session.read.batch.v2 has invalid parameters",
                    false,
                    None,
                ));
            }
            let Some(sids_arr) = obj["session_ids"].as_array() else {
                return Some(error_response(
                    id,
                    "invalid_request",
                    "session_ids must contain 1 to 20 UUIDs",
                    false,
                    None,
                ));
            };
            if sids_arr.is_empty() || sids_arr.len() > 20 {
                return Some(error_response(
                    id,
                    "invalid_request",
                    "session_ids must contain 1 to 20 UUIDs",
                    false,
                    None,
                ));
            }
            let mut sids = Vec::with_capacity(sids_arr.len());
            let mut seen = HashSet::new();
            for v in sids_arr {
                if !is_uuid_val(v) {
                    return Some(error_response(
                        id,
                        "invalid_request",
                        "session_ids must be unique canonical UUIDs",
                        false,
                        None,
                    ));
                }
                let s = v.as_str().unwrap().to_string();
                if !seen.insert(s.clone()) {
                    return Some(error_response(
                        id,
                        "invalid_request",
                        "session_ids must be unique canonical UUIDs",
                        false,
                        None,
                    ));
                }
                sids.push(s);
            }
            let owner_id = match obj.get("owner_id") {
                None | Some(Value::Null) => None,
                Some(v) => match strict_i64(v).filter(|&n| n > 0) {
                    Some(n) => Some(n),
                    None => {
                        return Some(error_response(
                            id,
                            "invalid_request",
                            "owner_id must be a positive integer",
                            false,
                            None,
                        ))
                    }
                },
            };
            Some(match store.read_sessions(&sids, owner_id, deadline_mono_ns) {
                Ok(v) => ok_response(id, v),
                Err(e) => map_read_err(id, e),
            })
        }

        "session.shadow_state.read.v2" => {
            let params = match require_exact_keys(
                &request.params,
                &["session_id", "owner_id"],
                "session.shadow_state.read.v2 requires session_id and owner_id",
            ) {
                Ok(p) => p,
                Err(e) => return Some(error_response(id, "invalid_request", e.message, false, None)),
            };
            if !is_uuid_val(&params["session_id"]) {
                return Some(error_response(
                    id,
                    "invalid_request",
                    "session_id must be a canonical UUID",
                    false,
                    None,
                ));
            }
            let Some(owner_id) = strict_i64(&params["owner_id"]).filter(|&n| n > 0) else {
                return Some(error_response(
                    id,
                    "invalid_request",
                    "owner_id must be a positive integer",
                    false,
                    None,
                ));
            };
            let sid = params["session_id"].as_str().unwrap_or("");
            Some(match store.read_shadow_session_state(sid, owner_id, deadline_mono_ns) {
                Ok(v) => ok_response(id, v),
                Err(e) => map_read_err(id, e),
            })
        }

        "session.shadow_state.read.batch.v2" => {
            let params = match require_exact_keys(
                &request.params,
                &["session_ids", "owner_id"],
                "session.shadow_state.read.batch.v2 requires session_ids and owner_id",
            ) {
                Ok(p) => p,
                Err(e) => return Some(error_response(id, "invalid_request", e.message, false, None)),
            };
            let Some(sids_arr) = params["session_ids"].as_array() else {
                return Some(error_response(
                    id,
                    "invalid_request",
                    "session_ids must contain 1 to 20 UUIDs",
                    false,
                    None,
                ));
            };
            if sids_arr.is_empty() || sids_arr.len() > 20 {
                return Some(error_response(
                    id,
                    "invalid_request",
                    "session_ids must contain 1 to 20 UUIDs",
                    false,
                    None,
                ));
            }
            let mut sids = Vec::with_capacity(sids_arr.len());
            let mut seen = HashSet::new();
            for v in sids_arr {
                if !is_uuid_val(v) {
                    return Some(error_response(
                        id,
                        "invalid_request",
                        "session_ids must be unique canonical UUIDs",
                        false,
                        None,
                    ));
                }
                let s = v.as_str().unwrap().to_string();
                if !seen.insert(s.clone()) {
                    return Some(error_response(
                        id,
                        "invalid_request",
                        "session_ids must be unique canonical UUIDs",
                        false,
                        None,
                    ));
                }
                sids.push(s);
            }
            let Some(owner_id) = strict_i64(&params["owner_id"]).filter(|&n| n > 0) else {
                return Some(error_response(
                    id,
                    "invalid_request",
                    "owner_id must be a positive integer",
                    false,
                    None,
                ));
            };
            Some(match store.read_shadow_sessions_state(&sids, owner_id, deadline_mono_ns) {
                Ok(v) => ok_response(id, v),
                Err(e) => map_read_err(id, e),
            })
        }

        "session.shadow_state.health.v2" => {
            let params = match require_exact_keys(
                &request.params,
                &["owner_id"],
                "session.shadow_state.health.v2 requires owner_id",
            ) {
                Ok(p) => p,
                Err(e) => return Some(error_response(id, "invalid_request", e.message, false, None)),
            };
            let Some(owner_id) = strict_i64(&params["owner_id"]).filter(|&n| n > 0) else {
                return Some(error_response(
                    id,
                    "invalid_request",
                    "owner_id must be a positive integer",
                    false,
                    None,
                ));
            };
            Some(match store.read_shadow_session_state_health(owner_id, deadline_mono_ns) {
                Ok(v) => ok_response(id, v),
                Err(e) => map_read_err(id, e),
            })
        }

        _ => None,
    }
}
