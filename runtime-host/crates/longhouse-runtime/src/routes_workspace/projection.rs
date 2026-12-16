//! Canonical session/workspace/timeline JSON projection helpers.

use std::collections::{BTreeMap, HashMap};

use axum::http::header::{HeaderName, HeaderValue};
use axum::http::StatusCode;
use axum::response::Response;
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use longhouse_catalog_core::session_views::infer_context_window;
use longhouse_core::state_contract::{SessionDelegationFacts, SessionStateFacts};
use longhouse_core::state_projector::{format_utc, parse_dt, project_catalog_session_facts};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::control_channel::ConnectedMachine;
use crate::http_util::{bool_field, i64_field, json_err, str_field};
use crate::transcript_render::{project_usage_latest, strip_noise};
use crate::AppState;

use super::machines::derive_machine_health;
use super::{normalize_iso_dt, provider_display_name, DEFAULT_HEARTBEAT_STALE_SECS};

// ---------------------------------------------------------------------------
// Canonical Session Detail Projection (SessionResponse & MachineSession)
// ---------------------------------------------------------------------------

pub(super) struct ResolvedSession {
    pub(super) effective_session_id: String,
    pub(super) commit_seq: i64,
    pub(super) observed_at: String,
    pub(super) snapshot: Value,
    pub(super) legacy_facts: Value,
    pub(super) session_state: SessionStateFacts,
    pub(super) last_activity_at: Option<String>,
    pub(super) timeline_anchor_at: Option<String>,
}

pub(super) async fn resolve_live_session(
    state: &AppState,
    requested_id: &str,
    owner_id: i64,
    allow_alias: bool,
) -> Result<ResolvedSession, Response> {
    let call_shadow = |sid: String| {
        let catalog = state.catalog.clone();
        async move {
            catalog
                .call(
                    "session.shadow_state.read.v2",
                    json!({
                        "session_id": sid,
                        "owner_id": owner_id,
                    }),
                )
                .await
        }
    };

    let mut effective_id = requested_id.to_string();
    let mut snapshot = call_shadow(effective_id.clone()).await.map_err(|err| {
        json_err(
            StatusCode::SERVICE_UNAVAILABLE,
            format!("catalogd session read failed: {err}"),
        )
    })?;

    let mut found = snapshot
        .get("found")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        && snapshot.get("legacy_facts").is_some_and(|v| !v.is_null());

    if !found && allow_alias {
        if let Ok(alias) = state
            .catalog
            .call(
                "session.alias.resolve.v2",
                json!({
                    "provider_session_id": requested_id,
                    "owner_id": owner_id,
                }),
            )
            .await
        {
            if alias.get("found").and_then(Value::as_bool).unwrap_or(false) {
                if let Some(resolved_sid) = str_field(&alias, "session_id") {
                    effective_id = resolved_sid.to_string();
                    snapshot = call_shadow(effective_id.clone()).await.map_err(|err| {
                        json_err(
                            StatusCode::SERVICE_UNAVAILABLE,
                            format!("catalogd session read failed: {err}"),
                        )
                    })?;
                    found = snapshot
                        .get("found")
                        .and_then(Value::as_bool)
                        .unwrap_or(false)
                        && snapshot.get("legacy_facts").is_some_and(|v| !v.is_null());
                }
            }
        }
    }

    if !found {
        return Err(json_err(
            StatusCode::NOT_FOUND,
            format!("Session {requested_id} not found"),
        ));
    }

    let mut legacy_facts = snapshot
        .get("legacy_facts")
        .cloned()
        .unwrap_or_else(|| json!({}));
    let connected_by_id = connected_machines_map_for_facts(state, owner_id, &legacy_facts).await;
    inject_console_control_facts(&mut legacy_facts, &connected_by_id);

    let commit_seq = i64_field(&snapshot, "commit_seq").unwrap_or(0);
    let observed_at = str_field(&snapshot, "observed_at")
        .map(String::from)
        .unwrap_or_else(|| format_utc(Utc::now()));
    let row = json!({
        "facts": &legacy_facts,
        "heads_truncated": snapshot.get("heads_truncated").cloned().unwrap_or(json!(false)),
        "heads": snapshot.get("heads").cloned().unwrap_or(json!([])),
    });
    let proj = project_catalog_session_facts(&row, commit_seq, &observed_at);

    Ok(ResolvedSession {
        effective_session_id: effective_id,
        commit_seq,
        observed_at,
        snapshot,
        legacy_facts,
        session_state: proj.session_state,
        last_activity_at: proj.last_activity_at,
        timeline_anchor_at: proj.timeline_anchor_at,
    })
}

pub(crate) async fn connected_machines_map_for_facts(
    state: &AppState,
    owner_id: i64,
    facts: &Value,
) -> HashMap<String, ConnectedMachine> {
    let mut out = HashMap::new();
    let shadow_import = facts
        .pointer("/resume/shadow_import")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let catalog_device = facts.pointer("/catalog/device_id").and_then(Value::as_str);
    let primary_thread_device = facts
        .pointer("/primary_thread/device_id")
        .and_then(Value::as_str);
    let candidate_device =
        if shadow_import || !facts.get("primary_thread").is_some_and(Value::is_object) {
            catalog_device.or(primary_thread_device)
        } else {
            primary_thread_device.or(catalog_device)
        }
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if let Some(dev) = candidate_device {
        if let Some(conn) = state.control_registry.get_machine(owner_id, dev).await {
            out.insert(conn.device_id.clone(), conn);
        }
    }
    out
}

