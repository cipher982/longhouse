//! One terminal owns the local Runtime Host. The OS owns the Machine Agent
//! where it can. Otherwise the terminal owns both and reaps both on exit.
use crate::import_scope::{ImportScope, SelectedProject};
use anyhow::{bail, ensure, Context, Result};
use chrono::Utc;
use serde::Deserialize;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

#[derive(clap::Args)]
pub struct Args {
    /// Connect to an existing Longhouse instead of starting a local server.
    #[arg(long)]
    url: Option<String>,
    /// Allow unencrypted HTTP to a private LAN address.
    #[arg(long, requires = "url")]
    allow_insecure_http: bool,
    /// Choose projects again on a paired computer.
    #[arg(long)]
    choose: bool,
    /// Run sync in the terminal without installing a service.
    #[arg(long)]
    foreground: bool,
}

const LOCAL: &str = "http://127.0.0.1:8080";

#[derive(Deserialize)]
struct Inventory {
    projects: Vec<Project>,
    errors: u64,
    unplaced: u64,
}

#[derive(Deserialize)]
struct Project {
    path: PathBuf,
    sessions: u64,
    exists: bool,
}

fn choice(answer: &str, projects: &[Project]) -> Result<ImportScope> {
    let now = Utc::now();
    match answer.trim() {
        "all" => Ok(ImportScope::all("setup")),
        "new" => Ok(ImportScope::starting(now, "setup")),
        input => {
            let mut selected = Vec::new();
            for number in input.split(',') {
                let project = number
                    .trim()
                    .parse::<usize>()
                    .ok()
                    .and_then(|i| i.checked_sub(1))
                    .and_then(|i| projects.get(i))
                    .context("Enter project numbers separated by commas, all, or new.")?;
                ensure!(
                    project.path.is_absolute() && project.path.parent().is_some(),
                    "Invalid project path"
                );
                let entry = SelectedProject {
                    path: project.path.clone(),
                    since: None,
                };
                if !selected.contains(&entry) {
                    selected.push(entry);
                }
            }
            Ok(ImportScope::only(selected, now, "setup"))
        }
    }
}

fn choose_projects(engine: &Path, url: &str, paired: bool) -> Result<ImportScope> {
    let output = Command::new(engine).args(["device", "projects"]).output()?;
    ensure!(
        output.status.success(),
        "Could not list local projects. Run longhouse local-health for details."
    );
    let inventory: Inventory = serde_json::from_slice(&output.stdout)?;
    let projects = &inventory.projects;
    let count: u64 = projects.iter().map(|p| p.sessions).sum();
    println!("Found {count} sessions across {} projects.", projects.len());
    if paired {
        println!(
            "This changes future imports. Sessions already sent or queued stay on the server."
        );
    } else {
        println!("Setup has not sent any sessions.");
    }
    if inventory.errors > 0 || inventory.unplaced > 0 {
        println!(
            "{} sessions without a folder and {} scan errors are outside this list.",
            inventory.unplaced, inventory.errors
        );
    }
    prompt(projects, url, &mut io::stdin().lock(), &mut io::stdout())
}

fn prompt(
    projects: &[Project],
    url: &str,
    input: &mut impl io::BufRead,
    out: &mut impl Write,
) -> Result<ImportScope> {
    let mut shown = 0;
    let mut end = 10.min(projects.len());
    loop {
        for (i, project) in projects.iter().enumerate().take(end).skip(shown) {
            // A folder name from a transcript is untrusted terminal input.
            let plural = if project.sessions == 1 { "" } else { "s" };
            let missing = if project.exists {
                ""
            } else {
                " · history only, folder unavailable"
            };
            writeln!(
                out,
                "  {:>2}  {:?}  ({} session{plural}){missing}",
                i + 1,
                project.path,
                project.sessions
            )?;
        }
        shown = end;
        if shown < projects.len() {
            writeln!(out, "Type more to see the next projects.")?;
        }
        writeln!(
            out,
            "Sync to {url}. Transcripts can contain code and secrets."
        )?;
        if shown > 0 {
            writeln!(
                out,
                "  Numbers separated by commas   Only those projects, past and future"
            )?;
        }
        writeln!(out, "  all   Every project, past and future")?;
        writeln!(
            out,
            "  new   Only sessions started from now on, in every project"
        )?;
        write!(out, "Projects, all, new or quit: ")?;
        out.flush()?;
        let mut line = String::new();
        ensure!(
            input.read_line(&mut line)? != 0 && line.trim() != "quit",
            "Setup cancelled"
        );
        if line.trim() == "more" && shown < projects.len() {
            end = (shown + 10).min(projects.len());
            continue;
        }
        match choice(&line, &projects[..shown]) {
            Ok(scope) => return Ok(scope),
            Err(err) => writeln!(out, "{err}")?,
        }
    }
}

