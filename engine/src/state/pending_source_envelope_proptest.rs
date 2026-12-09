//! Stateful property-based tests for the durable SQLite source-epoch registry,
//! pending storage-v2 envelope outbox, content-addressed payload store, and WAL
//! write-cost invariants.
//!
//! Runs randomized sequences of appends, truncations, replacements, rewrites,
//! revision changes, envelope prepares, duplicate persists, send attempts,
//! quarantines, valid/bogus/duplicate acks, prefix reconciliations, unattempted
//! discards, and simulated crash/restart cycles against a clean in-memory
//! reference model.

use std::collections::{BTreeMap, HashMap};

use proptest::prelude::*;
use tempfile::TempDir;
use uuid::Uuid;

use super::db::open_db;
use super::payload_store;
use super::pending_source_envelope::{
    self, block_kind_is_reconciling, PendingSourceEnvelope, SERVER_OLDER_KIND,
};
use super::source_epoch::{self, EpochStartReason, SourceChangeHint, SourceLane};
use super::wal_window::WalWindow;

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

const NUM_SOURCES: usize = 3;
const PROVIDERS: [&str; NUM_SOURCES] = ["claude", "codex", "pi"];

#[derive(Debug, Clone, Copy)]
enum RotationTrigger {
    Truncate,
    ReplaceInode,
    RewriteHint,
    RewindHint,
    RevisionChange,
}

#[derive(Debug, Clone, Copy)]
enum BlockKindChoice {
    SourceEpochConflict,
    ServerOlder,
    EnvelopeRejected,
    StorageTargetChanged,
    UnrecognizedFuture,
}

impl BlockKindChoice {
    fn as_str(self) -> &'static str {
        match self {
            Self::SourceEpochConflict => "source_epoch_conflict",
            Self::ServerOlder => SERVER_OLDER_KIND,
            Self::EnvelopeRejected => "envelope_rejected",
            Self::StorageTargetChanged => "storage_target_changed",
            Self::UnrecognizedFuture => "future_host_block_v9",
        }
    }
}

#[derive(Debug, Clone)]
enum ShipperAction {
    /// Source grows in place under the same incarnation (no epoch rotation).
    ObserveGrow { source_idx: usize, delta: u64 },
    /// Re-observe an unchanged source and assert zero SQLite WAL writes.
    ObserveIdempotentZeroWal { source_idx: usize },
    /// Truncation, inode replacement, rewrite hint, or revision change -> rotates epoch.
    RotateEpoch {
        source_idx: usize,
        trigger: RotationTrigger,
    },
    /// Persist a new pending envelope for the active epoch (or re-persist an existing
    /// epoch to verify first-writer-wins immutability).
    PersistEnvelope {
        source_idx: usize,
        chunk_len: u64,
        /// Small payload template index so distinct envelopes can share identical
        /// content-addressed payloads (exercises refcounted payload reclamation!).
        body_template: u8,
        media_template: u8,
        use_stale_epoch_if_any: bool,
    },
    /// Record a send attempt on a pending epoch.
    MarkAttempt { target_idx: usize },
    /// Quarantine a pending epoch (or re-quarantine to verify idempotence).
    Quarantine {
        target_idx: usize,
        kind: BlockKindChoice,
    },
    /// Acknowledge a pending epoch (valid receipt, duplicate receipt, or bogus receipt).
    Acknowledge {
        target_idx: usize,
        bogus_envelope_id: bool,
        bogus_end: bool,
        replay_duplicate_ack: bool,
    },
    /// Reconcile a proven prefix of an unblocked pending envelope.
    ReconcileProvenPrefix {
        target_idx: usize,
        split_pct: u64,
        new_body_template: u8,
    },
    /// Attempt to discard an unattempted pending envelope.
    DiscardUnattempted { target_idx: usize },
    /// Simulate process crash + restart: drop connection, plant an orphan payload
    /// file, reopen DB, run `reconcile_frozen_payloads`, and verify convergence.
    CrashAndRestart { plant_orphan: bool },
}

