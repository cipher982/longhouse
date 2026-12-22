//! `longhouse machine scope`: choose which local history the Machine Agent may
//! import (see `import_scope`).
//!
//! The installer asks this when it connects a machine, before the agent starts,
//! so a stranger's old transcripts are imported only after they say so.
//! Longhouse.app asks by project instead (`--select`). It can be run again at any
//! time: widening the scope backfills what became eligible, narrowing it stops
//! importing more (what already reached the Runtime Host stays there).

use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{bail, Context};
use chrono::{DateTime, Utc};
use clap::Args;

use crate::import_scope::{parse_since, ImportScope, SelectedProject};
use longhouse_core::accounts::{find_other_accounts, AccountHome};

#[derive(Args)]
pub struct MachineScopeArgs {
    /// Import sessions that started on or after this point: `now` (only new
    /// sessions), `all` (everything on this computer), a date such as
    /// 2026-09-01, or an RFC 3339 time.
    #[arg(long, value_name = "now|all|DATE")]
    pub since: Option<String>,
    /// Also import the full history of sessions run in this folder or below it.
    /// Repeat for several folders; the list replaces the current one.
    #[arg(long = "project", value_name = "PATH")]
    pub projects: Vec<PathBuf>,
    /// Remove every per-folder opt-in.
    #[arg(long, conflicts_with = "projects")]
    pub no_projects: bool,
    /// Also import the sessions of a second Claude or Codex account: the folder
    /// you point CLAUDE_CONFIG_DIR or CODEX_HOME at, such as ~/.claude-work.
    /// Adds to the accounts already on; repeat for several.
    #[arg(long = "account", value_name = "PATH")]
    pub accounts: Vec<PathBuf>,
    /// Stop importing every second account.
    #[arg(long, conflicts_with = "accounts")]
    pub no_accounts: bool,
    /// Sync only the projects given as JSON on standard input, old and new, and
    /// nothing else: `{"projects":[{"path":"/Users/me/app","past":true}]}`. An
    /// empty list syncs nothing. Longhouse.app writes the owner's ticks here.
    #[arg(long, hide = true, conflicts_with_all = ["since", "projects", "no_projects", "prompt"])]
    pub select: bool,
    /// Ask what to import. Needs a terminal.
    #[arg(long, conflicts_with_all = ["since", "projects", "no_projects", "accounts", "no_accounts"])]
    pub prompt: bool,
    /// Print the scope and what it covers as JSON.
    #[arg(long)]
    pub json: bool,
    /// Longhouse state root override (tests and scratch installs).
    #[arg(long)]
    pub state_root: Option<PathBuf>,
}

pub fn run(args: MachineScopeArgs) -> anyhow::Result<()> {
    let home = match &args.state_root {
        Some(root) => root.clone(),
        None => crate::longhouse_home()?,
    };
    let machine_dir = home.join("machine");
    let changing = args.prompt
        || args.select
        || args.since.is_some()
        || !args.projects.is_empty()
        || args.no_projects
        || !args.accounts.is_empty()
        || args.no_accounts;
    if !changing {
        return show(&home, &machine_dir, args.json);
    }
    let stored = ImportScope::load(&machine_dir)?;
    let now = Utc::now();
    let user_home = PathBuf::from(std::env::var_os("HOME").context("HOME not set")?);
    let next = if args.select {
        let mut chosen = selection(std::io::stdin().lock(), stored.as_ref(), now)?;
        chosen.accounts = stored
            .as_ref()
            .map(|scope| scope.accounts.clone())
            .unwrap_or_default();
        chosen
    } else if args.prompt {
        if !crate::interactive_stdio() {
            bail!(
                "no terminal to ask on. Choose with --since now|all|DATE (and --project PATH for older folders)."
            );
        }
        let summary = engine_summary(&home);
        let mut chosen = prompt_for_scope(
            &mut std::io::stdin().lock(),
            &mut std::io::stdout(),
            summary.as_ref(),
            now,
        )?;
        // The question is about history; it does not turn an account off.
        chosen.accounts = stored
            .as_ref()
            .map(|scope| scope.accounts.clone())
            .unwrap_or_default();
        chosen
    } else {
        scope_from_flags(stored.as_ref(), &args, &user_home, now)?
    };
    let narrowing = stored.as_ref().is_some_and(|old| narrows(old, &next));
    next.save(&machine_dir)?;
    if args.json {
        println!("{}", serde_json::to_string_pretty(&next)?);
        return Ok(());
    }
    println!("Import scope: {}", next.describe());
    if narrowing {
        println!(
            "Sessions already uploaded stay on your Runtime Host; this only stops importing more."
        );
    } else if next.selected.is_some() {
        println!("Everything else on this computer stays local.");
    } else if !next.is_unrestricted() && next.projects.is_empty() {
        println!("Older sessions on this computer stay local and are never uploaded.");
        println!("Import history later with: longhouse machine scope --since all");
    }
    println!(
        "A running Machine Agent applies this within seconds and backfills anything newly in scope."
    );
    if let Some(note) = other_accounts_note(
        &find_other_accounts(&user_home)
            .into_iter()
            .filter(|account| !next.accounts.contains(account))
            .collect::<Vec<_>>(),
    ) {
        println!("{note}");
    }
    Ok(())
}

