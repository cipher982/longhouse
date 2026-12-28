//! Durable execution state. A writer holds no database lock across a provider
//! operation or a network request. A missing receipt always leaves evidence.
use crate::turn_claims::TurnClaim;
use anyhow::Result;
use chrono::Utc;
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde_json::{json, Value};
use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};
use uuid::Uuid;

pub fn root(inbox: &Path) -> PathBuf {
    if inbox.ends_with("runtime-events-outbox") {
        inbox.with_file_name("turn-claims")
    } else {
        inbox.join("turn-claims")
    }
}
const DB: &str = "execution.sqlite3";

type ClaimSnapshot = Arc<Vec<Arc<TurnClaim>>>;

struct Store {
    path: PathBuf,
    db: Connection,
    snapshot: Option<(i64, ClaimSnapshot)>,
}

// Keep the active WAL open across ticks. Tests and multiple homes must never
// reuse a connection for another directory.
static STORE: Mutex<Option<Store>> = Mutex::new(None);

fn open(root: &Path) -> Result<Store> {
    std::fs::create_dir_all(root)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(root, std::fs::Permissions::from_mode(0o700))?;
    }
    let path = root.join(DB);
    let mut db = Connection::open(&path)?;
    db.busy_timeout(Duration::from_secs(5))?;
    db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL; PRAGMA fullfsync=ON;")?;
    let version = db.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))?;
    anyhow::ensure!(
        matches!(version, 0 | 1),
        "unsupported execution journal version {version}"
    );
    if version == 0 {
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if tx.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))? == 0 {
            tx.execute_batch("CREATE TABLE meta(id TEXT PRIMARY KEY,revision INTEGER NOT NULL);
            CREATE TABLE unreadable(run TEXT PRIMARY KEY, error TEXT NOT NULL);
            CREATE TABLE runs(run TEXT PRIMARY KEY, body BLOB NOT NULL);
            CREATE INDEX by_launch ON runs(json_extract(CAST(body AS TEXT),'$.launch_id'));
            CREATE TABLE events(seq INTEGER PRIMARY KEY AUTOINCREMENT,session TEXT NOT NULL, identity TEXT NOT NULL UNIQUE,
                body BLOB NOT NULL, created INTEGER NOT NULL, state TEXT NOT NULL DEFAULT 'pending',
                retry INTEGER NOT NULL DEFAULT 0, attempts INTEGER NOT NULL DEFAULT 0, detail TEXT);
            CREATE INDEX ready ON events(session,seq) WHERE state='pending';
            CREATE INDEX parked ON events(state,retry) WHERE state IN ('deferred','rejected');
            PRAGMA user_version=1;")?;
            tx.execute("INSERT INTO meta VALUES(?,0)", [Uuid::new_v4().to_string()])?;
            for entry in std::fs::read_dir(root)? {
                let path = entry?.path();
                if path.extension().is_some_and(|s| s == "json")
                    && path
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .is_some_and(|s| Uuid::parse_str(s).is_ok())
                {
                    let run = path
                        .file_stem()
                        .expect("validated UUID stem")
                        .to_string_lossy();
                    let parsed = (|| -> Result<_> {
                        let bytes = std::fs::read(&path)?;
                        let claim: TurnClaim = serde_json::from_slice(&bytes)?;
                        anyhow::ensure!(claim.run_id == run, "mismatched claim identity");
                        Ok((claim, bytes))
                    })();
                    let (claim, bytes) = match parsed {
                        Ok(pair) => pair,
                        Err(error) => {
                            // Preserve the source and fence this run against a
                            // second launch without disabling unrelated runs.
                            tracing::error!(%run,%error,"Unreadable legacy claim retained");
                            tx.execute(
                                "INSERT INTO unreadable VALUES(?,?)",
                                params![run, error.to_string()],
                            )?;
                            continue;
                        }
                    };
                    tx.execute("INSERT INTO runs VALUES(?,?)", params![claim.run_id, bytes])?;
                }
            }
        }
        tx.commit()?;
    }
    Ok(Store {
        path,
        db,
        snapshot: None,
    })
}

