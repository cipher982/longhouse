//! Single-writer OS thread, exclusive `catalogd.lock` flock, and `BEGIN IMMEDIATE` store.

use chrono::{DateTime, Utc};
use longhouse_catalog_core::time::format_python_utc_iso;
use longhouse_catalog_core::writer_policy::{
    AdmissionVerdict, LaneQueue, WriterAdmissionState, WriterLane,
    CATALOG_WRITER_DERIVED_MAX_DEPTH_DEFAULT, CATALOG_WRITER_MAX_DEPTH_DEFAULT,
    EMBEDDING_PROJECTOR_ID,
};
use longhouse_core::catalog_rpc::monotonic_ns_now;
use rusqlite::{Connection, OpenFlags};
use serde_json::{Map, Value};
use std::fs::{File, OpenOptions};
use std::os::unix::io::AsRawFd;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::oneshot;
use tracing::warn;

use crate::store::StoreError;

/// Exclusive non-blocking flock on `<database_path>.catalogd.lock`.
pub struct CatalogFileLock {
    _file: File,
}

impl CatalogFileLock {
    pub fn acquire(database_path: &Path) -> Result<Self, String> {
        let mut lock_os = database_path.as_os_str().to_os_string();
        lock_os.push(".catalogd.lock");
        let lock_path = PathBuf::from(lock_os);
        if let Some(parent) = lock_path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("failed to create lock parent dir: {e}"))?;
        }
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)
            .map_err(|e| format!("failed to open lock file {}: {e}", lock_path.display()))?;
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc != 0 {
            let err = std::io::Error::last_os_error();
            return Err(format!(
                "catalog lock {} is already held by another process: {err}",
                lock_path.display()
            ));
        }
        Ok(Self { _file: file })
    }
}

/// Owned exclusively by the single `catalogd-sqlite` writer thread.
pub struct CatalogWriteStore {
    pub(crate) conn: Connection,
    pub embedding_projector_id: String,
    pub search_claim_turn: u64,
    pub search_walk_floor: Option<String>,
    pub search_walk_started: Option<Instant>,
}

impl CatalogWriteStore {
    pub fn open(
        database_path: &Path,
        embedding_projector_id: Option<String>,
    ) -> Result<Self, StoreError> {
        let conn = Connection::open_with_flags(
            database_path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(|e| StoreError::Sqlite(e.to_string()))?;
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA wal_autocheckpoint = 0;
             PRAGMA busy_timeout = 5000;
             PRAGMA foreign_keys = ON;
             PRAGMA temp_store = MEMORY;",
        )
        .map_err(|e| StoreError::Sqlite(e.to_string()))?;
        Ok(Self {
            conn,
            embedding_projector_id: embedding_projector_id
                .unwrap_or_else(|| EMBEDDING_PROJECTOR_ID.to_string()),
            search_claim_turn: 0,
            search_walk_floor: None,
            search_walk_started: None,
        })
    }

    /// Execute `f` inside an explicit `BEGIN IMMEDIATE` transaction.
    /// Guarantees the connection returns to autocommit mode even on `COMMIT` failure.
    pub fn with_write_tx<T, F>(&self, f: F) -> Result<T, StoreError>
    where
        F: FnOnce(&Connection) -> Result<T, StoreError>,
    {
        if !self.conn.is_autocommit() {
            warn!("catalogd writer connection entered with_write_tx with an open transaction; rolling back");
            if let Err(rb_err) = self.conn.execute_batch("ROLLBACK") {
                tracing::error!("defensive ROLLBACK failed before BEGIN IMMEDIATE: {rb_err}");
                return Err(StoreError::Sqlite(rb_err.to_string()));
            }
        }
        self.conn
            .execute_batch("BEGIN IMMEDIATE")
            .map_err(StoreError::from)?;
        match f(&self.conn) {
            Ok(val) => {
                if let Err(commit_err) = self.conn.execute_batch("COMMIT") {
                    if !self.conn.is_autocommit() {
                        if let Err(rb_err) = self.conn.execute_batch("ROLLBACK") {
                            tracing::error!(
                                "ROLLBACK failed after COMMIT error ({commit_err}): {rb_err}"
                            );
                        }
                    }
                    return Err(StoreError::from(commit_err));
                }
                Ok(val)
            }
            Err(err) => {
                if !self.conn.is_autocommit() {
                    if let Err(rb_err) = self.conn.execute_batch("ROLLBACK") {
                        tracing::error!("ROLLBACK failed after tx error: {rb_err}");
                    }
                }
                Err(err)
            }
        }
    }

