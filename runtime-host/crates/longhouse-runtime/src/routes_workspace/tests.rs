use std::sync::Arc;

use axum::http::header;
use chrono::{Duration as ChronoDuration, Utc};
use longhouse_core::state_contract::{
    SessionStateFacts, PRESENTATION_POLICY_VERSION, STATE_CONTRACT_VERSION,
};
use serde_json::{json, Value};

use crate::transcript_render::DecodedRenderObject;

use super::detail::filter_events;
use super::machines::{
    build_machine_directory_entry, derive_operations_by_provider, group_variant_model_rows,
    parse_model_ref,
};
use super::projection::*;
use super::render_cache::*;
use super::*;
use longhouse_core::state_contract::{
    SessionActionAvailability, SessionActivityFacts, SessionControlActions, SessionControlFacts,
    SessionDelegationFacts, SessionDispositionFacts, SessionHostFacts, SessionPresentation,
    SessionPresentationSignal, SessionTranscriptFacts,
};

fn dummy_session_state(resume_available: bool) -> SessionStateFacts {
    SessionStateFacts {
        state_contract_version: STATE_CONTRACT_VERSION,
        presentation_policy_version: PRESENTATION_POLICY_VERSION,
        commit_seq: 42,
        mode: "helm".to_string(),
        disposition: SessionDispositionFacts {
            state: "closed".to_string(),
            closed_at: None,
            close_reason: Some("session_ended".to_string()),
        },
        launch: None,
        run: None,
        activity: SessionActivityFacts {
            state: "idle".to_string(),
            raw_kind: None,
            tool: None,
            source: None,
            observed_at: None,
            valid_until: None,
            live_work: None,
        },
        delegation: SessionDelegationFacts::default(),
        control: Some(SessionControlFacts {
            ownership: "machine".to_string(),
            connection: "connected".to_string(),
            control_plane: Some("ws".to_string()),
            connection_id: None,
            lease_generation: None,
            terminal_attached: Some(false),
            actions: SessionControlActions {
                start_turn: SessionActionAvailability::unavailable("session_closed"),
                send_input: SessionActionAvailability::unavailable("session_closed"),
                interrupt: SessionActionAvailability::unavailable("session_closed"),
                terminate: SessionActionAvailability::unavailable("session_closed"),
                reattach: SessionActionAvailability::unavailable("session_closed"),
                resume: if resume_available {
                    SessionActionAvailability::available()
                } else {
                    SessionActionAvailability::unavailable("not_supported")
                },
                branch: SessionActionAvailability::unavailable("session_closed"),
            },
            observed_at: None,
            valid_until: None,
        }),
        pending_interaction: None,
        transcript: SessionTranscriptFacts {
            convergence: "converged".to_string(),
            source_revision: Some(1),
            durable_revision: Some(1),
            render_revision: Some(1),
            transcript_revision: 1,
            last_append_at: None,
            searchable: true,
            live_observation: false,
        },
        host: SessionHostFacts {
            state: "online".to_string(),
            observed_at: None,
        },
        turn: None,
        last_user_input_at: None,
        last_result_at: None,
        last_result_outcome: None,
        done_at: None,
        opened_at: None,
        unread: false,
        working_set: "history".to_string(),
        presentation: SessionPresentation {
            primary: None,
            access: None,
            transcript: None,
            signal: SessionPresentationSignal {
                state: "live".to_string(),
                valid_until: None,
            },
        },
    }
}

#[test]
fn repeated_cursor_query_extraction_and_decoding() {
    let q = "cursor=abc%2B1&other=foo&cursor=def%3D2&cursor=";
    let cursors = extract_repeated_query_param(Some(q), "cursor");
    assert_eq!(cursors, vec!["abc+1".to_string(), "def=2".to_string()]);
}

#[test]
fn file_sandbox_sets_strict_csp_and_headers() {
    let resp = build_file_sandbox_response();
    assert_eq!(resp.status(), StatusCode::OK);
    let csp = resp
        .headers()
        .get(header::CONTENT_SECURITY_POLICY)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(csp.contains("sandbox allow-scripts"));
    assert!(csp.contains("connect-src 'none'"));
    assert_eq!(
        resp.headers()
            .get(header::X_FRAME_OPTIONS)
            .and_then(|v| v.to_str().ok()),
        Some("SAMEORIGIN")
    );
    assert_eq!(
        resp.headers()
            .get(header::REFERRER_POLICY)
            .and_then(|v| v.to_str().ok()),
        Some("no-referrer")
    );
}

