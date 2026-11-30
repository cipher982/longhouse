//! A provider update must never take the user's terminal down.
//!
//! On 2026-11-30 OMP updated itself to 19.4.0, which refuses to load an
//! extension that imports a module OMP no longer ships. The Longhouse
//! extension did, so it never checked in, and the launcher killed OMP after
//! 30 seconds ("OMP did not report its native session identity and path").
//!
//! This drives the real `longhouse-engine omp-helm launch` in a pseudo-terminal
//! against a stand-in `omp` that never loads the extension and writes the
//! refusal to its log the way OMP does. The launcher must leave it running to
//! its own exit, settle the launch as aborted, and tell the user OMP's reason.

use std::fs;
use std::io::Read;
use std::os::fd::{FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

fn engine_binary() -> PathBuf {
    // target/<profile>/deps/<test binary> -> target/<profile>/longhouse-engine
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

/// An `omp` whose extension never checks in. It logs OMP's own refusal line
/// to `~/.omp/logs/omp.<day>.<pid>.log`, outlives the launcher's deadline, and
/// leaves a marker only if nothing killed it first.
fn write_fake_omp(dir: &Path) -> PathBuf {
    let path = dir.join("omp");
    let refusal = r#"{"level":"error","message":"Failed to load extension","path":"/x/longhouse-omp-helm.ts","error":"Failed to load extension: /x/longhouse-omp-helm.ts imports \"@oh-my-pi/pi-tui/prompt/custom-editor\", which omp no longer provides"}"#;
    fs::write(
        &path,
        format!(
            "#!/bin/sh\nmkdir -p \"$HOME/.omp/logs\"\nprintf '%s\\n' '{refusal}' > \"$HOME/.omp/logs/omp.2026-11-30.$$.log\"\nsleep 2\necho ran > \"$HOME/omp-ran-to-its-end\"\nexit 0\n"
        ),
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    path
}

fn open_pty() -> (OwnedFd, OwnedFd) {
    let (mut leader, mut follower) = (0, 0);
    let rc = unsafe {
        libc::openpty(
            &mut leader,
            &mut follower,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    assert_eq!(rc, 0, "openpty: {}", std::io::Error::last_os_error());
    unsafe { (OwnedFd::from_raw_fd(leader), OwnedFd::from_raw_fd(follower)) }
}

#[test]
fn omp_that_never_loads_the_extension_keeps_running_and_says_why() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    let work = root.path().join("work");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&work).unwrap();
    let omp = write_fake_omp(root.path());

    let (leader, follower) = open_pty();
    let started = Instant::now();
    let mut child = Command::new(engine_binary())
        .args(["omp-helm", "launch", "--cwd"])
        .arg(&work)
        .arg("--omp-bin")
        .arg(&omp)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", &home)
        .env("LONGHOUSE_HOME", home.join(".longhouse"))
        // Nothing listens here: registration degrades and the launch goes on.
        .env("LONGHOUSE_OMP_HELM_URL", "http://127.0.0.1:1")
        .env("LONGHOUSE_OMP_HELM_TOKEN", "test-token")
        .env("LONGHOUSE_OMP_READY_TIMEOUT_MS", "500")
        .env("TERM", "xterm")
        .stdin(Stdio::from(follower.try_clone().unwrap()))
        .stdout(Stdio::from(follower.try_clone().unwrap()))
        .stderr(Stdio::from(follower))
        .spawn()
        .expect("spawn the OMP Helm launcher");

    // Drain the terminal until the launcher and the stand-in have both closed it.
    let mut output = Vec::new();
    let mut reader = fs::File::from(leader);
    let mut buffer = [0u8; 4096];
    while let Ok(read) = reader.read(&mut buffer) {
        if read == 0 {
            break;
        }
        output.extend_from_slice(&buffer[..read]);
        assert!(started.elapsed() < Duration::from_secs(60), "launcher hung");
    }
    let status = child.wait().unwrap();
    let output = String::from_utf8_lossy(&output);

    assert!(
        home.join("omp-ran-to-its-end").exists(),
        "the launcher killed OMP; output:\n{output}"
    );
    assert_eq!(
        status.code(),
        Some(0),
        "OMP's own exit code; output:\n{output}"
    );
    assert!(
        output.contains("OMP did not load the Longhouse extension"),
        "no step-down notice; output:\n{output}"
    );
    assert!(
        output.contains("which omp no longer provides"),
        "OMP's logged reason is not shown; output:\n{output}"
    );

    let state_dir = home.join(".longhouse/managed-local/omp-helm");
    let state_file = fs::read_dir(&state_dir)
        .unwrap()
        .flatten()
        .map(|entry| entry.path())
        .find(|path| path.extension().is_some_and(|ext| ext == "json"))
        .expect("launch state file");
    let state: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(state_file).unwrap()).unwrap();
    // A stopped run with a terminal state: the daemon no longer holds OMP's
    // sessions for this launch, so Shadow records the transcript.
    assert_eq!(state["status"], "stopped");
    assert_eq!(state["terminal_state"], "launch_aborted");
    assert_eq!(state["terminal_reason"], "extension_not_loaded");
}
