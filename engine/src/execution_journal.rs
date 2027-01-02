//! Durable execution state. A writer holds no database lock across a provider
//! operation or a network request. A missing receipt always leaves evidence.
use crate::shipping::client::{JournalReply, JsonPostError};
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
        let revision: i64 = tx.query_row(
            "UPDATE meta SET revision=revision+1 RETURNING revision",
            [],
            |r| r.get(0),
        )?;
        tx.commit()?;
        // The shared list takes this write as it is. Reading every run again
        // took 104 ms and 31 MB for 3,720 of them (2027-01-01). Another process
        // may have written since the list was read; then it is read again.
        if let Some((seen, claims)) = &mut s.snapshot {
            if *seen + 1 == revision {
                *seen = revision;
                let claims = Arc::make_mut(claims);
                let saved = Arc::new(claim.clone());
                match claims.iter_mut().find(|held| held.run_id == claim.run_id) {
                    Some(held) => *held = saved,
                    None => {
                        let at = claims.partition_point(|held| held.claimed_at <= claim.claimed_at);
                        claims.insert(at, saved);
                    }
                }
            }
        }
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
pub struct Pending {
    /// Each is one request: events of one session, in order.
    pub batches: Vec<Vec<Record>>,
    pub count: usize,
    pub rejected: usize,
    pub deferred: usize,
    pub oldest: Option<chrono::DateTime<Utc>>,
}

/// Events one request may carry. A session sends one request at a time, because
/// its events may not overtake each other, so it drains one batch per round
/// trip: a batch of one took 11 minutes for 3,400 events (2026-12-28).
const BATCH_EVENTS: usize = 256;
/// Bytes one request may carry before encoding, unless it carries one event.
/// Within `SEND_TIMEOUT` this needs a 0.2 MB/s uplink plain, less encoded.
const BATCH_BYTES: usize = 1024 * 1024;
/// Sessions one pass reads. Later ones go in the next pass.
const PASS_SESSIONS: usize = 64;
/// Longer than one request may take, so a crash releases the lease soon after.
/// A lease that does lapse early only sends twice, and the host's receipts make
/// the second copy a duplicate.
const LEASE_MS: i64 = 15_000;
const SEND_TIMEOUT: Duration = Duration::from_secs(5);

/// The first unsent event of each session. `ready` covers the whole search.
const HEADS_SQL: &str = "SELECT seq,session,attempts,coalesce(detail,'') LIKE '%:deferred' FROM events WHERE seq IN
    (SELECT min(seq) FROM events WHERE state='pending' AND (?1 IS NULL OR session=?1) GROUP BY session)
    AND retry<=?2 ORDER BY seq LIMIT ?3";
/// Parked events, which no longer hold their session. SQLite does not see that
/// `state='deferred'` implies the `parked` index's own condition, so the query
/// restates it: without that it read the whole journal on every pass.
const PARKED_SQL: &str = "SELECT seq,body FROM events WHERE state IN ('deferred','rejected')
    AND state='deferred' AND (?1 IS NULL OR session=?1) AND retry<=?2 ORDER BY retry LIMIT ?3";

