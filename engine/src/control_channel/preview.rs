//! Click-to-read transcript files. Walk from a trusted directory descriptor so
//! replacing a parent with a symlink during a read cannot escape the workspace.
use std::collections::HashMap;
use std::fs::File;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::FileExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};
use uuid::Uuid;

pub(super) const MAX_TRANSFERS: usize = 8;
const LIMIT: u64 = 256 * 1024 * 1024;
const CHUNK: u64 = 512 * 1024;
const TTL: Duration = Duration::from_secs(45);

fn open(home: &Path, cwd: &Path, path: &str) -> Option<File> {
    let target = if let Some(rest) = path.strip_prefix("~/") {
        home.join(rest)
    } else {
        cwd.join(path)
    };
    let relative = target.strip_prefix(home).ok()?;
    let project = cwd.strip_prefix(home).ok();
    let in_project =
        project.is_some_and(|p| p.components().next().is_some()) && target.starts_with(cwd);
    if !(relative.starts_with("Drop") || in_project) {
        return None;
    }
    if matches!(
        target
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase()
            .as_str(),
        "key"
            | "pem"
            | "p12"
            | "pfx"
            | "jks"
            | "kdbx"
            | "env"
            | "keystore"
            | "ppk"
            | "gpg"
            | "asc"
            | "der"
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
            || matches!(
                lower.as_str(),
                "library" | "appdata" | "id_rsa" | "id_ed25519" | "id_dsa" | "id_ecdsa"
            )
            || lower.starts_with("id_rsa.")
            || lower.starts_with("id_ed25519.")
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
    Some(file)
}

// The descriptor stays on this authenticated socket. A pull reads at most
// one block, even if the browser goes away during a large transfer.
struct Transfer {
    file: File,
    session: String,
    size: u64,
    modified: SystemTime,
    touched: Instant,
}

impl Transfer {
    fn block(&self, id: Uuid, offset: u64) -> Option<Vec<u8>> {
        if offset > self.size || !offset.is_multiple_of(CHUNK) {
            return None;
        }
        let len = (self.size - offset).min(CHUNK) as usize;
        // UUID (16 bytes), total length (u64 big endian), then raw bytes.
        let mut out = vec![0; 24 + len];
        out[..16].copy_from_slice(id.as_bytes());
        out[16..24].copy_from_slice(&self.size.to_be_bytes());
        self.file.read_exact_at(&mut out[24..], offset).ok()?;
        let meta = self.file.metadata().ok()?;
        (meta.len() == self.size && meta.nlink() == 1 && meta.modified().ok()? == self.modified)
            .then_some(out)
    }
}

#[derive(Clone, Default)]
pub(super) struct Transfers(Arc<Mutex<HashMap<Uuid, Arc<Transfer>>>>);

impl Transfers {
    pub(super) fn expire(&self) {
        if let Ok(mut items) = self.0.lock() {
            items.retain(|_, f| f.touched.elapsed() < TTL);
        }
    }

    pub(super) fn pull(&self, frame: &serde_json::Value, db: &Path) -> Option<Vec<u8>> {
        let id = Uuid::parse_str(frame["command_id"].as_str()?).ok()?;
        let session = frame["session_id"].as_str()?;
        Uuid::parse_str(session).ok()?;
        let payload = &frame["payload"];
        if let Some(ticket) = payload.get("transfer") {
            let ticket = Uuid::parse_str(ticket.as_str()?).ok()?;
            let mut items = self.0.lock().ok()?;
            let file = items.get_mut(&ticket)?;
            if file.session != session || file.touched.elapsed() >= TTL {
                return None;
            }
            if payload["close"] == true {
                items.remove(&ticket);
                let mut out = vec![0; 24];
                out[..16].copy_from_slice(id.as_bytes());
                return Some(out);
            }
            if let Some(file) = Arc::get_mut(file) {
                file.touched = Instant::now();
            }
            let file = file.clone();
            drop(items);
            return file.block(id, payload["offset"].as_u64()?);
        }
        let home = std::env::var_os("HOME")?;
        let home = Path::new(&home);
        let path = payload["path"].as_str()?;
        if path.len() > 4096 {
            return None;
        }
        let conn =
            rusqlite::Connection::open_with_flags(db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
                .ok()?;
        let cwd = crate::state::preview_links::authorized_cwd(&conn, home, session, path);
        let file = cwd.and_then(|cwd| open(home, Path::new(&cwd), path));
        tracing::info!(session_id=%session,allowed=file.is_some(),"Session file transfer");
        let file = file?;
        let meta = file.metadata().ok()?;
        let file = Transfer {
            file,
            session: session.to_owned(),
            size: meta.len(),
            modified: meta.modified().ok()?,
            touched: Instant::now(),
        };
        let first = file.block(id, 0)?;
        if file.size > CHUNK {
            let mut items = self.0.lock().ok()?;
            if items.len() >= MAX_TRANSFERS || items.contains_key(&id) {
                return None;
            }
            items.insert(id, Arc::new(file));
        }
        Some(first)
    }
}

#[test]
fn preview_scope() {
    fn read(home: &Path, cwd: &Path, path: &str) -> Option<Vec<u8>> {
        use std::io::Read;
        let mut bytes = Vec::new();
        open(home, cwd, path)?.read_to_end(&mut bytes).ok()?;
        Some(bytes)
    }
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
    let other = home.join("Code/demo");
    std::fs::create_dir_all(&other).unwrap();
    for name in ["report.pptx", "page.html", "model.unknown", "Makefile"] {
        std::fs::write(other.join(name), b"ok").unwrap();
        assert!(open(home, &other, name).is_some());
        assert!(open(home, home, other.join(name).to_str().unwrap()).is_none());
    }
    File::create(cwd.join("huge"))
        .unwrap()
        .set_len(LIMIT + 1)
        .unwrap();
    assert!(open(home, &cwd, "huge").is_none());
    for name in [
        ".env.txt",
        "credentials.txt",
        "private.pem",
        "id_rsa",
        "bundle.p12",
    ] {
        std::fs::write(cwd.join(name), b"no").unwrap();
        assert!(open(home, &cwd, name).is_none());
    }
}

#[test]
fn preview_binary_transfer() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("example.pptx");
    let data = vec![42; CHUNK as usize * 3 + 97];
    std::fs::write(&path, &data).unwrap();
    let file = File::open(&path).unwrap();
    let modified = file.metadata().unwrap().modified().unwrap();
    let f = Transfer {
        file,
        session: String::new(),
        size: data.len() as u64,
        modified,
        touched: Instant::now(),
    };
    let mut received = Vec::new();
    let id = Uuid::new_v4();
    for offset in (0..data.len()).step_by(CHUNK as usize) {
        let frame = f.block(id, offset as u64).unwrap();
        assert_eq!(&frame[..16], id.as_bytes());
        assert!(frame.len() <= 24 + CHUNK as usize);
        received.extend_from_slice(&frame[24..]);
    }
    assert_eq!(received, data);
    std::fs::write(path, b"changed").unwrap();
    assert!(f.block(id, 0).is_none());
}
