//! Admin status & database reset, test session runtime setup, provider action
//! coverage, model catalog, speed summary, and system capabilities/info/reset/seed.

use std::time::Instant;

use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{Extensions, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use uuid::Uuid;

use crate::agent_auth::{verify_agents_caller, AgentAuthError};
use crate::http_util::{json_err, peer_from_extensions};
use crate::routes_auth::authenticate_user;
use crate::routes_workspace::{derive_machine_health, DerivedMachineHealth};
use crate::AppState;

use super::config::ModelApiEntry;
use super::{percentile_ms, percentile_raw, require_admin_caller, require_single_tenant_cfg};

// ---------------------------------------------------------------------------
// Section 4: Admin Routes (3)
// ---------------------------------------------------------------------------

/// `GET /api/admin/super-admin-status`
pub(super) async fn admin_super_admin_status_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    ext: Extensions,
) -> Response {
    let caller = match require_admin_caller(&headers, peer_from_extensions(&ext), &state).await {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    let user_email = caller
        .user
        .get("email")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let is_super_admin = !user_email.is_empty()
        && state
            .utility
            .config
            .admin_emails
            .iter()
            .any(|e| e == &user_email);
    (
        StatusCode::OK,
        Json(json!({ "is_super_admin": is_super_admin })),
    )
        .into_response()
}

/// `POST /api/admin/reset-database`
pub(super) async fn admin_reset_database_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    ext: Extensions,
) -> Response {
    if let Err(resp) = require_admin_caller(&headers, peer_from_extensions(&ext), &state).await {
        return resp;
    }
    if !state.utility.config.e2e_reset_enabled {
        return json_err(
            StatusCode::FORBIDDEN,
            "This endpoint is available only in test:e2e.",
        );
    }

    let catalog_result = match state
        .catalog
        .call("test.user_data.reset.v2", json!({}))
        .await
    {
        Ok(v) => v,
        Err(err) => {
            return json_err(
                StatusCode::SERVICE_UNAVAILABLE,
                format!("E2E catalog reset failed: {err}"),
            );
        }
    };
    let search_result = if state.search.is_enabled() {
        match state
            .search
            .call("test.user_data.reset.v2", json!({}))
            .await
        {
            Ok(v) => v,
            Err(err) => {
                return json_err(
                    StatusCode::SERVICE_UNAVAILABLE,
                    format!("E2E search reset failed: {err}"),
                );
            }
        }
    } else {
        json!({"ok": true, "disabled": true})
    };

    state.device_token_cache.clear().await;
    state.utility.reset_volatile_state();

    (
        StatusCode::OK,
        Json(json!({
            "message": "E2E catalog and search data cleared successfully",
            "operation": "clear_data",
            "catalog": catalog_result,
            "search": search_result,
        })),
    )
        .into_response()
}

#[derive(Debug, Deserialize)]
pub(super) struct ConfigureTestSessionRuntimeReq {
    #[serde(default = "default_e2e_provider")]
    provider: String,
    #[serde(default = "default_e2e_project")]
    project: String,
    #[serde(default = "default_e2e_cwd")]
    cwd: String,
    #[serde(default = "default_execution_home")]
    execution_home: String,
    #[serde(default)]
    managed_transport: Option<String>,
    #[serde(default)]
    device_id: Option<String>,
    #[serde(default)]
    managed_session_name: Option<String>,
    #[serde(default)]
    observed_at: Option<String>,
}

fn default_e2e_provider() -> String {
    "codex".to_string()
}
fn default_e2e_project() -> String {
    "e2e".to_string()
}
fn default_e2e_cwd() -> String {
    "/tmp".to_string()
}
fn default_execution_home() -> String {
    "managed_local".to_string()
}

