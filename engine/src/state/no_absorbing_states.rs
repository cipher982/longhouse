//! One place that asserts durable work can always be reached again.
//!
//! Longhouse spent a day recovering from a class of bug rather than a bug: a
//! durable row entered a state that no code path would ever select again, so
//! the work was retained, displayed, and never retried. Three independent
//! instances shipped —
//!
//! - `pending_source_envelope.blocked_at` was set on conflict and
//!   `retry_paths` filtered `blocked_at IS NULL`, so quarantine was terminal by
//!   scheduling as well as by policy;
//! - the since-removed v1 spool's `dead` rows had no transition back to
//!   `pending`, and every query that selected work asked for `pending`;
//! - a Codex bridge with no recorded owner was owned forever by rule.
//!
//! Each was found by reading code and asking "what selects this again?". That
//! audit does not scale and does not repeat. This module turns the question
//! into a test.
//!
//! # The invariant
//!
//! **For every durable table that holds outstanding work, a row in any state
//! the production code can write must still be reachable — either by the
//! ordinary scheduler, or by a named recovery path that returns it there.**
//!
//! Adding a new terminal-looking state without a way back now fails a test
//! rather than waiting to be discovered on someone's machine. The cases below
//! are enumerated by hand on purpose: the point is that adding a state forces
//! an edit here, where the question "what brings this back?" is unavoidable.

#[cfg(test)]
mod tests {
    use crate::state::db::open_db;
    use crate::state::pending_source_envelope;
    use rusqlite::params;
    use uuid::Uuid;

    fn temp_db() -> (tempfile::TempDir, rusqlite::Connection) {
        let dir = tempfile::tempdir().unwrap();
        let conn = open_db(Some(&dir.path().join("state.db"))).unwrap();
        (dir, conn)
    }

    #[test]
    fn a_blocked_source_envelope_is_still_scheduled() {
        // The bug: `retry_paths` filtered `blocked_at IS NULL`, so a quarantined
        // source was skipped by restart recovery as well as by the live path.
        // Nothing in the process ever looked at the row again, which meant no
        // repair could run even once one existed.
        let (_dir, mut conn) = temp_db();
        let epoch = Uuid::new_v4();
        conn.execute(
            "INSERT INTO source_epoch_registry (
                 source_epoch, provider, opaque_source_id, file_incarnation,
                 start_reason, max_observed_len, created_at, updated_at
             ) VALUES (?1, 'claude', 'src', 'fixture', 'initial', 1, ?2, ?2)",
            params![epoch.to_string(), "2026-07-15T00:00:00Z"],
        )
        .unwrap();
        let candidate = pending_source_envelope::PendingSourceEnvelope::new(
            epoch,
            "/tmp/blocked.jsonl".to_string(),
            0,
            1,
            "a".repeat(64),
            vec![1],
            vec![2],
            1,
            1,
            true,
            false,
        );
        pending_source_envelope::persist_or_load(&mut conn, &candidate).unwrap();
        pending_source_envelope::quarantine(&conn, epoch, "fixture", "blocked").unwrap();

