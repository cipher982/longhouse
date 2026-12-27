//! The folders a session can start in on one machine.
//!
//! History says which folders the owner works in, on any machine. Each machine
//! says which of them it has. So a folder used on a laptop is offered on a
//! server that has it too, whether or not it is a git repo, and a folder only
//! the laptop has is offered there, where it can start.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use serde_json::{json, Value};

use crate::AppState;

/// The Machine Agent command, and the capability that says it is understood.
const CHECK: &str = "workspace.check";
/// A check is a few `stat` calls and one round trip. A machine slower than
/// this counts as not having answered, and the picker opens without it.
const CHECK_TIMEOUT: Duration = Duration::from_millis(1500);
/// Folders ranked per machine before the check drops the ones that are gone.
const RANKED_PER_MACHINE: i64 = 50;

pub(crate) struct LaunchFolders {
    /// Can start on the machine asked about. Its home (`~`) is first, as a new
    /// terminal opens there.
    pub here: Vec<Value>,
    /// Not on that machine; `device_id` names a connected one that has it.
    pub elsewhere: Vec<Value>,
    /// The machine confirmed it has the folder passed as `wanted`.
    pub has_wanted: bool,
}

/// What a connected machine answered: the folders it has, or `None` when it
/// could not say (an older Machine Agent, or no reply in time).
type Answers = HashMap<String, Option<HashSet<String>>>;

fn text<'a>(row: &'a Value, key: &str) -> &'a str {
    row[key].as_str().unwrap_or("")
}

/// `wanted` is one more folder to ask the machine about, such as the one a
/// session being continued ran in.
pub(crate) async fn read(
    state: &AppState,
    owner_id: i64,
    device_id: &str,
    days_back: i64,
    wanted: Option<&str>,
) -> Result<LaunchFolders, String> {
    let listed = state
        .catalog
        .call(
            "machine.workspace.list.v2",
            json!({
                "owner_id": owner_id,
                "device_id": device_id,
                "limit": RANKED_PER_MACHINE,
                "days_back": days_back,
            }),
        )
        .await
        .map_err(|err| err.to_string())?;
    let used = listed["workspaces"].as_array().cloned().unwrap_or_default();

    // The machine asked about is asked about every folder; the others only
    // about their own.
    let mut questions: HashMap<&str, Vec<&str>> = HashMap::new();
    let own = questions.entry(device_id).or_default();
    own.extend(wanted);
    for row in &used {
        let path = if text(row, "device_id") == device_id {
            "path"
        } else {
            "label"
        };
        own.push(text(row, path));
    }
    for row in used
        .iter()
        .filter(|row| text(row, "device_id") != device_id)
    {
        questions
            .entry(text(row, "device_id"))
            .or_default()
            .push(text(row, "path"));
    }
    let answers: Answers =
        futures_util::future::join_all(questions.into_iter().map(|(device, paths)| async move {
            let machine = state.control_registry.get_machine(owner_id, device).await?;
            let present = if machine.supports.iter().any(|s| s == CHECK) {
                state
                    .control_registry
                    .send_command(
                        owner_id,
                        device,
                        CHECK,
                        json!({ "paths": paths }),
                        CHECK_TIMEOUT,
                    )
                    .await
                    .ok()
                    .and_then(|reply| {
                        serde_json::from_value(reply["result"]["present"].clone()).ok()
                    })
            } else {
                None
            };
            Some((device.to_string(), present))
        }))
        .await
        .into_iter()
        .flatten()
        .collect();

    let (here, elsewhere) = place(&used, device_id, &answers);
    Ok(LaunchFolders {
        here,
        elsewhere,
        has_wanted: wanted.is_some_and(
            |path| matches!(answers.get(device_id), Some(Some(present)) if present.contains(path)),
        ),
    })
}

/// Sort the folders used anywhere into the ones `device_id` has and the ones
/// only another connected machine has, each ranked by use across all machines.
fn place(used: &[Value], device_id: &str, answers: &Answers) -> (Vec<Value>, Vec<Value>) {
    // One entry per folder, whichever machines it was used on: the label is
    // the path relative to home, which is what copies have in common.
    let mut folders: HashMap<&str, Vec<&Value>> = HashMap::new();
    for row in used {
        folders.entry(text(row, "label")).or_default().push(row);
    }
    let home = folders.remove("~").unwrap_or_default();
    let mut here = Vec::new();
    let mut elsewhere = Vec::new();
    for (label, rows) in folders {
        let own = rows.iter().find(|row| text(row, "device_id") == device_id);
        let path = own.map_or(label, |row| text(row, "path"));
        // Without an answer, only the machine's own history speaks for it.
        let on_this_machine = match answers.get(device_id) {
            Some(Some(present)) => present.contains(path),
            _ => own.is_some(),
        };
        if on_this_machine {
            here.push(folder(path, label, device_id, own.copied(), &rows));
            continue;
        }
        let owner = rows.iter().find(|row| {
            let device = text(row, "device_id");
            device != device_id
                && answers.get(device).is_some_and(|answer| {
                    answer
                        .as_ref()
                        .is_none_or(|present| present.contains(text(row, "path")))
                })
        });
        if let Some(row) = owner {
            elsewhere.push(folder(
                text(row, "path"),
                label,
                text(row, "device_id"),
                Some(row),
                &rows,
            ));
        }
    }
    for list in [&mut here, &mut elsewhere] {
        list.sort_by(|a, b| {
            let score = |row: &Value| row["score"].as_f64().unwrap_or(0.0);
            score(b)
                .total_cmp(&score(a))
                .then_with(|| text(a, "label").cmp(text(b, "label")))
        });
    }
    here.insert(0, folder("~", "Home", device_id, None, &home));
    (here, elsewhere)
}

