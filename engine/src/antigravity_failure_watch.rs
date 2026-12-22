//! Report the model failures agy keeps only in its conversation database.
//!
//! A request the model provider refuses outright (a rejected key, a model that
//! does not exist) leaves no transcript record on agy 1.5.6, so a Helm or
//! Shadow session showed nothing at all, or "Idle", after it. agy does keep the
//! refusal, as an error step in `conversations/<id>.db`
//! (`antigravity_step_errors`). This watcher follows the conversation
//! databases agy is writing and, for each new error step, posts the failure in
//! agy's words as presence `provider_failure`, the way a provider's failure
//! hook reports one. The Runtime Host serves it as the session's
//! `step.api_error`: the failure headline and a timeline row.
//!
//! Which session a conversation is: a Helm session's hook state file names its
//! conversation (the failure goes to that Longhouse session and run); a
//! conversation a Console turn owns is skipped, because the turn itself fails
//! with the same words (`antigravity_acp`); any other conversation is a Shadow
//! session, whose id is the conversation id.
//!
//! The watcher only stats the `-wal` files between reads, reads a database only
//! after agy wrote to it, opens it read-only through the same gate as the Helm
//! live reader, and never reads one whose WAL sidecars agy has not created.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::thread::JoinHandle;
use std::time::{Duration, SystemTime};

use serde_json::{json, Value};

use crate::antigravity_helm_live::{check_schema, open_read_only, wal_mark, WalMark};
use crate::antigravity_step_errors::{conversation_db, error_steps_after, newest_step, StepError};

/// How often the conversations directory is looked at.
const SCAN_EVERY: Duration = Duration::from_secs(2);
/// A database agy has not written to for this long belongs to no running agy.
const RECENT: Duration = Duration::from_secs(30 * 60);

/// Where the watcher looks and writes.
#[derive(Debug, Clone)]
pub struct FailureWatchConfig {
    /// agy's state directory (`~/.gemini/antigravity-cli`).
    pub store_root: PathBuf,
    /// Hook state files, one per hooked Antigravity session.
    pub state_dir: PathBuf,
    /// The Longhouse home whose presence outbox the daemon drains.
    pub longhouse_home: PathBuf,
}

impl FailureWatchConfig {
    pub fn for_this_machine() -> Option<Self> {
        Some(Self {
            store_root: crate::antigravity_step_errors::store_root()?,
            state_dir: crate::managed_antigravity_scan::default_antigravity_state_dir()?,
            longhouse_home: crate::config::get_longhouse_home().ok()?,
        })
    }
}

/// What the watcher knows about one conversation database.
struct Seen {
    wal: Option<WalMark>,
    /// The newest step already accounted for.
    last_idx: i64,
}

/// The conversation databases followed, by conversation id.
#[derive(Default)]
pub(crate) struct Watch {
    seen: HashMap<String, Seen>,
}

impl Watch {
    /// Look once: every new error step in a database agy wrote to since the
    /// last look, as (conversation, error). The first look at a database
    /// reports only a failure the conversation is still sitting on (its newest
    /// step), so an engine start does not replay old history.
    pub(crate) fn scan(&mut self, store_root: &Path) -> Vec<(String, StepError)> {
        let mut found = Vec::new();
        let Ok(entries) = std::fs::read_dir(store_root.join("conversations")) else {
            return found;
        };
        let now = SystemTime::now();
        let mut present = Vec::new();
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(conversation) = name.to_str().and_then(|name| name.strip_suffix(".db-wal"))
            else {
                continue;
            };
            let Some(db) = conversation_db(store_root, conversation) else {
                continue;
            };
            let wal = wal_mark(&entry.path());
            let recent = wal
                .and_then(|(_, modified)| now.duration_since(modified).ok())
                .is_some_and(|age| age <= RECENT);
            if !recent {
                continue;
            }
            present.push(conversation.to_string());
            let previous = self.seen.get(conversation);
            if previous.is_some_and(|seen| seen.wal == wal) {
                continue;
            }
            let Ok(Some(conn)) = open_read_only(&db) else {
                continue;
            };
            if check_schema(&conn).is_err() {
                continue;
            }
            // The newest step first: an error step written after this read is
            // found by the next look, never skipped by it.
            let Ok(newest) = newest_step(&conn) else {
                continue;
            };
            let after = previous.map_or(newest - 1, |seen| seen.last_idx);
            let Ok(errors) = error_steps_after(&conn, after) else {
                continue;
            };
            found.extend(
                errors
                    .into_iter()
                    .filter(|error| error.idx <= newest)
                    .map(|error| (conversation.to_string(), error)),
            );
            self.seen.insert(
                conversation.to_string(),
                Seen {
                    wal,
                    last_idx: newest.max(after),
                },
            );
        }
        self.seen
            .retain(|conversation, _| present.contains(conversation));
        found
    }
}

