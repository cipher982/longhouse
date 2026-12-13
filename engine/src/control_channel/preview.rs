//! Click-to-read transcript files. Walk from a trusted directory descriptor so
//! replacing a parent with a symlink during a read cannot escape the workspace.
use std::fs::File;
use std::io::Read;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path};

const LIMIT: u64 = 512 * 1024;

fn read(home: &Path, cwd: &Path, path: &str) -> Option<Vec<u8>> {
    let target = if let Some(rest) = path.strip_prefix("~/") {
        home.join(rest)
    } else {
        cwd.join(path)
    };
    let relative = target.strip_prefix(home).ok()?;
    let project = cwd.strip_prefix(home.join("git")).ok();
    let in_project =
        project.is_some_and(|p| p.components().next().is_some()) && target.starts_with(cwd);
    if !(relative.starts_with("Drop") || in_project) {
        return None;
    }
    let ext = target.extension()?.to_str()?.to_ascii_lowercase();
    if !matches!(
        ext.as_str(),
        "png"
            | "jpg"
            | "jpeg"
            | "gif"
            | "webp"
            | "pdf"
            | "zip"
            | "csv"
            | "md"
            | "txt"
            | "rs"
            | "py"
            | "ts"
            | "tsx"
            | "js"
            | "jsx"
            | "swift"
            | "go"
            | "java"
            | "cpp"
            | "c"
            | "h"
            | "css"
            | "html"
            | "sh"
            | "sql"
            | "rb"
    ) {
        return None;
    }
    let mut file = File::open(home).ok()?;
    let mut parts = relative.components().peekable();
    while let Some(part) = parts.next() {
        let Component::Normal(name) = part else {
            return None;
        };
        let name = name.to_str()?;
        let lower = name.to_ascii_lowercase();
        if name.starts_with('.')
            || ["credential", "secret", "token", "password", "private_key"]
                .iter()
                .any(|key| lower.contains(key))
        {
            return None;
        }
        let name = std::ffi::CString::new(name).ok()?;
        let mut flags = libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK;
        if parts.peek().is_some() {
            flags |= libc::O_DIRECTORY;
        }
        // SAFETY: live directory fd and NUL-terminated single component.
        let fd = unsafe { libc::openat(file.as_raw_fd(), name.as_ptr(), flags) };
        if fd < 0 {
            return None;
        }
        // SAFETY: openat returned a new owned descriptor.
        file = unsafe { File::from_raw_fd(fd) };
    }
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.nlink() != 1 || meta.len() > LIMIT {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(LIMIT + 1).read_to_end(&mut bytes).ok()?;
    (bytes.len() as u64 <= LIMIT).then_some(bytes)
}

pub(super) async fn preview(
    payload: serde_json::Value,
    session: String,
    config: &crate::config::ShipperConfig,
) -> Result<serde_json::Value, super::CommandError> {
    use base64::Engine as _;
    let db = crate::state::db::resolve_db_path(config.db_path.as_deref()).ok();
    tokio::task::spawn_blocking(move || {
        static BUSY: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _guard = BUSY.try_lock().ok()?;
        let home = std::env::var_os("HOME")?;
        let home = Path::new(&home);
        let path = payload["path"].as_str()?;
        if path.len() > 4096 {
            return None;
        }
        let conn =
            rusqlite::Connection::open_with_flags(db?, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
                .ok()?;
        let cwd = crate::state::preview_links::authorized_cwd(&conn, home, &session, path);
        let bytes = cwd.and_then(|cwd| read(home, Path::new(&cwd), path));
        tracing::info!(session_id=%session, allowed=bytes.is_some(),"Session file preview");
        let bytes = bytes?;
        let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);
        Some(serde_json::json!({"preview_base64":encoded}))
    })
    .await
    .ok()
    .flatten()
    .ok_or_else(|| {
        super::CommandError::command_failed(anyhow::anyhow!(
            "File unavailable or outside preview limits"
        ))
    })
}

#[test]
fn preview_scope() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let cwd = home.join("git/demo");
    std::fs::create_dir_all(&cwd).unwrap();
    std::fs::create_dir(home.join("Drop")).unwrap();
    std::fs::write(home.join("Drop/example.png"), b"image").unwrap();
    std::fs::write(cwd.join("demo.md"), b"ok").unwrap();
    assert_eq!(read(home, &cwd, "demo.md").unwrap(), b"ok");
    assert_eq!(read(home, &cwd, "~/Drop/example.png").unwrap(), b"image");
    std::os::unix::fs::symlink(home.join("Drop"), cwd.join("escape")).unwrap();
    for name in [
        "escape/example.png",
        "../../Drop/example.png",
        "/etc/passwd",
        "../demo/demo.md",
    ] {
        assert!(read(home, &cwd, name).is_none())
    }
    std::fs::write(home.join("outside.md"), b"no").unwrap();
    std::fs::hard_link(home.join("outside.md"), cwd.join("alias.md")).unwrap();
    assert!(read(home, &cwd, "alias.md").is_none());
    assert!(read(home, &cwd, home.join("outside.md").to_str().unwrap()).is_none());
    for name in [".env.txt", "credentials.txt", "oversize.md"] {
        std::fs::write(
            cwd.join(name),
            if name == "oversize.md" {
                vec![0; LIMIT as usize + 1]
            } else {
                vec![1]
            },
        )
        .unwrap();
        assert!(read(home, &cwd, name).is_none());
    }
}
