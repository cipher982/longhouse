//! Semantic v2 projector (`step_semantic_v2_once`) and semantic summary helpers.

use anyhow::{anyhow, Result};
use chrono::{Duration as ChronoDuration, Utc};
use longhouse_catalog_core::render_projection::SEMANTIC_PROJECTION_VERSION;
use serde_json::{json, Value};
use uuid::Uuid;

use crate::transcript_render::{
    is_tool_start, read_render_object, semantic_event_included, RenderObjectSpec, RenderRecord,
};
use crate::AppState;

use super::titles::title_source_excerpt;
use super::{
    parse_i64_or_str, race_cancel, render_order_key_json_array, render_preview,
    SEMANTIC_PROJECTOR_ID,
};

// ---------------------------------------------------------------------------
// 2. Semantic v2 Projector (`step_semantic_v2_once`)
// ---------------------------------------------------------------------------

/// Execute one deterministic claim-and-converge batch for `"semantic-v2"`.
pub async fn step_semantic_v2_once(state: &AppState, limit: i64) -> Result<usize> {
    let cancel = &state.lifecycle.cancel;
    let claim_token = Uuid::new_v4().hyphenated().to_string();
    let worker_id = format!(
        "{SEMANTIC_PROJECTOR_ID}:{}",
        state.projectors.config().runtime_boot_id
    );
    let lease_secs = state.projectors.config().semantic_lease_secs;
    let Some(claim_res) = race_cancel(
        cancel,
        state.catalog.call(
            "projector.state.claim.v2",
            json!({
                "projector": SEMANTIC_PROJECTOR_ID,
                "worker_id": worker_id,
                "claim_token": claim_token,
                "now": Utc::now().to_rfc3339(),
                "lease_seconds": lease_secs,
                "limit": limit.clamp(1, 100),
            }),
        ),
    )
    .await
    else {
        return Ok(0);
    };
    let claim = claim_res.map_err(|e| anyhow!("semantic-v2 claim failed: {e}"))?;
    let claimed = claim
        .get("claimed")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow!("catalog returned invalid semantic-v2 claim"))?;

    for row in claimed {
        if cancel.is_cancelled() {
            break;
        }
        run_semantic_v2_claim(state, row, &claim_token).await;
    }

    Ok(claimed.len())
}

async fn run_semantic_v2_claim(state: &AppState, row: &Value, claim_token: &str) {
    let cancel = &state.lifecycle.cancel;
    let Some(session_id) = row
        .get("session_id")
        .and_then(Value::as_str)
        .filter(|s| Uuid::parse_str(s).is_ok())
        .map(str::to_string)
    else {
        return;
    };
    let Some(claimed_revision) = parse_i64_or_str(row.get("claimed_revision")) else {
        return;
    };

    match project_semantic_v2_session(state, &session_id, claimed_revision).await {
        Ok(true) => {
            let _ = race_cancel(
                cancel,
                state.catalog.call(
                    "projector.state.complete.v2",
                    json!({
                        "projector": SEMANTIC_PROJECTOR_ID,
                        "session_id": session_id,
                        "claim_token": claim_token,
                        "completed_revision": claimed_revision,
                        "completed_at": Utc::now().to_rfc3339(),
                    }),
                ),
            )
            .await;
        }
        Ok(false) => {}
        Err(err) => {
            let failed_at = Utc::now();
            let retry_at = failed_at + ChronoDuration::seconds(60);
            let msg: String = err.to_string().chars().take(2_048).collect();
            let _ = race_cancel(
                cancel,
                state.catalog.call(
                    "projector.state.fail.v2",
                    json!({
                        "projector": SEMANTIC_PROJECTOR_ID,
                        "session_id": session_id,
                        "claim_token": claim_token,
                        "error_code": "semantic_recovery_pending",
                        "error_message": msg,
                        "failed_at": failed_at.to_rfc3339(),
                        "retry_at": retry_at.to_rfc3339(),
                    }),
                ),
            )
            .await;
            tracing::warn!(
                tenant = %state.lifecycle.tenant_id,
                session_id = %session_id,
                error = %msg,
                "semantic-v2 projection failed"
            );
        }
    }
}

