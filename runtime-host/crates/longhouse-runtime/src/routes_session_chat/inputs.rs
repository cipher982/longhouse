//! Unified session input path (`POST /input`, `POST /inputs-multipart`),
//! input listing/cancellation, and explicit live send/interrupt/terminate handlers.

use std::collections::HashMap;
use std::time::Duration;

use axum::extract::rejection::JsonRejection;
use axum::extract::{Path as AxumPath, Query, Request, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use chrono::{Duration as ChronoDuration, Utc};
use longhouse_catalog_core::inputs::{delivery_was_unknown, MAX_DELIVERY_AGE_SECS};
use longhouse_catalog_core::session_views::input_activity_state;
use serde::{Deserialize, Deserializer};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::http_util::{json_err, str_field};
use crate::routes_auth::{authenticate_user, AuthenticatedCaller};
use crate::transcript_render::{input_origins_by_event, served_event_id};
use crate::AppState;

use super::attachments::{
    delete_uploads_for_receipt, parse_multipart_input, store_uploads_for_receipt,
    validate_uploaded_attachments, InputUpload, InputUploads,
};
use super::input_drain::{finish_delivered, finish_receipt, schedule_release_after_send};
use super::{
    assert_live_session_action_available, attachments_supported, console_steer_command_id,
    console_turn_outcome, console_turn_receipt_json, dispatch_managed_control_command,
    input_error_detail, is_slash_command, load_owned_session, machine_supports_capability,
    managed_control_command_id, normalize_failure_code, parse_uuid_400, project_receipt_summary,
    provider_supports_steer, ptr_str, require_agent_session_open_for_input,
    resolve_automated_input_source, resolve_console_effort, slash_command_runs_mid_turn,
    stamp_owner_input_soon, validate_session_input_utf8_size, verify_device_agents_caller,
    wrap_automated_input_text, LoadedSession, ANTIGRAVITY_DURABLE_SEND_CLAIM_WAIT_SECS,
    ANTIGRAVITY_DURABLE_SEND_RPC_TIMEOUT_SECS, ANTIGRAVITY_STEER_CLAIM_WAIT_SECS,
    ANTIGRAVITY_STEER_RPC_TIMEOUT_SECS, CONSOLE_STEER_ATTACHMENTS_CAPABILITY,
    CONSOLE_STEER_REPLY_TIMEOUT_SECS, CONSOLE_TURN_STEER_COMMAND, CONTROL_COMMAND_TIMEOUT_SECS,
    INPUT_FAILED_STATUS, INPUT_INTENT_AUTO, INPUT_INTENT_FOLLOW_UP, INPUT_INTENT_STEER,
    INPUT_OUTCOME_UNKNOWN_STATUS, INPUT_STATUS_CANCELLED, INPUT_STATUS_DELIVERED,
    INPUT_STATUS_DELIVERING, INPUT_STATUS_FAILED, INPUT_STATUS_QUEUED,
    MANAGED_CONTROL_COMMAND_INTERRUPT, MANAGED_CONTROL_COMMAND_SEND_TEXT,
    MANAGED_CONTROL_COMMAND_STEER_TEXT, MANAGED_CONTROL_COMMAND_TERMINATE,
    MAX_MULTIPART_BODY_BYTES, MAX_QUEUED_PER_SESSION, SESSION_LOCK_TTL_SECS,
    STEERABLE_ACTIVITY_STATES, TURN_START_DISPATCHABLE_ACTIVITY_STATES,
};

// ---------------------------------------------------------------------------
// 3 & 4. Unified Session Input Path (`POST /input`, `POST /inputs-multipart`)
// ---------------------------------------------------------------------------

/// Deserializes a JSON key that distinguishes absent (`None`), explicit `null`
/// (`Some(None)`), and a value (`Some(Some(T))`) without cloning a `Value` DOM.
fn deserialize_present_option<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

#[derive(Debug, Deserialize)]
pub struct SessionInputRequest {
    text: String,
    #[serde(default = "default_auto_intent")]
    intent: String,
    client_request_id: String,
    #[serde(default)]
    report_id: Option<String>,
    #[serde(default, deserialize_with = "deserialize_present_option")]
    model: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_present_option")]
    effort: Option<Option<String>>,
    #[serde(default)]
    source: Option<String>,
}

fn default_auto_intent() -> String {
    INPUT_INTENT_AUTO.to_string()
}

fn rejected_input_err(status: StatusCode, code: &str, msg: &str, crid: &str) -> Response {
    json_err(
        status,
        input_error_detail(code, msg, "rejected", None, Some(crid), None, None),
    )
}

fn unknown_input_err(
    status: StatusCode,
    code: &str,
    msg: &str,
    crid: &str,
    receipt_id: Option<&str>,
) -> Response {
    json_err(
        status,
        input_error_detail(code, msg, "unknown", None, Some(crid), receipt_id, None),
    )
}

#[allow(clippy::too_many_arguments)]
fn receipt_upsert_payload(
    owner_id: i64,
    session: &LoadedSession,
    provider: &str,
    device_id: Option<&str>,
    text: &str,
    intent: &str,
    status: &str,
    crid: &str,
    payload_digest: Option<&str>,
    control_command_id: Option<&str>,
    delivery_request_id: Option<&str>,
    expires_at: Option<&str>,
    automated: bool,
) -> Value {
    json!({
        "receipt": {
            "automated": automated,
            "owner_id": owner_id,
            "session_id": session.id,
            "provider": provider,
            "text": text,
            "intent": intent,
            "status": status,
            "client_request_id": crid,
            "payload_digest": payload_digest,
            "device_id": device_id,
            "thread_id": session.primary_thread_id,
            "control_command_id": control_command_id,
            "delivery_request_id": delivery_request_id,
            "error": Value::Null,
            "expires_at": expires_at,
        }
    })
}

fn admission_blocked_err(blocked: &Value, crid: &str) -> Response {
    rejected_input_err(
        StatusCode::CONFLICT,
        str_field(blocked, "code").unwrap_or("input_refused"),
        str_field(blocked, "message").unwrap_or("This session refuses automated input."),
        crid,
    )
}

/// The receipt a `client_request_id` already has. `Err` when the catalog could
/// not say: sending then could deliver the input twice.
async fn read_existing_receipt(
    state: &AppState,
    owner_id: i64,
    session_id: &str,
    crid: &str,
) -> Result<Option<Value>, Response> {
    match state
        .catalog
        .call(
            "session.input.receipt.read.v2",
            json!({
                "owner_id": owner_id,
                "session_id": session_id,
                "client_request_id": crid,
            }),
        )
        .await
    {
        Ok(v) if v.get("found").and_then(Value::as_bool) == Some(true) => {
            Ok(v.get("receipt").filter(|r| r.is_object()).cloned())
        }
        Ok(_) => Ok(None),
        Err(_) => Err(unknown_input_err(
            StatusCode::SERVICE_UNAVAILABLE,
            "input_receipt_unknown",
            "The server could not confirm this operation; retry with the same client_request_id.",
            crid,
            None,
        )),
    }
}

/// Answer a repeated request from the receipt it already has. Nothing is sent
/// again, whatever the receipt says: a delivery whose outcome is unknown may
/// have reached the provider, so it stays `unknown` until evidence settles it.
fn replay_receipt_response(
    state: &AppState,
    owner_id: i64,
    req: &NormalizedInputRequest,
    payload_digest: Option<&str>,
    existing: &Value,
) -> Response {
    let crid = &req.client_request_id;
    let turn = existing.get("turn").filter(|t| t.is_object());
    let ex_status = str_field(existing, "status").unwrap_or(INPUT_STATUS_QUEUED);
    let ex_id = str_field(existing, "id");
    let same_text = existing.get("text").and_then(Value::as_str) == Some(req.text.as_str());
    // A Console turn keeps its attachment digest on the turn, not the receipt.
    let same_files =
        turn.is_some() || existing.get("payload_digest").and_then(Value::as_str) == payload_digest;
    if !same_text || !same_files {
        return json_err(
            StatusCode::CONFLICT,
            input_error_detail(
                "input_conflict",
                "client_request_id was reused with different content",
                "accepted",
                Some(ex_status),
                Some(crid),
                ex_id,
                None,
            ),
        );
    }
    let unknown = delivery_was_unknown(ex_status, str_field(existing, "error_json"));
    if matches!(ex_status, INPUT_STATUS_FAILED | INPUT_STATUS_CANCELLED) && !unknown {
        return json_err(
            StatusCode::CONFLICT,
            input_error_detail(
                "input_already_rejected",
                "This submitted input already reached a terminal delivery state.",
                "accepted",
                Some(ex_status),
                Some(crid),
                ex_id,
                None,
            ),
        );
    }
    let outcome = match ex_status {
        INPUT_STATUS_DELIVERED => "sent",
        INPUT_STATUS_QUEUED => "queued",
        _ => "unknown",
    };
    (
        StatusCode::OK,
        Json(json!({
            "outcome": outcome,
            "disposition": "accepted",
            "input_id": existing
                .get("archive_session_input_id")
                .cloned()
                .unwrap_or(Value::Null),
            "live_input_id": ex_id,
            "client_request_id": crid,
            "turn": turn.map(|t| console_turn_receipt_json(t, ex_id)),
            "intent": str_field(existing, "intent").unwrap_or(&req.intent),
            "queued": [],
            "receipt": project_optional_receipt(state, owner_id, Some(existing)),
        })),
    )
        .into_response()
}

/// Insert this input's receipt. `Ok` hands the caller the only right to deliver
/// it. `Err` is the answer to return: another request with the same id got
/// there first, the session refuses automated input, or the catalog could not say.
async fn admit_receipt(
    state: &AppState,
    owner_id: i64,
    req: &NormalizedInputRequest,
    payload_digest: Option<&str>,
    payload: Value,
) -> Result<Value, Response> {
    let crid = &req.client_request_id;
    let Ok(admitted) = state
        .catalog
        .call("session.input.receipt.upsert.v2", payload)
        .await
    else {
        return Err(unknown_input_err(
            StatusCode::SERVICE_UNAVAILABLE,
            "input_receipt_unknown",
            "The server could not confirm this operation; retry with the same client_request_id.",
            crid,
            None,
        ));
    };
    if let Some(blocked) = admitted.get("blocked").filter(|b| b.is_object()) {
        return Err(admission_blocked_err(blocked, crid));
    }
    match admitted.get("receipt").filter(|r| r.is_object()) {
        Some(_) if admitted.get("created").and_then(Value::as_bool) == Some(true) => Ok(admitted),
        Some(existing) => Err(replay_receipt_response(
            state,
            owner_id,
            req,
            payload_digest,
            existing,
        )),
        None => Err(unknown_input_err(
            StatusCode::SERVICE_UNAVAILABLE,
            "input_receipt_unknown",
            "The server could not confirm this operation; retry with the same client_request_id.",
            crid,
            None,
        )),
    }
}

/// Drop the receipt of an input that certainly did not reach the provider, so
/// the same request may be sent again. A receipt a Console turn owns stays.
async fn withdraw_receipt(
    state: &AppState,
    session_id: &str,
    receipt_id: &str,
    delivery_request_id: &str,
) {
    if receipt_id.is_empty() {
        return;
    }
    let _ = state
        .catalog
        .call(
            "session.input.steer.withdraw.v2",
            json!({
                "session_id": session_id,
                "receipt_id": receipt_id,
                "delivery_request_id": delivery_request_id,
            }),
        )
        .await;
}

fn project_optional_receipt(state: &AppState, owner_id: i64, receipt: Option<&Value>) -> Value {
    receipt
        .filter(|v| v.is_object())
        .map(|r| project_receipt_summary(r, owner_id, state.auth.jwt_secret.as_deref()))
        .unwrap_or(Value::Null)
}

fn session_input_activity_state(session: &LoadedSession) -> String {
    let proj = &session.session_state;
    input_activity_state(
        &proj.mode,
        proj.run.is_some(),
        &proj.activity.state,
        proj.activity.raw_kind.as_deref(),
        proj.control.is_some(),
        proj.control.as_ref().map(|c| c.connection.as_str()),
        proj.control.as_ref().and_then(|c| c.terminal_attached),
    )
}

#[derive(Clone)]
pub(super) struct NormalizedInputRequest {
    pub(super) text: String,
    pub(super) intent: String,
    pub(super) client_request_id: String,
    pub(super) report_id: Option<String>,
    pub(super) model_specified: bool,
    pub(super) model: Option<String>,
    pub(super) effort_specified: bool,
    pub(super) effort: Option<String>,
    /// No human sent this (an agent, a machine token). The catalog refuses it
    /// on a closed or Done session.
    pub(super) automated: bool,
}

/// A steer the running turn definitely refused, on its way to being the next
/// Console turn: the receipt it already has and the images already stored for it.
pub(super) struct RefusedSteer<'a> {
    receipt_id: &'a str,
    delivery_request_id: &'a str,
    attachment_refs: Vec<Value>,
}

