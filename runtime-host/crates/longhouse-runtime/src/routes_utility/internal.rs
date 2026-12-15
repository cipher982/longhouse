//! Internal secret-gated endpoints (tenant funnel metrics, `zms_` machine
//! summary token minting).

use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use chrono::Utc;
use ring::hmac;
use serde::Deserialize;
use serde_json::{json, Map, Value};

use crate::http_util::json_err;
use crate::AppState;

use super::config::{
    FUNNEL_SCHEMA, MACHINE_SUMMARY_KEY_PURPOSE, MACHINE_SUMMARY_SCOPE,
    MACHINE_SUMMARY_TOKEN_PREFIX,
};
use super::require_internal_token;

/// `GET /api/internal/funnel`
pub(super) async fn internal_funnel_handler(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(resp) = require_internal_token(&headers, &state) {
        return resp;
    }
    if !state.utility.config.funnel_facts_enabled {
        return json_err(
            StatusCode::NOT_FOUND,
            "funnel facts are not enabled on this runtime",
        );
    }

    let owner = match state.catalog.call("auth.owner.get.v2", json!({})).await {
        Ok(v) => v,
        Err(_) => return json_err(StatusCode::SERVICE_UNAVAILABLE, "catalog unavailable"),
    };
    let catalog_facts = if owner.get("found").and_then(Value::as_bool) == Some(true) {
        let Some(oid) = owner.get("owner_id").and_then(Value::as_i64) else {
            return json_err(StatusCode::SERVICE_UNAVAILABLE, "catalog unavailable");
        };
        match state
            .catalog
            .call(
                "tenant.funnel.facts.read.v2",
                json!({ "owner_id": oid.to_string() }),
            )
            .await
        {
            Ok(v) => v,
            Err(_) => return json_err(StatusCode::SERVICE_UNAVAILABLE, "catalog unavailable"),
        }
    } else {
        json!({})
    };

    let usage_enabled = state.utility.config.funnel_usage_enabled;
    let side = {
        let guard = state
            .utility
            .funnel
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.snapshot(usage_enabled)
    };

    let devices = catalog_facts
        .get("devices")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let mut milestones = side
        .get("milestones")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let heartbeat = milestones.remove("heartbeat");

    let mut providers = Map::new();
    if let Some(arr) = catalog_facts.get("providers").and_then(Value::as_array) {
        for row in arr {
            if let Some(p) = row.get("provider").and_then(Value::as_str) {
                providers.insert(
                    p.to_string(),
                    json!({
                        "sessions": row.get("sessions").and_then(Value::as_i64).unwrap_or(0),
                        "first_shipped_at": row.get("first_shipped_at").cloned().unwrap_or(Value::Null),
                    }),
                );
            }
        }
    }

    let mut doc = json!({
        "schema": FUNNEL_SCHEMA,
        "generated_at": Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string(),
        "machines": {
            "first_connected_at": devices.get("first_created_at").cloned().unwrap_or(Value::Null),
        },
        "providers": Value::Object(providers),
        "milestones": Value::Object(milestones),
        "active_days": side.get("active_days").cloned().unwrap_or_else(|| json!({"web": [], "ios": []})),
    });

    if usage_enabled {
        doc["machines"] = json!({
            "first_token_at": devices.get("first_created_at").cloned().unwrap_or(Value::Null),
            "first_connected_at": heartbeat
                .as_ref()
                .and_then(|h| h.get("first_at"))
                .cloned()
                .unwrap_or(Value::Null),
        });
        doc["daily_usage"] = side
            .get("daily_usage")
            .cloned()
            .unwrap_or_else(|| json!([]));
        doc["console_turns"] = catalog_facts
            .get("console_turns")
            .cloned()
            .unwrap_or_else(|| json!([]));
    }

    (StatusCode::OK, Json(doc)).into_response()
}

#[derive(Debug, Deserialize)]
pub(super) struct MachineSummaryTokenQuery {
    days: Option<i64>,
}

fn summary_audience(state: &AppState) -> Option<&str> {
    match state.utility.config.instance_id.as_deref() {
        Some(id) if !id.is_empty() => Some(id),
        _ if state.auth.control_plane_auth => None,
        _ => Some("self-host"),
    }
}