fn arb_action() -> impl Strategy<Value = ShipperAction> {
    prop_oneof![
        4 => (0usize..NUM_SOURCES, 1u64..4096)
            .prop_map(|(source_idx, delta)| ShipperAction::ObserveGrow { source_idx, delta }),
        2 => (0usize..NUM_SOURCES)
            .prop_map(|source_idx| ShipperAction::ObserveIdempotentZeroWal { source_idx }),
        2 => (
            0usize..NUM_SOURCES,
            prop_oneof![
                Just(RotationTrigger::Truncate),
                Just(RotationTrigger::ReplaceInode),
                Just(RotationTrigger::RewriteHint),
                Just(RotationTrigger::RewindHint),
                Just(RotationTrigger::RevisionChange),
            ],
        )
            .prop_map(|(source_idx, trigger)| ShipperAction::RotateEpoch { source_idx, trigger }),
        5 => (0usize..NUM_SOURCES, 1u64..2048, 0u8..6, 0u8..4, any::<bool>()).prop_map(
            |(source_idx, chunk_len, body_template, media_template, use_stale_epoch_if_any)| {
                ShipperAction::PersistEnvelope {
                    source_idx,
                    chunk_len,
                    body_template,
                    media_template,
                    use_stale_epoch_if_any,
                }
            }
        ),
        3 => (0usize..8).prop_map(|target_idx| ShipperAction::MarkAttempt { target_idx }),
        2 => (
            0usize..8,
            prop_oneof![
                Just(BlockKindChoice::SourceEpochConflict),
                Just(BlockKindChoice::ServerOlder),
                Just(BlockKindChoice::EnvelopeRejected),
                Just(BlockKindChoice::StorageTargetChanged),
                Just(BlockKindChoice::UnrecognizedFuture),
            ],
        )
            .prop_map(|(target_idx, kind)| ShipperAction::Quarantine { target_idx, kind }),
        4 => (0usize..8, any::<bool>(), any::<bool>(), any::<bool>()).prop_map(
            |(target_idx, bogus_envelope_id, bogus_end, replay_duplicate_ack)| {
                ShipperAction::Acknowledge {
                    target_idx,
                    bogus_envelope_id,
                    bogus_end,
                    replay_duplicate_ack,
                }
            }
        ),
        2 => (0usize..8, 1u64..=100, 0u8..6).prop_map(
            |(target_idx, split_pct, new_body_template)| ShipperAction::ReconcileProvenPrefix {
                target_idx,
                split_pct,
                new_body_template,
            }
        ),
        2 => (0usize..8).prop_map(|target_idx| ShipperAction::DiscardUnattempted { target_idx }),
        2 => any::<bool>().prop_map(|plant_orphan| ShipperAction::CrashAndRestart { plant_orphan }),
    ]
}

// ---------------------------------------------------------------------------
// In-memory reference model
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct SourceModel {
    provider: &'static str,
    opaque_source_id: String,
    source_path: String,
    incarnation_gen: u64,
    revision_gen: u64,
    current_len: u64,
    active_epoch: Option<Uuid>,
}

#[derive(Debug, Clone)]
struct EpochModel {
    source_idx: usize,
    predecessor: Option<Uuid>,
    durable_cursor: u64,
    max_observed_len: u64,
}

#[derive(Debug, Clone)]
struct PendingModel {
    source_path: String,
    range_start: u64,
    range_end: u64,
    envelope_id: String,
    request_body: Vec<u8>,
    media_body: Vec<u8>,
    attempt_count: u64,
    block_kind: Option<String>,
}

struct ReferenceModel {
    sources: Vec<SourceModel>,
    epochs: BTreeMap<Uuid, EpochModel>,
    pending: BTreeMap<Uuid, PendingModel>,
    next_env_seq: u64,
    /// Last acked receipt per epoch for duplicate-receipt testing.
    last_acked: HashMap<Uuid, (String, u64, u64)>,
}