pub(crate) fn inject_console_control_facts(
    facts: &mut Value,
    connected_by_id: &HashMap<String, ConnectedMachine>,
) {
    let Some(facts_obj) = facts.as_object_mut() else {
        return;
    };
    let Some(catalog) = facts_obj.get("catalog").cloned() else {
        return;
    };
    if !catalog.is_object() {
        return;
    }
    let primary_thread = facts_obj
        .get("primary_thread")
        .cloned()
        .unwrap_or(Value::Null);
    let resume_facts = facts_obj.get("resume").cloned().unwrap_or(Value::Null);
    let latest_console_turn = facts_obj
        .get("latest_console_turn")
        .cloned()
        .unwrap_or(Value::Null);

    let shadow_import = resume_facts
        .get("shadow_import")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let origin_kind = str_field(&catalog, "origin_kind")
        .unwrap_or("")
        .to_ascii_lowercase();
    if !shadow_import && !primary_thread.is_object() && origin_kind != "console" {
        return;
    }

    let target = if shadow_import || !primary_thread.is_object() {
        &catalog
    } else {
        &primary_thread
    };
    let device_id = str_field(target, "device_id")
        .or_else(|| str_field(&catalog, "device_id"))
        .unwrap_or("");
    let cwd = str_field(target, "cwd")
        .or_else(|| str_field(&catalog, "cwd"))
        .unwrap_or("");
    let provider = str_field(&catalog, "provider")
        .unwrap_or("")
        .to_ascii_lowercase();
    let is_console_origin = origin_kind == "console";

    let native_thread_available = if is_console_origin {
        true
    } else {
        let provider_session_id = str_field(&resume_facts, "provider_session_id");
        let source_path = str_field(&resume_facts, "source_path");
        let imported = shadow_import
            || str_field(&primary_thread, "origin_kind").is_some_and(|k| k == "shadow");
        let needs_source = !imported && matches!(provider.as_str(), "pi" | "omp");
        provider_session_id.is_some() && (!needs_source || source_path.is_some())
    };

    let channel_info = if !device_id.is_empty() {
        connected_by_id.get(device_id)
    } else {
        None
    };
    let machine_online = channel_info.is_some();
    let has_cap =
        |cap: &str| -> bool { channel_info.is_some_and(|c| c.supports.iter().any(|s| s == cap)) };
    let turn_start_cap = format!("{provider}.turn_start");
    let turn_interrupt_cap = format!("{provider}.turn_interrupt");
    let invocation_close_cap = format!("{provider}.invocation_close");

    let adapter_available = machine_online && has_cap(&turn_start_cap);
    let interrupt_adapter_available = machine_online && has_cap(&turn_interrupt_cap);
    let invocation_close_adapter_available = machine_online && has_cap(&invocation_close_cap);

    let closed = catalog.get("closed_at").is_some_and(|v| !v.is_null());
    let execution_target_available = !device_id.is_empty() && !cwd.is_empty();
    let raw_ts = str_field(&latest_console_turn, "state")
        .unwrap_or("idle")
        .to_ascii_lowercase();
    let turn_state = match raw_ts.as_str() {
        "idle" | "queued" | "starting" | "active" | "draining" => raw_ts.as_str(),
        _ => "idle",
    };

    let start_turn_blocked_by: Option<&str> = if closed {
        Some("session_closed")
    } else if !execution_target_available {
        Some("execution_target_missing")
    } else if !native_thread_available {
        Some("native_thread_missing")
    } else if !machine_online {
        Some("machine_offline")
    } else if !adapter_available {
        Some("adapter_unavailable")
    } else {
        None
    };
    let can_start_turn = start_turn_blocked_by.is_none();
    let can_interrupt_active_turn = matches!(turn_state, "starting" | "active" | "draining")
        && machine_online
        && interrupt_adapter_available;

    let mut cc = Map::new();
    cc.insert("turn_state".to_string(), json!(turn_state));
    cc.insert("machine_online".to_string(), json!(machine_online));
    cc.insert("adapter_available".to_string(), json!(adapter_available));
    cc.insert(
        "interrupt_adapter_available".to_string(),
        json!(interrupt_adapter_available),
    );
    cc.insert("can_start_turn".to_string(), json!(can_start_turn));
    cc.insert(
        "start_turn_blocked_by".to_string(),
        json!(start_turn_blocked_by),
    );
    cc.insert(
        "can_interrupt_active_turn".to_string(),
        json!(can_interrupt_active_turn),
    );
    cc.insert(
        "invocation_close_adapter_available".to_string(),
        json!(invocation_close_adapter_available),
    );
    if let Some(name) = channel_info
        .map(|c| c.machine_name.trim())
        .filter(|s| !s.is_empty())
    {
        cc.insert("machine_name".to_string(), json!(name));
    }
    facts_obj.insert("console_control".to_string(), Value::Object(cc));
}

#[derive(Debug, Clone, Default)]
pub(super) struct SessionHudProjection {
    pub(super) usage_latest: Option<Value>,
    pub(super) permission_mode: Option<String>,
    pub(super) provider_title: Option<String>,
    pub(super) worktree: Option<Value>,
    pub(super) session_crons: Vec<Value>,
    pub(super) pending_background_agent_count: i64,
}

#[derive(Debug, Clone, Default)]
pub(super) struct SearchMatchMeta {
    pub(super) match_event_id: Option<String>,
    pub(super) match_snippet: Option<String>,
    pub(super) match_role: Option<String>,
    pub(super) match_score: Option<f64>,
}

pub(super) fn f64_field(obj: &Value, key: &str) -> Option<f64> {
    obj.get(key).and_then(|v| {
        if v.is_boolean() {
            return None;
        }
        v.as_f64()
            .or_else(|| v.as_i64().map(|n| n as f64))
            .or_else(|| v.as_str().and_then(|s| s.trim().parse::<f64>().ok()))
            .filter(|n| n.is_finite())
    })
}

pub(super) fn compact_tokens_hud(n: i64) -> String {
    let k = ((n as f64) / 1000.0 + 0.5) as i64;
    if k >= 1000 {
        format!("{:.1}M", (n as f64) / 1_000_000.0)
    } else if n >= 1000 {
        format!("{k}k")
    } else {
        n.to_string()
    }
}

pub(super) fn format_usage_label_hud(
    model: Option<&str>,
    effort: Option<&str>,
    context_tokens: i64,
    context_window: Option<i64>,
    model_label: Option<&str>,
    upstream_provider: Option<&str>,
) -> String {
    let mut parts: Vec<String> = Vec::new();
    let display_model = model_label
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| model.map(str::trim).filter(|s| !s.is_empty()));
    if let Some(m) = display_model {
        parts.push(m.to_string());
    }
    if let Some(r) = upstream_provider.map(str::trim).filter(|s| !s.is_empty()) {
        parts.push(r.to_string());
    }
    if let Some(e) = effort.map(str::trim).filter(|s| !s.is_empty()) {
        parts.push(e.to_string());
    }
    let ctx_str = match context_window {
        Some(w) if w > 0 => format!(
            "{}/{} ctx",
            compact_tokens_hud(context_tokens),
            compact_tokens_hud(w)
        ),
        _ => format!("{} ctx", compact_tokens_hud(context_tokens)),
    };
    parts.push(ctx_str);
    parts.join(" · ")
}