#[test]
fn resume_intent_builds_provider_specific_shell_command() {
    let ss = dummy_session_state(true);
    let claude = build_session_resume_intent(
        "11111111-1111-1111-1111-111111111111",
        "claude",
        Some("cinder"),
        Some("/Users/david/my project"),
        &ss,
    );
    assert_eq!(claude["available"], json!(true));
    assert_eq!(
        claude["command"],
        json!("longhouse claude --cwd '/Users/david/my project' --resume 11111111-1111-1111-1111-111111111111")
    );

    let codex = build_session_resume_intent(
        "11111111-1111-1111-1111-111111111111",
        "codex",
        Some("cinder"),
        Some("/tmp/repo"),
        &ss,
    );
    assert_eq!(codex["available"], json!(true));
    assert!(codex["command"]
        .as_str()
        .unwrap()
        .contains("--resume-session"));

    let missing_cwd = build_session_resume_intent(
        "11111111-1111-1111-1111-111111111111",
        "claude",
        Some("cinder"),
        None,
        &ss,
    );
    assert_eq!(missing_cwd["available"], json!(false));
    assert_eq!(missing_cwd["reason"], json!("workspace_missing"));
}

#[test]
fn startup_context_sanitizes_control_chars_and_renders_block() {
    let clean = sanitize_startup_text(Some("hello\x00world\n  next\tline"), 50);
    assert_eq!(clean, "hello world next line");
    let rendered = render_startup_context(
        "longhouse",
        &[json!({
            "age": "2h ago",
            "provider": "claude",
            "summary_title": "Shipped Wave 2C",
            "summary": "Ported workspace and machine routes to Rust.",
        })],
    )
    .unwrap();
    assert!(rendered.contains("BEGIN LONGHOUSE STARTUP CONTINUITY for longhouse"));
    assert!(rendered.contains("- 2h ago [claude] Shipped Wave 2C -- Ported workspace"));
    assert!(rendered.contains("[END LONGHOUSE STARTUP CONTINUITY]"));
}

#[test]
fn derive_machine_health_classifies_healthy_degraded_broken_and_offline() {
    let now = Utc::now();
    // The report is an hour old throughout: only the connection says whether the
    // machine is there.
    let reported = format_utc(now - ChronoDuration::seconds(3600));
    let link = |connected: bool, seconds_ago: i64| {
        json!({"connected": connected,
            "changed_at": format_utc(now - ChronoDuration::seconds(seconds_ago))})
    };
    let (fresh, blip, gone) = (link(true, 7200), link(false, 74), link(false, 600));

    let row = |link: &Value, spool_dead: i64, report: Value| {
        json!({"device_id": "cinder", "received_at": reported, "spool_dead": spool_dead,
            "link": link, "raw_json": report.to_string()})
    };

    let healthy = derive_machine_health(&row(&fresh, 0, json!({})), now);
    assert_eq!(healthy.status, "healthy");

    let degraded =
        derive_machine_health(&row(&fresh, 0, json!({"ship_server_errors_10m": 2})), now);
    assert_eq!(degraded.status, "degraded");
    assert_eq!(degraded.status_reason, "recent_ship_errors");

    let broken = derive_machine_health(&row(&fresh, 3, json!({})), now);
    assert_eq!(broken.status, "broken");

    let reconnecting = derive_machine_health(&row(&blip, 0, json!({})), now);
    assert_eq!(reconnecting.status, "healthy");
    assert_eq!(reconnecting.link_state, "reconnecting");

    let offline = derive_machine_health(&row(&gone, 0, json!({})), now);
    assert_eq!(offline.status, "offline");
    assert_eq!(offline.status_reason, "not_connected");

    let stalled = derive_machine_health(
        &row(
            &fresh,
            0,
            json!({"shipping_progress": {"stalled": true, "seconds_without_progress": 95}}),
        ),
        now,
    );
    assert_eq!(stalled.status, "degraded");
    assert_eq!(stalled.status_reason, "ship_stalled");

    let unreadable = derive_machine_health(
        &row(
            &fresh,
            0,
            json!({"storage_v2_outbox": {"error": "sqlite corrupt"}}),
        ),
        now,
    );
    assert_eq!(unreadable.status, "broken");
    assert_eq!(unreadable.status_reason, "storage_v2_outbox_unreadable");
}