impl ReferenceModel {
    fn new(base_dir: &std::path::Path) -> Self {
        let sources = (0..NUM_SOURCES)
            .map(|idx| {
                let path = base_dir.join(format!("source_{idx}.jsonl"));
                // Create backing file so `blocked_evidence_at_risk_count` is well-defined.
                std::fs::write(&path, b"seed\n").unwrap();
                SourceModel {
                    provider: PROVIDERS[idx],
                    opaque_source_id: format!("src-{idx}"),
                    source_path: path.display().to_string(),
                    incarnation_gen: 1,
                    revision_gen: 1,
                    current_len: 0,
                    active_epoch: None,
                }
            })
            .collect();
        Self {
            sources,
            epochs: BTreeMap::new(),
            pending: BTreeMap::new(),
            next_env_seq: 1,
            last_acked: HashMap::new(),
        }
    }

    fn incarnation_str(source_idx: usize, gen: u64) -> String {
        format!("dev:1:ino:{}:gen:{gen}", 100 + source_idx)
    }

    fn revision_str(gen: u64) -> String {
        format!("rev-{gen}")
    }

    fn payload_bytes(template: u8, tag: &str) -> Vec<u8> {
        if template == 0 {
            // Template 0 exercises empty media/body paths (no file sealed).
            return Vec::new();
        }
        format!(
            "{tag}-payload-template-{template}-{}",
            "x".repeat(template as usize * 17)
        )
        .into_bytes()
    }

    fn pick_pending_epoch(&self, target_idx: usize) -> Option<Uuid> {
        let keys: Vec<Uuid> = self.pending.keys().copied().collect();
        if keys.is_empty() {
            None
        } else {
            Some(keys[target_idx % keys.len()])
        }
    }

    fn next_envelope_id(&mut self) -> String {
        let id = format!("env-{:06}", self.next_env_seq);
        self.next_env_seq += 1;
        id
    }

    fn assert_matches_db(&self, conn: &rusqlite::Connection) -> Result<(), TestCaseError> {
        // 1. Total pending count
        let db_count = pending_source_envelope::count(conn).unwrap();
        prop_assert_eq!(db_count, self.pending.len() as u64);

        // 2. Snapshot counters & byte accounting
        let snap = pending_source_envelope::snapshot(conn).unwrap();
        let expected_unblocked: Vec<&PendingModel> = self
            .pending
            .values()
            .filter(|p| p.block_kind.is_none())
            .collect();
        let expected_blocked: Vec<&PendingModel> = self
            .pending
            .values()
            .filter(|p| p.block_kind.is_some())
            .collect();
        let expected_unblocked_bytes: u64 = expected_unblocked
            .iter()
            .map(|p| (p.request_body.len() + p.media_body.len()) as u64)
            .sum();
        let expected_blocked_bytes: u64 = expected_blocked
            .iter()
            .map(|p| (p.request_body.len() + p.media_body.len()) as u64)
            .sum();
        let expected_reconciling = expected_blocked
            .iter()
            .filter(|p| block_kind_is_reconciling(p.block_kind.as_deref()))
            .count() as u64;
        let expected_unresolved = expected_blocked.len() as u64 - expected_reconciling;

        prop_assert_eq!(snap.pending_count, expected_unblocked.len() as u64);
        prop_assert_eq!(snap.pending_bytes, expected_unblocked_bytes);
        prop_assert_eq!(snap.blocked_source_count, expected_blocked.len() as u64);
        prop_assert_eq!(snap.blocked_bytes, expected_blocked_bytes);
        prop_assert_eq!(snap.reconciling_blocked_source_count, expected_reconciling);
        prop_assert_eq!(snap.unresolved_blocked_source_count, expected_unresolved);

        // 3. Every pending envelope reloads with exact hydrated bytes & metadata
        for (&epoch, expected) in &self.pending {
            let loaded = pending_source_envelope::load_for_epoch(conn, epoch)
                .unwrap()
                .expect("model pending epoch must exist in DB");
            prop_assert_eq!(loaded.envelope_id, expected.envelope_id.clone());
            prop_assert_eq!(loaded.range_start, expected.range_start);
            prop_assert_eq!(loaded.range_end, expected.range_end);
            prop_assert_eq!(loaded.request_body_zstd, expected.request_body.clone());
            prop_assert_eq!(loaded.media_objects_zstd, expected.media_body.clone());
            prop_assert_eq!(loaded.attempt_count, expected.attempt_count);
            prop_assert_eq!(loaded.block_kind, expected.block_kind.clone());
        }

        // 4. Every source's active epoch and every epoch's durable cursor matches
        for src in &self.sources {
            let active =
                source_epoch::active_source_epoch(conn, src.provider, &src.opaque_source_id)
                    .unwrap();
            prop_assert_eq!(active, src.active_epoch);
        }
        for (&epoch, em) in &self.epochs {
            let pos = source_epoch::lane_position(conn, epoch, SourceLane::Durable).unwrap();
            prop_assert_eq!(pos, em.durable_cursor);
            let res = source_epoch::resolution_for_epoch(conn, epoch)
                .expect("known epoch must exist in registry");
            prop_assert_eq!(res.predecessor_epoch, em.predecessor);
        }

        Ok(())
    }
}