    /// Ensure the connection is back in autocommit mode (used after panic recovery).
    pub fn ensure_autocommit(&self) {
        if !self.conn.is_autocommit() {
            if let Err(rb_err) = self.conn.execute_batch("ROLLBACK") {
                tracing::error!("ROLLBACK failed during panic recovery: {rb_err}");
            }
        }
    }

    /// Release unused SQLite page-cache memory on the writer connection when idle.
    pub fn shrink_memory(&self) {
        let _ = self.conn.execute_batch("PRAGMA shrink_memory;");
    }

    pub fn current_commit_seq(conn: &Connection) -> Result<i64, StoreError> {
        conn.query_row(
            "SELECT commit_seq FROM catalog_meta WHERE singleton = 1",
            [],
            |row| row.get(0),
        )
        .map_err(|e| StoreError::Sqlite(e.to_string()))
    }

    pub fn advance_commit_seq(conn: &Connection, at: DateTime<Utc>) -> Result<i64, StoreError> {
        let ts = format_python_utc_iso(at);
        conn.query_row(
            "UPDATE catalog_meta SET commit_seq = commit_seq + 1, updated_at = ?1 WHERE singleton = 1 RETURNING commit_seq",
            [ts],
            |row| row.get(0),
        )
        .map_err(|e| StoreError::Sqlite(e.to_string()))
    }

    /// Periodic maintenance: prune old heartbeat stamps in bounded batches.
    /// Mirrors `MachinesMixin.prune_heartbeat_stamps`.
    pub fn prune_heartbeat_stamps(
        &mut self,
        now: DateTime<Utc>,
        batch_size: i64,
    ) -> Result<bool, StoreError> {
        let retention_ts =
            longhouse_catalog_core::time::format_sqlite_naive_utc(now - chrono::Duration::days(7));
        let raw_cutoff = now - chrono::Duration::hours(1);
        let raw_floor = raw_cutoff - chrono::Duration::minutes(20);
        let res_cutoff = now - chrono::Duration::hours(24);
        let res_floor = res_cutoff - chrono::Duration::minutes(20);
        let raw_cutoff_ts = longhouse_catalog_core::time::format_sqlite_naive_utc(raw_cutoff);
        let raw_floor_ts = longhouse_catalog_core::time::format_sqlite_naive_utc(raw_floor);
        let res_cutoff_ts = longhouse_catalog_core::time::format_sqlite_naive_utc(res_cutoff);
        let res_floor_ts = longhouse_catalog_core::time::format_sqlite_naive_utc(res_floor);

        self.with_write_tx(|conn| {
            let deleted = conn
                .execute(
                    "DELETE FROM live_heartbeat_stamps WHERE id IN ( \
                        SELECT id FROM live_heartbeat_stamps WHERE received_at < ?1 LIMIT ?2 \
                     )",
                    rusqlite::params![retention_ts, batch_size],
                )
                .map_err(StoreError::from)? as i64;
            let raw_cleared = conn
                .execute(
                    "UPDATE live_heartbeat_stamps SET raw_json = NULL WHERE id IN ( \
                        SELECT id FROM live_heartbeat_stamps \
                        WHERE received_at >= ?1 AND received_at < ?2 AND raw_json IS NOT NULL \
                        LIMIT ?3 \
                     )",
                    rusqlite::params![raw_floor_ts, raw_cutoff_ts, batch_size],
                )
                .map_err(StoreError::from)? as i64;
            let res_cleared = conn
                .execute(
                    "UPDATE live_heartbeat_stamps SET catalog_result_json = NULL WHERE id IN ( \
                        SELECT id FROM live_heartbeat_stamps \
                        WHERE received_at >= ?1 AND received_at < ?2 AND catalog_result_json IS NOT NULL \
                        LIMIT ?3 \
                     )",
                    rusqlite::params![res_floor_ts, res_cutoff_ts, batch_size],
                )
                .map_err(StoreError::from)? as i64;
            Ok(deleted >= batch_size || raw_cleared >= batch_size || res_cleared >= batch_size)
        })
    }