#[test]
fn session_sync_warning_only_surfaces_active_faults_with_openapi_shape() {
    let now = Utc::now();
    let fresh = format_utc(now - ChronoDuration::seconds(10));
    let row = |spool_dead: i64, report: Value| {
        json!({"device_id": "cube-ws", "received_at": fresh, "spool_dead": spool_dead,
            "link": {"connected": true, "changed_at": fresh},
            "raw_json": report.to_string()})
    };

    // Recovered transient connect/server errors in the 10m window must not flash "Sync stalled".
    let transient = derive_machine_health(&row(0, json!({"ship_connect_errors_10m": 6})), now);
    assert!(session_sync_warning_from_health(&transient).is_none());

    let stalled = derive_machine_health(
        &row(
            0,
            json!({"shipping_progress": {"stalled": true, "seconds_without_progress": 120}}),
        ),
        now,
    );
    let stalled_warn = session_sync_warning_from_health(&stalled).expect("stalled warning");
    assert_eq!(
        object_keys(&stalled_warn),
        openapi_property_keys("SessionSyncWarningResponse")
    );
    assert_eq!(stalled_warn["status"], "degraded");
    assert_eq!(stalled_warn["device_id"], "cube-ws");
    assert_eq!(
        stalled_warn["headline"],
        "Transcript sync stalled on cube-ws"
    );
    assert_eq!(stalled_warn["detail"], "No upload progress for 120s");

    let broken = derive_machine_health(&row(2, json!({})), now);
    let broken_warn = session_sync_warning_from_health(&broken).expect("broken warning");
    assert_eq!(broken_warn["status"], "broken");
    assert_eq!(broken_warn["device_id"], "cube-ws");
    assert_eq!(broken_warn["headline"], "Transcript sync broken on cube-ws");
    assert!(broken_warn["detail"]
        .as_str()
        .unwrap()
        .contains("2 failed upload(s)"));
}

/// Catalog rows carry scalar columns plus `raw_json`; the engine's own report
/// (outbox, import progress, resources, recent errors) is read from `raw_json`.
#[test]
fn derive_machine_health_reads_the_engine_report_from_raw_json() {
    let outbox = json!({"pending_count": 0, "pending_count_is_lower_bound": false,
        "oldest_pending_at": null, "observed_at": "2026-12-17T04:00:00Z"});
    let report = json!({
        "runtime_event_outbox": outbox,
        "history_import": {"state": "complete"},
        "resource_usage": {"rss_bytes": 1024},
        "archive_backlog": {"state": "pending", "pending_ranges": 4},
        "last_ship_error_kind": "connect",
        "ship_attempts_10m": 9,
    });
    let row = json!({"device_id": "cinder", "received_at": format_utc(Utc::now()),
        "spool_pending": 2, "raw_json": report.to_string()});
    let h = derive_machine_health(&row, Utc::now());
    assert_eq!(h.runtime_event_outbox, outbox);
    assert_eq!(h.history_import["state"], "complete");
    assert_eq!(h.resource_usage["rss_bytes"], 1024);
    assert_eq!(h.archive_repair["pending_ranges"], 4);
    assert_eq!(h.last_ship_error_kind.as_deref(), Some("connect"));
    assert_eq!(h.ship_attempts_10m, 9);
    assert_eq!(h.spool_pending, 2);

    // An engine that never measured the outbox reports null, not an empty object.
    let bare = derive_machine_health(&json!({"device_id": "old"}), Utc::now());
    assert!(bare.runtime_event_outbox.is_null());
    assert!(bare.resource_usage.is_null());
}

#[test]
fn filter_events_applies_role_tool_and_query_filters() {
    let events = vec![
        json!({"role": "user", "content_text": "please run pytest"}),
        json!({"role": "assistant", "tool_name": "Bash", "content_text": "", "tool_output_text": "12 passed"}),
        json!({"role": "assistant", "tool_name": "Read", "content_text": "", "tool_output_text": "fn main()"}),
    ];
    let only_bash = filter_events(
        events.clone(),
        Some("assistant"),
        Some("bash"),
        Some("passed"),
    );
    assert_eq!(only_bash.len(), 1);
    assert_eq!(only_bash[0]["tool_name"], json!("Bash"));

    let only_user = filter_events(events, Some("user"), None, None);
    assert_eq!(only_user.len(), 1);
}

#[test]
fn workspace_router_registers_all_routes_without_conflicts() {
    let _r: Router<AppState> = router();
}