#[derive(serde::Deserialize)]
struct Ticks {
    projects: Vec<Tick>,
}

#[derive(serde::Deserialize)]
struct Tick {
    path: PathBuf,
    /// Whether the project's past sessions sync too.
    past: bool,
}

/// The scope for a set of ticked projects. One that already syncs from a date
/// keeps that date, so ticking another project does not leave a gap in it.
fn selection(
    input: impl std::io::Read,
    stored: Option<&ImportScope>,
    now: DateTime<Utc>,
) -> anyhow::Result<ImportScope> {
    let ticks: Ticks = serde_json::from_reader(input).context("read the chosen projects")?;
    let mut selected: Vec<SelectedProject> = Vec::new();
    for tick in ticks.projects {
        if !tick.path.is_absolute() {
            bail!("{} is not a full path", tick.path.display());
        }
        let path = tick.path.components().collect::<PathBuf>();
        if path.parent().is_none() {
            bail!("refusing to select the whole file system as a project");
        }
        let known = stored
            .and_then(|scope| scope.selected.as_ref())
            .and_then(|list| list.iter().find(|project| project.path == path));
        let since = match (tick.past, known) {
            (true, _) => None,
            (false, Some(project)) if project.since.is_some() => project.since,
            (false, _) => Some(now),
        };
        if !selected.iter().any(|project| project.path == path) {
            selected.push(SelectedProject { path, since });
        }
    }
    Ok(ImportScope::only(selected, now, "app"))
}

/// What to say about second accounts nobody turned on.
fn other_accounts_note(accounts: &[AccountHome]) -> Option<String> {
    let first = accounts.first()?;
    let folders = accounts
        .iter()
        .map(|account| format!("{} ({})", account.home.display(), account.provider))
        .collect::<Vec<_>>()
        .join(", ");
    Some(format!(
        "Other accounts on this computer are not imported: {folders}\n\
Turn one on: longhouse machine scope --account {}",
        first.home.display()
    ))
}

/// Apply flags to the stored scope. A dimension whose flag is absent keeps its
/// stored value; a machine with no stored scope starts from now.
fn scope_from_flags(
    stored: Option<&ImportScope>,
    args: &MachineScopeArgs,
    user_home: &Path,
    now: DateTime<Utc>,
) -> anyhow::Result<ImportScope> {
    // A date or a folder list replaces a choice by project; an account adds to it.
    let by_date = args.since.is_some() || !args.projects.is_empty() || args.no_projects;
    let mut next = stored
        .filter(|scope| !(by_date && scope.selected.is_some()))
        .cloned()
        .unwrap_or_else(|| ImportScope::starting(now, "cli"));
    if let Some(since) = &args.since {
        next.since = parse_since(since, now)?;
    }
    if args.no_projects {
        next.projects.clear();
    }
    if !args.projects.is_empty() {
        next.projects = canonical_projects(&args.projects)?;
    }
    if args.no_accounts {
        next.accounts.clear();
    }
    // Added, not replaced: "turn this one on" must not turn another off.
    for path in &args.accounts {
        let account = AccountHome::at(path, user_home)?;
        if !next.accounts.contains(&account) {
            next.accounts.push(account);
        }
    }
    if next.is_unrestricted() {
        if !args.projects.is_empty() {
            bail!(
                "--project narrows nothing while the scope is `all` (every session is imported). \
Pass --since now or --since DATE with it."
            );
        }
        next.projects.clear();
    }
    next.chosen_at = now;
    next.chosen_via = "cli".to_string();
    Ok(next)
}