proptest! {
    #![proptest_config(proptest_config(48))]

    #[test]
    fn proptest_shipper_state_machine_durability_ordering_and_restart(
        actions in prop::collection::vec(arb_action(), 1..30)
    ) {
        let tmp = TempDir::new().unwrap();
        let db_path = tmp.path().join("shipper.db");
        let mut conn = open_db(Some(&db_path)).unwrap();
        let mut model = ReferenceModel::new(tmp.path());

        for action in actions {
            match action {
                ShipperAction::ObserveGrow { source_idx, delta } => {
                    let src = &mut model.sources[source_idx];
                    let new_len = src.current_len.saturating_add(delta);
                    let pos = src
                        .active_epoch
                        .and_then(|e| model.epochs.get(&e))
                        .map(|em| em.durable_cursor)
                        .unwrap_or(0);
                    let inc = ReferenceModel::incarnation_str(source_idx, src.incarnation_gen);
                    let rev = ReferenceModel::revision_str(src.revision_gen);

                    let res = source_epoch::observe_source(
                        &mut conn,
                        src.provider,
                        &src.opaque_source_id,
                        &inc,
                        new_len,
                        SourceLane::Durable,
                        pos,
                        Some(&rev),
                        None,
                        SourceChangeHint::None,
                    )
                    .unwrap();

                    if let Some(prev_epoch) = src.active_epoch {
                        prop_assert!(!res.created, "growing same incarnation must not rotate epoch");
                        prop_assert_eq!(res.source_epoch, prev_epoch);
                        if let Some(em) = model.epochs.get_mut(&prev_epoch) {
                            em.max_observed_len = em.max_observed_len.max(new_len);
                        }
                    } else {
                        prop_assert!(res.created);
                        prop_assert_eq!(res.start_reason, EpochStartReason::Initial);
                        prop_assert_eq!(res.predecessor_epoch, None);
                        src.active_epoch = Some(res.source_epoch);
                        model.epochs.insert(
                            res.source_epoch,
                            EpochModel {
                                source_idx,
                                predecessor: None,
                                durable_cursor: pos,
                                max_observed_len: new_len,
                            },
                        );
                    }
                    src.current_len = new_len;
                }

                ShipperAction::ObserveIdempotentZeroWal { source_idx } => {
                    let src = &model.sources[source_idx];
                    let Some(active_epoch) = src.active_epoch else {
                        continue;
                    };
                    let em = &model.epochs[&active_epoch];
                    let inc = ReferenceModel::incarnation_str(source_idx, src.incarnation_gen);
                    let rev = ReferenceModel::revision_str(src.revision_gen);

                    let wal = WalWindow::open(&conn);
                    let res = source_epoch::observe_source(
                        &mut conn,
                        src.provider,
                        &src.opaque_source_id,
                        &inc,
                        em.max_observed_len,
                        SourceLane::Durable,
                        em.durable_cursor,
                        Some(&rev),
                        None,
                        SourceChangeHint::None,
                    )
                    .unwrap();
                    let cost = wal.cost(&conn);
                    prop_assert!(
                        cost.is_zero(),
                        "unchanged source observation dirtied SQLite WAL: {cost:?}"
                    );
                    prop_assert!(!res.created);
                    prop_assert_eq!(res.source_epoch, active_epoch);
                }

                ShipperAction::RotateEpoch { source_idx, trigger } => {
                    let src = &mut model.sources[source_idx];
                    let Some(old_epoch) = src.active_epoch else {
                        continue;
                    };
                    let old_max = model.epochs[&old_epoch].max_observed_len;
                    let (new_len, hint, expected_reason) = match trigger {
                        RotationTrigger::Truncate => {
                            if old_max == 0 {
                                continue;
                            }
                            let shrunk = old_max / 2;
                            (shrunk, SourceChangeHint::None, EpochStartReason::Truncation)
                        }
                        RotationTrigger::ReplaceInode => {
                            src.incarnation_gen += 1;
                            (src.current_len, SourceChangeHint::None, EpochStartReason::Replacement)
                        }
                        RotationTrigger::RewriteHint => {
                            (src.current_len, SourceChangeHint::Rewrite, EpochStartReason::Rewrite)
                        }
                        RotationTrigger::RewindHint => {
                            (src.current_len, SourceChangeHint::Rewind, EpochStartReason::Rewind)
                        }
                        RotationTrigger::RevisionChange => {
                            src.revision_gen += 1;
                            (
                                src.current_len,
                                SourceChangeHint::None,
                                EpochStartReason::RevisionChange,
                            )
                        }
                    };
                    let inc = ReferenceModel::incarnation_str(source_idx, src.incarnation_gen);
                    let rev = ReferenceModel::revision_str(src.revision_gen);
                    let res = source_epoch::observe_source(
                        &mut conn,
                        src.provider,
                        &src.opaque_source_id,
                        &inc,
                        new_len,
                        SourceLane::Durable,
                        0,
                        Some(&rev),
                        None,
                        hint,
                    )
                    .unwrap();

                    prop_assert!(res.created);
                    prop_assert_ne!(res.source_epoch, old_epoch);
                    prop_assert_eq!(res.predecessor_epoch, Some(old_epoch));
                    prop_assert_eq!(res.start_reason, expected_reason);

                    src.active_epoch = Some(res.source_epoch);
                    src.current_len = new_len;
                    model.epochs.insert(
                        res.source_epoch,
                        EpochModel {
                            source_idx,
                            predecessor: Some(old_epoch),
                            durable_cursor: 0,
                            max_observed_len: new_len,
                        },
                    );
                }

                ShipperAction::PersistEnvelope {
                    source_idx,
                    chunk_len,
                    body_template,
                    media_template,
                    use_stale_epoch_if_any,
                } => {
                    // Pick either a currently pending epoch (to test first-writer-wins)
                    // or the source's active epoch.
                    let target_epoch = if use_stale_epoch_if_any {
                        model
                            .pending
                            .keys()
                            .copied()
                            .find(|e| model.epochs[e].source_idx == source_idx)
                            .or(model.sources[source_idx].active_epoch)
                    } else {
                        model.sources[source_idx].active_epoch
                    };
                    let Some(epoch) = target_epoch else {
                        continue;
                    };

                    let em = &model.epochs[&epoch];
                    let range_start = em.durable_cursor;
                    let available = em.max_observed_len.saturating_sub(range_start);
                    let already_pending = model.pending.contains_key(&epoch);
                    if !already_pending && available == 0 {
                        // Nothing unread past durable_cursor in this epoch yet.
                        continue;
                    }
                    // For a fresh envelope, bound `range_end` to the observed source extent
                    // (`<= max_observed_len`), matching real preparation. When testing
                    // first-writer-wins on an already-pending epoch, any non-empty candidate
                    // range exercises duplicate-persist immutability.
                    let range_end = if already_pending {
                        range_start.saturating_add(chunk_len.max(1))
                    } else {
                        range_start + chunk_len.clamp(1, available)
                    };
                    let env_id = model.next_envelope_id();
                    let req_bytes = ReferenceModel::payload_bytes(body_template.max(1), "req");
                    let media_bytes = ReferenceModel::payload_bytes(media_template, "media");
                    let source_path = model.sources[source_idx].source_path.clone();

                    let candidate = PendingSourceEnvelope::new(
                        epoch,
                        source_path.clone(),
                        range_start,
                        range_end,
                        env_id.clone(),
                        req_bytes.clone(),
                        media_bytes.clone(),
                        range_end - range_start,
                        1,
                        false,
                        false,
                    );

                    let persisted =
                        pending_source_envelope::persist_or_load(&mut conn, &candidate).unwrap();

                    if let Some(existing) = model.pending.get(&epoch) {
                        // First-writer-wins: must return the existing durable winner untouched!
                        prop_assert_eq!(persisted.envelope_id, existing.envelope_id.clone());
                        prop_assert_eq!(persisted.range_start, existing.range_start);
                        prop_assert_eq!(persisted.range_end, existing.range_end);
                        prop_assert_eq!(persisted.request_body_zstd, existing.request_body.clone());
                        prop_assert_eq!(persisted.media_objects_zstd, existing.media_body.clone());
                    } else {
                        prop_assert_eq!(persisted.envelope_id, env_id.clone());
                        prop_assert_eq!(persisted.range_start, range_start);
                        prop_assert_eq!(persisted.range_end, range_end);
                        prop_assert_eq!(persisted.request_body_zstd, req_bytes.clone());
                        prop_assert_eq!(persisted.media_objects_zstd, media_bytes.clone());
                        model.pending.insert(
                            epoch,
                            PendingModel {
                                source_path,
                                range_start,
                                range_end,
                                envelope_id: env_id,
                                request_body: req_bytes,
                                media_body: media_bytes,
                                attempt_count: 0,
                                block_kind: None,
                            },
                        );
                    }
                }

                ShipperAction::MarkAttempt { target_idx } => {
                    let Some(epoch) = model.pick_pending_epoch(target_idx) else {
                        continue;
                    };
                    let res = pending_source_envelope::mark_attempt(&conn, epoch);
                    let entry = model.pending.get_mut(&epoch).unwrap();
                    if entry.block_kind.is_none() {
                        prop_assert!(res.is_ok(), "mark_attempt failed on unblocked row: {res:?}");
                        entry.attempt_count += 1;
                    } else {
                        prop_assert!(res.is_err(), "mark_attempt must fail on blocked row");
                    }
                }

                ShipperAction::Quarantine { target_idx, kind } => {
                    let Some(epoch) = model.pick_pending_epoch(target_idx) else {
                        continue;
                    };
                    let changed = pending_source_envelope::quarantine(
                        &conn,
                        epoch,
                        kind.as_str(),
                        "proptest quarantine",
                    )
                    .unwrap();
                    let entry = model.pending.get_mut(&epoch).unwrap();
                    if entry.block_kind.is_none() {
                        prop_assert!(changed);
                        entry.block_kind = Some(kind.as_str().to_string());
                    } else {
                        // Already quarantined -> idempotent no-op
                        prop_assert!(!changed);
                    }
                }

                ShipperAction::Acknowledge {
                    target_idx,
                    bogus_envelope_id,
                    bogus_end,
                    replay_duplicate_ack,
                } => {
                    let Some(epoch) = model.pick_pending_epoch(target_idx) else {
                        // Also test idempotent replay on an already-acked epoch if we have one.
                        if replay_duplicate_ack {
                            if let Some((&acked_epoch, (env_id, start, end))) =
                                model.last_acked.iter().next()
                            {
                                if !model.pending.contains_key(&acked_epoch)
                                    && model.epochs[&acked_epoch].durable_cursor == *end
                                {
                                    let dup = pending_source_envelope::acknowledge_and_delete(
                                        &mut conn,
                                        acked_epoch,
                                        env_id,
                                        *start,
                                        *end,
                                    );
                                    prop_assert!(
                                        dup.is_ok(),
                                        "duplicate ack at exact watermark must be idempotent: {dup:?}"
                                    );
                                }
                            }
                        }
                        continue;
                    };

                    let pending = model.pending[&epoch].clone();
                    let env_id = if bogus_envelope_id {
                        format!("{}-wrong", pending.envelope_id)
                    } else {
                        pending.envelope_id.clone()
                    };
                    let end = if bogus_end {
                        pending.range_end + 1
                    } else {
                        pending.range_end
                    };

                    let res = pending_source_envelope::acknowledge_and_delete(
                        &mut conn,
                        epoch,
                        &env_id,
                        pending.range_start,
                        end,
                    );

                    if bogus_envelope_id || bogus_end {
                        prop_assert!(res.is_err(), "bogus ack receipt must be rejected");
                    } else {
                        prop_assert!(res.is_ok(), "valid ack must succeed: {res:?}");
                        model.pending.remove(&epoch);
                        model.epochs.get_mut(&epoch).unwrap().durable_cursor = pending.range_end;
                        model.last_acked.insert(
                            epoch,
                            (pending.envelope_id.clone(), pending.range_start, pending.range_end),
                        );

                        if replay_duplicate_ack {
                            // Immediate duplicate delivery of the same receipt must be idempotent!
                            let dup = pending_source_envelope::acknowledge_and_delete(
                                &mut conn,
                                epoch,
                                &pending.envelope_id,
                                pending.range_start,
                                pending.range_end,
                            );
                            prop_assert!(
                                dup.is_ok(),
                                "duplicate ack replay must succeed idempotently: {dup:?}"
                            );
                        }
                    }
                }

                ShipperAction::ReconcileProvenPrefix {
                    target_idx,
                    split_pct,
                    new_body_template,
                } => {
                    let Some(epoch) = model.pick_pending_epoch(target_idx) else {
                        continue;
                    };
                    let pending = model.pending[&epoch].clone();
                    let span = pending.range_end.saturating_sub(pending.range_start);
                    if span < 2 {
                        continue;
                    }
                    let advance = ((span * split_pct) / 100).clamp(1, span);
                    let proven_through = pending.range_start + advance;

                    let replacement = if proven_through < pending.range_end {
                        let new_env_id = model.next_envelope_id();
                        let new_body =
                            ReferenceModel::payload_bytes(new_body_template.max(1), "suffix");
                        Some(PendingSourceEnvelope::new(
                            epoch,
                            pending.source_path.clone(),
                            proven_through,
                            pending.range_end,
                            new_env_id,
                            new_body,
                            pending.media_body.clone(),
                            pending.range_end - proven_through,
                            1,
                            false,
                            false,
                        ))
                    } else {
                        None
                    };

                    let res = pending_source_envelope::reconcile_proven_prefix(
                        &mut conn,
                        epoch,
                        &pending.envelope_id,
                        pending.range_start,
                        proven_through,
                        replacement.as_ref(),
                    );

                    if pending.block_kind.is_some() {
                        // reconcile_proven_prefix requires `blocked_at IS NULL`
                        prop_assert!(res.is_err());
                    } else {
                        prop_assert!(res.is_ok(), "valid prefix reconciliation failed: {res:?}");
                        model.epochs.get_mut(&epoch).unwrap().durable_cursor = proven_through;
                        if let Some(repl) = replacement {
                            model.pending.insert(
                                epoch,
                                PendingModel {
                                    source_path: repl.source_path,
                                    range_start: repl.range_start,
                                    range_end: repl.range_end,
                                    envelope_id: repl.envelope_id,
                                    request_body: repl.request_body_zstd,
                                    media_body: repl.media_objects_zstd,
                                    attempt_count: 0,
                                    block_kind: None,
                                },
                            );
                        } else {
                            model.pending.remove(&epoch);
                        }
                    }
                }

                ShipperAction::DiscardUnattempted { target_idx } => {
                    let Some(epoch) = model.pick_pending_epoch(target_idx) else {
                        continue;
                    };
                    let pending = model.pending[&epoch].clone();
                    let deleted = pending_source_envelope::discard_unattempted(
                        &conn,
                        epoch,
                        &pending.envelope_id,
                    )
                    .unwrap();
                    if pending.attempt_count == 0 {
                        prop_assert!(deleted);
                        model.pending.remove(&epoch);
                    } else {
                        prop_assert!(!deleted);
                    }
                }

                ShipperAction::CrashAndRestart { plant_orphan } => {
                    // Simulate crash: drop connection, optionally leave an orphan
                    // sealed payload file on disk (crash between seal & SQLite commit).
                    drop(conn);
                    let root = payload_store::root_for_db(&db_path);
                    let orphan_bytes = b"orphan-unreferenced-crash-payload-unique";
                    let planted = if plant_orphan {
                        let _ = payload_store::seal(&root, orphan_bytes).unwrap();
                        true
                    } else {
                        false
                    };

                    // Reopen database & run startup payload reconciliation
                    conn = open_db(Some(&db_path)).unwrap();
                    let report =
                        pending_source_envelope::reconcile_frozen_payloads(&conn).unwrap();
                    prop_assert!(
                        report.missing_blocked == 0 && report.missing_cleared == 0,
                        "restart lost live payloads: {report:?}"
                    );
                    if planted {
                        prop_assert!(
                            report.orphans_removed >= 1,
                            "startup sweep failed to remove planted orphan payload: {report:?}"
                        );
                    }
                }
            }

            // Every single action must preserve exact convergence with the model!
            model.assert_matches_db(&conn)?;
        }

        // Final crash/restart verification: reopen fresh and assert full durability.
        drop(conn);
        let conn = open_db(Some(&db_path)).unwrap();
        let report = pending_source_envelope::reconcile_frozen_payloads(&conn).unwrap();
        prop_assert_eq!(report.missing_blocked, 0);
        prop_assert_eq!(report.missing_cleared, 0);
        model.assert_matches_db(&conn)?;
    }
}

