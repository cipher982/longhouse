//! Keep the machine awake while a managed agent is working.
//!
//! On 2026-12-09 a Claude turn on a MacBook on battery was cut off when the
//! Mac idle-slept mid-response: Claude Code's own `caffeinate` lapsed for five
//! seconds between replacements and the system slept at once. The engine owns
//! one assertion for every provider instead of trusting each CLI to hold its
//! own: while any live managed session's newest phase is `running` or
//! `thinking`, it keeps `caffeinate -i -w <engine pid>` running. `-i` blocks
//! idle sleep on battery and on AC; closing the lid still sleeps the Mac.
//! `-w` makes caffeinate exit with the engine, so a crash cannot leave the
//! machine pinned awake.
//!
//! Console sessions have no Helm process to scan for, so they come from the turn
//! claims (2026-12-28: a two-hour Console turn on a laptop had no hold at all,
//! and OMP's own happened to cover it). A Console session parked on background
//! work counts too: its commands die with a sleeping machine just the same.
//!
//! A turn's phases flicker between tools and replies, so the hold is released
//! only after `RELEASE_AFTER` without a working session. A phase row that never
//! got its closing hook counts for at most `MAX_PHASE_AGE`.

use std::collections::HashSet;
use std::time::Duration;

use tokio::time::Instant;

pub(super) const RELEASE_AFTER: Duration = Duration::from_secs(60);
pub(super) const MAX_PHASE_AGE: chrono::Duration = chrono::Duration::hours(2);
const WORKING_PHASES: &[&str] = &["running", "thinking"];

/// Sessions on this machine with a live process whose newest phase says a turn
/// is in progress, or that wait on background work.
pub(super) fn working_sessions(
    conn: &rusqlite::Connection,
    live_session_ids: &HashSet<String>,
    waiting_on_background: &HashSet<String>,
    now: chrono::DateTime<chrono::Utc>,
) -> rusqlite::Result<Vec<String>> {
    if live_session_ids.is_empty() {
        return Ok(Vec::new());
    }
    let mut stmt =
        conn.prepare_cached("SELECT session_id, phase, observed_at FROM session_phase_state")?;
    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (session_id, phase, observed_at) = row?;
        if !live_session_ids.contains(&session_id)
            || !(WORKING_PHASES.contains(&phase.as_str())
                || waiting_on_background.contains(&session_id))
        {
            continue;
        }
        let Ok(observed) = chrono::DateTime::parse_from_rfc3339(&observed_at) else {
            continue;
        };
        if now - observed.with_timezone(&chrono::Utc) > MAX_PHASE_AGE {
            continue;
        }
        out.push(session_id);
    }
    out.sort();
    Ok(out)
}

/// What the hold should do after one observation.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Decision {
    Hold,
    Release,
    Keep,
}

/// Holds or releases the sleep assertion from a stream of observations.
pub(super) struct KeepAwake {
    child: Option<tokio::process::Child>,
    last_working_at: Option<Instant>,
    held_for: Vec<String>,
}

impl KeepAwake {
    pub(super) fn new() -> Self {
        Self {
            child: None,
            last_working_at: None,
            held_for: Vec::new(),
        }
    }

    /// The hold decision; `held` is passed in so the timing is testable
    /// without a process.
    fn decide(&mut self, held: bool, working: &[String], now: Instant) -> Decision {
        if !working.is_empty() {
            self.last_working_at = Some(now);
            return if held { Decision::Keep } else { Decision::Hold };
        }
        let quiet_long_enough = self
            .last_working_at
            .is_none_or(|at| now.saturating_duration_since(at) >= RELEASE_AFTER);
        if held && quiet_long_enough {
            Decision::Release
        } else {
            Decision::Keep
        }
    }

    pub(super) fn observe(&mut self, working: Vec<String>) {
        if !cfg!(target_os = "macos") {
            return;
        }
        // A caffeinate that died on its own (killed by hand) is re-taken on the
        // next working observation.
        if let Some(child) = self.child.as_mut() {
            if !matches!(child.try_wait(), Ok(None)) {
                tracing::warn!("Keep-awake caffeinate exited on its own");
                self.child = None;
            }
        }
        let held = self.child.is_some();
        match self.decide(held, &working, Instant::now()) {
            Decision::Hold => match spawn(std::process::id()) {
                Ok(child) => {
                    tracing::info!(sessions = ?working, "Keep-awake held while agents work");
                    self.child = Some(child);
                }
                Err(error) => tracing::warn!(%error, "Keep-awake could not start caffeinate"),
            },
            Decision::Release => {
                tracing::info!(sessions = ?self.held_for, "Keep-awake released; no agent is working");
                self.child = None; // kill_on_drop
            }
            Decision::Keep => {}
        }
        if !working.is_empty() {
            self.held_for = working;
        }
    }
}

