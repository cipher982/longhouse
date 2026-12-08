//! One Machine Agent per Longhouse home.
//!
//! Two `longhouse-engine connect` processes on one home are one device to the
//! Runtime Host, so a steer could reach one and its follow-up the other. This
//! starts real daemons on a scratch home: a second start must exit naming the
//! running one, and a start after the first was SIGKILLed must take over.

#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

fn engine_binary() -> PathBuf {
    let mut path = std::env::current_exe().expect("test binary path");
    path.pop();
    if path.ends_with("deps") {
        path.pop();
    }
    let engine = path.join("longhouse-engine");
    assert!(
        engine.exists(),
        "engine binary not built at {}; `make test-engine` builds it first",
        engine.display()
    );
    engine
}

fn connect(home: &Path) -> Command {
    let mut command = Command::new(engine_binary());
    command
        .args([
            "connect",
            // Nothing listens here; the daemon keeps retrying, which is all
            // this test needs from it.
            "--url",
            "http://127.0.0.1:1",
            "--token",
            "zdt_test",
            "--machine-name",
            "single-instance-test",
            "--log-dir",
        ])
        .arg(home.join("logs"))
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", home)
        .env("LONGHOUSE_HOME", home.join(".longhouse"))
        .stdin(Stdio::null());
    command
}

struct Daemon(Child);

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn start(home: &Path) -> Daemon {
    let daemon = Daemon(
        connect(home)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("start connect"),
    );
    let lock = home.join(".longhouse/agent/machine-agent.lock");
    let deadline = Instant::now() + Duration::from_secs(20);
    while std::fs::read_to_string(&lock).unwrap_or_default().trim() != daemon.0.id().to_string() {
        assert!(Instant::now() < deadline, "the daemon never took the lock");
        std::thread::sleep(Duration::from_millis(20));
    }
    daemon
}

fn run_to_exit(home: &Path) -> Output {
    let mut child = connect(home)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start connect");
    let deadline = Instant::now() + Duration::from_secs(20);
    while child.try_wait().unwrap().is_none() {
        if Instant::now() > deadline {
            let _ = child.kill();
            let output = child.wait_with_output().unwrap();
            panic!(
                "a second Machine Agent on the same home kept running:\n{}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    child.wait_with_output().unwrap()
}

#[test]
fn a_second_machine_agent_on_one_home_exits_naming_the_first() {
    let home = tempfile::tempdir().unwrap();
    let first = start(home.path());

    let second = run_to_exit(home.path());
    let stderr = String::from_utf8_lossy(&second.stderr);
    assert!(!second.status.success(), "{stderr}");
    assert!(
        stderr.contains("another Machine Agent is already running")
            && stderr.contains(&format!("pid {}", first.0.id())),
        "the refusal must name the running agent:\n{stderr}"
    );
    // The first one is untouched.
    assert_eq!(unsafe { libc::kill(first.0.id() as i32, 0) }, 0);
}

#[test]
fn a_machine_agent_takes_over_from_one_that_was_killed() {
    let home = tempfile::tempdir().unwrap();
    let mut first = start(home.path());
    let first_pid = first.0.id();
    first.0.kill().unwrap();
    first.0.wait().unwrap();

    // Its pid is still in the lock file; the lock went with the process.
    let mut child = connect(home.path())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let lock = home.path().join(".longhouse/agent/machine-agent.lock");
    let deadline = Instant::now() + Duration::from_secs(20);
    while std::fs::read_to_string(&lock).unwrap_or_default().trim() != child.id().to_string() {
        assert!(
            child.try_wait().unwrap().is_none(),
            "the new agent exited instead of taking over"
        );
        assert!(
            Instant::now() < deadline,
            "the new agent never took the lock"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    let _ = child.kill();
    let output = child.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains(&format!("no longer running (pid {first_pid})")),
        "the takeover must be said:\n{stderr}"
    );
}