pub(super) fn newest_provider_fact<'a>(
    facts: &'a [Value],
    kind: &str,
) -> Option<(DateTime<Utc>, i64, &'a Value)> {
    let mut best: Option<(DateTime<Utc>, i64, &'a Value)> = None;
    for f in facts {
        if f.get("kind").and_then(Value::as_str) != Some(kind) {
            continue;
        }
        if !f.get("payload").is_some_and(Value::is_object) {
            continue;
        }
        let at = f
            .get("at")
            .and_then(|v| parse_dt(v, true))
            .unwrap_or(DateTime::<Utc>::MIN_UTC);
        let pos = i64_field(f, "source_position").unwrap_or(0);
        if best.is_none_or(|(ba, bp, _)| (at, pos) > (ba, bp)) {
            best = Some((at, pos, f));
        }
    }
    best
}

pub(super) fn project_session_hud_json(
    provider_facts: &[Value],
    runtime_meta: &Value,
    provider: Option<&str>,
    delegation: &SessionDelegationFacts,
) -> SessionHudProjection {
    let usage_d = project_usage_latest(provider_facts, provider);
    let cost_fact = newest_provider_fact(provider_facts, "session.cost");
    let cost_payload = cost_fact
        .and_then(|(_, _, f)| f.get("payload"))
        .unwrap_or(&Value::Null);

    let rt_usage = runtime_meta.get("session_usage").filter(|v| v.is_object());
    let rt_usage_at = runtime_meta
        .get("session_usage_at")
        .or_else(|| runtime_meta.get("observed_at"))
        .and_then(|v| parse_dt(v, true));

    let merged_usage = if usage_d.is_some() || rt_usage.is_some() {
        let durable_at = usage_d
            .as_ref()
            .and_then(|u| u.get("at"))
            .and_then(|v| parse_dt(v, true));
        let rt_ctx = rt_usage
            .and_then(|u| u.get("context"))
            .filter(|v| v.is_object())
            .unwrap_or(&Value::Null);
        let rt_is_newer = rt_usage.is_some()
            && (durable_at.is_none()
                || rt_usage_at.is_some_and(|rt| durable_at.is_none_or(|da| rt > da)));

        let model = usage_d
            .as_ref()
            .and_then(|u| str_field(u, "model"))
            .map(String::from);
        let effort = usage_d
            .as_ref()
            .and_then(|u| str_field(u, "effort"))
            .map(String::from);
        let model_label = usage_d
            .as_ref()
            .and_then(|u| str_field(u, "model_label"))
            .or(model.as_deref())
            .map(String::from);
        let upstream_provider = usage_d
            .as_ref()
            .and_then(|u| str_field(u, "upstream_provider"))
            .map(String::from);

        let durable_ctx_tokens = usage_d
            .as_ref()
            .and_then(|u| i64_field(u, "context_tokens"))
            .unwrap_or(0);
        let durable_ctx_window = usage_d
            .as_ref()
            .and_then(|u| i64_field(u, "context_window"))
            .filter(|&w| w > 0);
        let rt_tokens = i64_field(rt_ctx, "tokens");
        let rt_window = i64_field(rt_ctx, "window").filter(|&w| w > 0);

        let (context_tokens, mut context_window, at_dt) = if rt_usage.is_some() && rt_is_newer {
            (
                rt_tokens.unwrap_or(durable_ctx_tokens),
                rt_window.or(durable_ctx_window),
                rt_usage_at.or(durable_at).unwrap_or_else(Utc::now),
            )
        } else if usage_d.is_some() {
            (
                durable_ctx_tokens,
                durable_ctx_window.or(rt_window),
                durable_at.or(rt_usage_at).unwrap_or_else(Utc::now),
            )
        } else {
            (
                rt_tokens.unwrap_or(0),
                rt_window,
                rt_usage_at.unwrap_or_else(Utc::now),
            )
        };

        let output_tokens = usage_d
            .as_ref()
            .and_then(|u| i64_field(u, "output_tokens"))
            .unwrap_or(0);
        let thinking_tokens = usage_d
            .as_ref()
            .and_then(|u| i64_field(u, "thinking_tokens"));

        let mut context_window_source: Option<&'static str> = context_window.map(|_| "native");
        if context_window.is_none() {
            if let Some(derived) =
                infer_context_window(provider, model.as_deref(), Some(context_tokens))
            {
                context_window = Some(derived);
                context_window_source = Some("derived");
            }
        }

        let compaction_threshold = i64_field(rt_ctx, "compaction_threshold")
            .or_else(|| i64_field(rt_ctx, "auto_compact_window"))
            .or_else(|| {
                usage_d
                    .as_ref()
                    .and_then(|u| i64_field(u, "compaction_threshold"))
            })
            .filter(|&n| n > 0);

        let rt_pct = f64_field(rt_ctx, "percent");
        let has_distinct_compaction_cap = compaction_threshold.is_some()
            && context_window.is_some()
            && compaction_threshold != context_window;

        let used_percent: Option<f64> = if let Some(w) = context_window.filter(|&w| w > 0) {
            if has_distinct_compaction_cap
                || (context_window_source == Some("native") && context_tokens > 0)
            {
                Some(((context_tokens as f64 / w as f64) * 1000.0).round() / 10.0)
            } else if rt_is_newer && rt_pct.is_some() {
                rt_pct
            } else if rt_pct.is_some() && rt_tokens == Some(context_tokens) {
                rt_pct
            } else {
                Some(((context_tokens as f64 / w as f64) * 1000.0).round() / 10.0)
            }
        } else if rt_is_newer {
            rt_pct
        } else {
            None
        };

        let cost_usd = rt_usage
            .and_then(|u| f64_field(u, "cost_usd"))
            .or_else(|| f64_field(cost_payload, "cost_usd"))
            .or_else(|| f64_field(cost_payload, "total_cost_usd"));

        let mut cumulative_duration_ms = i64_field(cost_payload, "cumulative_duration_ms")
            .or_else(|| i64_field(cost_payload, "total_duration_ms"))
            .or_else(|| rt_usage.and_then(|u| i64_field(u, "cumulative_duration_ms")))
            .filter(|&n| n >= 0);
        if cumulative_duration_ms.is_none() {
            if let (Some(started_ms), Some(rt_at)) = (
                rt_usage.and_then(|u| i64_field(u, "started_at")),
                rt_usage_at,
            ) {
                let elapsed = rt_at.timestamp_millis() - started_ms;
                if elapsed >= 0 {
                    cumulative_duration_ms = Some(elapsed);
                }
            }
        }

        let rate_limits = rt_usage
            .and_then(|u| u.get("rate_limits"))
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|entry| {
                        let mut obj = entry.as_object()?.clone();
                        if obj.contains_key("percent_used") {
                            if let Some(p) = f64_field(entry, "percent_used") {
                                obj.insert("percent_used".to_string(), json!(p));
                            } else {
                                obj.remove("percent_used");
                            }
                        }
                        Some(Value::Object(obj))
                    })
                    .collect::<Vec<Value>>()
            });

        let label = format_usage_label_hud(
            model.as_deref(),
            effort.as_deref(),
            context_tokens,
            context_window,
            model_label.as_deref(),
            upstream_provider.as_deref(),
        );

        Some(json!({
            "model": model,
            "model_label": model_label,
            "upstream_provider": upstream_provider,
            "effort": effort,
            "context_tokens": context_tokens,
            "context_window": context_window,
            "context_window_source": context_window_source,
            "compaction_threshold": compaction_threshold,
            "output_tokens": output_tokens,
            "thinking_tokens": thinking_tokens,
            "used_percent": used_percent,
            "cost_usd": cost_usd,
            "cumulative_duration_ms": cumulative_duration_ms,
            "rate_limits": rate_limits,
            "at": format_utc(at_dt),
            "label": label,
        }))
    } else {
        None
    };

    // permission_mode
    let rt_mode = str_field(runtime_meta, "permission_mode").map(String::from);
    let rt_mode_at = runtime_meta
        .get("permission_mode_at")
        .or_else(|| runtime_meta.get("observed_at"))
        .and_then(|v| parse_dt(v, true));
    let fact_mode_row = newest_provider_fact(provider_facts, "session.permission_mode");
    let fact_mode = fact_mode_row
        .and_then(|(_, _, f)| f.get("payload"))
        .and_then(|p| str_field(p, "permission_mode"))
        .map(String::from);
    let permission_mode = match (&rt_mode, &fact_mode_row) {
        (Some(rm), None) => Some(rm.clone()),
        (Some(rm), Some((fat, _, _))) if rt_mode_at.is_some_and(|rat| rat >= *fat) => {
            Some(rm.clone())
        }
        _ => fact_mode.or(rt_mode),
    };

    // provider_title
    let mut title_rows: Vec<(i64, String)> = provider_facts
        .iter()
        .filter(|f| f.get("kind").and_then(Value::as_str) == Some("session.title"))
        .filter_map(|f| {
            let title = f.get("payload").and_then(|p| str_field(p, "title"))?;
            let pos = i64_field(f, "source_position").unwrap_or(0);
            Some((pos, title.to_string()))
        })
        .collect();
    title_rows.sort_by_key(|(pos, _)| *pos);
    let provider_title = title_rows.last().map(|(_, t)| t.clone());

    // worktree
    let worktree =
        newest_provider_fact(provider_facts, "session.worktree").and_then(|(_, _, f)| {
            let p = f.get("payload")?;
            if p.get("active").and_then(Value::as_bool) == Some(false) {
                return None;
            }
            let mut wt = Map::new();
            for (canonical, aliases) in [
                ("name", &["name", "worktree_name"][..]),
                ("branch", &["branch", "worktree_branch"][..]),
                ("path", &["path", "worktree_path"][..]),
                ("original_cwd", &["original_cwd"][..]),
                ("original_branch", &["original_branch"][..]),
            ] {
                for &alias in aliases {
                    if let Some(val) = str_field(p, alias) {
                        wt.insert(canonical.to_string(), json!(val));
                        break;
                    }
                }
            }
            if wt.is_empty() {
                None
            } else {
                Some(Value::Object(wt))
            }
        });

    // session_crons
    let session_crons = if let Some(arr) = runtime_meta
        .get("session_crons")
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
    {
        arr.iter().filter(|v| v.is_object()).cloned().collect()
    } else {
        let mut scheduled: Vec<(DateTime<Utc>, i64, &Value)> = provider_facts
            .iter()
            .filter(|f| f.get("kind").and_then(Value::as_str) == Some("delegation.scheduled"))
            .filter(|f| f.get("payload").is_some_and(Value::is_object))
            .map(|f| {
                let at = f
                    .get("at")
                    .and_then(|v| parse_dt(v, true))
                    .unwrap_or(DateTime::<Utc>::MIN_UTC);
                let pos = i64_field(f, "source_position").unwrap_or(0);
                (at, pos, f)
            })
            .collect();
        scheduled.sort_by_key(|(at, pos, _)| (*at, *pos));
        let mut crons_by_id: BTreeMap<String, Value> = BTreeMap::new();
        for (_, _, f) in scheduled {
            let p = f.get("payload").unwrap_or(&Value::Null);
            let Some(cron_id) = str_field(p, "id").or_else(|| str_field(p, "task_id")) else {
                continue;
            };
            let action = str_field(p, "action")
                .unwrap_or("create")
                .to_ascii_lowercase();
            if matches!(action.as_str(), "delete" | "cancel" | "remove") {
                crons_by_id.remove(cron_id);
                continue;
            }
            let schedule = str_field(p, "schedule")
                .or_else(|| str_field(p, "cron"))
                .map(String::from)
                .or_else(|| {
                    crons_by_id
                        .get(cron_id)
                        .and_then(|prev| str_field(prev, "schedule").map(String::from))
                })
                .unwrap_or_else(|| "scheduled".to_string());
            let recurring = p
                .get("recurring")
                .and_then(Value::as_bool)
                .unwrap_or_else(|| {
                    str_field(p, "cron_kind").is_some_and(|k| k.eq_ignore_ascii_case("recurring"))
                });
            let mut entry = Map::new();
            entry.insert("id".to_string(), json!(cron_id));
            entry.insert("schedule".to_string(), json!(schedule));
            entry.insert("recurring".to_string(), json!(recurring));
            if let Some(prompt) = str_field(p, "prompt") {
                entry.insert("prompt".to_string(), json!(prompt));
            }
            crons_by_id.insert(cron_id.to_string(), Value::Object(entry));
        }
        crons_by_id.into_values().collect()
    };

    // pending_background_agent_count
    let pending_background_agent_count = if delegation.state == "pending" {
        if let Some(items) = &delegation.items {
            items
                .iter()
                .filter(|item| matches!(item.kind.as_str(), "subagent" | "teammate"))
                .count() as i64
        } else {
            let sub = delegation.kinds.get("subagent").copied().unwrap_or(0);
            let team = delegation.kinds.get("teammate").copied().unwrap_or(0);
            (sub + team) as i64
        }
    } else if delegation.state == "unknown" {
        let waiting = newest_provider_fact(provider_facts, "delegation.waiting");
        let latest_dur = newest_provider_fact(provider_facts, "turn.duration");
        waiting
            .and_then(|(wat, _, wf)| {
                let payload = wf.get("payload")?;
                let count = i64_field(payload, "count")
                    .or_else(|| i64_field(payload, "pending_background_agents"))?;
                let current = latest_dur.is_none_or(|(dat, _, _)| wat >= dat);
                if current {
                    Some(count.max(0))
                } else {
                    None
                }
            })
            .unwrap_or(0)
    } else {
        0
    };

    SessionHudProjection {
        usage_latest: merged_usage,
        permission_mode,
        provider_title,
        worktree,
        session_crons,
        pending_background_agent_count,
    }
}