/// Deterministic test covering the shrunk 4-step sequence from
/// `proptest_shipper_state_machine_durability_ordering_and_restart`:
/// - Re-observing at `source_len >= durable_cursor` after ack writes zero WAL frames.
/// - Re-observing at `source_len < durable_cursor` legitimately detects truncation
///   and rotates the epoch.
#[test]
fn regression_zero_wal_after_ack_and_truncation_when_source_shrinks_below_cursor() {
    let tmp = TempDir::new().unwrap();
    let db_path = tmp.path().join("shipper.db");
    let mut conn = open_db(Some(&db_path)).unwrap();
    let src_path = tmp.path().join("source.jsonl");
    std::fs::write(&src_path, b"ab").unwrap();

    let init = source_epoch::observe_source(
        &mut conn,
        "pi",
        "src-2",
        "dev:1:ino:102:gen:1",
        2,
        SourceLane::Durable,
        0,
        Some("rev-1"),
        None,
        SourceChangeHint::None,
    )
    .unwrap();
    assert!(init.created);

    let candidate = PendingSourceEnvelope::new(
        init.source_epoch,
        src_path.display().to_string(),
        0,
        2,
        "env-000001".to_string(),
        b"req-payload".to_vec(),
        Vec::new(),
        2,
        1,
        false,
        false,
    );
    pending_source_envelope::persist_or_load(&mut conn, &candidate).unwrap();
    pending_source_envelope::acknowledge_and_delete(
        &mut conn,
        init.source_epoch,
        "env-000001",
        0,
        2,
    )
    .unwrap();

    // Unchanged observation at the real observed length (2) writes zero WAL frames.
    let wal = WalWindow::open(&conn);
    let same = source_epoch::observe_source(
        &mut conn,
        "pi",
        "src-2",
        "dev:1:ino:102:gen:1",
        2,
        SourceLane::Durable,
        2,
        Some("rev-1"),
        None,
        SourceChangeHint::None,
    )
    .unwrap();
    assert!(
        wal.cost(&conn).is_zero(),
        "unchanged post-ack observation must not dirty WAL"
    );
    assert!(!same.created);
    assert_eq!(same.source_epoch, init.source_epoch);

    // Observing a source shorter than the acked cursor legitimately triggers truncation rotation.
    let truncated = source_epoch::observe_source(
        &mut conn,
        "pi",
        "src-2",
        "dev:1:ino:102:gen:1",
        1,
        SourceLane::Durable,
        2,
        Some("rev-1"),
        None,
        SourceChangeHint::None,
    )
    .unwrap();
    assert!(truncated.created);
    assert_eq!(truncated.start_reason, EpochStartReason::Truncation);
    assert_eq!(truncated.predecessor_epoch, Some(init.source_epoch));
}
