use std::collections::BTreeMap;
use std::fs;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{header, HeaderMap, StatusCode};
use axum::Router;
use chrono::{Duration as ChronoDuration, Utc};
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use uuid::Uuid;

use crate::AppState;

use super::config::*;
use super::*;
use axum::body::to_bytes;
use axum::http::{Method, Request};
use std::future::IntoFuture;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tower::ServiceExt;

use crate::auth::AuthConfig;
use crate::context::{CatalogConfig, HostContext, SearchConfig, TenantConfig, TenantContext};

fn test_secret(parts: &[&str]) -> String {
    parts.join("-")
}

fn make_temp_dir(prefix: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "longhouse-utility-{prefix}-{}",
        Uuid::new_v4().simple()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

struct TestTenant {
    _ctx: TenantContext,
    state: AppState,
    router: Router,
    root: PathBuf,
}

impl Drop for TestTenant {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

async fn sign_session_jwt(state: &AppState, owner_id: i64) -> String {
    crate::routes_auth::test_session_token(state, owner_id).await
}

fn open_test_tenant(
    name: &str,
    auth_disabled: bool,
    utility_cfg: UtilityConfig,
    internal_secret: Option<String>,
    enable_e2e_reset: bool,
) -> TestTenant {
    open_test_tenant_with(
        name,
        auth_disabled,
        utility_cfg,
        internal_secret,
        enable_e2e_reset,
        |_| {},
    )
}

fn open_test_tenant_with(
    name: &str,
    auth_disabled: bool,
    mut utility_cfg: UtilityConfig,
    internal_secret: Option<String>,
    enable_e2e_reset: bool,
    configure: impl FnOnce(&mut TenantConfig),
) -> TestTenant {
    let root = make_temp_dir(name);
    let db_path = root.join("live.db");
    let search_db_path = root.join("search.db");
    let objects_root = root.join("objects-v2");
    let data_dir = root.join("data");
    fs::create_dir_all(&objects_root).unwrap();
    fs::create_dir_all(&data_dir).unwrap();

    let host = Arc::new(HostContext::from_env().unwrap());
    let jwt_secret = test_secret(&["jwt", name, "0123456789abcdef"]);
    let mut tenant_cfg = TenantConfig::from_cli_and_env(
        Some(db_path),
        None,
        None,
        Some(search_db_path),
        None,
        Some(objects_root),
        Some(format!("boot-{name}")),
        AuthConfig {
            auth_disabled,
            jwt_secret: Some(jwt_secret.clone()),
            default_owner_id: 1,
            control_plane_auth: false,
        },
    )
    .unwrap();
    tenant_cfg.tenant_id = name.to_string();
    tenant_cfg.data_dir = data_dir;
    tenant_cfg.internal_api_secret = internal_secret;
    tenant_cfg.public_origin_configured = false;
    if let CatalogConfig::InProcess {
        ref mut e2e_reset_enabled,
        ..
    } = tenant_cfg.catalog
    {
        *e2e_reset_enabled = enable_e2e_reset;
    }
    if let SearchConfig::InProcess {
        ref mut e2e_reset_enabled,
        ..
    } = tenant_cfg.search
    {
        *e2e_reset_enabled = enable_e2e_reset;
    }
    utility_cfg.e2e_reset_enabled = enable_e2e_reset;

    tenant_cfg.utility = utility_cfg;
    configure(&mut tenant_cfg);
    let ctx = TenantContext::open(host, tenant_cfg).unwrap();
    let state = ctx.app_state();
    let router = router().with_state(state.clone());
    TestTenant {
        _ctx: ctx,
        state,
        router,
        root,
    }
}

async fn send_req(router: &Router, req: Request<Body>) -> (StatusCode, HeaderMap, Vec<u8>) {
    let resp = router.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let headers = resp.headers().clone();
    let bytes = to_bytes(resp.into_body(), 16 * 1024 * 1024)
        .await
        .unwrap()
        .to_vec();
    (status, headers, bytes)
}

async fn seed_owner(state: &AppState, email: &str, role: &str) -> i64 {
    let res = state
        .catalog
        .call(
            "auth.user.resolve_local.v2",
            json!({
                "email": email,
                "provider": "local",
                "provider_user_id": "local-user-1",
                "role": role,
                "adopt_existing": true,
                "require_email_match": false,
                "promote_role": true,
                "max_users": Value::Null,
            }),
        )
        .await
        .unwrap();
    res["user"]["id"].as_i64().unwrap()
}

/// Minimal pure-Rust PKZIP reader for test verification of StoredZipWriter output.
fn parse_stored_zip(zip: &[u8]) -> BTreeMap<String, Vec<u8>> {
    assert!(zip.len() >= 22, "zip too short");
    let eocd_pos = zip.len() - 22;
    assert_eq!(&zip[eocd_pos..eocd_pos + 4], &0x0605_4b50u32.to_le_bytes());
    let entry_count = u16::from_le_bytes([zip[eocd_pos + 10], zip[eocd_pos + 11]]) as usize;
    let cd_offset = u32::from_le_bytes([
        zip[eocd_pos + 16],
        zip[eocd_pos + 17],
        zip[eocd_pos + 18],
        zip[eocd_pos + 19],
    ]) as usize;

    let mut files = BTreeMap::new();
    let mut pos = cd_offset;
    for _ in 0..entry_count {
        assert_eq!(&zip[pos..pos + 4], &0x0201_4b50u32.to_le_bytes());
        let crc = u32::from_le_bytes([zip[pos + 16], zip[pos + 17], zip[pos + 18], zip[pos + 19]]);
        let size = u32::from_le_bytes([zip[pos + 24], zip[pos + 25], zip[pos + 26], zip[pos + 27]])
            as usize;
        let name_len = u16::from_le_bytes([zip[pos + 28], zip[pos + 29]]) as usize;
        let local_off =
            u32::from_le_bytes([zip[pos + 42], zip[pos + 43], zip[pos + 44], zip[pos + 45]])
                as usize;
        let name = String::from_utf8(zip[pos + 46..pos + 46 + name_len].to_vec()).unwrap();
        pos += 46 + name_len;

        // Verify local file header matches central directory
        assert_eq!(
            &zip[local_off..local_off + 4],
            &0x0403_4b50u32.to_le_bytes()
        );
        let local_name_len =
            u16::from_le_bytes([zip[local_off + 26], zip[local_off + 27]]) as usize;
        let data_start = local_off + 30 + local_name_len;
        let data = zip[data_start..data_start + size].to_vec();
        assert_eq!(crc32_ieee(&data), crc, "CRC32 mismatch for {name}");
        files.insert(name, data);
    }
    files
}

#[test]
fn stored_zip_writer_produces_valid_pkzip_with_exact_crc32_and_contents() {
    // IEEE CRC-32 standard check vector: "123456789" -> 0xCBF43926
    assert_eq!(crc32_ieee(b"123456789"), 0xCBF4_3926);

    let mut writer = StoredZipWriter::new(Utc::now());
    writer.add_file("README.txt", b"hello longhouse\n").unwrap();
    writer
        .add_file("sessions/abc/manifest.json", br#"{"ok":true}"#)
        .unwrap();
    let archive = writer.finish().unwrap();

    let entries = parse_stored_zip(&archive);
    assert_eq!(entries.len(), 2);
    assert_eq!(entries["README.txt"], b"hello longhouse\n");
    assert_eq!(entries["sessions/abc/manifest.json"], br#"{"ok":true}"#);
}

#[tokio::test]
async fn gdpr_export_poll_cannot_overwrite_a_completed_job() {
    let tenant = open_test_tenant("export-poll", true, UtilityConfig::default(), None, false);
    let state = &tenant.state;
    let mut status = ExportStatus {
        export_id: "trial".to_string(),
        owner_id: 1,
        state: "running".to_string(),
        created_at: Utc::now().to_rfc3339(),
        sessions_total: 1,
        sessions_done: 0,
        files_written: 0,
        bytes_written: 0,
        finished_at: None,
        expires_at: None,
        filename: None,
        zip_bytes: None,
        error: None,
    };
    let stale_poll = status.clone();
    status.state = "ready".to_string();
    status.sessions_done = 1;
    exports::write_export_status_disk(state, &status);
    state.utility.exports.lock().unwrap().upsert(status);

    let observed = exports::normalize_export_status(state, stale_poll);
    assert_eq!(observed.state, "ready");
    assert_eq!(observed.sessions_done, 1);
    assert_eq!(exports::load_owner_exports(state, 1)[0].state, "ready");
    state.utility.exports.lock().unwrap().clear_all();
    assert_eq!(
        exports::get_owner_export(state, 1, "trial").unwrap().state,
        "ready"
    );

    // An unfinished record with no live task really was interrupted.
    let mut abandoned = observed;
    abandoned.export_id = "interrupted".to_string();
    abandoned.state = "running".to_string();
    exports::write_export_status_disk(state, &abandoned);
    assert_eq!(
        exports::get_owner_export(state, 1, "interrupted")
            .unwrap()
            .state,
        "failed"
    );
}

#[tokio::test]
async fn gdpr_export_lifecycle_download_delete_and_session_deletion_contract() {
    let tenant = open_test_tenant("gdpr", true, UtilityConfig::default(), None, false);
    let _owner_id = seed_owner(&tenant.state, "owner@test.local", "ADMIN").await;

    // 1. Start export -> 202 Accepted
    let (st, _, body) = send_req(
        &tenant.router,
        Request::builder()
            .method(Method::POST)
            .uri("/api/user-data/exports")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::ACCEPTED);
    let created: Value = serde_json::from_slice(&body).unwrap();
    let export_id = created["export_id"].as_str().unwrap().to_string();

    // 2. Poll until ready
    let mut ready = false;
    for _ in 0..50 {
        let (st_g, _, b_g) = send_req(
            &tenant.router,
            Request::builder()
                .method(Method::GET)
                .uri(format!("/api/user-data/exports/{export_id}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st_g, StatusCode::OK);
        let v: Value = serde_json::from_slice(&b_g).unwrap();
        if v["state"] == "ready" {
            assert!(v["download_url"].as_str().unwrap().ends_with("/download"));
            ready = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(ready, "export job did not finish in time");

    // 3. Download ZIP and verify PKZIP integrity
    let (st_dl, hdrs_dl, zip_bytes) = send_req(
        &tenant.router,
        Request::builder()
            .method(Method::GET)
            .uri(format!("/api/user-data/exports/{export_id}/download"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(st_dl, StatusCode::OK);
    assert_eq!(
        hdrs_dl.get(header::CONTENT_TYPE).unwrap(),
        "application/zip"
    );
    let parsed = parse_stored_zip(&zip_bytes);
    assert!(parsed.contains_key("README.txt"));
    assert!(parsed.contains_key("manifest.json"));

    // 4. List exports
    let (st_ls, _, b_ls) = send_req(
        &tenant.router,
        Request::builder()
            .method(Method::GET)
            .uri("/api/user-data/exports")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(st_ls, StatusCode::OK);
    let list: Value = serde_json::from_slice(&b_ls).unwrap();
    assert_eq!(list.as_array().unwrap().len(), 1);

    // 5. Delete export -> 204
    let (st_del, _, _) = send_req(
        &tenant.router,
        Request::builder()
            .method(Method::DELETE)
            .uri(format!("/api/user-data/exports/{export_id}"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(st_del, StatusCode::NO_CONTENT);

    // 6. Session deletion of nonexistent session -> 404 (no oracle)
    let missing_sid = Uuid::new_v4().hyphenated().to_string();
    let (st_miss, _, _) = send_req(
        &tenant.router,
        Request::builder()
            .method(Method::DELETE)
            .uri(format!("/api/user-data/sessions/{missing_sid}"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(st_miss, StatusCode::NOT_FOUND);

    // 7. Seed a session and verify deletion contract (`complete`, `partial`, `tiers`)
    let sid = Uuid::new_v4().hyphenated().to_string();
    let now_str = Utc::now().to_rfc3339();
    let _ = tenant
        .state
        .catalog
        .call(
            "session.launch.local.create.v2",
            json!({
                "launch": {
                    "owner_id": 1,
                    "git_repo": Value::Null,
                    "git_branch": Value::Null,
                    "started_at": now_str,
                    "expires_at": (Utc::now() + ChronoDuration::minutes(5)).to_rfc3339(),
                    "plan": {
                        "session_id": sid,
                        "provider": "codex",
                        "provider_session_id": Uuid::new_v4().hyphenated().to_string(),
                        "device_id": "dev-gdpr",
                        "cwd": "/tmp",
                        "project": "gdpr",
                        "display_name": "GDPR test",
                        "managed_session_name": "gdpr-1",
                        "permission_mode": "bypass",
                        "launch_actor": "human_shell",
                        "launch_surface": "terminal",
                        "environment": "dev",
                        "origin_kind": "helm",
                        "hidden_from_default_timeline": 0,
                        "managed_transport": "codex_app_server",
                        "attach_command": "",
                        "provider_config": {},
                    }
                }
            }),
        )
        .await
        .unwrap();

    let (st_ds, _, b_ds) = send_req(
        &tenant.router,
        Request::builder()
            .method(Method::DELETE)
            .uri(format!("/api/user-data/sessions/{sid}"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(st_ds, StatusCode::OK);
    let del_resp: Value = serde_json::from_slice(&b_ds).unwrap();
    assert_eq!(del_resp["session_id"], sid);
    assert!(del_resp["complete"].is_boolean());
    assert!(del_resp["partial"].is_array());
    assert_eq!(del_resp["tiers"].as_array().unwrap().len(), 7);
    assert_eq!(del_resp["tiers"][6]["name"], "backups");
    assert_eq!(del_resp["tiers"][6]["state"], "ages_out");
}

#[tokio::test]
async fn bug_reports_create_manifest_file_fetch_and_path_traversal_refusal() {
    let tenant = open_test_tenant("reports", true, UtilityConfig::default(), None, false);
    let _owner_id = seed_owner(&tenant.state, "owner@test.local", "ADMIN").await;

    let boundary = "----LonghouseReportTestBoundary";
    let mut mp = Vec::new();
    mp.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"description\"\r\n\r\nPhone button broke\r\n\
             --{boundary}\r\nContent-Disposition: form-data; name=\"context_json\"\r\n\r\n{{\"screen\":\"timeline\"}}\r\n\
             --{boundary}\r\nContent-Disposition: form-data; name=\"files\"; filename=\"shot.png\"\r\nContent-Type: image/png\r\n\r\n"
        )
        .as_bytes(),
    );
    mp.extend_from_slice(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 1, 2, 3]);
    mp.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());

    let (st, _, body) = send_req(
        &tenant.router,
        Request::builder()
            .method(Method::POST)
            .uri("/api/reports")
            .header(
                header::CONTENT_TYPE,
                format!("multipart/form-data; boundary={boundary}"),
            )
            .body(Body::from(mp))
            .unwrap(),
    )
    .await;
    assert_eq!(
        st,
        StatusCode::OK,
        "body={}",
        String::from_utf8_lossy(&body)
    );
    let created: Value = serde_json::from_slice(&body).unwrap();
    let report_id = created["report_id"].as_str().unwrap().to_string();
    assert_eq!(created["files"].as_array().unwrap().len(), 3);

    // Fetch manifest
    let (st_m, _, b_m) = send_req(
        &tenant.router,
        Request::builder()
            .method(Method::GET)
            .uri(format!("/api/agents/reports/{report_id}/manifest"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(st_m, StatusCode::OK);
    let manifest: Value = serde_json::from_slice(&b_m).unwrap();
    assert_eq!(manifest["report_id"], report_id);

    // Fetch valid image file
    let (st_f, hdrs_f, b_f) = send_req(
        &tenant.router,
        Request::builder()
            .method(Method::GET)
            .uri(format!("/api/agents/reports/{report_id}/files/image-0.png"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(st_f, StatusCode::OK);
    assert_eq!(hdrs_f.get(header::CONTENT_TYPE).unwrap(), "image/png");
    assert_eq!(&b_f[..4], &[0x89, b'P', b'N', b'G']);

    // Refuse path traversal (`..` / encoded slash)
    for bad in ["..%2Fmanifest.json", "..", ".hidden", "sub%2Ffile.png"] {
        let (st_bad, _, _) = send_req(
            &tenant.router,
            Request::builder()
                .method(Method::GET)
                .uri(format!("/api/agents/reports/{report_id}/files/{bad}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st_bad, StatusCode::NOT_FOUND, "bad path {bad} must 404");
    }
}

#[tokio::test]
async fn telemetry_ingestion_ring_buffers_canary_selfcheck_and_latency_summary() {
    let canary_tok = test_secret(&["canary", "tok", "98765"]);
    let mut cfg = UtilityConfig::default();
    cfg.canary_token = Some(canary_tok.clone());
    cfg.funnel_facts_enabled = true;
    cfg.funnel_usage_enabled = true;

    let tenant = open_test_tenant("telemetry", false, cfg, None, false);
    let owner_id = seed_owner(&tenant.state, "owner@test.local", "ADMIN").await;
    let admin_jwt = sign_session_jwt(&tenant.state, owner_id).await;

    let now_ms = Utc::now().timestamp_millis();
    // 1. Client render beacon (public, no auth)
    let (st_r, _, b_r) = send_req(
        &tenant.router,
        Request::builder()
            .method(Method::POST)
            .uri("/api/telemetry/client-render")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({
                    "event_id": "evt-1",
                    "surface": "web",
                    "managed": true,
                    "emitted_at_ms": now_ms - 120,
                    "rendered_at_ms": now_ms,
                    "clock_skew_ms": 0,
                    "server_fanout_at_ms": now_ms - 80,
                    "client_received_at_ms": now_ms - 20
                })
                .to_string(),
            ))
            .unwrap(),
    )
    .await;
    assert_eq!(st_r, StatusCode::OK);
    let r_json: Value = serde_json::from_slice(&b_r).unwrap();
    assert_eq!(r_json["accepted"], 1);

    // 2. Latency summary (admin)
    let (st_ls, _, b_ls) = send_req(
        &tenant.router,
        Request::builder()
            .method(Method::GET)
            .uri("/api/telemetry/latency-summary?window_s=900")
            .header(header::AUTHORIZATION, format!("Bearer {admin_jwt}"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(st_ls, StatusCode::OK);
    let ls: Value = serde_json::from_slice(&b_ls).unwrap();
    assert_eq!(ls["groups"][0]["count"], 1);
    assert_eq!(ls["groups"][0]["p50_ms"], 120.0);

    // 2b. Timeline paint, transcript latency (with X-Longhouse-Server-Ms), and client diagnostics
    let (st_tp, _, _) = send_req(
        &tenant.router,
        Request::builder()
            .method(Method::POST)
            .uri("/api/telemetry/timeline-paint")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({
                    "surface": "web",
                    "clock_skew_ms": 0,
                    "samples": [{"view": "timeline", "arrival_to_paint_ms": 14.5}]
                })
                .to_string(),
            ))
            .unwrap(),
    )
    .await;
    assert_eq!(st_tp, StatusCode::OK);

    let (st_tl, hdrs_tl, _) = send_req(
        &tenant.router,
        Request::builder()
            .method(Method::POST)
            .uri("/api/telemetry/transcript-latency")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({
                    "surface": "web",
                    "samples": [{
                        "trace": {"p": 1.0},
                        "wake_to_rows_ms": 12.0,
                        "commit_to_paint_ms": 4.0,
                        "via": "wake"
                    }]
                })
                .to_string(),
            ))
            .unwrap(),
    )
    .await;
    assert_eq!(st_tl, StatusCode::OK);
    assert!(hdrs_tl.contains_key("x-longhouse-server-ms"));
    let transcript_path = tenant
        .state
        .utility
        .transcript_latency
        .transcript_path(std::time::Duration::from_secs(3600));
    let painted = transcript_path
        .iter()
        .find(|h| h["hop"] == "client_wake_to_rows")
        .expect("the beacon's browser hop is reported");
    assert_eq!(painted["n"], 1);

    let (st_cd, _, b_cd) = send_req(
        &tenant.router,
        Request::builder()
            .method(Method::POST)
            .uri("/api/telemetry/client-diagnostics")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({
                    "surface": "ios",
                    "entries": [{"at_ms": now_ms, "stage": "connect", "detail": "ok"}]
                })
                .to_string(),
            ))
            .unwrap(),
    )
    .await;
    assert_eq!(st_cd, StatusCode::OK);
    assert_eq!(
        serde_json::from_slice::<Value>(&b_cd).unwrap()["accepted"],
        1
    );

    // 3. Web vitals
    let (st_wv, _, b_wv) = send_req(
        &tenant.router,
        Request::builder()
            .method(Method::POST)
            .uri("/api/telemetry/web-vitals")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({
                    "page": "/timeline/abc",
                    "vitals": [{"name": "LCP", "value": 850.0}, {"name": "CLS", "value": 0.02}]
                })
                .to_string(),
            ))
            .unwrap(),
    )
    .await;
    assert_eq!(st_wv, StatusCode::OK);
    assert_eq!(
        serde_json::from_slice::<Value>(&b_wv).unwrap()["accepted"],
        2
    );

    // 4. Usage beacon (browser authenticated)
    let (st_u, _, _) = send_req(
        &tenant.router,
        Request::builder()
            .method(Method::POST)
            .uri("/api/telemetry/usage")
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::AUTHORIZATION, format!("Bearer {admin_jwt}"))
            .body(Body::from("\"timeline_visible\""))
            .unwrap(),
    )
    .await;
    assert_eq!(st_u, StatusCode::NO_CONTENT);

    // 5. Canary observation (missing token -> 401; valid token -> 200)
    let (st_c_unauth, _, _) = send_req(
        &tenant.router,
        Request::builder()
            .method(Method::POST)
            .uri("/api/telemetry/canary-observation")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({"canary_seq": 10, "hop": "ingest", "surface": "producer", "latency_ms": 40})
                    .to_string(),
            ))
            .unwrap(),
    )
    .await;
    assert_eq!(st_c_unauth, StatusCode::UNAUTHORIZED);

    for (hop, surface, lat) in [("ingest", "producer", 40), ("sse", "observer", 85)] {
        let (st_c, _, _) = send_req(
            &tenant.router,
            Request::builder()
                .method(Method::POST)
                .uri("/api/telemetry/canary-observation")
                .header(header::CONTENT_TYPE, "application/json")
                .header("x-canary-token", &canary_tok)
                .body(Body::from(
                    json!({"canary_seq": 10, "hop": hop, "surface": surface, "latency_ms": lat})
                        .to_string(),
                ))
                .unwrap(),
        )
        .await;
        assert_eq!(st_c, StatusCode::OK);
    }

    // 5b. Canary session lookup
    let (st_cs, _, b_cs) = send_req(
        &tenant.router,
        Request::builder()
            .method(Method::GET)
            .uri("/api/telemetry/canary-session")
            .header("x-canary-token", &canary_tok)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(st_cs, StatusCode::OK);
    assert!(serde_json::from_slice::<Value>(&b_cs)
        .unwrap()
        .as_object()
        .unwrap()
        .contains_key("session_id"));

    // 6. Selfcheck
    let (st_sc, _, b_sc) = send_req(
        &tenant.router,
        Request::builder()
            .method(Method::GET)
            .uri("/api/telemetry/selfcheck")
            .header("x-canary-token", &canary_tok)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(st_sc, StatusCode::OK);
    let sc: Value = serde_json::from_slice(&b_sc).unwrap();
    assert_eq!(sc["ok"], true);
    assert_eq!(sc["seq"]["gap"], 0);
    assert_eq!(sc["metrics"]["sse_p95_ms"], 85.0);
}

#[tokio::test]
async fn speed_paint_counts_match_the_slo_beyond_a_thousand_samples() {
    let tenant = open_test_tenant("speed-paint", true, UtilityConfig::default(), None, false);
    let app = crate::build_router(tenant.state.clone(), false);
    let samples = vec![json!({"view": "rail", "arrival_to_paint_ms": 20.0}); 100];
    for _ in 0..11 {
        let req = Request::post("/api/telemetry/timeline-paint")
            .header("content-type", "application/json")
            .body(Body::from(json!({"samples": samples}).to_string()))
            .unwrap();
        assert_eq!(send_req(&app, req).await.0, StatusCode::OK);
    }
    {
        let mut telemetry = tenant.state.utility.telemetry.lock().unwrap();
        let now = std::time::Instant::now();
        let ttfb = telemetry.web_vitals.entry("TTFB".to_owned()).or_default();
        ttfb.push_back((now - Duration::from_secs(7200), 900.0));
        ttfb.push_back((now, 50.0));
    }
    for (window, count) in [("1h", 1), ("24h", 2)] {
        let req = Request::get(format!("/api/speed?window={window}"))
            .body(Body::empty())
            .unwrap();
        let (status, _, body) = send_req(&app, req).await;
        assert_eq!(status, StatusCode::OK);
        let snap: Value = serde_json::from_slice(&body).unwrap();
        let paint = &snap["read_path"][1];
        let slo = snap["slos"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["id"] == "client_paint")
            .unwrap();
        assert_eq!(paint["n"], 1100);
        assert_eq!(paint["n"], slo["n"]);
        assert_eq!(paint["p95_ms"], slo["p95_ms"]);
        let ttfb = snap["web_vitals"]
            .as_array()
            .unwrap()
            .iter()
            .find(|v| v["name"] == "TTFB")
            .unwrap();
        assert_eq!(ttfb["n"], count);
    }
}

#[tokio::test]
async fn speed_slos_count_requests_by_route_template_in_the_selfcheck_and_speed_page() {
    let canary_tok = test_secret(&["canary", "tok", "slos"]);
    let cfg = UtilityConfig {
        canary_token: Some(canary_tok.clone()),
        ..Default::default()
    };
    let tenant = open_test_tenant("speed-slos", true, cfg, None, false);
    let app = crate::build_router(tenant.state.clone(), false);
    for _ in 0..20 {
        let uri = format!("/api/timeline/sessions/{}/workspace", Uuid::new_v4());
        send_req(&app, Request::get(uri).body(Body::empty()).unwrap()).await;
    }
    let get_json = |uri: &str| {
        let req = Request::get(uri)
            .header("x-canary-token", &canary_tok)
            .body(Body::empty())
            .unwrap();
        let app = app.clone();
        async move {
            let (status, _, body) = send_req(&app, req).await;
            assert_eq!(status, StatusCode::OK);
            serde_json::from_slice::<Value>(&body).unwrap()
        }
    };
    let row = |slos: &Value, id: &str| {
        slos.as_array()
            .unwrap()
            .iter()
            .find(|r| r["id"] == id)
            .cloned()
            .unwrap()
    };

    let selfcheck = get_json("/api/telemetry/selfcheck").await;
    // longhouse-deploy-calm joins the writer's post-open window to the deploy
    // attempt by runtime epoch.
    let after_open = &selfcheck["writer_after_open"];
    assert_eq!(after_open["available"], true, "{after_open}");
    assert_eq!(
        after_open["recent"][0]["runtime_epoch"],
        json!(tenant.state.admission.runtime_epoch)
    );
    let verdict = selfcheck["speed"].clone();
    assert_eq!(verdict["available"], true);
    assert_eq!(verdict["ok"], true, "{verdict}");
    let detail = row(&verdict["slos"], "session_detail");
    assert_eq!(detail["n"], 20);
    assert_eq!(detail["status"], "pass");
    assert_eq!(row(&verdict["slos"], "state_push")["status"], "no_data");

    let speed = get_json("/api/speed?window=24h").await;
    let detail = row(&speed["slos"], "session_detail");
    assert_eq!(detail["n"], 20);
    assert_eq!(detail["target_ms"], 500.0);
    assert!(row(&speed["slos"], "hot_api")["n"].as_u64() >= Some(20));
    // The page carries the hops measured outside the request ledger too.
    let hops = |path: &str| -> Vec<String> {
        speed[path]
            .as_array()
            .unwrap()
            .iter()
            .map(|hop| hop["hop"].as_str().unwrap().to_string())
            .collect()
    };
    assert_eq!(hops("write_path"), ["machine_ship", "ingest_request"]);
    assert_eq!(hops("read_path"), ["server_paint", "arrival_paint"]);
}

#[tokio::test]
async fn admin_reset_is_gated_and_super_admin_status_checks_allowlist() {
    let mut cfg = UtilityConfig::default();
    cfg.admin_emails = vec!["boss@test.local".to_string()];

    // e2e_reset_enabled = false -> must refuse reset with 403
    let tenant_prod = open_test_tenant("admin-prod", false, cfg.clone(), None, false);
    let admin_id = seed_owner(&tenant_prod.state, "boss@test.local", "ADMIN").await;
    let admin_jwt = sign_session_jwt(&tenant_prod.state, admin_id).await;

    // Unauthenticated -> 401
    let (st_unauth, _, _) = send_req(
        &tenant_prod.router,
        Request::builder()
            .method(Method::POST)
            .uri("/api/admin/reset-database")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(st_unauth, StatusCode::UNAUTHORIZED);

    let (st_sa, _, b_sa) = send_req(
        &tenant_prod.router,
        Request::builder()
            .method(Method::GET)
            .uri("/api/admin/super-admin-status")
            .header(header::AUTHORIZATION, format!("Bearer {admin_jwt}"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(st_sa, StatusCode::OK);
    assert_eq!(
        serde_json::from_slice::<Value>(&b_sa).unwrap()["is_super_admin"],
        true
    );

    let (st_refused, _, _) = send_req(
        &tenant_prod.router,
        Request::builder()
            .method(Method::POST)
            .uri("/api/admin/reset-database")
            .header(header::AUTHORIZATION, format!("Bearer {admin_jwt}"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(st_refused, StatusCode::FORBIDDEN);

    // e2e_reset_enabled = true -> allowed
    let tenant_e2e = open_test_tenant("admin-e2e", false, cfg, None, true);
    let e2e_admin_id = seed_owner(&tenant_e2e.state, "boss@test.local", "ADMIN").await;
    let e2e_jwt = sign_session_jwt(&tenant_e2e.state, e2e_admin_id).await;

    // Configure test session runtime in test:e2e
    let test_sid = Uuid::new_v4().hyphenated().to_string();
    let (st_rt, _, b_rt) = send_req(
        &tenant_e2e.router,
        Request::builder()
            .method(Method::POST)
            .uri(format!("/api/admin/test/sessions/{test_sid}/runtime"))
            .header(header::AUTHORIZATION, format!("Bearer {e2e_jwt}"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({"provider": "codex", "project": "e2e"}).to_string(),
            ))
            .unwrap(),
    )
    .await;
    assert_eq!(
        st_rt,
        StatusCode::OK,
        "body={}",
        String::from_utf8_lossy(&b_rt)
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&b_rt).unwrap()["execution_home"],
        "managed_local"
    );

    let (st_ok, _, b_ok) = send_req(
        &tenant_e2e.router,
        Request::builder()
            .method(Method::POST)
            .uri("/api/admin/reset-database")
            .header(header::AUTHORIZATION, format!("Bearer {e2e_jwt}"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(
        st_ok,
        StatusCode::OK,
        "body={}",
        String::from_utf8_lossy(&b_ok)
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&b_ok).unwrap()["operation"],
        "clear_data"
    );
}

#[tokio::test]
async fn internal_endpoints_require_secret_and_mint_valid_zms_token() {
    let secret = test_secret(&["internal", "api", "secret", "42"]);
    let mut cfg = UtilityConfig::default();
    cfg.funnel_facts_enabled = true;
    cfg.instance_id = Some("tenant-x".to_string());
    let tenant = open_test_tenant("internal", true, cfg, Some(secret.clone()), false);
    let _ = seed_owner(&tenant.state, "owner@test.local", "ADMIN").await;

    // Missing header -> 401
    let (st_no, _, _) = send_req(
        &tenant.router,
        Request::builder()
            .method(Method::GET)
            .uri("/api/internal/funnel")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(st_no, StatusCode::UNAUTHORIZED);

    // Valid secret -> funnel document
    let (st_f, _, b_f) = send_req(
        &tenant.router,
        Request::builder()
            .method(Method::GET)
            .uri("/api/internal/funnel")
            .header("x-internal-token", &secret)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(st_f, StatusCode::OK);
    let funnel: Value = serde_json::from_slice(&b_f).unwrap();
    assert_eq!(funnel["schema"], FUNNEL_SCHEMA);

    // Mint machine summary token -> zms_...
    let (st_t, _, b_t) = send_req(
        &tenant.router,
        Request::builder()
            .method(Method::POST)
            .uri("/api/internal/machine-summary-token?days=30")
            .header("x-internal-token", &secret)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(st_t, StatusCode::OK);
    let minted: Value = serde_json::from_slice(&b_t).unwrap();
    assert!(minted["token"].as_str().unwrap().starts_with("zms_"));
    assert_eq!(minted["scope"], MACHINE_SUMMARY_SCOPE);
    let token = minted["token"].as_str().unwrap();
    let router = crate::routes_workspace::router().with_state(tenant.state.clone());
    let summary = "/api/agents/machines/summary";
    let wrong = super::internal::issue_machine_summary_token(&secret, 1, "tenant-y", 60).0;
    let expired = super::internal::issue_machine_summary_token(&secret, 1, "tenant-x", -1).0;
    let invalid = format!("{token}x");
    for (path, value, expected) in [
        (summary, token, StatusCode::OK),
        (summary, wrong.as_str(), StatusCode::UNAUTHORIZED),
        (summary, expired.as_str(), StatusCode::UNAUTHORIZED),
        (summary, invalid.as_str(), StatusCode::UNAUTHORIZED),
        ("/api/agents/machines/health", token, StatusCode::FORBIDDEN),
    ] {
        let req = Request::builder()
            .uri(path)
            .header("x-agents-token", value)
            .body(Body::empty())
            .unwrap();
        let (status, _, _) = send_req(&router, req).await;
        assert_eq!(status, expected, "{path}");
    }
}

#[tokio::test]
async fn metrics_endpoint_enforces_access_gate_and_returns_prometheus_text() {
    let metrics_tok = test_secret(&["metrics", "scrape", "tok"]);
    let mut cfg = UtilityConfig::default();
    cfg.metrics_token = Some(metrics_tok.clone());
    let tenant = open_test_tenant("metrics", true, cfg, None, false);

    // No peer info & no token -> 404 (hide existence)
    let (st_deny, _, _) = send_req(
        &tenant.router,
        Request::builder()
            .method(Method::GET)
            .uri("/metrics")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(st_deny, StatusCode::NOT_FOUND);

    // Direct loopback without forwarding headers -> 200
    let mut loop_req = Request::builder()
        .method(Method::GET)
        .uri("/metrics")
        .header(header::HOST, "127.0.0.1:8088")
        .body(Body::empty())
        .unwrap();
    loop_req
        .extensions_mut()
        .insert(axum::extract::ConnectInfo(SocketAddr::from((
            [127, 0, 0, 1],
            54321,
        ))));
    let (st_loop, hdrs, body) = send_req(&tenant.router, loop_req).await;
    assert_eq!(st_loop, StatusCode::OK);
    assert!(hdrs
        .get(header::CONTENT_TYPE)
        .unwrap()
        .to_str()
        .unwrap()
        .starts_with("text/plain"));
    let text = String::from_utf8(body).unwrap();
    assert!(text.contains("build_identity_info{"));
    assert!(text.contains("telemetry_health{component=\"metrics_export\"} 1"));
    assert!(text.contains("longhouse_runtime_requests_total{lane=\"rust\"}"));
    assert!(text.contains("longhouse_runtime_responses_total{class=\"5xx\"}"));

    // Bearer metrics token works even without loopback peer
    let (st_tok, _, _) = send_req(
        &tenant.router,
        Request::builder()
            .method(Method::GET)
            .uri("/metrics")
            .header(header::AUTHORIZATION, format!("Bearer {metrics_tok}"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(st_tok, StatusCode::OK);
}

#[tokio::test]
async fn models_system_providers_and_speed_endpoints_match_contracts() {
    let mut cfg = UtilityConfig::default();
    cfg.app_mode = "dev".to_string();
    cfg.llm_available = true;
    let tenant = open_test_tenant("misc", true, cfg, None, false);
    let _ = seed_owner(&tenant.state, "owner@test.local", "ADMIN").await;

    // GET /api/models/
    let (st_m, _, b_m) = send_req(
        &tenant.router,
        Request::builder()
            .method(Method::GET)
            .uri("/api/models/")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(st_m, StatusCode::OK);
    let models: Value = serde_json::from_slice(&b_m).unwrap();
    assert!(!models.as_array().unwrap().is_empty());

    // GET /api/system/info
    let (st_i, _, b_i) = send_req(
        &tenant.router,
        Request::builder()
            .method(Method::GET)
            .uri("/api/system/info")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(st_i, StatusCode::OK);
    let info: Value = serde_json::from_slice(&b_i).unwrap();
    assert_eq!(info["app_mode"], "dev");
    assert_eq!(info["auth_disabled"], true);

    // GET /api/system/capabilities
    let (st_c, _, b_c) = send_req(
        &tenant.router,
        Request::builder()
            .method(Method::GET)
            .uri("/api/system/capabilities")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(st_c, StatusCode::OK);
    let caps: Value = serde_json::from_slice(&b_c).unwrap();
    assert_eq!(caps["llm_available"], true);
    assert!(caps["embeddings_available"].is_boolean());

    // GET /api/agents/providers/action-coverage
    let (st_p, _, b_p) = send_req(
        &tenant.router,
        Request::builder()
            .method(Method::GET)
            .uri("/api/agents/providers/action-coverage?provider=codex")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(st_p, StatusCode::OK);
    let cov: Value = serde_json::from_slice(&b_p).unwrap();
    assert_eq!(cov["schema_version"], 1);
    assert_eq!(
        cov["providers"]["codex"]["actions"]["structured_question"]["state"],
        "supported"
    );
    assert_eq!(
        cov["providers"]["codex"]["actions"]["background_task_status"]["state"],
        "absent"
    );

    // GET /api/speed
    let (st_sp, _, b_sp) = send_req(
        &tenant.router,
        Request::builder()
            .method(Method::GET)
            .uri("/api/speed?window=1h")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(st_sp, StatusCode::OK);
    let speed: Value = serde_json::from_slice(&b_sp).unwrap();
    assert_eq!(speed["window"], "1h");
    assert_eq!(speed["window_seconds"], 3600);
    assert!(speed["web_vitals"].is_array());
    assert!(speed["catalog_writer"].is_object());
}

#[tokio::test]
async fn two_tenant_isolation_telemetry_ops_and_exports_never_leak() {
    let tenant_a = open_test_tenant("iso-a", false, UtilityConfig::default(), None, false);
    let tenant_b = open_test_tenant("iso-b", false, UtilityConfig::default(), None, false);
    let id_a = seed_owner(&tenant_a.state, "a@test.local", "ADMIN").await;
    let id_b = seed_owner(&tenant_b.state, "b@test.local", "ADMIN").await;
    let jwt_a = sign_session_jwt(&tenant_a.state, id_a).await;
    let jwt_b = sign_session_jwt(&tenant_b.state, id_b).await;

    // Post frontend error beacon + render beacon + export ONLY into tenant A
    let _ = send_req(
        &tenant_a.router,
        Request::builder()
            .method(Method::POST)
            .uri("/api/ops/beacon")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({"msg": "tenant-a-only-error"}).to_string(),
            ))
            .unwrap(),
    )
    .await;
    let now_ms = Utc::now().timestamp_millis();
    let _ = send_req(
        &tenant_a.router,
        Request::builder()
            .method(Method::POST)
            .uri("/api/telemetry/client-render")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({
                    "event_id": "only-in-a",
                    "surface": "web",
                    "managed": false,
                    "emitted_at_ms": now_ms - 50,
                    "rendered_at_ms": now_ms,
                    "server_fanout_at_ms": now_ms - 40,
                    "client_received_at_ms": now_ms - 10
                })
                .to_string(),
            ))
            .unwrap(),
    )
    .await;
    let (st_exp_a, _, _) = send_req(
        &tenant_a.router,
        Request::builder()
            .method(Method::POST)
            .uri("/api/user-data/exports")
            .header(header::AUTHORIZATION, format!("Bearer {jwt_a}"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(st_exp_a, StatusCode::ACCEPTED);

    // Tenant A sees its error, render beacon, and export
    let (st_ea, _, err_a) = send_req(
        &tenant_a.router,
        Request::builder()
            .method(Method::GET)
            .uri("/api/ops/errors")
            .header(header::AUTHORIZATION, format!("Bearer {jwt_a}"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(st_ea, StatusCode::OK);
    assert_eq!(
        serde_json::from_slice::<Value>(&err_a)
            .unwrap()
            .as_array()
            .unwrap()
            .len(),
        1
    );

    // Tenant B sees ZERO errors, ZERO render beacons, ZERO exports
    let (st_eb, _, err_b) = send_req(
        &tenant_b.router,
        Request::builder()
            .method(Method::GET)
            .uri("/api/ops/errors")
            .header(header::AUTHORIZATION, format!("Bearer {jwt_b}"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(st_eb, StatusCode::OK);
    assert_eq!(
        serde_json::from_slice::<Value>(&err_b)
            .unwrap()
            .as_array()
            .unwrap()
            .len(),
        0
    );

    let (st_rb, _, ren_b) = send_req(
        &tenant_b.router,
        Request::builder()
            .method(Method::GET)
            .uri("/api/telemetry/client-render/recent")
            .header(header::AUTHORIZATION, format!("Bearer {jwt_b}"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(st_rb, StatusCode::OK);
    assert_eq!(
        serde_json::from_slice::<Value>(&ren_b).unwrap()["items"]
            .as_array()
            .unwrap()
            .len(),
        0
    );

    let (st_exb, _, exp_b) = send_req(
        &tenant_b.router,
        Request::builder()
            .method(Method::GET)
            .uri("/api/user-data/exports")
            .header(header::AUTHORIZATION, format!("Bearer {jwt_b}"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(st_exb, StatusCode::OK);
    assert_eq!(
        serde_json::from_slice::<Value>(&exp_b)
            .unwrap()
            .as_array()
            .unwrap()
            .len(),
        0
    );
}

#[tokio::test]
async fn observability_account_delete_guards_and_system_admin_routes_work() {
    let tenant = open_test_tenant("obs-sys", false, UtilityConfig::default(), None, false);
    let admin_id = seed_owner(&tenant.state, "admin@test.local", "ADMIN").await;
    let fresh_jwt = sign_session_jwt(&tenant.state, admin_id).await;
    let stale_jwt = sign_session_jwt(&tenant.state, admin_id).await;
    // Backdate the second sign-in past the recent-login window.
    rusqlite::Connection::open(tenant.root.join("live.db"))
        .unwrap()
        .execute(
            "UPDATE auth_sessions SET created_at = datetime('now', '-1 hour') WHERE token_hash = ?1",
            [crate::routes_auth::sha256_hex(&stale_jwt)],
        )
        .unwrap();

    // 1. Account deletion requires recent login & exact email confirmation
    let (st_stale, _, _) = send_req(
        &tenant.router,
        Request::builder()
            .method(Method::DELETE)
            .uri("/api/user-data/account")
            .header(header::AUTHORIZATION, format!("Bearer {stale_jwt}"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({"confirm": true, "confirmation": "admin@test.local"}).to_string(),
            ))
            .unwrap(),
    )
    .await;
    assert_eq!(st_stale, StatusCode::FORBIDDEN);

    let (st_wrong_email, _, _) = send_req(
        &tenant.router,
        Request::builder()
            .method(Method::DELETE)
            .uri("/api/user-data/account")
            .header(header::AUTHORIZATION, format!("Bearer {fresh_jwt}"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({"confirm": true, "confirmation": "wrong@test.local"}).to_string(),
            ))
            .unwrap(),
    )
    .await;
    assert_eq!(st_wrong_email, StatusCode::BAD_REQUEST);

    let (st_acct, _, b_acct) = send_req(
        &tenant.router,
        Request::builder()
            .method(Method::DELETE)
            .uri("/api/user-data/account")
            .header(header::AUTHORIZATION, format!("Bearer {fresh_jwt}"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({"confirm": true, "confirmation": "admin@test.local"}).to_string(),
            ))
            .unwrap(),
    )
    .await;
    assert_eq!(st_acct, StatusCode::OK);
    let acct: Value = serde_json::from_slice(&b_acct).unwrap();
    assert_eq!(acct["owner_id"], admin_id);
    assert_eq!(acct["workspace_removal"], "not_applicable");

    // 2. Observability machines health
    let (st_mh, _, b_mh) = send_req(
        &tenant.router,
        Request::builder()
            .method(Method::GET)
            .uri("/api/observability/machines/health")
            .header(header::AUTHORIZATION, format!("Bearer {fresh_jwt}"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(st_mh, StatusCode::OK);
    let mh: Value = serde_json::from_slice(&b_mh).unwrap();
    assert!(mh["machines"].is_array());
    assert_eq!(mh["total"], 0);

    // 3. System reset-sessions & seed-demo-sessions require admin and return 503 outside prod
    for path in [
        "/api/system/reset-sessions",
        "/api/system/seed-demo-sessions",
    ] {
        let (st_noauth, _, _) = send_req(
            &tenant.router,
            Request::builder()
                .method(Method::POST)
                .uri(path)
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st_noauth, StatusCode::UNAUTHORIZED);

        let (st_admin, _, _) = send_req(
            &tenant.router,
            Request::builder()
                .method(Method::POST)
                .uri(path)
                .header(header::AUTHORIZATION, format!("Bearer {fresh_jwt}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st_admin, StatusCode::SERVICE_UNAVAILABLE);
    }

    // 4. Agent observability checks/session_titles and sessions/{id}/pushes
    let tenant_dev = open_test_tenant("obs-agent", true, UtilityConfig::default(), None, false);
    let (st_t, _, b_t) = send_req(
        &tenant_dev.router,
        Request::builder()
            .method(Method::GET)
            .uri("/api/agents/observability/checks/session_titles?window=15m")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(st_t, StatusCode::OK);
    assert_eq!(
        serde_json::from_slice::<Value>(&b_t).unwrap()["check"],
        "session_titles"
    );

    let sid = Uuid::new_v4().hyphenated().to_string();
    let (st_p, _, b_p) = send_req(
        &tenant_dev.router,
        Request::builder()
            .method(Method::GET)
            .uri(format!("/api/agents/observability/sessions/{sid}/pushes"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(st_p, StatusCode::OK);
    let pushes: Value = serde_json::from_slice(&b_p).unwrap();
    assert_eq!(pushes["session_id"], sid);
    assert!(pushes["pushes"].is_array());
}

#[tokio::test]
async fn consented_funnel_survives_reopen_and_records_only_committed_use() {
    let cfg = UtilityConfig {
        funnel_facts_enabled: true,
        funnel_usage_enabled: true,
        ..Default::default()
    };
    let secret = test_secret(&["test", "internal", "funnel"]);
    let tenant = open_test_tenant("funnel", false, cfg, Some(secret.clone()), false);
    let id = seed_owner(&tenant.state, "owner@test.local", "ADMIN").await;
    let jwt = sign_session_jwt(&tenant.state, id).await;
    let app = crate::build_router(tenant.state.clone(), false);
    let web = |method, uri: &str, body: &'static str| {
        Request::builder()
            .method(method)
            .uri(uri)
            .header(header::COOKIE, format!("longhouse_session={jwt}"))
            .header(header::USER_AGENT, "Mozilla/5.0")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body))
            .unwrap()
    };
    let read = || {
        Request::get("/api/internal/funnel")
            .header("x-internal-token", &secret)
            .body(Body::empty())
            .unwrap()
    };
    let (_, _, js) = send_req(&app, web(Method::GET, "/config.js", "")).await;
    assert!(String::from_utf8(js)
        .unwrap()
        .contains("__FUNNEL_USAGE__=true;"));
    let (status, _, _) = send_req(
        &app,
        web(Method::POST, "/api/telemetry/usage", r#""mac_download""#),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _, body) = send_req(
        &app,
        web(
            Method::POST,
            "/api/devices/tokens",
            r#"{"device_id":"private-machine"}"#,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let token = serde_json::from_slice::<Value>(&body).unwrap()["token"]
        .as_str()
        .unwrap()
        .to_owned();
    let (_, _, body) = send_req(&app, read()).await;
    let before: Value = serde_json::from_slice(&body).unwrap();
    assert!(before["machines"]["first_token_at"].is_string(), "{before}");
    assert!(before["machines"]["first_connected_at"].is_null());
    assert_eq!(before["active_days"]["web"], json!([]));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut connect = format!(
        "ws://{}/api/agents/control/ws",
        listener.local_addr().unwrap()
    )
    .into_client_request()
    .unwrap();
    let server = tokio::spawn(axum::serve(listener, app.clone()).into_future());
    connect
        .headers_mut()
        .insert("x-agents-token", token.parse().unwrap());
    let (mut machine, _) = tokio_tungstenite::connect_async(connect).await.unwrap();
    machine
        .send(WsMessage::text(r#"{"type":"hello"}"#))
        .await
        .unwrap();
    while !machine
        .next()
        .await
        .unwrap()
        .unwrap()
        .to_string()
        .contains("hello_ack")
    {}
    machine.close(None).await.unwrap();
    let path = "/api/timeline/sessions?query=private-needle";
    let mut anonymous = web(Method::GET, path, "");
    anonymous
        .headers_mut()
        .insert(header::COOKIE, "longhouse_session=invalid".parse().unwrap());
    assert!(send_req(&app, anonymous).await.0.is_client_error());
    let (status, _, response) = send_req(&app, web(Method::GET, path, "")).await;
    assert!(
        status.is_success(),
        "{status} {}",
        String::from_utf8_lossy(&response)
    );
    let after = loop {
        let (_, _, body) = send_req(&app, read()).await;
        let facts: Value = serde_json::from_slice(&body).unwrap();
        if facts["machines"]["first_connected_at"].is_string() {
            break facts;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    server.abort();
    assert!(
        after["machines"]["first_connected_at"].is_string(),
        "{after}"
    );
    assert!(
        after["milestones"]["search"]["first_at"].is_string(),
        "{after}"
    );
    assert_eq!(after["active_days"]["web"].as_array().unwrap().len(), 1);
    let rows = after["daily_usage"].as_array().unwrap();
    assert_eq!(rows.len(), 3, "{after}");
    for action in ["mac_download", "create_token", "search"] {
        assert!(rows
            .iter()
            .any(|r| r["action"] == action && r["count"] == 1 && r["outcome"] == "ok"));
    }
    assert!(!after.to_string().contains("private-"));
    assert!(!after.to_string().contains(&token));
    let path = tenant.root.join("funnel-facts.sqlite3");
    let reopened = crate::funnel::Funnel::new(Some(path.clone()), true);
    let facts = reopened.snapshot().await.unwrap();
    assert_eq!(facts["daily_usage"], after["daily_usage"]);
    assert_eq!(
        facts["milestones"]["heartbeat"]["first_at"],
        after["machines"]["first_connected_at"]
    );
    let legacy = crate::funnel::Funnel::new(Some(path), false);
    assert!(legacy
        .snapshot()
        .await
        .unwrap()
        .get("daily_usage")
        .is_none());
}

#[tokio::test]
async fn no_consent_means_no_funnel_file_or_beacons() {
    let secret = test_secret(&["test", "internal", "disabled"]);
    let tenant = open_test_tenant("disabled", false, UtilityConfig::default(), Some(secret.clone()), false);
    let app = crate::build_router(tenant.state.clone(), false);
    let (_, _, js) = send_req(&app, Request::get("/config.js").body(Body::empty()).unwrap()).await;
    assert!(String::from_utf8(js).unwrap().contains("__FUNNEL_USAGE__=false;"));
    tenant.state.utility.funnel.machine_connected();
    tenant.state.utility.funnel.web("mac_download");
    assert!(tenant.state.utility.funnel.snapshot().await.is_none());
    let (status, _, _) = send_req(
        &app,
        Request::get("/api/internal/funnel")
            .header("x-internal-token", secret)
            .body(Body::empty())
            .unwrap(),
    ).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(!tenant.root.join("funnel-facts.sqlite3").exists());
}

#[tokio::test]
async fn tenant_sessions_sign_in_read_only_probe_and_sign_out() {
    let secret = test_secret(&["internal", "sessions", "0123456789"]);
    let tenant = open_test_tenant(
        "sessions",
        false,
        UtilityConfig::default(),
        Some(secret.clone()),
        false,
    );
    let app = crate::build_router(tenant.state.clone(), false);
    let owner_id = seed_owner(&tenant.state, "owner@test.local", "ADMIN").await;

    let get = |path: &str, token: &str| {
        Request::builder()
            .uri(path)
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .body(Body::empty())
            .unwrap()
    };
    let post = |path: &str, headers: &[(&str, &str)], body: Value| {
        let mut b = Request::builder()
            .method(Method::POST)
            .uri(path)
            .header(header::CONTENT_TYPE, "application/json");
        for (k, v) in headers {
            b = b.header(*k, *v);
        }
        b.body(Body::from(body.to_string())).unwrap()
    };

    // The internal mint refuses a caller without the control plane's secret.
    let (st, _, _) = send_req(
        &app,
        post("/api/internal/auth/sessions", &[], json!({"kind": "web"})),
    )
    .await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
    let (st, _, _) = send_req(
        &app,
        post(
            "/api/internal/auth/sessions",
            &[("x-internal-token", &secret)],
            json!({"kind": "ios"}),
        ),
    )
    .await;
    assert_eq!(
        st,
        StatusCode::UNPROCESSABLE_ENTITY,
        "ios sessions come only from the native handoff"
    );

    let mint = |kind: &'static str| {
        let app = app.clone();
        let secret = secret.clone();
        async move {
            let (st, _, body) = send_req(
                &app,
                post(
                    "/api/internal/auth/sessions",
                    &[("x-internal-token", &secret)],
                    json!({"kind": kind}),
                ),
            )
            .await;
            assert_eq!(st, StatusCode::OK);
            let body: Value = serde_json::from_slice(&body).unwrap();
            body["token"].as_str().unwrap().to_string()
        }
    };
    let web = mint("web").await;
    let probe = mint("probe").await;
    assert!(web.starts_with("lhs_") && probe.starts_with("lhp_"));

    // Both read; the probe may not write.
    for token in [&web, &probe] {
        let (st, _, body) = send_req(&app, get("/api/auth/status", token)).await;
        assert_eq!(st, StatusCode::OK);
        let body: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["authenticated"], true);
        assert_eq!(body["user"]["id"], owner_id);
        let (st, _, _) = send_req(&app, get("/api/timeline/sessions", token)).await;
        assert_eq!(st, StatusCode::OK);
    }
    let (st, _, body) = send_req(
        &app,
        post(
            "/api/auth/logout",
            &[("authorization", &format!("Bearer {probe}"))],
            json!({}),
        ),
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap()["detail"]["code"],
        "read_only_credential"
    );

    // A cookie works the same as a bearer.
    let (st, _, body) = send_req(
        &app,
        Request::builder()
            .uri("/api/auth/status")
            .header(header::COOKIE, format!("longhouse_session={web}"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap()["authenticated"],
        true
    );

    // Sign out everywhere ends web sessions and leaves the probe alone.
    let second_web = mint("web").await;
    let (st, _, _) = send_req(
        &app,
        post(
            "/api/internal/auth/sign-out-everywhere",
            &[("x-internal-token", &secret)],
            json!({}),
        ),
    )
    .await;
    assert_eq!(st, StatusCode::NO_CONTENT);
    for token in [&web, &second_web] {
        let (st, _, _) = send_req(&app, get("/api/timeline/sessions", token)).await;
        assert_eq!(st, StatusCode::UNAUTHORIZED);
    }
    let (st, _, _) = send_req(&app, get("/api/timeline/sessions", &probe)).await;
    assert_eq!(st, StatusCode::OK);

    // Logout deletes the one presented session and clears the cookie.
    let third_web = mint("web").await;
    let (st, headers, _) = send_req(
        &app,
        post(
            "/api/auth/logout",
            &[("authorization", &format!("Bearer {third_web}"))],
            json!({}),
        ),
    )
    .await;
    assert_eq!(st, StatusCode::NO_CONTENT);
    assert!(headers
        .get_all(header::SET_COOKIE)
        .iter()
        .any(|v| v.to_str().unwrap().starts_with("longhouse_session=;")));
    let (st, _, body) = send_req(&app, get("/api/auth/status", &third_web)).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap()["authenticated"],
        false
    );
    let (st, _, _) = send_req(&app, get("/api/timeline/sessions", "lhs_not-a-session")).await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
}

/// A fake control plane's sign-out-everywhere route: answers `status` and records
/// each call's internal token and body.
async fn fake_control_plane(
    status: StatusCode,
) -> (String, Arc<std::sync::Mutex<Vec<(String, Value)>>>) {
    let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
    let recorded = calls.clone();
    let cp = Router::new().route(
        "/api/identity/sign-out-everywhere",
        axum::routing::post(
            move |headers: HeaderMap, axum::Json(body): axum::Json<Value>| {
                let recorded = recorded.clone();
                async move {
                    let token = headers
                        .get("x-internal-token")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .to_string();
                    recorded.lock().unwrap().push((token, body));
                    status
                }
            },
        ),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, cp).await.unwrap() });
    (url, calls)
}

#[tokio::test]
async fn logging_out_everywhere_ends_the_control_plane_sign_ins_first() {
    let secret = test_secret(&["internal", "everywhere", "0123456789"]);
    for (cp_status, signed_out) in [
        (StatusCode::SERVICE_UNAVAILABLE, false),
        (StatusCode::NO_CONTENT, true),
    ] {
        let (cp_url, calls) = fake_control_plane(cp_status).await;
        let tenant = open_test_tenant_with(
            "everywhere",
            false,
            UtilityConfig::default(),
            Some(secret.clone()),
            false,
            |cfg| {
                cfg.auth_runtime.control_plane_url = Some(cp_url.clone());
                cfg.auth_runtime.instance_id = Some("everywhere".into());
            },
        );
        let app = crate::build_router(tenant.state.clone(), false);
        let owner_id = seed_owner(&tenant.state, "owner@test.local", "ADMIN").await;
        let here = crate::routes_auth::test_session_token(&tenant.state, owner_id).await;
        let phone = crate::routes_auth::test_session_token(&tenant.state, owner_id).await;

        let (st, headers, body) = send_req(
            &app,
            Request::builder()
                .method(Method::POST)
                .uri("/api/auth/logout?everywhere=true")
                .header(header::AUTHORIZATION, format!("Bearer {here}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;

        assert_eq!(
            calls.lock().unwrap().as_slice(),
            &[(secret.clone(), json!({"tenant": "everywhere"}))]
        );
        if signed_out {
            assert_eq!(st, StatusCode::NO_CONTENT);
        } else {
            // Nothing changed, so this browser keeps its cookie and can try again.
            assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(
                serde_json::from_slice::<Value>(&body).unwrap()["detail"]["code"],
                "control_plane_unreachable"
            );
            assert!(headers.get(header::SET_COOKIE).is_none());
        }
        for token in [&here, &phone] {
            let (st, _, _) = send_req(
                &app,
                Request::builder()
                    .uri("/api/timeline/sessions")
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await;
            let expected = if signed_out {
                StatusCode::UNAUTHORIZED
            } else {
                StatusCode::OK
            };
            assert_eq!(st, expected);
        }
    }
}