pub(super) fn build_session_capabilities_json(catalog: &Value, state: &SessionStateFacts) -> Value {
    let provider = str_field(catalog, "provider").unwrap_or("claude");
    let provider_label = provider_display_name(provider);
    let host_label = str_field(catalog, "device_name")
        .or_else(|| str_field(catalog, "device_id"))
        .map(String::from);
    let host_state = state.host.state.as_str();
    let lifecycle = state.disposition.state.as_str();
    let mode = state.mode.as_str();
    let launch_state = state.launch.as_ref().map(|l| l.state.as_str());
    let launch_failed = matches!(launch_state, Some("launch_failed" | "launch_orphaned"));
    let runtime_offline = matches!(host_state, "offline" | "stale" | "lost");
    let lifecycle_closed = lifecycle == "closed";
    let control = state.control.as_ref();

    let can_send = control.is_some_and(|c| c.actions.send_input.state == "available");
    let can_start = control.is_some_and(|c| c.actions.start_turn.state == "available");
    let can_reattach = control.is_some_and(|c| c.actions.reattach.state == "available");
    let is_executing = matches!(
        state.activity.state.as_str(),
        "thinking" | "executing" | "waiting_input"
    );

    let live_control_available =
        !launch_failed && !runtime_offline && !lifecycle_closed && (can_send || can_start);
    let reply_available = live_control_available && can_send;
    let can_follow_up = live_control_available && (can_send || can_start);
    let can_steer = live_control_available && can_send && is_executing;

    let input_mode = if mode == "console" {
        "console"
    } else if mode == "helm" && live_control_available {
        "steer"
    } else {
        "read_only"
    };

    let composer_enabled =
        !launch_failed && !runtime_offline && !lifecycle_closed && (can_send || can_start);
    let send_disabled_reason: Option<&str> = if launch_failed {
        Some("read_only")
    } else if composer_enabled {
        None
    } else if lifecycle_closed {
        Some("session_closed")
    } else if runtime_offline {
        Some("machine_offline")
    } else {
        Some("read_only")
    };

    let (display_label, display_detail, display_tone) = if launch_failed {
        let msg = state
            .launch
            .as_ref()
            .and_then(|l| l.error_message.as_deref())
            .unwrap_or("The session did not start.");
        ("Launch failed", msg.to_string(), "accent")
    } else if mode == "console" && composer_enabled {
        (
            "Console",
            host_label
                .as_deref()
                .map(|h| format!("Managed by Longhouse on {h}."))
                .unwrap_or_else(|| "Managed by Longhouse.".to_string()),
            "live",
        )
    } else if mode == "helm" && live_control_available {
        (
            "Helm",
            host_label
                .as_deref()
                .map(|h| format!("Live terminal control on {h}."))
                .unwrap_or_else(|| "Live terminal control.".to_string()),
            "live",
        )
    } else {
        (
            "Shadow",
            format!("Read-only {provider_label} transcript."),
            "neutral",
        )
    };

    let composer_placeholder = if composer_enabled {
        if is_executing {
            format!("Steer {provider_label}...")
        } else {
            format!("Message {provider_label}...")
        }
    } else if lifecycle_closed {
        "Session ended".to_string()
    } else if runtime_offline {
        "Machine offline".to_string()
    } else {
        "Read-only session".to_string()
    };

    let machine_online: Value = match host_state {
        "online" => json!(true),
        "offline" | "stale" | "lost" => json!(false),
        _ => Value::Null,
    };

    json!({
        "live_control_available": live_control_available,
        "host_reattach_available": can_reattach && !lifecycle_closed,
        "reply_to_live_session_available": reply_available,
        "can_follow_up": can_follow_up,
        "can_steer_active_turn": can_steer,
        "display_label": display_label,
        "display_detail": display_detail,
        "display_tone": display_tone,
        "input_mode": input_mode,
        "default_input_intent": if is_executing { "steer" } else { "follow_up" },
        "composer_enabled": composer_enabled,
        "composer_placeholder": composer_placeholder,
        "target_machine_name": if matches!(mode, "helm" | "console") || composer_enabled { host_label } else { None },
        "composer_disabled_reason": if composer_enabled { Value::Null } else { json!(display_detail) },
        "send_disabled_reason": send_disabled_reason,
        "machine_online": machine_online,
        "attachments_supported": mode == "console" && matches!(provider, "claude" | "codex"),
    })
}