pub(super) async fn enqueue_console_turn_input(
    state: &AppState,
    session: &LoadedSession,
    owner_id: i64,
    req: &NormalizedInputRequest,
    uploads: Option<&InputUploads>,
    refused_steer: Option<&RefusedSteer<'_>>,
) -> Response {
    let crid = &req.client_request_id;
    let resolved_effort = if req.effort_specified {
        match resolve_console_effort(&session.provider, req.effort.as_deref()) {
            Ok(e) => e,
            Err(msg) => {
                return rejected_input_err(StatusCode::BAD_REQUEST, "invalid_effort", &msg, crid);
            }
        }
    } else {
        None
    };

    let console_intent = if req.intent == INPUT_INTENT_FOLLOW_UP {
        INPUT_INTENT_FOLLOW_UP
    } else {
        INPUT_INTENT_AUTO
    };

    let mut group_id: Option<String> = None;
    let mut stored_refs: Vec<Value> = Vec::new();

    if let Some(refused) = refused_steer {
        stored_refs = refused.attachment_refs.clone();
    } else if let Some(up) = uploads {
        let existing = match read_existing_receipt(state, owner_id, &session.id, crid).await {
            Ok(existing) => existing,
            Err(resp) => return resp,
        };
        if existing.is_none() {
            let gid = Uuid::new_v4().hyphenated().to_string();
            match store_uploads_for_receipt(state, up, owner_id, &session.id, &gid, true).await {
                Ok(refs) => {
                    group_id = Some(gid);
                    stored_refs = refs;
                }
                Err(_) => {
                    return json_err(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        input_error_detail(
                            "attachment_store_failed",
                            "failed to store attachments",
                            "rejected",
                            None,
                            Some(crid),
                            None,
                            None,
                        ),
                    );
                }
            }
        }
    }

    let mut turn_obj = Map::new();
    turn_obj.insert("session_id".to_string(), json!(session.id));
    turn_obj.insert("owner_id".to_string(), json!(owner_id));
    turn_obj.insert("message".to_string(), json!(req.text));
    turn_obj.insert("client_request_id".to_string(), json!(crid));
    turn_obj.insert("receipt_id".to_string(), json!(group_id));
    turn_obj.insert("report_id".to_string(), json!(req.report_id));
    turn_obj.insert("attachments".to_string(), json!(stored_refs));
    turn_obj.insert(
        "attachments_digest".to_string(),
        json!(uploads.map(|u| u.console_digest.as_str())),
    );
    turn_obj.insert("intent".to_string(), json!(console_intent));
    turn_obj.insert("automated".to_string(), json!(req.automated));
    turn_obj.insert(
        "refused_steer_delivery_id".to_string(),
        json!(refused_steer.map(|r| r.delivery_request_id)),
    );
    if req.model_specified {
        turn_obj.insert(
            "model".to_string(),
            json!(req
                .model
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())),
        );
    }
    if req.effort_specified {
        turn_obj.insert("effort".to_string(), json!(resolved_effort));
    }
    turn_obj.insert("created_at".to_string(), json!(Utc::now().to_rfc3339()));

    let enqueue_res = match state
        .catalog
        .call(
            "session.console.turn.enqueue.v2",
            json!({ "turn": Value::Object(turn_obj) }),
        )
        .await
    {
        Ok(v) => v,
        Err(_) => {
            return json_err(
                StatusCode::SERVICE_UNAVAILABLE,
                input_error_detail(
                    "catalog_unavailable",
                    "Longhouse is briefly busy saving updates; retry with the same client_request_id.",
                    "unknown",
                    None,
                    Some(crid),
                    None,
                    None,
                ),
            );
        }
    };

    if enqueue_res.get("found").and_then(Value::as_bool) != Some(true) {
        if let Some(ref gid) = group_id {
            delete_uploads_for_receipt(state, owner_id, &session.id, gid).await;
        }
        return json_err(
            StatusCode::CONFLICT,
            input_error_detail(
                "session_not_found",
                "Console session was not found",
                "rejected",
                None,
                Some(crid),
                None,
                None,
            ),
        );
    }
    if let Some(bad_eff) = str_field(&enqueue_res, "invalid_effort") {
        if let Some(ref gid) = group_id {
            delete_uploads_for_receipt(state, owner_id, &session.id, gid).await;
        }
        return json_err(
            StatusCode::BAD_REQUEST,
            input_error_detail(
                "invalid_effort",
                bad_eff,
                "rejected",
                None,
                Some(crid),
                None,
                None,
            ),
        );
    }
    if let Some(blocked) = enqueue_res.get("blocked").filter(|b| b.is_object()) {
        if let Some(ref gid) = group_id {
            delete_uploads_for_receipt(state, owner_id, &session.id, gid).await;
        }
        return admission_blocked_err(blocked, crid);
    }
    // This request already entered a running turn, or may have.
    if enqueue_res.get("receipt_only").and_then(Value::as_bool) == Some(true) {
        if let Some(ref gid) = group_id {
            delete_uploads_for_receipt(state, owner_id, &session.id, gid).await;
        }
        return replay_receipt_response(
            state,
            owner_id,
            req,
            uploads.map(|u| u.payload_digest.as_str()),
            enqueue_res.get("receipt").unwrap_or(&Value::Null),
        );
    }
    if enqueue_res
        .get("idempotency_conflict")
        .and_then(Value::as_bool)
        == Some(true)
    {
        if let Some(ref gid) = group_id {
            delete_uploads_for_receipt(state, owner_id, &session.id, gid).await;
        }
        return json_err(
            StatusCode::CONFLICT,
            input_error_detail(
                "idempotency_conflict",
                "client_request_id was reused with different text or attachments",
                "accepted",
                None,
                Some(crid),
                None,
                None,
            ),
        );
    }
    if enqueue_res.get("report_conflict").and_then(Value::as_bool) == Some(true) {
        if let Some(ref gid) = group_id {
            delete_uploads_for_receipt(state, owner_id, &session.id, gid).await;
        }
        return json_err(
            StatusCode::CONFLICT,
            input_error_detail(
                "report_in_progress",
                "This report is already being handled by another Console session.",
                "rejected",
                None,
                Some(crid),
                None,
                None,
            ),
        );
    }
    if let Some(unavail) = str_field(&enqueue_res, "unavailable") {
        if let Some(ref gid) = group_id {
            delete_uploads_for_receipt(state, owner_id, &session.id, gid).await;
        }
        let msg = match unavail {
            "native_thread_ambiguous" => "Several sessions point to this conversation. Longhouse cannot tell which one to continue.",
            "execution_owner_conflict" => "This session already has a live terminal run. Exit or stop it before sending a Console turn.",
            "native_thread_missing" => "This session has no recorded native provider thread to resume in Console.",
            _ => "Console execution target is unavailable",
        };
        return json_err(
            StatusCode::CONFLICT,
            input_error_detail(unavail, msg, "rejected", None, Some(crid), None, None),
        );
    }

    state.projectors.record_title_enqueue(&session.id);

    let created = enqueue_res
        .get("created")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    if !created {
        if let Some(ref gid) = group_id {
            delete_uploads_for_receipt(state, owner_id, &session.id, gid).await;
        }
    }

    let turn_val = enqueue_res
        .get("turn")
        .cloned()
        .unwrap_or_else(|| json!({}));
    let turn_id = str_field(&turn_val, "turn_id").unwrap_or("").to_string();
    let receipt_id = str_field(&turn_val, "receipt_id").map(String::from);
    let turn_state = str_field(&turn_val, "state")
        .unwrap_or("queued")
        .to_string();

    // The send answers once the message is saved; the turn starts in the
    // background and its receipt reports each step (started, delivered,
    // failed, or waiting for its machine).
    if turn_state == "starting" && !turn_id.is_empty() {
        let st = state.clone();
        let sid = session.id.clone();
        let tid = turn_id.clone();
        tokio::spawn(async move {
            let _ = st
                .console_dispatcher
                .dispatch_console_turn(&st, owner_id, &sid, Some(tid.as_str()))
                .await;
        });
    }

    if turn_state == "cancelled" {
        return json_err(
            StatusCode::CONFLICT,
            input_error_detail(
                "input_cancelled",
                "This Console input was cancelled.",
                "accepted",
                Some("cancelled"),
                Some(crid),
                receipt_id.as_deref(),
                Some(console_turn_receipt_json(&turn_val, receipt_id.as_deref())),
            ),
        );
    }

    if let Some(err_code) = str_field(&turn_val, "error_code") {
        let err_msg = str_field(&turn_val, "error").unwrap_or("Console turn dispatch failed");
        // Still pending: its outcome is unknown, or it waits for its machine.
        let pending = matches!(
            err_code,
            "turn_start_ambiguous"
                | "turn_start_outcome_unknown"
                | "attachment_stage_outcome_unknown"
                | crate::control_dispatch::MACHINE_OFFLINE_CODE
        );
        if !pending {
            return json_err(
                INPUT_FAILED_STATUS,
                input_error_detail(
                    err_code,
                    err_msg,
                    "accepted",
                    Some("failed"),
                    Some(crid),
                    receipt_id.as_deref(),
                    Some(console_turn_receipt_json(&turn_val, receipt_id.as_deref())),
                ),
            );
        }
    }

    let receipt_summary = project_optional_receipt(state, owner_id, enqueue_res.get("receipt"));

    (
        StatusCode::OK,
        Json(json!({
            "outcome": console_turn_outcome(&turn_state),
            "disposition": "accepted",
            "input_id": Value::Null,
            "live_input_id": receipt_id,
            "client_request_id": crid,
            "turn": console_turn_receipt_json(&turn_val, receipt_id.as_deref()),
            "intent": console_intent,
            "queued": [],
            "receipt": receipt_summary,
        })),
    )
        .into_response()
}

