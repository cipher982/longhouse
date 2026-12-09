//! Who macOS blames for what a provider does.
//!
//! macOS charges every privacy decision (App Management, Full Disk Access,
//! Documents, camera) to a process's *responsible* process. A child inherits
//! its parent's unless the spawn disclaims it. Terminals and IDEs disclaim, so
//! a Claude started in iTerm is charged to iTerm. The Machine Agent is started
//! by launchd and is responsible for itself, so without this module every
//! provider it launches, and everything that provider launches, is charged to
//! `longhouse-engine`. A Console session that opened Chrome put up "longhouse-engine
//! was prevented from modifying apps on your Mac" (Chrome touches its own
//! bundle on launch), and an ad-hoc signed dogfood engine loses any grant the
//! user gave it on the next rebuild.
//!
//! The fix: when a Longhouse process would otherwise be the one charged, launch
//! the provider through `<this binary> __exec-disclaimed -- <program> <args>`,
//! which replaces itself with the provider by `posix_spawn(POSIX_SPAWN_SETEXEC)`
//! with responsibility disclaimed. The pid, process group, fds, cwd and
//! environment are unchanged; only the responsible process becomes the
//! provider. Under a terminal (or anything that is not Longhouse) the provider
//! keeps inheriting, so the terminal's grants still apply.

use std::ffi::OsStr;

/// Hidden first argument that turns either Longhouse binary into the exec
/// trampoline. Checked before anything else in `main`.
pub const DISCLAIM_EXEC_ARG: &str = "__exec-disclaimed";

/// Run the trampoline and never return when this process was started as one.
/// Call first in `main`.
pub fn run_trampoline_if_requested() {
    let mut args = std::env::args_os();
    let _ = args.next();
    if args.next().as_deref() != Some(OsStr::new(DISCLAIM_EXEC_ARG)) {
        return;
    }
    if args.next().as_deref() != Some(OsStr::new("--")) {
        eprintln!("longhouse: {DISCLAIM_EXEC_ARG} expects `-- <program> [args]`");
        std::process::exit(127);
    }
    let argv: Vec<std::ffi::OsString> = args.collect();
    if argv.is_empty() {
        eprintln!("longhouse: {DISCLAIM_EXEC_ARG} expects a program");
        std::process::exit(127);
    }
    let error = exec_disclaimed(&argv);
    eprintln!(
        "longhouse: could not start {}: {error}",
        argv[0].to_string_lossy()
    );
    std::process::exit(127);
}

/// A `std::process::Command` for a provider: through the disclaiming trampoline
/// when a Longhouse process would otherwise be charged, else the program itself.
pub fn provider_command(program: impl AsRef<OsStr>) -> std::process::Command {
    // no managed identity: this only builds the command; every caller is a
    // launch site the identity check holds to applying the overlay itself.
    match trampoline_binary() {
        Some(binary) => {
            let mut command = std::process::Command::new(binary);
            command
                .arg(DISCLAIM_EXEC_ARG)
                .arg("--")
                .arg(program.as_ref());
            command
        }
        None => std::process::Command::new(program),
    }
}

/// [`provider_command`] for tokio.
pub fn tokio_provider_command(program: impl AsRef<OsStr>) -> tokio::process::Command {
    // no managed identity: as for provider_command, the caller applies it.
    match trampoline_binary() {
        Some(binary) => {
            let mut command = tokio::process::Command::new(binary);
            command
                .arg(DISCLAIM_EXEC_ARG)
                .arg("--")
                .arg(program.as_ref());
            command
        }
        None => tokio::process::Command::new(program),
    }
}

fn trampoline_binary() -> Option<std::path::PathBuf> {
    if !children_charged_to_longhouse() {
        return None;
    }
    std::env::current_exe().ok()
}

/// Whether a child spawned without disclaiming would be charged to a Longhouse
/// binary: this process's responsible process is one (the launchd-started
/// Machine Agent, a bridge it started, or the desktop app).
#[cfg(target_os = "macos")]
fn children_charged_to_longhouse() -> bool {
    use std::sync::OnceLock;
    static CHARGED: OnceLock<bool> = OnceLock::new();
    *CHARGED.get_or_init(|| {
        // SAFETY: getpid has no preconditions.
        let Some(responsible) = macos::responsible_pid(unsafe { libc::getpid() }) else {
            return false;
        };
        macos::pid_path(responsible)
            .and_then(|path| {
                path.file_name()
                    .map(|name| is_longhouse_binary_name(&name.to_string_lossy()))
            })
            .unwrap_or(false)
    })
}

#[cfg(not(target_os = "macos"))]
fn children_charged_to_longhouse() -> bool {
    false
}

/// `longhouse`, `longhouse-engine`, `Longhouse` (the app) and the ad-hoc test
/// harness names all start with it.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn is_longhouse_binary_name(name: &str) -> bool {
    name.to_ascii_lowercase().starts_with("longhouse")
}