pub(crate) fn timeline_card(state: &SessionStateFacts) -> Value {
    let primary = state.presentation.primary.as_ref();
    let tone = primary.map_or("inactive", |p| p.tone.as_str());
    let owned = state
        .control
        .as_ref()
        .is_some_and(|c| c.ownership == "owned");
    json!({
        "ownership": {"label": if owned { "Managed" } else { "Unmanaged" }, "tone": "neutral"},
        "status": {
            "label": primary.map_or("Activity unknown", |p| p.label.as_str()),
            "tone": tone,
            "seen_at": primary.and_then(|p| p.observed_at.as_deref()),
            "seen_at_prefix": if primary.is_some_and(|p| p.key == "closed") { "Closed" } else { "Updated" },
        },
        "border_tone": tone,
    })
}

pub(crate) fn build_runtime_display_json(
    state: &SessionStateFacts,
    pause_request: Option<&Value>,
    now: DateTime<Utc>,
) -> Value {
    let primary = state.presentation.primary.as_ref();
    let primary_key = primary.map(|p| p.key.as_str()).unwrap_or("");
    let presence_state: Option<&'static str> = match primary_key {
        "thinking" => Some("thinking"),
        "executing" => Some("running"),
        "idle" => Some("idle"),
        "blocked" => Some("blocked"),
        "stalled" => Some("stalled"),
        "needs_answer" | "needs_approval" => Some("needs_user"),
        _ => None,
    };
    let tone = match primary_key {
        "thinking" => "thinking",
        "executing" => "running",
        "idle" => "idle",
        "blocked" | "needs_answer" | "needs_approval" => "blocked",
        "stalled" => "stalled",
        "closed" | "ended" => "closed",
        "starting" => "active",
        _ => "inactive",
    };

    let closed = state.disposition.state == "closed";
    let activity_current = state
        .activity
        .valid_until
        .as_deref()
        .and_then(|raw| parse_dt(&Value::String(raw.to_string()), true))
        .is_none_or(|vu| vu > now);
    let has_activity = state.activity.state != "unknown" && activity_current;
    let is_steerable = matches!(state.activity.state.as_str(), "thinking" | "executing");

    let host_state = match state.host.state.as_str() {
        "online" | "stale" | "offline" | "unknown" => state.host.state.as_str(),
        _ => "unknown",
    };
    let terminal_reason = if closed {
        state.disposition.close_reason.as_deref().filter(|r| {
            matches!(
                *r,
                "session_ended"
                    | "user_closed"
                    | "bridge_stop"
                    | "provider_exit"
                    | "process_gone"
                    | "owner_gone"
                    | "host_expired"
                    | "provider_signal"
                    | "unknown"
            )
        })
    } else {
        None
    };

    let control_path = if state
        .control
        .as_ref()
        .is_some_and(|c| c.ownership == "owned")
    {
        "managed"
    } else {
        "unmanaged"
    };
    let needs_attention = state
        .pending_interaction
        .as_ref()
        .is_some_and(|p| p.resolved_at.is_none() && p.can_respond);
    let headline = primary.map(|p| p.label.as_str()).unwrap_or("Inactive");
    let detail: Option<String> = pause_request
        .filter(|v| v.is_object())
        .and_then(|pr| {
            str_field(pr, "summary")
                .or_else(|| str_field(pr, "title"))
                .map(String::from)
        })
        .or_else(|| {
            if primary_key == "idle" {
                Some("Waiting for next prompt".to_string())
            } else {
                None
            }
        });
    let compact_tool_label = state
        .activity
        .tool
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let truth_tier = if has_activity && state.mode == "helm" {
        "managed-local"
    } else if has_activity {
        "fresh"
    } else {
        "none"
    };

    json!({
        "truth_tier": truth_tier,
        "signal_tier": if has_activity { "phase_signal" } else { "none" },
        "state": presence_state,
        "tone": tone,
        "headline": headline,
        "detail": detail,
        "phase_label": headline,
        "compact_tool_label": compact_tool_label,
        "is_live": is_steerable && activity_current,
        "is_executing": is_steerable && activity_current,
        "needs_attention": needs_attention,
        "is_idle": closed || state.activity.state == "quiescent",
        "is_stalled": state.activity.state == "stalled",
        "is_managed_local_truth": state.mode == "helm",
        "has_signal": primary.is_some(),
        "control_path": control_path,
        "activity_recency": if has_activity { "live" } else { "none" },
        "lifecycle": if closed { "closed" } else { "open" },
        "host_state": host_state,
        "terminal_reason": terminal_reason,
        "pause_request": pause_request.filter(|v| v.is_object()).cloned().unwrap_or(Value::Null),
    })
}

