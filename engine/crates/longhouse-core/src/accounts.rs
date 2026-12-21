//! A second Claude or Codex account on the same computer.
//!
//! Both CLIs keep an account's login, settings and sessions in one folder and
//! read another when `CLAUDE_CONFIG_DIR` or `CODEX_HOME` names it, so people
//! who hold two accounts keep a folder for each (`~/.claude-work`). The
//! Machine Agent reads the default folders only.
//!
//! Another account's folder is never imported because it was found. A separate
//! folder is usually a separation someone made on purpose, work from personal,
//! and its history can belong to someone else's employer. Longhouse says what
//! it found, on this computer and nowhere else, and imports a folder once its
//! owner names it (`longhouse machine scope --account <folder>`). For the same
//! reason a session from a second account is never continued on the default
//! one, which would send it to, and bill it on, the wrong account.

use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

/// One account's folder: what `CLAUDE_CONFIG_DIR` or `CODEX_HOME` would name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountHome {
    /// `claude` or `codex`. Text, so a scope file naming a provider this build
    /// does not know still loads; such an account is not read.
    pub provider: String,
    pub home: PathBuf,
}

/// Provider, default folder name, and the folder below it that holds sessions.
const LAYOUTS: [(&str, &str, &str); 2] = [
    ("claude", ".claude", "projects"),
    ("codex", ".codex", "sessions"),
];

fn layout(provider: &str) -> Option<(&'static str, &'static str, &'static str)> {
    LAYOUTS.into_iter().find(|(name, _, _)| *name == provider)
}

impl AccountHome {
    /// The account whose folder is `path`, for an owner who names it.
    pub fn at(path: &Path, user_home: &Path) -> Result<Self> {
        let home = path
            .canonicalize()
            .with_context(|| format!("{} is not a folder that exists", path.display()))?;
        let Some(account) = Self::recognize(&home) else {
            bail!(
                "{} is not a Claude or Codex account folder. Name the folder that CLAUDE_CONFIG_DIR \
or CODEX_HOME points to: Claude keeps projects/ in it, Codex keeps sessions/.",
                path.display()
            );
        };
        if account.shares_the_default_sessions(user_home) {
            bail!(
                "{} already holds the sessions Longhouse imports for {}.",
                path.display(),
                account.provider
            );
        }
        Ok(account)
    }

    fn recognize(home: &Path) -> Option<Self> {
        let has = |name: &str| home.join(name).exists();
        let provider = if home.join("projects").is_dir()
            && (has("settings.json")
                || has(".claude.json")
                || has(".credentials.json")
                || has("history.jsonl")
                || claude_session_exists(home))
        {
            "claude"
        } else if home.join("sessions").is_dir()
            && (has("config.toml") || has("auth.json") || codex_session_exists(home))
        {
            "codex"
        } else {
            return None;
        };
        Some(Self {
            provider: provider.to_string(),
            home: home.to_path_buf(),
        })
    }

    /// Where this account's transcripts are. `None` for a provider this build
    /// does not know.
    pub fn sessions_root(&self) -> Option<PathBuf> {
        layout(&self.provider).map(|(_, _, sessions)| self.home.join(sessions))
    }

    /// Two folders can share one history through a symlink.
    fn shares_the_default_sessions(&self, user_home: &Path) -> bool {
        let Some((_, default_home, sessions)) = layout(&self.provider) else {
            return false;
        };
        let default = user_home.join(default_home).join(sessions).canonicalize();
        let own = self.home.join(sessions).canonicalize();
        matches!((own, default), (Ok(own), Ok(default)) if own == default)
    }

    fn holds_sessions(&self) -> bool {
        match self.provider.as_str() {
            "claude" => claude_session_exists(&self.home),
            _ => codex_session_exists(&self.home),
        }
    }

    /// How a person runs this account in a terminal.
    pub fn resume_command(&self, session_id: &str) -> String {
        let home = shell_path(&self.home);
        match self.provider.as_str() {
            "claude" => format!("CLAUDE_CONFIG_DIR={home} claude --resume {session_id}"),
            _ => format!("CODEX_HOME={home} codex resume {session_id}"),
        }
    }
}

fn shell_path(path: &Path) -> String {
    let text = path.display().to_string();
    if text
        .chars()
        .all(|c| c.is_alphanumeric() || "/._-+@".contains(c))
    {
        text
    } else {
        format!("'{}'", text.replace('\'', r"'\''"))
    }
}

/// `projects/<folder>/<session>.jsonl`
fn claude_session_exists(home: &Path) -> bool {
    entries(&home.join("projects")).any(|project| {
        entries(&project).any(|file| file.extension().is_some_and(|kind| kind == "jsonl"))
    })
}

/// `sessions/<year>/...`
fn codex_session_exists(home: &Path) -> bool {
    entries(&home.join("sessions")).any(|year| {
        year.file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.len() == 4 && name.bytes().all(|byte| byte.is_ascii_digit()))
    })
}

fn entries(dir: &Path) -> impl Iterator<Item = PathBuf> {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
}

/// Whether a folder's name and place say "an account of `provider`": a sibling
/// of the default folder (`~/.claude-work`) or `~/.config/claude*`.
fn named_like_an_account(home: &Path, user_home: &Path) -> bool {
    let Some(name) = home.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    let config = user_home.join(".config");
    LAYOUTS.into_iter().any(|(provider, default_home, _)| {
        (home.parent() == Some(user_home) && name != default_home && name.starts_with(default_home))
            || (home.parent() == Some(&config) && name.starts_with(provider))
    })
}