    /// Periodic maintenance: expire stale machine-control operations.
    /// Mirrors `LaunchMixin.reap_stale_control_operations`.
    pub fn reap_stale_control_operations(
        &mut self,
        now: DateTime<Utc>,
    ) -> Result<usize, StoreError> {
        let now_ts = longhouse_catalog_core::time::format_sqlite_naive_utc(now);
        let err_json = r#"{"code":"machine_control_operation_timeout","message":"Machine Agent did not report back before the operation lease expired"}"#;
        self.with_write_tx(|conn| {
            let updated = conn
                .execute(
                    "UPDATE live_machine_control_operations \
                     SET status = 'timed_out', error_json = ?1, \
                         finished_at = COALESCE(expires_at, ?2), updated_at = ?2, expires_at = NULL \
                     WHERE status IN ('queued', 'running') \
                       AND expires_at IS NOT NULL AND expires_at <= ?2",
                    rusqlite::params![err_json, now_ts],
                )
                .map_err(StoreError::from)?;
            Ok(updated)
        })
    }
}

#[derive(Debug)]
pub enum WriterExecError {
    Busy { retry_after_ms: u64 },
    Expired,
    Shutdown,
    Store(StoreError),
}

type BoxedWriterTask = Box<dyn FnOnce(&mut CatalogWriteStore) + Send + 'static>;

type RuntimeWrite = Box<dyn FnOnce(&Connection) -> Result<Value, StoreError> + Send>;

struct RuntimeJob {
    write: RuntimeWrite,
    deadline: Option<u128>,
    reply: oneshot::Sender<Result<Value, WriterExecError>>,
}

enum WriterTask {
    Standalone(BoxedWriterTask),
    Runtime(RuntimeJob),
}

// Never wait to fill a group. Bound how long a burst can delay a new interactive request.
const MAX_RUNTIME_GROUP: usize = 4;

fn run_runtime_group(
    store: &CatalogWriteStore,
    jobs: Vec<RuntimeJob>,
    stats: &Mutex<WriterAdmissionState>,
) {
    let mut results = Vec::with_capacity(jobs.len());
    let mut replies = Vec::with_capacity(jobs.len());
    let writes: Vec<_> = jobs
        .into_iter()
        .map(|job| {
            replies.push(job.reply);
            (job.deadline, job.write)
        })
        .collect();
    let grouped = writes.len() > 1;
    let committed = store.with_write_tx(|conn| {
        for (deadline, write) in writes {
            if deadline.is_some_and(|dl| u128::from(monotonic_ns_now()) > dl) {
                stats
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .record_expired_before_execution();
                results.push(Err(WriterExecError::Expired));
                continue;
            }
            // Isolate validation or constraint failures. A lost outer transaction
            // (e.g. SQLITE_FULL) makes RELEASE fail and invalidates all replies.
            if grouped {
                conn.execute_batch("SAVEPOINT runtime_request")?;
            }
            let result = catch_unwind(AssertUnwindSafe(|| write(conn)))
                .unwrap_or_else(|_| Err(StoreError::Sqlite("runtime writer panicked".into())));
            if grouped {
                if result.is_err() {
                    conn.execute_batch("ROLLBACK TO runtime_request")?;
                }
                conn.execute_batch("RELEASE runtime_request")?;
            } else if let Err(err) = result {
                return Err(err);
            }
            results.push(result.map_err(WriterExecError::Store));
        }
        Ok(())
    });
    match committed {
        Ok(()) => {
            for (reply, result) in replies.into_iter().zip(results) {
                let _ = reply.send(result);
            }
        }
        Err(err) => {
            for reply in replies {
                let _ = reply.send(Err(WriterExecError::Store(err.clone())));
            }
        }
    }
}

struct QueuedJob {
    label: &'static str,
    lane: WriterLane,
    enqueued_at: Instant,
    task: WriterTask,
}

struct QueueInner {
    lanes: LaneQueue<QueuedJob>,
    closed: bool,
}

pub struct WriterExecutor {
    queue: Arc<(Mutex<QueueInner>, Condvar)>,
    stats: Arc<Mutex<WriterAdmissionState>>,
    origin: Instant,
    max_depth: usize,
    derived_max_depth: usize,
    _thread: Mutex<Option<JoinHandle<()>>>,
}