async fn project_semantic_v2_session(
    state: &AppState,
    session_id: &str,
    claimed_revision: i64,
) -> Result<bool> {
    let cancel = &state.lifecycle.cancel;
    let Some(read_res) = race_cancel(
        cancel,
        state.catalog.call(
            "storage.session.projector.read.v2",
            json!({ "session_id": session_id }),
        ),
    )
    .await
    else {
        return Ok(false);
    };
    let response = read_res.map_err(|e| anyhow!("projector.read.v2 failed: {e}"))?;
    if response.get("found").and_then(Value::as_bool) != Some(true) {
        return Ok(true);
    }
    let session = response
        .get("session")
        .filter(|v| v.is_object())
        .ok_or_else(|| anyhow!("catalog omitted storage session facts"))?;
    let provider = session
        .get("provider")
        .and_then(Value::as_str)
        .unwrap_or("");
    if !provider.eq_ignore_ascii_case("claude") {
        return Ok(true);
    }
    if session.get("render_state").and_then(Value::as_str) == Some("retired") {
        return Ok(true);
    }
    if session
        .get("semantic_projection_version")
        .and_then(Value::as_i64)
        .unwrap_or(0)
        >= SEMANTIC_PROJECTION_VERSION
    {
        return Ok(true);
    }

    let owner_id = session
        .get("owner_id")
        .and_then(|v| {
            v.as_str()
                .map(str::to_string)
                .or_else(|| v.as_i64().map(|n| n.to_string()))
        })
        .ok_or_else(|| anyhow!("semantic projection missing owner_id"))?;
    let generation_id = session
        .get("current_render_generation")
        .and_then(Value::as_str)
        .filter(|s| Uuid::parse_str(s).is_ok())
        .ok_or_else(|| anyhow!("Claude semantic projection waiting for current render generation"))?
        .to_string();

    let mut after_object_id: Option<String> = None;
    let mut repair_rows: Vec<Value> = Vec::new();
    let mut total_pages = 0usize;

    loop {
        total_pages += 1;
        if total_pages > 200 {
            break;
        }
        let Some(list_res) = race_cancel(
            cancel,
            state.catalog.call(
                "storage.session.render_objects.list.v2",
                json!({
                    "session_id": session_id,
                    "generation_id": generation_id,
                    "snapshot_revision": claimed_revision,
                    "after_object_id": after_object_id,
                    "limit": 500,
                }),
            ),
        )
        .await
        else {
            return Ok(false);
        };
        let page = list_res.map_err(|e| anyhow!("render_objects.list.v2 failed: {e}"))?;
        if page.get("deleted").and_then(Value::as_bool) == Some(true)
            || page.get("retired").and_then(Value::as_bool) == Some(true)
        {
            return Ok(true);
        }
        let objects = page
            .get("objects")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        for manifest in &objects {
            let Some(oid) = manifest.get("object_id").and_then(Value::as_str) else {
                continue;
            };
            after_object_id = Some(oid.to_string());
            let obj_sem_ver = manifest
                .get("semantic_projection_version")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            if obj_sem_ver >= SEMANTIC_PROJECTION_VERSION {
                continue;
            }
            let Some(obj_hash) = manifest.get("object_hash").and_then(Value::as_str) else {
                continue;
            };
            let Some(obj_path) = manifest.get("object_path").and_then(Value::as_str) else {
                continue;
            };
            let root = state.objects_root.clone();
            let path_owned = obj_path.to_string();
            let hash_owned = obj_hash.to_string();
            let read_handle = tokio::task::spawn_blocking(move || {
                read_render_object(&root, &path_owned, &hash_owned)
            });
            let Some(join_res) = race_cancel(cancel, read_handle).await else {
                return Ok(false);
            };
            let decoded = join_res
                .map_err(|e| anyhow!("spawn_blocking join: {e}"))?
                .map_err(|e| anyhow!("read render object for semantic projection: {e}"))?;
            repair_rows.push(build_semantic_repair_row(oid, &decoded.spec));

            if repair_rows.len() >= 500 {
                let chunk = std::mem::take(&mut repair_rows);
                let Some(rep_res) = race_cancel(
                    cancel,
                    state.catalog.call(
                        "storage.session.semantic_projection.repair.v2",
                        json!({
                            "session_id": session_id,
                            "generation_id": generation_id,
                            "owner_id": owner_id,
                            "snapshot_revision": claimed_revision,
                            "objects": chunk,
                            "observed_at": Utc::now().to_rfc3339(),
                        }),
                    ),
                )
                .await
                else {
                    return Ok(false);
                };
                rep_res.map_err(|e| anyhow!("semantic_projection.repair.v2 failed: {e}"))?;
            }
        }
        if page.get("has_more").and_then(Value::as_bool) != Some(true) || objects.is_empty() {
            break;
        }
    }

    // Final repair commit (even with empty `objects` list) marks session converged if
    // every object in the claimed snapshot settled. Objects committed since then
    // raised the desired revision, so the next claim settles them.
    let Some(rep_res) = race_cancel(
        cancel,
        state.catalog.call(
            "storage.session.semantic_projection.repair.v2",
            json!({
                "session_id": session_id,
                "generation_id": generation_id,
                "owner_id": owner_id,
                "snapshot_revision": claimed_revision,
                "objects": repair_rows,
                "observed_at": Utc::now().to_rfc3339(),
            }),
        ),
    )
    .await
    else {
        return Ok(false);
    };
    let repaired = rep_res.map_err(|e| anyhow!("semantic_projection.repair.v2 failed: {e}"))?;
    if repaired.get("complete").and_then(Value::as_bool) == Some(true) {
        state.projectors.record_title_enqueue(session_id);
        return Ok(true);
    }
    let reason = [
        "conflict",
        "not_found",
        "session_deleted",
        "invalid_request",
    ]
    .into_iter()
    .find(|flag| repaired.get(*flag).and_then(Value::as_bool) == Some(true))
    .unwrap_or("objects in the snapshot remain unsettled");
    Err(anyhow!(
        "semantic projection repair did not converge: {reason}"
    ))
}

