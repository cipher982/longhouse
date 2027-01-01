//! Canonical session/workspace/timeline JSON projection helpers.

use std::collections::{BTreeMap, HashMap};

use axum::http::header::{HeaderName, HeaderValue};
use axum::http::StatusCode;
use axum::response::Response;
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use longhouse_catalog_core::session_views::infer_context_window;
use longhouse_core::machine_link::{self, MachineLink};
use longhouse_core::state_contract::{SessionDelegationFacts, SessionStateFacts};
use longhouse_core::state_projector::{
    format_utc, parse_dt, project_catalog_session_facts, FactHeadDiagnostic,
};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::control_channel::ConnectedMachine;
use crate::http_util::{bool_field, i64_field, json_err, str_field};
use crate::routes_session_chat::{attachments_supported, provider_supports_steer};
use crate::transcript_render::project_usage_latest;
use crate::AppState;
use longhouse_catalog_core::title::resolve_timeline_title;

use super::machines::derive_machine_health;
use super::normalize_iso_dt;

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
    pub(super) fact_sources: Vec<FactHeadDiagnostic>,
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
        fact_sources: proj.fact_sources,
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
    let link = facts_obj
        .get("machine_link")
        .and_then(Value::as_object)
        .cloned();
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
        // A drop is not an absence: nothing may move off this machine until the
        // grace has run out.
        Some(
            match MachineLink::from_fact(link.as_ref(), Utc::now()).state {
                machine_link::RECONNECTING => "machine_reconnecting",
                _ => "machine_offline",
            },
        )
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
pub(crate) struct SessionHudProjection {
    pub(crate) usage_latest: Option<Value>,
    pub(crate) permission_mode: Option<String>,
    pub(crate) provider_title: Option<String>,
    pub(crate) worktree: Option<Value>,
    pub(crate) session_crons: Vec<Value>,
    pub(crate) pending_background_agent_count: i64,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct SearchMatchMeta {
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

pub(crate) fn project_session_hud_json(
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

const MACHINE_OFFLINE_SENTENCE: &str =
    "The machine running this session is offline. Sending resumes when it reconnects.";
const MACHINE_RECONNECTING_SENTENCE: &str =
    "Longhouse just lost its connection to this machine. The agent may still be working.";

fn control_unavailable_sentence(state: &SessionStateFacts) -> String {
    let actions = state.control.as_ref().map(|c| &c.actions);
    let start_reason = actions.and_then(|a| a.start_turn.reason.as_deref());
    let resume_available = actions.is_some_and(|a| a.resume.state == "available");
    let reattach_available = actions.is_some_and(|a| a.reattach.state == "available");
    let connection = state
        .control
        .as_ref()
        .map(|c| c.connection.as_str())
        .unwrap_or("unknown");
    if state.disposition.state == "closed" {
        return "This session is closed.".to_string();
    }
    let run_ended =
        state.mode == "helm" && state.run.as_ref().is_some_and(|r| r.lifecycle == "ended");
    let host = state.host.state.as_str();
    if run_ended && !matches!(host, machine_link::OFFLINE | machine_link::RECONNECTING) {
        if resume_available {
            return "This session's run has ended. Resume it to keep going.".to_string();
        }
        return "This session's run has ended.".to_string();
    }
    if matches!(state.mode.as_str(), "console" | "shadow") {
        return match start_reason {
            Some("native_thread_ambiguous") => {
                "Several sessions point to this conversation. Longhouse can’t tell which one to continue.".to_string()
            }
            Some("execution_owner_conflict") => {
                "Longhouse can’t confirm exclusive access to this conversation. Close the original terminal session before sending.".to_string()
            }
            Some("native_thread_missing") if state.mode == "shadow" => {
                "Longhouse needs the original conversation ID and any required session file to continue this import.".to_string()
            }
            Some("machine_offline") => MACHINE_OFFLINE_SENTENCE.to_string(),
            Some("machine_reconnecting") => MACHINE_RECONNECTING_SENTENCE.to_string(),
            Some("adapter_unavailable") => {
                "This session's machine isn't accepting new turns.".to_string()
            }
            Some("execution_target_missing") => {
                "Longhouse has no machine and folder recorded to run this in.".to_string()
            }
            Some("native_thread_missing") => {
                "Longhouse has no native conversation ID recorded to resume this session.".to_string()
            }
            _ => "Longhouse cannot start a new turn on this session right now.".to_string(),
        };
    }
    match host {
        machine_link::OFFLINE => return MACHINE_OFFLINE_SENTENCE.to_string(),
        machine_link::RECONNECTING => return MACHINE_RECONNECTING_SENTENCE.to_string(),
        _ => {}
    }
    if reattach_available {
        return "Longhouse isn't attached to this session. Reattach to steer it from here."
            .to_string();
    }
    if connection == "degraded" {
        return "Longhouse's control link to this session stopped answering.".to_string();
    }
    if connection == "disconnected" {
        return "Longhouse's control path to this session is closed.".to_string();
    }
    "Longhouse can't confirm the control link to this session right now.".to_string()
}

fn attach_images_capability(provider: &str, input_mode: &str, composer_enabled: bool) -> bool {
    if !composer_enabled {
        return false;
    }
    let mode = match input_mode {
        "console" => "console",
        "live" => "helm",
        _ => return false,
    };
    attachments_supported(provider, mode)
}

fn continuation_escalates_approval(
    permission_mode: Option<&str>,
    permission_mode_source: Option<&str>,
    state: &SessionStateFacts,
    console_send: bool,
    send_available: bool,
) -> bool {
    if !(send_available && console_send && matches!(state.mode.as_str(), "helm" | "shadow")) {
        return false;
    }
    let mode = permission_mode.unwrap_or("").trim().to_ascii_lowercase();
    let source = permission_mode_source.unwrap_or("").trim();
    !(mode == "bypass" && !source.is_empty())
}

pub(crate) fn build_session_capabilities_json(
    legacy_facts: &Value,
    state: &SessionStateFacts,
) -> Value {
    let catalog = legacy_facts.get("catalog").unwrap_or(&Value::Null);
    let console_control = legacy_facts
        .get("console_control")
        .filter(|v| v.is_object());
    let provider = str_field(catalog, "provider").unwrap_or("claude");
    let host_label = console_control
        .and_then(|v| str_field(v, "machine_name"))
        .or_else(|| str_field(catalog, "device_name"))
        .or_else(|| str_field(catalog, "device_id"))
        .map(String::from);
    let host_state = state.host.state.as_str();
    let lifecycle = state.disposition.state.as_str();
    let mode = state.mode.as_str();
    let closed = lifecycle == "closed";
    let launch_state = state.launch.as_ref().map(|l| l.state.as_str());
    let launch_blocked = matches!(
        launch_state,
        Some("pending" | "dispatched" | "failed" | "abandoned")
    );
    let launch_failed = matches!(launch_state, Some("failed" | "abandoned"));
    let access = state.presentation.access.as_ref();
    let access_key = access.map(|a| a.key.as_str());
    let primary = state.presentation.primary.as_ref();
    let actions = state.control.as_ref().map(|c| &c.actions);
    let owned = state
        .control
        .as_ref()
        .is_some_and(|c| c.ownership == "owned");
    let connection = state
        .control
        .as_ref()
        .map(|c| c.connection.as_str())
        .unwrap_or("unknown");

    let live_send_available = actions.is_some_and(|a| a.send_input.state == "available");
    let start_turn_available = actions.is_some_and(|a| a.start_turn.state == "available");
    let can_reattach = actions.is_some_and(|a| a.reattach.state == "available") && !closed;
    let is_executing = matches!(state.activity.state.as_str(), "thinking" | "executing");
    let console = mode == "console";
    let console_send = console || (!live_send_available && start_turn_available);
    let mut send_available = if console {
        start_turn_available
    } else {
        live_send_available || start_turn_available
    };
    if launch_blocked || closed {
        send_available = false;
    }
    let control_offline = owned
        && !closed
        && !launch_blocked
        && (connection != "connected" || (console && !start_turn_available));
    let start_turn_reason = actions.and_then(|a| a.start_turn.reason.as_deref());
    let send_input_reason = actions.and_then(|a| a.send_input.reason.as_deref());
    let shadow_import = mode == "shadow"
        && matches!(
            start_turn_reason,
            Some(
                "machine_offline"
                    | "machine_reconnecting"
                    | "execution_target_missing"
                    | "adapter_unavailable"
                    | "native_thread_missing"
                    | "execution_owner_conflict"
                    | "native_thread_ambiguous"
            )
        );

    let mut start_turn_blocked_by: Option<&str> = None;
    if (console || (mode == "helm" && state.run.as_ref().is_some_and(|r| r.lifecycle == "ended")))
        && !start_turn_available
    {
        start_turn_blocked_by = Some(match start_turn_reason {
            Some(
                candidate @ ("session_closed"
                | "machine_offline"
                | "machine_reconnecting"
                | "adapter_unavailable"
                | "execution_target_missing"
                | "native_thread_missing"),
            ) => candidate,
            _ => "adapter_unavailable",
        });
    }
    if console && closed {
        start_turn_blocked_by = Some("session_closed");
    }

    let disabled_reason: Option<&str> = if send_available {
        None
    } else if closed {
        Some("session_closed")
    } else if control_offline {
        Some("control_offline")
    } else if owned {
        Some("input_not_supported")
    } else {
        Some("read_only")
    };
    let composer_disabled_reason: Option<String> = if send_available {
        None
    } else if closed {
        Some("This session is closed.".to_string())
    } else if launch_failed {
        Some("Launch failed.".to_string())
    } else if launch_blocked {
        Some("The session is starting.".to_string())
    } else if control_offline || shadow_import {
        Some(control_unavailable_sentence(state))
    } else if owned {
        Some("This control path cannot accept typed input.".to_string())
    } else {
        Some("This imported session is searchable, but Longhouse cannot steer it.".to_string())
    };

    let resolved_input_mode = if closed || launch_blocked {
        "read_only"
    } else if console_send && send_available {
        "console"
    } else if send_available {
        "live"
    } else if control_offline {
        "offline"
    } else {
        "read_only"
    };

    let mut display_label = access
        .map(|a| a.label.clone())
        .unwrap_or_else(|| "Read only".to_string());
    let mut display_tone = access
        .map(|a| a.tone.clone())
        .unwrap_or_else(|| "neutral".to_string());
    if launch_blocked {
        if let Some(primary) = primary {
            display_label = primary.label.clone();
            display_tone = primary.tone.clone();
        }
    } else if access.is_none() {
        if let Some(primary) = primary {
            if matches!(primary.key.as_str(), "starting" | "launch_failed" | "ended") {
                display_label = primary.label.clone();
            }
        }
    }
    if console_send && send_available {
        display_label = "Send".to_string();
        display_tone = "success".to_string();
    }

    let host_runtime_offline = host_state != machine_link::ONLINE;
    let mut display_detail = if launch_failed {
        state
            .launch
            .as_ref()
            .and_then(|l| l.error_message.clone())
            .unwrap_or_else(|| "The session did not start.".to_string())
    } else if closed {
        "This session has ended.".to_string()
    } else if !console_send && send_available && !host_runtime_offline {
        "Longhouse can send prompts into this live session.".to_string()
    } else if can_reattach || (send_available && host_runtime_offline) {
        "Reattach on the host to resume control.".to_string()
    } else {
        "This imported session is searchable, but Longhouse cannot steer it.".to_string()
    };
    if console_send && send_available {
        display_detail = "Messages start or queue a turn on the selected machine.".to_string();
    }

    let can_steer = send_available && is_executing && provider_supports_steer(provider);
    let composer_placeholder = if send_available {
        if console_send {
            if console {
                "Message".to_string()
            } else {
                "Continue in Console".to_string()
            }
        } else if can_steer {
            "Steer this turn".to_string()
        } else if is_executing {
            "Follow up after this turn".to_string()
        } else {
            "Message".to_string()
        }
    } else {
        "Type a message...".to_string()
    };
    let machine_online: Option<bool> = console_control
        .and_then(|v| v.get("machine_online"))
        .and_then(Value::as_bool)
        .or_else(|| match host_state {
            "online" => Some(true),
            machine_link::OFFLINE | machine_link::RECONNECTING => Some(false),
            _ => None,
        });
    let target_machine_name = if owned || send_available {
        host_label
    } else {
        None
    };
    let target_machine_online = if owned || send_available {
        machine_online.map(Value::Bool).unwrap_or(Value::Null)
    } else {
        Value::Null
    };
    let permission_mode = str_field(catalog, "permission_mode");
    let permission_mode_source = str_field(catalog, "permission_mode_source");
    let escalates = continuation_escalates_approval(
        permission_mode,
        permission_mode_source,
        state,
        console_send,
        send_available,
    );
    let control_label = if console_send {
        "console"
    } else {
        match access_key {
            Some("live_control") => "live",
            Some("reattach") => "reattach",
            Some("observe_only") => "search-only",
            _ => "imported",
        }
    };
    let staleness_reason: Option<&str> = if launch_blocked {
        Some("launch_pending")
    } else if send_available {
        None
    } else if console {
        start_turn_reason
    } else {
        send_input_reason
    };
    let turn_state = console_control
        .and_then(|v| str_field(v, "turn_state"))
        .or_else(|| {
            legacy_facts
                .pointer("/latest_console_turn/state")
                .and_then(Value::as_str)
        })
        .filter(|s| matches!(*s, "idle" | "queued" | "starting" | "active" | "draining"))
        .unwrap_or("idle");
    let can_start_turn = start_turn_available && !launch_blocked && !closed;
    let can_interrupt = actions.is_some_and(|a| a.interrupt.state == "available") && !closed;
    let can_terminate = actions.is_some_and(|a| a.terminate.state == "available") && !closed;
    let can_resume =
        (actions.is_some_and(|a| a.resume.state == "available") || can_reattach) && !closed;
    let can_tail_output = state.transcript.live_observation;
    let attach_images = attach_images_capability(provider, resolved_input_mode, send_available);

    json!({
        "live_control_available": !console_send && send_available,
        "host_reattach_available": can_reattach,
        "reply_to_live_session_available": send_available,
        "can_follow_up": send_available,
        "can_steer_active_turn": can_steer,
        "display_label": display_label,
        "display_detail": display_detail,
        "display_tone": display_tone,
        "input_mode": resolved_input_mode,
        "default_input_intent": if send_available { "auto" } else { "none" },
        "composer_enabled": send_available,
        "composer_placeholder": composer_placeholder,
        "target_machine_name": target_machine_name,
        "target_machine_online": target_machine_online,
        "continuation_escalates_approval": escalates,
        "composer_disabled_reason": composer_disabled_reason,
        "send_disabled_reason": disabled_reason,
        "control_label": control_label,
        "observe_only": access_key == Some("observe_only"),
        "search_only": access_key == Some("search_only"),
        "staleness_reason": staleness_reason,
        "can_send_input": send_available,
        "can_interrupt": can_interrupt,
        "can_terminate": can_terminate,
        "can_tail_output": can_tail_output,
        "can_resume": can_resume,
        "turn_state": turn_state,
        "can_start_turn": can_start_turn,
        "start_turn_blocked_by": start_turn_blocked_by,
        "can_interrupt_active_turn": can_interrupt,
        "attach_images": attach_images,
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

// Only expose SessionPauseRequestProjectionResponse fields. Even the
// catalog's bounded projection contains an internal request_key.
fn project_pause_request_display(interaction: &Value) -> Value {
    let projection = interaction
        .get("projection")
        .filter(|v| v.is_object())
        .unwrap_or(interaction);
    let mut out = json!({"can_respond": interaction["can_respond"] == true});
    for key in [
        "id",
        "session_id",
        "runtime_key",
        "kind",
        "provider",
        "status",
        "occurred_at",
        "last_seen_at",
        "resolved_at",
        "expires_at",
    ] {
        out[key] = interaction.get(key).unwrap_or(&projection[key]).clone();
    }
    for key in ["title", "summary", "tool_name", "questions"] {
        if let Some(value) = projection.get(key) {
            out[key] = value.clone();
        }
    }
    out
}

pub(crate) fn build_runtime_display_json(
    state: &SessionStateFacts,
    interaction: Option<&Value>,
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
        "online" | "reconnecting" | "offline" | "unknown" => state.host.state.as_str(),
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
    let pause_request = state
        .pending_interaction
        .as_ref()
        .and(interaction)
        .map(project_pause_request_display);
    let detail: Option<String> = pause_request
        .as_ref()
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
        "pause_request": pause_request,
    })
}

struct SessionView<'a> {
    sid: &'a str,
    facts: &'a Value,
    state: &'a SessionStateFacts,
    observed_at: &'a str,
    last_activity_at: Option<&'a str>,
    timeline_anchor_at: Option<&'a str>,
    runtime_version: Option<i64>,
    hud: &'a SessionHudProjection,
}

#[derive(Default)]
struct SessionDetails<'a> {
    sync_warning: Option<Value>,
    last_turn: Option<Value>,
    recap: Option<Value>,
    goal: Option<Value>,
    input_receipts: Vec<Value>,
    search_match: Option<&'a SearchMatchMeta>,
    transcript_preview: Option<Value>,
}

#[allow(clippy::too_many_arguments)]
pub(super) fn build_session_response_json(
    resolved: &ResolvedSession,
    sync_warning: Option<Value>,
    last_turn: Option<Value>,
    recap: Option<Value>,
    goal: Option<Value>,
    hud: &SessionHudProjection,
    input_receipts: Vec<Value>,
    search_match: Option<&SearchMatchMeta>,
) -> Value {
    let facts = &resolved.legacy_facts;
    let view = SessionView {
        sid: &resolved.effective_session_id,
        facts,
        state: &resolved.session_state,
        observed_at: &resolved.observed_at,
        last_activity_at: resolved.last_activity_at.as_deref(),
        timeline_anchor_at: resolved.timeline_anchor_at.as_deref(),
        runtime_version: Some(resolved.session_state.commit_seq),
        hud,
    };
    let details = SessionDetails {
        sync_warning,
        last_turn,
        recap,
        goal,
        input_receipts,
        search_match,
        transcript_preview: crate::live_preview::transcript_preview_from_facts(
            facts,
            None,
            Utc::now(),
        ),
    };
    build_session_json(view, details)
}

pub(crate) fn build_session_delta_json(
    sid: &str,
    facts: &Value,
    proj: &longhouse_core::state_projector::ProjectedCatalogSession,
    observed_at: &str,
) -> Value {
    let hud = project_session_hud_json(
        facts["provider_facts"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default(),
        &facts["runtime_meta"],
        str_field(&facts["catalog"], "provider"),
        &proj.session_state.delegation,
    );
    let view = SessionView {
        sid,
        facts,
        state: &proj.session_state,
        observed_at,
        last_activity_at: proj.last_activity_at.as_deref(),
        timeline_anchor_at: proj.timeline_anchor_at.as_deref(),
        // Signing the global catalog revision would wake this viewer on unrelated writes.
        runtime_version: i64_field(runtime_row(facts), "runtime_version"),
        hud: &hud,
    };
    // Live previews travel separately from state changes.
    build_session_json(view, SessionDetails::default())
}

fn runtime_row(facts: &Value) -> &Value {
    facts
        .get("runtime")
        .or_else(|| facts.get("runtime_state"))
        .unwrap_or(&Value::Null)
}

fn build_session_json(view: SessionView<'_>, details: SessionDetails<'_>) -> Value {
    let SessionView {
        sid,
        facts,
        state,
        observed_at,
        last_activity_at,
        timeline_anchor_at,
        runtime_version,
        hud,
    } = view;
    let catalog = &facts["catalog"];
    let card = &facts["card"];
    let search_match = details.search_match;
    let latest_run = &facts["latest_run"];
    let provider = str_field(catalog, "provider").unwrap_or("unknown");
    let provider_session_id = crate::http_util::provider_session_id(facts);
    let project = str_field(catalog, "project").or_else(|| str_field(card, "project"));
    let device_id = str_field(catalog, "device_id").or_else(|| str_field(card, "device_id"));
    let environment = str_field(catalog, "environment").or_else(|| str_field(card, "environment"));
    let cwd = str_field(catalog, "cwd").or_else(|| str_field(card, "cwd"));
    let git_repo = str_field(catalog, "git_repo");
    let git_branch = str_field(catalog, "git_branch");
    let started_at = normalize_iso_dt(catalog.get("started_at"))
        .or_else(|| normalize_iso_dt(card.get("started_at")))
        .unwrap_or_else(|| observed_at.to_string());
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
        .or_else(|| str_field(facts, "console_prompt_preview"));

    let (timeline_title, title_source, title_state) =
        resolve_timeline_title(anchor_title, summary_title, first_user_message, project);

    let summary_status = if summary.is_some() {
        "ready"
    } else if user_messages + assistant_messages > 0 {
        "pending"
    } else {
        "unavailable"
    };

    let observed_now =
        parse_dt(&Value::String(observed_at.to_string()), true).unwrap_or_else(Utc::now);
    let capabilities = build_session_capabilities_json(facts, state);
    let runtime_display =
        build_runtime_display_json(state, facts.get("pending_interaction"), observed_now);
    let closed = state.disposition.state == "closed";
    let display_state = &runtime_display["state"];
    let status = if closed {
        json!("closed")
    } else {
        display_state.clone()
    };
    let confidence = if runtime_display["is_live"] == true {
        Some("live")
    } else if runtime_display["has_signal"] == true {
        Some("stale")
    } else {
        None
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

    let selected_model = str_field(&facts["next_turn"], "model");
    let selected_effort = str_field(&facts["next_turn"], "effort");
    // A provider-reported mode supersedes the launch record on both routes.
    let permission_mode = hud
        .permission_mode
        .as_deref()
        .or_else(|| str_field(catalog, "permission_mode"))
        .or_else(|| str_field(runtime_row(facts), "permission_mode"));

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

    let head = str_field(catalog, "thread_head_session_id").unwrap_or(sid);
    let activity = &state.activity;
    let mut out = json!({
        "id": sid,
        "origin_kind": str_field(catalog, "origin_kind"),
        "provider": provider,
        "provider_session_id": provider_session_id,
        "project": project,
        "device_id": device_id,
        "environment": environment,
        "cwd": cwd,
        "git_repo": git_repo,
        "git_branch": git_branch,
        "started_at": started_at,
        "ended_at": ended_at,
        "user_messages": user_messages,
        "assistant_messages": assistant_messages,
        "tool_calls": tool_calls,
        "last_activity_at": last_activity_at,
        "timeline_anchor_at": timeline_anchor_at,
        "runtime_phase": (activity.state != "unknown").then_some(&activity.state),
        "phase_started_at": activity.observed_at,
        "last_progress_at": activity.observed_at,
        "runtime_source": activity.source,
        "terminal_state": closed.then_some(&state.disposition.close_reason),
        "runtime_version": runtime_version,
        "status": status,
        "presence_state": display_state,
        "presence_tool": activity.tool,
        "presence_updated_at": activity.observed_at,
        "last_live_at": activity.observed_at,
        "display_phase": runtime_display["phase_label"],
        "active_tool": activity.tool,
        "confidence": confidence,
        "summary": summary,
        "summary_title": summary_title,
        "anchor_title": anchor_title,
        "timeline_title": timeline_title,
        "title_state": title_state,
        "title_source": title_source,
        "hidden_from_default_timeline": hidden_from_default,
        "user_hidden_from_timeline": user_hidden,
        "launch_actor": str_field(catalog, "launch_actor"),
        "launch_surface": str_field(catalog, "launch_surface"),
        "summary_status": summary_status,
        "first_user_message": first_user_message,
        "match_event_id": search_match.and_then(|m| m.match_event_id.as_deref()),
        "match_snippet": search_match.and_then(|m| m.match_snippet.as_deref()),
        "match_role": search_match.and_then(|m| m.match_role.as_deref()),
        "match_score": search_match.and_then(|m| m.match_score),
        "thread_root_session_id": thread_root,
        "thread_head_session_id": head,
        "thread_continuation_count": catalog["thread_continuation_count"].as_i64().unwrap_or(1),
        "continued_from_session_id": continued_from,
        "continuation_kind": continuation_kind,
        "origin_label": origin_label,
        "provider_sign_in_notice": null,
        "home_label": home_label,
        "branched_from_event_id": null,
        "is_writable_head": head == sid,
        "is_sidechain": bool_field(catalog, "is_sidechain"),
    });
    out["control"] = control_obj.unwrap_or(Value::Null);
    out["capabilities"] = capabilities;
    out["preference_version"] = catalog["preference_version"].clone();
    out["session_state"] = json!(state);
    out["timeline_card"] = timeline_card(state);
    out["runtime_display"] = runtime_display;
    out["transcript_preview"] = details.transcript_preview.unwrap_or(Value::Null);
    out["input_receipts"] = Value::Array(details.input_receipts);
    out["last_turn"] = details.last_turn.unwrap_or(Value::Null);
    out["recap"] = details.recap.unwrap_or(Value::Null);
    out["goal"] = details.goal.unwrap_or(Value::Null);
    out["sync_warning"] = details.sync_warning.unwrap_or(Value::Null);
    out["checklist"] = Value::Null;
    out["selected_model"] = json!(selected_model);
    out["selected_effort"] = json!(selected_effort);
    out["usage_latest"] = json!(hud.usage_latest);
    out["permission_mode"] = json!(permission_mode);
    out["execution_lifetime"] = json!(str_field(&facts["readiness"], "execution_lifetime"));
    out["provider_title"] = json!(hud.provider_title);
    out["worktree"] = json!(hud.worktree);
    out["session_crons"] = json!(hud.session_crons);
    out["pending_background_agent_count"] = json!(hud.pending_background_agent_count);
    out
}

pub(super) fn build_machine_session_response(session_resp: &Value) -> Value {
    let title = ["timeline_title", "anchor_title", "summary_title"]
        .into_iter()
        .find_map(|key| {
            session_resp
                .get(key)
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .map(String::from)
        });
    let searchable = session_resp
        .pointer("/session_state/transcript/searchable")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    json!({
        "id": session_resp.get("id").cloned().unwrap_or(Value::Null),
        "provider": session_resp.get("provider").cloned().unwrap_or(Value::Null),
        "provider_session_id": session_resp.get("provider_session_id").cloned().unwrap_or(Value::Null),
        "origin_kind": session_resp.get("origin_kind").cloned().unwrap_or(Value::Null),
        "project": session_resp.get("project").cloned().unwrap_or(Value::Null),
        "device_id": session_resp.get("device_id").cloned().unwrap_or(Value::Null),
        "environment": session_resp.get("environment").cloned().unwrap_or(Value::Null),
        "cwd": session_resp.get("cwd").cloned().unwrap_or(Value::Null),
        "git_repo": session_resp.get("git_repo").cloned().unwrap_or(Value::Null),
        "git_branch": session_resp.get("git_branch").cloned().unwrap_or(Value::Null),
        "started_at": session_resp.get("started_at").cloned().unwrap_or(Value::Null),
        "ended_at": session_resp.get("ended_at").cloned().unwrap_or(Value::Null),
        "last_activity_at": session_resp.get("last_activity_at").cloned().unwrap_or(Value::Null),
        "user_messages": session_resp.get("user_messages").cloned().unwrap_or(json!(0)),
        "assistant_messages": session_resp.get("assistant_messages").cloned().unwrap_or(json!(0)),
        "tool_calls": session_resp.get("tool_calls").cloned().unwrap_or(json!(0)),
        "title": title.map(Value::String).unwrap_or(Value::Null),
        "anchor_title": session_resp.get("anchor_title").cloned().unwrap_or(Value::Null),
        "title_state": session_resp.get("title_state").cloned().unwrap_or(Value::Null),
        "title_source": session_resp.get("title_source").cloned().unwrap_or(Value::Null),
        "hidden_from_default_timeline": session_resp.get("hidden_from_default_timeline").cloned().unwrap_or(json!(false)),
        "launch_actor": session_resp.get("launch_actor").cloned().unwrap_or(Value::Null),
        "launch_surface": session_resp.get("launch_surface").cloned().unwrap_or(Value::Null),
        "summary": session_resp.get("summary").cloned().unwrap_or(Value::Null),
        "first_user_message": session_resp.get("first_user_message").cloned().unwrap_or(Value::Null),
        "is_sidechain": session_resp.get("is_sidechain").cloned().unwrap_or(json!(false)),
        "searchable": searchable,
        "thread_root_session_id": session_resp.get("thread_root_session_id").cloned().unwrap_or(Value::Null),
        "thread_head_session_id": session_resp.get("thread_head_session_id").cloned().unwrap_or(Value::Null),
        "continued_from_session_id": session_resp.get("continued_from_session_id").cloned().unwrap_or(Value::Null),
        "match_event_id": session_resp.get("match_event_id").cloned().unwrap_or(Value::Null),
        "match_snippet": session_resp.get("match_snippet").cloned().unwrap_or(Value::Null),
        "match_role": session_resp.get("match_role").cloned().unwrap_or(Value::Null),
        "match_score": session_resp.get("match_score").cloned().unwrap_or(Value::Null),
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
    let mut revision = workspace_revision_for_state(
        &resolved.effective_session_id,
        resolved.commit_seq,
        &resolved.legacy_facts,
        &resolved.session_state,
        resolved.last_activity_at.as_deref(),
    );
    revision["latest_event_id"] = latest_event_id.map(Value::from).unwrap_or(json!(0));
    revision["thread_session_count"] = json!(thread_session_count);
    revision
}

pub(crate) fn workspace_transcript_revision(facts: &Value) -> Option<i64> {
    ["transcript_coordinates", "card", "catalog"]
        .into_iter()
        .filter_map(|section| i64_field(&facts[section], "transcript_revision"))
        .max()
}

/// Both the HTTP read and stream attach need the same inputs, even when
/// the read omitted the transcript page. Pause changes count independently.
pub(crate) fn workspace_revision_for_state(
    session_id: &str,
    commit_seq: i64,
    legacy_facts: &Value,
    state: &SessionStateFacts,
    last_activity_at: Option<&str>,
) -> Value {
    let transcript_revision = workspace_transcript_revision(legacy_facts);
    let runtime_version = legacy_facts
        .pointer("/runtime/runtime_version")
        .or_else(|| legacy_facts.pointer("/runtime_state/runtime_version"))
        .and_then(|v| v.as_i64().or_else(|| v.as_str()?.parse().ok()))
        .unwrap_or(0);
    let latest_session_updated_at = legacy_facts
        .pointer("/catalog/updated_at")
        .and_then(|v| parse_dt(v, true))
        .map(format_utc)
        .or_else(|| last_activity_at.map(String::from));
    let latest_runtime_signal_at = state.activity.observed_at.clone();
    let pause_interaction = legacy_facts
        .get("pending_interaction")
        .filter(|v| str_field(v, "status") == Some("pending"));
    let pause_request_count = if pause_interaction.is_some() { 1 } else { 0 };
    let pause_request_fingerprint = pause_interaction
        .and_then(|p| str_field(p, "id"))
        .map(String::from);

    let mut hasher = Sha256::new();
    hasher.update(session_id.as_bytes());
    hasher.update(b"|");
    hasher.update(
        transcript_revision
            .unwrap_or(state.transcript.transcript_revision)
            .to_string()
            .as_bytes(),
    );
    hasher.update(b"|");
    hasher.update(commit_seq.to_string().as_bytes());
    hasher.update(b"|");
    hasher.update(runtime_version.to_string().as_bytes());
    if let Some(ref pfp) = pause_request_fingerprint {
        hasher.update(b"|");
        hasher.update(pfp.as_bytes());
    }
    // A machine can disconnect between the HTTP read and stream attach
    // without a catalog commit. Include live controls, excluding read times.
    if let Some(control) = legacy_facts.get("console_control") {
        hasher.update(b"|console|");
        hasher.update(control.to_string().as_bytes());
    }
    if let Some(control) = &state.control {
        hasher.update(b"|control|");
        let mut stable = control.clone();
        stable.observed_at = None;
        stable.valid_until = None;
        hasher.update(serde_json::to_vec(&stable).expect("serializable session control"));
    }
    let fp = hex_encode(&hasher.finalize())[..16].to_string();

    json!({
        "latest_event_id": 0,
        "latest_session_updated_at": latest_session_updated_at,
        "latest_runtime_signal_at": latest_runtime_signal_at,
        "runtime_version_sum": runtime_version,
        "pause_request_count": pause_request_count,
        "pause_request_fingerprint": pause_request_fingerprint,
        "managed_control_count": if state.control.is_some() { 1 } else { 0 },
        "managed_control_fingerprint": Value::Null,
        "live_preview_updated_at": Value::Null,
        "thread_session_count": 1,
        "fingerprint": fp,
    })
}

pub(crate) fn hex_encode(bytes: &[u8]) -> String {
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
                    let summary = derive_machine_health(row, Utc::now());
                    sync_warning = session_sync_warning_from_health(&summary);
                }
            }
        }
    }

    (storage, provider_facts, media_refs, sync_warning)
}

/// Session-level sync warning matching `SessionSyncWarningResponse` in OpenAPI.
/// Only active queue breakage or stalled shipping surfaces on sessions; transient
/// 10-minute error counters after shipping recovered must not flash "Sync stalled".
pub(super) fn session_sync_warning_from_health(
    summary: &super::machines::DerivedMachineHealth,
) -> Option<Value> {
    if summary.link_state != machine_link::ONLINE {
        return None;
    }
    let has_sync_fault = |r: &str| {
        matches!(
            r,
            "storage_v2_outbox_unreadable" | "ship_stalled" | "spool_dead" | "spool_dead_letters"
        )
    };
    let active = has_sync_fault(summary.status_reason.as_str())
        || summary.reasons.iter().any(|r| has_sync_fault(r.as_str()));
    if !active {
        return None;
    }
    let is_broken = summary.status == "broken"
        || summary.status_reason == "storage_v2_outbox_unreadable"
        || summary
            .reasons
            .iter()
            .any(|r| r == "storage_v2_outbox_unreadable");
    let headline = if is_broken {
        format!("Transcript sync broken on {}", summary.device_id)
    } else {
        format!("Transcript sync stalled on {}", summary.device_id)
    };
    Some(json!({
        "status": if is_broken { "broken" } else { "degraded" },
        "device_id": summary.device_id,
        "headline": headline,
        "detail": summary.status_summary,
    }))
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

/// The receipts and the catalog commit they were read at (`inputs_seq`), or
/// `None` when the read failed. A read serving input rows fails with it: an
/// empty list in its place would tell a client to drop the inputs it holds.
pub(super) async fn load_session_input_receipts_at(
    state: &AppState,
    resolved: &ResolvedSession,
    owner_id: i64,
) -> Option<(Vec<Value>, Option<i64>)> {
    crate::routes_session_chat::list_recent_input_summaries_at(
        state,
        &resolved.effective_session_id,
        owner_id,
    )
    .await
    .ok()
}

/// The response for a read that asked for input rows when the receipts could
/// not be read: the client keeps what it holds and reads again.
pub(super) fn input_receipts_unavailable() -> axum::response::Response {
    crate::http_util::json_err(
        axum::http::StatusCode::SERVICE_UNAVAILABLE,
        "input receipts unavailable; read again",
    )
}

/// The response for a page whose sends' origins could not be read
/// (`input_origins_for_events`): the client keeps what it holds and reads
/// again, and nothing caches a page that shows a send without them.
pub(super) fn input_origins_unavailable() -> axum::response::Response {
    crate::http_util::json_err(
        axum::http::StatusCode::SERVICE_UNAVAILABLE,
        "input origins unavailable; read again",
    )
}

pub(super) async fn load_machine_sleeps(
    state: &AppState,
    resolved: &ResolvedSession,
    owner_id: i64,
) -> Vec<(DateTime<Utc>, DateTime<Utc>)> {
    read_machine_sleeps(state, resolved, owner_id)
        .await
        .unwrap_or_default()
}

/// The machine's sleeps, or `None` when they could not be read.
pub(super) async fn read_machine_sleeps(
    state: &AppState,
    resolved: &ResolvedSession,
    owner_id: i64,
) -> Option<Vec<(DateTime<Utc>, DateTime<Utc>)>> {
    let Some(device_id) = resolved
        .legacy_facts
        .pointer("/catalog/device_id")
        .and_then(Value::as_str)
    else {
        return Some(Vec::new());
    };
    let since = resolved
        .legacy_facts
        .pointer("/catalog/started_at")
        .and_then(|v| parse_dt(v, true))
        .map(format_utc)
        .unwrap_or_else(|| format_utc(Utc::now() - ChronoDuration::days(7)));
    let sleeps = state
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
        .ok()?;
    let sleeps = sleeps["sleeps"]
        .as_array()
        .into_iter()
        .flatten()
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
        .collect();
    Some(sleeps)
}

/// A Cursor run writes no result for its last calls, so they are done when it
/// is.
pub(super) fn cursor_run_ended(resolved: &ResolvedSession) -> bool {
    resolved.legacy_facts["catalog"]["provider"] == "cursor"
        && resolved
            .session_state
            .run
            .as_ref()
            .is_some_and(|run| run.lifecycle == "ended")
}