/// The session a conversation's failure belongs to.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Owner {
    /// A hooked session (Helm, or Shadow with the Longhouse hook installed).
    Hooked {
        session_id: String,
        run_id: Option<String>,
        managed: bool,
    },
    /// A Console turn's conversation: the turn reports its own failure.
    Console,
    /// Shadow: the Longhouse session id is the conversation id.
    Shadow,
}

pub(crate) fn owner(state_dir: &Path, conversation: &str, console_threads: &[String]) -> Owner {
    let observations =
        crate::managed_antigravity_scan::collect_observations_from_paths_with_processes(
            &crate::managed_scan::state_file_paths(state_dir),
            &HashMap::new(),
        );
    if let Some(observation) = observations
        .into_iter()
        .find(|observation| observation.provider_session_id.as_deref() == Some(conversation))
    {
        return Owner::Hooked {
            managed: observation.connection_id.is_some(),
            session_id: observation.session_id,
            run_id: observation.run_id,
        };
    }
    if console_threads.iter().any(|thread| thread == conversation) {
        return Owner::Console;
    }
    Owner::Shadow
}

/// The conversations Console turns own (their confirmed agy session ids).
fn console_threads() -> Vec<String> {
    crate::turn_claims::default_registry()
        .and_then(|registry| registry.list_all())
        .unwrap_or_default()
        .into_iter()
        .filter(|claim| claim.provider == "antigravity")
        .filter_map(|claim| claim.provider_thread_id)
        .collect()
}

/// The presence observation that reports one failure, or `None` for a
/// conversation that reports its own.
pub(crate) fn failure_presence(
    owner: &Owner,
    conversation: &str,
    error: &StepError,
) -> Option<Value> {
    let (session_id, run_id, managed) = match owner {
        Owner::Console => return None,
        Owner::Hooked {
            session_id,
            run_id,
            managed,
        } => (session_id.as_str(), run_id.as_deref(), *managed),
        // Names no folder, so a machine that syncs chosen projects cannot tell
        // whose it is.
        Owner::Shadow if crate::config::import_scope().selected.is_some() => return None,
        Owner::Shadow => (conversation, None, false),
    };
    let mut failure = json!({"error": error.error});
    if let Some(status) = error.status {
        failure["details"] = json!(format!("HTTP {status}"));
    }
    let occurred_at = error
        .at
        .unwrap_or_else(chrono::Utc::now)
        .to_rfc3339_opts(chrono::SecondsFormat::Micros, true);
    let mut presence = json!({
        "session_id": session_id,
        "provider": "antigravity",
        // agy is back at its prompt after a refused request.
        "state": "idle",
        "occurred_at": occurred_at,
        "dedupe_key": format!("antigravity-step-error:{conversation}:{}", error.idx),
        "control_path": if managed { "managed" } else { "unmanaged" },
        "provider_failure": failure,
    });
    if session_id != conversation {
        presence["provider_session_id"] = json!(conversation);
    }
    if let Some(run_id) = run_id.filter(|_| managed) {
        presence["run_id"] = json!(run_id);
    }
    Some(presence)
}