#[test]
fn runtime_display_matches_openapi_contract_for_managed_idle_without_activity() {
    let mut ss = dummy_session_state(false);
    ss.disposition.state = "open".to_string();
    ss.disposition.close_reason = None;
    ss.activity.state = "unknown".to_string();
    ss.presentation.primary = None;
    if let Some(ref mut ctrl) = ss.control {
        ctrl.ownership = "owned".to_string();
        ctrl.connection = "disconnected".to_string();
        ctrl.actions.send_input = SessionActionAvailability::unavailable("disconnected");
        ctrl.actions.start_turn = SessionActionAvailability::unavailable("disconnected");
    }

    let display = build_runtime_display_json(&ss, None, Utc::now());
    assert_eq!(display["control_path"], json!("managed"));
    assert_eq!(display["state"], Value::Null);
    assert_eq!(display["tone"], json!("inactive"));
    assert_eq!(display["lifecycle"], json!("open"));
    assert_eq!(display["truth_tier"], json!("none"));
    assert_eq!(display["is_managed_local_truth"], json!(true));
    assert_eq!(display["is_live"], json!(false));

    let caps = build_session_capabilities_json(&json!({"catalog": {"provider": "codex"}}), &ss);
    assert_eq!(caps["live_control_available"], json!(false));
    assert_eq!(caps["composer_enabled"], json!(false));
}

#[test]
fn session_hud_derives_claude_1m_window_cost_duration_worktree_and_crons() {
    let facts = vec![
        json!({
            "kind": "step.usage",
            "at": "2026-11-14T10:00:25Z",
            "source_position": 10,
            "payload": {
                "model": "claude-opus-5",
                "input_tokens": 200,
                "cache_creation_input_tokens": 1000,
                "cache_read_input_tokens": 130000,
                "output_tokens": 240,
            }
        }),
        json!({
            "kind": "session.cost",
            "at": "2026-11-14T10:00:31Z",
            "source_position": 20,
            "payload": {
                "total_cost_usd": 53.89,
                "total_duration_ms": 28860000,
            }
        }),
        json!({
            "kind": "session.permission_mode",
            "at": "2026-11-14T10:00:32Z",
            "source_position": 21,
            "payload": {
                "permission_mode": "bypassPermissions",
            }
        }),
        json!({
            "kind": "session.worktree",
            "at": "2026-11-14T10:00:33Z",
            "source_position": 22,
            "payload": {
                "worktree_name": "claude-fidelity",
                "worktree_branch": "claude-fidelity",
                "worktree_path": "/workspace/.claude/worktrees/claude-fidelity",
            }
        }),
        json!({
            "kind": "delegation.scheduled",
            "at": "2026-11-14T10:00:28Z",
            "source_position": 15,
            "payload": {
                "task_id": "cron-1",
                "cron": "*/15 * * * *",
                "cron_kind": "recurring",
                "prompt": "Check canary",
            }
        }),
    ];
    let hud = project_session_hud_json(
        &facts,
        &Value::Null,
        Some("claude"),
        &SessionDelegationFacts::default(),
    );
    let usage = hud.usage_latest.as_ref().expect("usage_latest present");
    assert_eq!(usage["context_tokens"], json!(131200));
    assert_eq!(usage["context_window"], json!(1000000));
    assert_eq!(usage["context_window_source"], json!("derived"));
    assert_eq!(usage["cost_usd"], json!(53.89));
    assert_eq!(usage["cumulative_duration_ms"], json!(28860000));
    assert_eq!(usage["used_percent"], json!(13.1));
    assert_eq!(hud.permission_mode.as_deref(), Some("bypassPermissions"));
    assert_eq!(
        hud.worktree.as_ref().and_then(|w| w.get("name")),
        Some(&json!("claude-fidelity"))
    );
    assert_eq!(hud.session_crons.len(), 1);
    assert_eq!(hud.session_crons[0]["id"], json!("cron-1"));

    // Native context window (Codex) stays "native"
    let codex_facts = vec![json!({
        "kind": "step.usage",
        "at": "2026-11-14T10:00:25Z",
        "source_position": 10,
        "payload": {
            "model": "gpt-5.4",
            "context_tokens": 50000,
            "context_window": 258400,
            "output_tokens": 120,
        }
    })];
    let codex_hud = project_session_hud_json(
        &codex_facts,
        &Value::Null,
        Some("codex"),
        &SessionDelegationFacts::default(),
    );
    let codex_usage = codex_hud.usage_latest.expect("codex usage");
    assert_eq!(codex_usage["context_window"], json!(258400));
    assert_eq!(codex_usage["context_window_source"], json!("native"));
}