/// Replace this process with `argv[0]` (looked up on `PATH`), disclaiming
/// responsibility on macOS. Returns only on failure.
fn exec_disclaimed(argv: &[std::ffi::OsString]) -> std::io::Error {
    #[cfg(target_os = "macos")]
    {
        macos::spawn_setexec_disclaimed(argv)
    }
    #[cfg(not(target_os = "macos"))]
    {
        use std::os::unix::process::CommandExt;
        std::process::Command::new(&argv[0]).args(&argv[1..]).exec()
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use std::ffi::{CString, OsString};
    use std::os::unix::ffi::OsStrExt;
    use std::path::PathBuf;

    // Exported by libquarantine (part of libSystem) and used by LLDB,
    // Chromium, iTerm2 and Homebrew, but private: Apple may drop them. Looked
    // up at run time, never linked, so a macOS without them still starts the
    // engine and launches providers the old way.
    type ResponsibleForPid = unsafe extern "C" fn(libc::pid_t) -> libc::pid_t;
    type SetDisclaim =
        unsafe extern "C" fn(*mut libc::posix_spawnattr_t, libc::c_int) -> libc::c_int;

    fn lookup(name: &std::ffi::CStr) -> Option<*mut libc::c_void> {
        // SAFETY: dlsym on RTLD_DEFAULT with a NUL-terminated name.
        let symbol = unsafe { libc::dlsym(libc::RTLD_DEFAULT, name.as_ptr()) };
        (!symbol.is_null()).then_some(symbol)
    }

    /// The process macOS charges `pid`'s privacy decisions to, if the private
    /// lookup exists.
    pub fn responsible_pid(pid: libc::pid_t) -> Option<libc::pid_t> {
        let symbol = lookup(c"responsibility_get_pid_responsible_for_pid")?;
        // SAFETY: the symbol has this signature on every macOS that ships it.
        let lookup: ResponsibleForPid = unsafe { std::mem::transmute(symbol) };
        let responsible = unsafe { lookup(pid) };
        (responsible > 0).then_some(responsible)
    }

    /// Mark `attr` to disclaim responsibility. False when the private call is
    /// missing or refuses; the caller then launches without it.
    fn set_disclaim(attr: &mut libc::posix_spawnattr_t) -> bool {
        let Some(symbol) = lookup(c"responsibility_spawnattrs_setdisclaim") else {
            return false;
        };
        // SAFETY: takes the attr by pointer (by value it returns EINVAL).
        let set: SetDisclaim = unsafe { std::mem::transmute(symbol) };
        unsafe { set(attr, 1) == 0 }
    }

    pub fn pid_path(pid: libc::pid_t) -> Option<PathBuf> {
        let mut buf = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
        // SAFETY: buf is writable for its full length.
        let len = unsafe { libc::proc_pidpath(pid, buf.as_mut_ptr().cast(), buf.len() as u32) };
        if len <= 0 {
            return None;
        }
        buf.truncate(len as usize);
        Some(PathBuf::from(std::ffi::OsStr::from_bytes(&buf)))
    }

    pub fn spawn_setexec_disclaimed(argv: &[OsString]) -> std::io::Error {
        let cstrings: Result<Vec<CString>, _> = argv
            .iter()
            .map(|arg| CString::new(arg.as_bytes()))
            .collect();
        let cstrings = match cstrings {
            Ok(cstrings) => cstrings,
            Err(error) => return std::io::Error::new(std::io::ErrorKind::InvalidInput, error),
        };
        let mut argv_ptrs: Vec<*mut libc::c_char> =
            cstrings.iter().map(|c| c.as_ptr() as *mut _).collect();
        argv_ptrs.push(std::ptr::null_mut());

        // SAFETY: the attr and sigset live on this stack frame for the call;
        // on success posix_spawn with SETEXEC does not return.
        unsafe {
            let mut attr: libc::posix_spawnattr_t = std::mem::zeroed();
            let rc = libc::posix_spawnattr_init(&mut attr);
            if rc != 0 {
                return std::io::Error::from_raw_os_error(rc);
            }
            // Rust's runtime ignores SIGPIPE and a std-spawned child gets it
            // back at its default; keep that for the provider.
            let mut defaults: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut defaults);
            libc::sigaddset(&mut defaults, libc::SIGPIPE);
            libc::posix_spawnattr_setsigdefault(&mut attr, &defaults);
            libc::posix_spawnattr_setflags(
                &mut attr,
                (libc::POSIX_SPAWN_SETEXEC | libc::POSIX_SPAWN_SETSIGDEF) as libc::c_short,
            );
            // Without it the provider still starts, charged as before.
            let _disclaimed = set_disclaim(&mut attr);
            let rc = libc::posix_spawnp(
                std::ptr::null_mut(),
                argv_ptrs[0],
                std::ptr::null(),
                &attr,
                argv_ptrs.as_ptr(),
                *libc::_NSGetEnviron(),
            );
            libc::posix_spawnattr_destroy(&mut attr);
            std::io::Error::from_raw_os_error(rc)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn longhouse_binaries_are_recognized() {
        assert!(is_longhouse_binary_name("longhouse-engine"));
        assert!(is_longhouse_binary_name("longhouse"));
        assert!(is_longhouse_binary_name("Longhouse"));
        assert!(!is_longhouse_binary_name("iTerm2"));
        assert!(!is_longhouse_binary_name("Terminal"));
        assert!(!is_longhouse_binary_name("zsh"));
    }

    #[test]
    fn outside_longhouse_the_program_runs_directly() {
        // A test run is charged to its terminal or CI runner; skip if a
        // Longhouse-managed session happens to run it.
        if children_charged_to_longhouse() {
            return;
        }
        let command = provider_command("claude");
        assert_eq!(command.get_program(), "claude");
        assert_eq!(command.get_args().count(), 0);
    }
}