pub(super) async fn steer_console_session_input(
    state: &AppState,
    session: &LoadedSession,
    owner_id: i64,
    req: &NormalizedInputRequest,
    uploads: Option<&InputUploads>,
) -> Response {
    let crid = &req.client_request_id;
    let requested_effort = if req.effort_specified {
        match resolve_console_effort(&session.provider, req.effort.as_deref()) {
            Ok(e) => e,
            Err(msg) => {
                return rejected_input_err(StatusCode::BAD_REQUEST, "invalid_effort", &msg, crid);
            }
        }
    } else {
        None
    };

    let cur = match state
        .catalog
        .call(
            "session.console.turn.current.v2",
            json!({
                "session_id": session.id,
                "owner_id": owner_id,
                "include_parked": false,
            }),
        )
        .await
    {
        Ok(v) => v,
        Err(_) => {
            return unknown_input_err(
                StatusCode::SERVICE_UNAVAILABLE,
                "catalog_unavailable",
                "Console turn catalog is unavailable",
                crid,
                None,
            );
        }
    };

    let active_turn = cur
        .get("turn")
        .filter(|v| v.is_object())
        .filter(|t| matches!(str_field(t, "state"), Some("active" | "draining")))
        .filter(|t| str_field(t, "run_id").is_some());

    let Some(turn) = active_turn else {
        if req.intent == INPUT_INTENT_AUTO {
            return enqueue_console_turn_input(state, session, owner_id, req, uploads, None).await;
        }
        return steer_refused(STEER_REQUIRES_ACTIVE_TURN, crid);
    };

    let effective_thread_config = cur.get("effective_thread_config").filter(|v| v.is_object());

    // Only a genuine model or effort change needs a fresh turn; echoing the
    // running turn's own model/effort (e.g. from a client retry or config echo)
    // still enters the running turn as a steer. Comparing against the thread's
    // effective config catches a dropdown PATCH followed by a send that omits
    // `model`/`effort` on the request body.
    if console_request_changes_active_turn_config(
        turn,
        effective_thread_config,
        req.model_specified,
        req.model.as_deref(),
        req.effort_specified,
        requested_effort.as_deref(),
    ) {
        if req.intent == INPUT_INTENT_AUTO {
            return enqueue_console_turn_input(state, session, owner_id, req, uploads, None).await;
        }
        return rejected_input_err(
            StatusCode::CONFLICT,
            "steer_config_mismatch",
            "Cannot steer a running turn with a different model or reasoning effort; send it as a follow-up instead.",
            crid,
        );
    }

    let provider = str_field(turn, "provider").unwrap_or(&session.provider);
    let device_id = str_field(turn, "device_id")
        .or(session.device_id.as_deref())
        .unwrap_or("");
    let run_id = str_field(turn, "run_id").unwrap_or("");
    let turn_id = str_field(turn, "turn_id").unwrap_or("");

    if !provider_supports_steer(provider) {
        if req.intent == INPUT_INTENT_AUTO {
            return enqueue_console_turn_input(state, session, owner_id, req, uploads, None).await;
        }
        return rejected_input_err(
            StatusCode::CONFLICT,
            "steer_unsupported",
            &format!("{provider} Console cannot enter a running turn yet; nothing was sent."),
            crid,
        );
    }

    let cap = format!("{provider}.turn_steer");
    if !machine_supports_capability(state, owner_id, device_id, &cap).await {
        if req.intent == INPUT_INTENT_AUTO {
            return enqueue_console_turn_input(state, session, owner_id, req, uploads, None).await;
        }
        return rejected_input_err(
            StatusCode::CONFLICT,
            "adapter_unavailable",
            &format!("Machine Agent does not advertise {cap}"),
            crid,
        );
    }

    if uploads.is_some()
        && !machine_supports_capability(
            state,
            owner_id,
            device_id,
            CONSOLE_STEER_ATTACHMENTS_CAPABILITY,
        )
        .await
    {
        if req.intent == INPUT_INTENT_AUTO {
            return enqueue_console_turn_input(state, session, owner_id, req, uploads, None).await;
        }
        return rejected_input_err(
            StatusCode::CONFLICT,
            "steer_attachments_unsupported",
            "This machine's Longhouse agent cannot add images to a running turn until it is updated; nothing was sent.",
            crid,
        );
    }

    // A control (Codex `/goal clear`) runs inside the turn as a Send, not a
    // steer: the receipt and the answer say so, as on Helm.
    let applied_intent = if slash_command_runs_mid_turn(provider, "console", &req.text) {
        INPUT_INTENT_AUTO
    } else {
        INPUT_INTENT_STEER
    };

    // Persist delivering receipt before sending command.
    let delivery_request_id = Uuid::new_v4().simple().to_string();
    let command_id = console_steer_command_id(run_id, crid);
    let payload_digest = uploads.map(|u| u.payload_digest.as_str());
    let receipt_res = match admit_receipt(
        state,
        owner_id,
        req,
        payload_digest,
        receipt_upsert_payload(
            owner_id,
            session,
            provider,
            Some(device_id),
            &req.text,
            applied_intent,
            INPUT_STATUS_DELIVERING,
            crid,
            payload_digest,
            Some(&command_id),
            Some(&delivery_request_id),
            None,
            req.automated,
        ),
    )
    .await
    {
        Ok(v) => v,
        Err(resp) => return resp,
    };

    let receipt_id = ptr_str(&receipt_res, "/receipt/id")
        .unwrap_or("")
        .to_string();

    let mut att_refs: Vec<Value> = Vec::new();
    if let Some(up) = uploads {
        if !receipt_id.is_empty() {
            match store_uploads_for_receipt(state, up, owner_id, &session.id, &receipt_id, false)
                .await
            {
                Ok(r) => att_refs = r,
                Err(_) => {
                    withdraw_receipt(state, &session.id, &receipt_id, &delivery_request_id).await;
                    return json_err(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        input_error_detail(
                            "attachment_store_failed",
                            "failed to store attachments",
                            "rejected",
                            None,
                            Some(crid),
                            Some(&receipt_id),
                            None,
                        ),
                    );
                }
            }
        }
    }

    let mut payload = json!({
        "provider": provider,
        "run_id": run_id,
        "turn_id": turn_id,
        "text": req.text,
        "client_request_id": crid,
        "session_id": session.id,
    });
    if !att_refs.is_empty() {
        payload["attachments"] = json!(&att_refs);
    }

    let cmd_res = state
        .control_registry
        .send_command_with_id(
            owner_id,
            device_id,
            command_id,
            CONSOLE_TURN_STEER_COMMAND,
            payload,
            Duration::from_secs(CONSOLE_STEER_REPLY_TIMEOUT_SECS),
        )
        .await;

    match cmd_res {
        Ok(msg) if msg.get("ok").and_then(Value::as_bool) == Some(true) => {
            let result = msg.get("result").cloned().unwrap_or(Value::Null);
            let finished_receipt = if !receipt_id.is_empty() {
                finish_delivered(state, &receipt_id, &delivery_request_id, &result).await
            } else {
                None
            };
            let receipt_summary =
                project_optional_receipt(state, owner_id, finished_receipt.as_ref());
            let mut body = json!({
                "outcome": "sent",
                "disposition": "accepted",
                "input_id": Value::Null,
                "live_input_id": if receipt_id.is_empty() { Value::Null } else { json!(receipt_id) },
                "client_request_id": crid,
                "turn": console_turn_receipt_json(turn, Some(&receipt_id)),
                "intent": applied_intent,
                "queued": [],
                "receipt": receipt_summary,
            });
            if let Some(cmd) = command_reply(&result) {
                body["command"] = cmd;
            }
            (StatusCode::OK, Json(body)).into_response()
        }
        Ok(msg) => {
            let detail = msg.get("error").and_then(Value::as_object);
            let err_code = detail
                .and_then(|d| d.get("code"))
                .and_then(Value::as_str)
                .unwrap_or("steer_failed");
            let err_msg = detail
                .and_then(|d| d.get("message"))
                .and_then(Value::as_str)
                .unwrap_or("Console steer failed");
            if matches!(
                err_code,
                "steer_outcome_unknown"
                    | "delivery_unknown"
                    | "command_indeterminate"
                    | "provider_unknown"
                    | "provider_delivery_unknown"
            ) {
                return json_err(
                    INPUT_OUTCOME_UNKNOWN_STATUS,
                    input_error_detail(
                        "delivery_unknown",
                        err_msg,
                        "accepted",
                        Some("unknown"),
                        Some(crid),
                        if receipt_id.is_empty() {
                            None
                        } else {
                            Some(&receipt_id)
                        },
                        None,
                    ),
                );
            }
            let turn_refused = matches!(
                err_code,
                "turn_ended" | "turn_not_steerable" | "no_active_turn" | "turn_active"
            );
            // An `auto` the running turn could not take (it ended first, or the
            // Machine Agent cannot run this command inside it) starts the next
            // Console turn instead, on the receipt it already has.
            if turn_refused && req.intent == INPUT_INTENT_AUTO {
                let refused = RefusedSteer {
                    receipt_id: &receipt_id,
                    delivery_request_id: &delivery_request_id,
                    attachment_refs: att_refs,
                };
                return queue_refused_steer(state, session, owner_id, req, uploads, &refused).await;
            }
            if turn_refused {
                withdraw_receipt(state, &session.id, &receipt_id, &delivery_request_id).await;
            } else if !receipt_id.is_empty() {
                finish_receipt(
                    state,
                    &receipt_id,
                    &delivery_request_id,
                    INPUT_STATUS_FAILED,
                    Some(format!("{err_code}: {err_msg}").chars().take(500).collect()),
                )
                .await;
            }
            json_err(
                StatusCode::CONFLICT,
                input_error_detail(
                    &normalize_failure_code(err_code),
                    err_msg,
                    "accepted",
                    Some("failed"),
                    Some(crid),
                    if receipt_id.is_empty() {
                        None
                    } else {
                        Some(&receipt_id)
                    },
                    None,
                ),
            )
        }
        // The machine has no control channel, so the command was never sent.
        Err("machine_offline") => {
            let refused = RefusedSteer {
                receipt_id: &receipt_id,
                delivery_request_id: &delivery_request_id,
                attachment_refs: att_refs,
            };
            if req.intent == INPUT_INTENT_AUTO {
                return queue_refused_steer(state, session, owner_id, req, uploads, &refused).await;
            }
            withdraw_receipt(state, &session.id, &receipt_id, &delivery_request_id).await;
            rejected_input_err(
                StatusCode::CONFLICT,
                "machine_unreachable",
                "The machine running this session is offline; nothing was sent.",
                crid,
            )
        }
        Err(reason) => json_err(
            INPUT_OUTCOME_UNKNOWN_STATUS,
            input_error_detail(
                "delivery_unknown",
                &format!("Console steer outcome is unknown: {reason}"),
                "accepted",
                Some("unknown"),
                Some(crid),
                if receipt_id.is_empty() {
                    None
                } else {
                    Some(&receipt_id)
                },
                None,
            ),
        ),
    }
}

