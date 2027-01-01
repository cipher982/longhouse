//! Writer-driven broadcast wake bus for committed catalog mutations.
//!
//! Subscribers (SSE/WebSocket fan-out, local caches, waiters) receive lightweight
//! change hints carrying the committed `commit_seq` and affected scope identifiers.
//! Lag is surfaced explicitly as [`CatalogStreamItem::Lagged`] so consumers
//! resynchronize from authoritative catalog state instead of silently dropping updates.

use longhouse_catalog_core::is_reader_method;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::broadcast;
use tokio::sync::broadcast::error::{RecvError, TryRecvError};

/// Default ring buffer size for [`CatalogEventBus`].
pub const DEFAULT_EVENT_BUS_CAPACITY: usize = 2048;

/// Coarse category of a committed catalog mutation for wake routing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CatalogEventKind {
    SessionUpdated,
    RuntimeStateUpdated,
    ConsoleTurnUpdated,
    InteractionUpdated,
    MachineUpdated,
    TranscriptAppended,
    GenericMutation,
}

/// Wake notification emitted after a writer transaction commits.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogChangeEvent {
    pub commit_seq: i64,
    pub kind: CatalogEventKind,
    pub owner_id: Option<i64>,
    pub session_id: Option<String>,
    pub device_id: Option<String>,
    /// The sessions a worker's transcript commit is work for, nearest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ancestors: Vec<String>,
}

/// Item yielded by [`CatalogEventStream`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CatalogStreamItem {
    /// A committed mutation event.
    Event(CatalogChangeEvent),
    /// The subscriber fell behind the broadcast ring buffer and missed `missed` events.
    /// Callers must resynchronize from authoritative catalog state.
    Lagged { missed: u64 },
}

/// Non-blocking poll result for [`CatalogEventStream::try_recv`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CatalogTryRecv {
    Item(CatalogStreamItem),
    Empty,
    Closed,
}

use std::sync::{Arc, Mutex};

/// Cloneable multi-subscriber broadcast wake bus backed by `tokio::sync::broadcast`.
///
/// Publication is serialized through an internal monotonic `commit_seq` high-water
/// lock so concurrent async callers resuming after SQLite commits never deliver
/// a decreasing `commit_seq` to subscribers.
#[derive(Debug, Clone)]
pub struct CatalogEventBus {
    tx: broadcast::Sender<CatalogChangeEvent>,
    last_published_seq: Arc<Mutex<i64>>,
}

impl Default for CatalogEventBus {
    fn default() -> Self {
        Self::new(DEFAULT_EVENT_BUS_CAPACITY)
    }
}

impl CatalogEventBus {
    /// Create a new event bus with the given ring-buffer capacity (clamped to >= 1).
    pub fn new(capacity: usize) -> Self {
        let (tx, _rx) = broadcast::channel(capacity.max(1));
        Self {
            tx,
            last_published_seq: Arc::new(Mutex::new(0)),
        }
    }

    /// Broadcast a committed mutation event to all active subscribers.
    ///
    /// Guarantees subscribers observe non-decreasing `commit_seq` values even
    /// when concurrent tasks resume after commit in arbitrary order.
    /// Returns the number of subscribers that received the event (0 if none are subscribed).
    /// Never blocks the writer thread.
    pub fn publish(&self, mut event: CatalogChangeEvent) -> usize {
        let mut last = self
            .last_published_seq
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if event.commit_seq < *last {
            event.commit_seq = *last;
        } else {
            *last = event.commit_seq;
        }
        self.tx.send(event).unwrap_or(0)
    }

    /// Subscribe to future committed mutation events.
    pub fn subscribe(&self) -> CatalogEventStream {
        CatalogEventStream {
            rx: self.tx.subscribe(),
        }
    }

    /// Current number of active subscribers.
    pub fn receiver_count(&self) -> usize {
        self.tx.receiver_count()
    }

    /// Fast check so callers can skip event classification when nobody is subscribed.
    pub fn has_subscribers(&self) -> bool {
        self.tx.receiver_count() > 0
    }
}

/// Lag-aware subscriber handle returned by [`CatalogEventBus::subscribe`].
#[derive(Debug)]
pub struct CatalogEventStream {
    rx: broadcast::Receiver<CatalogChangeEvent>,
}