fn access<T>(root: &Path, f: impl FnOnce(&mut Store) -> Result<T>) -> Result<T> {
    let mut guard = STORE.lock().unwrap_or_else(|e| e.into_inner());
    if guard
        .as_ref()
        .is_none_or(|s| s.path != root.join(DB) || !s.path.exists())
    {
        *guard = Some(open(root)?);
    }
    f(guard.as_mut().expect("opened execution journal"))
}
/// Hooks must never open a writer, wait for migration, or scan every historical
/// run to identify the latest turn on a parked Claude process.
pub fn claude_hook_run(root: &Path, session: &str, initial: &str) -> Result<Option<String>> {
    let db =
        Connection::open_with_flags(root.join(DB), rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    db.busy_timeout(Duration::from_millis(20))?;
    Ok(db
        .query_row(
            "SELECT run FROM runs
        WHERE json_extract(CAST(body AS TEXT),'$.launch_id') =
             (SELECT json_extract(CAST(body AS TEXT),'$.launch_id') FROM runs WHERE run=?1)
          AND json_extract(CAST(body AS TEXT),'$.session_id')=?2
          AND json_extract(CAST(body AS TEXT),'$.provider')='claude'
        ORDER BY json_extract(CAST(body AS TEXT),'$.state') IN ('terminal','failed'),
                 json_extract(CAST(body AS TEXT),'$.claimed_at') DESC LIMIT 1",
            params![initial, session],
            |r| r.get(0),
        )
        .optional()?)
}

pub fn peek(root: &Path, run: &str) -> Result<Option<TurnClaim>> {
    if !root.try_exists()? {
        return Ok(None);
    }
    access(root, |store| {
        let bytes: Option<Vec<u8>> = store
            .db
            .query_row("SELECT body FROM runs WHERE run=?", [run], |r| r.get(0))
            .optional()?;
        if bytes.is_none() {
            if let Some(reason) = store
                .db
                .query_row("SELECT error FROM unreadable WHERE run=?", [run], |r| {
                    r.get::<_, String>(0)
                })
                .optional()?
            {
                anyhow::bail!("unreadable legacy claim {run}: {reason}");
            }
        }
        Ok(bytes.map(|b| serde_json::from_slice(&b)).transpose()?)
    })
}
pub fn list(root: &Path) -> Result<Arc<Vec<Arc<TurnClaim>>>> {
    if !root.try_exists()? {
        return Ok(Arc::default());
    }
    access(root, |s| {
        let rev =
            s.db.query_row("SELECT revision FROM meta", [], |r| r.get(0))?;
        if let Some((r, snapshot)) = &s.snapshot {
            if *r == rev {
                return Ok(snapshot.clone());
            }
        }
        let mut stmt = s.db.prepare("SELECT body FROM runs")?;
        let mut claims = Vec::new();
        for row in stmt.query_map([], |r| r.get::<_, Vec<u8>>(0))? {
            claims.push(Arc::new(serde_json::from_slice::<TurnClaim>(&row?)?));
        }
        claims.sort_by(|a, b| a.claimed_at.cmp(&b.claimed_at));
        let snapshot = Arc::new(claims);
        s.snapshot = Some((rev, snapshot.clone()));
        Ok(snapshot)
    })
}

fn insert(db: &Connection, event: &Value, created: i64) -> Result<()> {
    let body = serde_json::to_vec(event)?;
    let session = event["session_id"]
        .as_str()
        .or(event["runtime_key"].as_str())
        .unwrap_or_default();
    // The same immutable event can be recovered from a claim and an inbox
    // after a crash. Distinct observations can share a provider dedupe key.
    use sha2::{Digest, Sha256};
    let key = format!("{:x}", Sha256::digest(&body));
    db.execute(
        "INSERT INTO events(session,identity,body,created) VALUES(?,?,?,?)
         ON CONFLICT(identity) DO NOTHING",
        params![session, key, body, created],
    )?;
    Ok(())
}

/// Return the updated claim only after every event and the claim have committed.
pub fn save(root: &Path, mut claim: TurnClaim) -> Result<TurnClaim> {
    access(root, |s| {
        let tx =
            s.db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let changed: bool = tx.query_row(
            "SELECT NOT EXISTS(SELECT 1 FROM runs WHERE run=?1 AND
             json_extract(CAST(body AS TEXT),'$.source_path') IS ?2 AND
             json_extract(CAST(body AS TEXT),'$.state') IS ?3 AND
             json_extract(CAST(body AS TEXT),'$.provider_thread_id') IS ?4)",
            params![
                claim.run_id,
                claim.source_path,
                claim.state,
                claim.provider_thread_id
            ],
            |r| r.get(0),
        )?;
        let now = Utc::now().timestamp_millis();
        if let Some(event) = &claim.terminal_event {
            if !claim.terminal_event_handed_off
                && !crate::fault_injection::should_drop_runtime_event(event)
            {
                insert(&tx, event, now)?;
                claim.terminal_event_handed_off = true;
            }
        }
        if let Some(event) = &claim.invocation_close_event {
            if !claim.invocation_close_event_handed_off
                && !crate::fault_injection::should_drop_runtime_event(event)
            {
                insert(&tx, &crate::outbox::delegation_cleared_by(event), now)?;
                insert(&tx, event, now)?;
                claim.invocation_close_event_handed_off = true;
                claim.invocation_state = Some("closed".into());
            }
        }
        tx.execute(
            "INSERT INTO runs VALUES(?,?) ON CONFLICT(run) DO UPDATE SET body=excluded.body",
            params![claim.run_id, serde_json::to_vec(&claim)?],
        )?;
        tx.execute("UPDATE meta SET revision=revision+1", [])?;
        tx.commit()?;
        if changed {
            // A disposable watcher hint, never consulted for ownership.
            let hint = json!({"provider":claim.provider,"source_path":claim.source_path});
            let _ = std::fs::write(
                root.join(format!("{}.binding", claim.run_id)),
                hint.to_string(),
            );
        }
        Ok(claim)
    })
}

