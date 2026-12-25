use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use base64::engine::general_purpose::{STANDARD as BASE64_STD, URL_SAFE_NO_PAD};
use base64::Engine as _;
use chrono::Utc;
use longhouse_catalog_core::render_projection::SEMANTIC_PROJECTION_VERSION;
use ring::rand::SystemRandom;
use ring::signature::{EcdsaKeyPair, ECDSA_P256_SHA256_FIXED_SIGNING};
use serde_json::{json, Value};
use uuid::Uuid;

use crate::object_store::{encode_render_object_payload, sha256_hex, ImmutableObjectStore};
use crate::AppState;

use super::*;
use crate::auth::AuthConfig;
use crate::context::{HostContext, TenantConfig, TenantContext};
use crate::object_store::{compute_envelope_id, encode_raw_object_payload, EnvelopeRecord};
use ring::signature::{KeyPair, UnparsedPublicKey, ECDSA_P256_SHA256_FIXED};

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "longhouse-projectors-{label}-{}",
            Uuid::new_v4().simple()
        ));
        fs::create_dir_all(&path).unwrap();
        Self { path }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn open_test_tenant(host: Arc<HostContext>, root: &Path, tenant_id: &str) -> TenantContext {
    open_test_tenant_with_projectors(host, root, tenant_id, None)
}

fn open_test_tenant_with_projectors(
    host: Arc<HostContext>,
    root: &Path,
    tenant_id: &str,
    projectors: Option<ProjectorsConfig>,
) -> TenantContext {
    let dir = root.join(tenant_id);
    let objects_root = dir.join("objects-v2");
    let data_dir = dir.join("data");
    fs::create_dir_all(&objects_root).unwrap();
    fs::create_dir_all(&data_dir).unwrap();
    let db_path = dir.join("live.db");
    let search_db_path = dir.join("search.db");

    let mut cfg = TenantConfig::from_cli_and_env(
        Some(db_path),
        None,
        None,
        Some(search_db_path),
        None,
        Some(objects_root),
        Some(format!("boot-{tenant_id}")),
        AuthConfig {
            auth_disabled: true,
            jwt_secret: None,
            default_owner_id: 1,
            control_plane_auth: false,
        },
    )
    .unwrap();
    cfg.tenant_id = tenant_id.to_string();
    cfg.data_dir = data_dir;
    if let Some(projectors) = projectors {
        cfg.projectors = projectors;
    }
    let tenant = TenantContext::open(host, cfg).unwrap();
    let db = rusqlite::Connection::open(dir.join("live.db")).unwrap();
    db.execute(
        "INSERT OR IGNORE INTO users (id, email, is_active) VALUES (1, 'test@example.com', 1)",
        [],
    )
    .unwrap();
    tenant
}