impl CatalogEventStream {
    /// Wait for the next event or lag notification.
    ///
    /// Returns `None` once all [`CatalogEventBus`] senders have been dropped.
    pub async fn recv(&mut self) -> Option<CatalogStreamItem> {
        match self.rx.recv().await {
            Ok(event) => Some(CatalogStreamItem::Event(event)),
            Err(RecvError::Lagged(missed)) => Some(CatalogStreamItem::Lagged { missed }),
            Err(RecvError::Closed) => None,
        }
    }

    /// Attempt to receive the next event or lag notification without awaiting.
    pub fn try_recv(&mut self) -> CatalogTryRecv {
        match self.rx.try_recv() {
            Ok(event) => CatalogTryRecv::Item(CatalogStreamItem::Event(event)),
            Err(TryRecvError::Lagged(missed)) => {
                CatalogTryRecv::Item(CatalogStreamItem::Lagged { missed })
            }
            Err(TryRecvError::Empty) => CatalogTryRecv::Empty,
            Err(TryRecvError::Closed) => CatalogTryRecv::Closed,
        }
    }

    /// Create a new stream starting from the current tail of the bus.
    pub fn resubscribe(&self) -> Self {
        Self {
            rx: self.rx.resubscribe(),
        }
    }
}

/// Classify a completed writer RPC response into a [`CatalogChangeEvent`].
///
/// Returns `None` for read-only methods, dry-run / no-op / conflict / not-found
/// responses, or responses that do not carry a valid committed `commit_seq`.
pub fn classify_mutation(
    method: &str,
    params: &Value,
    result: &Value,
) -> Option<CatalogChangeEvent> {
    // Presence beacons only feed notification delivery. Opening a tab
    // must not rebuild every timeline and machine directory.
    if method == "notification.presence.upsert.v2" {
        return None;
    }
    if is_non_mutating_method(method) {
        return None;
    }
    if is_non_mutating_result(result) {
        return None;
    }

    // An idle claim reports the existing commit sequence. Publishing it would
    // wake the same projectors that just checked for work, bypassing backoff.
    if method == "projector.state.claim.v2"
        && result
            .get("claimed")
            .and_then(Value::as_array)
            .is_some_and(Vec::is_empty)
    {
        return None;
    }

    let commit_seq = extract_commit_seq(result)?;
    let kind = classify_method_kind(method);

    let owner_id = extract_owner_id(result).or_else(|| extract_owner_id(params));
    let session_id = extract_session_id(result).or_else(|| extract_session_id(params));
    let device_id = extract_device_id(result).or_else(|| extract_device_id(params));

    let ancestors = result
        .get("ancestor_session_ids")
        .and_then(Value::as_array)
        .map(|ids| ids.iter().filter_map(parse_nonempty_str).collect())
        .unwrap_or_default();

    Some(CatalogChangeEvent {
        commit_seq,
        kind,
        owner_id,
        session_id,
        device_id,
        ancestors,
    })
}

fn is_non_mutating_method(method: &str) -> bool {
    if is_reader_method(method) {
        return true;
    }
    if matches!(
        method,
        "ping.v2"
            | "schema.v2"
            | "writer.stats.v2"
            | "backup.snapshot.create.v2"
            | "migration.run.summary.v2"
            | "auth.device.resolve.v2"
            | "auth.session.resolve.v2"
    ) {
        return true;
    }
    const READ_SUFFIXES: &[&str] = &[
        ".read.v2",
        ".read.batch.v2",
        ".list.v2",
        ".get.v2",
        ".lookup.v2",
        ".health.v2",
        ".summary.v2",
        ".search.v2",
        ".candidates.v2",
        ".manifest.v2",
        ".ids.v2",
        ".plan.v2",
        ".validate.v2",
        ".current.v2",
        ".starting_for_device.v2",
    ];
    READ_SUFFIXES.iter().any(|suffix| method.ends_with(suffix))
}