impl WriterExecutor {
    pub fn spawn(
        store: CatalogWriteStore,
        max_depth: Option<usize>,
        derived_max_depth: Option<usize>,
        writer_slow_ms: f64,
    ) -> Self {
        let origin = Instant::now();
        let now_unix = unix_now_s();
        let max_d = max_depth.unwrap_or(CATALOG_WRITER_MAX_DEPTH_DEFAULT).max(1);
        let derived_d = derived_max_depth
            .unwrap_or(CATALOG_WRITER_DERIVED_MAX_DEPTH_DEFAULT)
            .max(1);

        let queue = Arc::new((
            Mutex::new(QueueInner {
                lanes: LaneQueue::new(),
                closed: false,
            }),
            Condvar::new(),
        ));
        let stats = Arc::new(Mutex::new(WriterAdmissionState::new(now_unix)));

        let q_clone = Arc::clone(&queue);
        let s_clone = Arc::clone(&stats);

        let handle = thread::Builder::new()
            .name("catalogd-sqlite".to_string())
            .spawn(move || {
                let mut store = store;
                loop {
                    let job = {
                        let (lock, cvar) = &*q_clone;
                        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                        loop {
                            if let Some(item) = guard.lanes.pop_next() {
                                break Some(item);
                            }
                            if guard.closed {
                                break None;
                            }
                            guard = cvar.wait(guard).unwrap_or_else(|e| e.into_inner());
                        }
                    };
                    let Some(job) = job else {
                        break;
                    };

                    let started = Instant::now();
                    let queue_wait_ms = started.duration_since(job.enqueued_at).as_secs_f64() * 1000.0;
                    let mono_ms = started.duration_since(origin).as_secs_f64() * 1000.0;
                    {
                        let mut st = s_clone.lock().unwrap_or_else(|e| e.into_inner());
                        st.mark_active(job.label, mono_ms);
                    }
                    let chars_before = thread_write_chars();

                    let mut waits = [queue_wait_ms; MAX_RUNTIME_GROUP];
                    let mut count = 1;
                    let panic_res = catch_unwind(AssertUnwindSafe(|| {
                        match job.task {
                            WriterTask::Standalone(task) => task(&mut store),
                            WriterTask::Runtime(first) => {
                                let mut jobs = vec![first];
                                {
                                    let mut guard = q_clone.0.lock().unwrap_or_else(|e| e.into_inner());
                                    while jobs.len() < MAX_RUNTIME_GROUP {
                                        let Some(next) = guard.lanes.pop_primary_if(|j| matches!(j.task, WriterTask::Runtime(_))) else { break };
                                        waits[jobs.len()] = next.enqueued_at.elapsed().as_secs_f64() * 1000.0;
                                        let WriterTask::Runtime(next) = next.task else { unreachable!() };
                                        jobs.push(next);
                                    }
                                }
                                count = jobs.len();
                                run_runtime_group(&store, jobs, &s_clone);
                            }
                        }
                    }));
                    if panic_res.is_err() {
                        tracing::error!(
                            op = job.label,
                            "catalogd writer task panicked; recovering writer thread and rolling back"
                        );
                        store.ensure_autocommit();
                    }

                    let exec_ms = started.elapsed().as_secs_f64() * 1000.0;
                    let chars_after = thread_write_chars();
                    let depth_after = {
                        let mut st = s_clone.lock().unwrap_or_else(|e| e.into_inner());
                        for &wait in &waits[..count] {
                            st.record(job.label, wait, exec_ms, unix_now_s());
                            st.record_dequeue(job.lane);
                        }
                        if let (Some(before), Some(after)) = (chars_before, chars_after) {
                            if after >= before {
                                st.record_write_chars(job.label, after - before);
                            }
                        }
                        st.depth()
                    };
                    if exec_ms >= writer_slow_ms {
                        warn!(
                            op = job.label,
                            exec_ms = exec_ms.round() as u64,
                            queue_wait_ms = queue_wait_ms.round() as u64,
                            depth = depth_after,
                            "catalogd writer held"
                        );
                    }
                }
            })
            .expect("failed to spawn catalogd-sqlite writer thread");

        Self {
            queue,
            stats,
            origin,
            max_depth: max_d,
            derived_max_depth: derived_d,
            _thread: Mutex::new(Some(handle)),
        }
    }