        // The invariant is *reachable*, not *immediately due*. Quarantine now
        // postpones by setting a future `wake_at`, so asserting the row appears
        // right away tested a stricter property than the invariant — and one
        // that backoff correctly violates. Advancing the clock is the honest
        // form: the row must come back on its own, without anything else
        // intervening.
        assert!(
            !pending_source_envelope::retry_paths(&conn)
                .unwrap()
                .iter()
                .any(|p| p.source_path == "/tmp/blocked.jsonl"),
            "a freshly blocked source is postponed rather than spun on"
        );
        conn.execute(
            "UPDATE pending_source_envelope SET wake_at = '1970-01-01T00:00:00+00:00'",
            [],
        )
        .unwrap();
        let paths = pending_source_envelope::retry_paths(&conn).unwrap();
        assert!(
            paths.iter().any(|p| p.source_path == "/tmp/blocked.jsonl"),
            "once due, a quarantined source must be scheduled like any other row; it is \
             re-examined against host truth when it runs, and stays blocked only if there \
             is genuinely nothing to do"
        );
    }

    #[test]
    fn no_launcher_opens_the_archive_database() {
        // A launcher that opens the shipper database puts a cold process with a
        // fresh busy timeout in front of one WAL writer. On 2026-09-17 that made
        // a required identity bind lose the lock and left sessions degraded for
        // good. Launch authority is a local claim now; opening the database
        // again from any of these files is how the incident comes back.
        for (name, source) in [
            (
                "omp_helm_launcher.rs",
                include_str!("../omp_helm_launcher.rs"),
            ),
            ("omp_print.rs", include_str!("../omp_print.rs")),
            ("codex_exec.rs", include_str!("../codex_exec.rs")),
            ("pi_print.rs", include_str!("../pi_print.rs")),
            (
                "pi_helm_launcher.rs",
                include_str!("../pi_helm_launcher.rs"),
            ),
            ("antigravity_acp.rs", include_str!("../antigravity_acp.rs")),
            ("cursor_acp.rs", include_str!("../cursor_acp.rs")),
            (
                "cursor_helm_launcher.rs",
                include_str!("../cursor_helm_launcher.rs"),
            ),
            ("cursor_print.rs", include_str!("../cursor_print.rs")),
        ] {
            // Only production code counts: a fixture may hold the database to
            // prove that a locked archive no longer blocks a launch.
            let production = source.split("#[cfg(test)]").next().unwrap_or_default();
            assert!(
                !production.contains("open_client_connection"),
                "{name} opens the archive database from a launcher path; launch authority is a \
                 claim (managed_source_claim), not a row"
            );
        }
    }

    /// A recovery function nothing calls is the bug, not the fix.
    ///
    /// The other tests here prove the recovery *functions* behave. None of them
    /// can observe whether the daemon still invokes them: delete the tick
    /// wiring and they all stay green. That is precisely the producer/consumer
    /// failure this module exists to catch — `--owner-pid` was defined, parsed
    /// and forwarded while no caller passed it, and the orphan-bridge reaper
    /// exists only in comments.
    ///
    /// Asserting on source text is crude, and it is the cheapest thing that
    /// actually fails when the call site disappears. A stronger version would
    /// drive the daemon loop directly; until that exists, this is the guard.
    #[test]
    fn every_recovery_producer_is_wired_into_the_daemon() {
        // A recovery path that nothing schedules is indistinguishable from one
        // that does not exist. The producer may live outside the daemon, so the
        // invariant is asserted in two parts: the producer exists where it is
        // claimed to, and the daemon names the entry point that schedules it.
        // Read every file of the daemon module, so a scheduler moved into a new
        // submodule is still seen.
        let daemon_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/daemon");
        let mut daemon_files: Vec<std::path::PathBuf> = std::fs::read_dir(&daemon_dir)
            .expect("read src/daemon")
            .map(|entry| entry.expect("daemon dir entry").path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "rs"))
            .collect();
        daemon_files.sort();
        assert!(
            !daemon_files.is_empty(),
            "no daemon sources found in {}",
            daemon_dir.display()
        );
        let daemon_source: String = daemon_files
            .iter()
            .map(|path| std::fs::read_to_string(path).expect("read daemon source"))
            .collect();
        let daemon = daemon_source.as_str();
        for (producer, producer_source, scheduled_entry, why) in [
            (
                "run_check_tick",
                daemon,
                "run_check_tick",
                "the machine would never learn it is running a stale binary",
            ),
            (
                "wake_blocked_for_new_engine",
                include_str!("pending_source_envelope.rs"),
                "wake_blocked_for_new_engine",
                "a fixed engine would wait out the old engine's backoff before re-judging blocked work",
            ),
        ] {
            assert!(
                producer_source.contains(producer),
                "{producer} is not found in the source this test claims holds it"
            );
            assert!(
                daemon.contains(scheduled_entry),
                "the daemon does not schedule {scheduled_entry}, so {why}. A recovery path that \
                 nothing schedules is indistinguishable from one that does not exist."
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn daily_maintenance_open_preserves_wal_locks_against_external_reader() {
        // Regression for the 2026-12-01 cube-ws outage: `restrict_db_files`
        // used `OpenOptions::create(true).append(true).open(path)` on an
        // already-open SQLite DB, which closed a fresh fd to the same inode and
        // dropped the process's POSIX fcntl SHARED lock on `longhouse-shipper.db`.
        // Any external `sqlite3` open+close then acquired EXCLUSIVE on close,
        // checkpointed and unlinked `-wal`/`-shm` out from under the running
        // daemon, wedging shipping with SQLITE_CORRUPT / SQLITE_IOERR.
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("longhouse-shipper.db");
        let daemon_conn = open_db(Some(&db_path)).unwrap();
        daemon_conn
            .execute(
                "INSERT INTO session_phase_state (
                    session_id, provider, phase, source, observed_at
                 ) VALUES ('s-1', 'claude', 'thinking', 'test', '2026-12-01T19:00:00Z')",
                [],
            )
            .unwrap();

        let wal_path = dir.path().join("longhouse-shipper.db-wal");
        let shm_path = dir.path().join("longhouse-shipper.db-shm");
        assert!(wal_path.exists(), "WAL file must exist after initial write");
        assert!(shm_path.exists(), "SHM file must exist after initial write");

        use std::os::unix::fs::MetadataExt;
        let shm_ino_before = std::fs::metadata(&shm_path).unwrap().ino();

        // Simulate daily maintenance opening a second connection in the same process.
        {
            let maint = crate::state::db::open_client_connection(
                &db_path,
                std::time::Duration::from_secs(1),
            )
            .unwrap();
            let count: i64 = maint
                .query_row("SELECT count(*) FROM session_phase_state", [], |r| r.get(0))
                .unwrap();
            assert_eq!(count, 1);
        }

        // Simulate an external process (`sqlite3` CLI / python sqlite3) opening,
        // reading, and closing the DB cleanly. While `daemon_conn` is alive,
        // the external process must NOT unlink `-wal` / `-shm`.
        let status = std::process::Command::new("python3")
            .arg("-c")
            .arg(
                "import sqlite3, sys; c = sqlite3.connect(sys.argv[1]); \
                 assert c.execute('SELECT count(*) FROM session_phase_state').fetchone()[0] == 1; \
                 c.close()",
            )
            .arg(&db_path)
            .status()
            .expect("spawn python3 sqlite3 external reader");
        assert!(status.success(), "external sqlite3 reader failed: {status}");

        assert!(
            wal_path.exists(),
            "external reader unlinked -wal while daemon still held the DB"
        );
        assert!(
            shm_path.exists(),
            "external reader unlinked -shm while daemon still held the DB"
        );
        assert_eq!(
            std::fs::metadata(&shm_path).unwrap().ino(),
            shm_ino_before,
            "-shm inode changed under live daemon connection"
        );

        // Subsequent writes and reads on the original daemon connection must succeed.
        daemon_conn
            .execute(
                "INSERT INTO session_phase_state (
                    session_id, provider, phase, source, observed_at
                 ) VALUES ('s-2', 'claude', 'idle', 'test', '2026-12-01T19:01:00Z')",
                [],
            )
            .unwrap();
        let count: i64 = daemon_conn
            .query_row("SELECT count(*) FROM session_phase_state", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 2);
    }
}