#[test]
fn machine_directory_entry_reflects_connected_and_disconnected_status() {
    let disconnected = build_machine_directory_entry(
        "cinder",
        Some(&json!({"device_id": "cinder", "machine_name": "Cinder"})),
        None,
        &Default::default(),
    );
    assert_eq!(
        disconnected["control_channel_status"],
        json!("disconnected")
    );
    assert_eq!(disconnected["online"], json!(false));

    let ops = derive_operations_by_provider(&[
        "codex.turn_start".to_string(),
        "claude.turn_start".to_string(),
    ]);
    assert_eq!(ops.get("codex"), Some(&vec!["turn_start".to_string()]));
    assert_eq!(ops.get("claude"), Some(&vec!["turn_start".to_string()]));
}

#[test]
fn session_response_reads_first_user_message_preview_and_search_match() {
    let ss = dummy_session_state(false);
    let resolved = ResolvedSession {
        effective_session_id: "11111111-1111-4111-8111-111111111111".to_string(),
        commit_seq: 9,
        observed_at: "2026-11-14T10:00:00Z".to_string(),
        snapshot: Value::Null,
        legacy_facts: json!({
            "catalog": {
                "session_id": "11111111-1111-4111-8111-111111111111",
                "provider": "claude",
                "project": "fts-e2e",
                "thread_head_session_id": "newer",
                "thread_continuation_count": 3,
                "continued_from_session_id": "earlier",
                "continuation_kind": "continuation",
                "environment": "development",
                "started_at": "2026-11-14T10:00:00Z",
            },
            "card": {
                "first_user_message_preview": "Find krypton-needle in this session",
                "user_messages": 1,
            },
            "next_turn": {
                "model": "gemini-4-hydrogen-xhigh",
                "effort": "high"
            }
        }),
        session_state: ss,
        fact_sources: vec![],
        last_activity_at: Some("2026-11-14T10:00:00Z".to_string()),
        timeline_anchor_at: Some("2026-11-14T10:00:00Z".to_string()),
    };
    let match_meta = SearchMatchMeta {
        match_event_id: Some("evt-123".to_string()),
        match_snippet: Some("Find krypton-needle in this session".to_string()),
        match_role: Some("user".to_string()),
        match_score: Some(4.2),
    };
    let resp = build_session_response_json(
        &resolved,
        None,
        None,
        None,
        None,
        &SessionHudProjection::default(),
        Vec::new(),
        Some(&match_meta),
    );
    assert_eq!(
        resp["first_user_message"],
        json!("Find krypton-needle in this session")
    );
    assert_eq!(
        resp["timeline_title"],
        json!("Find krypton-needle in this session")
    );
    assert!(resp["timeline_card"]["status"]["label"].is_string());
    assert!(resp["timeline_card"]["ownership"]["tone"].is_string());
    assert_eq!(resp["selected_model"], json!("gemini-4-hydrogen-xhigh"));
    assert_eq!(resp["selected_effort"], json!("high"));
    assert_eq!(resp["match_event_id"], json!("evt-123"));
    assert_eq!(resp["thread_head_session_id"], "newer");
    assert_eq!(resp["thread_continuation_count"], 3);
    assert_eq!(resp["continued_from_session_id"], "earlier");
    assert_eq!(resp["is_writable_head"], false);
    assert_eq!(
        resp["match_snippet"],
        json!("Find krypton-needle in this session")
    );
}