fn mark_hooked_state_idle(
    state_dir: &Path,
    session_id: &str,
    run_id: Option<&str>,
    conversation: &str,
) {
    let state_path = state_dir.join(format!("{session_id}.json"));
    let Ok(bytes) = std::fs::read(&state_path) else {
        return;
    };
    let Ok(mut state) = serde_json::from_slice::<Value>(&bytes) else {
        return;
    };
    let Some(obj) = state.as_object_mut() else {
        return;
    };
    if obj.get("provider_session_id").and_then(Value::as_str) != Some(conversation) {
        return;
    }
    if let Some(expected_run) = run_id {
        if obj.get("run_id").and_then(Value::as_str) != Some(expected_run) {
            return;
        }
    }
    if obj.get("state").and_then(Value::as_str) == Some("idle") {
        return;
    }
    obj.insert("state".into(), json!("idle"));
    obj.insert(
        "updated_at".into(),
        json!(chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Micros, true)),
    );
    let tmp_path = state_dir.join(format!(".{session_id}.idle.tmp"));
    let Ok(encoded) = serde_json::to_vec_pretty(&state) else {
        return;
    };
    if std::fs::write(&tmp_path, encoded).is_ok() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&tmp_path, std::fs::Permissions::from_mode(0o600));
        }
        if std::fs::rename(&tmp_path, &state_path).is_err() {
            let _ = std::fs::remove_file(&tmp_path);
        }
    }
}

fn report(config: &FailureWatchConfig, found: Vec<(String, StepError)>) {
    if found.is_empty() {
        return;
    }
    let console = console_threads();
    for (conversation, error) in found {
        let owner = owner(&config.state_dir, &conversation, &console);
        let Some(presence) = failure_presence(&owner, &conversation, &error) else {
            continue;
        };
        if let Owner::Hooked {
            ref session_id,
            ref run_id,
            ..
        } = owner
        {
            mark_hooked_state_idle(
                &config.state_dir,
                session_id,
                run_id.as_deref(),
                &conversation,
            );
        }
        if let Err(error) = crate::hook_outbox::enqueue_presence(&config.longhouse_home, &presence)
        {
            tracing::warn!(%conversation, %error, "could not queue an Antigravity failure");
        }
    }
}