pub fn publish(inbox: &Path, event: &Value) -> Result<()> {
    if durable(event) && !crate::fault_injection::should_drop_runtime_event(event) {
        match append(&root(inbox), std::slice::from_ref(event)) {
            Ok(()) => return Ok(()),
            Err(error) => {
                tracing::error!(%error,"Journal unavailable, preserving Console event in inbox")
            }
        }
    }
    crate::outbox::enqueue_runtime_event(inbox, event)
}

pub fn append(root: &Path, events: &[Value]) -> Result<()> {
    access(root, |s| {
        let tx =
            s.db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        for event in events {
            insert(&tx, event, Utc::now().timestamp_millis())?;
        }
        tx.commit()?;
        Ok(())
    })
}

#[derive(Debug, Clone)]
pub struct Record {
    pub root: PathBuf,
    pub id: String,
    pub seq: i64,
    pub event: Value,
}
pub struct Batch {
    pub records: Vec<Record>,
    pub count: usize,
    pub rejected: usize,
    pub deferred: usize,
    pub oldest: Option<chrono::DateTime<Utc>>,
}
pub fn pending(root: &Path, session: Option<&str>) -> Result<Batch> {
    access(root, |s| {
        let (count, oldest): (usize, Option<i64>) = s.db.query_row(
            "SELECT count(*),min(created) FROM events WHERE state='pending'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let (deferred,rejected):(usize,usize)=s.db.query_row("SELECT count(*) FILTER (WHERE state='deferred'), count(*) FILTER (WHERE state='rejected') FROM events WHERE state IN ('deferred','rejected')",[],|r| Ok((r.get(0)?,r.get(1)?)))?;
        let mut records = Vec::new();
        if count > 0 || deferred > 0 {
            let id: String = s.db.query_row("SELECT id FROM meta", [], |r| r.get(0))?;
            let mut stmt=s.db.prepare("SELECT seq,body FROM events WHERE seq IN
                (SELECT min(seq) FROM events WHERE state='pending' AND (?1 IS NULL OR session=?1) GROUP BY session
                 UNION ALL SELECT seq FROM events WHERE state='deferred' AND (?1 IS NULL OR session=?1))
                AND retry<=?2 ORDER BY seq LIMIT 64")?;
            for row in stmt.query_map(params![session, Utc::now().timestamp_millis()], |r| {
                Ok((r.get(0)?, r.get::<_, Vec<u8>>(1)?))
            })? {
                let (seq, body) = row?;
                records.push(Record {
                    root: root.into(),
                    id: id.clone(),
                    seq,
                    event: serde_json::from_slice(&body)?,
                });
            }
        }
        Ok(Batch {
            records,
            count,
            deferred,
            rejected,
            oldest: oldest.and_then(chrono::DateTime::from_timestamp_millis),
        })
    })
}
fn finish(row: &Record, state: &str, detail: &str) -> Result<()> {
    access(&row.root, |s| {
        s.db.execute("UPDATE events SET state=CASE WHEN ?1='pending' AND (state='deferred' OR (?2 LIKE '%:deferred' AND attempts>=5)) THEN 'deferred' ELSE ?1 END,detail=?2, attempts=attempts+1,
            retry=?3+min(60000,500*(1<<min(attempts,7))) WHERE seq=?4 AND state IN ('pending','deferred') AND EXISTS(SELECT 1 FROM meta WHERE id=?5)",
            params![state,detail,Utc::now().timestamp_millis(),row.seq,row.id])?;
        Ok(())
    })
}
// Both the foreground wake and background recovery may observe the same
// head. Lease only when about to send, and recover automatically after a crash.
fn lease(row: &Record) -> Result<bool> {
    access(&row.root, |s| {
        Ok(s.db.execute("UPDATE events SET retry=?1+15000 WHERE seq=?2 AND state IN ('pending','deferred') AND retry<=?1 AND EXISTS(SELECT 1 FROM meta WHERE id=?3)",params![Utc::now().timestamp_millis(),row.seq,row.id])?==1)
    })
}
pub async fn replicate(
    client: &crate::shipping::client::ShipperClient,
    row: Record,
) -> Result<bool> {
    let candidate = row.clone();
    if !tokio::task::spawn_blocking(move || lease(&candidate)).await?? {
        return Ok(false);
    }
    let mut event = row.event.clone();
    if event.is_object()
        && event["device_id"]
            .as_str()
            .is_none_or(|d| d.trim().is_empty())
    {
        event["device_id"] = json!(client.machine_name);
    }
    let body =
        serde_json::to_vec(&json!({"journal":{"id":row.id,"seq":row.seq},"events":[event]}))?;
    let prefix = format!("{}:{}:", row.id, row.seq);
    let (state, detail) = match client.post_journal(body).await {
        // During rolling upgrades old catalogs return a commit sequence but
        // cannot confirm settlement. Preserve that distinction and all bytes.
        Ok(header) if header.starts_with("legacy-commit:") => ("legacy".into(), header),
        Ok(header) => {
            let Some(status) = header.strip_prefix(&prefix) else {
                tracing::warn!(seq = row.seq, "Missing or mismatched journal receipt");
                tokio::task::spawn_blocking(move || {
                    finish(&row, "pending", "missing or mismatched receipt")
                })
                .await??;
                return Ok(false);
            };
            match status {
                "applied" | "superseded" => (status.to_string(), header),
                "rejected" | "conflict" => ("rejected".into(), header),
                _ => ("pending".into(), header),
            }
        }
        Err(error) => {
            let foreign = crate::outbox::foreign_device_rejection(&error, client, &row.event);
            let permanent =
                foreign || matches!(error.permanent_status_code(), Some(400 | 413 | 422));
            (
                if permanent { "rejected" } else { "pending" }.into(),
                error.to_string().chars().take(512).collect(),
            )
        }
    };
    if state == "rejected" {
        tracing::error!(seq=row.seq,%detail,"Execution journal rejection retained");
    }
    if state == "pending" {
        tracing::warn!(seq=row.seq,%detail,"Journal delivery will retry");
    }
    let settled = state != "pending";
    tokio::task::spawn_blocking(move || finish(&row, &state, &detail)).await??;
    Ok(settled)
}

pub fn durable(event: &Value) -> bool {
    match event["kind"].as_str() {
        Some("phase_signal" | "status_assertion" | "title_signal") => false,
        // Only the delivery receipt, which also carries a slash command's answer.
        // A live tool preview has a `command` too (its shell line). Its events
        // go out one at a time per session, so a chatty command journaled here
        // holds the run's terminal, and the next queued message, for minutes.
        Some("progress_signal") => {
            event["payload"]["progress_kind"] == crate::omp_print::PROMPT_DELIVERED_PROGRESS
        }
        _ => true,
    }
}
pub async fn send(client: &crate::shipping::client::ShipperClient, records: Vec<Record>) -> usize {
    use futures_util::{stream, StreamExt};
    stream::iter(records.into_iter().map(|row| async move {
        match replicate(client, row).await {
            Ok(true) => 1usize,
            Ok(false) => 0,
            Err(error) => {
                tracing::warn!(%error,"Journal receipt persistence failed");
                0
            }
        }
    }))
    .buffer_unordered(8)
    .collect::<Vec<_>>()
    .await
    .into_iter()
    .sum()
}

#[cfg(test)]
pub fn all(root: &Path) -> Vec<Value> {
    access(root, |s| {
        let mut stmt = s.db.prepare("SELECT body FROM events ORDER BY seq")?;
        let mut out = Vec::new();
        for row in stmt.query_map([], |r| r.get::<_, Vec<u8>>(0))? {
            out.push(serde_json::from_slice(&row?)?);
        }
        Ok(out)
    })
    .unwrap()
}

#[cfg(test)]
pub fn captured(inbox: &Path) -> Vec<Value> {
    let mut events = all(&root(inbox));
    events.extend(
        std::fs::read_dir(inbox)
            .into_iter()
            .flatten()
            .filter_map(|e| std::fs::read(e.ok()?.path()).ok())
            .filter_map(|b| serde_json::from_slice::<Value>(&b).ok()),
    );
    events
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_failed_close_rolls_back_the_cleared_delegation_and_can_be_retried() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let registry = crate::turn_claims::TurnClaimRegistry::new(root.to_owned());
        let run = Uuid::new_v4().to_string();
        registry
            .claim(&run, &run, &run, None, None, "test")
            .unwrap();
        registry.record_invocation_state(&run, "parked", 2).unwrap();
        let close = json!({
            "run_id": run, "session_id": run, "kind": "invocation_closed",
            "dedupe_key": format!("close:{run}"), "occurred_at": Utc::now().to_rfc3339()
        });
        let db = Connection::open(root.join(DB)).unwrap();
        db.execute_batch(
            "CREATE TRIGGER fail_close BEFORE INSERT ON events
            WHEN json_extract(CAST(NEW.body AS TEXT), '$.kind') = 'invocation_closed'
            BEGIN SELECT RAISE(ABORT, 'injected failure'); END;",
        )
        .unwrap();
        let error = registry
            .retain_invocation_close_event(&run, close.clone())
            .unwrap_err();
        assert!(error.to_string().contains("injected failure"));
        assert!(all(root).is_empty());
        let claim = registry.read(&run).unwrap();
        assert_eq!(claim.invocation_state.as_deref(), Some("parked"));
        assert!(claim.invocation_close_event.is_none());

        db.execute_batch("DROP TRIGGER fail_close").unwrap();
        registry
            .retain_invocation_close_event(&run, close.clone())
            .unwrap();
        assert_eq!(
            all(root),
            vec![crate::outbox::delegation_cleared_by(&close), close]
        );
        assert_eq!(
            registry.read(&run).unwrap().invocation_state.as_deref(),
            Some("closed")
        );
    }

    #[test]
    fn live_tool_output_never_queues_ahead_of_the_run_terminal() {
        let dir = tempfile::tempdir().unwrap();
        let inbox = dir.path().join("outbox");
        std::fs::create_dir_all(&inbox).unwrap();
        for completed in [false, true] {
            let preview = json!({"session_id":"a","kind":"progress_signal","payload":{
                "progress_kind":"console_live_tool_item","command":"git grep x",
                "output":"line","completed":completed}});
            assert!(!durable(&preview));
            publish(&inbox, &preview).unwrap();
        }
        let answer = json!({"session_id":"a","kind":"progress_signal","payload":{
            "progress_kind":"prompt_delivered","command":{"name":"goal","ran":true}}});
        let terminal = json!({"session_id":"a","kind":"terminal_signal"});
        publish(&inbox, &answer).unwrap();
        publish(&inbox, &terminal).unwrap();
        assert_eq!(all(&root(&inbox)), vec![answer, terminal]);
    }

    #[test]
    fn corrupt_legacy_claim_fences_only_its_own_run() {
        let dir = tempfile::tempdir().unwrap();
        let run = Uuid::new_v4().to_string();
        let path = dir.path().join(format!("{run}.json"));
        std::fs::write(&path, b"{").unwrap();
        assert!(peek(dir.path(), &run).is_err());
        assert!(peek(dir.path(), &Uuid::new_v4().to_string())
            .unwrap()
            .is_none());
        append(dir.path(), &[json!({"kind":"wake_signal"})]).unwrap();
        assert_eq!(pending(dir.path(), None).unwrap().count, 1);
        assert_eq!(std::fs::read(path).unwrap(), b"{");
    }

    #[test]
    fn deferred_turn_is_retried_without_blocking_the_session() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let events = [
            json!({"session_id":"a","kind":"terminal_signal"}),
            json!({"session_id":"a","kind":"wake_signal"}),
        ];
        append(root, &events).unwrap();
        let head = pending(root, None).unwrap().records.remove(0);
        for _ in 0..6 {
            finish(&head, "pending", "id:1:deferred").unwrap();
        }
        let batch = pending(root, None).unwrap();
        assert_eq!(batch.deferred, 1);
        assert_eq!(batch.records[0].event, events[1]);
        access(root, |s| {
            s.db.execute("UPDATE events SET retry=0", [])?;
            Ok(())
        })
        .unwrap();
        assert_eq!(pending(root, None).unwrap().records[0].seq, head.seq);
        finish(&head, "applied", "id:1:applied").unwrap();
        assert_eq!(pending(root, None).unwrap().deferred, 0);
    }

    #[test]
    fn restart_preserves_identity_order_and_isolates_a_rejected_head() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let events = [
            json!({"session_id":"a","kind":"wake_signal"}),
            json!({"session_id":"a","kind":"terminal_signal"}),
            json!({"session_id":"b","kind":"wake_signal"}),
        ];
        append(root, &events).unwrap();
        let before = pending(root, None).unwrap();
        append(&root.join("other"), &[]).unwrap();
        append(root, &events).unwrap();
        let after = pending(root, None).unwrap();
        assert_eq!(after.count, 3);
        assert_eq!(after.records.len(), 2);
        let first = &after.records[0];
        assert_eq!(first.id, before.records[0].id);
        assert_eq!(first.seq, before.records[0].seq);
        assert!(lease(first).unwrap());
        assert!(!lease(first).unwrap());
        finish(first, "pending", "missing receipt").unwrap();
        assert_eq!(pending(root, None).unwrap().records[0].event, events[2]);
        finish(first, "rejected", "foreign device").unwrap();
        assert_eq!(pending(root, None).unwrap().records[0].event, events[1]);
        assert_eq!(all(root), events);
    }
}