/// Move a refused steer's receipt to a new Console turn. If no turn took it,
/// the receipt is withdrawn: the input was refused and never sent.
async fn queue_refused_steer(
    state: &AppState,
    session: &LoadedSession,
    owner_id: i64,
    req: &NormalizedInputRequest,
    uploads: Option<&InputUploads>,
    refused: &RefusedSteer<'_>,
) -> Response {
    let resp =
        enqueue_console_turn_input(state, session, owner_id, req, uploads, Some(refused)).await;
    withdraw_receipt(
        state,
        &session.id,
        refused.receipt_id,
        refused.delivery_request_id,
    )
    .await;
    resp
}

/// Admit one input to a session and deliver or queue it.
///
/// `client_request_id` is the input's identity for its whole life. A repeated
/// request is answered from its receipt before anything else is checked, and
/// the catalog admits only one of several concurrent requests.
pub(super) async fn handle_unified_session_input(
    state: &AppState,
    session: &LoadedSession,
    owner_id: i64,
    req: &NormalizedInputRequest,
    uploads: Option<&InputUploads>,
) -> Response {
    let crid = &req.client_request_id;
    if req.report_id.is_some() && !session.is_console() {
        return json_err(
            StatusCode::BAD_REQUEST,
            input_error_detail(
                "report_id_unsupported",
                "report_id is only supported for Console sessions",
                "rejected",
                None,
                Some(crid),
                None,
                None,
            ),
        );
    }

    if !matches!(
        req.intent.as_str(),
        INPUT_INTENT_AUTO | INPUT_INTENT_STEER | INPUT_INTENT_FOLLOW_UP
    ) {
        return json_err(
            StatusCode::BAD_REQUEST,
            input_error_detail(
                "invalid_intent",
                &format!("unknown intent: {}", req.intent),
                "rejected",
                None,
                Some(crid),
                None,
                None,
            ),
        );
    }

    // A slash command is a control the provider runs inside a running turn
    // without starting one (Codex `/goal clear`), delivered at once in any
    // turn state, or a command that may start a turn of its own, which waits
    // for the turn boundary and never enters a running turn as text.
    let mode = if session.is_console() {
        "console"
    } else {
        "helm"
    };
    let control = slash_command_runs_mid_turn(&session.provider, mode, &req.text);
    if req.intent == INPUT_INTENT_STEER && is_slash_command(&req.text) && !control {
        return steer_refused(STEER_REFUSED_COMMAND, crid);
    }
    // A control steered in is a Send: it runs now either way.
    let as_send;
    let req = if control && req.intent == INPUT_INTENT_STEER {
        as_send = NormalizedInputRequest {
            intent: INPUT_INTENT_AUTO.to_string(),
            ..req.clone()
        };
        &as_send
    } else {
        req
    };

    let payload_digest = uploads.map(|u| u.payload_digest.as_str());
    let existing = match read_existing_receipt(state, owner_id, &session.id, crid).await {
        Ok(existing) => existing,
        Err(resp) => return resp,
    };
    if let Some(existing) = &existing {
        // A request that became a Console turn is replayed by the enqueue,
        // which also compares the turn's own model, effort and attachments.
        if session.is_console() && existing.get("turn").is_some_and(Value::is_object) {
            return enqueue_console_turn_input(state, session, owner_id, req, uploads, None).await;
        }
        return replay_receipt_response(state, owner_id, req, payload_digest, existing);
    }
    // The catalog decides this again when it admits the receipt.
    if req.automated {
        if let Err(resp) = require_agent_session_open_for_input(session) {
            return resp;
        }
    }

    // Console session branch
    if session.is_console() {
        if session.session_state.disposition.state == "closed" {
            return json_err(
                StatusCode::CONFLICT,
                input_error_detail(
                    "session_closed",
                    "This session is closed.",
                    "rejected",
                    None,
                    Some(crid),
                    None,
                    None,
                ),
            );
        }
        if uploads.is_some() && !attachments_supported(&session.provider, "console") {
            return json_err(
                StatusCode::CONFLICT,
                input_error_detail(
                    "attachments_unsupported",
                    "This session's provider does not accept image attachments",
                    "rejected",
                    None,
                    Some(crid),
                    None,
                    None,
                ),
            );
        }
        let auto_enters_running = req.intent == INPUT_INTENT_AUTO
            && req.report_id.is_none()
            && (!is_slash_command(&req.text) || control);
        if req.intent == INPUT_INTENT_STEER || auto_enters_running {
            return steer_console_session_input(state, session, owner_id, req, uploads).await;
        }
        return enqueue_console_turn_input(state, session, owner_id, req, uploads, None).await;
    }

    // Managed-local Helm session branch
    if let Err(resp) = assert_live_session_action_available(session, "send") {
        return resp;
    }
    if uploads.is_some() && !attachments_supported(&session.provider, "helm") {
        return json_err(
            StatusCode::CONFLICT,
            input_error_detail(
                "attachments_unsupported",
                "This session's provider does not accept image attachments",
                "rejected",
                None,
                Some(crid),
                None,
                None,
            ),
        );
    }

    // Compute canonical activity state in-process from the loaded session snapshot.
    let activity_state = session_input_activity_state(session);

    let at_turn_boundary =
        TURN_START_DISPATCHABLE_ACTIVITY_STATES.contains(&activity_state.as_str());
    let running_turn = STEERABLE_ACTIVITY_STATES.contains(&activity_state.as_str());

    // A control runs now in any turn state, as typing it into the provider's
    // terminal would. It opens no turn, so it takes no turn lock and does not
    // wait behind queued messages: held for the boundary it waited behind the
    // very goal turn `/goal clear` meant to stop.
    let command_runs_now = control && req.intent == INPUT_INTENT_AUTO;

    if req.intent == INPUT_INTENT_STEER
        && provider_supports_steer(&session.provider)
        && !running_turn
    {
        return steer_refused(STEER_REQUIRES_ACTIVE_TURN, crid);
    }

    let mut effective_intent = req.intent.clone();
    if running_turn
        && provider_supports_steer(&session.provider)
        && req.intent == INPUT_INTENT_AUTO
        && !is_slash_command(&req.text)
    {
        effective_intent = INPUT_INTENT_STEER.to_string();
    }

    let delivery_request_id = Uuid::new_v4().simple().to_string();
    let needs_boundary_lock =
        !command_runs_now && effective_intent == INPUT_INTENT_AUTO && at_turn_boundary;
    let send_lock_held = if needs_boundary_lock {
        state
            .session_chat
            .locks
            .acquire(&session.id, &delivery_request_id, SESSION_LOCK_TTL_SECS)
            .is_some()
    } else {
        false
    };

    let needs_queue_check = !command_runs_now && effective_intent != INPUT_INTENT_STEER;
    let queued_count = if needs_queue_check {
        let recent_res = state
            .catalog
            .call(
                "session.input.recent.list.v2",
                json!({ "session_id": session.id }),
            )
            .await;
        let Ok(recent_val) = recent_res else {
            if send_lock_held {
                state
                    .session_chat
                    .locks
                    .release(&session.id, Some(&delivery_request_id));
            }
            return unknown_input_err(
                StatusCode::SERVICE_UNAVAILABLE,
                "input_receipt_unknown",
                "The server could not confirm the input catalog; retry with the same client_request_id.",
                crid,
                None,
            );
        };
        recent_val
            .get("queued_count")
            .and_then(Value::as_u64)
            .unwrap_or(0) as usize
    } else {
        0
    };
    if queued_count >= MAX_QUEUED_PER_SESSION && needs_queue_check {
        if send_lock_held {
            state
                .session_chat
                .locks
                .release(&session.id, Some(&delivery_request_id));
        }
        return rejected_input_err(
            StatusCode::CONFLICT,
            "input_queue_full",
            &format!("Too many queued inputs for this session ({queued_count})"),
            crid,
        );
    }

    let send_can_dispatch = at_turn_boundary && queued_count == 0 && send_lock_held;
    let park_for_boundary = !command_runs_now
        && (effective_intent == INPUT_INTENT_FOLLOW_UP
            || (effective_intent == INPUT_INTENT_AUTO && !send_can_dispatch));

    if park_for_boundary {
        if send_lock_held {
            state
                .session_chat
                .locks
                .release(&session.id, Some(&delivery_request_id));
        }
        let expires_at = (Utc::now() + ChronoDuration::seconds(MAX_DELIVERY_AGE_SECS)).to_rfc3339();
        let rec_res = match admit_receipt(
            state,
            owner_id,
            req,
            payload_digest,
            receipt_upsert_payload(
                owner_id,
                session,
                &session.provider,
                session.device_id.as_deref(),
                &req.text,
                &effective_intent,
                INPUT_STATUS_QUEUED,
                crid,
                payload_digest,
                None,
                None,
                Some(&expires_at),
                req.automated,
            ),
        )
        .await
        {
            Ok(v) => v,
            Err(resp) => return resp,
        };
        let receipt_id = ptr_str(&rec_res, "/receipt/id").unwrap_or("").to_string();
        if let Some(up) = uploads {
            if !receipt_id.is_empty() {
                if let Err(resp) =
                    store_uploads_for_receipt(state, up, owner_id, &session.id, &receipt_id, false)
                        .await
                {
                    // Never send the text without the image it refers to.
                    let _ = state
                        .catalog
                        .call(
                            "session.input.cancel.v2",
                            json!({ "session_id": session.id, "receipt_id": receipt_id }),
                        )
                        .await;
                    return resp;
                }
            }
        }
        let queued_rows = list_recent_input_summaries(state, &session.id, owner_id)
            .await
            .unwrap_or_default();
        let receipt_summary = queued_rows
            .iter()
            .find(|row| str_field(row, "client_request_id") == Some(crid.as_str()))
            .cloned()
            .unwrap_or_else(|| project_optional_receipt(state, owner_id, rec_res.get("receipt")));
        return (
            StatusCode::OK,
            Json(json!({
                "outcome": "queued",
                "disposition": "accepted",
                "input_id": Value::Null,
                "live_input_id": if receipt_id.is_empty() { Value::Null } else { json!(receipt_id) },
                "client_request_id": crid,
                "turn": Value::Null,
                "intent": effective_intent,
                "queued": queued_rows,
                "receipt": receipt_summary,
            })),
        )
            .into_response();
    }

    // Immediate Helm dispatch (either steer or send_text)
    let cmd_type = if effective_intent == INPUT_INTENT_STEER {
        MANAGED_CONTROL_COMMAND_STEER_TEXT
    } else {
        MANAGED_CONTROL_COMMAND_SEND_TEXT
    };
    let control_command_id =
        managed_control_command_id(&session.id, cmd_type, &delivery_request_id);

    let rec_res = match admit_receipt(
        state,
        owner_id,
        req,
        payload_digest,
        receipt_upsert_payload(
            owner_id,
            session,
            &session.provider,
            session.device_id.as_deref(),
            &req.text,
            &effective_intent,
            INPUT_STATUS_DELIVERING,
            crid,
            payload_digest,
            Some(&control_command_id),
            Some(&delivery_request_id),
            None,
            req.automated,
        ),
    )
    .await
    {
        Ok(v) => v,
        Err(resp) => {
            if send_lock_held {
                state
                    .session_chat
                    .locks
                    .release(&session.id, Some(&delivery_request_id));
            }
            return resp;
        }
    };

    let receipt_id = ptr_str(&rec_res, "/receipt/id").unwrap_or("").to_string();

    let mut att_refs: Vec<Value> = Vec::new();
    if let Some(up) = uploads {
        if !receipt_id.is_empty() {
            match store_uploads_for_receipt(state, up, owner_id, &session.id, &receipt_id, false)
                .await
            {
                Ok(r) => att_refs = r,
                Err(_) => {
                    if send_lock_held {
                        state
                            .session_chat
                            .locks
                            .release(&session.id, Some(&delivery_request_id));
                    }
                    withdraw_receipt(state, &session.id, &receipt_id, &delivery_request_id).await;
                    return json_err(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        input_error_detail(
                            "attachment_store_failed",
                            "failed to store attachments",
                            "rejected",
                            None,
                            Some(crid),
                            Some(&receipt_id),
                            None,
                        ),
                    );
                }
            }
        }
    }

    let is_antigravity = session.provider == "antigravity";
    let mut cmd_payload = json!({
        "text": req.text,
        "client_request_id": crid,
    });
    if effective_intent == INPUT_INTENT_STEER {
        cmd_payload["intent"] = json!("steer");
        if is_antigravity {
            cmd_payload["wait_claimed_secs"] = json!(ANTIGRAVITY_STEER_CLAIM_WAIT_SECS);
        }
    } else if is_antigravity {
        cmd_payload["wait_claimed_secs"] = json!(ANTIGRAVITY_DURABLE_SEND_CLAIM_WAIT_SECS);
    }
    if !att_refs.is_empty() {
        cmd_payload["attachments"] = json!(att_refs);
    }

    let timeout_secs = if is_antigravity {
        if effective_intent == INPUT_INTENT_STEER {
            ANTIGRAVITY_STEER_RPC_TIMEOUT_SECS
        } else {
            ANTIGRAVITY_DURABLE_SEND_RPC_TIMEOUT_SECS
        }
    } else {
        CONTROL_COMMAND_TIMEOUT_SECS
    };

    let dispatched_at = Utc::now();
    let result = dispatch_managed_control_command(
        state,
        owner_id,
        session,
        cmd_type,
        "send",
        cmd_payload,
        &delivery_request_id,
        timeout_secs,
    )
    .await;

    let exit_code = result
        .data
        .get("exit_code")
        .and_then(Value::as_i64)
        .unwrap_or(if result.ok { 0 } else { 1 });

    if result.ok && exit_code == 0 {
        let finished_receipt = if !receipt_id.is_empty() {
            finish_delivered(state, &receipt_id, &delivery_request_id, &result.data).await
        } else {
            None
        };
        if send_lock_held {
            // Hold the lock until the turn this send opened ends, then deliver
            // whatever queued behind it.
            schedule_release_after_send(
                state,
                owner_id,
                &session.id,
                &delivery_request_id,
                dispatched_at,
                &result.data,
            );
        }
        let queued_rows = list_recent_input_summaries(state, &session.id, owner_id)
            .await
            .unwrap_or_default();
        let receipt_summary = queued_rows
            .iter()
            .find(|row| str_field(row, "client_request_id") == Some(crid.as_str()))
            .cloned()
            .unwrap_or_else(|| {
                project_optional_receipt(state, owner_id, finished_receipt.as_ref())
            });
        let command_ack = command_reply(&result.data);
        let mut body = json!({
            "outcome": "sent",
            "disposition": "accepted",
            "input_id": Value::Null,
            "live_input_id": if receipt_id.is_empty() { Value::Null } else { json!(receipt_id) },
            "client_request_id": crid,
            "turn": Value::Null,
            "intent": effective_intent,
            "queued": queued_rows,
            "receipt": receipt_summary,
        });
        if let Some(cmd) = command_ack {
            body["command"] = cmd;
        }
        return (StatusCode::OK, Json(body)).into_response();
    }

    if send_lock_held {
        state
            .session_chat
            .locks
            .release(&session.id, Some(&delivery_request_id));
    }

    let stderr = result
        .data
        .get("stderr")
        .and_then(Value::as_str)
        .unwrap_or("");
    let turn_ended_steer = effective_intent == INPUT_INTENT_STEER
        && exit_code == 2
        && stderr.contains("error_code: turn_ended");

    if result.failure_reason.as_deref() == Some("indeterminate") {
        return json_err(
            INPUT_OUTCOME_UNKNOWN_STATUS,
            input_error_detail(
                "delivery_unknown",
                result
                    .error
                    .as_deref()
                    .unwrap_or("Provider dispatch outcome is unknown"),
                "accepted",
                Some("unknown"),
                Some(crid),
                if receipt_id.is_empty() {
                    None
                } else {
                    Some(&receipt_id)
                },
                None,
            ),
        );
    }

    // Requeue cleanly only on explicit preconditions or a typed steer refusal
    // proving the provider did not accept the input. Generic `command_failed`
    // or unclassified errors must never auto-requeue after dispatch.
    let retryable_precond = should_requeue_helm_dispatch_failure(
        &req.intent,
        &effective_intent,
        result.failure_reason.as_deref(),
        turn_ended_steer,
    );

    if retryable_precond && !receipt_id.is_empty() {
        let finished_receipt = finish_receipt(
            state,
            &receipt_id,
            &delivery_request_id,
            INPUT_STATUS_QUEUED,
            Some(result.error.as_deref().unwrap_or("requeued").to_string()),
        )
        .await;
        let queued_rows = list_recent_input_summaries(state, &session.id, owner_id)
            .await
            .unwrap_or_default();
        let receipt_summary = queued_rows
            .iter()
            .find(|row| str_field(row, "client_request_id") == Some(crid.as_str()))
            .cloned()
            .unwrap_or_else(|| {
                project_optional_receipt(state, owner_id, finished_receipt.as_ref())
            });
        return (
            StatusCode::OK,
            Json(json!({
                "outcome": "queued",
                "disposition": "accepted",
                "input_id": Value::Null,
                "live_input_id": receipt_id,
                "client_request_id": crid,
                "turn": Value::Null,
                "intent": req.intent,
                "queued": queued_rows,
                "receipt": receipt_summary,
            })),
        )
            .into_response();
    }

    let err_code = if turn_ended_steer {
        "turn_ended".to_string()
    } else if let Some(ref fr) = result.failure_reason {
        normalize_failure_code(fr)
    } else if effective_intent == INPUT_INTENT_STEER {
        "steer_failed".to_string()
    } else {
        "send_failed".to_string()
    };
    let err_msg = result
        .error
        .as_deref()
        .or_else(|| (!stderr.trim().is_empty()).then_some(stderr.trim()))
        .unwrap_or("Managed local input dispatch failed");

    if !receipt_id.is_empty() {
        finish_receipt(
            state,
            &receipt_id,
            &delivery_request_id,
            INPUT_STATUS_FAILED,
            Some(format!("{err_code}: {err_msg}").chars().take(500).collect()),
        )
        .await;
    }

    let status_code = if effective_intent == INPUT_INTENT_STEER {
        StatusCode::CONFLICT
    } else {
        INPUT_FAILED_STATUS
    };

    json_err(
        status_code,
        input_error_detail(
            &err_code,
            err_msg,
            "accepted",
            Some("failed"),
            Some(crid),
            if receipt_id.is_empty() {
                None
            } else {
                Some(&receipt_id)
            },
            None,
        ),
    )
}