pub(super) fn thread_provider_config_str(primary_thread: &Value, key: &str) -> Option<String> {
    let raw = primary_thread
        .get("provider_config_json")
        .and_then(Value::as_str)?;
    let parsed: Value = serde_json::from_str(raw).ok()?;
    str_field(&parsed, key).map(String::from)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn build_session_response_json(
    resolved: &ResolvedSession,
    extra_storage: Option<&Value>,
    sync_warning: Option<Value>,
    last_turn: Option<Value>,
    recap: Option<Value>,
    goal: Option<Value>,
    hud: &SessionHudProjection,
    input_receipts: Vec<Value>,
    search_match: Option<&SearchMatchMeta>,
) -> Value {
    let catalog = resolved.legacy_facts.get("catalog").unwrap_or(&Value::Null);
    let card = resolved.legacy_facts.get("card").unwrap_or(&Value::Null);
    let runtime_row = resolved
        .legacy_facts
        .get("runtime")
        .or_else(|| resolved.legacy_facts.get("runtime_state"))
        .unwrap_or(&Value::Null);
    let primary_thread = resolved
        .legacy_facts
        .get("primary_thread")
        .unwrap_or(&Value::Null);
    let latest_run = resolved
        .legacy_facts
        .get("latest_run")
        .unwrap_or(&Value::Null);
    let config = resolved
        .legacy_facts
        .get("console_config")
        .or_else(|| extra_storage.and_then(|s| s.pointer("/session/console_config")))
        .unwrap_or(&Value::Null);

    let sid = &resolved.effective_session_id;
    let provider = str_field(catalog, "provider").unwrap_or("unknown");
    let provider_session_id = str_field(catalog, "provider_session_id")
        .or_else(|| str_field(primary_thread, "provider_session_id"));
    let project = str_field(catalog, "project").or_else(|| str_field(card, "project"));
    let device_id = str_field(catalog, "device_id").or_else(|| str_field(card, "device_id"));
    let environment = str_field(catalog, "environment").or_else(|| str_field(card, "environment"));
    let cwd = str_field(catalog, "cwd").or_else(|| str_field(card, "cwd"));
    let git_repo = str_field(catalog, "git_repo");
    let git_branch = str_field(catalog, "git_branch");
    let started_at = normalize_iso_dt(catalog.get("started_at").or_else(|| card.get("started_at")))
        .unwrap_or_else(|| resolved.observed_at.clone());
    let ended_at = normalize_iso_dt(catalog.get("ended_at"));

    let user_messages = i64_field(card, "user_messages")
        .or_else(|| i64_field(catalog, "user_messages"))
        .unwrap_or(0);
    let assistant_messages = i64_field(card, "assistant_messages")
        .or_else(|| i64_field(catalog, "assistant_messages"))
        .unwrap_or(0);
    let tool_calls = i64_field(card, "tool_calls")
        .or_else(|| i64_field(catalog, "tool_calls"))
        .unwrap_or(0);

    let summary = str_field(card, "summary").or_else(|| str_field(catalog, "summary"));
    let summary_title =
        str_field(card, "summary_title").or_else(|| str_field(catalog, "summary_title"));
    let anchor_title = str_field(catalog, "anchor_title");
    let first_user_message = str_field(card, "first_user_message_preview")
        .or_else(|| str_field(catalog, "first_user_message_preview"))
        .or_else(|| str_field(card, "first_user_message"))
        .or_else(|| str_field(catalog, "first_user_message"))
        .or_else(|| str_field(&resolved.legacy_facts, "console_prompt_preview"));

    let (timeline_title, title_source, title_state) = if let Some(t) = anchor_title {
        (t.to_string(), "ai", "ready")
    } else if let Some(t) = summary_title {
        (t.to_string(), "ai", "ready")
    } else if let Some(msg) = first_user_message {
        let cleaned = strip_noise(msg);
        let first_line = cleaned.lines().next().unwrap_or("").trim();
        let trimmed = if first_line.chars().count() > 100 {
            let cut: String = first_line.chars().take(97).collect();
            format!("{}...", cut.trim_end())
        } else {
            first_line.to_string()
        };
        if !trimmed.is_empty() {
            (trimmed, "prompt", "pending")
        } else {
            (
                project
                    .map(|p| format!("{p} session"))
                    .unwrap_or_else(|| "Untitled session".to_string()),
                "project",
                "awaiting_input",
            )
        }
    } else {
        (
            project
                .map(|p| format!("{p} session"))
                .unwrap_or_else(|| "Untitled session".to_string()),
            "project",
            "awaiting_input",
        )
    };

    let summary_status = if summary.is_some() {
        "ready"
    } else if user_messages + assistant_messages > 0 {
        "pending"
    } else {
        "unavailable"
    };

    let state = &resolved.session_state;
    let observed_now =
        parse_dt(&Value::String(resolved.observed_at.clone()), true).unwrap_or_else(Utc::now);
    let pause_request = resolved
        .legacy_facts
        .get("pending_interaction")
        .filter(|v| v.is_object());
    let capabilities = build_session_capabilities_json(catalog, state);
    let runtime_display = build_runtime_display_json(state, pause_request, observed_now);
    let display_state = runtime_display.get("state").cloned().unwrap_or(Value::Null);
    let status_val = if state.disposition.state == "closed" {
        json!("closed")
    } else {
        display_state.clone()
    };
    let confidence_val = if runtime_display
        .get("is_live")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        json!("live")
    } else if runtime_display
        .get("has_signal")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        json!("stale")
    } else {
        Value::Null
    };

    let control_obj = state.control.as_ref().map(|c| {
        json!({
            "managed_transport": str_field(catalog, "managed_transport").or(c.control_plane.as_deref()),
            "execution_home": str_field(catalog, "execution_home"),
            "device_id": device_id,
            "control_plane": c.control_plane,
            "connection_id": c.connection_id,
            "connection": c.connection,
            "ownership": c.ownership,
            "lease_generation": c.lease_generation,
            "terminal_attached": c.terminal_attached,
            "run_id": state.run.as_ref().and_then(|r| r.id.as_deref()).or_else(|| str_field(latest_run, "run_id")),
        })
    });

    let selected_model = thread_provider_config_str(primary_thread, "model")
        .or_else(|| str_field(config, "model").map(String::from))
        .or_else(|| str_field(catalog, "selected_model").map(String::from));
    let selected_effort = thread_provider_config_str(primary_thread, "effort")
        .or_else(|| str_field(config, "effort").map(String::from))
        .or_else(|| str_field(catalog, "selected_effort").map(String::from));
    let permission_mode = hud
        .permission_mode
        .as_deref()
        .or_else(|| str_field(catalog, "permission_mode"))
        .or_else(|| str_field(runtime_row, "permission_mode"));

    let thread_root = str_field(catalog, "thread_root_session_id").unwrap_or(sid);
    let continued_from = str_field(catalog, "continued_from_session_id");
    let continuation_kind = str_field(catalog, "continuation_kind");
    let origin_label = str_field(catalog, "origin_label").or(environment);
    let home_label = str_field(catalog, "home_label").or_else(|| {
        str_field(catalog, "device_name")
            .or(device_id)
            .or(Some("Local"))
    });
    let user_hidden = bool_field(catalog, "user_hidden_from_timeline");
    let hidden_from_default = bool_field(catalog, "hidden_from_default_timeline") || user_hidden;

    let mut out = Map::new();
    out.insert("id".to_string(), json!(sid));
    out.insert(
        "origin_kind".to_string(),
        json!(str_field(catalog, "origin_kind")),
    );
    out.insert("provider".to_string(), json!(provider));
    out.insert(
        "provider_session_id".to_string(),
        json!(provider_session_id),
    );
    out.insert("project".to_string(), json!(project));
    out.insert("device_id".to_string(), json!(device_id));
    out.insert("environment".to_string(), json!(environment));
    out.insert("cwd".to_string(), json!(cwd));
    out.insert("git_repo".to_string(), json!(git_repo));
    out.insert("git_branch".to_string(), json!(git_branch));
    out.insert("started_at".to_string(), json!(started_at));
    out.insert("ended_at".to_string(), json!(ended_at));
    out.insert("user_messages".to_string(), json!(user_messages));
    out.insert("assistant_messages".to_string(), json!(assistant_messages));
    out.insert("tool_calls".to_string(), json!(tool_calls));
    out.insert(
        "last_activity_at".to_string(),
        json!(resolved.last_activity_at),
    );
    out.insert(
        "timeline_anchor_at".to_string(),
        json!(resolved.timeline_anchor_at),
    );
    out.insert(
        "runtime_phase".to_string(),
        if state.activity.state == "unknown" {
            Value::Null
        } else {
            json!(state.activity.state)
        },
    );
    out.insert(
        "phase_started_at".to_string(),
        json!(state.activity.observed_at),
    );
    out.insert(
        "last_progress_at".to_string(),
        json!(state.activity.observed_at),
    );
    out.insert("runtime_source".to_string(), json!(state.activity.source));
    out.insert(
        "terminal_state".to_string(),
        if state.disposition.state == "closed" {
            json!(state.disposition.close_reason)
        } else {
            Value::Null
        },
    );
    out.insert("runtime_version".to_string(), json!(state.commit_seq));
    out.insert("status".to_string(), status_val);
    out.insert("presence_state".to_string(), display_state);
    out.insert("presence_tool".to_string(), json!(state.activity.tool));
    out.insert(
        "presence_updated_at".to_string(),
        json!(state.activity.observed_at),
    );
    out.insert(
        "last_live_at".to_string(),
        json!(state.activity.observed_at),
    );
    out.insert(
        "display_phase".to_string(),
        runtime_display
            .get("phase_label")
            .cloned()
            .unwrap_or(Value::Null),
    );
    out.insert("active_tool".to_string(), json!(state.activity.tool));
    out.insert("confidence".to_string(), confidence_val);
    out.insert("summary".to_string(), json!(summary));
    out.insert("summary_title".to_string(), json!(summary_title));
    out.insert("anchor_title".to_string(), json!(anchor_title));
    out.insert("timeline_title".to_string(), json!(timeline_title));
    out.insert("title_state".to_string(), json!(title_state));
    out.insert("title_source".to_string(), json!(title_source));
    out.insert(
        "hidden_from_default_timeline".to_string(),
        json!(hidden_from_default),
    );
    out.insert("user_hidden_from_timeline".to_string(), json!(user_hidden));
    out.insert(
        "launch_actor".to_string(),
        json!(str_field(catalog, "launch_actor")),
    );
    out.insert(
        "launch_surface".to_string(),
        json!(str_field(catalog, "launch_surface")),
    );
    out.insert("summary_status".to_string(), json!(summary_status));
    out.insert("first_user_message".to_string(), json!(first_user_message));
    out.insert(
        "match_event_id".to_string(),
        json!(search_match.and_then(|m| m.match_event_id.as_deref())),
    );
    out.insert(
        "match_snippet".to_string(),
        json!(search_match.and_then(|m| m.match_snippet.as_deref())),
    );
    out.insert(
        "match_role".to_string(),
        json!(search_match.and_then(|m| m.match_role.as_deref())),
    );
    out.insert(
        "match_score".to_string(),
        json!(search_match.and_then(|m| m.match_score)),
    );
    out.insert("thread_root_session_id".to_string(), json!(thread_root));
    out.insert("thread_head_session_id".to_string(), json!(sid));
    out.insert("thread_continuation_count".to_string(), json!(1));
    out.insert(
        "continued_from_session_id".to_string(),
        json!(continued_from),
    );
    out.insert("continuation_kind".to_string(), json!(continuation_kind));
    out.insert("origin_label".to_string(), json!(origin_label));
    out.insert("provider_sign_in_notice".to_string(), Value::Null);
    out.insert("home_label".to_string(), json!(home_label));
    out.insert("branched_from_event_id".to_string(), Value::Null);
    out.insert("is_writable_head".to_string(), json!(true));
    out.insert(
        "is_sidechain".to_string(),
        json!(bool_field(catalog, "is_sidechain")),
    );
    out.insert("control".to_string(), json!(control_obj));
    out.insert("capabilities".to_string(), capabilities);
    out.insert("session_state".to_string(), json!(state));
    out.insert("timeline_card".to_string(), timeline_card(state));
    out.insert("runtime_display".to_string(), runtime_display);
    let transcript_preview = crate::live_preview::transcript_preview_from_facts(
        &resolved.legacy_facts,
        None,
        chrono::Utc::now(),
    )
    .unwrap_or(Value::Null);
    out.insert("transcript_preview".to_string(), transcript_preview);
    out.insert("input_receipts".to_string(), json!(input_receipts));
    out.insert("last_turn".to_string(), json!(last_turn));
    out.insert("recap".to_string(), json!(recap));
    out.insert("goal".to_string(), json!(goal));
    out.insert("sync_warning".to_string(), json!(sync_warning));
    out.insert("checklist".to_string(), Value::Null);
    out.insert("selected_model".to_string(), json!(selected_model));
    out.insert("selected_effort".to_string(), json!(selected_effort));
    out.insert("usage_latest".to_string(), json!(hud.usage_latest));
    out.insert("permission_mode".to_string(), json!(permission_mode));
    out.insert("provider_title".to_string(), json!(hud.provider_title));
    out.insert("worktree".to_string(), json!(hud.worktree));
    out.insert("session_crons".to_string(), json!(hud.session_crons));
    out.insert(
        "pending_background_agent_count".to_string(),
        json!(hud.pending_background_agent_count),
    );
    Value::Object(out)
}

