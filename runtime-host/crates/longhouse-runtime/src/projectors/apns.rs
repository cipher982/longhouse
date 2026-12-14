//! APNs push request/outcome types, pure ES256 JWT generation (`ring`), and delivery worker.

use std::fs;
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use base64::engine::general_purpose::{STANDARD as BASE64_STD, URL_SAFE_NO_PAD};
use base64::Engine as _;
use chrono::Utc;
use ring::rand::SystemRandom;
use ring::signature::{EcdsaKeyPair, ECDSA_P256_SHA256_FIXED_SIGNING};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::AppState;

use super::state::CachedApnsToken;
use super::race_cancel;

const APNS_TOKEN_TTL_SECS: i64 = 50 * 60;
const APNS_REQUEST_TIMEOUT_SECS: u64 = 10;

// ---------------------------------------------------------------------------
// APNs Push Request / Outcome & Pure ES256 JWT Generation (`ring`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ApnsEnvironment {
    Sandbox,
    Production,
}

impl ApnsEnvironment {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Sandbox => "sandbox",
            Self::Production => "production",
        }
    }

    pub fn apns_host(self) -> &'static str {
        match self {
            Self::Production => "api.push.apple.com",
            Self::Sandbox => "api.sandbox.push.apple.com",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ApnsPushType {
    Alert,
    Background,
    Widgets,
    LiveActivity,
}

impl ApnsPushType {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Alert => "alert",
            Self::Background => "background",
            Self::Widgets => "widgets",
            Self::LiveActivity => "liveactivity",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApnsPushRequest {
    pub session_id: Option<String>,
    pub owner_id: Option<i64>,
    pub device_token: String,
    pub environment: ApnsEnvironment,
    pub push_type: ApnsPushType,
    pub payload: Value,
    pub collapse_id: String,
    pub expiration_secs: u64,
    pub priority: u8,
    pub time_sensitive: bool,
    pub activity_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApnsDeliveryOutcome {
    pub accepted: bool,
    pub status_code: u16,
    pub reason: Option<String>,
    pub unregistered: bool,
    pub detail: String,
}

/// Extract raw DER bytes from a PEM-encoded PKCS#8 `.p8` private key.
pub fn load_pkcs8_der_from_pem(pem: &str) -> Result<Vec<u8>> {
    let mut b64 = String::new();
    let mut in_block = false;
    for line in pem.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("-----BEGIN ") && trimmed.ends_with("-----") {
            in_block = true;
            continue;
        }
        if trimmed.starts_with("-----END ") && trimmed.ends_with("-----") {
            break;
        }
        if in_block && !trimmed.is_empty() {
            b64.push_str(trimmed);
        }
    }
    if b64.is_empty() {
        // Also accept raw unframed base64 PKCS#8 DER.
        let compact: String = pem.chars().filter(|c| !c.is_whitespace()).collect();
        if compact.is_empty() {
            anyhow::bail!("APNs private key PEM is empty");
        }
        return BASE64_STD
            .decode(compact)
            .context("failed to decode APNs private key base64");
    }
    BASE64_STD
        .decode(b64)
        .context("failed to decode APNs PEM base64 body")
}

/// Generate a RFC 7515 / Apple APNs ES256 provider JWT from PKCS#8 P-256 DER bytes.
///
/// Uses `ring::signature::ECDSA_P256_SHA256_FIXED_SIGNING` so the signature is
/// the exact 64-byte IEEE P1363 `r || s` concatenation required by JWT ES256.
pub fn generate_apns_es256_jwt(
    pkcs8_der: &[u8],
    key_id: &str,
    team_id: &str,
    issued_at_unix: i64,
) -> Result<String> {
    if key_id.trim().is_empty() || team_id.trim().is_empty() {
        anyhow::bail!("APNs key_id and team_id must be non-empty");
    }
    let rng = SystemRandom::new();
    let key_pair = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, pkcs8_der, &rng)
        .map_err(|e| anyhow!("invalid APNs P-256 PKCS#8 key: {e}"))?;

    let header_json = serde_json::to_vec(&json!({
        "alg": "ES256",
        "kid": key_id.trim(),
    }))?;
    let payload_json = serde_json::to_vec(&json!({
        "iss": team_id.trim(),
        "iat": issued_at_unix,
    }))?;

    let header_b64 = URL_SAFE_NO_PAD.encode(header_json);
    let payload_b64 = URL_SAFE_NO_PAD.encode(payload_json);
    let signing_input = format!("{header_b64}.{payload_b64}");

    let sig = key_pair
        .sign(&rng, signing_input.as_bytes())
        .map_err(|_| anyhow!("ES256 signing failed"))?;
    let sig_b64 = URL_SAFE_NO_PAD.encode(sig.as_ref());

    Ok(format!("{signing_input}.{sig_b64}"))
}


// ---------------------------------------------------------------------------
// 7. APNs Push Worker (`deliver_apns_push_once` + bounded mpsc loop)
// ---------------------------------------------------------------------------

async fn get_or_mint_apns_jwt(state: &AppState) -> Result<String> {
    let now_unix = Utc::now().timestamp();
    {
        let cache = state
            .projectors
            .apns_token_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(tok) = cache.as_ref() {
            if now_unix < tok.expires_at_unix {
                return Ok(tok.jwt.clone());
            }
        }
    }

    let cfg = state.projectors.config().clone();
    let key_id = cfg
        .apns_key_id
        .clone()
        .ok_or_else(|| anyhow!("APNS_KEY_ID is not configured"))?;
    let team_id = cfg
        .apns_team_id
        .clone()
        .ok_or_else(|| anyhow!("APNS_TEAM_ID is not configured"))?;

    let mint_guard = state.projectors.acquire_task_guard();
    let mint_cancel = state.lifecycle.cancel.clone();
    let mint_task = tokio::task::spawn_blocking(move || -> Result<String> {
        let _g = mint_guard;
        if mint_cancel.is_cancelled() {
            anyhow::bail!("tenant cancelled during APNs JWT mint");
        }
        let pem = if let Some(inline) = cfg.apns_private_key_p8 {
            inline
        } else if let Some(path) = cfg.apns_key_path {
            fs::read_to_string(&path)
                .with_context(|| format!("failed reading APNs key {}", path.display()))?
        } else {
            anyhow::bail!("no APNs private key configured");
        };
        let der = load_pkcs8_der_from_pem(&pem)?;
        generate_apns_es256_jwt(&der, &key_id, &team_id, now_unix)
    });
    let Some(mint_join) = race_cancel(&state.lifecycle.cancel, mint_task).await else {
        anyhow::bail!("tenant cancelled while minting APNs JWT");
    };
    let jwt = mint_join.map_err(|e| anyhow!("APNs JWT mint join error: {e}"))??;

    {
        let mut cache = state
            .projectors
            .apns_token_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        *cache = Some(CachedApnsToken {
            jwt: jwt.clone(),
            expires_at_unix: now_unix + APNS_TOKEN_TTL_SECS,
        });
    }
    Ok(jwt)
}

/// Deliver one APNs push (direct Apple APNs with ES256 JWT or via Control Plane
/// relay), record the outcome in per-tenant `ProjectorsRuntimeState`, and prune
/// `410 Unregistered` tokens via catalogd.
pub async fn deliver_apns_push_once(
    state: &AppState,
    req: &ApnsPushRequest,
) -> ApnsDeliveryOutcome {
    let cfg = state.projectors.config();
    if !cfg.apns_transport_ready() {
        let outcome = ApnsDeliveryOutcome {
            accepted: false,
            status_code: 0,
            reason: Some("apns_disabled".to_string()),
            unregistered: false,
            detail: "APNs transport disabled or unconfigured".to_string(),
        };
        state.projectors.record_apns_push_outcome(req, &outcome);
        return outcome;
    }

    let cancel = &state.lifecycle.cancel;
    let outcome = if cfg.apns_direct_configured() {
        send_apns_direct(state, req).await
    } else {
        send_apns_via_cp_relay(state, req).await
    };

    state.projectors.record_apns_push_outcome(req, &outcome);

    if outcome.unregistered && !cancel.is_cancelled() {
        prune_unregistered_apns_target(state, req).await;
    }

    outcome
}

async fn send_apns_direct(state: &AppState, req: &ApnsPushRequest) -> ApnsDeliveryOutcome {
    let cancel = &state.lifecycle.cancel;
    let cfg = state.projectors.config();
    let jwt = match get_or_mint_apns_jwt(state).await {
        Ok(t) => t,
        Err(err) => {
            return ApnsDeliveryOutcome {
                accepted: false,
                status_code: 0,
                reason: Some("jwt_sign_failed".to_string()),
                unregistered: false,
                detail: err.to_string(),
            };
        }
    };

    let topic = match req.push_type {
        ApnsPushType::Widgets => format!("{}.push-type.widgets", cfg.apns_bundle_id),
        ApnsPushType::LiveActivity => format!("{}.push-type.liveactivity", cfg.apns_bundle_id),
        ApnsPushType::Alert | ApnsPushType::Background => cfg.apns_bundle_id.clone(),
    };
    let expiration = Utc::now()
        .timestamp()
        .saturating_add(req.expiration_secs as i64);
    let url = format!(
        "https://{}/3/device/{}",
        req.environment.apns_host(),
        req.device_token
    );

    let mut builder = state
        .host
        .http
        .post(&url)
        .timeout(Duration::from_secs(APNS_REQUEST_TIMEOUT_SECS))
        .header("authorization", format!("bearer {jwt}"))
        .header("apns-topic", topic)
        .header("apns-push-type", req.push_type.as_str())
        .header("apns-priority", req.priority.to_string())
        .header("apns-collapse-id", &req.collapse_id)
        .header("apns-expiration", expiration.to_string())
        .json(&req.payload);
    if req.time_sensitive {
        builder = builder.header("apns-interruption-level", "time-sensitive");
    }

    let Some(resp_res) = race_cancel(cancel, builder.send()).await else {
        return ApnsDeliveryOutcome {
            accepted: false,
            status_code: 0,
            reason: Some("cancelled".to_string()),
            unregistered: false,
            detail: "cancelled".to_string(),
        };
    };
    let resp = match resp_res {
        Ok(r) => r,
        Err(err) => {
            return ApnsDeliveryOutcome {
                accepted: false,
                status_code: 0,
                reason: Some("transport_error".to_string()),
                unregistered: false,
                detail: err.to_string(),
            };
        }
    };
    let status = resp.status().as_u16();
    let body_text = match race_cancel(cancel, resp.text()).await {
        Some(Ok(t)) => t,
        _ => String::new(),
    };
    let reason = serde_json::from_str::<Value>(&body_text)
        .ok()
        .and_then(|v| v.get("reason").and_then(Value::as_str).map(String::from));
    let unregistered = status == 410
        || matches!(
            reason.as_deref(),
            Some("Unregistered" | "BadDeviceToken" | "DeviceTokenNotForTopic")
        );

    ApnsDeliveryOutcome {
        accepted: (200..300).contains(&status),
        status_code: status,
        reason,
        unregistered,
        detail: format!(
            "{status} {}",
            body_text.chars().take(200).collect::<String>()
        ),
    }
}

async fn send_apns_via_cp_relay(state: &AppState, req: &ApnsPushRequest) -> ApnsDeliveryOutcome {
    let cancel = &state.lifecycle.cancel;
    let cfg = state.projectors.config();
    let Some(cp_url) = cfg.control_plane_url.as_deref() else {
        return ApnsDeliveryOutcome {
            accepted: false,
            status_code: 0,
            reason: Some("relay_unconfigured".to_string()),
            unregistered: false,
            detail: "CONTROL_PLANE_URL is unset".to_string(),
        };
    };
    let secret = cfg.control_plane_internal_secret.as_deref().unwrap_or("");
    let url = format!(
        "{cp_url}/api/tenant/{}/push/apns",
        state.lifecycle.tenant_id
    );
    let body = json!({
        "push_type": req.push_type.as_str(),
        "device_token": req.device_token,
        "environment": req.environment.as_str(),
        "payload": req.payload,
        "collapse_id": req.collapse_id,
        "expiration_seconds": req.expiration_secs,
        "priority": req.priority,
        "time_sensitive": req.time_sensitive,
    });

    let fut = state
        .host
        .http
        .post(&url)
        .timeout(Duration::from_secs(APNS_REQUEST_TIMEOUT_SECS))
        .header("X-Internal-Token", secret)
        .json(&body)
        .send();
    let Some(resp_res) = race_cancel(cancel, fut).await else {
        return ApnsDeliveryOutcome {
            accepted: false,
            status_code: 0,
            reason: Some("cancelled".to_string()),
            unregistered: false,
            detail: "cancelled".to_string(),
        };
    };
    let resp = match resp_res {
        Ok(r) => r,
        Err(err) => {
            return ApnsDeliveryOutcome {
                accepted: false,
                status_code: 0,
                reason: Some("relay_transport_error".to_string()),
                unregistered: false,
                detail: err.to_string(),
            };
        }
    };
    let status = resp.status().as_u16();
    let text = match race_cancel(cancel, resp.text()).await {
        Some(Ok(t)) => t,
        _ => String::new(),
    };
    if status >= 300 {
        return ApnsDeliveryOutcome {
            accepted: false,
            status_code: status,
            reason: Some("relay_error".to_string()),
            unregistered: false,
            detail: format!(
                "relay {status} {}",
                text.chars().take(200).collect::<String>()
            ),
        };
    }
    let parsed: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
    let accepted = parsed
        .get("accepted")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let apns_status = parsed
        .get("apns_status")
        .and_then(Value::as_u64)
        .unwrap_or(status as u64) as u16;
    let reason = parsed
        .get("reason")
        .and_then(Value::as_str)
        .map(str::to_string);
    let unregistered = apns_status == 410
        || matches!(
            reason.as_deref(),
            Some("Unregistered" | "BadDeviceToken" | "DeviceTokenNotForTopic")
        );

    ApnsDeliveryOutcome {
        accepted,
        status_code: apns_status,
        reason: reason.clone(),
        unregistered,
        detail: format!("apns {apns_status} {}", reason.as_deref().unwrap_or("")),
    }
}

async fn prune_unregistered_apns_target(state: &AppState, req: &ApnsPushRequest) {
    let cancel = &state.lifecycle.cancel;
    if let (Some(owner_id), Some(activity_id)) = (req.owner_id, req.activity_id.as_deref()) {
        let _ = race_cancel(
            cancel,
            state.catalog.call(
                "notification.apns.live_activity.end.v2",
                json!({
                    "owner_id": owner_id,
                    "activity_id": activity_id,
                    "ended_at": Utc::now().to_rfc3339(),
                }),
            ),
        )
        .await;
    }
    // Best-effort device token prune when supported by catalogd.
    if let Some(owner_id) = req.owner_id {
        let _ = race_cancel(
            cancel,
            state.catalog.call(
                "notification.apns.device.revoke.v2",
                json!({
                    "owner_id": owner_id,
                    "device_token": req.device_token,
                    "revoked_at": Utc::now().to_rfc3339(),
                }),
            ),
        )
        .await;
    }
}