async fn start_title_relay(
    response: Value,
    status: axum::http::StatusCode,
) -> (String, tokio::task::JoinHandle<()>) {
    let app = axum::Router::new().fallback(move || {
        let body = response.clone();
        async move { (status, axum::Json(body)) }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://{addr}"), handle)
}

async fn create_console_prompt(
    state: &AppState,
    session_id: Uuid,
    provider: &str,
    prompt: &str,
    created_at: chrono::DateTime<Utc>,
    extra_session: Option<Value>,
) {
    let thread_id = Uuid::new_v4().to_string();
    let mut session = json!({
        "session_id": session_id.to_string(),
        "thread_id": thread_id,
        "owner_id": 1,
        "provider": provider,
        "device_id": "test-mac",
        "machine_name": "test-mac",
        "cwd": "/work/longhouse",
        "project": "zeta",
        "launch_actor": "user",
        "launch_surface": "web",
        "started_at": created_at.to_rfc3339(),
    });
    if let Some(Value::Object(extra)) = extra_session {
        let map = session.as_object_mut().unwrap();
        for (key, value) in extra {
            map.insert(key, value);
        }
    }
    let created = state
        .catalog
        .call(
            "session.console.create.v2",
            json!({ "session": session }),
        )
        .await
        .unwrap();
    assert_eq!(created["created"], true, "console session create: {created}");
    let turned = state
        .catalog
        .call(
            "session.console.turn.enqueue.v2",
            json!({
                "turn": {
                    "session_id": session_id.to_string(),
                    "owner_id": 1,
                    "message": prompt,
                    "client_request_id": format!("req-{}", Uuid::new_v4()),
                    "created_at": created_at.to_rfc3339(),
                }
            }),
        )
        .await
        .unwrap();
    assert_eq!(turned["found"], true, "console turn enqueue: {turned}");
    assert_eq!(turned["created"], true, "console turn enqueue: {turned}");
}

async fn title_candidate_ids(state: &AppState, limit: i64) -> Vec<String> {
    let candidates = state
        .catalog
        .call(
            "storage.session.title.candidates.v2",
            json!({ "limit": limit }),
        )
        .await
        .unwrap();
    candidates["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|item| item.get("session_id").and_then(Value::as_str))
        .map(str::to_string)
        .collect()
}

fn active_loops_test_config() -> ProjectorsConfig {
    ProjectorsConfig {
        testing: false,
        search_projector_enabled: true,
        semantic_projector_enabled: true,
        render_reclaim_enabled: true,
        render_reclaim_start_delay_secs: 3_600,
        titles_reconciler_enabled: true,
        storage_telemetry_enabled: true,
        storage_telemetry_interval_secs: 60,
        io_ledger_enabled: true,
        io_ledger_boot_quiet_secs: 3_600,
        speed_ledger_enabled: true,
        event_loop_lag_interval_ms: 20,
        idle_poll_ms: 50,
        ..ProjectorsConfig::default()
    }
}

pub(crate) async fn seed_storage_v2_session_with_render(
    state: &AppState,
    session_id: Uuid,
    first_user_text: &str,
    assistant_text: &str,
) -> (String, String) {
    let store = ImmutableObjectStore::new(state.objects_root.clone());
    let epoch = Uuid::new_v4();
    let generation = Uuid::new_v4();
    let raw_line = format!(
        "{{\"type\":\"user\",\"message\":{{\"role\":\"user\",\"content\":{}}}}}\n",
        serde_json::to_string(first_user_text).unwrap()
    );
    let raw_bytes = raw_line.into_bytes();
    let range_end = raw_bytes.len() as u64;
    let records = vec![EnvelopeRecord {
        ordinal: 0,
        source_position: 0,
        data: raw_bytes.clone(),
    }];
    let envelope_id = compute_envelope_id(
        &state.lifecycle.tenant_id,
        "test-mac",
        "codex",
        "src/test-session.jsonl",
        epoch,
        "byte_offset",
        0,
        range_end,
        &records,
    )
    .unwrap();
    let raw_spec = json!({
        "tenant_id": state.lifecycle.tenant_id,
        "machine_id": "test-mac",
        "session_id": session_id.to_string(),
        "provider": "codex",
        "opaque_source_id": "src/test-session.jsonl",
        "source_epoch": epoch.to_string(),
        "range_kind": "byte_offset",
        "range_start": 0,
        "range_end": range_end,
        "envelope_id": envelope_id,
    });
    let raw_payload = encode_raw_object_payload(&raw_spec, &records).unwrap();
    let sealed_raw = store
        .seal_raw_object(&state.lifecycle.tenant_id, &envelope_id, &raw_payload)
        .unwrap();

    let now_us = Utc::now().timestamp_micros();
    let render_spec_val = json!({
        "format_version": 3,
        "session_id": session_id.to_string(),
        "render_generation": generation.to_string(),
        "parser_revision": "engine-parser-v5",
        "ordering_revision": "order-v1",
        "machine_id": "test-mac",
        "provider": "codex",
        "opaque_source_id": "src/test-session.jsonl",
        "source_epoch": epoch.to_string(),
        "source_envelope_id": envelope_id,
        "records": [
            {
                "event_id": "ev-1",
                "order_time_us": now_us,
                "source_position": 0,
                "event_subordinal": 0,
                "role": "user",
                "content_text": first_user_text,
                "raw_record_ordinal": 0,
                "interaction_kind": "durable_user_message"
            },
            {
                "event_id": "ev-2",
                "order_time_us": now_us + 1000,
                "source_position": 0,
                "event_subordinal": 1,
                "role": "assistant",
                "content_text": assistant_text,
                "raw_record_ordinal": 0
            }
        ]
    });
    let render_payload = encode_render_object_payload(&render_spec_val).unwrap();
    let sealed_render = store
        .seal_render_object(&state.lifecycle.tenant_id, &envelope_id, &render_payload)
        .unwrap();

    let first_ok = serde_json::to_string(&json!([
        now_us,
        "test-mac",
        "codex",
        "src/test-session.jsonl",
        epoch.to_string(),
        0,
        0
    ]))
    .unwrap();
    let last_ok = serde_json::to_string(&json!([
        now_us + 1000,
        "test-mac",
        "codex",
        "src/test-session.jsonl",
        epoch.to_string(),
        0,
        1
    ]))
    .unwrap();

    let commit = state
        .catalog
        .call(
            "storage.raw_object.commit.v2",
            json!({
                "protocol_version": 2,
                "ingest_lane": "live",
                "tenant_id": state.lifecycle.tenant_id,
                "owner_id": "1",
                "session_id": session_id.to_string(),
                "machine_id": "test-mac",
                "provider": "codex",
                "opaque_source_id": "src/test-session.jsonl",
                "source_epoch": epoch.to_string(),
                "predecessor_source_epoch": Value::Null,
                "epoch_opened_at": Utc::now().to_rfc3339(),
                "range_kind": "byte_offset",
                "range_start": 0,
                "range_end": range_end,
                "record_hashes": [sha256_hex(&raw_bytes)],
                "envelope_id": envelope_id,
                "object_hash": sealed_raw.object_hash,
                "payload_hash": sealed_raw.payload_hash,
                "compressed_hash": sealed_raw.object_hash,
                "object_path": sealed_raw.object_path,
                "uncompressed_size": sealed_raw.uncompressed_bytes,
                "compressed_size": sealed_raw.compressed_bytes,
                "provenance_kind": "native",
                "render_state": "ready",
                "media_refs": [],
                "projectors": ["search-v2"],
                "render_manifest": {
                    "generation_id": generation.to_string(),
                    "parser_revision": "engine-parser-v5",
                    "ordering_revision": "order-v1",
                    "object_id": sealed_render.object_hash,
                    "object_hash": sealed_render.object_hash,
                    "payload_hash": sealed_render.payload_hash,
                    "object_path": sealed_render.object_path,
                    "uncompressed_size": sealed_render.uncompressed_bytes,
                    "compressed_size": sealed_render.compressed_bytes,
                    "event_count": 2,
                    "first_order_key": first_ok,
                    "last_order_key": last_ok,
                    "user_messages": 1,
                    "assistant_messages": 1,
                    "tool_calls": 0,
                    "abandoned_events": 0,
                    "first_user_message_preview": first_user_text,
                    "first_user_message_title_source": first_user_text,
                    "last_visible_text_preview": assistant_text,
                    "semantic_projection_version": SEMANTIC_PROJECTION_VERSION,
                    "render_source": "laptop",
                    "user_turns": [{
                        "event_id": "ev-1",
                        "order_key": [now_us, "test-mac", "codex", "src/test-session.jsonl", epoch.to_string(), 0, 0],
                        "parent_uuid": Value::Null,
                        "branch_kind": Value::Null,
                        "turn": true,
                        "preview": first_user_text
                    }]
                },
                "session_facts": {
                    "environment": "production",
                    "project": "longhouse-test",
                    "cwd": "/work/longhouse",
                    "git_repo": Value::Null,
                    "git_branch": "main",
                    "started_at": Utc::now().to_rfc3339(),
                    "last_activity_at": Utc::now().to_rfc3339(),
                    "ended_at": Value::Null,
                    "origin_kind": "managed",
                    "hidden_from_default_timeline": false,
                    "launch_actor": "user",
                    "launch_surface": "cli",
                },
                "conversation_resets": [],
                "provider_facts": [],
                "sealed_at": Utc::now().to_rfc3339(),
            }),
        )
        .await
        .unwrap();
    assert_eq!(commit.get("created").and_then(Value::as_bool), Some(true));
    (sealed_render.object_path, sealed_render.object_hash)
}

/// Commit one Claude user line as the next render object of `generation`,
/// unsettled (semantic version 0) the way live ingest lands it. Returns the
/// commit's revision.
async fn commit_claude_render_object(
    state: &AppState,
    session_id: Uuid,
    epoch: Uuid,
    generation: Uuid,
    range_start: u64,
    user_text: &str,
) -> (i64, u64) {
    let (revision, range_end, _) = commit_claude_line(
        state,
        session_id,
        epoch,
        Some(generation),
        range_start,
        user_text,
    )
    .await;
    (revision, range_end)
}

/// Commit one Claude user line, rendered into `generation` or, without one,
/// raw-only with a capture witness: what ingest lands when it could not render
/// the envelope inline. Returns the revision, the range end and the envelope id.
async fn commit_claude_line(
    state: &AppState,
    session_id: Uuid,
    epoch: Uuid,
    generation: Option<Uuid>,
    range_start: u64,
    user_text: &str,
) -> (i64, u64, String) {
    commit_claude_chunk(
        state,
        session_id,
        epoch,
        generation.map(|id| (id, "engine-parser-v5")),
        range_start,
        Some(user_text),
        false,
    )
    .await
}

async fn commit_claude_chunk(
    state: &AppState,
    session_id: Uuid,
    epoch: Uuid,
    generation: Option<(Uuid, &str)>,
    range_start: u64,
    user_text: Option<&str>,
    keep_witness: bool,
) -> (i64, u64, String) {
    let store = ImmutableObjectStore::new(state.objects_root.clone());
    let source = "src/claude-session.jsonl";
    let raw_bytes = if user_text.is_none() {
        b"{\"type\":\"metadata\"}\n".to_vec()
    } else {
        format!(
            "{{\"type\":\"user\",\"message\":{{\"role\":\"user\",\"content\":{}}}}}\n",
            serde_json::to_string(&user_text).unwrap()
        )
        .into_bytes()
    };
    let range_end = range_start + raw_bytes.len() as u64;
    let records = vec![EnvelopeRecord {
        ordinal: 0,
        source_position: range_start,
        data: raw_bytes.clone(),
    }];
    let envelope_id = compute_envelope_id(
        &state.lifecycle.tenant_id,
        "test-mac",
        "claude",
        source,
        epoch,
        "byte_offset",
        range_start,
        range_end,
        &records,
    )
    .unwrap();
    let raw_payload = encode_raw_object_payload(
        &json!({
            "tenant_id": state.lifecycle.tenant_id,
            "machine_id": "test-mac",
            "session_id": session_id.to_string(),
            "provider": "claude",
            "opaque_source_id": source,
            "source_epoch": epoch.to_string(),
            "range_kind": "byte_offset",
            "range_start": range_start,
            "range_end": range_end,
            "envelope_id": envelope_id,
        }),
        &records,
    )
    .unwrap();
    let sealed_raw = store
        .seal_raw_object(&state.lifecycle.tenant_id, &envelope_id, &raw_payload)
        .unwrap();
    let order_us = Utc::now().timestamp_micros();
    let order_key = json!([
        order_us,
        "test-mac",
        "claude",
        source,
        epoch.to_string(),
        range_start,
        0
    ]);
    let mut commit = json!({
        "protocol_version": 2,
        "ingest_lane": "live",
        "tenant_id": state.lifecycle.tenant_id,
        "owner_id": "1",
        "session_id": session_id.to_string(),
        "machine_id": "test-mac",
        "provider": "claude",
        "opaque_source_id": source,
        "source_epoch": epoch.to_string(),
        "predecessor_source_epoch": Value::Null,
        // Every commit in one epoch names the same opening.
        "epoch_opened_at": "2026-01-01T00:00:00Z",
        "range_kind": "byte_offset",
        "range_start": range_start,
        "range_end": range_end,
        "record_hashes": [sha256_hex(&raw_bytes)],
        "envelope_id": envelope_id,
        "object_hash": sealed_raw.object_hash,
        "payload_hash": sealed_raw.payload_hash,
        "compressed_hash": sealed_raw.object_hash,
        "object_path": sealed_raw.object_path,
        "uncompressed_size": sealed_raw.uncompressed_bytes,
        "compressed_size": sealed_raw.compressed_bytes,
        "provenance_kind": "native",
        "render_state": "pending",
        "media_refs": [],
        "projectors": ["render-v2"],
        "render_manifest": Value::Null,
        "session_facts": {
            "environment": "production",
            "project": "longhouse-test",
            "cwd": "/work/longhouse",
            "git_repo": Value::Null,
            "git_branch": "main",
            "started_at": Utc::now().to_rfc3339(),
            "last_activity_at": Utc::now().to_rfc3339(),
            "ended_at": Value::Null,
            "origin_kind": "managed",
            "hidden_from_default_timeline": false,
            "launch_actor": "user",
            "launch_surface": "cli",
        },
        "conversation_resets": [],
        "provider_facts": [{
            "kind": "capture.witness",
            "at": Utc::now().to_rfc3339(),
            "source_position": range_start,
            "payload": {},
        }],
        "sealed_at": Utc::now().to_rfc3339(),
    });
    let Some((generation, parser)) = generation else {
        return finish_claude_commit(state, commit, range_end, envelope_id).await;
    };
    let mut spec = json!({
        "format_version": 3,
        "session_id": session_id.to_string(),
        "render_generation": generation.to_string(),
        "parser_revision": parser,
        "ordering_revision": "order-v1",
        "machine_id": "test-mac",
        "provider": "claude",
        "opaque_source_id": source,
        "source_epoch": epoch.to_string(),
        "source_envelope_id": envelope_id,
        "records": [{
            "event_id": format!("ev-{range_start}"),
            "order_time_us": order_us,
            "source_position": range_start,
            "event_subordinal": 0,
            "role": "user",
            "content_text": user_text,
            "raw_record_ordinal": 0,
            "interaction_kind": "durable_user_message"
        }]
    });
    if user_text.is_none() {
        spec["records"] = json!([]);
    }
    let render_payload = encode_render_object_payload(&spec).unwrap();
    let sealed_render = store
        .seal_render_object(&state.lifecycle.tenant_id, &envelope_id, &render_payload)
        .unwrap();
    let order_key_text = serde_json::to_string(&order_key).unwrap();
    commit["render_state"] = json!("ready");
    commit["projectors"] = json!(["semantic-v2"]);
    if !keep_witness {
        commit["provider_facts"] = json!([]);
    }
    commit["render_manifest"] = json!({
        "generation_id": generation.to_string(),
        "parser_revision": parser,
        "ordering_revision": "order-v1",
        "object_id": sealed_render.object_hash,
        "object_hash": sealed_render.object_hash,
        "payload_hash": sealed_render.payload_hash,
        "object_path": sealed_render.object_path,
        "uncompressed_size": sealed_render.uncompressed_bytes,
        "compressed_size": sealed_render.compressed_bytes,
        "event_count": u64::from(user_text.is_some()),
        "first_order_key": user_text.map(|_| &order_key_text),
        "last_order_key": user_text.map(|_| &order_key_text),
        "user_messages": u64::from(user_text.is_some()),
        "assistant_messages": 0,
        "tool_calls": 0,
        "abandoned_events": 0,
        "first_user_message_preview": user_text,
        "first_user_message_title_source": user_text,
        "last_visible_text_preview": user_text,
        "semantic_projection_version": 0,
        "render_source": "laptop",
        "user_turns": user_text.map(|text| vec![json!({
            "event_id": format!("ev-{range_start}"), "turn": true, "order_key": order_key,
            "parent_uuid":null, "branch_kind":null, "preview":text,
        })]).unwrap_or_default(),
    });
    finish_claude_commit(state, commit, range_end, envelope_id).await
}

async fn finish_claude_commit(
    state: &AppState,
    params: Value,
    range_end: u64,
    envelope_id: String,
) -> (i64, u64, String) {
    let commit = state
        .catalog
        .call("storage.raw_object.commit.v2", params)
        .await
        .unwrap();
    assert_eq!(
        commit.get("created").and_then(Value::as_bool),
        Some(true),
        "{commit}"
    );
    let revision = commit["commit_seq"]
        .as_str()
        .and_then(|seq| seq.parse().ok())
        .or_else(|| commit["commit_seq"].as_i64())
        .unwrap_or_else(|| panic!("raw commit reported no commit_seq: {commit}"));
    (revision, range_end, envelope_id)
}

async fn session_semantic_version(state: &AppState, session_id: Uuid) -> i64 {
    let read = state
        .catalog
        .call(
            "storage.session.projector.read.v2",
            json!({"session_id": session_id.to_string()}),
        )
        .await
        .unwrap();
    read["session"]["semantic_projection_version"]
        .as_i64()
        .unwrap_or(0)
}

/// A turn that just arrived is in the turn index before the semantic projector
/// settles its object: the route decodes the object itself instead of
/// answering 503 while the projector catches up.
#[tokio::test]
async fn the_turn_index_lists_a_turn_the_semantic_projector_has_not_settled() {
    let dir = TempDir::new("turn-index-unsettled");
    let host = Arc::new(HostContext::from_env().unwrap());
    let tenant = open_test_tenant(host, &dir.path, "turn-index-unsettled");
    let state = tenant.app_state();
    let session_id = Uuid::new_v4();
    let (epoch, generation) = (Uuid::new_v4(), Uuid::new_v4());
    let (_, end) =
        commit_claude_render_object(&state, session_id, epoch, generation, 0, "first").await;
    assert_eq!(step_semantic_v2_once(&state, 10).await.unwrap(), 1);
    commit_claude_render_object(&state, session_id, epoch, generation, end, "second").await;

    let query = crate::routes_read::TurnIndexQuery {
        branch_mode: None,
        limit: None,
    };
    let response =
        crate::routes_read::turn_index_impl(state.clone(), 1, session_id.to_string(), query).await;
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let body: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(status, axum::http::StatusCode::OK, "{body}");
    let previews: Vec<&str> = body["turns"]
        .as_array()
        .unwrap()
        .iter()
        .map(|turn| turn["preview"].as_str().unwrap())
        .collect();
    assert_eq!(previews, ["first", "second"]);
    assert!(body["objects_decoded"].as_u64().unwrap() >= 1, "{body}");
    tenant.shutdown();
}

/// A tenant with the render shadow and host render on (its boot quiet period
/// long enough that only the test steps it), whose normalizer is the script
/// `write_fake_normalizer` puts in `dir`.
fn open_shadow_tenant(dir: &TempDir, label: &str) -> TenantContext {
    let host = Arc::new(
        HostContext::new(crate::context::HostContextConfig {
            normalizer: crate::normalizer_pool::NormalizerPoolConfig {
                binary_path: Some(dir.path.join("normalizer.sh")),
                ..Default::default()
            },
            ..crate::context::HostContextConfig::from_env()
        })
        .unwrap(),
    );
    let projectors = ProjectorsConfig {
        render_shadow_enabled: true,
        host_render_enabled: true,
        render_shadow_boot_quiet_secs: 3_600,
        ..ProjectorsConfig::default()
    };
    open_test_tenant_with_projectors(host, &dir.path, label, Some(projectors))
}

/// A normalizer that answers an epoch request with `epoch_answer`, one line
/// each, and anything else (the revision probe) with its revision.
fn write_fake_normalizer(dir: &TempDir, epoch_answer: &[Value]) {
    let line = |value: &Value| format!("printf '%s\\n' '{value}'");
    let epoch_answer: Vec<String> = epoch_answer.iter().map(line).collect();
    let epoch_answer = epoch_answer.join("\n      ");
    let probe_answer = line(
        &json!({"id": null, "error": "bad request", "done": true, "revision": "engine-parser-v5+test"}),
    );
    let normalizer = dir.path.join("normalizer.sh");
    fs::write(
        &normalizer,
        format!(
            "#!/bin/sh\nwhile IFS= read -r line; do\n  case \"$line\" in\n    *'\"provider\":'*)\n      {epoch_answer}\n      ;;\n    *)\n      {probe_answer}\n      ;;\n  esac\ndone\n"
        ),
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(&normalizer, fs::Permissions::from_mode(0o755)).unwrap();
}

#[tokio::test]
async fn transcript_continuity_retries_a_checked_empty_chunk_and_promotes_the_complete_history() {
    let label = "empty-chunk-upgrade";
    let dir = TempDir::new(label);
    let tenant = open_shadow_tenant(&dir, label);
    let state = tenant.app_state();
    let sid = Uuid::new_v4();
    let epoch = Uuid::new_v4();
    let old = (Uuid::new_v4(), "engine-parser-v4");
    let new = Uuid::new_v4();
    let (_, second, empty) =
        commit_claude_chunk(&state, sid, epoch, Some(old), 0, None, true).await;
    let (_, end, _) =
        commit_claude_chunk(&state, sid, epoch, Some(old), second, Some("first"), true).await;
    let (_, next, _) = commit_claude_chunk(
        &state,
        sid,
        epoch,
        Some((new, "engine-parser-v5")),
        end,
        Some("second"),
        true,
    )
    .await;
    let gen = json!({"generation_id":new.to_string(), "parser_revision":"engine-parser-v5","ordering_revision":"order-v1"});
    let rev = "engine-parser-v5+test";
    write_fake_normalizer(
        &dir,
        &[
            json!({"id":"ep","begin":true,"revision":rev,"generation":gen}),
            json!({"envelope":{"range_start":0,"render":{"records":[]}}}),
            json!({"envelope":{"range_start":second,"render":{"records":[{
              "event_id":format!("ev-{second}"),"order_time_us":100,"source_position":second,
              "event_subordinal":0,"role":"user","content_text":"first","interaction_kind":"durable_user_message"
            }]}}}),
            json!({"envelope":{"range_start":end,"render":{"records":[{
              "event_id":format!("ev-{end}"),"order_time_us":200,"source_position":end,
              "event_subordinal":0,"role":"user","content_text":"second","interaction_kind":"durable_user_message"
            }]}}}),
            json!({"id":"ep","done":true,"revision":rev,"generation":gen,"envelope_count":3}),
        ],
    );
    let db = rusqlite::Connection::open(dir.path.join(label).join("live.db")).unwrap();
    let receipts = || {
        state.catalog.call(
            "session.input.recent.list.v2",
            json!({"session_id":sid.to_string()}),
        )
    };
    let health = || {
        state
            .catalog
            .call("storage.health.v2", json!({"owner_id":"1"}))
    };
    let long_ago = (Utc::now() - chrono::Duration::hours(3))
        .format("%Y-%m-%d %H:%M:%S%.6f")
        .to_string();
    db.execute(
        "INSERT INTO live_session_input_receipts
         (id, owner_id, session_id, provider, text, intent, status, client_request_id,
          durable_event_id, origin, created_at, updated_at)
         VALUES ('receipt-1', 1, ?1, 'claude', 'second', 'auto', 'delivered',
                 'phone-send-1', ?2, 'user', ?3, ?3)",
        rusqlite::params![sid.to_string(), format!("ev-{end}"), long_ago],
    )
    .unwrap();
    let inputs = receipts().await.unwrap();
    assert_eq!(inputs["receipts"][0]["text"], "second", "{inputs}");
    assert!(inputs["receipts"][0]["durable_event_id"].is_null());
    db.execute(
        "UPDATE live_session_input_receipts SET updated_at=CURRENT_TIMESTAMP",
        [],
    )
    .unwrap();
    let inputs = receipts().await.unwrap();
    assert_eq!(inputs["receipts"][0]["text"], "second", "{inputs}");
    assert!(inputs["receipts"][0]["durable_event_id"].is_null());
    // Normal brief rebuilds stay quiet. A long-lived gap must surface before a user notices.
    assert_eq!(health().await.unwrap()["fidelity_anomalies"], json!([]));
    db.execute(
        "UPDATE render_objects SET created_at=?1 WHERE session_id=?2",
        rusqlite::params![long_ago, sid.to_string()],
    )
    .unwrap();
    let stalled = health().await.unwrap();
    assert_eq!(stalled["fidelity_canary_observed"], 1);
    assert_eq!(
        stalled["fidelity_anomalies"][0]["kind"],
        "missing_served_messages"
    );
    assert_eq!(stalled["fidelity_anomalies"][0]["count"], 1);
    assert_eq!(
        state
            .catalog
            .call("storage.health.v2", json!({"owner_id":"2"}))
            .await
            .unwrap()["fidelity_canary_observed"],
        0
    );
    // The old worker marked an empty envelope checked at the new revision, without sealing it.
    db.execute(
        "INSERT INTO render_shadow_envelopes (envelope_id,session_id,provider,source_epoch, \
         range_start,outcome,normalizer_revision,checked_at) \
         VALUES (?1,?2,'claude',?3,0,'revision_skew',?4,'2000-01-01')",
        rusqlite::params![empty, sid.to_string(), epoch.to_string(), rev],
    )
    .unwrap();
    let mut backoff = std::collections::HashMap::new();
    assert_eq!(
        step_render_shadow_once(&state, &mut backoff).await.unwrap(),
        1
    );
    let served = || {
        db.query_row(
            "SELECT current_render_generation, user_messages FROM sessions WHERE session_id=?1",
            [sid.to_string()],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
        )
        .unwrap()
    };
    let outcomes = db
        .prepare("SELECT outcome,detail FROM render_shadow_envelopes ORDER BY range_start")
        .unwrap()
        .query_map([], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
        })
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(served(), (new.to_string(), 2), "{outcomes:?}");
    assert_eq!(health().await.unwrap()["fidelity_anomalies"], json!([]));
    assert_eq!(
        receipts().await.unwrap()["receipts"][0]["durable_event_id"],
        format!("ev-{end}")
    );
    let link: String = db
        .query_row(
            "SELECT durable_event_id FROM live_session_input_receipts",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(link, format!("ev-{end}"));
    commit_claude_line(&state, sid, epoch, Some(new), next, "third").await;
    assert_eq!(served(), (new.to_string(), 3));

    // A stale pending render calls local commands user messages. The current
    // semantic index accounts for each event but marks it as a non-turn.
    db.execute(
        "UPDATE render_generations SET state='pending' WHERE generation_id=?1",
        [old.0.to_string()],
    )
    .unwrap();
    let current_source = "generation_id=?1 AND source_envelope_id IN
        (SELECT source_envelope_id FROM render_objects WHERE generation_id=?2 AND user_messages>0)";
    db.execute(
        &format!(
            "UPDATE render_objects SET user_messages=0,
        user_turns=json_array(json_object('turn',json('false'))) WHERE {current_source}"
        ),
        rusqlite::params![new.to_string(), old.0.to_string()],
    )
    .unwrap();
    assert_eq!(health().await.unwrap()["fidelity_anomalies"], json!([]));
    db.execute(
        &format!("UPDATE render_objects SET user_turns=NULL WHERE {current_source}"),
        rusqlite::params![new.to_string(), old.0.to_string()],
    )
    .unwrap();
    assert_eq!(health().await.unwrap()["fidelity_anomalies"][0]["count"], 1);
    tenant.shutdown();
}

#[tokio::test]
async fn transcript_continuity_withheld_rebuild_cannot_discard_a_served_message() {
    let label = "withheld-upgrade";
    let dir = TempDir::new(label);
    let tenant = open_shadow_tenant(&dir, label);
    let state = tenant.app_state();
    let sid = Uuid::new_v4();
    let epoch = Uuid::new_v4();
    let old = (Uuid::new_v4(), "engine-parser-v4");
    let (_, end, _) =
        commit_claude_chunk(&state, sid, epoch, Some(old), 0, Some("first"), true).await;
    commit_claude_line(&state, sid, epoch, None, end, "second").await;
    let gen = json!({"generation_id":Uuid::new_v4().to_string(), "parser_revision":"engine-parser-v5","ordering_revision":"order-v1"});
    let rev = "engine-parser-v5+test";
    write_fake_normalizer(
        &dir,
        &[
            json!({"id":"ep","begin":true,"revision":rev,"generation":gen}),
            json!({"envelope":{"range_start":0,"render":{"withheld":true,"records":[]}}}),
            json!({"envelope":{"range_start":end,"render":{"withheld":true,"records":[]}}}),
            json!({"id":"ep","done":true,"revision":rev,"generation":gen,"envelope_count":2}),
        ],
    );
    let mut backoff = std::collections::HashMap::new();
    assert_eq!(
        step_render_shadow_once(&state, &mut backoff).await.unwrap(),
        1
    );
    let db = rusqlite::Connection::open(dir.path.join(label).join("live.db")).unwrap();
    let outcomes = db
        .prepare("SELECT outcome FROM render_shadow_envelopes ORDER BY range_start")
        .unwrap()
        .query_map([], |r| r.get::<_, String>(0))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(outcomes, ["error", "raw_only"]);
    let current: String = db
        .query_row(
            "SELECT current_render_generation FROM sessions WHERE session_id=?1",
            [sid.to_string()],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(current, old.0.to_string());
    tenant.shutdown();
}

struct RawOnlyShadowFixture {
    // Declared before `dir`, so the tenant closes before its directory goes.
    tenant: TenantContext,
    dir: TempDir,
    session_id: Uuid,
    served: Uuid,
    raw_only: String,
}

/// A Claude session whose second envelope landed raw-only, and a normalizer
/// that renders that envelope into `answered` (the generation it names for
/// the session). Nothing has swept it yet.
async fn raw_only_shadow_fixture(
    label: &str,
    answered: impl FnOnce(Uuid) -> Uuid,
) -> RawOnlyShadowFixture {
    let dir = TempDir::new(label);
    let tenant = open_shadow_tenant(&dir, label);
    let state = tenant.app_state();
    let session_id = Uuid::new_v4();
    let (epoch, served) = (Uuid::new_v4(), Uuid::new_v4());
    let (_, end, _) = commit_claude_line(&state, session_id, epoch, Some(served), 0, "first").await;
    let (_, _, raw_only) = commit_claude_line(&state, session_id, epoch, None, end, "second").await;

    let generation = json!({
        "generation_id": answered(served).to_string(),
        "parser_revision": "engine-parser-v5",
        "ordering_revision": "order-v1",
    });
    write_fake_normalizer(
        &dir,
        &[
            json!({"id": "ep", "begin": true, "revision": "engine-parser-v5+test", "generation": generation}),
            json!({"envelope": {"range_start": 0, "render": {"records": []}}}),
            json!({"envelope": {"range_start": end, "render": {"records": [{
                "event_id": "ev-second",
                "order_time_us": Utc::now().timestamp_micros(),
                "source_position": end,
                "event_subordinal": 0,
                "role": "user",
                "content_text": "second",
                "interaction_kind": "durable_user_message",
            }], "facts": [{
                "kind": "tool.executed",
                "at": "2026-12-20T12:00:02Z",
                "source_position": end,
                "payload": {"command": "make test", "started_at_ms": 1},
            }]}}}),
            json!({"id": "ep", "envelope_count": 2, "elapsed_us": 1, "done": true, "revision": "engine-parser-v5+test", "generation": generation}),
        ],
    );

    RawOnlyShadowFixture {
        tenant,
        dir,
        session_id,
        served,
        raw_only,
    }
}

/// The fixture above, swept once by the render shadow. Returns the tenant
/// directory, the generation the timeline serves and the raw-only envelope.
async fn shadow_a_raw_only_envelope(
    label: &str,
    answered: impl FnOnce(Uuid) -> Uuid,
) -> (TempDir, Uuid, String) {
    let fixture = raw_only_shadow_fixture(label, answered).await;
    let state = fixture.tenant.app_state();
    let mut backoff = std::collections::HashMap::new();
    assert_eq!(
        step_render_shadow_once(&state, &mut backoff).await.unwrap(),
        1
    );
    fixture.tenant.shutdown();
    (fixture.dir, fixture.served, fixture.raw_only)
}

/// A session ingest asks for is swept ahead of the candidate list, which
/// skips a session checked in the last half hour. After a normalizer revision
/// change that is what keeps new turns on the timeline: they wait in a
/// generation the shadow must fill before it can be served.
#[tokio::test]
async fn the_render_shadow_takes_a_session_ingest_asks_for_ahead_of_its_sweep() {
    let fixture = raw_only_shadow_fixture("render-shadow-urgent", |served| served).await;
    let state = fixture.tenant.app_state();
    let mut backoff = std::collections::HashMap::new();
    assert_eq!(
        step_render_shadow_once(&state, &mut backoff).await.unwrap(),
        1
    );
    assert_eq!(
        step_render_shadow_once(&state, &mut backoff).await.unwrap(),
        0,
        "a session swept a moment ago is not listed again"
    );
    state
        .projectors
        .request_render_shadow(&fixture.session_id.to_string());
    assert_eq!(
        step_render_shadow_once(&state, &mut backoff).await.unwrap(),
        1
    );
    fixture.tenant.shutdown();
}

/// One source can hold envelopes from before and after the capture witness.
/// The old ones can never be rebuilt: calling that an error had the shadow
/// parse the whole session again every half hour.
#[tokio::test]
async fn an_envelope_without_a_witness_is_settled_beside_one_that_has_it() {
    let label = "render-shadow-mixed-witness";
    let (dir, _, _) = shadow_a_raw_only_envelope(label, |served| served).await;
    let db = rusqlite::Connection::open(dir.path.join(label).join("live.db")).unwrap();
    let outcomes: Vec<String> = db
        .prepare("SELECT outcome FROM render_shadow_envelopes ORDER BY range_start")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(outcomes, ["no_witness", "host_rendered"]);
}

/// An envelope ingest could not render inline (its media was not readable yet)
/// lands raw-only, and the render shadow renders it later. That render joins
/// the generation the timeline serves, so the envelope's events show up; it
/// does not start a generation of its own that can never be promoted.
#[tokio::test]
async fn an_envelope_the_render_shadow_renders_joins_the_generation_the_timeline_serves() {
    let label = "render-shadow-joins";
    let (dir, served, raw_only) = shadow_a_raw_only_envelope(label, |served| served).await;
    let db = rusqlite::Connection::open(dir.path.join(label).join("live.db")).unwrap();
    let generations: Vec<(String, String)> = db
        .prepare("SELECT generation_id, state FROM render_generations ORDER BY generation_id")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(generations, [(served.to_string(), "current".to_string())]);
    let rendered_into: String = db
        .query_row(
            "SELECT generation_id FROM render_objects \
             WHERE source_envelope_id = ?1 AND retired_at IS NULL",
            [&raw_only],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(rendered_into, served.to_string());
    // A fact a newer parser finds in stored bytes is saved with the render.
    let command: String = db
        .query_row(
            "SELECT json_extract(payload_json, '$.command') FROM session_provider_facts \
             WHERE kind = 'tool.executed'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(command, "make test");
}

/// A host render the catalog refuses is not served, so the shadow records the
/// envelope as an error for the next sweep instead of as rendered.
#[tokio::test]
async fn a_host_render_the_catalog_refuses_is_recorded_for_another_try() {
    let label = "render-shadow-refused";
    // Another generation id under the served generation's revisions: the
    // catalog holds one generation per session and revision, so it refuses.
    let (dir, _, raw_only) = shadow_a_raw_only_envelope(label, |_| Uuid::new_v4()).await;
    let db = rusqlite::Connection::open(dir.path.join(label).join("live.db")).unwrap();
    let outcome: String = db
        .query_row(
            "SELECT outcome FROM render_shadow_envelopes WHERE envelope_id = ?1",
            [&raw_only],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(outcome, "error");
}

/// The host cannot render an envelope shipped without a capture witness, so
/// one sweep that records it settles the session until the normalizer
/// revision changes. Listing it again would spin the shadow on it every two
/// seconds: a pass with nothing to do writes no row, so no cooldown starts.
#[tokio::test]
async fn a_session_the_shadow_found_no_witness_in_is_not_swept_again() {
    let label = "render-shadow-no-witness";
    let dir = TempDir::new(label);
    write_fake_normalizer(
        &dir,
        &[
            json!({"id": "ep", "error": "no epoch expected", "done": true, "revision": "engine-parser-v5+test"}),
        ],
    );
    let tenant = open_shadow_tenant(&dir, label);
    let state = tenant.app_state();
    let session_id = Uuid::new_v4();
    let (epoch, served) = (Uuid::new_v4(), Uuid::new_v4());
    commit_claude_line(&state, session_id, epoch, Some(served), 0, "first").await;

    let mut backoff = std::collections::HashMap::new();
    assert_eq!(
        step_render_shadow_once(&state, &mut backoff).await.unwrap(),
        1
    );
    let db = rusqlite::Connection::open(dir.path.join(label).join("live.db")).unwrap();
    let recorded: (String, Option<String>) = db
        .query_row(
            "SELECT outcome, detail FROM render_shadow_envelopes WHERE session_id = ?1",
            [session_id.to_string()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(recorded, ("no_witness".to_string(), None));

    // Past the half-hour cooldown a sweep gives every session.
    db.execute(
        "UPDATE render_shadow_envelopes SET checked_at = '2000-01-01 00:00:00'",
        [],
    )
    .unwrap();
    assert_eq!(
        step_render_shadow_once(&state, &mut backoff).await.unwrap(),
        0,
        "a session with nothing left to render is not listed again"
    );
    tenant.shutdown();
}

/// A settled Claude session reads as current, so the projector does not list
/// its objects again, and an object that lands after a claim's snapshot is the
/// next claim's work, not a failed repair.
#[tokio::test]
async fn semantic_repair_settles_to_the_current_version_and_leaves_newer_objects_to_the_next_claim()
{
    let dir = TempDir::new("semantic-repair-snapshot");
    let host = Arc::new(HostContext::from_env().unwrap());
    let tenant = open_test_tenant(host, &dir.path, "semantic-repair");
    let state = tenant.app_state();
    let session_id = Uuid::new_v4();
    let (epoch, generation) = (Uuid::new_v4(), Uuid::new_v4());

    let (_, end) =
        commit_claude_render_object(&state, session_id, epoch, generation, 0, "first").await;
    assert_eq!(step_semantic_v2_once(&state, 10).await.unwrap(), 1);
    assert_eq!(
        session_semantic_version(&state, session_id).await,
        SEMANTIC_PROJECTION_VERSION
    );
    assert_eq!(step_semantic_v2_once(&state, 10).await.unwrap(), 0);

    // A claim snapshots revision R; an object committed after R is outside it.
    let (snapshot, end) =
        commit_claude_render_object(&state, session_id, epoch, generation, end, "second").await;
    commit_claude_render_object(&state, session_id, epoch, generation, end, "third").await;
    let listed = state
        .catalog
        .call(
            "storage.session.render_objects.list.v2",
            json!({
                "session_id": session_id.to_string(),
                "generation_id": generation.to_string(),
                "snapshot_revision": snapshot,
                "after_object_id": Value::Null,
                "limit": 500,
            }),
        )
        .await
        .unwrap();
    let second = listed["objects"]
        .as_array()
        .unwrap()
        .iter()
        .find(|object| object["semantic_projection_version"].as_i64() == Some(0))
        .expect("the snapshot holds the second object, unsettled");
    let repaired = state
        .catalog
        .call(
            "storage.session.semantic_projection.repair.v2",
            json!({
                "session_id": session_id.to_string(),
                "generation_id": generation.to_string(),
                "owner_id": "1",
                "snapshot_revision": snapshot,
                "objects": [{
                    "object_id": second["object_id"],
                    "event_count": 1,
                    "user_messages": 1,
                    "assistant_messages": 0,
                    "tool_calls": 0,
                    "abandoned_events": 0,
                    "first_user_message_preview": "second",
                    "last_visible_text_preview": "second",
                    "semantic_projection_version": SEMANTIC_PROJECTION_VERSION,
                }],
                "observed_at": Utc::now().to_rfc3339(),
            }),
        )
        .await
        .unwrap();
    assert_eq!(repaired["complete"], json!(true), "{repaired}");
    // The third object is still unsettled, so the session does not read as current.
    assert_eq!(session_semantic_version(&state, session_id).await, 0);

    // The next claim settles it.
    assert_eq!(step_semantic_v2_once(&state, 10).await.unwrap(), 1);
    assert_eq!(
        session_semantic_version(&state, session_id).await,
        SEMANTIC_PROJECTION_VERSION
    );
    tenant.shutdown();
}

/// Where a send came from is a lasting fact about the row it became. Hours
/// after delivery the page still says Longhouse sent it and still carries its
/// photo, whether the page is built fresh or comes from the prepared cache.
#[tokio::test]
async fn a_delivered_send_keeps_its_origin_and_photo_past_the_recent_window() {
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    let tmp = TempDir::new("input-origin");
    let host = Arc::new(HostContext::from_env().unwrap());
    let tenant = open_test_tenant(host, &tmp.path, "tenant-origin");
    let state = tenant.app_state();
    let id = Uuid::new_v4();
    seed_storage_v2_session_with_render(&state, id, "look at this", "nice photo").await;
    let app = crate::build_router(state.clone(), false);
    let get = |uri: String| {
        let app = app.clone();
        async move {
            let response = app
                .oneshot(Request::get(uri).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(response.status(), 200);
            let timing = response
                .headers()
                .get("server-timing")
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default()
                .to_string();
            let body = axum::body::to_bytes(response.into_body(), 1024 * 1024)
                .await
                .unwrap();
            (serde_json::from_slice::<Value>(&body).unwrap(), timing)
        }
    };
    // `/projection` answers with the projection itself; the others wrap it.
    let user_row = |page: &Value| {
        page.get("projection").unwrap_or(page)["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["event"].clone())
            .find(|event| event["role"] == "user")
            .unwrap()
    };

    // A full page is never prepared ahead, so reading it first caches nothing.
    let (full, _) = get(format!("/api/timeline/sessions/{id}/projection?limit=10")).await;
    let row = user_row(&full);
    assert!(row["input_origin"].is_null(), "{row}");
    let event_id = row["id"].as_str().unwrap().to_string();

    // Sent from the phone with a photo, delivered and linked three hours ago.
    let db = rusqlite::Connection::open(tmp.path.join("tenant-origin/live.db")).unwrap();
    let long_ago = (Utc::now() - chrono::Duration::hours(3))
        .format("%Y-%m-%d %H:%M:%S%.6f")
        .to_string();
    db.execute(
        "INSERT INTO live_session_input_receipts \
         (id, owner_id, session_id, provider, text, intent, status, client_request_id, \
          durable_event_id, origin, created_at, updated_at) \
         VALUES ('receipt-1', 1, ?1, 'codex', 'look at this', 'auto', 'delivered', \
                 'phone-send-1', ?2, 'user', ?3, ?3)",
        rusqlite::params![id.to_string(), event_id, long_ago],
    )
    .unwrap();
    db.execute(
        "INSERT INTO live_session_input_attachments \
         (id, input_receipt_id, owner_id, session_id, mime_type, byte_size, sha256, \
          blob_path, original_filename, created_at, expires_at) \
         VALUES ('attachment-1', 'receipt-1', 1, ?1, 'image/jpeg', 2048, ?2, 'blobs/photo', \
                 'photo.jpg', ?3, ?3)",
        rusqlite::params![id.to_string(), "b".repeat(64), long_ago],
    )
    .unwrap();

    for (uri, cached) in [
        (
            format!("/api/timeline/sessions/{id}/workspace?limit=10"),
            false,
        ),
        (
            format!("/api/timeline/sessions/{id}/projection?limit=10"),
            false,
        ),
        (
            format!("/api/timeline/sessions/{id}/mobile-tail?limit=10&detail=lite"),
            false,
        ),
        (
            format!("/api/timeline/sessions/{id}/mobile-tail?limit=10&detail=lite"),
            true,
        ),
    ] {
        let (page, timing) = get(uri.clone()).await;
        assert_eq!(timing.contains("desc=hit"), cached, "{uri}: {timing}");
        let origin = user_row(&page)["input_origin"].clone();
        assert_eq!(origin["authored_via"], "longhouse", "{uri}: {page}");
        assert_eq!(origin["client_request_id"], "phone-send-1", "{uri}");
        assert_eq!(origin["attachment_count"], 1, "{uri}");
        assert_eq!(
            origin["attachments"][0]["url"],
            format!("/api/sessions/{id}/input-attachments/phone-send-1/0"),
            "{uri}"
        );
    }
    tenant.shutdown();
}

#[tokio::test]
async fn mobile_tail_pages_back_by_default_and_forward_only_on_request() {
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    let tmp = TempDir::new("mobile-tail");
    let host = Arc::new(HostContext::from_env().unwrap());
    let tenant = open_test_tenant(host, &tmp.path, "tenant-mobile");
    let state = tenant.app_state();
    let id = Uuid::new_v4();
    seed_storage_v2_session_with_render(&state, id, "question", "answer").await;
    let app = crate::build_router(state.clone(), false);
    let page = |params: String, cached: bool| {
        let app = app.clone();
        async move {
            let uri =
                format!("/api/timeline/sessions/{id}/mobile-tail?limit=1&detail=lite{params}");
            let response = app
                .oneshot(Request::get(uri).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(response.status(), 200);
            let timing = response.headers()["server-timing"].to_str().unwrap();
            assert_eq!(timing.contains("desc=hit"), cached, "{timing}");
            let body = axum::body::to_bytes(response.into_body(), 1024 * 1024)
                .await
                .unwrap();
            serde_json::from_slice::<Value>(&body).unwrap()
        }
    };

    let latest = page(String::new(), false).await;
    let projection = &latest["projection"];
    assert_eq!(&page(String::new(), true).await["projection"], projection);
    assert_eq!(projection["items"][0]["event"]["content_text"], "answer");
    assert_eq!(projection["has_more"], true);
    let cursor = projection["next_cursor"].as_str().unwrap();
    let older = page(format!("&cursor={cursor}"), false).await;
    assert_eq!(older["page_anchor"], "tail");
    let first = &older["projection"]["items"][0]["event"];
    assert_eq!(first["content_text"], "question");
    assert_eq!(older["projection"]["has_more"], false);
    let cursor = first["cursor"].as_str().unwrap();
    let newer = page(format!("&cursor={cursor}&anchor=start"), false).await;
    assert_eq!(newer["page_anchor"], "start");
    assert_eq!(newer["projection"]["items"], projection["items"]);
    assert_eq!(projection["total"], 2);
    assert_eq!(projection["page_offset"], 1);
    // A revision change makes every prepared page for the old revision unusable.
    let db = rusqlite::Connection::open(tmp.path.join("tenant-mobile/live.db")).unwrap();
    db.execute(
        "UPDATE sessions SET transcript_revision = transcript_revision + 1 WHERE session_id = ?",
        [id.to_string()],
    )
    .unwrap();
    let changed = page(String::new(), false).await;
    assert_ne!(
        changed["projection"]["transcript_revision"],
        projection["transcript_revision"]
    );
    // A media reference can appear or retire without a transcript revision.
    // Both the page with the attachment and the latest page stay cacheable.
    let inserted = db
        .execute(
            "INSERT INTO session_media_refs
         (session_id, media_hash, envelope_id, ref_key, commit_seq, created_at)
         SELECT session_id, ?1, envelope_id, 'inline_data_url:0:0:0', 1, CURRENT_TIMESTAMP
         FROM raw_objects WHERE session_id = ?2 LIMIT 1",
            [&"a".repeat(64), &id.to_string()],
        )
        .unwrap();
    assert_eq!(inserted, 1);
    let prior = format!("&cursor={}", projection["next_cursor"].as_str().unwrap());
    let with_media = page(prior.clone(), false).await;
    assert_eq!(
        with_media["projection"]["items"][0]["event"]["media_refs"][0]["media_state"],
        "missing"
    );
    assert_eq!(
        page(prior.clone(), true).await["projection"],
        with_media["projection"]
    );
    page(String::new(), false).await;
    page(String::new(), true).await;
    db.execute(
        "UPDATE session_media_refs SET state = 'retired' WHERE session_id = ?",
        [id.to_string()],
    )
    .unwrap();
    let without_media = page(prior, false).await;
    assert!(without_media["projection"]["items"][0]["event"]["media_refs"].is_null());
    state.lifecycle.cancel.cancel();
}

#[tokio::test]
async fn task_count_guard_and_tenant_cancel_clean_drop_across_two_tenants() {
    let tmp = TempDir::new("two-tenants-cancel");
    let host = Arc::new(HostContext::from_env().unwrap());

    let tenant_a = open_test_tenant(Arc::clone(&host), &tmp.path, "tenant-a");
    let tenant_b = open_test_tenant(Arc::clone(&host), &tmp.path, "tenant-b");

    let proj_a = Arc::clone(&tenant_a.app_state().projectors);
    let proj_b = Arc::clone(&tenant_b.app_state().projectors);

    spawn_tenant_projectors_with_config(tenant_a.app_state(), active_loops_test_config());
    spawn_tenant_projectors_with_config(tenant_b.app_state(), active_loops_test_config());

    let initial_a = proj_a.active_task_count();
    let initial_b = proj_b.active_task_count();
    assert!(
        initial_a >= 7,
        "expected >=7 active projector tasks on tenant A, got {initial_a}"
    );
    assert_eq!(initial_a, initial_b);

    // Drop tenant A completely; every background task must exit promptly (< 500ms).
    drop(tenant_a);

    let deadline = Instant::now() + Duration::from_millis(500);
    while proj_a.active_task_count() > 0 && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(
        proj_a.active_task_count(),
        0,
        "tenant A leaked background projector tasks after drop"
    );

    // Tenant B remains completely alive and unaffected.
    assert_eq!(
        proj_b.active_task_count(),
        initial_b,
        "dropping tenant A must not affect tenant B's projector tasks"
    );
    let ping_b = tenant_b
        .app_state()
        .catalog
        .call("ping.v2", json!({}))
        .await;
    assert!(ping_b.is_ok(), "tenant B catalog must keep serving");

    // Reopen tenant A on the exact same DB/search paths — proves zero leaked locks or Arc cycles.
    let tenant_a_reopened = open_test_tenant(Arc::clone(&host), &tmp.path, "tenant-a");
    assert!(tenant_a_reopened
        .app_state()
        .catalog
        .call("ping.v2", json!({}))
        .await
        .is_ok());

    drop(tenant_a_reopened);
    drop(tenant_b);

    let deadline_b = Instant::now() + Duration::from_millis(500);
    while proj_b.active_task_count() > 0 && Instant::now() < deadline_b {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(
        proj_b.active_task_count(),
        0,
        "tenant B leaked background projector tasks after drop"
    );
}

#[tokio::test]
async fn step_search_v2_once_indexes_render_object_and_acks_catalogd() {
    let tmp = TempDir::new("search-v2-step");
    let host = Arc::new(HostContext::from_env().unwrap());
    let tenant = open_test_tenant(host, &tmp.path, "tenant-search");
    let state = tenant.app_state();

    let session_id = Uuid::new_v4();
    let mut commits = state
        .catalog
        .subscribe_events()
        .expect("in-process catalog");
    let needle = "xylophonequantumprojection42";
    seed_storage_v2_session_with_render(
        &state,
        session_id,
        &format!("Investigate {needle} in runtime"),
        "Found the root cause and applied the patch.",
    )
    .await;

    assert!(matches!(
        commits.try_recv(),
        longhouse_catalogd::events::CatalogTryRecv::Item(_)
    ));
    let mut binding = StoreBindingCache::default();
    let claimed = step_search_v2_once(&state, &mut binding, 4).await.unwrap();
    assert_eq!(claimed, 1, "expected search-v2 to claim seeded session");

    // Query searchd FTS5 directly to prove the render object was indexed and published.
    let search_resp = state
        .search
        .call(
            "search.query.v2",
            json!({
                "owner_id": "1",
                "query": needle,
                "limit": 10,
                "include_snippets": true,
            }),
        )
        .await
        .unwrap();
    let results = search_resp
        .get("results")
        .and_then(Value::as_array)
        .expect("search.query.v2 must return results array");
    assert!(
        results
            .iter()
            .any(|r| r.get("session_id").and_then(Value::as_str) == Some(&session_id.to_string())),
        "expected session {session_id} in search results: {search_resp}"
    );

    // Second pass should find zero lagging sessions because catalogd acked completion.
    let mut idle = state.catalog.subscribe_events().unwrap();
    let claimed_again = step_search_v2_once(&state, &mut binding, 4).await.unwrap();
    assert_eq!(claimed_again, 0);
    assert!(
        matches!(
            idle.try_recv(),
            longhouse_catalogd::events::CatalogTryRecv::Empty
        ),
        "an empty claim must leave the projector asleep until the next commit"
    );
}

#[tokio::test]
async fn step_storage_titles_once_applies_cleaned_fallback_and_reports_health() {
    let tmp = TempDir::new("titles-fallback");
    let host = Arc::new(HostContext::from_env().unwrap());
    let tenant = open_test_tenant(host, &tmp.path, "tenant-titles");
    let state = tenant.app_state();

    let session_id = Uuid::new_v4();
    seed_storage_v2_session_with_render(
        &state,
        session_id,
        "Fix timeline scroll jump when SSE events arrive",
        "Updated the scroll anchor logic.",
    )
    .await;

    let handled = step_storage_titles_once(&state).await.unwrap();
    assert_eq!(
        handled, 1,
        "expected fallback title to complete for seeded session"
    );

    let read = state
        .catalog
        .call(
            "storage.session.read.v2",
            json!({ "session_id": session_id.to_string(), "scope": "session" }),
        )
        .await
        .unwrap();
    let title = read
        .pointer("/session/summary_title")
        .and_then(Value::as_str)
        .unwrap_or("");
    assert!(
        title.contains("Fix timeline scroll jump"),
        "expected cleaned fallback title, got: {title:?} (full={read})"
    );

    let health = state.projectors.title_health_snapshot();
    assert_eq!(health["check"], "session_titles");
    assert_eq!(health["verdict"], "ok");
    assert!(health["signals"]["titles_off_reason"].is_string());
}

#[tokio::test]
async fn console_prompt_ai_title_completes_before_transcript_and_survives_ingest() {
    let tmp = TempDir::new("console-title-ai");
    let host = Arc::new(HostContext::from_env().unwrap());
    let (relay_url, server) = start_title_relay(
        json!({"title": "Prep for Langchain meeting"}),
        axum::http::StatusCode::OK,
    )
    .await;
    let projectors = ProjectorsConfig {
        testing: false,
        llm_disabled: true,
        titles_reconciler_enabled: true,
        ai_titles_enabled: true,
        control_plane_url: Some(relay_url),
        control_plane_internal_secret: Some("test-secret".to_string()),
        title_timeout_secs: 5,
        ..ProjectorsConfig::default()
    };
    let tenant = open_test_tenant_with_projectors(
        host,
        &tmp.path,
        "tenant-console-title-ai",
        Some(projectors),
    );
    let state = tenant.app_state();
    let session_id = Uuid::new_v4();
    let prompt = "Hi\nDavid, can you take ownership of the Langchain meeting?";
    create_console_prompt(&state, session_id, "codex", prompt, Utc::now(), None).await;

    let candidates = state
        .catalog
        .call(
            "storage.session.title.candidates.v2",
            json!({ "limit": 10 }),
        )
        .await
        .unwrap();
    let candidate = candidates["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["session_id"] == session_id.to_string())
        .expect("live Console session must be a title candidate before transcript");
    assert_eq!(candidate["first_user_message"], prompt);

    let handled = step_storage_titles_once(&state).await.unwrap();
    assert_eq!(handled, 1, "AI title must complete for the live Console session");
    assert!(
        !title_candidate_ids(&state, 10)
            .await
            .iter()
            .any(|id| id == &session_id.to_string()),
        "completed live Console title must leave the candidate queue"
    );

    let db_path = tmp.path.join("tenant-console-title-ai").join("live.db");
    {
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        let row: (Option<String>, Option<String>, Option<String>, Option<String>) = conn
            .query_row(
                "SELECT c.anchor_title, c.anchor_title_source, c.summary_title, \
                        (SELECT summary_title FROM live_timeline_cards WHERE session_id = c.session_id) \
                 FROM live_session_catalog c WHERE c.session_id = ?1",
                [session_id.to_string()],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
        assert_eq!(row.0.as_deref(), Some("Prep for Langchain meeting"));
        assert_eq!(row.1.as_deref(), Some("ai"));
        assert_eq!(row.2.as_deref(), Some("Prep for Langchain meeting"));
        assert_eq!(row.3.as_deref(), Some("Prep for Langchain meeting"));
        let sessions: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sessions WHERE session_id = ?1",
                [session_id.to_string()],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(sessions, 0, "early title must not create a sessions row");
    }

    seed_storage_v2_session_with_render(&state, session_id, prompt, "reply").await;
    let read = state
        .catalog
        .call(
            "storage.session.read.v2",
            json!({ "session_id": session_id.to_string(), "scope": "session" }),
        )
        .await
        .unwrap();
    let session = &read["session"];
    assert_eq!(session["anchor_title"], "Prep for Langchain meeting");
    assert_eq!(session["anchor_title_source"], "ai");
    assert_eq!(
        session["summary_title"], "Prep for Langchain meeting",
        "transcript ingest must not overwrite the early AI title with the first line"
    );
    assert!(
        !title_candidate_ids(&state, 10)
            .await
            .iter()
            .any(|id| id == &session_id.to_string()),
        "ingested session must keep its AI title and stay out of the queue"
    );
    server.abort();
}

#[tokio::test]
async fn console_title_dependency_and_row_failures_park_live_console_candidates() {
    let tmp = TempDir::new("console-title-failures");
    let host = Arc::new(HostContext::from_env().unwrap());
    let tenant = open_test_tenant(host, &tmp.path, "tenant-console-title-failures");
    let state = tenant.app_state();
    let session_id = Uuid::new_v4();
    create_console_prompt(
        &state,
        session_id,
        "codex",
        "Investigate why titles wait for transcripts",
        Utc::now(),
        None,
    )
    .await;

    let provider = "longhouse-control-plane";
    let model = "session-title-relay";
    let binding = "INTERNAL_API_SECRET";
    let generation = "gen-console-title";
    let observed_at = Utc::now();
    state
        .catalog
        .call(
            "storage.session.title.dependency.reconcile.v2",
            json!({
                "provider": provider,
                "model": model,
                "credential_binding": binding,
                "credential_generation": generation,
                "observed_at": observed_at.to_rfc3339(),
            }),
        )
        .await
        .unwrap();
    let probe_token = Uuid::new_v4().to_string();
    let acquired = state
        .catalog
        .call(
            "storage.session.title.dependency.acquire.v2",
            json!({
                "session_id": session_id.to_string(),
                "provider": provider,
                "model": model,
                "credential_binding": binding,
                "credential_generation": generation,
                "probe_token": probe_token,
                "observed_at": observed_at.to_rfc3339(),
                "lease_seconds": 60,
            }),
        )
        .await
        .unwrap();
    assert_eq!(
        acquired["allowed"], true,
        "live Console target must acquire the healthy title dependency: {acquired}"
    );

    let failed = state
        .catalog
        .call(
            "storage.session.title.dependency.fail.v2",
            json!({
                "session_id": session_id.to_string(),
                "provider": provider,
                "model": model,
                "credential_binding": binding,
                "credential_generation": generation,
                "probe_token": probe_token,
                "failure_class": "availability",
                "reason": "title_relay_503_unavailable",
                "failed_at": observed_at.to_rfc3339(),
            }),
        )
        .await
        .unwrap();
    assert_eq!(failed["affected_sessions"], 1, "live Console row must be parked: {failed}");
    assert!(
        !title_candidate_ids(&state, 10)
            .await
            .iter()
            .any(|id| id == &session_id.to_string()),
        "dependency failure must set a future retry time on the live Console row"
    );

    let denied_token = Uuid::new_v4().to_string();
    let denied = state
        .catalog
        .call(
            "storage.session.title.dependency.acquire.v2",
            json!({
                "session_id": session_id.to_string(),
                "provider": provider,
                "model": model,
                "credential_binding": binding,
                "credential_generation": generation,
                "probe_token": denied_token,
                "observed_at": observed_at.to_rfc3339(),
                "lease_seconds": 60,
            }),
        )
        .await
        .unwrap();
    assert_eq!(denied["allowed"], false);
    assert!(
        denied.get("session_missing").is_none(),
        "live-only acquire must not report session_missing: {denied}"
    );

    let probe_at = observed_at + chrono::Duration::seconds(6);
    let probe_token = Uuid::new_v4().to_string();
    let probe = state
        .catalog
        .call(
            "storage.session.title.dependency.acquire.v2",
            json!({
                "session_id": session_id.to_string(),
                "provider": provider,
                "model": model,
                "credential_binding": binding,
                "credential_generation": generation,
                "probe_token": probe_token,
                "observed_at": probe_at.to_rfc3339(),
                "lease_seconds": 60,
            }),
        )
        .await
        .unwrap();
    assert_eq!(probe["allowed"], true);
    assert_eq!(probe["probe"], true);
    let incident_id = probe["incident_id"].as_str().unwrap().to_string();
    let recovered = state
        .catalog
        .call(
            "storage.session.title.dependency.recover.v2",
            json!({
                "provider": provider,
                "model": model,
                "credential_binding": binding,
                "credential_generation": generation,
                "incident_id": incident_id,
                "probe_token": probe_token,
                "recovered_at": (probe_at + chrono::Duration::seconds(1)).to_rfc3339(),
            }),
        )
        .await
        .unwrap();
    assert_eq!(recovered["changed"], true, "recovery: {recovered}");

    let row_session_id = Uuid::new_v4();
    create_console_prompt(
        &state,
        row_session_id,
        "codex",
        "Retry an empty title response",
        Utc::now(),
        None,
    )
    .await;
    let row_failed = state
        .catalog
        .call(
            "storage.session.title.fail.v2",
            json!({
                "session_id": row_session_id.to_string(),
                "reason": "empty_model_response",
                "failed_at": Utc::now().to_rfc3339(),
            }),
        )
        .await
        .unwrap();
    assert_eq!(row_failed["changed"], true, "row failure: {row_failed}");
    assert!(
        !title_candidate_ids(&state, 10)
            .await
            .iter()
            .any(|id| id == &row_session_id.to_string()),
        "retryable live Console failure must back off before retrying"
    );
    let db_path = tmp.path.join("tenant-console-title-failures").join("live.db");
    let conn = rusqlite::Connection::open(&db_path).unwrap();
    let (retry_at, last_error): (Option<String>, Option<String>) = conn
        .query_row(
            "SELECT title_retry_at, title_last_error FROM live_session_catalog WHERE session_id = ?1",
            [row_session_id.to_string()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert!(retry_at.is_some(), "live Console failure must schedule a retry");
    assert_eq!(last_error.as_deref(), Some("empty_model_response"));
}

#[tokio::test]
async fn console_title_candidates_skip_non_root_hidden_and_expired_prompts() {
    let tmp = TempDir::new("console-title-exclusions");
    let host = Arc::new(HostContext::from_env().unwrap());
    let tenant = open_test_tenant(host, &tmp.path, "tenant-console-title-exclusions");
    let state = tenant.app_state();

    let fresh = Uuid::new_v4();
    create_console_prompt(
        &state,
        fresh,
        "codex",
        "Title me immediately",
        Utc::now(),
        None,
    )
    .await;

    let fork = Uuid::new_v4();
    create_console_prompt(
        &state,
        fork,
        "codex",
        "Continue the fork task",
        Utc::now(),
        Some(json!({ "branch_kind": "fork" })),
    )
    .await;

    let hidden = Uuid::new_v4();
    create_console_prompt(
        &state,
        hidden,
        "codex",
        "Automation test session",
        Utc::now(),
        Some(json!({ "launch_actor": "automation", "launch_surface": "test" })),
    )
    .await;

    let expired = Uuid::new_v4();
    create_console_prompt(
        &state,
        expired,
        "codex",
        "This prompt is older than the live title window",
        Utc::now() - chrono::Duration::minutes(20),
        None,
    )
    .await;

    let user_named = Uuid::new_v4();
    create_console_prompt(
        &state,
        user_named,
        "codex",
        "Do not replace my chosen title",
        Utc::now(),
        None,
    )
    .await;
    state
        .catalog
        .call(
            "storage.session.title.complete.v2",
            json!({
                "session_id": user_named.to_string(),
                "title": "My chosen title",
                "completed_at": Utc::now().to_rfc3339(),
                "source": "user",
            }),
        )
        .await
        .unwrap();

    let ids = title_candidate_ids(&state, 100).await;
    assert!(ids.iter().any(|id| id == &fresh.to_string()));
    for excluded in [fork, hidden, expired, user_named] {
        assert!(
            !ids.iter().any(|id| id == &excluded.to_string()),
            "session {excluded} must not be a live Console title candidate"
        );
    }
}

#[tokio::test]
async fn render_reclaim_safety_keeps_live_and_fresh_objects_and_deletes_old_orphans() {
    let tmp = TempDir::new("render-reclaim-safety");
    let host = Arc::new(HostContext::from_env().unwrap());
    let tenant = open_test_tenant(host, &tmp.path, "tenant-reclaim");
    let state = tenant.app_state();

    // 1. Seed a live, catalog-referenced render object.
    let session_id = Uuid::new_v4();
    let (live_rel_path, _live_hash) = seed_storage_v2_session_with_render(
        &state,
        session_id,
        "Live session prompt",
        "Live response",
    )
    .await;
    let live_abs = state.objects_root.join(&live_rel_path);
    assert!(live_abs.is_file());

    // 2. Write an unreferenced orphan render object directly to the object store.
    let store = ImmutableObjectStore::new(state.objects_root.clone());
    let orphan_spec = json!({
        "format_version": 3,
        "session_id": Uuid::new_v4().to_string(),
        "render_generation": Uuid::new_v4().to_string(),
        "parser_revision": "engine-parser-v5",
        "ordering_revision": "order-v1",
        "machine_id": "test-mac",
        "provider": "codex",
        "opaque_source_id": "orphan.jsonl",
        "source_epoch": Uuid::new_v4().to_string(),
        "source_envelope_id": sha256_hex(b"orphan-envelope"),
        "records": []
    });
    let orphan_payload = encode_render_object_payload(&orphan_spec).unwrap();
    let sealed_orphan = store
        .seal_render_object("tenant-reclaim", "orphan-id", &orphan_payload)
        .unwrap();
    let orphan_abs = state.objects_root.join(&sealed_orphan.object_path);
    assert!(orphan_abs.is_file());

    // First: sweep with 24h min_age -> BOTH live and brand-new orphan must survive (in-flight safety!).
    let fresh_sweep = sweep_orphan_render_files_with_age(&state, 86_400)
        .await
        .unwrap();
    assert_eq!(fresh_sweep["files_deleted"], 0);
    assert!(live_abs.is_file(), "live render file must never be deleted");
    assert!(
        orphan_abs.is_file(),
        "fresh orphan under 24h safety window must not be deleted"
    );

    // Second: sweep with min_age = 0 -> catalog-known live object MUST survive,
    // unreferenced orphan MUST be verified-and-deleted.
    let aged_sweep = sweep_orphan_render_files_with_age(&state, 0).await.unwrap();
    assert_eq!(aged_sweep["orphans"], 1);
    assert_eq!(aged_sweep["files_deleted"], 1);
    assert!(aged_sweep["bytes_freed"].as_u64().unwrap_or(0) > 0);
    assert!(
        live_abs.is_file(),
        "live catalog-referenced render file must NEVER be reclaimed"
    );
    assert!(
        !orphan_abs.is_file(),
        "unreferenced orphan render file should be deleted"
    );
}

#[test]
fn speed_ledger_snapshot_and_bounded_rings_enforce_caps() {
    let rt = ProjectorsRuntimeState::new(ProjectorsConfig::default());

    // Counts and percentiles include the full minute, even on a busy route.
    for i in 0..2_300 {
        let ms = (i % 100) as f64 + 1.0;
        let status = if i % 50 == 0 { 500 } else { 200 };
        rt.record_request_latency("GET", "/api/timeline/sessions", ms, status);
    }
    // Record event-loop lag including stalls >= 112ms.
    for i in 0..30 {
        rt.record_event_loop_lag_ms(if i % 10 == 0 { 150.0 } else { 2.5 });
    }
    // Overfill per-session push ring beyond PUSH_RING_PER_SESSION (20).
    for i in 0..35 {
        rt.record_stream_push("timeline", "sess-1", Duration::from_millis(i as u64));
    }
    let pushes = rt.recent_pushes("sess-1");
    assert_eq!(pushes.len(), PUSH_RING_PER_SESSION);
    assert_eq!(pushes.first().unwrap()["push_ms"], 15.0);
    assert_eq!(pushes.last().unwrap()["push_ms"], 34.0);

    // Verify GET /api/speed response shape & metrics.
    let snap = rt.speed_snapshot();
    assert_eq!(snap["window"], "1h");
    assert_eq!(snap["window_seconds"], 3600);
    assert_eq!(snap["ledger"]["available"], true);
    assert_eq!(snap["event_loop"]["n"], 30);
    assert_eq!(snap["event_loop"]["stalls"], 3);
    let route_row = &snap["route_groups"][0]["routes"][0];
    assert_eq!(route_row["route"], "/api/timeline/sessions");
    assert_eq!(route_row["n"], 2_300);
    let p50 = route_row["p50_ms"].as_f64().unwrap();
    let p95 = route_row["p95_ms"].as_f64().unwrap();
    let p99 = route_row["p99_ms"].as_f64().unwrap();
    assert!(
        p50 <= p95 && p95 <= p99,
        "percentiles must be monotonic: {p50} {p95} {p99}"
    );
    assert!(route_row["error_pct"].as_f64().unwrap() > 0.0);

    // Verify APNs bounded queue rejects cleanly when full without blocking.
    let make_req = |i: usize| ApnsPushRequest {
        session_id: Some("sess-1".to_string()),
        owner_id: Some(1),
        device_token: format!("tok-{i}"),
        environment: ApnsEnvironment::Sandbox,
        push_type: ApnsPushType::Alert,
        payload: json!({"aps": {"alert": "hi"}}),
        collapse_id: "lh-test".to_string(),
        expiration_secs: 300,
        priority: 10,
        time_sensitive: false,
        activity_id: None,
    };
    for i in 0..APNS_QUEUE_CAPACITY {
        assert!(rt.enqueue_apns_push(make_req(i)), "slot {i} should enqueue");
    }
    assert!(
        !rt.enqueue_apns_push(make_req(999)),
        "queue beyond APNS_QUEUE_CAPACITY must return false non-blockingly"
    );
}

#[test]
fn catalog_queue_waits_count_from_the_second_writer_stats_poll() {
    let rt = ProjectorsRuntimeState::new(ProjectorsConfig::default());
    let stats = |pid: u32, slow: u64| {
        let mut counts = vec![0u64; 44];
        counts[30] = slow; // 2.0-2.6 s waits
        json!({"pid": pid, "runtime_boot_id": "boot", "histograms": {"queue_wait": {"counts": counts}}})
    };
    let queue_wait = |rt: &ProjectorsRuntimeState| {
        rt.speed_snapshot()["slos"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["id"] == "catalog_queue_wait")
            .unwrap()
            .clone()
    };
    rt.record_writer_stats(stats(1, 100)); // the baseline: these waits predate the runtime
    assert_eq!(queue_wait(&rt)["n"], 0);
    rt.record_writer_stats(stats(1, 120));
    assert_eq!(queue_wait(&rt)["n"], 20);
    assert_eq!(queue_wait(&rt)["status"], "fail");
    rt.record_writer_stats(stats(2, 5)); // catalogd restarted: all its waits are new
    assert_eq!(queue_wait(&rt)["n"], 25);
}

#[test]
fn apns_es256_jwt_generation_and_verification_with_ephemeral_key() {
    // Generate an ephemeral P-256 PKCS#8 keypair at test runtime (zero hardcoded keys).
    let rng = SystemRandom::new();
    let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &rng).unwrap();
    let key_pair =
        EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, pkcs8.as_ref(), &rng)
            .unwrap();

    // Also exercise PEM framing -> DER loader round-trip.
    let pem_begin = ["-----BEGIN ", "PRIVATE KEY-----"].concat();
    let pem_end = ["-----END ", "PRIVATE KEY-----"].concat();
    let pem = format!(
        "{pem_begin}\n{}\n{pem_end}\n",
        BASE64_STD.encode(pkcs8.as_ref())
    );
    let decoded_der = load_pkcs8_der_from_pem(&pem).unwrap();
    assert_eq!(decoded_der, pkcs8.as_ref());

    let issued_at = 1_760_000_000i64;
    let jwt =
        generate_apns_es256_jwt(&decoded_der, "KEY9876543", "TEAM123456", issued_at).unwrap();
    let parts: Vec<&str> = jwt.split('.').collect();
    assert_eq!(parts.len(), 3, "JWT must have 3 dot-separated segments");

    let header: Value =
        serde_json::from_slice(&URL_SAFE_NO_PAD.decode(parts[0]).unwrap()).unwrap();
    let claims: Value =
        serde_json::from_slice(&URL_SAFE_NO_PAD.decode(parts[1]).unwrap()).unwrap();
    let sig_bytes = URL_SAFE_NO_PAD.decode(parts[2]).unwrap();

    assert_eq!(header["alg"], "ES256");
    assert_eq!(header["kid"], "KEY9876543");
    assert_eq!(claims["iss"], "TEAM123456");
    assert_eq!(claims["iat"], issued_at);
    assert_eq!(
        sig_bytes.len(),
        64,
        "ES256 IEEE P1363 signature must be exactly 64 bytes"
    );

    let signing_input = format!("{}.{}", parts[0], parts[1]);
    let pub_key =
        UnparsedPublicKey::new(&ECDSA_P256_SHA256_FIXED, key_pair.public_key().as_ref());
    pub_key
        .verify(signing_input.as_bytes(), &sig_bytes)
        .expect("ES256 JWT signature must verify with the ephemeral public key");
}
/// Commit one byte range of a `claude` transcript with one row per record, as
/// the machine agent does. Returns the range end for the next commit.
#[allow(clippy::too_many_arguments)]
async fn commit_transcript_rows(
    state: &AppState,
    session_id: Uuid,
    epoch: Uuid,
    generation: Uuid,
    range_start: u64,
    first_position: i64,
    rows: &[(&str, &str, &str)],
) -> u64 {
    let store = ImmutableObjectStore::new(state.objects_root.clone());
    let source = "src/input-rows.jsonl";
    let mut records = Vec::new();
    let mut offset = range_start;
    for (i, (_, role, text)) in rows.iter().enumerate() {
        let line = format!(
            "{{\"type\":\"{role}\",\"message\":{{\"role\":\"{role}\",\"content\":{}}}}}\n",
            serde_json::to_string(text).unwrap()
        )
        .into_bytes();
        records.push(EnvelopeRecord {
            ordinal: i as u64,
            source_position: offset,
            data: line.clone(),
        });
        offset += line.len() as u64;
    }
    let range_end = offset;
    let envelope_id = compute_envelope_id(
        &state.lifecycle.tenant_id,
        "test-mac",
        "claude",
        source,
        epoch,
        "byte_offset",
        range_start,
        range_end,
        &records,
    )
    .unwrap();
    let raw_spec = json!({
        "tenant_id": state.lifecycle.tenant_id,
        "machine_id": "test-mac",
        "session_id": session_id.to_string(),
        "provider": "claude",
        "opaque_source_id": source,
        "source_epoch": epoch.to_string(),
        "range_kind": "byte_offset",
        "range_start": range_start,
        "range_end": range_end,
        "envelope_id": envelope_id,
    });
    let raw_payload = encode_raw_object_payload(&raw_spec, &records).unwrap();
    let sealed_raw = store
        .seal_raw_object(&state.lifecycle.tenant_id, &envelope_id, &raw_payload)
        .unwrap();
    let base_us = 1_797_000_000_000_000_i64;
    // A row's source position is its raw record's byte offset; its time
    // follows the row's place in the transcript (`first_position + i`).
    let render_records: Vec<Value> = rows
        .iter()
        .enumerate()
        .map(|(i, (event_id, role, text))| {
            json!({
                "event_id": event_id,
                "order_time_us": base_us + (first_position + i as i64) * 1_000,
                "source_position": records[i].source_position,
                "event_subordinal": 0,
                "role": role,
                "content_text": text,
                "raw_record_ordinal": i,
            })
        })
        .collect();
    let key = |i: usize| {
        serde_json::to_string(&json!([
            base_us + (first_position + i as i64) * 1_000,
            "test-mac",
            "claude",
            source,
            epoch.to_string(),
            records[i].source_position,
            0
        ]))
        .unwrap()
    };
    let first = 0;
    let last = rows.len() - 1;
    let render_payload = encode_render_object_payload(&json!({
        "format_version": 3,
        "session_id": session_id.to_string(),
        "render_generation": generation.to_string(),
        "parser_revision": "engine-parser-v5",
        "ordering_revision": "order-v1",
        "machine_id": "test-mac",
        "provider": "claude",
        "opaque_source_id": source,
        "source_epoch": epoch.to_string(),
        "source_envelope_id": envelope_id,
        "records": render_records,
    }))
    .unwrap();
    let sealed_render = store
        .seal_render_object(&state.lifecycle.tenant_id, &envelope_id, &render_payload)
        .unwrap();
    let users = rows.iter().filter(|r| r.1 == "user").count();
    let commit = state
        .catalog
        .call(
            "storage.raw_object.commit.v2",
            json!({
                "protocol_version": 2,
                "ingest_lane": "live",
                "tenant_id": state.lifecycle.tenant_id,
                "owner_id": "1",
                "session_id": session_id.to_string(),
                "machine_id": "test-mac",
                "provider": "claude",
                "opaque_source_id": source,
                "source_epoch": epoch.to_string(),
                "predecessor_source_epoch": Value::Null,
                // One epoch opens once: every range names the same moment.
                "epoch_opened_at": "2026-12-16T00:00:00Z",
                "range_kind": "byte_offset",
                "range_start": range_start,
                "range_end": range_end,
                "record_hashes": records.iter().map(|r| sha256_hex(&r.data)).collect::<Vec<_>>(),
                "envelope_id": envelope_id,
                "object_hash": sealed_raw.object_hash,
                "payload_hash": sealed_raw.payload_hash,
                "compressed_hash": sealed_raw.object_hash,
                "object_path": sealed_raw.object_path,
                "uncompressed_size": sealed_raw.uncompressed_bytes,
                "compressed_size": sealed_raw.compressed_bytes,
                "provenance_kind": "native",
                "render_state": "ready",
                "media_refs": [],
                "projectors": [],
                "render_manifest": {
                    "generation_id": generation.to_string(),
                    "parser_revision": "engine-parser-v5",
                    "ordering_revision": "order-v1",
                    "object_id": sealed_render.object_hash,
                    "object_hash": sealed_render.object_hash,
                    "payload_hash": sealed_render.payload_hash,
                    "object_path": sealed_render.object_path,
                    "uncompressed_size": sealed_render.uncompressed_bytes,
                    "compressed_size": sealed_render.compressed_bytes,
                    "event_count": rows.len(),
                    "first_order_key": key(first),
                    "last_order_key": key(last),
                    "user_messages": users,
                    "assistant_messages": rows.len() - users,
                    "tool_calls": 0,
                    "abandoned_events": 0,
                    "first_user_message_preview": Value::Null,
                    "first_user_message_title_source": Value::Null,
                    "last_visible_text_preview": rows.last().unwrap().2,
                    "semantic_projection_version": SEMANTIC_PROJECTION_VERSION,
                    "render_source": "laptop",
                    "user_turns": [],
                },
                "session_facts": {
                    "environment": "production",
                    "project": "longhouse-test",
                    "cwd": "/work/longhouse",
                    "git_repo": Value::Null,
                    "git_branch": "main",
                    "started_at": Utc::now().to_rfc3339(),
                    "last_activity_at": Utc::now().to_rfc3339(),
                    "ended_at": Value::Null,
                    "origin_kind": "managed",
                    "hidden_from_default_timeline": false,
                    "launch_actor": "user",
                    "launch_surface": "cli",
                },
                "conversation_resets": [],
                "provider_facts": [],
                "sealed_at": Utc::now().to_rfc3339(),
            }),
        )
        .await
        .unwrap();
    assert_eq!(
        commit.get("created").and_then(Value::as_bool),
        Some(true),
        "commit: {commit}"
    );
    range_end
}

/// A send the server accepted between two transcript commits stands between
/// their rows, by the server's commit order, for any client that asks for
/// input rows; a reader that does not ask sees the transcript alone.
#[tokio::test]
async fn an_input_row_stands_where_the_server_accepted_it() {
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    let tmp = TempDir::new("input-rows");
    let host = Arc::new(HostContext::from_env().unwrap());
    let tenant = open_test_tenant(host, &tmp.path, "tenant-input-rows");
    let state = tenant.app_state();
    let id = Uuid::new_v4();
    let (epoch, generation) = (Uuid::new_v4(), Uuid::new_v4());

    create_console_prompt(
        &state,
        id,
        "claude",
        "first ask",
        Utc::now() - chrono::Duration::seconds(5),
        None,
    )
    .await;
    let end = commit_transcript_rows(
        &state,
        id,
        epoch,
        generation,
        0,
        0,
        &[
            ("ev-1", "user", "first ask"),
            ("ev-2", "assistant", "first answer"),
        ],
    )
    .await;
    tokio::time::sleep(Duration::from_millis(20)).await;
    // A steer the agent took but never wrote down: delivered, never linked.
    let steer = state
        .catalog
        .call(
            "session.input.receipt.upsert.v2",
            json!({"receipt": {
                "owner_id": 1,
                "session_id": id.to_string(),
                "thread_id": Value::Null,
                "provider": "claude",
                "device_id": "test-mac",
                "client_request_id": "web-unrecorded-steer",
                "intent": "steer",
                "status": "delivered",
                "text": "unrecorded steer",
                "archive_session_input_id": Value::Null,
                "control_command_id": Value::Null,
                "delivery_request_id": Value::Null,
                "error": Value::Null,
                "expires_at": Value::Null,
                "enqueue_archive_projection": false,
            }}),
        )
        .await
        .unwrap();
    assert!(steer.is_object(), "upsert: {steer}");
    // A send from another client that never reached the transcript.
    let other = state
        .catalog
        .call(
            "session.input.receipt.upsert.v2",
            json!({"receipt": {
                "owner_id": 1,
                "session_id": id.to_string(),
                "thread_id": Value::Null,
                "provider": "claude",
                "device_id": "test-phone",
                "client_request_id": "ios-other-send",
                "intent": "auto",
                "status": "delivered",
                "text": "other send",
                "archive_session_input_id": Value::Null,
                "control_command_id": Value::Null,
                "delivery_request_id": Value::Null,
                "error": Value::Null,
                "expires_at": Value::Null,
                "enqueue_archive_projection": false,
            }}),
        )
        .await
        .unwrap();
    assert!(other.is_object(), "upsert: {other}");
    // A follow-up sent while the first turn still runs waits for it.
    let turned = state
        .catalog
        .call(
            "session.console.turn.enqueue.v2",
            json!({"turn": {
                "session_id": id.to_string(),
                "owner_id": 1,
                "message": "queued follow-up",
                "client_request_id": "web-queued-follow-up",
                "created_at": Utc::now().to_rfc3339(),
            }}),
        )
        .await
        .unwrap();
    assert_eq!(turned["created"], true, "enqueue: {turned}");
    tokio::time::sleep(Duration::from_millis(20)).await;
    commit_transcript_rows(
        &state,
        id,
        epoch,
        generation,
        end,
        2,
        &[("ev-3", "assistant", "still answering the first ask")],
    )
    .await;
    tokio::time::sleep(Duration::from_millis(20)).await;
    // Another unrecorded steer, after the newest row was committed.
    let late = state
        .catalog
        .call(
            "session.input.receipt.upsert.v2",
            json!({"receipt": {
                "owner_id": 1,
                "session_id": id.to_string(),
                "thread_id": Value::Null,
                "provider": "claude",
                "device_id": "test-mac",
                "client_request_id": "web-late-steer",
                "intent": "steer",
                "status": "delivered",
                "text": "late steer",
                "archive_session_input_id": Value::Null,
                "control_command_id": Value::Null,
                "delivery_request_id": Value::Null,
                "error": Value::Null,
                "expires_at": Value::Null,
                "enqueue_archive_projection": false,
            }}),
        )
        .await
        .unwrap();
    assert!(late.is_object(), "upsert: {late}");

    let app = crate::build_router(state.clone(), false);
    let read = |params: String| {
        let app = app.clone();
        async move {
            let uri = if params.contains("anchor=") {
                format!("/api/timeline/sessions/{id}/projection?inputs=rows{params}")
            } else {
                format!("/api/timeline/sessions/{id}/projection?anchor=tail{params}")
            };
            let response = app
                .oneshot(Request::get(uri).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(response.status(), 200);
            let body = axum::body::to_bytes(response.into_body(), 4 * 1024 * 1024)
                .await
                .unwrap();
            serde_json::from_slice::<Value>(&body).unwrap()
        }
    };
    let order = |page: &Value| -> Vec<String> {
        page["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| match item["kind"].as_str() {
                Some("input") => format!("input:{}", item["input"]["text"].as_str().unwrap()),
                _ => item["event"]["content_text"]
                    .as_str()
                    .unwrap_or("")
                    .to_string(),
            })
            .collect()
    };

    let plain = read("&limit=50".into()).await;
    assert!(
        !order(&plain).iter().any(|row| row.starts_with("input:")),
        "{:?}",
        order(&plain)
    );

    let with_inputs = read("&limit=50&inputs=rows".into()).await;
    let rows = order(&with_inputs);
    // The first prompt came before any transcript row (this test's rows do
    // not link it). The other send stands where the server took it, between
    // the two commits. The agent has read neither steer, so both wait below
    // every row, the one a row committed after included. The follow-up waits
    // below them.
    assert_eq!(
        rows,
        [
            "input:first ask",
            "first ask",
            "first answer",
            "input:other send",
            "still answering the first ask",
            "input:unrecorded steer",
            "input:late steer",
            "input:queued follow-up",
        ],
    );
    let items = with_inputs["items"].as_array().unwrap();
    let steer_row = items
        .iter()
        .find(|item| item["input"]["client_request_id"] == "web-unrecorded-steer")
        .unwrap();
    assert_eq!(steer_row["session_id"], id.to_string());
    assert_eq!(steer_row["placement"], "tail");
    assert_eq!(steer_row["input"]["delivery"], "waiting_for_agent");
    assert_eq!(items.last().unwrap()["placement"], "tail");
    assert_eq!(
        with_inputs["items"].as_array().unwrap().len(),
        plain["items"].as_array().unwrap().len() + 5
    );
    let lite = read("&limit=50&inputs=rows&detail=lite".into()).await;
    assert_eq!(order(&lite), rows);

    // The iPhone reads the same page through mobile-tail.
    let mobile = |params: &str| {
        let app = app.clone();
        let uri = format!("/api/timeline/sessions/{id}/mobile-tail?limit=50&detail=lite{params}");
        async move {
            let response = app
                .oneshot(Request::get(uri).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(response.status(), 200);
            let body = axum::body::to_bytes(response.into_body(), 4 * 1024 * 1024)
                .await
                .unwrap();
            serde_json::from_slice::<Value>(&body).unwrap()["projection"].clone()
        }
    };
    let mobile_rows = mobile("&inputs=rows").await;
    assert_eq!(order(&mobile_rows), rows);
    assert!(mobile_rows["inputs_seq"].as_i64().is_some(), "{mobile_rows}");
    assert_eq!(mobile_rows["inputs_sig"], with_inputs["inputs_sig"]);
    let mobile_plain = mobile("").await;
    assert!(
        !order(&mobile_plain).iter().any(|row| row.starts_with("input:")),
        "{:?}",
        order(&mobile_plain)
    );
    assert!(mobile_plain.get("inputs_sig").is_none());

    // The transcript read serves the same rows, and then only what changed.
    let transcript = |ask: Value| {
        let app = app.clone();
        async move {
            let response = app
                .oneshot(
                    Request::post(format!("/api/timeline/sessions/{id}/transcript"))
                        .header("content-type", "application/json")
                        .body(Body::from(ask.to_string()))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), 200);
            let body = axum::body::to_bytes(response.into_body(), 4 * 1024 * 1024).await.unwrap();
            serde_json::from_slice::<Value>(&body).unwrap()
        }
    };
    let opened = transcript(json!({})).await;
    let sent = |answer: &Value| -> Value {
        answer["rows"].as_array().unwrap().iter().filter_map(|row| row.get("item").cloned()).collect()
    };
    assert_eq!(order(&json!({"items": sent(&opened)})), rows);
    assert_eq!(sent(&opened), lite["items"]);
    assert_eq!(opened["has_older"], false);
    let have: String = opened["rows"].as_array().unwrap().iter().map(|row| row["hash"].as_str().unwrap()).collect();
    let again = transcript(json!({"start": opened["start"], "have": have})).await;
    assert_eq!(again["rows"], json!([{"keep": [0, rows.len()]}]));
    let newest = transcript(json!({"limit": 1, "session": true})).await;
    assert_eq!(order(&json!({"items": sent(&newest)})), &rows[4..]);
    assert_eq!(newest["has_older"], true);
    assert_eq!(newest["session"]["id"], id.to_string());
    let wider = transcript(json!({"start": newest["start"], "extend": 1, "have": &have[4 * 8..]})).await;
    assert_eq!(
        order(&json!({"items": sent(&wider)})),
        &rows[2..4],
        "only the rows before the window are sent"
    );
    assert_eq!(wider["rows"].as_array().unwrap().last().unwrap(), &json!({"keep": [0, 4]}));

    // Paged: each input stands on the page that holds its place, once.
    let newest = read("&limit=1&inputs=rows".into()).await;
    assert_eq!(
        order(&newest),
        [
            "still answering the first ask",
            "input:unrecorded steer",
            "input:late steer",
            "input:queued follow-up",
        ],
    );
    // A client holding rows up to "first answer" reads forward from it and
    // replaces what it held after it: the send that stands right after that
    // row comes with the read.
    let first_answer = with_inputs["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["event"]["content_text"] == "first answer")
        .and_then(|item| item["event"]["cursor"].as_str())
        .unwrap()
        .to_string();
    let forward = read(format!("&anchor=start&limit=50&cursor={first_answer}")).await;
    assert_eq!(
        order(&forward),
        [
            "input:other send",
            "still answering the first ask",
            "input:unrecorded steer",
            "input:late steer",
            "input:queued follow-up",
        ],
    );
    let cursor = newest["next_cursor"].as_str().expect("an older page");
    let older = read(format!("&limit=50&inputs=rows&cursor={cursor}")).await;
    assert_eq!(
        order(&older),
        [
            "input:first ask",
            "first ask",
            "first answer",
            "input:other send",
        ],
    );
    state.lifecycle.cancel.cancel();
}

/// Rows can commit out of transcript order (a subagent's file, a resumed
/// import). An input still stands after the newest row committed before it,
/// and every page agrees on that, so paging through the session shows it once.
#[tokio::test]
async fn an_input_among_rows_committed_out_of_order_stands_on_one_page() {
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    let tmp = TempDir::new("input-rows-out-of-order");
    let host = Arc::new(HostContext::from_env().unwrap());
    let tenant = open_test_tenant(host, &tmp.path, "tenant-input-rows-out-of-order");
    let state = tenant.app_state();
    let id = Uuid::new_v4();
    let (epoch, generation) = (Uuid::new_v4(), Uuid::new_v4());
    create_console_prompt(
        &state,
        id,
        "claude",
        "ask",
        Utc::now() - chrono::Duration::seconds(5),
        None,
    )
    .await;
    // Transcript places 30, then 10, commit first; the send comes; then 20
    // and 40.
    let mut end = 0;
    for (position, text) in [(30, "row 30"), (10, "row 10")] {
        end = commit_transcript_rows(
            &state,
            id,
            epoch,
            generation,
            end,
            position,
            &[(text, "assistant", text)],
        )
        .await;
    }
    tokio::time::sleep(Duration::from_millis(20)).await;
    let send = state
        .catalog
        .call(
            "session.input.receipt.upsert.v2",
            json!({"receipt": {
                "owner_id": 1,
                "session_id": id.to_string(),
                "thread_id": Value::Null,
                "provider": "claude",
                "device_id": "test-phone",
                "client_request_id": "ios-send",
                "intent": "auto",
                "status": "delivered",
                "text": "send",
                "archive_session_input_id": Value::Null,
                "control_command_id": Value::Null,
                "delivery_request_id": Value::Null,
                "error": Value::Null,
                "expires_at": Value::Null,
                "enqueue_archive_projection": false,
            }}),
        )
        .await
        .unwrap();
    assert!(send.is_object(), "upsert: {send}");
    tokio::time::sleep(Duration::from_millis(20)).await;
    for (position, text) in [(20, "row 20"), (40, "row 40")] {
        end = commit_transcript_rows(
            &state,
            id,
            epoch,
            generation,
            end,
            position,
            &[(text, "assistant", text)],
        )
        .await;
    }

    let app = crate::build_router(state.clone(), false);
    let read = |params: String| {
        let app = app.clone();
        async move {
            let uri = format!("/api/timeline/sessions/{id}/projection?anchor=tail&inputs=rows{params}");
            let response = app
                .oneshot(Request::get(uri).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(response.status(), 200);
            let body = axum::body::to_bytes(response.into_body(), 4 * 1024 * 1024)
                .await
                .unwrap();
            serde_json::from_slice::<Value>(&body).unwrap()
        }
    };
    let order = |page: &Value| -> Vec<String> {
        page["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| match item["kind"].as_str() {
                Some("input") => format!("input:{}", item["input"]["text"].as_str().unwrap()),
                _ => item["event"]["content_text"]
                    .as_str()
                    .unwrap_or("")
                    .to_string(),
            })
            .collect()
    };
    let whole = order(&read("&limit=50".into()).await);
    assert_eq!(
        whole,
        ["input:ask", "row 10", "row 20", "row 30", "input:send", "row 40"]
    );
    for limit in [1, 2, 3] {
        let mut pages = Vec::new();
        let mut page = read(format!("&limit={limit}")).await;
        loop {
            pages.push(order(&page));
            let Some(cursor) = page["next_cursor"].as_str().map(str::to_string) else {
                break;
            };
            page = read(format!("&limit={limit}&cursor={cursor}")).await;
        }
        let paged: Vec<String> = pages.into_iter().rev().flatten().collect();
        assert_eq!(paged, whole, "pages of {limit}");
    }
    state.lifecycle.cancel.cancel();
}

/// An anchor is one key for the session. A page that starts after it gets the
/// same key, so the input stays off that page.
#[tokio::test]
async fn an_input_anchor_is_the_same_on_every_page() {
    let tmp = TempDir::new("input-anchor-page");
    let host = Arc::new(HostContext::from_env().unwrap());
    let tenant = open_test_tenant(host, &tmp.path, "tenant-input-anchor-page");
    let state = tenant.app_state();
    let id = Uuid::new_v4();
    let (epoch, generation) = (Uuid::new_v4(), Uuid::new_v4());
    create_console_prompt(
        &state,
        id,
        "claude",
        "ask",
        Utc::now() - chrono::Duration::seconds(5),
        None,
    )
    .await;
    let mut end = commit_transcript_rows(
        &state,
        id,
        epoch,
        generation,
        0,
        0,
        &[("ev-1", "user", "ask")],
    )
    .await;
    tokio::time::sleep(Duration::from_millis(20)).await;
    let sent_at = Utc::now().format("%Y-%m-%d %H:%M:%S%.6f").to_string();
    tokio::time::sleep(Duration::from_millis(20)).await;
    for (position, event_id) in [(1, "ev-2"), (2, "ev-3"), (3, "ev-4")] {
        end = commit_transcript_rows(
            &state,
            id,
            epoch,
            generation,
            end,
            position,
            &[(event_id, "assistant", event_id)],
        )
        .await;
    }
    let read = |limit: i64| {
        let state = state.clone();
        let sent_at = sent_at.clone();
        async move {
            state
                .catalog
                .call(
                    "storage.session.render_manifest.v2",
                    json!({
                        "session_id": id.to_string(),
                        "owner_id": "1",
                        "generation_id": Value::Null,
                        "anchor": "tail",
                        "after_order_key": Value::Null,
                        "before_order_key": Value::Null,
                        "limit": limit,
                        "paths_only": true,
                        "input_anchor_requests": [{"at": sent_at}],
                    }),
                )
                .await
                .unwrap()
        }
    };
    // The whole session: the send after ev-1, the newest row when it came.
    let whole = read(10).await;
    let anchors = whole["input_anchors"].as_array().unwrap().clone();
    assert!(anchors[0].is_array(), "{whole}");
    // The newest two objects (ev-3, ev-4) get the same anchor, so only the
    // page holding ev-1 places the send.
    let newest = read(2).await;
    assert_eq!(newest["objects"].as_array().unwrap().len(), 2, "{newest}");
    assert_eq!(newest["input_anchors"], json!(anchors), "{newest}");
    state.lifecycle.cancel.cancel();
}

#[test]
fn speed_window_excludes_old_requests_even_when_the_process_stays_up() {
    let rt = ProjectorsRuntimeState::new(ProjectorsConfig::default());
    let now = 1_800_000_037;
    let workspace = "/api/timeline/sessions/{session_id}/workspace";
    for (age, count) in [(604800, 40), (86400, 30), (3600, 20), (0, 10)] {
        let ms = if age == 0 { 60.0 } else { 900.0 };
        let status = if age == 0 { 200 } else { 500 };
        for _ in 0..count {
            rt.record_request_at(now - age, "GET", workspace, ms, status);
        }
        rt.record_request_at(
            now - age,
            "POST",
            "/api/agents/storage/v2/envelopes",
            ms,
            status,
        );
        rt.record_lag_at(now - age, ms);
    }
    for (window, minutes, requests) in [("1h", 1, 10), ("24h", 2, 30), ("7d", 3, 60)] {
        let snap = rt.speed_snapshot_at(window, now * 1000);
        let group = &snap["route_groups"][0];
        let route = &group["routes"][0];
        let detail = snap["slos"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["id"] == "session_detail")
            .unwrap();
        assert_eq!(route["n"], requests, "{window}");
        assert_eq!(route["n"], detail["n"]);
        assert_eq!(route["p95_ms"], detail["p95_ms"]);
        assert_eq!(group["n"], requests + minutes);
        assert_eq!(snap["ledger"]["window_minutes"], minutes);
        assert_eq!(route["rate_per_min"], (requests / minutes) as f64);
        assert_eq!(snap["write_path"][0]["n"], minutes);
        assert_eq!(snap["event_loop"]["n"], minutes);
        assert_eq!(snap["event_loop"]["stalls"], minutes - 1);
        if window == "1h" {
            assert_eq!(route["error_pct"], 0.0);
            assert_eq!(route["total_s"], 0.6);
            assert_eq!(route["p95_ms"], Value::Null);
            assert_eq!(snap["exemplars"].as_array().unwrap().len(), 11);
            assert_eq!(snap["exemplars"][0]["value_ms"], 60.0);
        }
    }
    let idle = rt.speed_snapshot_at("1h", (now + 3600) * 1000);
    assert_eq!(idle["route_groups"][0]["n"], 0);
    assert_eq!(idle["ledger"]["window_minutes"], 0);
    assert_eq!(idle["event_loop"]["n"], 0);
    assert_eq!(idle["exemplars"], json!([]));
}

#[test]
fn speed_rate_uses_every_measured_minute_across_a_restart_free_week() {
    let rt = ProjectorsRuntimeState::new(ProjectorsConfig::default());
    let now = 1_800_000_037;
    for age in (0..=7 * 24 * 60).rev() {
        rt.record_request_at(now - age * 60, "GET", "/api/timeline/sessions", 70.0, 200);
    }
    for (window, minutes) in [("1h", 60), ("24h", 1440), ("7d", 10080)] {
        let snap = rt.speed_snapshot_at(window, now * 1000);
        assert_eq!(snap["ledger"]["window_minutes"], minutes);
        assert_eq!(snap["route_groups"][0]["n"], minutes);
        assert_eq!(snap["route_groups"][0]["rate_per_min"], 1.0);
        assert_eq!(snap["exemplars"].as_array().unwrap().len(), 20);
    }
}

/// Rows written in the same instant fill more objects than one read lists.
/// The last one's full body is still found.
#[tokio::test]
async fn a_body_is_found_among_many_rows_of_one_instant() {
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    let tmp = TempDir::new("one-instant");
    let host = Arc::new(HostContext::from_env().unwrap());
    let tenant = open_test_tenant(host, &tmp.path, "tenant-one-instant");
    let state = tenant.app_state();
    let id = Uuid::new_v4();
    let (epoch, generation) = (Uuid::new_v4(), Uuid::new_v4());
    create_console_prompt(&state, id, "claude", "ask", Utc::now() - chrono::Duration::seconds(5), None).await;
    let mut end = 0;
    for n in 0..80 {
        let (event, text) = (format!("ev-{n}"), format!("row {n}"));
        end = commit_transcript_rows(&state, id, epoch, generation, end, 0, &[(&event, "assistant", &text)]).await;
    }
    let app = crate::build_router(state.clone(), false);
    let get = |uri: String| {
        let app = app.clone();
        async move {
            let response = app.oneshot(Request::get(uri).body(Body::empty()).unwrap()).await.unwrap();
            assert_eq!(response.status(), 200);
            let body = axum::body::to_bytes(response.into_body(), 4 * 1024 * 1024).await.unwrap();
            serde_json::from_slice::<Value>(&body).unwrap()
        }
    };
    let page = get(format!("/api/timeline/sessions/{id}/projection?anchor=tail&limit=100")).await;
    for item in page["items"].as_array().unwrap() {
        let cursor = item["event"]["cursor"].as_str().unwrap();
        let bodies = get(format!("/api/timeline/sessions/{id}/event-bodies?cursor={cursor}")).await;
        assert_eq!(bodies["events"][0]["content_text"], item["event"]["content_text"], "{bodies}");
    }
    state.lifecycle.cancel.cancel();
}

/// A page asks again after every change of a busy session, and each answer
/// reads back to the start of its turn. However long the turn, only the first
/// read of it goes to disk.
#[tokio::test]
async fn a_long_turn_is_read_from_disk_once() {
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    let tmp = TempDir::new("long-turn");
    let host = Arc::new(HostContext::from_env().unwrap());
    let tenant = open_test_tenant(host, &tmp.path, "tenant-long-turn");
    let state = tenant.app_state();
    let id = Uuid::new_v4();
    let (epoch, generation) = (Uuid::new_v4(), Uuid::new_v4());
    create_console_prompt(&state, id, "claude", "ask", Utc::now() - chrono::Duration::seconds(5), None).await;
    const ROWS: i64 = 1100;
    let commit = |n: i64, end: u64| {
        let state = state.clone();
        async move {
            let role = if n == 0 { "user" } else { "assistant" };
            let name = format!("row {n}");
            commit_transcript_rows(&state, id, epoch, generation, end, n, &[(&name, role, &name)]).await
        }
    };
    let mut end = 0;
    for n in 0..ROWS {
        end = commit(n, end).await;
    }
    let app = crate::build_router(state.clone(), false);
    let newest = || {
        let app = app.clone();
        async move {
            let request = Request::post(format!("/api/timeline/sessions/{id}/transcript"))
                .header("content-type", "application/json")
                .body(Body::from(json!({"limit": 2}).to_string()))
                .unwrap();
            let response = app.oneshot(request).await.unwrap();
            assert_eq!(response.status(), 200);
            let body = axum::body::to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
            let answer: Value = serde_json::from_slice(&body).unwrap();
            let rows = answer["rows"].as_array().unwrap();
            rows.iter().map(|row| row["item"]["event"]["content_text"].as_str().unwrap().to_owned()).collect::<Vec<_>>()
        }
    };
    assert_eq!(newest().await, ["row 1098", "row 1099"]);
    // Whatever is read from here on is what the first read kept, and new rows.
    fs::remove_dir_all(&state.objects_root).unwrap();
    fs::create_dir_all(&state.objects_root).unwrap();
    commit(ROWS, end).await;
    assert_eq!(newest().await, ["row 1099", "row 1100"]);
    // The turn is all held, not only the rows shown: its prompt included.
    assert!(state.render_object_cache.len() as i64 > ROWS);
    state.lifecycle.cancel.cancel();
}

/// A live session is many small objects, more than one manifest read lists.
/// Its newest rows, a window opened from its first one, and a full body from
/// its end are all still there.
#[tokio::test]
async fn a_session_of_many_small_objects_is_read_to_both_ends() {
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    let tmp = TempDir::new("many-objects");
    let host = Arc::new(HostContext::from_env().unwrap());
    let tenant = open_test_tenant(host, &tmp.path, "tenant-many-objects");
    let state = tenant.app_state();
    let id = Uuid::new_v4();
    let (epoch, generation) = (Uuid::new_v4(), Uuid::new_v4());
    create_console_prompt(&state, id, "claude", "ask", Utc::now() - chrono::Duration::seconds(5), None).await;
    const ROWS: usize = 520;
    let mut end = 0;
    for n in 0..ROWS {
        let (event, text) = (format!("ev-{n}"), format!("row {n}"));
        let role = if n % 200 == 0 { "user" } else { "assistant" };
        end = commit_transcript_rows(&state, id, epoch, generation, end, n as i64, &[(&event, role, &text)]).await;
    }
    let app = crate::build_router(state.clone(), false);
    let send = |request: Request<Body>| {
        let app = app.clone();
        async move {
            let response = app.oneshot(request).await.unwrap();
            assert_eq!(response.status(), 200);
            let body = axum::body::to_bytes(response.into_body(), 16 * 1024 * 1024).await.unwrap();
            serde_json::from_slice::<Value>(&body).unwrap()
        }
    };
    let transcript = |ask: Value| {
        send(
            Request::post(format!("/api/timeline/sessions/{id}/transcript"))
                .header("content-type", "application/json")
                .body(Body::from(ask.to_string()))
                .unwrap(),
        )
    };
    let texts = |answer: &Value| -> Vec<String> {
        let rows = answer["rows"].as_array().unwrap().iter();
        rows.filter_map(|row| row["item"]["event"]["content_text"].as_str().map(str::to_owned)).collect()
    };
    let expected = |from: usize| -> Vec<String> { (from..ROWS).map(|n| format!("row {n}")).collect() };

    let newest = transcript(json!({"limit": 3})).await;
    assert_eq!(texts(&newest), expected(ROWS - 3));
    let all = transcript(json!({"start": newest["start"], "extend": 2000})).await;
    assert_eq!(texts(&all), expected(0));
    assert_eq!(all["has_older"], false);
    let reached = transcript(json!({"reach": "ev-30"})).await;
    assert_eq!(texts(&reached), expected(10));
    let nowhere = transcript(json!({"reach": "no such row", "limit": 3})).await;
    assert_eq!(texts(&nowhere), expected(ROWS - 3));

    // An old window opens later than it did once too much came after it.
    for (limit, first) in [(5, ROWS - 5), (ROWS, 10)] {
        let bounded = transcript(json!({"start": reached["start"], "limit": limit})).await;
        assert_eq!(texts(&bounded), expected(first));
    }

    // A place and a row read before a rebuild still name the same rows.
    let last = newest["rows"][2]["item"]["event"]["cursor"].as_str().unwrap();
    let mut rebuilt = crate::transcript_render::decode_render_detail_cursor_token(last).unwrap();
    rebuilt.render_generation = Uuid::new_v4();
    let rebuilt = crate::transcript_render::render_detail_cursor_token(&rebuilt).unwrap();
    assert_eq!(texts(&transcript(json!({"start": rebuilt})).await), expected(ROWS - 1));
    // Where the rebuild moved the place held, the reader keeps the length of
    // chat they had, no more than the most they asked for, and what they
    // asked for beyond it.
    let have = "other---".repeat(100);
    for (ask, rows) in [(json!({}), 100), (json!({"limit": 60}), 60), (json!({"limit": 20}), 20), (json!({"extend": 20}), 120)] {
        let mut body = json!({"start": rebuilt, "have": have});
        body.as_object_mut().unwrap().extend(ask.as_object().unwrap().clone());
        assert_eq!(texts(&transcript(body).await), expected(ROWS - rows), "{ask}");
    }
    // Also where the place still leaves some of it: 90 rows from here on.
    let mut near = crate::transcript_render::decode_render_detail_cursor_token(all["rows"][ROWS - 90]["item"]["event"]["cursor"].as_str().unwrap()).unwrap();
    near.render_generation = Uuid::new_v4();
    let near = crate::transcript_render::render_detail_cursor_token(&near).unwrap();
    let extended = transcript(json!({"start": near, "have": have, "extend": 20})).await;
    assert_eq!(texts(&extended), expected(ROWS - 120));
    for cursor in [last, &rebuilt] {
        let uri = format!("/api/timeline/sessions/{id}/event-bodies?cursor={cursor}");
        let bodies = send(Request::get(uri).body(Body::empty()).unwrap()).await;
        assert_eq!(bodies["events"][0]["content_text"], format!("row {}", ROWS - 1), "{bodies}");
    }
    state.lifecycle.cancel.cancel();
}