/// The slash command answer an input POST returns: the provider's command
/// name, whether it answered the command itself (`ran`, false for a command
/// merely typed into a terminal), and whether it opened a model turn when known.
const STEER_REQUIRES_ACTIVE_TURN: (&str, &str) = (
    "steer_requires_active_turn",
    "This session has no running turn to steer; nothing was sent.",
);
const STEER_REFUSED_COMMAND: (&str, &str) = (
    "steer_refused_command",
    "This slash command may start a turn of its own, so it cannot enter the running turn; nothing was sent. Send it to run when the turn ends.",
);

/// A steer refused before anything was sent, in either mode: the client may
/// send the same input to run when the turn ends.
fn steer_refused((code, message): (&str, &str), crid: &str) -> Response {
    json_err(
        StatusCode::CONFLICT,
        json!({
            "code": code,
            "error_code": code,
            "message": message,
            "disposition": "rejected",
            "client_request_id": crid,
            "retry_with_intent": INPUT_INTENT_FOLLOW_UP,
        }),
    )
}

/// The slash command answer an input POST returns: the provider's command
/// name, whether it answered the command itself (`ran`, false for a command
/// merely typed into a terminal), and whether it opened a model turn when known.
pub(super) fn command_reply(data: &Value) -> Option<Value> {
    let name = str_field(data, "command")
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    let turn_started = data.get("turn_started").and_then(Value::as_bool);
    let mut obj = json!({ "name": name, "ran": turn_started.is_some() });
    if let Some(started) = turn_started {
        obj["turn_started"] = json!(started);
    }
    Some(obj)
}