#[test]
fn variant_model_grouping_collapses_multi_and_singleton_variants() {
    let rows = vec![
        json!({"model": "gemini-4-neon-low", "label": "gemini-4-neon", "source": "machine", "device_id": "d1", "last_used_at": null}),
        json!({"model": "gemini-4-neon-medium", "label": "gemini-4-neon", "source": "machine", "device_id": "d1", "last_used_at": null}),
        json!({"model": "gemini-4-neon-high", "label": "gemini-4-neon", "source": "machine", "device_id": "d1", "last_used_at": null}),
        json!({"model": "gemini-4-hydrogen-xhigh", "label": "gemini-4-hydrogen", "source": "machine", "device_id": "d1", "last_used_at": null}),
    ];
    let grouped = group_variant_model_rows("antigravity", rows, Some("high"));
    assert_eq!(grouped.len(), 2);
    assert_eq!(grouped[0]["label"], json!("gemini-4-neon"));
    assert_eq!(grouped[0]["default_effort"], json!("high"));
    assert_eq!(grouped[0]["efforts"], json!(["low", "medium", "high"]));
    assert_eq!(
        grouped[0]["effort_variants"]["medium"],
        json!("gemini-4-neon-medium")
    );
    assert_eq!(grouped[1]["label"], json!("gemini-4-hydrogen"));
    assert_eq!(grouped[1]["default_effort"], json!("xhigh"));
    assert_eq!(grouped[1]["efforts"], json!(["xhigh"]));
    assert_eq!(
        grouped[1]["effort_variants"]["xhigh"],
        json!("gemini-4-hydrogen-xhigh")
    );

    let omp_ref = parse_model_ref(
        "omp",
        Some("amazon-bedrock/global.openai.gpt-6.2-sol"),
        Some("amazon-bedrock"),
        None,
    );
    assert_eq!(omp_ref.display_route.as_deref(), Some("bedrock"));
    assert_eq!(omp_ref.display_name, "global.openai.gpt-6.2-sol");

    let agy_pretty = vec![
        json!({"model": "gemini-helium-high", "label": "Gemini Helium (High)", "source": "machine", "device_id": "d1", "last_used_at": null, "tier": "primary"}),
        json!({"model": "gemini-helium-xhigh", "label": "Gemini Helium (XHigh)", "source": "machine", "device_id": "d1", "last_used_at": null, "tier": "primary"}),
    ];
    let grouped_pretty = group_variant_model_rows("antigravity", agy_pretty, Some("high"));
    assert_eq!(grouped_pretty.len(), 1);
    assert_eq!(grouped_pretty[0]["label"], json!("Gemini Helium"));
    assert_eq!(grouped_pretty[0]["tier"], json!("primary"));
    assert_eq!(grouped_pretty[0]["efforts"], json!(["high", "xhigh"]));

    assert!(super::machines::cli_version_below("2.1.275", "2.1.290"));
    assert!(!super::machines::cli_version_below("2.1.290", "2.1.290"));
    assert!(!super::machines::cli_version_below("2.1.353", "2.1.290"));
}

fn make_test_decoded_render_object(hash: &str, text_len: usize) -> Arc<DecodedRenderObject> {
    use crate::transcript_render::{RenderObjectSpec, RenderRecord};
    Arc::new(DecodedRenderObject {
        spec: RenderObjectSpec {
            format_version: 2,
            session_id: Uuid::new_v4(),
            render_generation: Uuid::new_v4(),
            parser_revision: "v1".to_string(),
            ordering_revision: "v1".to_string(),
            machine_id: "m1".to_string(),
            provider: "claude".to_string(),
            opaque_source_id: "src".to_string(),
            source_epoch: Uuid::new_v4(),
            source_envelope_id: "a".repeat(64),
            records: vec![RenderRecord {
                event_id: "ev-1".to_string(),
                order_time_us: 1,
                source_position: 0,
                event_subordinal: 0,
                role: "assistant".to_string(),
                content_text: Some("x".repeat(text_len)),
                tool_name: None,
                tool_input_json: None,
                tool_output_text: None,
                tool_call_id: None,
                thread_id: None,
                branch_kind: None,
                parent_uuid: None,
                raw_record_ordinal: 0,
                interaction_kind: None,
                item: None,
            }],
        },
        object_hash: hash.to_string(),
        payload_hash: "b".repeat(64),
    })
}