/// One row: `git` supplies the branch and repo when that machine used the
/// folder itself, else its latest use anywhere does.
fn folder(path: &str, label: &str, device_id: &str, git: Option<&Value>, rows: &[&Value]) -> Value {
    let latest = rows
        .iter()
        .copied()
        .max_by_key(|row| text(row, "last_used_at"));
    let git = git.or(latest);
    json!({
        "path": path,
        "label": label,
        "git_repo": git.map(|row| &row["git_repo"]),
        "git_branch": git.map(|row| &row["git_branch"]),
        "score": rows.iter().filter_map(|row| row["score"].as_f64()).sum::<f64>(),
        "last_used_at": latest.map(|row| &row["last_used_at"]),
        "session_count": rows.iter().filter_map(|row| row["session_count"].as_i64()).sum::<i64>(),
        "device_id": device_id,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn used(device: &str, home: &str, label: &str, score: f64) -> Value {
        json!({
            "path": label.replacen('~', home, 1), "label": label, "device_id": device,
            "score": score, "session_count": 1, "last_used_at": "2026-12-01T00:00:00Z",
            "git_repo": null, "git_branch": null,
        })
    }

    fn history() -> Vec<Value> {
        vec![
            used("server", "/home/me", "~/git/old-worktree", 9.0),
            used("server", "/home/me", "~/git/app", 1.0),
            used("laptop", "/Users/me", "~", 30.0),
            used("laptop", "/Users/me", "~/git/zerg", 20.0),
            used("laptop", "/Users/me", "~/git/work", 10.0),
            used("laptop", "/Users/me", "~/git/app", 5.0),
        ]
    }

    fn has(paths: &[&str]) -> Option<HashSet<String>> {
        Some(paths.iter().map(|p| p.to_string()).collect())
    }

    fn rows(folders: &[Value]) -> Vec<(&str, &str)> {
        folders
            .iter()
            .map(|row| (text(row, "path"), text(row, "device_id")))
            .collect()
    }

    #[test]
    fn folders_carry_over_to_a_machine_that_has_them() {
        let answers = Answers::from([
            ("server".into(), has(&["~/git/zerg", "/home/me/git/app"])),
            (
                "laptop".into(),
                has(&[
                    "/Users/me/git/zerg",
                    "/Users/me/git/work",
                    "/Users/me/git/app",
                ]),
            ),
        ]);
        let (here, elsewhere) = place(&history(), "server", &answers);
        // Never used on the server, no git repo, and still offered there. The
        // worktree that is gone is not.
        assert_eq!(
            rows(&here),
            [
                ("~", "server"),
                ("~/git/zerg", "server"),
                ("/home/me/git/app", "server")
            ]
        );
        assert_eq!(here[0]["label"], "Home");
        assert_eq!(here[2]["score"], 6.0);
        // What the server lacks is offered where it is.
        assert_eq!(rows(&elsewhere), [("/Users/me/git/work", "laptop")]);
    }

    #[test]
    fn nothing_is_offered_on_a_machine_that_is_asleep() {
        let answers = Answers::from([("server".into(), has(&["~/git/zerg"]))]);
        let (here, elsewhere) = place(&history(), "server", &answers);
        assert_eq!(rows(&here), [("~", "server"), ("~/git/zerg", "server")]);
        assert!(elsewhere.is_empty());
    }

    #[test]
    fn a_machine_that_cannot_say_offers_what_was_used_on_it() {
        let answers = Answers::from([("server".into(), None), ("laptop".into(), None)]);
        let (here, elsewhere) = place(&history(), "server", &answers);
        assert_eq!(
            rows(&here),
            [
                ("~", "server"),
                ("/home/me/git/old-worktree", "server"),
                ("/home/me/git/app", "server")
            ]
        );
        assert_eq!(
            rows(&elsewhere),
            [
                ("/Users/me/git/zerg", "laptop"),
                ("/Users/me/git/work", "laptop")
            ]
        );
    }

    #[test]
    fn a_machine_nobody_has_used_still_offers_home() {
        let (here, elsewhere) = place(&[], "new", &Answers::new());
        assert_eq!(rows(&here), [("~", "new")]);
        assert!(elsewhere.is_empty());
    }
}