pub(super) fn console_request_changes_active_turn_config(
    turn: &Value,
    effective_thread_config: Option<&Value>,
    model_specified: bool,
    requested_model: Option<&str>,
    effort_specified: bool,
    resolved_effort: Option<&str>,
) -> bool {
    let active_model = ptr_str(turn, "/provider_config/model")
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let active_effort = ptr_str(turn, "/provider_config/effort")
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());

    let effective_model = if model_specified {
        requested_model.map(str::trim).filter(|s| !s.is_empty())
    } else if let Some(cfg) = effective_thread_config {
        cfg.get("model")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    } else {
        active_model
    };
    let effective_effort = if effort_specified {
        resolved_effort.map(str::to_ascii_lowercase)
    } else if let Some(cfg) = effective_thread_config {
        cfg.get("effort")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
    } else {
        active_effort.clone()
    };

    let model_same = match (effective_model, active_model) {
        (Some(a), Some(b)) => a.eq_ignore_ascii_case(b),
        (None, None) => true,
        _ => false,
    };
    let effort_same = effective_effort.as_deref() == active_effort.as_deref();
    !model_same || !effort_same
}

#[cfg(test)]
pub(super) fn normalize_input_request_for_test(
    body: SessionInputRequest,
) -> Result<(NormalizedInputRequest, Option<String>), Response> {
    normalize_input_request(body)
}

fn normalize_input_request(
    body: SessionInputRequest,
) -> Result<(NormalizedInputRequest, Option<String>), Response> {
    if body.text.is_empty() {
        return Err(json_err(
            StatusCode::UNPROCESSABLE_ENTITY,
            "text must not be empty",
        ));
    }
    if let Err(msg) = validate_session_input_utf8_size(&body.text) {
        return Err(json_err(StatusCode::UNPROCESSABLE_ENTITY, msg));
    }
    let crid = body.client_request_id.trim();
    if crid.is_empty() || crid.len() > 64 {
        return Err(json_err(
            StatusCode::UNPROCESSABLE_ENTITY,
            "client_request_id must contain 1 to 64 characters",
        ));
    }
    let intent = body.intent.trim().to_string();
    let (model_specified, model) = match body.model {
        Some(val) => (true, val),
        None => (false, None),
    };
    let (effort_specified, effort) = match body.effort {
        Some(val) => (true, val),
        None => (false, None),
    };
    Ok((
        NormalizedInputRequest {
            text: body.text,
            intent,
            client_request_id: crid.to_string(),
            report_id: body.report_id,
            model_specified,
            model,
            effort_specified,
            effort,
            automated: false,
        },
        body.source,
    ))
}