pub fn pending(root: &Path, session: Option<&str>) -> Result<Pending> {
    let mut id = String::new();
    let mut raw: Vec<Vec<(i64, Vec<u8>)>> = Vec::new();
    let mut found = access(root, |s| {
        let (count, first): (usize, Option<i64>) = s.db.query_row(
            "SELECT count(*),min(seq) FROM events WHERE state='pending'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let oldest: Option<i64> =
            s.db.query_row("SELECT created FROM events WHERE seq=?1", [first], |r| {
                r.get(0)
            })
            .optional()?;
        let (deferred,rejected):(usize,usize)=s.db.query_row("SELECT count(*) FILTER (WHERE state='deferred'), count(*) FILTER (WHERE state='rejected') FROM events WHERE state IN ('deferred','rejected')",[],|r| Ok((r.get(0)?,r.get(1)?)))?;
        if count > 0 || deferred > 0 {
            id = s.db.query_row("SELECT id FROM meta", [], |r| r.get(0))?;
            let now = Utc::now().timestamp_millis();
            let limit = PASS_SESSIONS as i64;
            let heads: Vec<(i64, String, u32, bool)> =
                s.db.prepare_cached(HEADS_SQL)?
                    .query_map(params![session, now, limit], |r| {
                        Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
                    })?
                    .collect::<rusqlite::Result<_>>()?;
            let mut next = s.db.prepare_cached(
                "SELECT seq,body FROM events WHERE state='pending' AND session=?1 AND seq>=?2
                 ORDER BY seq LIMIT ?3",
            )?;
            for (head, session, attempts, deferred) in heads {
                // Every event of a failed batch counts the attempt, and the
                // next batch is a quarter as long. A batch the link or the host
                // cannot finish in time gets small enough, and an event that
                // fails its whole request is alone after four attempts (7.5 s).
                // The host stops at an event it defers, so that one goes alone.
                let events = match deferred {
                    true => 1,
                    false => (BATCH_EVENTS >> (2 * attempts.min(8))).max(1),
                };
                let mut rows = next.query(params![session, head, events as i64])?;
                let mut batch = Vec::new();
                let mut bytes = 0;
                while let Some(row) = rows.next()? {
                    let body = row.get_ref(1)?.as_blob()?;
                    bytes += body.len();
                    if !batch.is_empty() && bytes > BATCH_BYTES {
                        break;
                    }
                    batch.push((row.get(0)?, body.to_vec()));
                }
                raw.push(batch);
            }
            let mut parked = s.db.prepare_cached(PARKED_SQL)?;
            let mut rows = parked.query(params![session, now, limit])?;
            while let Some(row) = rows.next()? {
                raw.push(vec![(row.get(0)?, row.get(1)?)]);
            }
        }
        Ok(Pending {
            batches: Vec::new(),
            count,
            deferred,
            rejected,
            oldest: oldest.and_then(chrono::DateTime::from_timestamp_millis),
        })
    })?;
    // Parsed after the lock: a finishing turn needs the journal too.
    for batch in raw {
        let records = batch.into_iter().map(|(seq, body)| {
            Ok(Record {
                root: root.into(),
                id: id.clone(),
                seq,
                event: serde_json::from_slice(&body)?,
            })
        });
        found.batches.push(records.collect::<Result<_>>()?);
    }
    Ok(found)
}

/// Record what became of some of a batch's events, all or none.
fn finish<'a>(
    batch: &[Record],
    outcomes: impl IntoIterator<Item = (i64, &'a str, String)>,
) -> Result<()> {
    let Some(first) = batch.first() else {
        return Ok(());
    };
    access(&first.root, |s| {
        let tx =
            s.db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let now = Utc::now().timestamp_millis();
        // An event the host defers parks on a later deferral, after six attempts. Failures
        // before the first say nothing about its turn, so that one starts the
        // count again. Failures after it do not take the deferral back.
        let mut update = tx.prepare_cached(
            "UPDATE events SET
                state=CASE WHEN ?1='pending' AND (state='deferred' OR (?2 LIKE '%:deferred'
                    AND detail LIKE '%:deferred' AND attempts>=5)) THEN 'deferred' ELSE ?1 END,
                attempts=CASE WHEN ?2 LIKE '%:deferred' AND coalesce(detail,'') NOT LIKE '%:deferred'
                    THEN 1 ELSE attempts+1 END,
                retry=?3+min(60000,500*(1<<min(attempts,7))),
                detail=CASE WHEN ?1='pending' AND detail LIKE '%:deferred' THEN detail ELSE ?2 END
             WHERE seq=?4 AND state IN ('pending','deferred') AND EXISTS(SELECT 1 FROM meta WHERE id=?5)",
        )?;
        for (seq, state, detail) in outcomes {
            update.execute(params![state, detail, now, seq, first.id])?;
        }
        drop(update);
        tx.commit()?;
        Ok(())
    })
}

// Both the foreground wake and background recovery may observe the same
// head. Lease only when about to send, and recover automatically after a crash.
// The head stands for its batch: nothing behind it is offered while it waits.
fn lease(row: &Record) -> Result<bool> {
    access(&row.root, |s| {
        Ok(s.db.execute("UPDATE events SET retry=?1+?4 WHERE seq=?2 AND state IN ('pending','deferred') AND retry<=?1 AND EXISTS(SELECT 1 FROM meta WHERE id=?3)",params![Utc::now().timestamp_millis(),row.seq,row.id,LEASE_MS])?==1)
    })
}

/// Send one batch and record its receipts. Returns how many events settled.
pub async fn replicate(
    client: &crate::shipping::client::ShipperClient,
    mut batch: Vec<Record>,
) -> Result<usize> {
    let Some(head) = batch.first().cloned() else {
        return Ok(0);
    };
    let journal = head.id.clone();
    if !tokio::task::spawn_blocking(move || lease(&head)).await?? {
        return Ok(0);
    }
    if !client.sends_journal_batches() {
        batch.truncate(1);
    }
    for row in &mut batch {
        if row.event.is_object()
            && row.event["device_id"]
                .as_str()
                .is_none_or(|d| d.trim().is_empty())
        {
            row.event["device_id"] = json!(client.machine_name);
        }
    }
    let reply = loop {
        // One event goes with a bare number, which every host reads.
        let seq: Value = match batch.as_slice() {
            [one] => json!(one.seq),
            many => many.iter().map(|row| row.seq).collect(),
        };
        let events: Vec<&Value> = batch.iter().map(|row| &row.event).collect();
        let body =
            serde_json::to_vec(&json!({"journal":{"id":journal,"seq":seq},"events":events}))?;
        let reply = client
            .post_journal(body, batch.len() > 1, SEND_TIMEOUT)
            .await;
        // A refused batch says nothing about any one of its events. Send the
        // first half, until the refusal names one event or a prefix goes.
        match &reply {
            Err(error) if batch.len() > 1 && refused(error, client, &batch) => {
                tracing::warn!(events = batch.len(), %error, "Journal batch refused, sending half");
                batch.truncate(batch.len() / 2);
            }
            _ => break reply,
        }
    };
    let every = |state: &'static str, detail: String| -> Vec<(i64, &'static str, String)> {
        batch
            .iter()
            .map(|row| (row.seq, state, detail.clone()))
            .collect()
    };
    let outcomes = match reply {
        // During rolling upgrades old catalogs return a commit sequence but
        // cannot confirm settlement. Preserve that distinction and all bytes.
        Ok(JournalReply::LegacyCommit(commit)) => {
            every("legacy", format!("legacy-commit:{commit}"))
        }
        Ok(JournalReply::Receipts { id, receipts }) => {
            // The host stops where the order would break. Events it did not
            // reach have no receipt and simply wait their turn.
            let mut outcomes: Vec<_> = batch
                .iter()
                .zip(receipts)
                .take_while(|(row, (seq, _))| id == journal && row.seq == *seq)
                .map(|(row, (seq, status))| {
                    let state = match status.as_str() {
                        "applied" => "applied",
                        "superseded" => "superseded",
                        "rejected" | "conflict" => "rejected",
                        _ => "pending",
                    };
                    (row.seq, state, format!("{id}:{seq}:{status}"))
                })
                .collect();
            if outcomes.is_empty() {
                let detail = "missing or mismatched receipt";
                outcomes.push((batch[0].seq, "pending", detail.into()));
            }
            outcomes
        }
        Err(error) => {
            let state = if refused(&error, client, &batch) {
                "rejected"
            } else {
                "pending"
            };
            every(state, error.to_string().chars().take(512).collect())
        }
    };
    let mut settled = 0;
    for (seq, state, detail) in &outcomes {
        match *state {
            "pending" => {
                tracing::warn!(seq, events = batch.len(), %detail, "Journal delivery will retry");
                break;
            }
            "rejected" => {
                tracing::error!(seq, %detail, "Execution journal rejection retained");
                settled += 1;
            }
            _ => settled += 1,
        }
    }
    tokio::task::spawn_blocking(move || finish(&batch, outcomes)).await??;
    Ok(settled)
}

