use super::super::tests::{make_tenant, seed_session};
use super::*;
use crate::auth::AuthConfig;
use longhouse_catalogd::events::{CatalogChangeEvent, CatalogEventBus, CatalogEventKind};
use uuid::Uuid;

#[test]
fn timeline_card_diff_key_ignores_snapshot_stamps_but_not_card_changes() {
    let card = |commit_seq: i64, status: &str| {
        serde_json::json!({
            "session_id": "s1",
            "head": {
                "runtime_version": commit_seq,
                "status": status,
                "session_state": {"commit_seq": commit_seq, "observed_at": format!("t{commit_seq}")},
            },
        })
    };
    assert!(same_timeline_card(&card(10, "idle"), &card(11, "idle")));
    let mut missing = card(11, "idle");
    missing["head"]["session_state"]
        .as_object_mut()
        .unwrap()
        .remove("commit_seq");
    assert!(!same_timeline_card(&card(10, "idle"), &missing));
    assert!(!same_timeline_card(&card(10, "idle"), &card(11, "running")));
}

#[tokio::test]
async fn snapshot_subscription_replaces_the_window_even_with_a_resume_id() {
    let tmp = std::env::temp_dir().join(format!("timeline-sync-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&tmp).unwrap();
    let (_tenant, state, db) = make_tenant(
        &tmp,
        "snapshot",
        AuthConfig {
            auth_disabled: true,
            jwt_secret: None,
            default_owner_id: 1,
            control_plane_auth: false,
        },
        None,
    );
    let sid = Uuid::new_v4().to_string();
    for populated in [false, true] {
        // Commit while disconnected. A same-epoch resume must include it.
        if populated {
            seed_session(&db, 1, &sid, "claude", "snapshot");
        }
        let query = serde_json::from_value(json!({"snapshot":true})).unwrap();
        let mut stream = Box::pin(build_timeline_sessions_sse_stream(
            state.clone(),
            1,
            query,
            14,
            40,
            0,
            Some(format!("{}:0", state.admission.runtime_epoch)),
            CatalogWakeSource::from_state(&state),
            state.control_registry.subscribe_connect_events(),
            state.sse_limiter.try_acquire(1).unwrap(),
        ));
        for expected in ["connected", "host_lifecycle", "timeline_snapshot"] {
            let frame = tokio::time::timeout(Duration::from_secs(2), stream.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            let text = format!("{frame:?}");
            assert!(text.contains(expected), "{text}");
            if expected == "timeline_snapshot" {
                assert!(text.contains("sessions"));
                assert_eq!(text.contains(&sid), populated);
            }
        }
    }
    state.lifecycle.cancel.cancel();
    let _ = std::fs::remove_dir_all(tmp);
}

#[tokio::test]
async fn timeline_batches_isolate_owners_filters_pages_and_late_arrivals() {
    let reads = TimelineReads::default();
    let params = json!({"owner_id":1,"limit":20,"offset":0,"provider":"codex"});
    let delay = Duration::from_secs(60);
    let batch = reads.join(params.clone(), delay);
    let follower = reads.join(params.clone(), delay);
    assert!(Arc::ptr_eq(&batch, &follower));
    for (key, val) in [
        ("owner_id", json!(2)),
        ("provider", json!("omp")),
        ("offset", json!(20)),
        ("limit", json!(50)),
    ] {
        let mut other = params.clone();
        other[key] = val;
        assert!(!Arc::ptr_eq(&batch, &reads.join(other, delay)));
    }
    drop(batch);
    assert!(Arc::ptr_eq(&follower, &reads.join(params.clone(), delay)));
    drop(follower);
    let started = reads.join(params.clone(), delay);
    reads.seal(&started);
    assert!(!Arc::ptr_eq(&started, &reads.join(params, delay)));
}

#[test]
fn timeline_delta_only_matches_the_exact_previous_window() {
    let window = |name: &str| {
        Arc::new(TimelineSnapshot {
            commit_seq: 1,
            total: 1,
            has_real_sessions: true,
            cards: vec![(name.into(), name.into(), json!({"thread_id": name}))],
            by_thread: [(name.to_string(), 0)].into(),
        })
    };
    let old = window("old");
    let current = window("new");
    let delta = TimelineDelta::between(&old, &current);
    assert!(delta.matches(&old.clone()));
    assert!(!delta.matches(&current));
    let frame = format!("{:?}", delta.frame(&old, &current, "epoch:1"));
    for part in ["timeline_delta", "removed", "old", "upserts", "new"] {
        assert!(frame.contains(part), "{frame}");
    }
    drop(old);
    assert!(delta.baseline.upgrade().is_none());
}

#[tokio::test]
async fn timeline_read_survives_the_first_waiter_disconnecting() {
    let reads = TimelineReads::default();
    let batch = reads.join(json!({"owner_id":1}), Duration::ZERO);
    let (finish, done) = tokio::sync::oneshot::channel::<()>();
    let mut first = reads.start(&batch, || {
        async move {
            done.await.unwrap();
            Err("shared result".to_string())
        }
        .boxed()
        .shared()
    });
    assert!(futures_util::poll!(&mut first).is_pending());
    drop(first);
    let next = reads.start(&batch, || panic!("read restarted"));
    finish.send(()).unwrap();
    assert_eq!(next.await.err().as_deref(), Some("shared result"));
}

#[tokio::test]
async fn timeline_filters_match_visible_catalog_facts_without_hydrating_pages() {
    let tmp = std::env::temp_dir().join(format!("timeline-filters-{}", Uuid::new_v4()));
    let (_tenant, state, db) = make_tenant(
        &tmp,
        "filters",
        AuthConfig {
            auth_disabled: true,
            jwt_secret: None,
            default_owner_id: 1,
            control_plane_auth: false,
        },
        None,
    );
    for (owner, provider, project) in [
        (1, "claude", "storage"),
        (1, "codex", "mixed"),
        (1, "claude", "legacy"),
        (1, "omp", "hidden"),
        (2, "omp", "foreign"),
    ] {
        seed_session(&db, owner, &Uuid::new_v4().to_string(), provider, project);
    }
    rusqlite::Connection::open(&db)
        .unwrap()
        .execute_batch(
            "DELETE FROM live_session_catalog WHERE project = 'storage';
         DELETE FROM sessions WHERE project = 'legacy';
         UPDATE live_session_catalog SET project = 'live', device_id = NULL WHERE project = 'mixed';
         UPDATE sessions SET machine_id = 'storage-only' WHERE project = 'mixed';
         UPDATE sessions SET user_hidden_from_timeline = 1 WHERE project = 'hidden';",
        )
        .unwrap();

    for hidden in [false, true] {
        let menu = state
            .catalog
            .call(
                "session.timeline.filters.read.v2",
                json!({
                    "owner_id": 1, "days_back": 14, "include_hidden": hidden,
                }),
            )
            .await
            .unwrap();
        let page = state.catalog.call("session.timeline.list.v2", json!({
            "owner_id": 1, "include_state_heads": true, "days_back": 14,
            "project": null, "device_id": null, "provider": null, "environment": null,
            "include_test": hidden, "hide_autonomous": !hidden, "include_automation": hidden,
            "include_hidden": hidden, "limit": 100, "offset": 0,
        })).await.unwrap();
        let rows = page["rows"].as_array().unwrap();
        assert_eq!(
            menu,
            longhouse_catalog_core::turn_index::rank_timeline_filters(rows)
        );
        let projects = menu["projects"].as_array().unwrap();
        for name in ["live", "storage", "legacy"] {
            assert!(projects.contains(&json!(name)));
        }
        assert_eq!(projects.contains(&json!("hidden")), hidden);
        assert!(!projects.contains(&json!("foreign")));
        assert_eq!(menu["machines"], json!(["dev-a"]));
    }
    assert!(state
        .catalog
        .call(
            "session.timeline.filters.read.v2",
            json!({
                "days_back": 14, "include_hidden": true,
            })
        )
        .await
        .is_err());
    state.lifecycle.cancel.cancel();
    drop(_tenant);
    let _ = std::fs::remove_dir_all(tmp);
}

#[tokio::test]
async fn timeline_batch_hydration_preserves_order_and_owner_boundaries() {
    let tmp = std::env::temp_dir().join(format!("timeline-hydrate-{}", Uuid::new_v4()));
    let (_tenant, state, db) = make_tenant(
        &tmp,
        "lookup",
        AuthConfig {
            auth_disabled: true,
            jwt_secret: None,
            default_owner_id: 1,
            control_plane_auth: false,
        },
        None,
    );
    let ids: Vec<_> = (0..4).map(|_| Uuid::new_v4().to_string()).collect();
    seed_session(&db, 1, &ids[3], "omp", "last");
    seed_session(&db, 2, &ids[1], "claude", "other");
    seed_session(&db, 1, &ids[0], "codex", "first");
    let result = state
        .catalog
        .read_shadow_state_batch(1, &ids)
        .await
        .unwrap();
    let sessions = result["sessions"].as_array().unwrap();
    assert_eq!(sessions.len(), 4);
    for (i, row) in sessions.iter().enumerate() {
        assert_eq!(row["session_id"], ids[i]);
        if i == 1 || i == 2 {
            assert_eq!(row["found"], false);
            assert_eq!(row["heads"], json!([]));
            assert!(row["legacy_facts"].is_null());
        } else {
            assert_eq!(row["legacy_facts"]["catalog"]["session_id"], ids[i]);
            assert_eq!(row["head_count"], row["heads"].as_array().unwrap().len());
        }
    }
    state.lifecycle.cancel.cancel();
    let _ = std::fs::remove_dir_all(tmp);
}

#[tokio::test]
async fn timeline_snapshot_updates_the_total_even_on_an_empty_page() {
    let tmp = std::env::temp_dir().join(format!("timeline-total-{}", Uuid::new_v4()));
    let (_tenant, state, db) = make_tenant(
        &tmp,
        "totals",
        AuthConfig {
            auth_disabled: true,
            jwt_secret: None,
            default_owner_id: 1,
            control_plane_auth: false,
        },
        None,
    );
    let bus = CatalogEventBus::new(8);
    let mut stream = Box::pin(build_timeline_sessions_sse_stream(
        state.clone(),
        1,
        serde_json::from_value(json!({"snapshot":true})).unwrap(),
        14,
        20,
        20,
        None,
        CatalogWakeSource::from_event_stream(bus.subscribe()),
        state.control_registry.subscribe_connect_events(),
        state.sse_limiter.try_acquire(1).unwrap(),
    ));
    for _ in 0..3 {
        let _ = tokio::time::timeout(Duration::from_secs(2), stream.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }
    let sid = Uuid::new_v4().to_string();
    seed_session(&db, 1, &sid, "codex", "added");
    rusqlite::Connection::open(&db)
        .unwrap()
        .execute("UPDATE catalog_meta SET commit_seq = 50", [])
        .unwrap();
    bus.publish(CatalogChangeEvent {
        commit_seq: 50,
        kind: CatalogEventKind::SessionUpdated,
        owner_id: Some(1),
        session_id: Some(sid.clone()),
        device_id: None,
        ancestors: Vec::new(),
    });
    let ev = tokio::time::timeout(Duration::from_secs(2), stream.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let text = format!("{ev:?}");
    assert!(
        text.contains("timeline_snapshot") && !text.contains(&sid),
        "{text}"
    );
    assert!(text.contains(r#"\"total\":1"#), "{text}");
    state.lifecycle.cancel.cancel();
    let _ = std::fs::remove_dir_all(tmp);
}

#[tokio::test]
async fn concurrent_timeline_subscribers_share_bootstrap_and_burst() {
    let tmp = std::env::temp_dir().join(format!("timeline-batch-{}", Uuid::new_v4()));
    let (_tenant, state, db) = make_tenant(
        &tmp,
        "batch",
        AuthConfig {
            auth_disabled: true,
            jwt_secret: None,
            default_owner_id: 1,
            control_plane_auth: false,
        },
        None,
    );
    // Hold the read until all eight requests have joined, independent
    // of scheduler delays in CI.
    state
        .timeline_reads
        .joined
        .set(tokio::sync::Barrier::new(8))
        .unwrap();
    for _ in 0..25 {
        seed_session(&db, 1, &Uuid::new_v4().to_string(), "claude", "shared");
    }
    let bus = CatalogEventBus::new(64);
    let mut streams = Vec::new();
    let started = Instant::now();
    for i in 0..8 {
        let query = serde_json::from_value(json!({
            "snapshot": true, "batch_changes": i < 4,
        }))
        .unwrap();
        streams.push(Box::pin(build_timeline_sessions_sse_stream(
            state.clone(),
            1,
            query,
            14,
            40,
            0,
            None,
            CatalogWakeSource::from_event_stream(bus.subscribe()),
            state.control_registry.subscribe_connect_events(),
            state.sse_limiter.try_acquire(1).unwrap(),
        )));
    }
    for stream in &mut streams {
        for expected in ["connected", "host_lifecycle", "timeline_snapshot"] {
            let ev = tokio::time::timeout(Duration::from_secs(5), stream.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            assert!(format!("{ev:?}").contains(expected));
        }
    }
    let counts = || {
        (
            state.timeline_reads.reads.load(Ordering::Relaxed),
            state.timeline_reads.cards.load(Ordering::Relaxed),
        )
    };
    let initial = counts();
    eprintln!(
        "8 clients, bootstrap: {initial:?} in {:?}",
        started.elapsed()
    );
    let sid = Uuid::new_v4().to_string();
    seed_session(&db, 1, &sid, "codex", "added");
    let started = Instant::now();
    rusqlite::Connection::open(&db)
        .unwrap()
        .execute("UPDATE catalog_meta SET commit_seq = 59", [])
        .unwrap();
    for commit_seq in 50..60 {
        bus.publish(CatalogChangeEvent {
            commit_seq,
            kind: CatalogEventKind::SessionUpdated,
            owner_id: Some(1),
            session_id: Some(sid.clone()),
            device_id: None,
            ancestors: Vec::new(),
        });
    }
    for stream in &mut streams {
        let ev = tokio::time::timeout(Duration::from_secs(5), stream.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let text = format!("{ev:?}");
        assert!(
            text.contains("session_upsert") && text.contains(&sid),
            "{text}"
        );
    }
    let total = counts();
    let elapsed = started.elapsed();

    // A hide removes the same thread from every independently held window.
    let conn = rusqlite::Connection::open(&db).unwrap();
    for table in ["sessions", "live_timeline_cards", "live_session_catalog"] {
        conn.execute(
            &format!("UPDATE {table} SET user_hidden_from_timeline = 1 WHERE session_id = ?1"),
            [&sid],
        )
        .unwrap();
    }
    conn.execute("UPDATE catalog_meta SET commit_seq = 60", [])
        .unwrap();
    drop(conn);
    bus.publish(CatalogChangeEvent {
        commit_seq: 60,
        kind: CatalogEventKind::SessionUpdated,
        owner_id: Some(1),
        session_id: Some(sid.clone()),
        device_id: None,
        ancestors: Vec::new(),
    });
    for stream in &mut streams {
        let ev = tokio::time::timeout(Duration::from_secs(5), stream.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let text = format!("{ev:?}");
        assert!(
            text.contains("session_remove") && text.contains(&sid),
            "{text}"
        );
    }
    // Web consumers receive both new cards together. Individual row
    // consumers on the very same read must still get both events.
    let ids = [Uuid::new_v4().to_string(), Uuid::new_v4().to_string()];
    for id in &ids {
        seed_session(&db, 1, id, "claude", "both");
    }
    rusqlite::Connection::open(&db)
        .unwrap()
        .execute("UPDATE catalog_meta SET commit_seq = 61", [])
        .unwrap();
    bus.publish(CatalogChangeEvent {
        commit_seq: 61,
        kind: CatalogEventKind::SessionUpdated,
        owner_id: Some(1),
        session_id: None,
        device_id: None,
        ancestors: Vec::new(),
    });
    for (i, stream) in streams.iter_mut().enumerate() {
        let mut text = String::new();
        for _ in 0..if i < 4 { 1 } else { 2 } {
            let ev = tokio::time::timeout(Duration::from_secs(5), stream.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            text.push_str(&format!("{ev:?}"));
        }
        assert!(ids.iter().all(|id| text.contains(id)));
        assert_eq!(text.contains("timeline_delta"), i < 4);
        assert_eq!(
            text.matches("session_upsert").count(),
            if i < 4 { 0 } else { 2 }
        );
    }
    // A delivered event newer than the snapshot cannot be acknowledged
    // with an unchanged heartbeat, even if the first event was covered.
    rusqlite::Connection::open(&db)
        .unwrap()
        .execute("UPDATE catalog_meta SET commit_seq = 62", [])
        .unwrap();
    for commit_seq in [62, 63] {
        bus.publish(CatalogChangeEvent {
            commit_seq,
            kind: CatalogEventKind::SessionUpdated,
            owner_id: Some(1),
            session_id: Some(sid.clone()),
            device_id: None,
            ancestors: Vec::new(),
        });
    }
    for stream in &mut streams {
        assert!(tokio::time::timeout(Duration::from_secs(2), stream.next())
            .await
            .unwrap()
            .is_none());
    }
    eprintln!(
        "8 clients, burst: {:?} in {:?}",
        (total.0 - initial.0, total.1 - initial.1),
        elapsed
    );
    state.lifecycle.cancel.cancel();
    drop(streams);
    let _ = std::fs::remove_dir_all(tmp);
    assert_eq!(state.timeline_reads.frames.load(Ordering::Relaxed), 1);
    assert_eq!(state.timeline_reads.diffs.load(Ordering::Relaxed), 3);
    assert_eq!(initial, (1, 25));
    assert_eq!(total, (2, 51));
}

#[tokio::test]
async fn timeline_sse_wakes_on_catalog_event_resyncs_on_lag_and_cancels_cleanly() {
    let tmp =
        std::env::temp_dir().join(format!("longhouse-streams-tl-{}", Uuid::new_v4().simple()));
    std::fs::create_dir_all(&tmp).unwrap();
    let (_tenant, state, db_path) = make_tenant(
        &tmp,
        "tl-lag",
        AuthConfig {
            auth_disabled: true,
            jwt_secret: None,
            default_owner_id: 1,
            control_plane_auth: false,
        },
        None,
    );

    let sid1 = Uuid::new_v4().to_string();
    seed_session(&db_path, 1, &sid1, "claude", "proj-initial");

    // Use a tiny 2-slot bus so we can deterministically trigger both normal Event wake
    // AND CatalogStreamItem::Lagged { missed } resync!
    let bus = CatalogEventBus::new(2);
    let wake = CatalogWakeSource::from_event_stream(bus.subscribe());
    let sse_guard = state.sse_limiter.try_acquire(1).unwrap();
    let query = TimelineStreamQuery {
        project: None,
        provider: None,
        environment: None,
        include_test: Some(false),
        hide_autonomous: Some(true),
        include_automation: Some(false),
        include_hidden: Some(false),
        device_id: None,
        days_back: Some(14),
        query: None,
        limit: Some(20),
        offset: Some(0),
        sort: None,
        context_mode: None,
        skip_initial_replay: Some(false),
        snapshot: false,
        batch_changes: false,
    };
    let mut stream = Box::pin(build_timeline_sessions_sse_stream(
        state.clone(),
        1,
        query,
        14,
        20,
        0,
        None,
        wake,
        state.control_registry.subscribe_connect_events(),
        sse_guard,
    ));

    // 1. Initial frames: connected, host_lifecycle, and initial session_upsert.
    let mut initial_texts = Vec::new();
    for _ in 0..3 {
        let ev = tokio::time::timeout(Duration::from_secs(2), stream.next())
            .await
            .expect("initial SSE frame timed out")
            .expect("stream ended early")
            .unwrap();
        initial_texts.push(format!("{ev:?}"));
    }
    assert!(initial_texts[0].contains("connected"));
    assert!(initial_texts[1].contains("host_lifecycle"));
    assert!(initial_texts[2].contains("session_upsert") && initial_texts[2].contains(&sid1));

    // 2. Seed a second session and publish a single CatalogChangeEvent -> immediate wake!
    let sid2 = Uuid::new_v4().to_string();
    seed_session(&db_path, 1, &sid2, "codex", "proj-woken");
    // Bump commit_seq in DB meta so snapshot seq advances past initial seq.
    {
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute("UPDATE catalog_meta SET commit_seq = 50", [])
            .unwrap();
        conn.execute(
            "UPDATE sessions SET commit_seq = 50 WHERE session_id = ?1",
            [&sid2],
        )
        .unwrap();
    }
    bus.publish(CatalogChangeEvent {
        commit_seq: 50,
        kind: CatalogEventKind::SessionUpdated,
        owner_id: Some(1),
        session_id: Some(sid2.clone()),
        device_id: None,
        ancestors: Vec::new(),
    });

    let wake_ev = tokio::time::timeout(Duration::from_millis(500), stream.next())
        .await
        .expect("event-driven timeline wake should arrive well under 500ms")
        .expect("stream closed")
        .unwrap();
    let wake_str = format!("{wake_ev:?}");
    assert!(
        wake_str.contains("session_upsert") && wake_str.contains(&sid2),
        "expected upsert for {sid2}, got {wake_str}"
    );
    let pushes = state.projectors.recent_pushes(&sid2);
    assert_eq!(pushes.len(), 1, "a commit wake is push-timed: {pushes:?}");
    assert_eq!(pushes[0]["stream"], "timeline");

    let mut web = Box::pin(build_timeline_sessions_sse_stream(
        state.clone(),
        1,
        serde_json::from_value(json!({"snapshot": true, "batch_changes": true})).unwrap(),
        14,
        20,
        0,
        None,
        CatalogWakeSource::from_event_stream(bus.subscribe()),
        state.control_registry.subscribe_connect_events(),
        state.sse_limiter.try_acquire(1).unwrap(),
    ));
    for frame in ["connected", "host_lifecycle", "timeline_snapshot"] {
        let ev = tokio::time::timeout(Duration::from_secs(2), web.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(format!("{ev:?}").contains(frame));
    }

    // 3. Overflow the 2-slot bus to trigger CatalogStreamItem::Lagged -> authoritative resync!
    let sid3 = Uuid::new_v4().to_string();
    seed_session(&db_path, 1, &sid3, "claude", "proj-lag-resync");
    rusqlite::Connection::open(&db_path)
        .unwrap()
        .execute("UPDATE catalog_meta SET commit_seq = 66", [])
        .unwrap();
    for seq in 60..=66 {
        bus.publish(CatalogChangeEvent {
            commit_seq: seq,
            kind: CatalogEventKind::SessionUpdated,
            owner_id: Some(1),
            session_id: Some(format!("burst-{seq}")),
            device_id: None,
            ancestors: Vec::new(),
        });
    }

    let full = tokio::time::timeout(Duration::from_secs(2), web.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let text = format!("{full:?}");
    assert!(text.contains("timeline_snapshot"));
    assert!(text.contains(&sid1) && text.contains(&sid2) && text.contains(&sid3));

    let mut saw_sid3 = false;
    for _ in 0..5 {
        if let Ok(Some(Ok(ev))) =
            tokio::time::timeout(Duration::from_millis(500), stream.next()).await
        {
            if format!("{ev:?}").contains(&sid3) {
                saw_sid3 = true;
                break;
            }
        } else {
            break;
        }
    }
    assert!(
        saw_sid3,
        "lag resync must emit full authoritative snapshot including {sid3}"
    );
    assert!(
        state.projectors.recent_pushes(&sid3).is_empty(),
        "a lag resync is not a push"
    );

    // 4. TenantCancel terminates stream immediately after emitting host_lifecycle.
    state.lifecycle.cancel.cancel();
    let mut closed = false;
    for _ in 0..4 {
        match tokio::time::timeout(Duration::from_millis(500), stream.next()).await {
            Ok(None) => {
                closed = true;
                break;
            }
            Ok(Some(Ok(_))) => continue,
            other => panic!("unexpected result on cancel: {other:?}"),
        }
    }
    assert!(
        closed,
        "SSE stream must terminate immediately on TenantCancel"
    );

    let _ = std::fs::remove_dir_all(&tmp);
}