/// `POST /api/admin/test/sessions/{session_id}/runtime`
pub(super) async fn admin_configure_test_session_runtime_handler(
    State(state): State<AppState>,
    AxumPath(session_id_raw): AxumPath<String>,
    headers: HeaderMap,
    ext: Extensions,
    Json(req): Json<ConfigureTestSessionRuntimeReq>,
) -> Response {
    let caller = match require_admin_caller(&headers, peer_from_extensions(&ext), &state).await {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    if !state.utility.config.e2e_reset_enabled {
        return json_err(
            StatusCode::FORBIDDEN,
            "This endpoint is available only in test:e2e.",
        );
    }
    if req.execution_home != "managed_local" {
        return json_err(
            StatusCode::UNPROCESSABLE_ENTITY,
            "execution_home must be managed_local",
        );
    }
    let session_id = match Uuid::parse_str(session_id_raw.trim()) {
        Ok(u) => u.hyphenated().to_string(),
        Err(_) => return json_err(StatusCode::BAD_REQUEST, "session_id must be a valid UUID"),
    };

    let managed_transport = req
        .managed_transport
        .unwrap_or_else(|| "codex_app_server".to_string());
    if !matches!(
        managed_transport.as_str(),
        "claude_channel_bridge"
            | "codex_app_server"
            | "opencode_server_bridge"
            | "opencode_process"
            | "antigravity_hook_inbox"
            | "antigravity_process"
    ) {
        return json_err(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Unsupported managed_transport",
        );
    }

    let observed_at = req
        .observed_at
        .as_deref()
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|dt| dt.with_timezone(&Utc))
        .unwrap_or_else(Utc::now);
    let device_id = req.device_id.unwrap_or_else(|| "e2e-machine".to_string());
    let managed_session_name = req
        .managed_session_name
        .unwrap_or_else(|| format!("e2e-{}", &session_id[..8]));

    let launch = match state
        .catalog
        .call(
            "session.launch.local.create.v2",
            json!({
                "launch": {
                    "owner_id": caller.owner_id,
                    "git_repo": Value::Null,
                    "git_branch": Value::Null,
                    "started_at": observed_at.to_rfc3339(),
                    "expires_at": (observed_at + ChronoDuration::minutes(5)).to_rfc3339(),
                    "plan": {
                        "session_id": session_id,
                        "provider": req.provider,
                        "provider_session_id": Uuid::new_v4().hyphenated().to_string(),
                        "device_id": device_id,
                        "cwd": req.cwd,
                        "project": req.project,
                        "display_name": "Browser E2E managed session",
                        "managed_session_name": managed_session_name,
                        "permission_mode": "bypass",
                        "launch_actor": "human_shell",
                        "launch_surface": "terminal",
                        "environment": "test:e2e",
                        "origin_kind": "helm",
                        "hidden_from_default_timeline": 0,
                        "managed_transport": managed_transport,
                        "attach_command": "",
                        "provider_config": {},
                    }
                }
            }),
        )
        .await
    {
        Ok(v) => v,
        Err(err) => {
            return json_err(
                StatusCode::SERVICE_UNAVAILABLE,
                format!("E2E catalog launch failed: {err}"),
            );
        }
    };

    let run_id = launch
        .get("run_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if let Err(err) = state
        .catalog
        .call(
            "session.launch.local.finish.v2",
            json!({
                "outcome": {
                    "session_id": session_id,
                    "run_id": run_id,
                    "owner_id": caller.owner_id,
                    "device_id": device_id,
                    "state": "adopted",
                    "error_code": Value::Null,
                    "error_message": Value::Null,
                    "observed_at": (observed_at + ChronoDuration::seconds(1)).to_rfc3339(),
                }
            }),
        )
        .await
    {
        return json_err(
            StatusCode::SERVICE_UNAVAILABLE,
            format!("E2E catalog finish failed: {err}"),
        );
    }

    (
        StatusCode::OK,
        Json(json!({
            "session_id": session_id,
            "execution_home": "managed_local",
            "managed_transport": managed_transport,
            "device_id": device_id,
            "managed_session_name": managed_session_name,
            "ended_at": Value::Null,
        })),
    )
        .into_response()
}


// ---------------------------------------------------------------------------
// Section 7: Provider Action Coverage, Models, Speed, System, Internal, Metrics (10)
// ---------------------------------------------------------------------------

struct ProviderContractSpec {
    name: &'static str,
    delegation_spawn_absent: bool,
    delegation_bg_absent: bool,
    codex_pause_answers: bool,
}

const MANAGED_PROVIDERS: &[ProviderContractSpec] = &[
    ProviderContractSpec {
        name: "antigravity",
        delegation_spawn_absent: false,
        delegation_bg_absent: false,
        codex_pause_answers: false,
    },
    ProviderContractSpec {
        name: "claude",
        delegation_spawn_absent: false,
        delegation_bg_absent: false,
        codex_pause_answers: false,
    },
    ProviderContractSpec {
        name: "codex",
        delegation_spawn_absent: false,
        delegation_bg_absent: true,
        codex_pause_answers: true,
    },
    ProviderContractSpec {
        name: "cursor",
        delegation_spawn_absent: false,
        delegation_bg_absent: false,
        codex_pause_answers: false,
    },
    ProviderContractSpec {
        name: "omp",
        delegation_spawn_absent: false,
        delegation_bg_absent: false,
        codex_pause_answers: false,
    },
    ProviderContractSpec {
        name: "opencode",
        delegation_spawn_absent: false,
        delegation_bg_absent: false,
        codex_pause_answers: false,
    },
    ProviderContractSpec {
        name: "pi",
        delegation_spawn_absent: true,
        delegation_bg_absent: true,
        codex_pause_answers: false,
    },
];

fn build_provider_action_row(spec: &ProviderContractSpec) -> Value {
    let subagent_proofs = json!([
        {
            "scenario": "opencode_orchestration_projection",
            "assertion": "task_child_attached_to_primary_parent"
        },
        {
            "scenario": "opencode_orchestration_projection",
            "assertion": "nested_subagent_attached_to_subagent_parent"
        }
    ]);
    let fork_proofs = json!([
        {
            "scenario": "opencode_orchestration_projection",
            "assertion": "fork_remains_timeline_visible"
        }
    ]);

    let make_action = |id: &str,
                       label: &str,
                       state: &str,
                       reason_code: &str,
                       reason: String,
                       proof_refs: Value| {
        json!({
            "id": id,
            "product_label": label,
            "state": state,
            "reason_code": reason_code,
            "reason": reason,
            "proof_refs": proof_refs,
        })
    };

    let mut actions = Map::new();
    actions.insert(
        "observe_transcript".to_string(),
        make_action(
            "observe_transcript",
            "Observe transcript",
            "supported",
            "contract_proven",
            "Managed provider contract declares and proves transcript_binding.".to_string(),
            json!([]),
        ),
    );
    if spec.delegation_spawn_absent {
        let msg = format!(
            "Managed provider contract declares transcript signal delegation.spawn=upstream_absent for {}.",
            spec.name
        );
        actions.insert(
            "observe_child_sessions".to_string(),
            make_action(
                "observe_child_sessions",
                "Observe child sessions",
                "absent",
                "provider_surface_absent",
                msg.clone(),
                json!([]),
            ),
        );
        actions.insert(
            "classify_forks".to_string(),
            make_action(
                "classify_forks",
                "Classify forks",
                "unknown",
                "observation_proof_missing",
                "Observation proof is missing or not passing.".to_string(),
                fork_proofs.clone(),
            ),
        );
        actions.insert(
            "classify_subagents".to_string(),
            make_action(
                "classify_subagents",
                "Classify subagents",
                "absent",
                "provider_surface_absent",
                msg,
                json!([]),
            ),
        );
    } else {
        actions.insert(
            "observe_child_sessions".to_string(),
            make_action(
                "observe_child_sessions",
                "Observe child sessions",
                "unknown",
                "required_proof_missing",
                "Required harness assertions are missing or not passing.".to_string(),
                subagent_proofs.clone(),
            ),
        );
        actions.insert(
            "classify_forks".to_string(),
            make_action(
                "classify_forks",
                "Classify forks",
                "unknown",
                "observation_proof_missing",
                "Observation proof is missing or not passing.".to_string(),
                fork_proofs.clone(),
            ),
        );
        actions.insert(
            "classify_subagents".to_string(),
            make_action(
                "classify_subagents",
                "Classify subagents",
                "unknown",
                "required_proof_missing",
                "Required harness assertions are missing or not passing.".to_string(),
                subagent_proofs,
            ),
        );
    }
    actions.insert(
        "send_prompt".to_string(),
        make_action(
            "send_prompt",
            "Send prompt",
            "supported",
            "contract_proven",
            "Managed provider contract declares and proves send_input.".to_string(),
            json!([]),
        ),
    );
    actions.insert(
        "send_async_prompt".to_string(),
        make_action(
            "send_async_prompt",
            "Send async prompt",
            "unknown",
            "proof_requirement_undeclared",
            "No proof requirement is declared.".to_string(),
            json!([]),
        ),
    );
    if spec.codex_pause_answers {
        actions.insert(
            "structured_question".to_string(),
            make_action(
                "structured_question",
                "Structured question",
                "supported",
                "provider_pause_answer_supported",
                "Codex structured question requests can be detected and answered through managed pause response.".to_string(),
                json!([]),
            ),
        );
        actions.insert(
            "plan_approval".to_string(),
            make_action(
                "plan_approval",
                "Plan approval",
                "supported",
                "provider_pause_answer_supported",
                "Codex plan approval requests are detected and answered through managed pause response.".to_string(),
                json!([]),
            ),
        );
    } else {
        actions.insert(
            "structured_question".to_string(),
            make_action(
                "structured_question",
                "Structured question",
                "read_only",
                "provider_pause_detect_only",
                "Longhouse can detect structured questions for this provider, but answer delivery is not proven.".to_string(),
                json!([]),
            ),
        );
        actions.insert(
            "plan_approval".to_string(),
            make_action(
                "plan_approval",
                "Plan approval",
                "unknown",
                "provider_surface_unproven",
                "Plan approval semantics are not proven for this provider.".to_string(),
                json!([]),
            ),
        );
    }
    actions.insert(
        "abort".to_string(),
        make_action(
            "abort",
            "Interrupt turn",
            "supported",
            "contract_proven",
            "Managed provider contract declares and proves interrupt.".to_string(),
            json!([]),
        ),
    );
    actions.insert(
        "reattach".to_string(),
        make_action(
            "reattach",
            "Reattach",
            "supported",
            "contract_proven",
            "Managed provider contract declares and proves reattach.".to_string(),
            json!([]),
        ),
    );
    actions.insert(
        "fork".to_string(),
        make_action(
            "fork",
            "Create fork",
            "unknown",
            "observation_proof_missing",
            "Observation proof is missing or not passing.".to_string(),
            fork_proofs,
        ),
    );
    actions.insert(
        "switch_actor".to_string(),
        make_action(
            "switch_actor",
            "Switch active actor",
            "unknown",
            "provider_actor_switch_unmapped",
            "Provider actor switching is not yet mapped to a Longhouse control contract."
                .to_string(),
            json!([]),
        ),
    );
    if spec.delegation_bg_absent {
        actions.insert(
            "background_task_status".to_string(),
            make_action(
                "background_task_status",
                "Background task status",
                "absent",
                "provider_surface_absent",
                format!(
                    "Managed provider contract declares transcript signal delegation.background=upstream_absent for {}.",
                    spec.name
                ),
                json!([]),
            ),
        );
    } else {
        actions.insert(
            "background_task_status".to_string(),
            make_action(
                "background_task_status",
                "Background task status",
                "unknown",
                "provider_background_status_unproven",
                "Background task status is not yet proven as a provider action surface."
                    .to_string(),
                json!([]),
            ),
        );
    }

    let mut summary = Map::new();
    for st in ["supported", "read_only", "unknown", "unsupported", "absent"] {
        let count = actions
            .values()
            .filter(|v| v.get("state").and_then(Value::as_str) == Some(st))
            .count();
        summary.insert(st.to_string(), json!(count));
    }

    json!({
        "provider": spec.name,
        "actions": Value::Object(actions),
        "summary": Value::Object(summary),
    })
}

#[derive(Debug, Deserialize)]
pub(super) struct ProviderCoverageQuery {
    provider: Option<String>,
}

/// `GET /api/agents/providers/action-coverage`
pub(super) async fn provider_action_coverage_handler(
    State(state): State<AppState>,
    Query(query): Query<ProviderCoverageQuery>,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) = require_single_tenant_cfg(&state.utility.config) {
        return resp;
    }
    if let Err(AgentAuthError::Http(code, body)) = verify_agents_caller(&headers, &state).await {
        return (code, Json(body)).into_response();
    }

    let selected: Vec<&ProviderContractSpec> = if let Some(ref p) = query.provider {
        let norm = p.trim().to_ascii_lowercase();
        match MANAGED_PROVIDERS.iter().find(|s| s.name == norm) {
            Some(spec) => vec![spec],
            None => {
                return json_err(
                    StatusCode::NOT_FOUND,
                    format!("Unknown managed provider: {p}"),
                );
            }
        }
    } else {
        MANAGED_PROVIDERS.iter().collect()
    };

    let mut providers = Map::new();
    for spec in selected {
        providers.insert(spec.name.to_string(), build_provider_action_row(spec));
    }

    (
        StatusCode::OK,
        Json(json!({
            "schema_version": 1,
            "source": "zerg.provider_contract.provider_action_coverage",
            "states": ["supported", "read_only", "unknown", "unsupported", "absent"],
            "providers": Value::Object(providers),
        })),
    )
        .into_response()
}