#[test]
fn render_object_cache_hits_evicts_lru_by_entries_and_bytes_and_isolates_tenants() {
    // 1. Entry cap + LRU ordering: touching "h1" keeps it ahead of "h2" when "h3" arrives.
    let by_entries = RenderObjectCache::new(2, 1024 * 1024);
    let obj1 = make_test_decoded_render_object("h1", 32);
    let obj2 = make_test_decoded_render_object("h2", 32);
    let obj3 = make_test_decoded_render_object("h3", 32);

    by_entries.insert("h1".to_string(), Arc::clone(&obj1));
    by_entries.insert("h2".to_string(), Arc::clone(&obj2));
    assert_eq!(by_entries.len(), 2);

    // Cache hit returns the exact Arc and refreshes recency of "h1".
    let hit1 = by_entries.get("h1").expect("h1 cache hit");
    assert!(Arc::ptr_eq(&hit1, &obj1));

    // Inserting "h3" must evict LRU ("h2"), keeping "h1" and "h3".
    by_entries.insert("h3".to_string(), Arc::clone(&obj3));
    assert_eq!(by_entries.len(), 2);
    assert!(by_entries.get("h2").is_none());
    assert!(by_entries.get("h1").is_some());
    assert!(by_entries.get("h3").is_some());

    // 2. Byte budget cap: allow 2 objects of ~2 KiB each, evict LRU on 3rd.
    let sample_size =
        estimate_decoded_render_object_bytes(&make_test_decoded_render_object("s", 1024));
    let by_bytes = RenderObjectCache::new(16, sample_size * 2 + 16);
    let b1 = make_test_decoded_render_object("b1", 1024);
    let b2 = make_test_decoded_render_object("b2", 1024);
    let b3 = make_test_decoded_render_object("b3", 1024);

    by_bytes.insert("b1".to_string(), Arc::clone(&b1));
    by_bytes.insert("b2".to_string(), Arc::clone(&b2));
    assert_eq!(by_bytes.len(), 2);
    assert!(by_bytes.total_bytes() <= sample_size * 2 + 16);

    // Refresh b1 so b2 becomes LRU, then insert b3 -> b2 evicted.
    assert!(by_bytes.get("b1").is_some());
    by_bytes.insert("b3".to_string(), Arc::clone(&b3));
    assert_eq!(by_bytes.len(), 2);
    assert!(by_bytes.total_bytes() <= sample_size * 2 + 16);
    assert!(by_bytes.get("b2").is_none());
    assert!(by_bytes.get("b1").is_some());
    assert!(by_bytes.get("b3").is_some());

    // Oversized single object does not blow away existing cache entries.
    let huge = make_test_decoded_render_object("huge", sample_size * 4);
    by_bytes.insert("huge".to_string(), huge);
    assert!(by_bytes.get("huge").is_none());
    assert_eq!(by_bytes.len(), 2);

    // 3. Independent caches across tenants share zero state.
    let tenant_a = RenderObjectCache::default();
    let tenant_b = RenderObjectCache::default();
    tenant_a.insert("shared-hash".to_string(), Arc::clone(&obj1));
    assert!(tenant_a.get("shared-hash").is_some());
    assert!(tenant_b.get("shared-hash").is_none());
}

#[test]
fn summary_projects_the_update_report_from_catalog_heartbeat_json() {
    let raw = json!({"update":{"apply_blocked_reason":"non_release_build","restart_required":true,
        "update_available":true,"private_field":"omitted","policy":"apply"}});
    let row = json!({"device_id":"sample", "version":"0.1.105", "raw_json":raw.to_string()});
    let h = derive_machine_health(&row, Utc::now());
    assert_eq!(h.update_status["blocked_reason"], "non_release_build");
    assert_eq!(h.update_status["state"], "restart_pending");
    assert_eq!(h.update_status["installed_version"], "0.1.105");
    assert!(h.update_status.get("private_field").is_none());
    assert!(derive_machine_health(&json!({}), Utc::now())
        .update_status
        .is_null());
}

fn openapi_property_keys(component: &str) -> std::collections::BTreeSet<String> {
    let raw = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../schemas/openapi.json"
    ));
    let schema: Value = serde_json::from_str(raw).expect("openapi schema parses");
    schema["components"]["schemas"][component]["properties"]
        .as_object()
        .unwrap_or_else(|| panic!("missing OpenAPI component {component}"))
        .keys()
        .cloned()
        .collect()
}

fn object_keys(value: &Value) -> std::collections::BTreeSet<String> {
    value
        .as_object()
        .unwrap_or_else(|| panic!("expected object, got {value}"))
        .keys()
        .cloned()
        .collect()
}

#[test]
fn a_fact_source_matches_the_openapi_contract() {
    let head = longhouse_core::state_projector::FactHeadDiagnostic {
        family: "control",
        subject_key: "connection:conn-1:gen-1".to_string(),
        source: "pi_helm".to_string(),
        source_epoch: "gen-1".to_string(),
        evidence_hash: "hash".to_string(),
        observed_at: "2026-11-14T10:00:00Z".to_string(),
        valid_until: "2026-11-14T10:01:00Z".to_string(),
        updated_commit_seq: Some(9),
    };
    assert_eq!(
        object_keys(&json!(head)),
        openapi_property_keys("FactHeadDiagnostic")
    );
}