struct OwnedChild(Child);

impl OwnedChild {
    fn start(command: &mut Command) -> Result<Self> {
        // The parent receives terminal signals and stops sync before the local server.
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }
        Ok(Self(command.stdin(Stdio::null()).spawn()?))
    }

    fn check(&mut self, name: &str) -> Result<()> {
        if let Some(status) = self.0.try_wait()? {
            bail!("{name} stopped ({status}). Check the messages above, then run setup again.");
        }
        Ok(())
    }
}

impl Drop for OwnedChild {
    fn drop(&mut self) {
        if let Ok(None) = self.0.try_wait() {
            #[cfg(unix)]
            {
                // Give the agent a chance to flush and release its lock before the server stops.
                unsafe {
                    libc::kill(self.0.id() as libc::pid_t, libc::SIGTERM);
                }
                for _ in 0..30 {
                    if let Ok(Some(_)) = self.0.try_wait() {
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

fn local_server(home: &Path, stop: &AtomicUsize) -> Result<OwnedChild> {
    let server = PathBuf::from(std::env::var_os("HOME").context("HOME not set")?)
        .join(".local/bin/longhouse-server");
    ensure!(
        server.is_file(),
        "Install the full Longhouse package to start a local server."
    );
    std::net::TcpListener::bind("127.0.0.1:8080")
        .context("Port 8080 is busy. If Longhouse is already running, use longhouse setup --url http://127.0.0.1:8080")?;
    let data = home.join("data");
    let hash_file = data.join("setup-password-hash");
    if !hash_file.try_exists()? {
        ensure!(!data.join("longhouse.db").try_exists()?, "An existing server owns this data. Start it with its original configuration and use longhouse setup --url {LOCAL}");
        println!("Choose a password for signing in to this local server.");
        let output = Command::new(&server)
            .arg("hash-password")
            .stdin(Stdio::inherit())
            .stderr(Stdio::inherit())
            .output()?;
        ensure!(output.status.success(), "Could not set the password");
        let hash = std::str::from_utf8(&output.stdout)?.trim();
        ensure!(hash.starts_with("pbkdf2_sha256$"), "Invalid password hash");
        crate::write_private_text(&hash_file, hash)?;
    }
    let hash = std::fs::read_to_string(&hash_file)?;
    ensure!(
        hash.starts_with("pbkdf2_sha256$"),
        "Invalid local password hash"
    );
    let mut child = OwnedChild::start(
        Command::new(server)
            .args(["serve", "--bind", "127.0.0.1:8080"])
            .env_clear()
            .env("PATH", std::env::var_os("PATH").context("PATH not set")?)
            .env("HOME", std::env::var_os("HOME").context("HOME not set")?)
            .env("LONGHOUSE_DATA_DIR", data)
            .env("LONGHOUSE_PASSWORD_HASH", hash)
            .env("RUST_LOG", "warn"),
    )?;
    let runtime = tokio::runtime::Runtime::new()?;
    let client = crate::runtime_http::client_builder()
        .no_proxy()
        .timeout(Duration::from_secs(2))
        .build()?;
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(60) && stop.load(Ordering::Relaxed) == 0 {
        child.check("Local server")?;
        if runtime
            .block_on(async { client.get(format!("{LOCAL}/api/health")).send().await })
            .is_ok_and(|r| r.status().is_success())
        {
            child.check("Local server")?;
            println!(
                "Local server ready at {LOCAL}. Keep this terminal open. Ctrl-C stops the server."
            );
            return Ok(child);
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    bail!("Local server did not become ready at {LOCAL}")
}

fn has_service_manager() -> bool {
    cfg!(target_os = "macos")
        || (cfg!(target_os = "linux")
            && Path::new("/run/systemd/system").is_dir()
            && Command::new("systemctl")
                .args(["--user", "show-environment"])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|s| s.success()))
}

fn start_agent(engine: &Path, foreground: bool, stop: &AtomicUsize) -> Result<Option<OwnedChild>> {
    if foreground || !has_service_manager() {
        println!(
            "Starting sync here without a background service. Closing this terminal stops sync."
        );
        return Ok(Some(OwnedChild::start(
            Command::new(engine).arg("connect").env("RUST_LOG", "warn"),
        )?));
    }
    println!("Starting background sync…");
    let output = Command::new(engine)
        .args(["device", "repair", "--repair-service", "--json"])
        .stderr(Stdio::inherit())
        .output()?;
    ensure!(stop.load(Ordering::Relaxed) == 0, "Setup cancelled");
    ensure!(
        output.status.success(),
        "Could not start sync. Run longhouse local-health for details."
    );
    let report: serde_json::Value = serde_json::from_slice(&output.stdout)?;
    println!("{}", service_status(&report)?);
    Ok(None)
}

fn service_status(report: &serde_json::Value) -> Result<&'static str> {
    match report["state"].as_str() {
        Some("service_recovered") => Ok("Machine Agent is running. Check the timeline for import progress."),
        Some("recovery_pending") => Ok("Still waiting for the Machine Agent. Check the timeline or run longhouse local-health in another terminal."),
        _ => bail!("{}. Check longhouse local-health before retrying.", report["headline"].as_str().unwrap_or("Could not verify background sync")),
    }
}

pub fn run(args: Args) -> Result<()> {
    let local = args.url.is_none();
    let home = crate::longhouse_home()?;
    let machine = home.join("machine");
    let engine = crate::paired_engine_path()?;
    let (base, _) = crate::resolve_runtime_url(
        Some(args.url.unwrap_or_else(|| LOCAL.to_string())),
        None,
        args.allow_insecure_http,
        &machine,
    )?;
    let parsed = reqwest::Url::parse(&base)?;
    ensure!(
        parsed.username().is_empty()
            && parsed.password().is_none()
            && parsed.path() == "/"
            && parsed.query().is_none()
            && parsed.fragment().is_none()
            && !base.chars().any(char::is_control),
        "Use the Longhouse server address without a path or credentials."
    );
    std::fs::create_dir_all(&machine)?;
    let lock = std::fs::File::options()
        .write(true)
        .create(true)
        .truncate(false)
        .open(machine.join("setup.lock"))?;
    lock.try_lock().context("Another setup is running")?;
    let known = crate::machine_uninstall::stored_runtime_url(&machine);
    let paired = crate::machine_uninstall::stored_token(&machine).is_some();
    ensure!(!paired || known.as_deref() == Some(&base), "This computer is already paired. Use its current address with --url or disconnect it first with longhouse auth --clear.");
    ensure!(
        !local || std::env::var_os("LONGHOUSE_DEVICE_TOKEN").is_none(),
        "Unset LONGHOUSE_DEVICE_TOKEN before starting a local server."
    );
    ensure!(
        crate::interactive_stdio(),
        "Run longhouse setup in a terminal to choose what to sync."
    );
    let previous = if paired {
        ImportScope::load(&machine)?
    } else {
        None
    };
    let choice = if previous.is_some() && !args.choose {
        println!("Keeping your sync choice for {base}. Use --choose to change it or longhouse machine scope to inspect it.");
        None
    } else {
        let accounts = previous.map(|scope| scope.accounts).unwrap_or_default();
        if !accounts.is_empty() {
            println!(
                "Your additional accounts stay enabled. The project choice applies to them too."
            );
        }
        let mut next = choose_projects(&engine, &base, paired)?;
        if paired {
            // The existing service can reconnect as soon as the local server starts.
            // Changing projects on this pairing must not turn off its other accounts.
            next.accounts = accounts;
            next.save(&machine)?;
            println!("Saved your sync choice.");
        }
        Some(next)
    };
    let stop = crate::install_signal_flag()?;
    let mut server = if local {
        Some(local_server(&home, &stop)?)
    } else {
        None
    };
    if !paired {
        crate::authenticate(
            crate::AuthArgs {
                url: Some(base.clone()),
                token_env: "LONGHOUSE_DEVICE_TOKEN".into(),
                browser: true,
                clear: false,
                local_only: false,
                device: None,
                allow_insecure_http: args.allow_insecure_http,
            },
            Some(&stop),
            choice.as_ref(),
        )?;
        println!("Saved your sync choice.");
    }
    ensure!(stop.load(Ordering::Relaxed) == 0, "Setup cancelled");
    let mut agent = start_agent(&engine, args.foreground, &stop)?;
    if paired || std::env::var_os("LONGHOUSE_DEVICE_TOKEN").is_some() {
        let timeline = format!("{base}/timeline?setup=1");
        println!("Open {timeline}");
        if crate::browser_unavailable_reason(|key| std::env::var_os(key)).is_none() {
            let _ = crate::spawn_browser_opener(crate::BROWSER_OPENER, &timeline);
        }
    }
    while (agent.is_some() || server.is_some()) && stop.load(Ordering::Relaxed) == 0 {
        if let Some(child) = &mut agent {
            child.check("Sync").context("Only one Machine Agent can run at a time. If you already use background sync, run setup without --foreground.")?;
        }
        if let Some(child) = &mut server {
            child.check("Local server")?;
        }
        std::thread::sleep(Duration::from_millis(300));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    // Fixture folders must not sit inside a repository, or `project_key` names
    // the repository instead. CI mounts this checkout at `/work`.
    const ROOT: &str = "/nonexistent";

    #[test]
    fn only_selected_projects_include_past_and_future_sessions() {
        let projects = ["garden", "private"].map(|name| Project {
            path: PathBuf::from(ROOT).join(name),
            sessions: 4,
            exists: true,
        });
        let scope = choice("1, 1", &projects).unwrap();
        assert!(scope.admits_folder(Some(&format!("{ROOT}/garden"))));
        assert!(!scope.admits_folder(Some(&format!("{ROOT}/private"))));
        assert!(!scope.admits_folder(Some(&format!("{ROOT}/unknown"))));
        assert!(!scope.admits_folder(None));
        assert_eq!(scope.selected.unwrap().len(), 1);
    }

    #[test]
    fn page_must_be_shown_before_a_number_can_select_it() {
        let projects: Vec<_> = (1..=11)
            .map(|i| Project {
                path: format!("{ROOT}/{i}").into(),
                sessions: 1,
                exists: true,
            })
            .collect();
        let mut output = Vec::new();
        let picked = prompt(
            &projects,
            LOCAL,
            &mut &b"11\n11\nmore\n11\n"[..],
            &mut output,
        )
        .unwrap();
        let shown = String::from_utf8(output).unwrap();
        assert_eq!(shown.matches("Enter project numbers").count(), 2);
        assert!(picked.admits_folder(Some(&format!("{ROOT}/11"))));
    }

    #[test]
    fn pending_service_keeps_the_server_alive_without_claiming_success() {
        assert!(
            service_status(&serde_json::json!({"state":"recovery_pending"}))
                .unwrap()
                .contains("waiting")
        );
        assert!(service_status(&serde_json::json!({"state":"failed"})).is_err());
        assert!(service_status(&serde_json::json!({})).is_err());
    }

    #[test]
    fn no_implicit_consent_or_partial_selection() {
        let projects = [Project {
            path: format!("{ROOT}/a").into(),
            sessions: 2,
            exists: true,
        }];
        for input in ["", " ", "0", "1,2", "1,", "-1", "1,x", "quit", "ALL"] {
            assert!(choice(input, &projects).is_err());
        }
        assert!(choice("all", &projects).unwrap().is_unrestricted());
        assert!(choice("new", &projects).unwrap().since.is_some());
    }
}