fn is_non_mutating_result(result: &Value) -> bool {
    let Some(obj) = result.as_object() else {
        return true;
    };
    if obj.get("dry_run").and_then(Value::as_bool) == Some(true) {
        return true;
    }
    if obj.get("exact_replay").and_then(Value::as_bool) == Some(true) {
        return true;
    }
    if obj.get("changed").and_then(Value::as_bool) == Some(false) {
        return true;
    }
    if obj.get("found").and_then(Value::as_bool) == Some(false)
        || obj.get("found_session").and_then(Value::as_bool) == Some(false)
    {
        return true;
    }
    if obj.get("session_deleted").and_then(Value::as_bool) == Some(true)
        || obj.get("identity_mismatch").and_then(Value::as_bool) == Some(true)
        || obj.get("media_unavailable").and_then(Value::as_bool) == Some(true)
        || obj.get("claim_conflict").and_then(Value::as_bool) == Some(true)
    {
        return true;
    }
    if let Some(conflict) = obj.get("conflict") {
        if conflict.as_bool() == Some(true)
            || conflict.as_str().is_some_and(|s| !s.trim().is_empty())
        {
            return true;
        }
    }
    if obj.get("not_found").is_some_and(|v| !v.is_null())
        || obj.get("invalid").is_some_and(|v| !v.is_null())
    {
        return true;
    }
    false
}

fn classify_method_kind(method: &str) -> CatalogEventKind {
    match method {
        "storage.raw_object.commit.v2"
        | "storage.render.host_commit.v2"
        | "storage.session.render_generation.restore.v2"
        | "storage.session.semantic_projection.repair.v2" => CatalogEventKind::TranscriptAppended,

        "session.runtime.apply.v2" => CatalogEventKind::RuntimeStateUpdated,

        "session.console.turn.enqueue.v2"
        | "session.console.turn.update.v2"
        | "session.console.config.update.v2"
        | "session.input.receipt.upsert.v2"
        | "session.input.finish.v2"
        | "session.input.cancel.v2"
        | "session.input.steer.withdraw.v2"
        | "session.input.claim.v2"
        | "session.input.link_events.v2"
        | "session.input.sweep_stale.v2"
        | "session.input.attachment.create.v2"
        | "session.input.attachment.delete.v2"
        | "directed_input.create.v2"
        | "directed_input.link_receipt.v2" => CatalogEventKind::ConsoleTurnUpdated,

        "interaction.register.v2"
        | "interaction.resolve.v2"
        | "interaction.expire_due.v2"
        | "interaction.repair.expire.v2" => CatalogEventKind::InteractionUpdated,

        "machine.heartbeat.apply.v2"
        | "machine.link.open.v2"
        | "machine.link.close.v2"
        | "machine.link.lapse.v2"
        | "machine.sleeps.record.v2"
        | "catalogd.device.automation.set.v2"
        | "control.command.prepare.v2"
        | "control.command_result.apply.v2"
        | "control.operation.finish.v2" => CatalogEventKind::MachineUpdated,

        "session.console.create.v2"
        | "session.branch.create.v2"
        | "session.continuation.create.v2"
        | "session.continuation.fallback_brief.v2"
        | "session.launch.local.create.v2"
        | "session.launch.local.finish.v2"
        | "session.launch.local.resume.v2"
        | "session.preferences.update.v2"
        | "session.provider_facts.insert.v2"
        | "session.repair.codex_launch_visibility.v2"
        | "storage.session.delete.v2"
        | "storage.session.title.complete.v2"
        | "storage.session.title.fail.v2"
        | "storage.session.legacy_twin.retire.v2"
        | "storage.session.relinked_legacy.reconcile.v2"
        | "catalogd.session.reclassify_origin.v2"
        | "catalogd.session.reconcile_visibility.v2"
        | "catalogd.session.reconcile_visibility_all.v2" => CatalogEventKind::SessionUpdated,

        _ => CatalogEventKind::GenericMutation,
    }
}

fn parse_i64_value(val: &Value) -> Option<i64> {
    match val {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => s.trim().parse::<i64>().ok(),
        _ => None,
    }
}