pub(crate) fn build_semantic_repair_row(object_id: &str, spec: &RenderObjectSpec) -> Value {
    // Turn previews have a separate character limit from the manifest byte limit.
    const TURN_PREVIEW_MAX_CHARS: usize = 2_000;
    let mut user_messages: i64 = 0;
    let mut assistant_messages: i64 = 0;
    let mut tool_calls: i64 = 0;
    let mut abandoned_events: i64 = 0;
    let mut first_user: Option<&str> = None;
    let mut last_visible: Option<&str> = None;
    let mut user_turns: Vec<Value> = Vec::new();

    for rec in &spec.records {
        let effective_kind = infer_claude_interaction_kind(rec);
        let included = semantic_event_included(&rec.role, effective_kind.as_deref(), false);
        let is_notif = effective_kind.as_deref() == Some("provider_notification");
        let is_conv = included && !is_notif;

        if included && rec.branch_kind.as_deref() == Some("abandoned") {
            abandoned_events += 1;
        }
        if rec.role == "assistant"
            && rec.tool_name.is_none()
            && !matches!(rec.branch_kind.as_deref(), Some("abandoned" | "reasoning"))
        {
            assistant_messages += 1;
        }
        if rec.tool_name.is_some() && !is_tool_start(rec.item.as_ref()) {
            tool_calls += 1;
        }
        if is_conv {
            if let Some(txt) = rec
                .content_text
                .as_deref()
                .filter(|s| !s.is_empty())
                .or_else(|| rec.tool_output_text.as_deref().filter(|s| !s.is_empty()))
            {
                last_visible = Some(txt);
            }
        }
        if rec.role == "user" {
            let turn = is_conv;
            if turn {
                user_messages += 1;
                if first_user.is_none() {
                    if let Some(ct) = rec.content_text.as_deref().filter(|s| !s.is_empty()) {
                        first_user = Some(ct);
                    }
                }
            }
            let preview = if turn {
                rec.content_text
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .map(|s| s.chars().take(TURN_PREVIEW_MAX_CHARS).collect::<String>())
            } else {
                None
            };
            user_turns.push(json!({
                "event_id": rec.event_id,
                "order_key": render_order_key_json_array(spec, rec),
                "parent_uuid": rec.parent_uuid.as_deref().filter(|s| !s.is_empty()),
                "branch_kind": rec.branch_kind.as_deref().filter(|s| !s.is_empty()),
                "turn": turn,
                "preview": preview,
            }));
        }
    }

    json!({
        "object_id": object_id,
        "event_count": spec.records.len() as i64,
        "user_messages": user_messages,
        "assistant_messages": assistant_messages,
        "tool_calls": tool_calls,
        "abandoned_events": abandoned_events,
        "first_user_message_preview": first_user.map(render_preview),
        "first_user_message_title_source": first_user.and_then(title_source_excerpt),
        "last_visible_text_preview": last_visible.map(render_preview),
        "user_turns": user_turns,
        "semantic_projection_version": SEMANTIC_PROJECTION_VERSION,
    })
}

fn infer_claude_interaction_kind(rec: &RenderRecord) -> Option<String> {
    if let Some(existing) = rec.interaction_kind.as_deref() {
        return Some(existing.to_string());
    }
    let text = rec.content_text.as_deref().unwrap_or("").trim_start();
    if text.starts_with("<task-notification>")
        || text.starts_with("[SYSTEM NOTIFICATION - NOT USER INPUT]")
    {
        return Some("provider_notification".to_string());
    }
    if text.starts_with("<local-command-caveat>")
        || text.starts_with("<command-name>")
        || text.starts_with("<local-command-stdout>")
    {
        return Some("local_control".to_string());
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repair_previews_fit_catalog_bytes_without_splitting_unicode() {
        let id = Uuid::new_v4();
        let prefix = "a".repeat(1_999);
        let spec: RenderObjectSpec = serde_json::from_value(json!({
            "format_version": 1,
            "session_id": id.to_string(),
            "render_generation": id.to_string(),
            "parser_revision": "test",
            "ordering_revision": "test",
            "machine_id": "test",
            "provider": "claude",
            "opaque_source_id": "test",
            "source_epoch": id.to_string(),
            "source_envelope_id": "test",
            "records": [
                {"event_id":"u", "role":"user", "order_time_us":1, "source_position":0,
                 "event_subordinal":0, "content_text":format!("{prefix}界")},
                {"event_id":"a", "role":"assistant", "order_time_us":2, "source_position":1,
                 "event_subordinal":0, "content_text":"🚀".repeat(501)}
            ]
        }))
        .unwrap();
        let row = build_semantic_repair_row("object", &spec);
        assert_eq!(
            row["first_user_message_preview"].as_str().unwrap().len(),
            1_999
        );
        assert_eq!(
            row["last_visible_text_preview"].as_str().unwrap(),
            "🚀".repeat(500)
        );
        assert_eq!(
            row["first_user_message_title_source"],
            format!("{prefix}界")
        );
        assert_eq!(row["user_turns"][0]["preview"], format!("{prefix}界"));
    }
}