pub(super) fn build_machine_session_response(session_resp: &Value) -> Value {
    json!({
        "id": session_resp.get("id").cloned().unwrap_or(Value::Null),
        "provider": session_resp.get("provider").cloned().unwrap_or(Value::Null),
        "provider_session_id": session_resp.get("provider_session_id").cloned().unwrap_or(Value::Null),
        "project": session_resp.get("project").cloned().unwrap_or(Value::Null),
        "device_id": session_resp.get("device_id").cloned().unwrap_or(Value::Null),
        "environment": session_resp.get("environment").cloned().unwrap_or(Value::Null),
        "cwd": session_resp.get("cwd").cloned().unwrap_or(Value::Null),
        "git_repo": session_resp.get("git_repo").cloned().unwrap_or(Value::Null),
        "git_branch": session_resp.get("git_branch").cloned().unwrap_or(Value::Null),
        "started_at": session_resp.get("started_at").cloned().unwrap_or(Value::Null),
        "ended_at": session_resp.get("ended_at").cloned().unwrap_or(Value::Null),
        "last_activity_at": session_resp.get("last_activity_at").cloned().unwrap_or(Value::Null),
        "timeline_anchor_at": session_resp.get("timeline_anchor_at").cloned().unwrap_or(Value::Null),
        "user_messages": session_resp.get("user_messages").cloned().unwrap_or(json!(0)),
        "assistant_messages": session_resp.get("assistant_messages").cloned().unwrap_or(json!(0)),
        "tool_calls": session_resp.get("tool_calls").cloned().unwrap_or(json!(0)),
        "summary": session_resp.get("summary").cloned().unwrap_or(Value::Null),
        "summary_title": session_resp.get("summary_title").cloned().unwrap_or(Value::Null),
        "anchor_title": session_resp.get("anchor_title").cloned().unwrap_or(Value::Null),
        "timeline_title": session_resp.get("timeline_title").cloned().unwrap_or(Value::Null),
        "first_user_message": session_resp.get("first_user_message").cloned().unwrap_or(Value::Null),
        "thread_root_session_id": session_resp.get("thread_root_session_id").cloned().unwrap_or(Value::Null),
        "thread_head_session_id": session_resp.get("thread_head_session_id").cloned().unwrap_or(Value::Null),
        "thread_continuation_count": session_resp.get("thread_continuation_count").cloned().unwrap_or(json!(1)),
        "continued_from_session_id": session_resp.get("continued_from_session_id").cloned().unwrap_or(Value::Null),
        "continuation_kind": session_resp.get("continuation_kind").cloned().unwrap_or(Value::Null),
        "origin_label": session_resp.get("origin_label").cloned().unwrap_or(Value::Null),
        "is_sidechain": session_resp.get("is_sidechain").cloned().unwrap_or(json!(false)),
        "status": session_resp.get("status").cloned().unwrap_or(Value::Null),
        "presence_state": session_resp.get("presence_state").cloned().unwrap_or(Value::Null),
        "session_state": session_resp.get("session_state").cloned().unwrap_or(Value::Null),
    })
}

