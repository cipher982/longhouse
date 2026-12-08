//! Closing the terminal that runs a Helm session ends the session.
//!
//! A self-host stranger run (v0.1.97, 2026-12-08) closed the terminal that ran
//! `longhouse codex` the way a closed Terminal window does: the process
//! holding the PTY master was SIGKILLed. The facade exited, but the Codex
//! bridge, its `codex app-server` and the app-server's Longhouse MCP server kept
//! running with no terminal and no owner, and outlived an uninstall.
//!
//! These tests run the real `longhouse` facade on a real PTY whose master is
//! held by a separate process, kill that holder with SIGKILL, and check that no
//! process of the session is left. The same sessions, left running, must not
//! outlive `longhouse uninstall` either. Only the parts that would need a real
//! provider are stood in for: the provider TUI is a script, and the bridge is a
//! detached `sleep` (as detached as the real one: its own session) that the
//! stub engine's `codex-bridge stop` ends.

#![cfg(unix)]

use std::fs;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

fn built_binary(name: &str) -> PathBuf {
    let mut path = std::env::current_exe().expect("test binary path");
    path.pop();
    if path.ends_with("deps") {
        path.pop();
    }
    let binary = path.join(name);
    assert!(
        binary.exists(),
        "{name} not built at {}; `make test-engine` builds it first",
        binary.display()
    );
    binary
}

fn write_script(path: &Path, body: &str) {
    fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn alive(pid: i32) -> bool {
    // A zombie still answers kill(0); only a process that can run counts.
    if unsafe { libc::kill(pid, 0) } != 0 {
        return false;
    }
    match fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(stat) => !stat
            .rsplit_once(") ")
            .is_some_and(|(_, rest)| rest.starts_with('Z')),
        Err(_) => true,
    }
}

fn wait_for<T>(timeout: Duration, mut probe: impl FnMut() -> Option<T>) -> Option<T> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(value) = probe() {
            return Some(value);
        }
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn read_pid(path: &Path) -> Option<i32> {
    fs::read_to_string(path).ok()?.trim().parse().ok()
}

/// Processes (on Linux) whose environment names this test's Longhouse home:
/// everything the session started, however it was detached.
fn processes_of(home: &Path) -> Vec<String> {
    let marker = format!("LONGHOUSE_HOME={}", home.display());
    let Ok(entries) = fs::read_dir("/proc") else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for entry in entries.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|v| v.parse::<i32>().ok())
        else {
            continue;
        };
        if !alive(pid) {
            continue;
        }
        let Ok(environ) = fs::read(entry.path().join("environ")) else {
            continue;
        };
        if environ
            .split(|byte| *byte == 0)
            .any(|entry| entry == marker.as_bytes())
        {
            let cmdline = fs::read(entry.path().join("cmdline")).unwrap_or_default();
            found.push(format!(
                "{pid} {}",
                String::from_utf8_lossy(&cmdline).replace('\0', " ")
            ));
        }
    }
    found
}

/// A terminal: a PTY whose master side is held by one separate process, the
/// way a terminal emulator holds it, and a session whose controlling terminal
/// is the slave side.
struct Terminal {
    holder: Child,
    leader: Child,
}