#[test]
fn session_capabilities_and_response_match_openapi_contract() {
    let facts = json!({
        "catalog": {
            "provider": "claude",
            "device_id": "cinder",
            "started_at": "2026-11-14T10:00:00Z",
        },
        "card": {
            "user_messages": 1,
        },
    });
    let ss = dummy_session_state(false);
    let caps = build_session_capabilities_json(&facts, &ss);
    assert_eq!(
        object_keys(&caps),
        openapi_property_keys("SessionCapabilitiesResponse")
    );

    let resolved = ResolvedSession {
        effective_session_id: "11111111-1111-4111-8111-111111111111".to_string(),
        commit_seq: 9,
        observed_at: "2026-11-14T10:00:00Z".to_string(),
        snapshot: Value::Null,
        legacy_facts: facts,
        session_state: ss,
        fact_sources: vec![],
        last_activity_at: Some("2026-11-14T10:00:00Z".to_string()),
        timeline_anchor_at: Some("2026-11-14T10:00:00Z".to_string()),
    };
    let session = build_session_response_json(
        &resolved,
        None,
        None,
        None,
        None,
        &SessionHudProjection::default(),
        Vec::new(),
        None,
    );
    assert_eq!(
        object_keys(&session),
        openapi_property_keys("SessionResponse")
    );
    assert_eq!(
        object_keys(&session["capabilities"]),
        openapi_property_keys("SessionCapabilitiesResponse")
    );
    let machine = build_machine_session_response(&session);
    assert_eq!(
        object_keys(&machine),
        openapi_property_keys("MachineSessionResponse")
    );
}

#[test]
fn attach_images_capability_follows_send_mode_and_provider() {
    let facts = json!({"catalog": {"provider": "claude", "device_id": "cinder"}});
    let mut helm = dummy_session_state(false);
    helm.disposition.state = "open".to_string();
    helm.disposition.close_reason = None;
    helm.mode = "helm".to_string();
    helm.host.state = "online".to_string();
    helm.activity.state = "quiescent".to_string();
    if let Some(ctrl) = helm.control.as_mut() {
        ctrl.ownership = "owned".to_string();
        ctrl.connection = "connected".to_string();
        ctrl.actions.send_input = SessionActionAvailability::available();
    }
    let caps = build_session_capabilities_json(&facts, &helm);
    assert_eq!(caps["attach_images"], json!(true));
    assert_eq!(caps["composer_enabled"], json!(true));
    assert_eq!(caps["input_mode"], json!("live"));
    assert_eq!(caps["live_control_available"], json!(true));
    assert_eq!(caps["default_input_intent"], json!("auto"));

    let mut console = helm.clone();
    console.mode = "console".to_string();
    if let Some(ctrl) = console.control.as_mut() {
        ctrl.actions.send_input = SessionActionAvailability::unavailable("use_start_turn");
        ctrl.actions.start_turn = SessionActionAvailability::available();
    }
    let caps = build_session_capabilities_json(&facts, &console);
    assert_eq!(caps["attach_images"], json!(true));
    assert_eq!(caps["input_mode"], json!("console"));
    assert_eq!(caps["live_control_available"], json!(false));
    assert_eq!(caps["can_start_turn"], json!(true));

    let mut offline = console.clone();
    offline.host.state = "offline".to_string();
    if let Some(ctrl) = offline.control.as_mut() {
        ctrl.connection = "disconnected".to_string();
        ctrl.actions.start_turn = SessionActionAvailability::unavailable("machine_offline");
    }
    let caps = build_session_capabilities_json(&facts, &offline);
    assert_eq!(caps["attach_images"], json!(false));
    assert_eq!(caps["composer_enabled"], json!(false));
    assert_eq!(caps["input_mode"], json!("offline"));

    let closed = dummy_session_state(false);
    let caps = build_session_capabilities_json(&facts, &closed);
    assert_eq!(caps["attach_images"], json!(false));
    assert_eq!(caps["input_mode"], json!("read_only"));
    assert_eq!(caps["default_input_intent"], json!("none"));

    let unknown_provider = json!({"catalog": {"provider": "not-a-provider"}});
    let caps = build_session_capabilities_json(&unknown_provider, &helm);
    assert_eq!(caps["attach_images"], json!(false));
}

#[test]
fn machine_change_sits_before_the_first_destination_input_only() {
    let facts = json!({
        "catalog": {"continuation_request_id":"move","session_id":"b","continued_from_session_id":"a"},
        "continuation_lineage": {"origin_label":"desktop","parent_origin_label":"laptop"}
    });
    let row = |id: &str| json!({"timestamp":"2026-01-01T12:00:00Z","kind":"event","event":{"input_origin":{"client_request_id":id}}});
    let mut items = vec![row("old"), row("move"), row("later")];
    super::detail::insert_machine_change(&mut items, &facts);
    assert_eq!(items[1]["kind"], "seam");
    assert_eq!(items[1]["origin_label"], "desktop");
    assert_eq!(items[2], row("move"));
    let mut next = vec![row("later")];
    super::detail::insert_machine_change(&mut next, &facts);
    assert_eq!(next.len(), 1);
}