fn parse_nonempty_str(val: &Value) -> Option<String> {
    val.as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn extract_commit_seq(result: &Value) -> Option<i64> {
    result
        .get("commit_seq")
        .and_then(parse_i64_value)
        .or_else(|| {
            result
                .get("receipt")
                .and_then(|r| r.get("commit_seq"))
                .and_then(parse_i64_value)
        })
        .filter(|&seq| seq >= 0)
}

const NESTED_CONTAINERS: &[&str] = &[
    "session",
    "turn",
    "config",
    "interaction",
    "receipt",
    "machine",
    "request",
    "user",
];

fn extract_owner_id(root: &Value) -> Option<i64> {
    let obj = root.as_object()?;
    for key in ["owner_id", "user_id"] {
        if let Some(id) = obj.get(key).and_then(parse_i64_value) {
            return Some(id);
        }
    }
    for container in NESTED_CONTAINERS {
        if let Some(sub) = obj.get(*container).and_then(Value::as_object) {
            for key in ["owner_id", "user_id"] {
                if let Some(id) = sub.get(key).and_then(parse_i64_value) {
                    return Some(id);
                }
            }
        }
    }
    None
}

fn extract_session_id(root: &Value) -> Option<String> {
    let obj = root.as_object()?;
    for key in ["session_id", "target_session_id"] {
        if let Some(sid) = obj.get(key).and_then(parse_nonempty_str) {
            return Some(sid);
        }
    }
    for container in NESTED_CONTAINERS {
        if let Some(sub) = obj.get(*container).and_then(Value::as_object) {
            for key in ["session_id", "target_session_id"] {
                if let Some(sid) = sub.get(key).and_then(parse_nonempty_str) {
                    return Some(sid);
                }
            }
        }
    }
    // For batch RPCs like `session.runtime.apply.v2`, return the session_id only if
    // every event with a session_id targets the same session; otherwise return None
    // so downstream listeners treat the wake as multi-session.
    extract_uniform_array_field(obj.get("events"), &["session_id"])
}

fn extract_device_id(root: &Value) -> Option<String> {
    let obj = root.as_object()?;
    for key in ["device_id", "machine_id"] {
        if let Some(did) = obj.get(key).and_then(parse_nonempty_str) {
            return Some(did);
        }
    }
    for container in NESTED_CONTAINERS {
        if let Some(sub) = obj.get(*container).and_then(Value::as_object) {
            for key in ["device_id", "machine_id"] {
                if let Some(did) = sub.get(key).and_then(parse_nonempty_str) {
                    return Some(did);
                }
            }
        }
    }
    extract_uniform_array_field(obj.get("events"), &["device_id", "machine_id"])
}

fn extract_uniform_array_field(array_val: Option<&Value>, keys: &[&str]) -> Option<String> {
    let items = array_val?.as_array()?;
    let mut found: Option<String> = None;
    for item in items {
        let Some(sub) = item.as_object() else {
            continue;
        };
        let value = keys
            .iter()
            .find_map(|k| sub.get(*k).and_then(parse_nonempty_str));
        if let Some(v) = value {
            match &found {
                None => found = Some(v),
                Some(prev) if prev == &v => {}
                Some(_) => return None,
            }
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn publish_and_subscribe_delivers_events_in_order() {
        let bus = CatalogEventBus::new(16);
        let mut sub_a = bus.subscribe();
        let mut sub_b = bus.subscribe();
        assert_eq!(bus.receiver_count(), 2);

        let ev1 = CatalogChangeEvent {
            commit_seq: 10,
            kind: CatalogEventKind::TranscriptAppended,
            owner_id: Some(7),
            session_id: Some("sess-1".to_string()),
            device_id: Some("cinder".to_string()),
            ancestors: Vec::new(),
        };
        let ev2 = CatalogChangeEvent {
            commit_seq: 11,
            kind: CatalogEventKind::RuntimeStateUpdated,
            owner_id: None,
            session_id: Some("sess-1".to_string()),
            device_id: Some("cinder".to_string()),
            ancestors: Vec::new(),
        };

        assert_eq!(bus.publish(ev1.clone()), 2);
        assert_eq!(bus.publish(ev2.clone()), 2);

        assert_eq!(
            sub_a.recv().await,
            Some(CatalogStreamItem::Event(ev1.clone()))
        );
        assert_eq!(
            sub_a.recv().await,
            Some(CatalogStreamItem::Event(ev2.clone()))
        );
        assert_eq!(
            sub_b.try_recv(),
            CatalogTryRecv::Item(CatalogStreamItem::Event(ev1))
        );
        assert_eq!(
            sub_b.try_recv(),
            CatalogTryRecv::Item(CatalogStreamItem::Event(ev2))
        );
        assert_eq!(sub_b.try_recv(), CatalogTryRecv::Empty);

        drop(bus);
        assert_eq!(sub_a.recv().await, None);
        assert_eq!(sub_b.try_recv(), CatalogTryRecv::Closed);
    }

    #[tokio::test]
    async fn lag_detection_surfaces_missed_count_and_recovers() {
        let bus = CatalogEventBus::new(2);
        let mut stream = bus.subscribe();

        for seq in 1..=5 {
            bus.publish(CatalogChangeEvent {
                commit_seq: seq,
                kind: CatalogEventKind::SessionUpdated,
                owner_id: Some(1),
                session_id: Some(format!("s-{seq}")),
                device_id: None,
                ancestors: Vec::new(),
            });
        }

        // Capacity is 2, so events 1..=3 were overwritten before recv.
        assert_eq!(
            stream.recv().await,
            Some(CatalogStreamItem::Lagged { missed: 3 })
        );
        // Subsequent receives yield the remaining tail events in order.
        match stream.recv().await {
            Some(CatalogStreamItem::Event(ev)) => assert_eq!(ev.commit_seq, 4),
            other => panic!("expected event 4 after lag, got {other:?}"),
        }
        match stream.recv().await {
            Some(CatalogStreamItem::Event(ev)) => assert_eq!(ev.commit_seq, 5),
            other => panic!("expected event 5 after lag, got {other:?}"),
        }
    }

    #[test]
    fn publish_without_subscribers_is_noop() {
        let bus = CatalogEventBus::default();
        assert_eq!(bus.receiver_count(), 0);
        let delivered = bus.publish(CatalogChangeEvent {
            commit_seq: 1,
            kind: CatalogEventKind::GenericMutation,
            owner_id: None,
            session_id: None,
            device_id: None,
            ancestors: Vec::new(),
        });
        assert_eq!(delivered, 0);
    }

    #[test]
    fn notification_beacons_do_not_wake_session_readers() {
        assert!(classify_mutation(
            "notification.presence.upsert.v2",
            &json!({"owner_id":1}),
            &json!({"commit_seq":"50"})
        )
        .is_none());
    }

    #[test]
    fn idle_projector_claim_does_not_wake_the_claimant() {
        let method = "projector.state.claim.v2";
        let params = json!({"projector": "search"});
        for seq in ["0", "42"] {
            let idle = json!({"claimed": [], "exact_replay": false, "commit_seq": seq});
            assert_eq!(classify_mutation(method, &params, &idle), None);
        }

        let acquired = json!({
            "claimed": [{"session_id": "s1"}],
            "exact_replay": false,
            "commit_seq": "43",
        });
        let event = classify_mutation(method, &params, &acquired).expect("new lease");
        assert_eq!(event.commit_seq, 43);
    }

    #[test]
    fn classify_mutation_maps_raw_commit_and_skips_exact_replay() {
        let params = json!({
            "owner_id": "42",
            "session_id": "11111111-1111-1111-1111-111111111111",
            "machine_id": "cinder",
        });
        let committed = json!({
            "created": true,
            "exact_replay": false,
            "commit_seq": "123",
        });
        let ev = classify_mutation("storage.raw_object.commit.v2", &params, &committed)
            .expect("committed raw_object should produce event");
        assert_eq!(ev.commit_seq, 123);
        assert_eq!(ev.kind, CatalogEventKind::TranscriptAppended);
        assert_eq!(ev.owner_id, Some(42));
        assert_eq!(
            ev.session_id.as_deref(),
            Some("11111111-1111-1111-1111-111111111111")
        );
        assert_eq!(ev.device_id.as_deref(), Some("cinder"));

        let replay = json!({
            "created": false,
            "exact_replay": true,
            "receipt": { "commit_seq": "123" },
        });
        assert_eq!(
            classify_mutation("storage.raw_object.commit.v2", &params, &replay),
            None
        );
    }

    #[test]
    fn classify_mutation_handles_runtime_batches_single_and_multi_session() {
        let single_params = json!({
            "events": [
                { "session_id": "s1", "device_id": "cube", "kind": "phase" },
                { "session_id": "s1", "device_id": "cube", "kind": "progress" }
            ]
        });
        let res = json!({ "accepted": 2, "commit_seq": "500" });
        let ev = classify_mutation("session.runtime.apply.v2", &single_params, &res).unwrap();
        assert_eq!(ev.kind, CatalogEventKind::RuntimeStateUpdated);
        assert_eq!(ev.commit_seq, 500);
        assert_eq!(ev.session_id.as_deref(), Some("s1"));
        assert_eq!(ev.device_id.as_deref(), Some("cube"));

        let multi_params = json!({
            "events": [
                { "session_id": "s1", "device_id": "cube" },
                { "session_id": "s2", "device_id": "cube" }
            ]
        });
        let ev_multi = classify_mutation("session.runtime.apply.v2", &multi_params, &res).unwrap();
        assert_eq!(ev_multi.session_id, None);
        assert_eq!(ev_multi.device_id.as_deref(), Some("cube"));
    }

    #[test]
    fn classify_mutation_covers_all_event_kinds_and_filters_reads_and_noops() {
        // Console turn
        let turn_ev = classify_mutation(
            "session.console.turn.enqueue.v2",
            &json!({"session_id": "s-turn", "device_id": "cinder"}),
            &json!({"commit_seq": 88, "turn": {"owner_id": 9}}),
        )
        .unwrap();
        assert_eq!(turn_ev.kind, CatalogEventKind::ConsoleTurnUpdated);
        assert_eq!(turn_ev.commit_seq, 88);
        assert_eq!(turn_ev.owner_id, Some(9));
        assert_eq!(turn_ev.session_id.as_deref(), Some("s-turn"));

        // Interaction
        let inter_ev = classify_mutation(
            "interaction.resolve.v2",
            &json!({"session_id": "s-int"}),
            &json!({"found": true, "resolved": true, "commit_seq": "91"}),
        )
        .unwrap();
        assert_eq!(inter_ev.kind, CatalogEventKind::InteractionUpdated);
        assert_eq!(inter_ev.commit_seq, 91);

        // Machine heartbeat
        let mach_ev = classify_mutation(
            "machine.heartbeat.apply.v2",
            &json!({"owner_id": 5, "device_id": "cinder"}),
            &json!({"commit_seq": "92"}),
        )
        .unwrap();
        assert_eq!(mach_ev.kind, CatalogEventKind::MachineUpdated);
        assert_eq!(mach_ev.owner_id, Some(5));
        assert_eq!(mach_ev.device_id.as_deref(), Some("cinder"));

        // Session create (nested params.session)
        let sess_ev = classify_mutation(
            "session.console.create.v2",
            &json!({"session": {"session_id": "s-new", "owner_id": 3, "device_id": "cinder"}}),
            &json!({"commit_seq": "93"}),
        )
        .unwrap();
        assert_eq!(sess_ev.kind, CatalogEventKind::SessionUpdated);
        assert_eq!(sess_ev.owner_id, Some(3));
        assert_eq!(sess_ev.session_id.as_deref(), Some("s-new"));
        assert_eq!(sess_ev.device_id.as_deref(), Some("cinder"));

        // Generic mutation fallback
        let gen_ev = classify_mutation(
            "storage.media.commit.v2",
            &json!({}),
            &json!({"commit_seq": "94"}),
        )
        .unwrap();
        assert_eq!(gen_ev.kind, CatalogEventKind::GenericMutation);
        assert_eq!(gen_ev.commit_seq, 94);

        // Filtered read methods
        assert_eq!(
            classify_mutation(
                "session.timeline.list.v2",
                &json!({}),
                &json!({"commit_seq": "95"})
            ),
            None
        );
        assert_eq!(
            classify_mutation("ping.v2", &json!({}), &json!({"commit_seq": "95"})),
            None
        );
        assert_eq!(
            classify_mutation(
                "interaction.list.v2",
                &json!({}),
                &json!({"commit_seq": "95"})
            ),
            None
        );

        // Filtered dry-run / not-found / no-op results
        assert_eq!(
            classify_mutation(
                "interaction.expire_due.v2",
                &json!({}),
                &json!({"dry_run": true, "commit_seq": "95"}),
            ),
            None
        );
        assert_eq!(
            classify_mutation(
                "interaction.resolve.v2",
                &json!({}),
                &json!({"found": false, "commit_seq": "95"}),
            ),
            None
        );
        assert_eq!(
            classify_mutation(
                "storage.session.delete.v2",
                &json!({}),
                &json!({"session_deleted": true, "commit_seq": "95"}),
            ),
            None
        );
        assert_eq!(
            classify_mutation("storage.media.commit.v2", &json!({}), &json!({"ok": true})),
            None
        );

        let cfg_ev = classify_mutation(
            "session.console.config.update.v2",
            &json!({"config": {"session_id": "sid-cfg", "owner_id": 7, "model": "gemini-4-neon-medium"}}),
            &json!({"found": true, "commit_seq": "96"}),
        )
        .expect("config update should emit event");
        assert_eq!(cfg_ev.kind, CatalogEventKind::ConsoleTurnUpdated);
        assert_eq!(cfg_ev.session_id.as_deref(), Some("sid-cfg"));
        assert_eq!(cfg_ev.owner_id, Some(7));
    }
}