pub(super) fn attach_session_headers(resp: &mut Response, resolved: &ResolvedSession) {
    if let Ok(hv) = HeaderValue::from_str(&resolved.commit_seq.to_string()) {
        resp.headers_mut()
            .insert(HeaderName::from_static("x-catalog-commit-seq"), hv);
    }
    resp.headers_mut().insert(
        HeaderName::from_static("x-session-state-serve"),
        HeaderValue::from_static("canonical_session_detail"),
    );
    if let Some(psid) = resolved
        .legacy_facts
        .pointer("/catalog/provider_session_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        if let Ok(hv) = HeaderValue::from_str(psid) {
            resp.headers_mut()
                .insert(HeaderName::from_static("x-provider-session-id"), hv);
        }
    }
}

pub(super) fn build_workspace_revision(
    resolved: &ResolvedSession,
    latest_event_id: Option<&str>,
    thread_session_count: usize,
) -> Value {
    let runtime_version = resolved
        .legacy_facts
        .pointer("/runtime_state/runtime_version")
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    let latest_session_updated_at = resolved
        .legacy_facts
        .pointer("/catalog/updated_at")
        .and_then(|v| parse_dt(v, true))
        .map(format_utc)
        .or_else(|| resolved.last_activity_at.clone());
    let latest_runtime_signal_at = resolved.session_state.activity.observed_at.clone();

    let mut hasher = Sha256::new();
    hasher.update(resolved.effective_session_id.as_bytes());
    hasher.update(b"|");
    hasher.update(latest_event_id.unwrap_or("").as_bytes());
    hasher.update(b"|");
    hasher.update(resolved.commit_seq.to_string().as_bytes());
    hasher.update(b"|");
    hasher.update(runtime_version.to_string().as_bytes());
    let fp = hex_encode(&hasher.finalize())[..16].to_string();

    json!({
        "latest_event_id": latest_event_id.map(Value::from).unwrap_or(json!(0)),
        "latest_session_updated_at": latest_session_updated_at,
        "latest_runtime_signal_at": latest_runtime_signal_at,
        "runtime_version_sum": runtime_version,
        "pause_request_count": 0,
        "pause_request_fingerprint": Value::Null,
        "managed_control_count": if resolved.session_state.control.is_some() { 1 } else { 0 },
        "managed_control_fingerprint": Value::Null,
        "live_preview_updated_at": Value::Null,
        "thread_session_count": thread_session_count,
        "fingerprint": fp,
    })
}

pub(super) fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        s.push(HEX[(b >> 4) as usize] as char);
        s.push(HEX[(b & 0x0f) as usize] as char);
    }
    s
}

pub(super) async fn load_session_hud_extras(
    state: &AppState,
    resolved: &ResolvedSession,
    owner_id: i64,
    include_sync_warning: bool,
) -> (Option<Value>, Vec<Value>, Vec<Value>, Option<Value>) {
    let storage = state
        .catalog
        .call(
            "storage.session.read.v2",
            json!({
                "session_id": resolved.effective_session_id,
                "scope": "page",
            }),
        )
        .await
        .ok();

    let mut provider_facts = storage
        .as_ref()
        .and_then(|s| s.get("provider_facts"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if provider_facts.is_empty() {
        if let Some(legacy_pf) = resolved
            .legacy_facts
            .get("provider_facts")
            .and_then(Value::as_array)
        {
            provider_facts = legacy_pf.clone();
        }
    }
    let media_refs = storage
        .as_ref()
        .and_then(|s| s.get("media_refs"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let mut sync_warning = None;
    if include_sync_warning {
        if let Some(device_id) = resolved
            .legacy_facts
            .pointer("/catalog/device_id")
            .and_then(Value::as_str)
        {
            if let Ok(hb) = state
                .catalog
                .call(
                    "machine.health.list.v2",
                    json!({
                        "owner_id": owner_id,
                        "device_id": device_id,
                        "recent_after": Value::Null,
                        "limit": 1,
                        "include_tokenless": false,
                    }),
                )
                .await
            {
                if let Some(row) = hb
                    .get("heartbeats")
                    .and_then(Value::as_array)
                    .and_then(|a| a.first())
                {
                    let summary =
                        derive_machine_health(row, DEFAULT_HEARTBEAT_STALE_SECS, Utc::now());
                    if matches!(summary.status.as_str(), "broken" | "degraded") {
                        sync_warning = Some(json!({
                            "status": summary.status,
                            "reason": summary.status_reason,
                            "summary": summary.status_summary,
                            "device_id": summary.device_id,
                        }));
                    }
                }
            }
        }
    }

    (storage, provider_facts, media_refs, sync_warning)
}

/// The session's messages as every reader sees them: the same rows and the
/// same projection as `GET /api/sessions/{id}/inputs`, so the phone, the web
/// and any other client read one receipt shape. An unavailable catalog reads
/// as no receipts, as the rest of the session's extras do.
pub(super) async fn load_session_input_receipts(
    state: &AppState,
    resolved: &ResolvedSession,
    owner_id: i64,
) -> Vec<Value> {
    crate::routes_session_chat::list_recent_input_summaries(
        state,
        &resolved.effective_session_id,
        owner_id,
    )
    .await
    .unwrap_or_default()
}

pub(super) async fn load_machine_sleeps(
    state: &AppState,
    resolved: &ResolvedSession,
    owner_id: i64,
) -> Vec<(DateTime<Utc>, DateTime<Utc>)> {
    let Some(device_id) = resolved
        .legacy_facts
        .pointer("/catalog/device_id")
        .and_then(Value::as_str)
    else {
        return Vec::new();
    };
    let since = resolved
        .legacy_facts
        .pointer("/catalog/started_at")
        .and_then(|v| parse_dt(v, true))
        .map(format_utc)
        .unwrap_or_else(|| format_utc(Utc::now() - ChronoDuration::days(7)));
    state
        .catalog
        .call(
            "machine.sleeps.read.v2",
            json!({
                "owner_id": owner_id,
                "device_id": device_id,
                "since": since,
                "limit": 200,
            }),
        )
        .await
        .ok()
        .and_then(|v| v.get("sleeps").and_then(Value::as_array).cloned())
        .unwrap_or_default()
        .into_iter()
        .filter_map(|s| {
            let start = s
                .get("slept_at")
                .or_else(|| s.get("started_at"))
                .and_then(|v| parse_dt(v, true))?;
            let end = s
                .get("woke_at")
                .or_else(|| s.get("ended_at"))
                .and_then(|v| parse_dt(v, true))?;
            Some((start, end))
        })
        .collect()
}