fn canonical_projects(paths: &[PathBuf]) -> anyhow::Result<Vec<PathBuf>> {
    let mut projects: Vec<PathBuf> = Vec::new();
    for path in paths {
        let canonical = path
            .canonicalize()
            .with_context(|| format!("{} is not a folder that exists", path.display()))?;
        if !canonical.is_dir() {
            bail!("{} is not a folder", path.display());
        }
        if canonical.parent().is_none() {
            bail!("refusing to opt in the whole file system as a project");
        }
        if !projects.contains(&canonical) {
            projects.push(canonical);
        }
    }
    Ok(projects)
}

/// Whether `next` imports less than `old` would.
fn narrows(old: &ImportScope, next: &ImportScope) -> bool {
    if old
        .accounts
        .iter()
        .any(|account| !next.accounts.contains(account))
    {
        return true;
    }
    match (&old.selected, &next.selected) {
        (None, None) => {}
        (Some(_), None) => return false,
        (None, Some(_)) => return true,
        (Some(old), Some(next)) => {
            return old.iter().any(|project| {
                !next.iter().any(|kept| {
                    kept.path == project.path
                        && (kept.since.is_none()
                            || project.since.is_some_and(|since| kept.since <= Some(since)))
                })
            })
        }
    }
    match (old.since, next.since) {
        // Everything is the widest scope there is, whatever projects were listed.
        (_, None) => false,
        (None, Some(_)) => true,
        (Some(old_since), Some(next_since)) if next_since > old_since => true,
        _ => old
            .projects
            .iter()
            .any(|project| !next.projects.contains(project)),
    }
}

// ---------------------------------------------------------------------------
// Status
// ---------------------------------------------------------------------------

fn show(home: &Path, machine_dir: &Path, json: bool) -> anyhow::Result<()> {
    if json {
        return match run_engine_summary(home, true) {
            Some(raw) => {
                print!("{raw}");
                Ok(())
            }
            None => bail!("the paired longhouse-engine could not report the import scope"),
        };
    }
    // The paired engine states the scope in force, or the one it will settle
    // on when nothing was chosen, and what it covers here. Without it, say what
    // the file alone says.
    match run_engine_summary(home, false) {
        Some(text) => print!("{text}"),
        None => match ImportScope::load(machine_dir)? {
            Some(scope) => println!(
                "Import scope: {} (set by {})",
                scope.describe(),
                scope.chosen_via
            ),
            None => println!(
                "Import scope: not chosen yet; the Machine Agent decides when it first starts."
            ),
        },
    }
    println!(
        "Change it: longhouse machine scope --since now|all|DATE [--project PATH ...] [--account PATH ...]"
    );
    Ok(())
}