    pub async fn submit<T, F>(
        &self,
        label: &'static str,
        lane: WriterLane,
        deadline_mono_ns: Option<u128>,
        f: F,
    ) -> Result<T, WriterExecError>
    where
        T: Send + 'static,
        F: FnOnce(&mut CatalogWriteStore) -> Result<T, StoreError> + Send + 'static,
    {
        let (tx, rx) = oneshot::channel();
        let stats_for_exp = Arc::clone(&self.stats);
        let task: BoxedWriterTask = Box::new(move |store: &mut CatalogWriteStore| {
            if let Some(dl) = deadline_mono_ns {
                if u128::from(monotonic_ns_now()) > dl {
                    let mut st = stats_for_exp.lock().unwrap_or_else(|e| e.into_inner());
                    st.record_expired_before_execution();
                    let _ = tx.send(Err(WriterExecError::Expired));
                    return;
                }
            }
            let res = match catch_unwind(AssertUnwindSafe(|| f(store))) {
                Ok(inner) => inner.map_err(WriterExecError::Store),
                Err(_) => {
                    store.ensure_autocommit();
                    Err(WriterExecError::Store(StoreError::Sqlite(
                        "writer task panicked".to_string(),
                    )))
                }
            };
            let _ = tx.send(res);
        });

        self.enqueue(label, lane, WriterTask::Standalone(task))?;
        rx.await.unwrap_or(Err(WriterExecError::Shutdown))
    }

    pub async fn submit_runtime(
        &self,
        deadline: Option<u128>,
        write: impl FnOnce(&Connection) -> Result<Value, StoreError> + Send + 'static,
    ) -> Result<Value, WriterExecError> {
        let (reply, rx) = oneshot::channel();
        self.enqueue(
            "session.runtime.apply.v2",
            WriterLane::Primary,
            WriterTask::Runtime(RuntimeJob {
                write: Box::new(write),
                deadline,
                reply,
            }),
        )?;
        rx.await.unwrap_or(Err(WriterExecError::Shutdown))
    }

    fn enqueue(
        &self,
        label: &'static str,
        lane: WriterLane,
        task: WriterTask,
    ) -> Result<(), WriterExecError> {
        {
            let mut st = self.stats.lock().unwrap_or_else(|e| e.into_inner());
            if st.admit(self.max_depth, lane, self.derived_max_depth) == AdmissionVerdict::Busy {
                return Err(WriterExecError::Busy {
                    retry_after_ms: st.suggested_retry_after_ms(),
                });
            }
        }

        let job = QueuedJob {
            label,
            lane,
            enqueued_at: Instant::now(),
            task,
        };

        {
            let (lock, cvar) = &*self.queue;
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            if guard.closed {
                let mut st = self.stats.lock().unwrap_or_else(|e| e.into_inner());
                st.record_dequeue(lane);
                return Err(WriterExecError::Shutdown);
            }
            guard.lanes.push(lane, job);
            cvar.notify_one();
        }

        Ok(())
    }

    pub fn ping_writer_admission(&self) -> Value {
        let mono_ms = self.origin.elapsed().as_secs_f64() * 1000.0;
        let st = self.stats.lock().unwrap_or_else(|e| e.into_inner());
        st.ping_writer_admission_json(self.max_depth, mono_ms, unix_now_s())
    }

    pub fn writer_stats_snapshot(&self) -> (Map<String, Value>, Value) {
        let mono_ms = self.origin.elapsed().as_secs_f64() * 1000.0;
        let st = self.stats.lock().unwrap_or_else(|e| e.into_inner());
        let mut snap = st.snapshot_json(mono_ms, unix_now_s());
        snap.insert("max_depth".into(), serde_json::json!(self.max_depth));
        let hist = st.histograms_json();
        (snap, hist)
    }

    pub fn shutdown(&self) {
        {
            let (lock, cvar) = &*self.queue;
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            guard.closed = true;
            cvar.notify_all();
        }
        if let Some(handle) = self._thread.lock().ok().and_then(|mut g| g.take()) {
            let _ = handle.join();
        }
    }
}