/// Accounts on this computer the Machine Agent does not read by default and
/// that hold sessions. For telling their owner; never for importing.
pub fn find_other_accounts(user_home: &Path) -> Vec<AccountHome> {
    let mut found: Vec<AccountHome> = Vec::new();
    for dir in entries(user_home).chain(entries(&user_home.join(".config"))) {
        if !named_like_an_account(&dir, user_home) {
            continue;
        }
        let Some(account) = dir
            .canonicalize()
            .ok()
            .and_then(|home| AccountHome::recognize(&home))
        else {
            continue;
        };
        if account.holds_sessions()
            && !account.shares_the_default_sessions(user_home)
            && !found.contains(&account)
        {
            found.push(account);
        }
    }
    found.sort_by(|a, b| (&a.provider, &a.home).cmp(&(&b.provider, &b.home)));
    found
}

/// The account folder a Claude transcript sits in, when it is another
/// account's that `turned_on` does not list. The Claude hook asks this: people
/// share one settings file between accounts, so the hook can fire for a
/// session in a folder nobody turned on.
pub fn account_not_turned_on(
    transcript: &Path,
    user_home: &Path,
    turned_on: &[AccountHome],
) -> Option<PathBuf> {
    let user_home = &user_home
        .canonicalize()
        .unwrap_or_else(|_| user_home.into());
    let transcript = &transcript
        .canonicalize()
        .unwrap_or_else(|_| transcript.into());
    transcript
        .ancestors()
        .find(|dir| named_like_an_account(dir, user_home))
        .filter(|home| !turned_on.iter().any(|account| account.home == **home))
        .map(Path::to_path_buf)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn claude(home: &Path) -> PathBuf {
        let project = home.join("projects/-Users-me-app");
        fs::create_dir_all(&project).unwrap();
        fs::write(project.join("s1.jsonl"), "{}\n").unwrap();
        home.to_path_buf()
    }

    fn codex(home: &Path) -> PathBuf {
        let day = home.join("sessions/2026/12/21");
        fs::create_dir_all(&day).unwrap();
        fs::write(day.join("rollout-1.jsonl"), "{}\n").unwrap();
        home.to_path_buf()
    }

    fn user_home() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().canonicalize().unwrap();
        (dir, home)
    }

    #[test]
    fn finds_sibling_accounts_and_nothing_else() {
        let (_dir, home) = user_home();
        claude(&home.join(".claude"));
        codex(&home.join(".codex"));
        let work = claude(&home.join(".claude-work"));
        let moved = claude(&home.join(".config/claude"));
        let second = codex(&home.join(".codex_team"));
        // Another tool's folder, an account with no sessions, a backup file.
        codex(&home.join(".pi/agent"));
        fs::create_dir_all(home.join(".claude-empty/projects")).unwrap();
        fs::write(home.join(".claude.json"), "{}").unwrap();
        let found: Vec<(String, PathBuf)> = find_other_accounts(&home)
            .into_iter()
            .map(|account| (account.provider, account.home))
            .collect();
        assert_eq!(
            found,
            vec![
                ("claude".to_string(), work),
                ("claude".to_string(), moved),
                ("codex".to_string(), second),
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_folder_that_shares_the_default_history_is_not_a_second_one() {
        let (_dir, home) = user_home();
        claude(&home.join(".claude"));
        let shared = home.join(".claude-work");
        fs::create_dir_all(&shared).unwrap();
        fs::write(shared.join("settings.json"), "{}").unwrap();
        std::os::unix::fs::symlink(home.join(".claude/projects"), shared.join("projects")).unwrap();
        assert!(find_other_accounts(&home).is_empty());
        let error = AccountHome::at(&shared, &home).unwrap_err().to_string();
        assert!(error.contains("already holds"), "{error}");
        assert!(AccountHome::at(&home.join(".claude"), &home).is_err());
    }

    #[test]
    fn an_owner_can_name_any_account_folder_even_an_empty_one() {
        let (_dir, home) = user_home();
        let elsewhere = home.join("accounts/client");
        fs::create_dir_all(elsewhere.join("sessions")).unwrap();
        fs::write(elsewhere.join("auth.json"), "{}").unwrap();
        let account = AccountHome::at(&elsewhere, &home).unwrap();
        assert_eq!(account.provider, "codex");
        assert_eq!(account.sessions_root(), Some(elsewhere.join("sessions")));
        assert_eq!(
            account.resume_command("abc"),
            format!("CODEX_HOME={} codex resume abc", elsewhere.display())
        );
        let error = AccountHome::at(&home.join("accounts"), &home)
            .unwrap_err()
            .to_string();
        assert!(error.contains("CLAUDE_CONFIG_DIR"), "{error}");
        assert!(AccountHome::at(&home.join("missing"), &home).is_err());
    }

    #[test]
    fn a_transcript_in_an_account_nobody_turned_on_is_recognized() {
        let (_dir, home) = user_home();
        let work = claude(&home.join(".claude-work"));
        let transcript = work.join("projects/-Users-me-app/s1.jsonl");
        assert_eq!(
            account_not_turned_on(&transcript, &home, &[]),
            Some(work.clone())
        );
        let on = AccountHome::at(&work, &home).unwrap();
        assert_eq!(account_not_turned_on(&transcript, &home, &[on]), None);
        // The default folder, and a scratch home a test or proof run uses.
        for path in [
            home.join(".claude/projects/-a/s.jsonl"),
            home.join("scratch/projects/-a/s.jsonl"),
        ] {
            assert_eq!(account_not_turned_on(&path, &home, &[]), None);
        }
    }
}