fn run_engine_summary(home: &Path, json: bool) -> Option<String> {
    let mut command = Command::new(crate::paired_engine_path().ok()?);
    command.args(["device", "import-scope"]);
    if json {
        command.arg("--json");
    }
    command.env("LONGHOUSE_HOME", home);
    let output = command.output().ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Counts of what this machine holds, from the paired engine. Best effort: a
/// missing engine only means the prompt cannot quote numbers.
fn engine_summary(home: &Path) -> Option<serde_json::Value> {
    serde_json::from_str(&run_engine_summary(home, true)?).ok()
}

// ---------------------------------------------------------------------------
// Prompt
// ---------------------------------------------------------------------------

fn prompt_for_scope(
    input: &mut impl BufRead,
    out: &mut impl Write,
    summary: Option<&serde_json::Value>,
    now: DateTime<Utc>,
) -> anyhow::Result<ImportScope> {
    // Everything found is older than the moment of choosing, so what "from now
    // on" leaves out is every session counted here.
    let existing = summary
        .map(|value| {
            let outside = value["total_outside_scope"].as_u64().unwrap_or(0);
            let inside = value["total_in_scope"].as_u64().unwrap_or(0);
            outside + inside
        })
        .filter(|count| *count > 0);
    writeln!(out)?;
    match existing {
        Some(count) => writeln!(
            out,
            "Longhouse found {count} coding-agent sessions already saved on this computer."
        )?,
        None => writeln!(
            out,
            "Longhouse can import coding-agent sessions saved on this computer."
        )?,
    }
    writeln!(
        out,
        "Newest sessions are imported first. A hosted workspace stops at its import limit, which leaves room for\n\
the sessions you start next; whatever did not fit stays on this computer. Old sessions can hold code and\n\
secrets from any project you ever ran an agent in.\n\
What should Longhouse import?\n\
  1) Nothing old: only sessions you start from now on\n\
  2) Everything on this computer, newest first\n\
  3) Nothing old, plus the full history of project folders you name\n\
  4) Sessions since a date"
    )?;
    let mut scope = ImportScope::starting(now, "prompt");
    // An answer that is not a choice is asked again; only ended input gives up.
    let choice = loop {
        let answer = ask(input, out, "Choice [1]: ")?;
        match answer.trim() {
            "" | "1" | "2" | "3" | "4" => break answer.trim().to_string(),
            other => writeln!(
                out,
                "  `{other}` is not one of the choices; type 1, 2, 3 or 4."
            )?,
        }
    };
    match choice.as_str() {
        "" | "1" => {}
        "2" => scope.since = None,
        "3" => {
            let mut folders: Vec<PathBuf> = Vec::new();
            loop {
                let folder = ask(input, out, "Project folder (blank to finish): ")?;
                let folder = folder.trim();
                if folder.is_empty() {
                    break;
                }
                let folder = expand_home(folder);
                match canonical_projects(&[folder]) {
                    Ok(added) => {
                        for project in added {
                            if !folders.contains(&project) {
                                folders.push(project);
                            }
                        }
                    }
                    Err(error) => writeln!(out, "  {error:#}")?,
                }
            }
            scope.projects = folders;
        }
        "4" => loop {
            let date = ask(input, out, "Import sessions since (YYYY-MM-DD): ")?;
            match parse_since(&date, now) {
                Ok(since @ Some(_)) => {
                    scope.since = since;
                    break;
                }
                Ok(None) => {
                    scope.since = None;
                    break;
                }
                Err(error) => writeln!(out, "  {error:#}")?,
            }
        },
        _ => unreachable!("the loop above only returns a listed choice"),
    }
    Ok(scope)
}

fn ask(input: &mut impl BufRead, out: &mut impl Write, question: &str) -> anyhow::Result<String> {
    write!(out, "{question}")?;
    out.flush()?;
    let mut line = String::new();
    if input.read_line(&mut line)? == 0 {
        bail!("input ended before a choice was made");
    }
    Ok(line)
}

fn expand_home(value: &str) -> PathBuf {
    match (value.strip_prefix("~/"), std::env::var_os("HOME")) {
        (Some(rest), Some(home)) => PathBuf::from(home).join(rest),
        _ => PathBuf::from(value),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn now() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-09-30T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc)
    }

    fn args() -> MachineScopeArgs {
        MachineScopeArgs {
            since: None,
            projects: Vec::new(),
            no_projects: false,
            accounts: Vec::new(),
            no_accounts: false,
            select: false,
            prompt: false,
            json: false,
            state_root: None,
        }
    }

    #[test]
    fn flags_choose_and_a_missing_flag_keeps_the_stored_dimension() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().canonicalize().unwrap();
        let mut first = args();
        first.since = Some("now".into());
        first.projects = vec![project.clone()];
        let scope = scope_from_flags(None, &first, Path::new("/nonexistent"), now()).unwrap();
        assert_eq!(scope.since, Some(now()));
        assert_eq!(scope.projects, vec![project.clone()]);

        // Only the date changes; the project stays.
        let mut later = args();
        later.since = Some("2026-01-01".into());
        let widened =
            scope_from_flags(Some(&scope), &later, Path::new("/nonexistent"), now()).unwrap();
        assert!(widened.since.unwrap() < now());
        assert_eq!(widened.projects, vec![project.clone()]);

        // `all` clears the project list: it would add nothing.
        let mut all = args();
        all.since = Some("all".into());
        let everything =
            scope_from_flags(Some(&widened), &all, Path::new("/nonexistent"), now()).unwrap();
        assert!(everything.is_unrestricted());
        assert!(everything.projects.is_empty());
    }

    #[test]
    fn a_project_without_a_time_bound_is_refused_and_a_typo_is_caught() {
        let mut all = args();
        all.since = Some("all".into());
        all.projects = vec![std::env::temp_dir()];
        assert!(scope_from_flags(None, &all, Path::new("/nonexistent"), now()).is_err());

        let mut typo = args();
        typo.projects = vec![PathBuf::from("/definitely/not/a/folder")];
        assert!(scope_from_flags(None, &typo, Path::new("/nonexistent"), now()).is_err());

        let mut root = args();
        root.projects = vec![PathBuf::from("/")];
        assert!(scope_from_flags(None, &root, Path::new("/nonexistent"), now()).is_err());
    }

    #[test]
    fn a_fresh_machine_with_only_a_project_starts_from_now() {
        let dir = tempfile::tempdir().unwrap();
        let mut only_project = args();
        only_project.projects = vec![dir.path().to_path_buf()];
        let scope =
            scope_from_flags(None, &only_project, Path::new("/nonexistent"), now()).unwrap();
        assert_eq!(scope.since, Some(now()));
        assert_eq!(scope.projects.len(), 1);
    }

    #[test]
    fn an_account_is_turned_on_by_name_and_kept_until_turned_off() {
        let dir = tempfile::tempdir().unwrap();
        let user_home = dir.path().canonicalize().unwrap();
        let work = user_home.join(".claude-work");
        std::fs::create_dir_all(work.join("projects")).unwrap();
        std::fs::write(work.join("settings.json"), "{}").unwrap();
        let mut on = args();
        on.accounts = vec![work.clone()];
        let stored = ImportScope::all("cli");
        let scope = scope_from_flags(Some(&stored), &on, &user_home, now()).unwrap();
        assert_eq!(scope.since, None, "the history choice stands");
        assert_eq!(scope.accounts.len(), 1);
        assert_eq!(scope.accounts[0].home, work);
        assert!(scope.describe().contains(".claude-work"));
        assert_ne!(scope.signature(), stored.signature());

        let mut later = args();
        later.since = Some("now".to_string());
        let kept = scope_from_flags(Some(&scope), &later, &user_home, now()).unwrap();
        assert_eq!(kept.accounts, scope.accounts);

        let team = user_home.join(".codex-team");
        std::fs::create_dir_all(team.join("sessions")).unwrap();
        std::fs::write(team.join("auth.json"), "{}").unwrap();
        let mut second = args();
        second.accounts = vec![team, work.clone()];
        let both = scope_from_flags(Some(&scope), &second, &user_home, now()).unwrap();
        assert_eq!(both.accounts.len(), 2, "turning one on keeps the other");
        assert!(!narrows(&scope, &both));

        let mut off = args();
        off.no_accounts = true;
        let closed = scope_from_flags(Some(&scope), &off, &user_home, now()).unwrap();
        assert!(closed.accounts.is_empty());
        assert!(narrows(&scope, &closed), "turning an account off narrows");
        assert!(!narrows(&closed, &scope));

        let mut wrong = args();
        wrong.accounts = vec![user_home.clone()];
        assert!(scope_from_flags(Some(&scope), &wrong, &user_home, now()).is_err());
        assert!(other_accounts_note(&[]).is_none());
        let note = other_accounts_note(&scope.accounts).unwrap();
        assert!(note.contains("not imported"), "{note}");
    }

    #[test]
    fn ticked_projects_replace_every_other_rule_and_keep_their_dates() {
        let earlier = now() - chrono::Duration::days(9);
        let stored = ImportScope::only(
            vec![SelectedProject {
                path: "/w/a".into(),
                since: Some(earlier),
            }],
            earlier,
            "app",
        );
        let json = br#"{"projects":[{"path":"/w/a/","past":false},{"path":"/w/b","past":true},{"path":"/w/c","past":false}]}"#;
        let next = selection(&json[..], Some(&stored), now()).unwrap();
        let chosen = next.selected.clone().unwrap();
        assert_eq!(
            chosen[0].since,
            Some(earlier),
            "no gap in a project already syncing"
        );
        assert_eq!(chosen[1].since, None);
        assert_eq!(chosen[2].since, Some(now()));
        assert!(!narrows(&stored, &next));
        assert!(narrows(&next, &stored));
        assert!(narrows(&ImportScope::all("cli"), &next));
        let none = selection(&br#"{"projects":[]}"#[..], None, now()).unwrap();
        assert_eq!(none.selected, Some(Vec::new()));
        for bad in [
            r#"{"projects":[{"path":"rel","past":true}]}"#,
            r#"{"projects":[{"path":"/","past":true}]}"#,
            "{}",
        ] {
            assert!(selection(bad.as_bytes(), None, now()).is_err(), "{bad}");
        }

        // Choosing by date again drops the ticks; turning on an account keeps them.
        let mut by_date = args();
        by_date.since = Some("now".into());
        let dated =
            scope_from_flags(Some(&next), &by_date, Path::new("/nonexistent"), now()).unwrap();
        assert!(dated.selected.is_none());
        let mut account = args();
        account.no_accounts = true;
        let kept =
            scope_from_flags(Some(&next), &account, Path::new("/nonexistent"), now()).unwrap();
        assert_eq!(kept.selected, next.selected);
    }

    #[test]
    fn narrowing_is_detected_and_widening_is_not() {
        let from_now = ImportScope::starting(now(), "cli");
        let all = ImportScope::all("cli");
        let earlier = ImportScope::starting(now() - chrono::Duration::days(30), "cli");
        assert!(narrows(&all, &from_now));
        assert!(narrows(&earlier, &from_now));
        assert!(!narrows(&from_now, &earlier));
        assert!(!narrows(&from_now, &all));
        // Widening to everything drops the project list; that is not narrowing.
        let with_project_only = ImportScope {
            projects: vec![PathBuf::from("/work/a")],
            ..from_now.clone()
        };
        assert!(!narrows(&with_project_only, &all));
        let with_project = ImportScope {
            projects: vec![PathBuf::from("/work/a")],
            ..from_now.clone()
        };
        assert!(
            narrows(&with_project, &from_now),
            "dropping a project narrows"
        );
        assert!(!narrows(&from_now, &with_project));
    }

    fn scripted(
        answers: &str,
        summary: Option<serde_json::Value>,
    ) -> (anyhow::Result<ImportScope>, String) {
        let mut out = Vec::new();
        let scope = prompt_for_scope(
            &mut std::io::Cursor::new(answers.as_bytes().to_vec()),
            &mut out,
            summary.as_ref(),
            now(),
        );
        (scope, String::from_utf8(out).unwrap())
    }

    #[test]
    fn the_default_answer_imports_nothing_old_and_says_what_is_there() {
        let summary = serde_json::json!({"total_in_scope": 0, "total_outside_scope": 1203});
        let (scope, shown) = scripted("\n", Some(summary));
        let scope = scope.unwrap();
        assert_eq!(scope.since, Some(now()));
        assert_eq!(scope.chosen_via, "prompt");
        assert!(shown.contains("1203 coding-agent sessions"), "{shown}");
        assert!(
            shown.contains("Newest sessions are imported first"),
            "{shown}"
        );
        assert!(shown.contains("stays on this computer"), "{shown}");
    }

    #[test]
    fn the_prompt_can_pick_projects_a_date_or_everything() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().canonicalize().unwrap();
        let (scope, _) = scripted(
            &format!("3\n{}\n/no/such/place\n\n", folder.display()),
            None,
        );
        let scope = scope.unwrap();
        assert_eq!(scope.since, Some(now()));
        assert_eq!(scope.projects, vec![folder]);

        let (scope, shown) = scripted("4\nlast tuesday\n2026-09-01\n", None);
        assert!(scope.unwrap().since.unwrap() < now());
        assert!(
            shown.contains("expected `now`"),
            "a bad date is explained and asked again: {shown}"
        );

        let (scope, _) = scripted("2\n", None);
        assert!(scope.unwrap().is_unrestricted());
    }

    #[test]
    fn the_prompt_refuses_an_unknown_choice_and_ended_input() {
        assert!(scripted("", None).0.is_err());
        let (scope, shown) = scripted("all\n1\n", None);
        assert_eq!(scope.unwrap().since, Some(now()));
        assert!(shown.contains("`all` is not one of the choices"), "{shown}");
    }
}