impl super::DaemonState {
    /// One keep-awake observation, from the retained managed observations and
    /// the phase ledger. Runs on the local status tick.
    pub(super) fn observe_keep_awake(&mut self) {
        if !cfg!(target_os = "macos") {
            return;
        }
        // Every provider with a live process: the disk guard's list, plus
        // Antigravity, which the disk guard does not steer.
        let mut live: HashSet<String> = super::disk_guard_sessions(&self.last_managed_observations)
            .into_iter()
            .map(|root| root.session_id)
            .collect();
        live.extend(
            self.last_managed_observations
                .antigravity
                .iter()
                .filter(|o| o.provider_alive)
                .map(|o| o.session_id.clone()),
        );
        let mut waiting_on_background = HashSet::new();
        match crate::turn_claims::default_registry().and_then(|claims| claims.list_all_shared()) {
            Ok(claims) => {
                for claim in claims.iter().filter(|claim| claim.state == "spawned") {
                    live.insert(claim.session_id.clone());
                    if claim.pending_count > 0 {
                        waiting_on_background.insert(claim.session_id.clone());
                    }
                }
            }
            Err(error) => tracing::warn!(%error, "Keep-awake could not read the turn claims"),
        }
        match working_sessions(
            &self.conn,
            &live,
            &waiting_on_background,
            chrono::Utc::now(),
        ) {
            Ok(working) => self.keep_awake.observe(working),
            Err(error) => tracing::warn!(%error, "Keep-awake could not read the phase ledger"),
        }
    }
}

fn spawn(engine_pid: u32) -> std::io::Result<tokio::process::Child> {
    tokio::process::Command::new("caffeinate")
        .arg("-i")
        .arg("-w")
        .arg(engine_pid.to_string())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ledger() -> rusqlite::Connection {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE session_phase_state (
                session_id TEXT PRIMARY KEY, provider TEXT NOT NULL, phase TEXT NOT NULL,
                tool_name TEXT, source TEXT NOT NULL, observed_at TEXT NOT NULL,
                run_id TEXT, revision INTEGER NOT NULL DEFAULT 0)",
        )
        .unwrap();
        conn
    }

    fn put(conn: &rusqlite::Connection, session: &str, phase: &str, observed_at: &str) {
        conn.execute(
            "INSERT INTO session_phase_state (session_id, provider, phase, source, observed_at)
             VALUES (?1, 'claude', ?2, 'claude_hook', ?3)",
            rusqlite::params![session, phase, observed_at],
        )
        .unwrap();
    }

    #[test]
    fn only_live_sessions_in_a_recent_working_phase_count() {
        let conn = ledger();
        let now = chrono::DateTime::parse_from_rfc3339("2026-12-10T00:24:30Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        put(&conn, "thinking-live", "thinking", "2026-12-10T00:24:17Z");
        put(&conn, "running-live", "running", "2026-12-10T00:10:00Z");
        put(&conn, "idle-live", "idle", "2026-12-10T00:24:00Z");
        put(&conn, "thinking-dead", "thinking", "2026-12-10T00:24:00Z");
        put(
            &conn,
            "thinking-ancient",
            "thinking",
            "2026-12-09T20:00:00Z",
        );
        let live: HashSet<String> = [
            "thinking-live",
            "running-live",
            "idle-live",
            "thinking-ancient",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        assert_eq!(
            working_sessions(&conn, &live, &HashSet::new(), now).unwrap(),
            vec!["running-live".to_string(), "thinking-live".to_string()]
        );
        // A parked Console session is idle and still has commands to lose.
        let parked = HashSet::from(["idle-live".to_string(), "thinking-dead".to_string()]);
        assert_eq!(
            working_sessions(&conn, &live, &parked, now).unwrap(),
            vec!["idle-live", "running-live", "thinking-live"]
        );
    }

    #[test]
    fn holds_at_once_and_releases_only_after_a_quiet_minute() {
        let mut keep = KeepAwake::new();
        let t0 = Instant::now();
        let working = vec!["s".to_string()];
        assert_eq!(keep.decide(false, &working, t0), Decision::Hold);
        let t = |secs| t0 + Duration::from_secs(secs);
        assert_eq!(keep.decide(true, &working, t(5)), Decision::Keep);
        assert_eq!(keep.decide(true, &[], t(30)), Decision::Keep);
        assert_eq!(keep.decide(true, &[], t(66)), Decision::Release);
        // Work coming back before the minute is up keeps the hold.
        assert_eq!(keep.decide(true, &working, t(70)), Decision::Keep);
        assert_eq!(keep.decide(true, &[], t(100)), Decision::Keep);
    }

    #[test]
    fn nothing_held_means_nothing_to_release() {
        let mut keep = KeepAwake::new();
        assert_eq!(keep.decide(false, &[], Instant::now()), Decision::Keep);
    }

    // caffeinate is a macOS binary.
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn caffeinate_blocks_idle_sleep_for_the_engine_and_dies_with_its_handle() {
        // Spawns by name and reads the process table: hold the shared agent-state
        // lock so a concurrent test cannot empty PATH under it.
        let _guard = crate::console_adapter::agent_state_guard();
        let pid = std::process::id();
        let child = spawn(pid).expect("caffeinate should spawn");
        let id = child.id().expect("child pid");
        let args = std::process::Command::new("ps")
            .args(["-o", "args=", "-p", &id.to_string()])
            .output()
            .expect("ps");
        let args = String::from_utf8_lossy(&args.stdout);
        assert!(args.contains(&format!("caffeinate -i -w {pid}")), "{args}");
        drop(child);
        std::thread::sleep(Duration::from_millis(200));
        let alive = std::process::Command::new("kill")
            .args(["-0", &id.to_string()])
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        assert!(!alive, "dropping the handle must end the hold");
    }
}