fn summary_token_key(secret: &str) -> hmac::Key {
    let key_mac = hmac::Key::new(hmac::HMAC_SHA256, secret.as_bytes());
    let derived = hmac::sign(&key_mac, MACHINE_SUMMARY_KEY_PURPOSE);
    hmac::Key::new(hmac::HMAC_SHA256, derived.as_ref())
}

#[derive(Deserialize)]
struct SummaryClaims {
    sub: i64,
    aud: String,
    scp: String,
    exp: i64,
}

// Called only on GET /api/agents/machines/summary. This is never a device credential.
pub(crate) fn machine_summary_owner(state: &AppState, token: &str) -> Option<i64> {
    let secret = state.internal_api_secret.as_deref().filter(|s| !s.is_empty())?;
    let (payload, tag) = token.strip_prefix(MACHINE_SUMMARY_TOKEN_PREFIX)?.split_once('.')?;
    let mac = URL_SAFE_NO_PAD.decode(tag).ok()?;
    hmac::verify(&summary_token_key(secret), payload.as_bytes(), &mac).ok()?;
    let claims: SummaryClaims = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(payload).ok()?).ok()?;
    (claims.scp == MACHINE_SUMMARY_SCOPE
        && claims.aud == summary_audience(state)?
        && claims.sub > 0
        && claims.exp > Utc::now().timestamp())
        .then_some(claims.sub)
}

pub(super) fn issue_machine_summary_token(
    secret: &str,
    owner_id: i64,
    audience: &str,
    lifetime_seconds: i64,
) -> (String, i64) {
    let token_key = summary_token_key(secret);

    let expires_at = Utc::now().timestamp() + lifetime_seconds;
    let payload_json = format!(
        r#"{{"sub":{owner_id},"scp":"{MACHINE_SUMMARY_SCOPE}","aud":{},"exp":{expires_at}}}"#,
        serde_json::to_string(audience).unwrap_or_else(|_| "\"self-host\"".to_string()),
    );
    let payload_b64 = URL_SAFE_NO_PAD.encode(payload_json.as_bytes());
    let mac = hmac::sign(&token_key, payload_b64.as_bytes());
    let mac_b64 = URL_SAFE_NO_PAD.encode(mac.as_ref());
    (
        format!("{MACHINE_SUMMARY_TOKEN_PREFIX}{payload_b64}.{mac_b64}"),
        expires_at,
    )
}

/// `POST /api/internal/machine-summary-token`
pub(super) async fn internal_machine_summary_token_handler(
    State(state): State<AppState>,
    Query(query): Query<MachineSummaryTokenQuery>,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) = require_internal_token(&headers, &state) {
        return resp;
    }
    let days = query.days.unwrap_or(180);
    if !(1..=365).contains(&days) {
        return json_err(
            StatusCode::UNPROCESSABLE_ENTITY,
            "days must be between 1 and 365",
        );
    }
    let owner = match state.catalog.call("auth.owner.get.v2", json!({})).await {
        Ok(v) => v,
        Err(_) => return json_err(StatusCode::SERVICE_UNAVAILABLE, "catalog unavailable"),
    };
    if owner.get("found").and_then(Value::as_bool) != Some(true) {
        return json_err(StatusCode::NOT_FOUND, "no owner");
    }
    let Some(owner_id) = owner.get("owner_id").and_then(Value::as_i64) else {
        return json_err(StatusCode::NOT_FOUND, "no owner");
    };
    let Some(secret) = state.internal_api_secret.as_deref() else {
        return json_err(StatusCode::UNAUTHORIZED, "internal authentication required");
    };
    let Some(audience) = summary_audience(&state) else {
        return json_err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "INSTANCE_ID is required in hosted mode",
        );
    };
    let (token, expires_at) =
        issue_machine_summary_token(secret, owner_id, audience, days * 86_400);
    (
        StatusCode::OK,
        Json(json!({
            "token": token,
            "scope": MACHINE_SUMMARY_SCOPE,
            "expires_at": expires_at,
        })),
    )
        .into_response()
}