/// Whether sending the same request again can only fail the same way.
fn refused(
    error: &JsonPostError,
    client: &crate::shipping::client::ShipperClient,
    batch: &[Record],
) -> bool {
    matches!(error.permanent_status_code(), Some(400 | 413 | 422))
        || batch
            .iter()
            .any(|row| crate::outbox::foreign_device_rejection(error, client, &row.event))
}

/// How long a delivered event stays. It holds the identity that keeps a crash
/// between journaling an event and unlinking its inbox file from journaling it
/// again.
const SETTLED_RETENTION: Duration = Duration::from_secs(7 * 24 * 3600);

/// Delete events the host confirmed. Refused, parked and unconfirmed ones stay.
pub fn prune_settled(inbox: &Path, now: chrono::DateTime<Utc>) -> Result<usize> {
    let root = &root(inbox);
    // A file still in the inbox may be of an event delivered since it was
    // written, so nothing delivered after the oldest one goes.
    // An inbox that cannot be read may hold any.
    let mut oldest_file = now;
    let files = match std::fs::read_dir(inbox) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        files => Some(files?),
    };
    for file in files.into_iter().flatten() {
        match file?.metadata() {
            // Delivered and unlinked since it was listed.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
            Ok(file) if file.is_file() => {
                oldest_file = oldest_file.min(file.modified()?.into());
            }
            Ok(_) => {}
        }
    }
    // `retry` is the settlement time plus a backoff of at most a minute.
    let before = oldest_file.min(now - SETTLED_RETENTION).timestamp_millis();
    let mut removed = 0;
    loop {
        // In steps, so a finishing turn never waits for the whole sweep.
        let step = access(root, |s| {
            Ok(s.db.execute(
                "DELETE FROM events WHERE seq IN (SELECT seq FROM events
                 WHERE state IN ('applied','superseded') AND retry<?1 ORDER BY seq LIMIT 1000)",
                [before],
            )?)
        })?;
        removed += step;
        if step == 0 {
            return Ok(removed);
        }
    }
}