impl Drop for WriterExecutor {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn unix_now_s() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn thread_write_chars() -> Option<u64> {
    let text = std::fs::read_to_string("/proc/thread-self/io").ok()?;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("wchar:") {
            return rest.trim().parse::<u64>().ok();
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_store(name: &str) -> (PathBuf, CatalogWriteStore) {
        let dir = std::env::temp_dir().join(format!(
            "longhouse-writer-test-{}-{}",
            name,
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("test.db");
        {
            let conn = Connection::open(&db).unwrap();
            conn.execute_batch("CREATE TABLE kv (k TEXT PRIMARY KEY, v INTEGER NOT NULL);")
                .unwrap();
        }
        let store = CatalogWriteStore::open(&db, None).unwrap();
        (dir, store)
    }

    fn request(
        sql: &'static str,
    ) -> (
        RuntimeJob,
        oneshot::Receiver<Result<Value, WriterExecError>>,
    ) {
        let (reply, rx) = oneshot::channel();
        let job = RuntimeJob {
            write: Box::new(move |conn| {
                conn.execute_batch(sql)?;
                Ok(Value::Null)
            }),
            deadline: None,
            reply,
        };
        (job, rx)
    }

    #[test]
    fn runtime_group_isolates_errors_and_reopens_with_only_committed_rows() {
        let (dir, store) = temp_store("group");
        let stats = Mutex::new(WriterAdmissionState::new(unix_now_s()));
        let (a, first) = request("INSERT INTO kv VALUES ('a',1)");
        let (b, failed) = request("INSERT INTO kv VALUES ('b',2); INSERT INTO kv VALUES ('a',3)");
        let (mut c, expired) = request("INSERT INTO kv VALUES ('c',4)");
        c.deadline = Some(0);
        let (d, last) = request("UPDATE kv SET v=v+1 WHERE k='a'");
        run_runtime_group(&store, vec![a, b, c, d], &stats);
        first.blocking_recv().unwrap().unwrap();
        assert!(matches!(
            failed.blocking_recv().unwrap(),
            Err(WriterExecError::Store(_))
        ));
        assert!(matches!(
            expired.blocking_recv().unwrap(),
            Err(WriterExecError::Expired)
        ));
        last.blocking_recv().unwrap().unwrap();
        drop(store);
        let reopened = Connection::open(dir.join("test.db")).unwrap();
        let total: i64 = reopened
            .query_row("SELECT SUM(v) FROM kv", [], |r| r.get(0))
            .unwrap();
        assert_eq!(total, 2);
        drop(reopened);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn failed_outer_commit_never_acknowledges_a_sibling() {
        let (dir, store) = temp_store("commit");
        store
            .conn
            .execute_batch(
                "CREATE TABLE child (k TEXT REFERENCES kv(k) DEFERRABLE INITIALLY DEFERRED)",
            )
            .unwrap();
        let stats = Mutex::new(WriterAdmissionState::new(unix_now_s()));
        let (a, first) = request("INSERT INTO kv VALUES ('a',1)");
        let (b, second) = request("INSERT INTO child VALUES ('missing')");
        run_runtime_group(&store, vec![a, b], &stats);
        for reply in [first, second] {
            assert!(matches!(
                reply.blocking_recv().unwrap(),
                Err(WriterExecError::Store(_))
            ));
        }
        assert!(store.conn.is_autocommit());
        assert_eq!(
            store
                .conn
                .query_row("SELECT COUNT(*) FROM kv", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            0
        );
        drop(store);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn queued_runtime_burst_writes_fewer_wal_frames() {
        let measure = |size| {
            let (dir, store) = temp_store("wal");
            store
                .conn
                .execute_batch("INSERT INTO kv VALUES ('seq',0); PRAGMA wal_checkpoint(TRUNCATE)")
                .unwrap();
            let exec = WriterExecutor::spawn(store, Some(16), None, 250.0);
            for _ in 0..64 / size {
                // Hold the worker until the entire burst is queued.
                let (release, gate) = std::sync::mpsc::channel();
                exec.enqueue(
                    "barrier",
                    WriterLane::Primary,
                    WriterTask::Standalone(Box::new(move |_| {
                        gate.recv().unwrap();
                    })),
                )
                .unwrap();
                let mut replies = Vec::new();
                for _ in 0..size {
                    let (job, rx) = request("UPDATE kv SET v=v+1");
                    exec.enqueue(
                        "session.runtime.apply.v2",
                        WriterLane::Primary,
                        WriterTask::Runtime(job),
                    )
                    .unwrap();
                    replies.push(rx);
                }
                release.send(()).unwrap();
                for reply in replies {
                    reply.blocking_recv().unwrap().unwrap();
                }
            }
            let reader = Connection::open(dir.join("test.db")).unwrap();
            assert_eq!(
                reader
                    .query_row("SELECT v FROM kv", [], |r| r.get::<_, i64>(0))
                    .unwrap(),
                64
            );
            let bytes = std::fs::metadata(dir.join("test.db-wal")).unwrap().len();
            exec.shutdown();
            assert_eq!(exec.stats.lock().unwrap().depth(), 0);
            drop(reader);
            std::fs::remove_dir_all(dir).unwrap();
            bytes
        };
        let single = measure(1);
        let grouped = measure(MAX_RUNTIME_GROUP);
        eprintln!("64 counter updates: single={single} grouped={grouped} WAL bytes");
        assert!(grouped * 3 < single);
    }

    #[tokio::test]
    async fn panic_recovery_keeps_writer_alive_and_rolls_back() {
        let (dir, store) = temp_store("panic");
        let exec = WriterExecutor::spawn(store, Some(16), Some(4), 250.0);

        let err: Result<(), _> = exec
            .submit("panicker", WriterLane::Primary, None, |st| {
                st.with_write_tx(|conn| {
                    conn.execute("INSERT INTO kv (k, v) VALUES ('bad', 1)", [])
                        .unwrap();
                    panic!("simulated bug inside tx");
                })
            })
            .await;
        assert!(matches!(
            err,
            Err(WriterExecError::Store(StoreError::Sqlite(_)))
        ));

        // Writer thread must still accept work and the panicked tx must have rolled back.
        let count: i64 = exec
            .submit("after_panic", WriterLane::Primary, None, |st| {
                st.with_write_tx(|conn| {
                    conn.execute("INSERT INTO kv (k, v) VALUES ('good', 2)", [])
                        .map_err(StoreError::from)?;
                    conn.query_row("SELECT COUNT(*) FROM kv", [], |r| r.get(0))
                        .map_err(StoreError::from)
                })
            })
            .await
            .unwrap();
        assert_eq!(count, 1);

        exec.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn failed_tx_and_shutdown_drain_leave_no_hung_callers() {
        let (dir, store) = temp_store("drain");
        let exec = WriterExecutor::spawn(store, Some(16), Some(4), 250.0);

        // Trigger a constraint failure inside with_write_tx, then verify next tx succeeds.
        exec.submit("seed", WriterLane::Primary, None, |st| {
            st.with_write_tx(|conn| {
                conn.execute("INSERT INTO kv (k, v) VALUES ('dup', 1)", [])
                    .map_err(StoreError::from)
            })
        })
        .await
        .unwrap();

        let dup_err = exec
            .submit("dup", WriterLane::Primary, None, |st| {
                st.with_write_tx(|conn| {
                    conn.execute("INSERT INTO kv (k, v) VALUES ('dup', 2)", [])
                        .map_err(StoreError::from)
                })
            })
            .await;
        assert!(dup_err.is_err());

        let ok_after = exec
            .submit("ok_after", WriterLane::Primary, None, |st| {
                st.with_write_tx(|conn| {
                    conn.execute("INSERT INTO kv (k, v) VALUES ('ok', 3)", [])
                        .map_err(StoreError::from)
                })
            })
            .await;
        assert!(ok_after.is_ok());

        exec.shutdown();
        let after_shutdown = exec
            .submit("post_shutdown", WriterLane::Primary, None, |_| Ok(()))
            .await;
        assert!(matches!(after_shutdown, Err(WriterExecError::Shutdown)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn writer_disables_wal_autocheckpoint_and_reclaim_truncates_wal() {
        let dir = std::env::temp_dir().join(format!("lh_wal_reclaim_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("live.db");
        drop(Connection::open(&db_path).unwrap());

        let store = CatalogWriteStore::open(&db_path, None).unwrap();
        let auto_ckpt: i64 = store
            .conn
            .query_row("PRAGMA wal_autocheckpoint;", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            auto_ckpt, 0,
            "wal_autocheckpoint must be disabled on writer"
        );

        store
            .conn
            .execute_batch("CREATE TABLE t (x TEXT); INSERT INTO t VALUES ('hello-wal');")
            .unwrap();
        let maint_conn = Connection::open(&db_path).unwrap();
        let (before, after) = checkpoint_and_reclaim_wal(&maint_conn, &db_path, 1);
        assert!(before > 0, "expected non-empty WAL before truncate");
        assert_eq!(after, 0, "expected WAL truncated to 0 bytes after reclaim");

        drop(maint_conn);
        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// Default WAL size threshold above which maintenance runs `PRAGMA wal_checkpoint(TRUNCATE)`
/// (256 MiB). The passive checkpoint alone could not reset the WAL while the
/// writer stayed busy, and a first import grew it to 1.9 GB against a 120 MB
/// catalog; a disk scan landing on that peak read it as stored history. The
/// TRUNCATE runs on the writer's own turn with a short reader wait.
pub const DEFAULT_WAL_RECLAIM_BYTES: u64 = 256 * 1024 * 1024;

pub fn wal_reclaim_bytes_from_env() -> u64 {
    std::env::var("CATALOGD_WAL_RECLAIM_BYTES")
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .filter(|&n| n > 0)
        .unwrap_or(DEFAULT_WAL_RECLAIM_BYTES)
}

fn wal_sidecar_path(db_path: &Path) -> PathBuf {
    let mut os = db_path.as_os_str().to_os_string();
    os.push("-wal");
    PathBuf::from(os)
}

/// Run a passive WAL checkpoint, and if the `-wal` file still meets or exceeds
/// `reclaim_bytes`, run `PRAGMA wal_checkpoint(TRUNCATE)` to shrink it on disk.
pub fn checkpoint_and_reclaim_wal(
    conn: &Connection,
    db_path: &Path,
    reclaim_bytes: u64,
) -> (u64, u64) {
    let _ = conn.execute_batch("PRAGMA wal_checkpoint(PASSIVE);");
    let wal_path = wal_sidecar_path(db_path);
    let before = std::fs::metadata(&wal_path).map(|m| m.len()).unwrap_or(0);
    if before < reclaim_bytes {
        return (before, before);
    }
    let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
    let after = std::fs::metadata(&wal_path).map(|m| m.len()).unwrap_or(0);
    tracing::info!(
        wal_before_bytes = before,
        wal_after_bytes = after,
        reclaim_threshold_bytes = reclaim_bytes,
        "catalogd WAL TRUNCATE reclaim completed"
    );
    (before, after)
}

/// Spawn the shared periodic WAL checkpoint/reclaim + catalog maintenance loop.
/// Reuses a single dedicated SQLite connection for WAL checkpoints instead of
/// opening a new connection every 5 seconds.
pub fn spawn_catalog_maintenance_loop(
    ctx: Arc<crate::dispatch_writer::WriterContext>,
    db_path: PathBuf,
    interval_s: f64,
) -> tokio::task::JoinHandle<()> {
    let wal_trim_s = interval_s.min(5.0);
    let reclaim_bytes = wal_reclaim_bytes_from_env();
    let wal_conn: Arc<std::sync::Mutex<Option<Connection>>> = Arc::new(std::sync::Mutex::new(None));
    tokio::spawn(async move {
        let mut wal_tick = tokio::time::interval(Duration::from_secs_f64(wal_trim_s));
        wal_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        wal_tick.tick().await;
        let mut full_tick = tokio::time::interval(Duration::from_secs_f64(interval_s));
        full_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        full_tick.tick().await;
        loop {
            tokio::select! {
                _ = wal_tick.tick() => {
                    let db_p = db_path.clone();
                    let conn_slot = Arc::clone(&wal_conn);
                    let _ = tokio::task::spawn_blocking(move || {
                        let Ok(mut guard) = conn_slot.lock() else {
                            return;
                        };
                        if guard.is_none() {
                            if let Ok(c) = Connection::open(&db_p) {
                                let _ = c.busy_timeout(Duration::from_millis(250));
                                *guard = Some(c);
                            }
                        }
                        if let Some(ref c) = *guard {
                            checkpoint_and_reclaim_wal(c, &db_p, reclaim_bytes);
                        }
                    }).await;
                }
                _ = full_tick.tick() => {
                    let now = chrono::Utc::now();
                    let _ = ctx
                        .writer
                        .submit(
                            "maintenance.expire_interactions",
                            WriterLane::Derived,
                            None,
                            move |store| store.expire_due_interactions(now, None, false),
                        )
                        .await;
                    let _ = ctx
                        .writer
                        .submit(
                            "maintenance.reap_control_ops",
                            WriterLane::Derived,
                            None,
                            move |store| store.reap_stale_control_operations(now),
                        )
                        .await;
                    for _ in 0..10 {
                        let res = ctx
                            .writer
                            .submit(
                                "maintenance.prune_heartbeats",
                                WriterLane::Derived,
                                None,
                                move |store| store.prune_heartbeat_stamps(now, 500),
                            )
                            .await;
                        match res {
                            Ok(true) => tokio::task::yield_now().await,
                            _ => break,
                        }
                    }
                }
            }
        }
    })
}
