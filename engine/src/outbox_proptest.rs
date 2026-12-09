//! Stateful property-based tests for the file-based runtime event outbox (`outbox.rs`).
//!
//! Runs randomized sequences of critical, durable, and coalescable status enqueues,
//! malformed/temp file injections, concurrent multi-worker sweeps, bounded partial
//! deliveries (simulating network failures + retries), and restarts against an
//! in-memory reference model verifying:
//! - Zero loss of critical & durable events across sweeps, corrupt files, retries, and restarts.
//! - Strict critical-first priority and chronological ordering within partitions.
//! - Newest-wins coalescing for repeated `phase_signal` / `progress_signal` statements.
//! - Producer phase-contract rejection leaves zero files behind.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, TimeZone, Utc};
use proptest::prelude::*;
use serde_json::{json, Value};
use tempfile::TempDir;

use super::{
    collect_runtime_event_outbox_bounded, duplicate_statement_key, enqueue_runtime_event,
    is_critical_runtime_event, observation_order, occurred_at_utc, remove_post_file,
    sweep_runtime_event_outbox_with_workers, CRITICAL_RUNTIME_EVENT_KINDS,
};

fn proptest_config(default_cases: u32) -> ProptestConfig {
    let cases = std::env::var("PROPTEST_CASES")
        .ok()
        .and_then(|v| v.parse::<u32>().ok())
        .unwrap_or(default_cases);
    ProptestConfig {
        cases,
        failure_persistence: None,
        ..ProptestConfig::default()
    }
}

const SESSIONS: [&str; 3] = ["sess-alpha", "sess-beta", "sess-gamma"];
const WIRE_PHASES: [&str; 5] = ["thinking", "running", "blocked", "needs_user", "idle"];

#[derive(Debug, Clone)]
enum OutboxAction {
    EnqueueCritical {
        session_idx: usize,
        kind_idx: usize,
        ts_offset_secs: i64,
    },
    EnqueueDurable {
        session_idx: usize,
        ts_offset_secs: i64,
    },
    EnqueueStatus {
        session_idx: usize,
        is_phase: bool,
        variant_idx: usize,
        ts_offset_secs: i64,
    },
    InjectCorruptOrTemp {
        is_dot_tmp: bool,
    },
    Sweep {
        workers: usize,
    },
    CollectAndDeliverPartial {
        post_limit: usize,
        ack_count: usize,
    },
}

fn arb_outbox_action() -> impl Strategy<Value = OutboxAction> {
    prop_oneof![
        3 => (0usize..SESSIONS.len(), 0usize..CRITICAL_RUNTIME_EVENT_KINDS.len(), 0i64..600)
            .prop_map(|(session_idx, kind_idx, ts_offset_secs)| OutboxAction::EnqueueCritical {
                session_idx,
                kind_idx,
                ts_offset_secs,
            }),
        2 => (0usize..SESSIONS.len(), 0i64..600).prop_map(|(session_idx, ts_offset_secs)| {
            OutboxAction::EnqueueDurable {
                session_idx,
                ts_offset_secs,
            }
        }),
        5 => (0usize..SESSIONS.len(), any::<bool>(), 0usize..WIRE_PHASES.len(), 0i64..600)
            .prop_map(|(session_idx, is_phase, variant_idx, ts_offset_secs)| {
                OutboxAction::EnqueueStatus {
                    session_idx,
                    is_phase,
                    variant_idx,
                    ts_offset_secs,
                }
            }),
        2 => any::<bool>().prop_map(|is_dot_tmp| OutboxAction::InjectCorruptOrTemp { is_dot_tmp }),
        3 => (1usize..=4).prop_map(|workers| OutboxAction::Sweep { workers }),
        4 => (1usize..=8, 0usize..=6).prop_map(|(post_limit, ack_count)| {
            OutboxAction::CollectAndDeliverPartial {
                post_limit,
                ack_count,
            }
        }),
    ]
}

fn ts_string(offset_secs: i64) -> (DateTime<Utc>, String) {
    let base = Utc.with_ymd_and_hms(2026, 9, 17, 15, 0, 0).unwrap();
    let dt = base + chrono::Duration::seconds(offset_secs);
    (dt, dt.to_rfc3339())
}

fn count_ready_json_files(dir: &std::path::Path) -> usize {
    std::fs::read_dir(dir)
        .unwrap()
        .flatten()
        .filter(|e| {
            e.file_name()
                .to_str()
                .is_some_and(|name| name.ends_with(".json") && !name.starts_with('.'))
        })
        .count()
}