pub fn durable(event: &Value) -> bool {
    match event["kind"].as_str() {
        Some("phase_signal" | "title_signal") => false,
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
pub async fn send(
    client: &crate::shipping::client::ShipperClient,
    batches: Vec<Vec<Record>>,
) -> usize {
    use futures_util::{stream, StreamExt};
    stream::iter(batches.into_iter().map(|batch| async move {
        replicate(client, batch).await.unwrap_or_else(|error| {
            tracing::warn!(%error,"Journal receipt persistence failed");
            0
        })
    }))
    .buffer_unordered(8)
    .fold(0, |total, settled| async move { total + settled })
    .await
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

    fn settle(rows: &[Record], state: &'static str, detail: &str) {
        let outcomes = rows.iter().map(|row| (row.seq, state, detail.to_string()));
        finish(rows, outcomes).unwrap();
    }

    /// `n` events of one session, `size` bytes each.
    fn fill(root: &Path, session: &str, n: usize, size: usize) {
        let text = "x".repeat(size);
        let events: Vec<Value> = (0..n)
            .map(|i| json!({"session_id":session,"kind":"wake_signal","n":i,"text":text}))
            .collect();
        append(root, &events).unwrap();
    }

    #[test]
    fn finding_the_next_events_never_scans_the_journal() {
        let dir = tempfile::tempdir().unwrap();
        append(dir.path(), &[]).unwrap();
        access(dir.path(), |s| {
            for sql in [HEADS_SQL, PARKED_SQL] {
                let mut plan = s.db.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))?;
                let steps: Vec<String> = plan
                    .query_map(params![None::<String>, 0, 64], |r| r.get(3))?
                    .collect::<rusqlite::Result<_>>()?;
                // Reading an index is fine: `ready` and `parked` hold only
                // unsent events. The table holds every event ever sent.
                assert!(steps.iter().all(|step| step != "SCAN events"), "{steps:?}");
            }
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn a_batch_is_one_sessions_run_and_shrinks_when_it_fails() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fill(root, "a", BATCH_EVENTS + 1, 1);
        fill(root, "b", 3, BATCH_BYTES / 2);
        let sizes = || -> Vec<usize> {
            access(root, |s| {
                s.db.execute("UPDATE events SET retry=0", [])?;
                Ok(())
            })
            .unwrap();
            let batches = pending(root, None).unwrap().batches;
            batches.iter().map(Vec::len).collect()
        };
        assert_eq!(
            sizes(),
            [BATCH_EVENTS, 1],
            "b's second event breaks the byte limit"
        );
        for expected in [64, 16, 4, 1, 1] {
            let batch = pending(root, Some("a")).unwrap().batches.remove(0);
            settle(&batch, "pending", "503");
            assert_eq!(sizes()[0], expected);
        }
        // Once the head goes, the rest grows back instead of going one by one.
        let head = pending(root, Some("a")).unwrap().batches.remove(0);
        settle(&head, "applied", "ok");
        let mut requests = 1;
        while let Some(batch) = pending(root, Some("a")).unwrap().batches.pop() {
            settle(&batch, "applied", "ok");
            requests += 1;
            sizes();
        }
        assert!(requests < 20, "{requests}");
    }

    /// A Runtime Host whose answer to each request the test decides: status,
    /// extra header line, body. Returns the client and the sequences it was sent.
    async fn scripted_host(
        answer: impl Fn(&str, &[i64], &Value) -> (u16, String, Value) + Send + 'static,
    ) -> (
        crate::shipping::client::ShipperClient,
        Arc<Mutex<Vec<Vec<i64>>>>,
    ) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let config = crate::config::ShipperConfig {
            api_url: format!("http://{}", listener.local_addr().unwrap()),
            api_token: Some("token".into()),
            machine_name: "local".into(),
            ..Default::default()
        };
        let client = crate::shipping::client::ShipperClient::with_compression(
            &config,
            crate::pipeline::compressor::CompressionAlgo::Zstd,
        )
        .unwrap();
        let sent = Arc::new(Mutex::new(Vec::new()));
        let log = sent.clone();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let mut bytes = Vec::new();
                let request: Value = loop {
                    let mut chunk = [0u8; 65536];
                    let read = socket.read(&mut chunk).await.unwrap();
                    assert!(read > 0, "request ended early");
                    bytes.extend_from_slice(&chunk[..read]);
                    let Some(end) = bytes.windows(4).position(|w| w == b"\r\n\r\n") else {
                        continue;
                    };
                    let body = &bytes[end + 4..];
                    let head = String::from_utf8_lossy(&bytes[..end]).to_ascii_lowercase();
                    let length = head
                        .lines()
                        .find_map(|line| line.strip_prefix("content-length: "))
                        .unwrap()
                        .parse::<usize>()
                        .unwrap();
                    if body.len() < length {
                        continue;
                    }
                    break if head.contains("content-encoding: zstd") {
                        serde_json::from_slice(&zstd::stream::decode_all(body).unwrap()).unwrap()
                    } else {
                        serde_json::from_slice(body).unwrap()
                    };
                };
                let seq = &request["journal"]["seq"];
                let seqs: Vec<i64> = match seq.as_array() {
                    Some(many) => many.iter().map(|s| s.as_i64().unwrap()).collect(),
                    None => vec![seq.as_i64().unwrap()],
                };
                log.lock().unwrap().push(seqs.clone());
                let id = request["journal"]["id"].as_str().unwrap();
                let (status, header, body) = answer(id, &seqs, &request);
                let body = body.to_string();
                let reply = format!(
                    "HTTP/1.1 {status} X\r\n{header}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(reply.as_bytes()).await.unwrap();
            }
        });
        (client, sent)
    }

    fn receipts(id: &str, seqs: &[i64], status: &str) -> Value {
        let receipts: Vec<Value> = seqs.iter().map(|seq| json!([seq, status])).collect();
        json!({"journal":{"id":id,"receipts":receipts}})
    }

    async fn drain(client: &crate::shipping::client::ShipperClient, root: &Path) {
        for _ in 0..500 {
            access(root, |s| {
                Ok(s.db.execute("UPDATE events SET retry=0", [])?)
            })
            .unwrap();
            let next = pending(root, None).unwrap();
            if next.count == 0 {
                return;
            }
            send(client, next.batches).await;
        }
        panic!("the journal never drained");
    }

    fn states(root: &Path) -> Vec<String> {
        access(root, |s| {
            let mut stmt = s.db.prepare("SELECT state FROM events ORDER BY seq")?;
            let states = stmt.query_map([], |r| r.get(0))?;
            Ok(states.collect::<rusqlite::Result<_>>()?)
        })
        .unwrap()
    }

    #[tokio::test]
    async fn only_the_events_the_host_answered_for_leave_the_journal() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fill(root, "a", 5, 1);
        // The host stops behind the third, then takes the rest.
        let (client, sent) = scripted_host(|id, seqs, _| {
            let mut reply = receipts(id, seqs, "applied");
            if seqs[0] == 1 {
                let reached = reply["journal"]["receipts"].as_array_mut().unwrap();
                reached.truncate(3);
                reached[2][1] = json!("deferred");
            }
            (200, String::new(), reply)
        })
        .await;
        let first = pending(root, None).unwrap().batches;
        assert_eq!(send(&client, first).await, 2);
        assert_eq!(
            states(root),
            ["applied", "applied", "pending", "pending", "pending"]
        );
        assert!(
            pending(root, None).unwrap().batches.is_empty(),
            "nothing goes around the event that waits"
        );
        drain(&client, root).await;
        assert_eq!(states(root), ["applied"; 5]);
        assert_eq!(sent.lock().unwrap().concat(), [1, 2, 3, 4, 5, 3, 4, 5]);
    }

    #[tokio::test]
    async fn one_bad_event_is_found_and_the_rest_is_delivered() {
        for (status, expected) in [(422, "rejected"), (503, "pending")] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path();
            fill(root, "a", 200, 100);
            let (client, sent) = scripted_host(move |id, seqs, _| {
                if seqs.contains(&100) {
                    return (status, String::new(), json!({}));
                }
                (200, String::new(), receipts(id, seqs, "applied"))
            })
            .await;
            for _ in 0..60 {
                access(root, |s| {
                    Ok(s.db.execute("UPDATE events SET retry=0", [])?)
                })
                .unwrap();
                send(&client, pending(root, None).unwrap().batches).await;
            }
            let states = states(root);
            assert_eq!(states[..99], ["applied"; 99], "{status}");
            assert_eq!(states[99], expected, "{status}");
            if status == 422 {
                assert_eq!(states[100..], ["applied"; 100]);
                assert!(sent.lock().unwrap().len() < 60);
            }
        }
    }

    #[tokio::test]
    async fn a_host_from_before_batches_gets_one_event_at_a_time() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fill(root, "a", 40, 1);
        let (client, sent) = scripted_host(|id, seqs, request| {
            if !request["journal"]["seq"].is_i64() {
                return (422, String::new(), json!({}));
            }
            let header = format!("x-longhouse-journal-receipt: {id}:{}:applied\r\n", seqs[0]);
            (200, header, json!({"accepted": 1}))
        })
        .await;
        drain(&client, root).await;
        assert_eq!(states(root), ["applied"; 40]);
        let sent = sent.lock().unwrap().len();
        assert!(
            sent <= 40 + 6,
            "asked for a batch once, not per event: {sent}"
        );
    }

    #[test]
    fn pruning_removes_only_old_confirmed_events() {
        let dir = tempfile::tempdir().unwrap();
        let inbox = dir.path().join("runtime-events-outbox");
        std::fs::create_dir_all(&inbox).unwrap();
        let root = &root(&inbox);
        for state in ["applied", "superseded", "rejected", "legacy", "pending"] {
            fill(root, state, 1, 1);
            let batch = pending(root, Some(state)).unwrap().batches.remove(0);
            settle(&batch, state, "");
        }
        let now = Utc::now();
        assert_eq!(prune_settled(&inbox, now).unwrap(), 0);
        let later = now + chrono::Duration::days(8);
        // An undeleted file would journal its delivered event again.
        let file = std::fs::File::create(inbox.join("stuck.json")).unwrap();
        file.set_modified((now - chrono::Duration::minutes(1)).into())
            .unwrap();
        assert_eq!(prune_settled(&inbox, later).unwrap(), 0);
        std::fs::remove_file(inbox.join("stuck.json")).unwrap();
        assert_eq!(prune_settled(&inbox, later).unwrap(), 2);
        let left: Vec<Value> = all(root).iter().map(|e| e["session_id"].clone()).collect();
        assert_eq!(left, ["rejected", "legacy", "pending"]);
    }

    #[test]
    fn failures_on_the_way_do_not_count_as_deferrals() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fill(root, "a", 1, 1);
        let batch = pending(root, None).unwrap().batches.remove(0);
        for _ in 0..20 {
            settle(&batch, "pending", "offline");
        }
        fill(root, "a", 9, 1);
        // The link drops every other request, and the host defers the rest.
        for round in 0..3 {
            for detail in ["id:1:deferred", "timed out"] {
                settle(&batch, "pending", detail);
                access(root, |s| {
                    Ok(s.db.execute("UPDATE events SET retry=0", [])?)
                })
                .unwrap();
                let next = pending(root, None).unwrap().batches;
                assert_eq!(
                    next[0].len(),
                    1,
                    "round {round}: nothing behind it is reached"
                );
            }
        }
        assert_eq!(states(root)[0], "pending");
        settle(&batch, "pending", "id:1:deferred");
        assert_eq!(states(root)[0], "deferred");
    }

    #[tokio::test]
    async fn two_senders_of_one_batch_send_it_once() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fill(root, "a", 5, 1);
        let (client, sent) =
            scripted_host(|id, seqs, _| (200, String::new(), receipts(id, seqs, "applied"))).await;
        let both = [(); 2].map(|_| pending(root, None).unwrap().batches);
        let [pump, daemon] = both.map(|batches| send(&client, batches));
        let (pump, daemon) = tokio::join!(pump, daemon);
        assert_eq!(pump + daemon, 5);
        assert_eq!(sent.lock().unwrap().len(), 1);
    }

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
        let head = pending(root, None).unwrap().batches.remove(0);
        let head = &head[..1];
        for _ in 0..6 {
            settle(head, "pending", "id:1:deferred");
        }
        let batch = pending(root, None).unwrap();
        assert_eq!(batch.deferred, 1);
        assert_eq!(batch.batches[0][0].event, events[1]);
        access(root, |s| {
            s.db.execute("UPDATE events SET retry=0", [])?;
            Ok(())
        })
        .unwrap();
        let batches = pending(root, None).unwrap().batches;
        assert_eq!(
            batches[1][0].seq, head[0].seq,
            "parked, behind the live head"
        );
        settle(head, "applied", "id:1:applied");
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
        assert_eq!(
            after.batches.iter().map(Vec::len).collect::<Vec<_>>(),
            [2, 1]
        );
        let first = &after.batches[0][0];
        assert_eq!(first.id, before.batches[0][0].id);
        assert_eq!(first.seq, before.batches[0][0].seq);
        assert!(lease(first).unwrap());
        assert!(!lease(first).unwrap());
        settle(&after.batches[0][..1], "pending", "missing receipt");
        assert_eq!(pending(root, None).unwrap().batches[0][0].event, events[2]);
        settle(&after.batches[0][..1], "rejected", "foreign device");
        assert_eq!(pending(root, None).unwrap().batches[0][0].event, events[1]);
        assert_eq!(all(root), events);
    }
}