impl Terminal {
    /// Run `script` under `/bin/sh` as the session leader of a new terminal.
    fn run(script: &str, screen: &Path, env: &[(&str, &Path)], extra_env: &[(&str, &str)]) -> Self {
        let mut master = -1;
        let mut slave = -1;
        let rc = unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        assert_eq!(rc, 0, "openpty: {}", std::io::Error::last_os_error());
        for fd in [master, slave] {
            unsafe {
                libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
            }
        }
        let master = unsafe { OwnedFd::from_raw_fd(master) };
        let slave = unsafe { OwnedFd::from_raw_fd(slave) };

        // The terminal emulator: holds the master and drains what the session
        // writes, so nothing blocks on a full PTY buffer.
        let master_fd = master.as_raw_fd();
        let mut holder = Command::new("/bin/sh");
        holder
            .args(["-c", "exec cat <&3"])
            .stdin(Stdio::null())
            .stdout(fs::File::create(screen).expect("terminal screen file"))
            .stderr(Stdio::null());
        unsafe {
            holder.pre_exec(move || {
                // dup2 onto itself keeps FD_CLOEXEC, so clear it either way.
                if libc::dup2(master_fd, 3) < 0 || libc::fcntl(3, libc::F_SETFD, 0) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let holder = holder.spawn().expect("spawn terminal holder");

        let slave_fd = slave.as_raw_fd();
        let mut leader = Command::new("/bin/sh");
        leader.args(["-c", script]);
        for (key, value) in env {
            leader.env(key, value);
        }
        for (key, value) in extra_env {
            leader.env(key, value);
        }
        unsafe {
            leader.pre_exec(move || {
                if libc::setsid() < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                #[allow(clippy::useless_conversion)]
                if libc::ioctl(slave_fd, libc::TIOCSCTTY.into(), 0) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                for target in 0..=2 {
                    if libc::dup2(slave_fd, target) < 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                }
                Ok(())
            });
        }
        let leader = leader.spawn().expect("spawn terminal session");
        // Only the holder keeps the master open from here on.
        drop(master);
        drop(slave);
        Terminal { holder, leader }
    }

    /// Close the terminal the way a closed window does: SIGKILL its holder.
    fn close(&mut self) {
        unsafe {
            libc::kill(self.holder.id() as i32, libc::SIGKILL);
        }
        let _ = self.holder.wait();
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        let _ = self.holder.kill();
        let _ = self.holder.wait();
        let _ = self.leader.kill();
        let _ = self.leader.wait();
    }
}

/// Kills every recorded pid when the test ends, pass or fail.
struct Reaper(Vec<PathBuf>);

impl Drop for Reaper {
    fn drop(&mut self) {
        for path in &self.0 {
            if let Some(pid) = read_pid(path) {
                unsafe {
                    libc::kill(pid, libc::SIGKILL);
                }
            }
        }
    }
}

/// Stand in for the Codex bridge daemon's control socket. Answers a terminal
/// detach the way a bridge whose provider is still running does, and records
/// that it was asked.
fn serve_bridge_socket(socket: PathBuf, detached: PathBuf) {
    std::thread::spawn(move || {
        let _ = fs::remove_file(&socket);
        let Ok(listener) = UnixListener::bind(&socket) else {
            return;
        };
        for stream in listener.incoming().flatten() {
            let mut stream = stream;
            let mut request = Vec::new();
            let _ = stream.read_to_end(&mut request);
            let text = String::from_utf8_lossy(&request).into_owned();
            if text.contains("\"detach\"") {
                let _ = fs::write(&detached, &text);
                let _ = stream.write_all(br#"{"ok":true,"terminal":false}"#);
            } else {
                let _ = stream.write_all(br#"{"ok":true}"#);
            }
        }
    });
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Ending {
    /// SIGKILL the process holding the terminal's master side.
    CloseTerminal,
    /// Leave the session running and run `longhouse uninstall`.
    Uninstall,
}

/// Run `longhouse uninstall --purge --yes --local-only` against a scratch
/// install, and return what it printed.
fn uninstall(home: &Path, longhouse_home: &Path) -> String {
    let output = Command::new(built_binary("longhouse"))
        .args(["uninstall", "--purge", "--yes", "--local-only"])
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", home)
        .env("LONGHOUSE_HOME", longhouse_home)
        .env("CLAUDE_CONFIG_DIR", home.join(".claude"))
        .env("LONGHOUSE_MACOS_APP_INSTALL_DIR", home.join("Applications"))
        .stdin(Stdio::null())
        .output()
        .expect("run longhouse uninstall");
    let printed = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.status.success(), "uninstall failed:\n{printed}");
    eprintln!("uninstall printed:\n{printed}");
    printed
}

fn sleep_binary() -> PathBuf {
    ["/bin/sleep", "/usr/bin/sleep"]
        .into_iter()
        .map(PathBuf::from)
        .find(|path| path.exists())
        .expect("sleep")
}

fn end_codex_helm(session_leader_is_facade: bool, ending: Ending) {
    let root = tempfile::tempdir().unwrap();
    let home = root.path();
    let longhouse_home = home.join(".longhouse");
    let bridge_dir = longhouse_home.join("managed-local/codex-bridge");
    fs::create_dir_all(&bridge_dir).unwrap();
    let tui_pid = home.join("tui.pid");
    let bridge_pid = home.join("bridge.pid");
    let calls = home.join("engine-calls.log");
    let detached = home.join("detached.txt");
    let _reaper = Reaper(vec![tui_pid.clone(), bridge_pid.clone()]);

    // The bridge: a detached process, in its own session like the real
    // `setsid` daemon, so no terminal signal can reach it. Named like a
    // Longhouse binary, as the real `longhouse-engine codex-bridge run` is.
    let bridge_program = home.join("longhouse-engine-bridge-stand-in");
    std::os::unix::fs::symlink(sleep_binary(), &bridge_program).unwrap();
    let mut bridge = Command::new(&bridge_program);
    bridge
        .arg("600")
        .env("LONGHOUSE_HOME", &longhouse_home)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    unsafe {
        bridge.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    let bridge = bridge.spawn().unwrap();
    fs::write(&bridge_pid, bridge.id().to_string()).unwrap();
    std::mem::forget(bridge); // reaped by the stop or the Reaper

    // `longhouse-engine`: start records the bridge and its owner the way the
    // real bridge does and reports it; stop commits the stopped state the
    // facade reads back, then ends the bridge.
    let engine = home.join("stub-engine");
    write_script(
        &engine,
        &format!(
            r#"echo "$*" >> '{calls}'
session=""; reason=""; owner=0; verb="$1 $2"
while [ $# -gt 0 ]; do
  case "$1" in --session-id) session="$2"; shift;; --reason) reason="$2"; shift;; --owner-pid) owner="$2"; shift;; esac
  shift
done
state() {{
  cat > '{dir}'/"$session".json <<STATE
{{"schema_version":1,"session_id":"$session","cwd":"/tmp","codex_bin":"codex","ws_url":"ws://127.0.0.1:9/","thread_id":"thread-1","pid":$(cat '{bridge_pid}'),"owner_pid":$owner,"status":"$1","run_id":null,"stopped_at":null,"terminal_reason":"$reason","log_file":"/tmp/x.log","updated_at":"2026-12-08T00:00:00Z"}}
STATE
}}
if [ "$verb" = "codex-bridge start" ]; then
  state running
  echo '{{"ws_url":"ws://127.0.0.1:9/","ws_auth_token":"tok","thread_id":null}}'
  exit 0
fi
if [ "$verb" = "codex-bridge stop" ]; then
  owner=0
  state stopped
  rm -f '{dir}'/"$session".sock
  kill -9 "$(cat '{bridge_pid}')" 2>/dev/null
  exit 0
fi
exit 0"#,
            calls = calls.display(),
            dir = bridge_dir.display(),
            bridge_pid = bridge_pid.display(),
        ),
    );
    // The Codex TUI: waits on the terminal like the real one, and dies of the
    // hangup like any program that does not handle it.
    let codex = home.join("codex");
    write_script(
        &codex,
        &format!(
            "if [ \"$1\" = --version ]; then echo 'codex-cli 0.174.0'; exit 0; fi\necho $$ > '{}'\nexec sleep 600",
            tui_pid.display()
        ),
    );

    let facade = built_binary("longhouse");
    let launch = format!(
        "'{}' codex --cwd '{}' --url http://127.0.0.1:9 --token tok --codex-bin '{}'",
        facade.display(),
        home.display(),
        codex.display()
    );
    // A shell that runs the command as its child, as a terminal's shell does,
    // or the facade as the session leader itself.
    let script = if session_leader_is_facade {
        format!("exec {launch}")
    } else {
        format!("{launch}; true")
    };
    let screen = home.join("screen.txt");
    let mut terminal = Terminal::run(
        &script,
        &screen,
        &[
            ("LONGHOUSE_HOME", &longhouse_home),
            ("LONGHOUSE_ENGINE_BIN", &engine),
            ("HOME", home),
        ],
        &[],
    );

    let Some(tui) = wait_for(Duration::from_secs(20), || read_pid(&tui_pid)) else {
        panic!(
            "the Codex TUI never started; terminal:\n{}\nengine calls:\n{}",
            fs::read_to_string(&screen).unwrap_or_default(),
            fs::read_to_string(&calls).unwrap_or_default()
        );
    };
    let session_id = fs::read_to_string(&calls)
        .unwrap()
        .split_whitespace()
        .skip_while(|word| *word != "--session-id")
        .nth(1)
        .expect("bridge start named no session")
        .to_string();
    serve_bridge_socket(
        bridge_dir.join(format!("{session_id}.sock")),
        detached.clone(),
    );
    let bridge = read_pid(&bridge_pid).unwrap();
    assert!(alive(tui) && alive(bridge));

    let printed = match ending {
        Ending::CloseTerminal => {
            terminal.close();
            String::new()
        }
        Ending::Uninstall => uninstall(home, &longhouse_home),
    };

    let gone = wait_for(Duration::from_secs(20), || {
        (processes_of(&longhouse_home).is_empty() && !alive(tui) && !alive(bridge)).then_some(())
    });
    let calls = fs::read_to_string(&calls).unwrap();
    assert!(
        gone.is_some(),
        "the Helm session outlived its end: tui alive={}, bridge alive={}, processes={:?}, \
         engine calls:\n{calls}\ndetach requested: {}\nuninstall printed:\n{printed}",
        alive(tui),
        alive(bridge),
        processes_of(&longhouse_home),
        detached.exists()
    );
    if ending == Ending::Uninstall {
        for pid in [tui, bridge] {
            assert!(
                printed.contains(&format!("(pid {pid})")),
                "uninstall must say what it stopped (pid {pid}):\n{printed}"
            );
        }
        return;
    }
    assert!(
        calls.contains("codex-bridge stop") && calls.contains("--reason terminal_closed"),
        "the session must end as a closed terminal; engine calls:\n{calls}"
    );
    assert!(
        !detached.exists(),
        "a closed terminal must not be detached for a reattach nobody can make"
    );
    let state: serde_json::Value =
        serde_json::from_slice(&fs::read(bridge_dir.join(format!("{session_id}.json"))).unwrap())
            .unwrap();
    assert_eq!(state["terminal_reason"], "terminal_closed");
}

#[test]
fn closing_the_terminal_ends_a_codex_helm_session_run_from_a_shell() {
    end_codex_helm(false, Ending::CloseTerminal);
}

#[test]
fn closing_the_terminal_ends_a_codex_helm_session_whose_facade_leads_it() {
    end_codex_helm(true, Ending::CloseTerminal);
}

/// Run a Helm launcher of `longhouse-engine` on a terminal with a stand-in
/// provider that waits on the terminal, close the terminal, and require that
/// every process of the session is gone and the run ended as a closed terminal.
fn end_engine_helm(
    subcommand: &str,
    bin_flag: &str,
    env_prefix: &str,
    ending: Ending,
    expected_reason: Option<&str>,
) {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let home = root.join("home");
    let work = root.join("work");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&work).unwrap();
    let longhouse_home = home.join(".longhouse");
    let provider_pid = root.join("provider.pid");
    let _reaper = Reaper(vec![provider_pid.clone()]);
    let provider = root.join("provider");
    write_script(
        &provider,
        &format!(
            "case \"$1\" in --version|-v) echo '1.0.0'; exit 0;; esac\necho $$ > '{}'\nexec sleep 600",
            provider_pid.display()
        ),
    );

    let engine = built_binary("longhouse-engine");
    let script = format!(
        "exec '{}' {subcommand} launch --cwd '{}' {bin_flag} '{}'",
        engine.display(),
        work.display(),
        provider.display()
    );
    let screen = root.join("screen.txt");
    let url_env = format!("LONGHOUSE_{env_prefix}_HELM_URL");
    let token_env = format!("LONGHOUSE_{env_prefix}_HELM_TOKEN");
    let ready_env = format!("LONGHOUSE_{env_prefix}_READY_TIMEOUT_MS");
    let mut terminal = Terminal::run(
        &script,
        &screen,
        &[("LONGHOUSE_HOME", &longhouse_home), ("HOME", &home)],
        &[
            // Nothing listens here: registration degrades and the launch goes on.
            (url_env.as_str(), "http://127.0.0.1:1"),
            (token_env.as_str(), "test-token"),
            (ready_env.as_str(), "500"),
            ("TERM", "xterm"),
        ],
    );
    let Some(pid) = wait_for(Duration::from_secs(20), || read_pid(&provider_pid)) else {
        panic!(
            "the provider never started; terminal:\n{}",
            fs::read_to_string(&screen).unwrap_or_default()
        );
    };
    assert!(alive(pid));
    // Let the launcher settle into watching the provider.
    std::thread::sleep(Duration::from_millis(1500));

    let printed = match ending {
        Ending::CloseTerminal => {
            terminal.close();
            String::new()
        }
        Ending::Uninstall => uninstall(&home, &longhouse_home),
    };

    let gone = wait_for(Duration::from_secs(20), || {
        (processes_of(&longhouse_home).is_empty() && !alive(pid)).then_some(())
    });
    assert!(
        gone.is_some(),
        "the {subcommand} session outlived its end: provider alive={}, processes={:?}; \
         terminal:\n{}\nuninstall printed:\n{printed}",
        alive(pid),
        processes_of(&longhouse_home),
        fs::read_to_string(&screen).unwrap_or_default()
    );
    if ending == Ending::Uninstall {
        assert!(
            printed.contains(&format!("(pid {pid})")),
            "uninstall must say what it stopped (pid {pid}):\n{printed}"
        );
        return;
    }
    let state_dir = longhouse_home.join("managed-local").join(subcommand);
    let states: Vec<String> = fs::read_dir(&state_dir)
        .map(|entries| {
            entries
                .flatten()
                .map(|entry| entry.path())
                .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
                .map(|path| fs::read_to_string(path).unwrap_or_default())
                .collect()
        })
        .unwrap_or_default();
    if let Some(expected) = expected_reason {
        let [state] = states.as_slice() else {
            panic!("expected one {subcommand} run state, found {states:?}");
        };
        let state: serde_json::Value = serde_json::from_str(state).unwrap();
        assert_eq!(state["status"], "stopped", "{state}");
        // A closed terminal is how a person ends a session, not a crash.
        assert_eq!(state["terminal_state"], "session_ended", "{state}");
        assert_eq!(state["terminal_reason"], expected, "{state}");
    }
}

#[test]
fn closing_the_terminal_ends_an_omp_helm_session() {
    // The stand-in never loads the Longhouse extension, so the run has already
    // settled as aborted when the terminal closes; what matters is that OMP and
    // the launcher go with it.
    end_engine_helm("omp-helm", "--omp-bin", "OMP", Ending::CloseTerminal, None);
}

#[test]
fn closing_the_terminal_ends_a_pi_helm_session() {
    end_engine_helm(
        "pi-helm",
        "--pi-bin",
        "PI",
        Ending::CloseTerminal,
        Some("terminal_closed"),
    );
}

#[test]
fn uninstall_stops_a_live_codex_helm_session() {
    end_codex_helm(false, Ending::Uninstall);
}

#[test]
fn uninstall_stops_a_live_pi_helm_session() {
    end_engine_helm("pi-helm", "--pi-bin", "PI", Ending::Uninstall, None);
}