/// A running watcher. Dropping it stops the thread.
pub struct FailureWatch {
    stop: Option<Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for FailureWatch {
    fn drop(&mut self) {
        self.stop.take();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

pub fn spawn(config: FailureWatchConfig) -> Option<FailureWatch> {
    let (stop, stopped) = mpsc::channel::<()>();
    let thread = std::thread::Builder::new()
        .name("antigravity-failure-watch".into())
        .spawn(move || {
            let mut watch = Watch::default();
            loop {
                report(&config, watch.scan(&config.store_root));
                match stopped.recv_timeout(SCAN_EVERY) {
                    Err(RecvTimeoutError::Timeout) => {}
                    _ => return,
                }
            }
        })
        .ok()?;
    Some(FailureWatch {
        stop: Some(stop),
        thread: Some(thread),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::antigravity_step_errors::tests::{add_step, error_payload, make_db};

    const REFUSED: &str = "agent executor error: generating and executing: Error 400, Message: Incorrect API key provided.";

    #[test]
    fn a_new_error_step_is_found_once_and_an_old_one_is_not_replayed() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let old = make_db(&root.join("conversations/old.db"));
        add_step(&old, 0, 14, b"");
        add_step(&old, 1, 17, &error_payload("long ago", 400, 1));
        add_step(&old, 2, 14, b"");
        add_step(&old, 3, 15, b"");
        let live = make_db(&root.join("conversations/live.db"));
        add_step(&live, 0, 14, b"");

        let mut watch = Watch::default();
        assert!(watch.scan(root).is_empty(), "history is not replayed");
        assert!(
            watch.scan(root).is_empty(),
            "an unchanged database is not read"
        );

        add_step(&live, 1, 17, &error_payload(REFUSED, 400, 2));
        let found = watch.scan(root);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].0, "live");
        assert_eq!((found[0].1.idx, found[0].1.error.as_str()), (1, REFUSED));
        assert!(watch.scan(root).is_empty(), "each failure is reported once");

        add_step(&live, 2, 14, b"");
        add_step(&live, 3, 17, &error_payload("again", 404, 3));
        let found = watch.scan(root);
        assert_eq!(
            found.iter().map(|(_, e)| e.idx).collect::<Vec<_>>(),
            vec![3]
        );
    }

    #[test]
    fn a_conversation_first_seen_on_its_failure_reports_it() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let conn = make_db(&root.join("conversations/fresh.db"));
        add_step(&conn, 0, 14, b"");
        add_step(&conn, 1, 17, &error_payload(REFUSED, 400, 2));
        let found = Watch::default().scan(root);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].1.idx, 1);
    }

    fn write_state(dir: &Path, session: &str, conversation: &str, managed: bool) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::create_dir_all(dir).unwrap();
        let mut state = json!({
            "schema_version": 2,
            "session_id": session,
            "provider_session_id": conversation,
            "conversation_id": conversation,
            "state": "idle",
            "updated_at": "2026-12-08T07:08:27Z",
        });
        if managed {
            state["connection_id"] = json!("connection");
            state["run_id"] = json!("run-1");
        }
        let path = dir.join(format!("{session}.json"));
        std::fs::write(&path, state.to_string()).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }

    #[test]
    fn the_failure_goes_to_the_helm_session_shadow_keeps_the_conversation_and_console_reports_its_own(
    ) {
        let dir = tempfile::tempdir().unwrap();
        let state_dir = dir.path().join("sessions");
        write_state(&state_dir, "helm-session", "helm-conversation", true);
        let error = crate::antigravity_step_errors::parse_error_step(
            1,
            &error_payload(REFUSED, 400, 1_796_713_707),
        )
        .unwrap();

        let helm = owner(&state_dir, "helm-conversation", &[]);
        assert_eq!(
            helm,
            Owner::Hooked {
                session_id: "helm-session".into(),
                run_id: Some("run-1".into()),
                managed: true
            }
        );
        let presence = failure_presence(&helm, "helm-conversation", &error).unwrap();
        assert_eq!(presence["session_id"], "helm-session");
        assert_eq!(presence["provider_session_id"], "helm-conversation");
        assert_eq!(presence["run_id"], "run-1");
        assert_eq!(presence["control_path"], "managed");
        assert_eq!(presence["state"], "idle");
        assert_eq!(presence["provider_failure"]["error"], REFUSED);
        assert_eq!(presence["provider_failure"]["details"], "HTTP 400");
        assert_eq!(presence["occurred_at"], "2026-12-08T07:08:27.000000Z");

        let shadow = owner(&state_dir, "shadow-conversation", &[]);
        assert_eq!(shadow, Owner::Shadow);
        let presence = failure_presence(&shadow, "shadow-conversation", &error).unwrap();
        assert_eq!(presence["session_id"], "shadow-conversation");
        assert_eq!(presence["control_path"], "unmanaged");
        assert!(presence.get("run_id").is_none() && presence.get("provider_session_id").is_none());

        let console = owner(
            &state_dir,
            "console-conversation",
            &["console-conversation".to_string()],
        );
        assert_eq!(console, Owner::Console);
        assert_eq!(
            failure_presence(&console, "console-conversation", &error),
            None
        );
    }

    #[test]
    fn mark_hooked_state_idle_updates_only_matching_conversation_and_run() {
        let dir = tempfile::tempdir().unwrap();
        let state_dir = dir.path().join("sessions");
        std::fs::create_dir_all(&state_dir).unwrap();
        let path = state_dir.join("helm-sess.json");
        std::fs::write(
            &path,
            json!({
                "schema_version": 2,
                "session_id": "helm-sess",
                "provider_session_id": "conv-1",
                "run_id": "run-1",
                "state": "thinking",
                "updated_at": "2026-12-17T22:00:00Z"
            })
            .to_string(),
        )
        .unwrap();

        // Wrong conversation -> untouched
        mark_hooked_state_idle(&state_dir, "helm-sess", Some("run-1"), "conv-other");
        let after_wrong_conv: Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(after_wrong_conv["state"], "thinking");

        // Wrong run -> untouched
        mark_hooked_state_idle(&state_dir, "helm-sess", Some("run-2"), "conv-1");
        let after_wrong_run: Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(after_wrong_run["state"], "thinking");

        // Matching conversation + run -> transitions to idle
        mark_hooked_state_idle(&state_dir, "helm-sess", Some("run-1"), "conv-1");
        let after_match: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(after_match["state"], "idle");
    }
}