proptest! {
    #![proptest_config(proptest_config(48))]

    #[test]
    fn proptest_runtime_event_outbox_state_machine(
        actions in prop::collection::vec(arb_outbox_action(), 1..35)
    ) {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();

        // Reference model:
        // - `pending_critical`: exact dedupe_keys of undelivered critical events.
        // - `pending_durable`: exact dedupe_keys of undelivered non-critical durable events.
        // - `pending_status`: statement_key -> max occurred_at currently in outbox.
        let mut pending_critical: BTreeSet<String> = BTreeSet::new();
        let mut pending_durable: BTreeSet<String> = BTreeSet::new();
        let mut pending_status: BTreeMap<String, DateTime<Utc>> = BTreeMap::new();
        let mut seq: u64 = 0;

        for action in actions {
            seq += 1;
            match action {
                OutboxAction::EnqueueCritical {
                    session_idx,
                    kind_idx,
                    ts_offset_secs,
                } => {
                    let (_, ts) = ts_string(ts_offset_secs);
                    let dedupe = format!("crit-{seq}");
                    let event = json!({
                        "session_id": SESSIONS[session_idx],
                        "kind": CRITICAL_RUNTIME_EVENT_KINDS[kind_idx],
                        "phase": "finished",
                        "occurred_at": ts,
                        "dedupe_key": dedupe,
                    });
                    enqueue_runtime_event(dir, &event).unwrap();
                    pending_critical.insert(dedupe);
                }

                OutboxAction::EnqueueDurable {
                    session_idx,
                    ts_offset_secs,
                } => {
                    let (_, ts) = ts_string(ts_offset_secs);
                    let dedupe = format!("dur-{seq}");
                    let event = json!({
                        "session_id": SESSIONS[session_idx],
                        "kind": "delegation_snapshot",
                        "occurred_at": ts,
                        "dedupe_key": dedupe,
                    });
                    enqueue_runtime_event(dir, &event).unwrap();
                    pending_durable.insert(dedupe);
                }

                OutboxAction::EnqueueStatus {
                    session_idx,
                    is_phase,
                    variant_idx,
                    ts_offset_secs,
                } => {
                    let (dt, ts) = ts_string(ts_offset_secs);
                    let dedupe = format!("stat-{seq}");
                    let event = if is_phase {
                        json!({
                            "session_id": SESSIONS[session_idx],
                            "kind": "phase_signal",
                            "phase": WIRE_PHASES[variant_idx],
                            "occurred_at": ts,
                            "dedupe_key": dedupe,
                        })
                    } else {
                        json!({
                            "session_id": SESSIONS[session_idx],
                            "kind": "progress_signal",
                            "progress_sequence": variant_idx as u64,
                            "occurred_at": ts,
                            "dedupe_key": dedupe,
                        })
                    };
                    enqueue_runtime_event(dir, &event).unwrap();
                    let key = duplicate_statement_key(&event)
                        .expect("phase/progress signal must have a statement key");
                    pending_status
                        .entry(key)
                        .and_modify(|max_dt| {
                            if dt > *max_dt {
                                *max_dt = dt;
                            }
                        })
                        .or_insert(dt);
                }

                OutboxAction::InjectCorruptOrTemp { is_dot_tmp } => {
                    if is_dot_tmp {
                        let tmp_file = dir.join(format!(".in-flight-{seq}.tmp"));
                        std::fs::write(&tmp_file, b"{\"partial\":").unwrap();
                    } else {
                        let corrupt = dir.join(format!("corrupt-{seq}.json"));
                        std::fs::write(&corrupt, b"{not valid json").unwrap();
                    }
                }

                OutboxAction::Sweep { workers } => {
                    let _ = sweep_runtime_event_outbox_with_workers(dir, workers);
                }

                OutboxAction::CollectAndDeliverPartial {
                    post_limit,
                    ack_count,
                } => {
                    let pass = collect_runtime_event_outbox_bounded(
                        dir,
                        4096,
                        8 * 1024 * 1024,
                        post_limit,
                    );
                    prop_assert!(pass.posts.len() <= post_limit);

                    // Priority & chronological ordering invariant:
                    // 1. All critical posts precede all non-critical posts.
                    // 2. Within critical and within non-critical, observation_order is non-decreasing.
                    let mut seen_non_critical = false;
                    for post in &pass.posts {
                        if is_critical_runtime_event(&post.event) {
                            prop_assert!(
                                !seen_non_critical,
                                "critical event appeared after non-critical event in batch"
                            );
                        } else {
                            seen_non_critical = true;
                        }
                    }
                    for pair in pass.posts.windows(2) {
                        let left_crit = is_critical_runtime_event(&pair[0].event);
                        let right_crit = is_critical_runtime_event(&pair[1].event);
                        if left_crit == right_crit {
                            prop_assert!(
                                observation_order(&pair[0]) <= observation_order(&pair[1]),
                                "out-of-order posts inside same priority tier"
                            );
                        }
                    }

                    // Simulate partial delivery: ack only the first `ack_count` posts;
                    // the remaining posts stay on disk for retry.
                    let to_ack = ack_count.min(pass.posts.len());
                    for post in pass.posts.iter().take(to_ack) {
                        prop_assert!(
                            remove_post_file(post),
                            "acked post file must exist on disk"
                        );
                        let dedupe = post
                            .event
                            .get("dedupe_key")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string();
                        if is_critical_runtime_event(&post.event) {
                            prop_assert!(
                                pending_critical.remove(&dedupe),
                                "delivered unknown or duplicate critical event: {dedupe}"
                            );
                        } else if let Some(key) = duplicate_statement_key(&post.event) {
                            let delivered_at = occurred_at_utc(&post.event)
                                .expect("status event has occurred_at");
                            let expected_max = pending_status
                                .remove(&key)
                                .expect("delivered status key must be tracked in model");
                            prop_assert_eq!(
                                delivered_at,
                                expected_max,
                                "coalesced status event did not retain newest occurred_at"
                            );
                        } else {
                            prop_assert!(
                                pending_durable.remove(&dedupe),
                                "delivered unknown or duplicate durable event: {dedupe}"
                            );
                        }
                    }
                }
            }
        }

        // Simulated restart & full bounded drain until empty:
        // every remaining critical, durable, and newest status event MUST converge!
        let mut guard = 0usize;
        loop {
            guard += 1;
            prop_assert!(guard <= 128, "outbox drain did not converge");
            let pass = collect_runtime_event_outbox_bounded(dir, 4096, 8 * 1024 * 1024, 4);
            if pass.posts.is_empty() {
                break;
            }
            for post in &pass.posts {
                prop_assert!(remove_post_file(post));
                let dedupe = post
                    .event
                    .get("dedupe_key")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                if is_critical_runtime_event(&post.event) {
                    prop_assert!(
                        pending_critical.remove(&dedupe),
                        "unexpected critical event on final drain: {dedupe}"
                    );
                } else if let Some(key) = duplicate_statement_key(&post.event) {
                    let delivered_at = occurred_at_utc(&post.event).unwrap();
                    let expected_max = pending_status
                        .remove(&key)
                        .expect("unexpected status key on final drain");
                    prop_assert_eq!(delivered_at, expected_max);
                } else {
                    prop_assert!(
                        pending_durable.remove(&dedupe),
                        "unexpected durable event on final drain: {dedupe}"
                    );
                }
            }
        }

        prop_assert!(
            pending_critical.is_empty(),
            "lost critical events: {pending_critical:?}"
        );
        prop_assert!(
            pending_durable.is_empty(),
            "lost durable events: {pending_durable:?}"
        );
        prop_assert!(
            pending_status.is_empty(),
            "lost coalesced status statements: {pending_status:?}"
        );
        prop_assert_eq!(
            count_ready_json_files(dir),
            0,
            "drained outbox still has ready .json files"
        );
    }

    #[test]
    fn proptest_phase_signal_contract_enforcement(
        bad_phase in "[a-z_]{1,20}".prop_filter(
            "must be outside wire phases",
            |p| !crate::managed_phase_contract::is_wire_phase(p),
        )
    ) {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();

        let bad_event = json!({
            "session_id": "sess-contract",
            "kind": "phase_signal",
            "phase": bad_phase,
            "occurred_at": "2026-09-17T15:00:00Z",
        });
        prop_assert!(enqueue_runtime_event(dir, &bad_event).is_err());
        prop_assert_eq!(count_ready_json_files(dir), 0);

        // Same phase on a terminal_signal is permitted by the contract.
        let ok_event = json!({
            "session_id": "sess-contract",
            "kind": "terminal_signal",
            "phase": bad_phase,
            "occurred_at": "2026-09-17T15:00:01Z",
        });
        prop_assert!(enqueue_runtime_event(dir, &ok_event).is_ok());
        prop_assert_eq!(count_ready_json_files(dir), 1);
    }
}