/// `GET /api/models/`
pub(super) async fn get_models_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    ext: Extensions,
) -> Response {
    let caller = match authenticate_user(&headers, peer_from_extensions(&ext), &state, true).await {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    let role = caller
        .user
        .get("role")
        .and_then(Value::as_str)
        .unwrap_or("USER");
    let cfg = &state.utility.config;
    if role == "ADMIN" || cfg.allowed_models_non_admin.is_empty() {
        return (StatusCode::OK, Json(&cfg.models)).into_response();
    }
    let filtered: Vec<&ModelApiEntry> = cfg
        .models
        .iter()
        .filter(|m| cfg.allowed_models_non_admin.iter().any(|a| a == &m.id))
        .collect();
    (StatusCode::OK, Json(filtered)).into_response()
}

#[derive(Debug, Deserialize)]
pub(super) struct SpeedQuery {
    window: Option<String>,
}

/// `GET /api/speed`
pub(super) async fn read_speed_handler(
    State(state): State<AppState>,
    Query(query): Query<SpeedQuery>,
    headers: HeaderMap,
    ext: Extensions,
) -> Response {
    if let Err(resp) = require_single_tenant_cfg(&state.utility.config) {
        return resp;
    }
    let caller = match authenticate_user(&headers, peer_from_extensions(&ext), &state, true).await {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    let window = query.window.as_deref().unwrap_or("1h");
    let window_seconds: i64 = match window {
        "1h" => 3_600,
        "24h" => 86_400,
        "7d" => 604_800,
        _ => {
            return json_err(
                StatusCode::UNPROCESSABLE_ENTITY,
                "window must be one of 1h, 24h, 7d",
            );
        }
    };

    let now = Utc::now();
    let writer_stats = state.catalog.call("writer.stats.v2", json!({})).await.ok();
    let speed_snap = state.projectors.speed_snapshot();

    // Machine ship hop (worst machine 1h rolling latency from heartbeats)
    let mut machine_ship = json!({
        "hop": "machine_ship",
        "title": "Machine ship",
        "source": "engine heartbeat, 1 h rolling, worst machine",
        "n": Value::Null,
        "p50_ms": Value::Null,
        "p95_ms": Value::Null,
        "p99_ms": Value::Null,
        "diagnostic": false,
        "note": Value::Null,
    });
    if let Ok(hb_payload) = state
        .catalog
        .call(
            "machine.health.list.v2",
            json!({
                "owner_id": caller.owner_id,
                "device_id": Value::Null,
                "recent_after": (now - ChronoDuration::hours(1)).to_rfc3339(),
                "limit": 100,
                "include_tokenless": false,
            }),
        )
        .await
    {
        let derived: Vec<DerivedMachineHealth> = hb_payload
            .get("heartbeats")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .map(|r| derive_machine_health(r, 3600, now))
            .collect();
        let p50s: Vec<i64> = derived
            .iter()
            .filter_map(|d| d.ship_latency_p50_ms_1h)
            .collect();
        let p95s: Vec<i64> = derived
            .iter()
            .filter_map(|d| d.ship_latency_p95_ms_1h)
            .collect();
        if let Some(&worst_p95) = p95s.iter().max() {
            let count = p95s.len();
            machine_ship["p50_ms"] = p50s
                .iter()
                .max()
                .map(|&v| json!(v as f64))
                .unwrap_or(Value::Null);
            machine_ship["p95_ms"] = json!(worst_p95 as f64);
            machine_ship["note"] = json!(format!(
                "worst of {count} machine{}, last hour",
                if count == 1 { "" } else { "s" }
            ));
        }
    }

    let (canary, web_vitals, arrival_paint, server_paint, wake_to_rows, commit_to_paint) = {
        let guard = state
            .utility
            .telemetry
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let canary = guard.canary_selfcheck(900, Instant::now());
        let vitals: Vec<Value> = ["LCP", "INP", "TTFB", "CLS"]
            .iter()
            .map(|&name| {
                let vals: Vec<f64> = guard
                    .web_vitals
                    .get(name)
                    .map(|q| q.iter().copied().collect())
                    .unwrap_or_default();
                let decimals = if name == "CLS" { 4 } else { 1 };
                json!({
                    "name": name,
                    "unit": if name == "CLS" { "score" } else { "ms" },
                    "n": vals.len(),
                    "p50": if vals.len() >= 2 { percentile_raw(&vals, 50.0, decimals) } else { None },
                    "p75": if vals.len() >= 5 { percentile_raw(&vals, 75.0, decimals) } else { None },
                    "p95": if vals.len() >= 20 { percentile_raw(&vals, 95.0, decimals) } else { None },
                })
            })
            .collect();
        let arr: Vec<f64> = guard
            .timeline_paint
            .iter()
            .filter(|r| r.hop == "arrival")
            .map(|r| r.latency_s)
            .collect();
        let srv: Vec<f64> = guard
            .timeline_paint
            .iter()
            .filter(|r| r.hop == "server")
            .map(|r| r.latency_s)
            .collect();
        let w2r: Vec<f64> = guard
            .transcript_latency
            .iter()
            .map(|r| r.wake_to_rows_ms / 1000.0)
            .collect();
        let c2p: Vec<f64> = guard
            .transcript_latency
            .iter()
            .map(|r| r.commit_to_paint_ms / 1000.0)
            .collect();
        (canary, vitals, arr, srv, w2r, c2p)
    };

    let make_hop = |hop: &str, title: &str, source: &str, vals: &[f64], note: Option<&str>| {
        json!({
            "hop": hop,
            "title": title,
            "source": source,
            "n": vals.len(),
            "p50_ms": if vals.len() >= 2 { Some(percentile_ms(vals, 50.0)) } else { None },
            "p95_ms": if vals.len() >= 20 { Some(percentile_ms(vals, 95.0)) } else { None },
            "p99_ms": if vals.len() >= 100 { Some(percentile_ms(vals, 99.0)) } else { None },
            "diagnostic": false,
            "note": note,
        })
    };

    let writer_obj = writer_stats
        .as_ref()
        .and_then(|v| v.get("writer"))
        .and_then(Value::as_object);
    let catalog_writer = json!({
        "available": writer_obj.is_some(),
        "depth": writer_obj.and_then(|w| w.get("depth")).cloned().unwrap_or(Value::Null),
        "max_depth": writer_obj.and_then(|w| w.get("max_depth")).cloned().unwrap_or(Value::Null),
        "peak_depth": writer_obj.and_then(|w| w.get("peak_depth")).cloned().unwrap_or(Value::Null),
        "active_label": writer_obj.and_then(|w| w.get("active_label")).cloned().unwrap_or(Value::Null),
        "active_age_ms": writer_obj.and_then(|w| w.get("active_age_ms")).cloned().unwrap_or(Value::Null),
        "rejected_busy": writer_obj.and_then(|w| w.get("rejected_busy")).cloned().unwrap_or(Value::Null),
        "expired_before_execution": writer_obj.and_then(|w| w.get("expired_before_execution")).cloned().unwrap_or(Value::Null),
        "accepting": writer_obj.and_then(|w| w.get("accepting")).cloned().unwrap_or(Value::Null),
        "queue_wait": speed_snap.pointer("/catalog_writer/queue_wait").cloned().unwrap_or_else(|| json!({"n": 0, "p50_ms": Value::Null, "p95_ms": Value::Null, "p99_ms": Value::Null})),
        "exec": speed_snap.pointer("/catalog_writer/exec").cloned().unwrap_or_else(|| json!({"n": 0, "p50_ms": Value::Null, "p95_ms": Value::Null, "p99_ms": Value::Null})),
        "labels": speed_snap.pointer("/catalog_writer/labels").cloned().unwrap_or_else(|| json!([])),
    });

    let required_hops_alive = canary
        .get("hops")
        .and_then(Value::as_object)
        .map(|hops| {
            hops.values()
                .filter(|h| h.get("required").and_then(Value::as_bool) == Some(true))
                .all(|h| h.get("alive").and_then(Value::as_bool) == Some(true))
        })
        .unwrap_or(false);

    let ledger = speed_snap.get("ledger").cloned().unwrap_or_else(|| {
        json!({
            "available": speed_snap.get("available").and_then(Value::as_bool).unwrap_or(false),
            "start_id": Value::Null,
            "oldest_minute": Value::Null,
            "newest_minute": Value::Null,
            "minutes": 0,
            "window_minutes": 0,
        })
    });

    let read_path = speed_snap.get("read_path").cloned().unwrap_or_else(|| {
        json!([
            make_hop(
                "server_paint",
                "Server write to paint",
                "timeline_paint_seconds{hop=server}",
                &server_paint,
                Some("network and browser, clock skew corrected"),
            ),
            make_hop(
                "arrival_paint",
                "Arrival to paint",
                "timeline_paint_seconds{hop=arrival}",
                &arrival_paint,
                Some("browser clock only"),
            ),
        ])
    });

    let transcript_path = speed_snap
        .get("transcript_path")
        .cloned()
        .unwrap_or_else(|| {
            if wake_to_rows.is_empty() && commit_to_paint.is_empty() {
                json!([])
            } else {
                json!([
                    make_hop(
                        "wake_to_rows",
                        "Wake to rows",
                        "transcript_latency_seconds{hop=wake_to_rows}",
                        &wake_to_rows,
                        Some("browser clock"),
                    ),
                    make_hop(
                        "commit_to_paint",
                        "Commit to paint",
                        "transcript_latency_seconds{hop=commit_to_paint}",
                        &commit_to_paint,
                        Some("browser clock"),
                    ),
                ])
            }
        });

    (
        StatusCode::OK,
        Json(json!({
            "window": window,
            "window_seconds": window_seconds,
            "generated_at_ms": now.timestamp_millis(),
            "ledger": ledger,
            "slos": speed_snap.get("slos").cloned().unwrap_or_else(|| json!([])),
            "write_path": speed_snap.get("write_path").cloned().unwrap_or_else(|| json!([machine_ship])),
            "read_path": read_path,
            "transcript_path": transcript_path,
            "route_groups": speed_snap.get("route_groups").cloned().unwrap_or_else(|| json!([])),
            "catalog_rpcs": speed_snap.get("catalog_rpcs").cloned().unwrap_or_else(|| json!({
                "n": 0,
                "total_s": 0.0,
                "seconds_per_min": 0.0,
                "methods": [],
            })),
            "event_loop": speed_snap.get("event_loop").cloned().unwrap_or_else(|| json!({
                "n": 0,
                "p50_ms": Value::Null,
                "p95_ms": Value::Null,
                "p99_ms": Value::Null,
                "stalls": 0,
                "stall_ms": 112,
            })),
            "exemplars": speed_snap.get("exemplars").cloned().unwrap_or_else(|| json!([])),
            "web_vitals": web_vitals,
            "catalog_writer": catalog_writer,
            "canary": {
                "ok": canary.get("ok").and_then(Value::as_bool).unwrap_or(false),
                "required_hops_alive": required_hops_alive,
                "sse_p95_ms": canary.pointer("/metrics/sse_p95_ms").cloned().unwrap_or(Value::Null),
                "sse_sample_count": canary.pointer("/metrics/sse_sample_count").and_then(Value::as_u64).unwrap_or(0),
            },
        })),
    )
        .into_response()
}

/// `GET /api/system/capabilities`
pub(super) async fn system_capabilities_handler(State(state): State<AppState>) -> Response {
    let embed = state.host.embedder.status_snapshot();
    let embeddings_available =
        embed.ready || embed.configured || state.utility.config.embeddings_configured;
    (
        StatusCode::OK,
        Json(json!({
            "llm_available": state.utility.config.llm_available,
            "embeddings_available": embeddings_available,
            "auth_disabled": state.auth.auth_disabled,
        })),
    )
        .into_response()
}

/// `GET /api/system/info`
pub(super) async fn system_info_handler(State(state): State<AppState>) -> Response {
    let cfg = &state.utility.config;
    (
        StatusCode::OK,
        Json(json!({
            "app_mode": cfg.app_mode,
            "auth_disabled": state.auth.auth_disabled,
            "google_client_id": cfg.google_client_id,
            "app_public_url": cfg.app_public_url,
            "public_site_url": cfg.public_site_url,
            "public_api_url": cfg.public_api_url,
            "demo_mode": cfg.demo_mode,
        })),
    )
        .into_response()
}

/// `POST /api/system/reset-sessions`
pub(super) async fn system_reset_sessions_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    ext: Extensions,
) -> Response {
    if let Err(resp) = require_admin_caller(&headers, peer_from_extensions(&ext), &state).await {
        return resp;
    }
    if state
        .utility
        .config
        .environment
        .eq_ignore_ascii_case("production")
    {
        return (
            StatusCode::OK,
            Json(json!({"error": "Reset disabled in production"})),
        )
            .into_response();
    }
    json_err(
        StatusCode::SERVICE_UNAVAILABLE,
        "Archive reset is unavailable while storage is isolated",
    )
}

/// `POST /api/system/seed-demo-sessions`
pub(super) async fn system_seed_demo_sessions_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    ext: Extensions,
) -> Response {
    if let Err(resp) = require_admin_caller(&headers, peer_from_extensions(&ext), &state).await {
        return resp;
    }
    if state
        .utility
        .config
        .environment
        .eq_ignore_ascii_case("production")
        && !state.utility.config.demo_mode
    {
        return (
            StatusCode::OK,
            Json(json!({"error": "Demo seeding disabled in production"})),
        )
            .into_response();
    }
    json_err(
        StatusCode::SERVICE_UNAVAILABLE,
        "Demo seeding is unavailable while storage is isolated",
    )
}