/// `POST /api/sessions/{session_id}/input`
pub async fn create_session_input_handler(
    State(state): State<AppState>,
    AxumPath(session_id): AxumPath<String>,
    headers: HeaderMap,
    body: Result<Json<SessionInputRequest>, JsonRejection>,
) -> Response {
    let caller = match authenticate_user(&headers, &state).await {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    let Json(body) = match body {
        Ok(b) => b,
        Err(err) => {
            return json_err(
                err.status(),
                format!("Invalid session input payload: {err}"),
            );
        }
    };
    let (req, _) = match normalize_input_request(body) {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    submit_authenticated_input(&state, &session_id, &caller, req, None).await
}

/// `POST /api/agents/sessions/{session_id}/input`
pub async fn create_session_input_agents_handler(
    State(state): State<AppState>,
    AxumPath(session_id): AxumPath<String>,
    headers: HeaderMap,
    body: Result<Json<SessionInputRequest>, JsonRejection>,
) -> Response {
    let principal = match verify_device_agents_caller(&headers, &state).await {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    let Json(body) = match body {
        Ok(b) => b,
        Err(err) => {
            return json_err(
                err.status(),
                format!("Invalid session input payload: {err}"),
            );
        }
    };
    let (mut req, raw_source) = match normalize_input_request(body) {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    let session = match load_owned_session(&state, &session_id, principal.owner_id).await {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    if let Err(resp) = principal
        .machine_scope(&state)
        .allow(session.device_id.as_deref(), "send input")
    {
        return resp;
    }
    req.automated = true;
    let source = resolve_automated_input_source(raw_source.as_deref(), &headers, &principal);
    req.text = wrap_automated_input_text(&req.text, &source);
    if let Err(msg) = validate_session_input_utf8_size(&req.text) {
        return json_err(StatusCode::UNPROCESSABLE_ENTITY, msg);
    }
    handle_unified_session_input(&state, &session, principal.owner_id, &req, None).await
}

/// `POST /api/sessions/{session_id}/inputs-multipart`
pub async fn create_session_input_multipart_handler(
    State(state): State<AppState>,
    AxumPath(session_id): AxumPath<String>,
    req: Request,
) -> Response {
    let headers = req.headers().clone();
    let caller = match authenticate_user(&headers, &state).await {
        Ok(c) => c,
        Err(resp) => return resp,
    };

    let body = match axum::body::to_bytes(req.into_body(), MAX_MULTIPART_BODY_BYTES).await {
        Ok(b) => b,
        Err(_) => {
            return json_err(
                StatusCode::PAYLOAD_TOO_LARGE,
                input_error_detail(
                    "payload_too_large",
                    "multipart body exceeds size limit",
                    "rejected",
                    None,
                    None,
                    None,
                    None,
                ),
            );
        }
    };

    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let parsed = match parse_multipart_input(content_type, &body) {
        Ok(p) => p,
        Err((code, err_code, msg)) => {
            return json_err(
                code,
                input_error_detail(err_code, &msg, "rejected", None, None, None, None),
            );
        }
    };

    let client_request_id = parsed
        .fields
        .get("client_request_id")
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    if client_request_id.is_empty() || client_request_id.len() > 64 {
        return json_err(
            StatusCode::UNPROCESSABLE_ENTITY,
            input_error_detail(
                "invalid_client_request_id",
                "client_request_id must not be blank",
                "rejected",
                None,
                Some(&client_request_id),
                None,
                None,
            ),
        );
    }

    let text = parsed.fields.get("text").cloned().unwrap_or_default();
    if let Err(msg) = validate_session_input_utf8_size(&text) {
        return json_err(StatusCode::UNPROCESSABLE_ENTITY, msg);
    }

    let intent = parsed
        .fields
        .get("intent")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| INPUT_INTENT_AUTO.to_string());
    if !matches!(
        intent.as_str(),
        INPUT_INTENT_AUTO | INPUT_INTENT_FOLLOW_UP | INPUT_INTENT_STEER
    ) {
        return json_err(
            StatusCode::BAD_REQUEST,
            input_error_detail(
                "invalid_intent",
                &format!("unknown intent: {intent:?}"),
                "rejected",
                None,
                Some(&client_request_id),
                None,
                None,
            ),
        );
    }

    if let Err((code, err_code, msg)) = validate_uploaded_attachments(&parsed.files) {
        return json_err(
            code,
            input_error_detail(
                err_code,
                &msg,
                "rejected",
                None,
                Some(&client_request_id),
                None,
                None,
            ),
        );
    }

    let model = parsed.fields.get("model").cloned();
    let effort = parsed.fields.get("effort").cloned();
    let req = NormalizedInputRequest {
        text,
        intent,
        client_request_id,
        report_id: None,
        model_specified: model.is_some(),
        model,
        effort_specified: effort.is_some(),
        effort,
        automated: false,
    };

    submit_authenticated_input(&state, &session_id, &caller, req, Some(parsed.files)).await
}

// Browser endpoints also take a machine bearer token. Only a signed-in owner
// can reset the unattended input count, regardless of the URL or body format.
async fn submit_authenticated_input(
    state: &AppState,
    session_id: &str,
    caller: &AuthenticatedCaller,
    mut req: NormalizedInputRequest,
    files: Option<Vec<InputUpload>>,
) -> Response {
    let session = match load_owned_session(state, session_id, caller.owner_id).await {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    if let Err(resp) = caller
        .machine_scope()
        .allow(session.device_id.as_deref(), "send input")
    {
        return resp;
    }
    if let Some(device) = &caller.device_credential {
        req.automated = true;
        req.text = wrap_automated_input_text(&req.text, &format!("device:{}", device.device_id));
        if let Err(msg) = validate_session_input_utf8_size(&req.text) {
            return json_err(StatusCode::UNPROCESSABLE_ENTITY, msg);
        }
    }
    let uploads = files.map(|files| InputUploads::build(&req.text, &req.intent, files));
    let resp =
        handle_unified_session_input(state, &session, caller.owner_id, &req, uploads.as_ref())
            .await;
    if !req.automated && resp.status().is_success() {
        stamp_owner_input_soon(state, &session.id, caller.owner_id);
    }
    resp
}

// ---------------------------------------------------------------------------
// 5, 6. List & cancel inputs (`GET /inputs`, `DELETE /inputs/live/{id}`)
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct ListInputsQuery {
    pub client_request_id: Option<String>,
}

pub(crate) async fn list_recent_input_summaries(
    state: &AppState,
    session_id: &str,
    owner_id: i64,
) -> Result<Vec<Value>, Response> {
    list_recent_input_summaries_at(state, session_id, owner_id)
        .await
        .map(|(rows, _)| rows)
}

/// The recent receipts and the catalog commit they were read at, which
/// orders two reads of them (`inputs_seq` on input rows).
pub(crate) async fn list_recent_input_summaries_at(
    state: &AppState,
    session_id: &str,
    owner_id: i64,
) -> Result<(Vec<Value>, Option<i64>), Response> {
    let val = state
        .catalog
        .call(
            "session.input.recent.list.v2",
            json!({ "session_id": session_id }),
        )
        .await
        .map_err(|_| {
            json_err(
                StatusCode::SERVICE_UNAVAILABLE,
                "Live input catalog is unavailable",
            )
        })?;
    let jwt_secret = state.auth.jwt_secret.as_deref();
    let rows = val
        .get("receipts")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .map(|r| project_receipt_summary(r, owner_id, jwt_secret))
                .collect()
        })
        .unwrap_or_default();
    let commit_seq = val.get("commit_seq").and_then(|v| match v {
        Value::String(s) => s.parse().ok(),
        other => other.as_i64(),
    });
    Ok((rows, commit_seq))
}

/// Where each Longhouse send among `events` came from, keyed by the transcript
/// event it became. Read for the user rows on the page, not from the recent
/// list: that one lets a delivered send go after five minutes, while the row it
/// became, and the photos on it, last. `None` when the read failed: a page
/// served without them would show a send as an anonymous row with no photos,
/// and the prepared-page cache would keep it so.
pub(crate) async fn input_origins_for_events(
    state: &AppState,
    session_id: &str,
    owner_id: i64,
    events: &[Value],
) -> Option<HashMap<String, Value>> {
    let mut event_ids: Vec<String> = events
        .iter()
        .filter(|event| event.get("role").and_then(Value::as_str).unwrap_or("user") == "user")
        .flat_map(|event| {
            [
                event
                    .get("event_id")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                Some(served_event_id(event)),
            ]
        })
        .flatten()
        .filter(|id| !id.is_empty())
        .collect();
    event_ids.sort_unstable();
    event_ids.dedup();
    if event_ids.is_empty() {
        return Some(HashMap::new());
    }
    let jwt_secret = state.auth.jwt_secret.as_deref();
    let mut receipts: Vec<Value> = Vec::new();
    // The catalog refuses more than 1000 ids in one lookup.
    for event_ids in event_ids.chunks(1000) {
        let val = state
            .catalog
            .call(
                "session.input.origins.list.v2",
                json!({ "session_id": session_id, "event_ids": event_ids }),
            )
            .await
            .ok()?;
        receipts.extend(
            val["receipts"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|r| project_receipt_summary(r, owner_id, jwt_secret)),
        );
    }
    Some(input_origins_by_event(&receipts))
}

/// `GET /api/sessions/{session_id}/inputs`
pub async fn list_session_inputs_handler(
    State(state): State<AppState>,
    AxumPath(session_id): AxumPath<String>,
    Query(query): Query<ListInputsQuery>,
    headers: HeaderMap,
) -> Response {
    let caller = match authenticate_user(&headers, &state).await {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    let session = match load_owned_session(&state, &session_id, caller.owner_id).await {
        Ok(s) => s,
        Err(resp) => return resp,
    };

    if let Some(crid) = query
        .client_request_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if crid.len() > 64 {
            return json_err(StatusCode::BAD_REQUEST, "client_request_id is too long");
        }
        let res = match state
            .catalog
            .call(
                "session.input.receipt.read.v2",
                json!({
                    "owner_id": caller.owner_id,
                    "session_id": session.id,
                    "client_request_id": crid,
                }),
            )
            .await
        {
            Ok(v) => v,
            Err(_) => {
                return json_err(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "Live input catalog is unavailable",
                );
            }
        };
        let list = if res.get("found").and_then(Value::as_bool) == Some(true) {
            res.get("receipt")
                .map(|r| {
                    vec![project_receipt_summary(
                        r,
                        caller.owner_id,
                        state.auth.jwt_secret.as_deref(),
                    )]
                })
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        return (StatusCode::OK, Json(list)).into_response();
    }

    let rows = match list_recent_input_summaries(&state, &session.id, caller.owner_id).await {
        Ok(r) => r,
        Err(resp) => return resp,
    };

    // Compute stable weak ETag over receipts + turn identity/state/freshness.
    let mut hasher = Sha256::new();
    for row in &rows {
        hasher.update(serde_json::to_string(row).unwrap_or_default().as_bytes());
        hasher.update(b"|");
    }
    let hex = format!("{:x}", hasher.finalize());
    let etag = format!("W/\"inputs-{}\"", &hex[..24]);

    if headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        == Some(etag.as_str())
    {
        let mut resp = StatusCode::NOT_MODIFIED.into_response();
        if let Ok(hv) = HeaderValue::from_str(&etag) {
            resp.headers_mut().insert(header::ETAG, hv);
        }
        return resp;
    }

    let mut resp = (StatusCode::OK, Json(rows)).into_response();
    if let Ok(hv) = HeaderValue::from_str(&etag) {
        resp.headers_mut().insert(header::ETAG, hv);
    }
    resp
}

/// `DELETE /api/sessions/{session_id}/inputs/live/{live_input_id}`
pub async fn cancel_live_session_input_handler(
    State(state): State<AppState>,
    AxumPath((session_id, live_input_id)): AxumPath<(String, String)>,
    headers: HeaderMap,
) -> Response {
    let caller = match authenticate_user(&headers, &state).await {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    let session = match load_owned_session(&state, &session_id, caller.owner_id).await {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    if let Err(resp) = caller
        .machine_scope()
        .allow(session.device_id.as_deref(), "cancel live input")
    {
        return resp;
    }
    let receipt_uuid = match parse_uuid_400(&live_input_id, "live_input_id") {
        Ok(u) => u.hyphenated().to_string(),
        Err(r) => return r,
    };
    let res = match state
        .catalog
        .call(
            "session.input.cancel.v2",
            json!({
                "session_id": session.id,
                "receipt_id": receipt_uuid,
            }),
        )
        .await
    {
        Ok(v) => v,
        Err(_) => {
            return json_err(
                StatusCode::SERVICE_UNAVAILABLE,
                "Live input catalog is unavailable",
            );
        }
    };
    if res.get("cancelled").and_then(Value::as_bool) != Some(true) {
        return json_err(StatusCode::CONFLICT, "input is no longer queued");
    }
    let rec = res.get("receipt");
    (
        StatusCode::OK,
        Json(json!({
            "cancelled": true,
            "live_input_id": rec.and_then(|r| str_field(r, "id")).unwrap_or(&receipt_uuid),
            "input_id": rec.and_then(|r| r.get("archive_session_input_id")).cloned().unwrap_or(Value::Null),
        })),
    )
        .into_response()
}

// ---------------------------------------------------------------------------
// 10, 11, 12. Explicit live send / interrupt / terminate (browser + agents)
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct SessionMessageRequest {
    message: String,
    #[serde(default)]
    source: Option<String>,
}

/// Send text now. The request has no id to replay by, so a human's send leaves
/// no receipt. An automated one is still admitted by the catalog, which keeps a
/// receipt for it.
pub(super) async fn send_live_impl(
    state: &AppState,
    owner_id: i64,
    session: &LoadedSession,
    body: SessionMessageRequest,
    automated: bool,
) -> Response {
    if body.message.is_empty() {
        return json_err(
            StatusCode::UNPROCESSABLE_ENTITY,
            "message must not be empty",
        );
    }
    if let Err(msg) = validate_session_input_utf8_size(&body.message) {
        return json_err(StatusCode::UNPROCESSABLE_ENTITY, msg);
    }
    if let Err(resp) = assert_live_session_action_available(session, "send") {
        return resp;
    }

    let request_id = Uuid::new_v4().simple().to_string()[..8].to_string();
    if state
        .session_chat
        .locks
        .acquire(&session.id, &request_id, SESSION_LOCK_TTL_SECS)
        .is_none()
    {
        let existing = state.session_chat.locks.get_lock_info(&session.id);
        return json_err(
            StatusCode::CONFLICT,
            json!({
                "error": "Session is currently in use",
                "code": "SESSION_LOCKED",
                "lock_info": {
                    "locked": true,
                    "holder": existing.as_ref().map(|l| l.holder.clone()),
                    "time_remaining_seconds": existing.as_ref().map(|l| l.time_remaining_seconds()),
                    "fork_available": true,
                }
            }),
        );
    }

    if !state.admission.is_open() {
        state
            .session_chat
            .locks
            .release(&session.id, Some(&request_id));
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({
                "accepted": false,
                "error_code": "runtime_draining",
                "error": "Runtime is restarting",
                "request_id": request_id,
                "runtime_epoch": state.admission.runtime_epoch,
                "retryable": true,
            })),
        )
            .into_response();
    }

    let mut receipt_id: Option<String> = None;
    if automated {
        let req = NormalizedInputRequest {
            text: body.message.clone(),
            intent: INPUT_INTENT_AUTO.to_string(),
            client_request_id: format!("send-live-{}", Uuid::new_v4().simple()),
            report_id: None,
            model_specified: false,
            model: None,
            effort_specified: false,
            effort: None,
            automated: true,
        };
        let command_id =
            managed_control_command_id(&session.id, MANAGED_CONTROL_COMMAND_SEND_TEXT, &request_id);
        let payload = receipt_upsert_payload(
            owner_id,
            session,
            &session.provider,
            session.device_id.as_deref(),
            &req.text,
            INPUT_INTENT_AUTO,
            INPUT_STATUS_DELIVERING,
            &req.client_request_id,
            None,
            Some(&command_id),
            Some(&request_id),
            None,
            true,
        );
        match admit_receipt(state, owner_id, &req, None, payload).await {
            Ok(admitted) => receipt_id = ptr_str(&admitted, "/receipt/id").map(String::from),
            Err(resp) => {
                state
                    .session_chat
                    .locks
                    .release(&session.id, Some(&request_id));
                return resp;
            }
        }
    }

    let dispatched_at = Utc::now();
    let res = dispatch_managed_control_command(
        state,
        owner_id,
        session,
        MANAGED_CONTROL_COMMAND_SEND_TEXT,
        "send",
        json!({ "text": body.message }),
        &request_id,
        CONTROL_COMMAND_TIMEOUT_SECS,
    )
    .await;

    let exit_code = res
        .data
        .get("exit_code")
        .and_then(Value::as_i64)
        .unwrap_or(if res.ok { 0 } else { 1 });
    if !res.ok || exit_code != 0 {
        state
            .session_chat
            .locks
            .release(&session.id, Some(&request_id));
        let detail = res
            .error
            .as_deref()
            .or_else(|| str_field(&res.data, "stderr"))
            .or_else(|| str_field(&res.data, "stdout"))
            .unwrap_or("Managed control dispatch failed");
        // An unknown outcome leaves the receipt delivering: the provider may
        // have taken it, and the stale sweep records it as unknown.
        if let Some(rid) = receipt_id
            .as_deref()
            .filter(|_| res.failure_reason.as_deref() != Some("indeterminate"))
        {
            let code = res.failure_reason.as_deref().unwrap_or("send_failed");
            finish_receipt(
                state,
                rid,
                &request_id,
                INPUT_STATUS_FAILED,
                Some(format!("{code}: {detail}").chars().take(500).collect()),
            )
            .await;
        }
        if matches!(
            res.failure_reason.as_deref(),
            Some("turn_active" | "input_not_claimed")
        ) {
            return (
                StatusCode::CONFLICT,
                Json(json!({
                    "accepted": false,
                    "error": if res.failure_reason.as_deref() == Some("turn_active") {
                        "The session is mid-turn, so nothing was sent; send again when the turn ends or queue it."
                    } else {
                        detail
                    },
                    "error_code": res.failure_reason,
                    "session_id": session.id,
                    "request_id": request_id,
                })),
            )
                .into_response();
        }
        let unknown = res.failure_reason.as_deref() == Some("indeterminate");
        return (
            if unknown {
                INPUT_OUTCOME_UNKNOWN_STATUS
            } else {
                INPUT_FAILED_STATUS
            },
            Json(json!({
                "accepted": false,
                "error": detail,
                "error_code": if unknown { "delivery_unknown" } else { "send_failed" },
                "session_id": session.id,
                "request_id": request_id,
            })),
        )
            .into_response();
    }

    if let Some(rid) = receipt_id.as_deref() {
        finish_delivered(state, rid, &request_id, &res.data).await;
    }

    // Hold the lock until the turn this send opened ends, then deliver
    // whatever queued behind it.
    schedule_release_after_send(
        state,
        owner_id,
        &session.id,
        &request_id,
        dispatched_at,
        &res.data,
    );

    let mut content = json!({
        "accepted": true,
        "session_id": session.id,
        "request_id": request_id,
        "verification": "live_control_ack",
    });
    if let Some(eid) = str_field(&res.data, "transcript_event_id") {
        content["transcript_event_id"] = json!(eid);
    }
    if let Some(cmd) = str_field(&res.data, "command") {
        content["command"] = json!(cmd);
        content["turn_started"] = res.data.get("turn_started").cloned().unwrap_or(Value::Null);
    }
    (StatusCode::OK, Json(content)).into_response()
}

/// `POST /api/sessions/{session_id}/send-live`
pub async fn send_to_live_session_handler(
    State(state): State<AppState>,
    AxumPath(session_id): AxumPath<String>,
    headers: HeaderMap,
    Json(body): Json<SessionMessageRequest>,
) -> Response {
    let caller = match authenticate_user(&headers, &state).await {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    let session = match load_owned_session(&state, &session_id, caller.owner_id).await {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    if let Err(resp) = caller
        .machine_scope()
        .allow(session.device_id.as_deref(), "send live input")
    {
        return resp;
    }
    if let Some(device) = &caller.device_credential {
        let source = format!("device:{}", device.device_id);
        return send_automated_live(&state, caller.owner_id, &session, body, &source).await;
    }
    let resp = send_live_impl(&state, caller.owner_id, &session, body, false).await;
    if resp.status().is_success() {
        stamp_owner_input_soon(&state, &session.id, caller.owner_id);
    }
    resp
}

/// `POST /api/agents/sessions/{session_id}/send-live`
pub async fn send_to_live_session_agents_handler(
    State(state): State<AppState>,
    AxumPath(session_id): AxumPath<String>,
    headers: HeaderMap,
    Json(body): Json<SessionMessageRequest>,
) -> Response {
    let principal = match verify_device_agents_caller(&headers, &state).await {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    let session = match load_owned_session(&state, &session_id, principal.owner_id).await {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    if let Err(resp) = principal
        .machine_scope(&state)
        .allow(session.device_id.as_deref(), "send live input")
    {
        return resp;
    }
    let source = resolve_automated_input_source(body.source.as_deref(), &headers, &principal);
    send_automated_live(&state, principal.owner_id, &session, body, &source).await
}

async fn send_automated_live(
    state: &AppState,
    owner_id: i64,
    session: &LoadedSession,
    mut body: SessionMessageRequest,
    source: &str,
) -> Response {
    if let Err(resp) = require_agent_session_open_for_input(session) {
        return resp;
    }
    if !body.message.is_empty() {
        body.message = wrap_automated_input_text(&body.message, source);
    }
    send_live_impl(state, owner_id, session, body, true).await
}

pub(super) async fn interrupt_live_impl(
    state: &AppState,
    owner_id: i64,
    session: &LoadedSession,
) -> Response {
    if let Err(resp) = assert_live_session_action_available(session, "interrupt") {
        return resp;
    }
    let request_id = Uuid::new_v4().simple().to_string()[..8].to_string();
    let res = dispatch_managed_control_command(
        state,
        owner_id,
        session,
        MANAGED_CONTROL_COMMAND_INTERRUPT,
        "interrupt",
        json!({}),
        &request_id,
        CONTROL_COMMAND_TIMEOUT_SECS,
    )
    .await;
    let released_lock = state.session_chat.locks.release(&session.id, None);
    let exit_code = res
        .data
        .get("exit_code")
        .and_then(Value::as_i64)
        .unwrap_or(if res.ok { 0 } else { 1 });

    if !res.ok || exit_code != 0 {
        let message = res
            .error
            .as_deref()
            .or_else(|| str_field(&res.data, "stderr"))
            .or_else(|| str_field(&res.data, "stdout"))
            .unwrap_or("Managed local interrupt failed");
        return json_err(
            StatusCode::FAILED_DEPENDENCY,
            json!({
                "code": "interrupt_failed",
                "error_code": "interrupt_failed",
                "message": message,
                "exit_code": exit_code,
                "released_lock": released_lock,
                "confirmed_stopped": false,
            }),
        );
    }

    (
        StatusCode::OK,
        Json(json!({
            "interrupt_dispatched": true,
            "confirmed_stopped": false,
            "session_id": session.id,
            "exit_code": 0,
            "error": Value::Null,
            "released_lock": released_lock,
            "cleanup": Value::Null,
            "close_note": Value::Null,
        })),
    )
        .into_response()
}

/// `POST /api/sessions/{session_id}/interrupt-live`
pub async fn interrupt_live_session_handler(
    State(state): State<AppState>,
    AxumPath(session_id): AxumPath<String>,
    headers: HeaderMap,
) -> Response {
    let caller = match authenticate_user(&headers, &state).await {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    let session = match load_owned_session(&state, &session_id, caller.owner_id).await {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    if let Err(resp) = caller
        .machine_scope()
        .allow(session.device_id.as_deref(), "interrupt live sessions")
    {
        return resp;
    }
    interrupt_live_impl(&state, caller.owner_id, &session).await
}

/// `POST /api/agents/sessions/{session_id}/interrupt-live`
pub async fn interrupt_live_session_agents_handler(
    State(state): State<AppState>,
    AxumPath(session_id): AxumPath<String>,
    headers: HeaderMap,
) -> Response {
    let principal = match verify_device_agents_caller(&headers, &state).await {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    let session = match load_owned_session(&state, &session_id, principal.owner_id).await {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    if let Err(resp) = principal
        .machine_scope(&state)
        .allow(session.device_id.as_deref(), "interrupt live sessions")
    {
        return resp;
    }
    interrupt_live_impl(&state, principal.owner_id, &session).await
}

pub(super) async fn terminate_live_impl(
    state: &AppState,
    owner_id: i64,
    session: &LoadedSession,
) -> Response {
    if let Err(resp) = assert_live_session_action_available(session, "terminate") {
        return resp;
    }
    let request_id = Uuid::new_v4().simple().to_string()[..8].to_string();
    let res = dispatch_managed_control_command(
        state,
        owner_id,
        session,
        MANAGED_CONTROL_COMMAND_TERMINATE,
        "terminate",
        json!({}),
        &request_id,
        CONTROL_COMMAND_TIMEOUT_SECS,
    )
    .await;
    let released_lock = state.session_chat.locks.release(&session.id, None);
    let exit_code = res
        .data
        .get("exit_code")
        .and_then(Value::as_i64)
        .unwrap_or(if res.ok { 0 } else { 1 });

    if !res.ok || exit_code != 0 {
        let message = res
            .error
            .as_deref()
            .or_else(|| str_field(&res.data, "stderr"))
            .or_else(|| str_field(&res.data, "stdout"))
            .unwrap_or("Managed local terminate failed");
        return json_err(
            StatusCode::FAILED_DEPENDENCY,
            json!({
                "code": "terminate_failed",
                "error_code": "terminate_failed",
                "message": message,
                "exit_code": exit_code,
                "released_lock": released_lock,
            }),
        );
    }

    (
        StatusCode::OK,
        Json(json!({
            "terminate_dispatched": true,
            "session_id": session.id,
            "exit_code": 0,
            "error": Value::Null,
            "released_lock": released_lock,
        })),
    )
        .into_response()
}

/// `POST /api/sessions/{session_id}/terminate-live`
pub async fn terminate_live_session_handler(
    State(state): State<AppState>,
    AxumPath(session_id): AxumPath<String>,
    headers: HeaderMap,
) -> Response {
    let caller = match authenticate_user(&headers, &state).await {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    let session = match load_owned_session(&state, &session_id, caller.owner_id).await {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    if let Err(resp) = caller
        .machine_scope()
        .allow(session.device_id.as_deref(), "terminate live sessions")
    {
        return resp;
    }
    terminate_live_impl(&state, caller.owner_id, &session).await
}

/// `POST /api/agents/sessions/{session_id}/terminate-live`
pub async fn terminate_live_session_agents_handler(
    State(state): State<AppState>,
    AxumPath(session_id): AxumPath<String>,
    headers: HeaderMap,
) -> Response {
    let principal = match verify_device_agents_caller(&headers, &state).await {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    let session = match load_owned_session(&state, &session_id, principal.owner_id).await {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    if let Err(resp) = principal
        .machine_scope(&state)
        .allow(session.device_id.as_deref(), "terminate live sessions")
    {
        return resp;
    }
    terminate_live_impl(&state, principal.owner_id, &session).await
}

/// Only requeue a Helm dispatch failure on explicit preconditions or a typed
/// steer refusal proving the provider did not accept the input. Generic
/// `command_failed` or unclassified errors must never auto-requeue after send.
fn should_requeue_helm_dispatch_failure(
    requested_intent: &str,
    effective_intent: &str,
    failure_reason: Option<&str>,
    turn_ended_steer: bool,
) -> bool {
    let explicit_precond = matches!(
        failure_reason,
        Some(
            "turn_active"
                | "input_not_claimed"
                | "session_not_attached"
                | "machine_offline"
                | "control_unavailable"
        )
    );
    let explicit_steer_refusal = turn_ended_steer
        || explicit_precond
        || matches!(
            failure_reason,
            Some("turn_ended" | "turn_not_steerable" | "no_active_turn")
        );
    explicit_precond
        || (requested_intent == INPUT_INTENT_AUTO
            && effective_intent == INPUT_INTENT_STEER
            && explicit_steer_refusal)
}

#[cfg(test)]
mod slice1_tests {
    use super::*;

    #[test]
    fn auto_helm_steer_never_requeues_generic_command_failed() {
        assert!(!should_requeue_helm_dispatch_failure(
            INPUT_INTENT_AUTO,
            INPUT_INTENT_STEER,
            Some("command_failed"),
            false,
        ));
        assert!(!should_requeue_helm_dispatch_failure(
            INPUT_INTENT_AUTO,
            INPUT_INTENT_STEER,
            None,
            false,
        ));
        assert!(should_requeue_helm_dispatch_failure(
            INPUT_INTENT_AUTO,
            INPUT_INTENT_STEER,
            Some("turn_ended"),
            false,
        ));
        assert!(should_requeue_helm_dispatch_failure(
            INPUT_INTENT_AUTO,
            INPUT_INTENT_STEER,
            Some("command_failed"),
            true,
        ));
        assert!(should_requeue_helm_dispatch_failure(
            INPUT_INTENT_FOLLOW_UP,
            INPUT_INTENT_FOLLOW_UP,
            Some("turn_active"),
            false,
        ));
    }
}
