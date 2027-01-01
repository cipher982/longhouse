//! Click-to-read transcript files and one-level directory listings.
//!
//! Authorization is link-based (see `state::preview_links`), not folder-contained.
//! A short denylist prevents accidentally streaming credential files through the
//! hosted relay; it is a guard against accidents, not a security boundary on a
//! machine where the control channel can already launch or steer agents.
//!
//! Small files (<= `INLINE_MAX_BYTES`, including 0-byte files) return as a
//! single binary WebSocket frame so they hit the `RTT_b + RTT_e` floor with no
//! extra HTTP handshake. Larger files reply on the WebSocket as soon as the
//! file is opened and stream raw or zstd-compressed bytes over dedicated
//! keep-alive HTTP PUT segments (<= `SEGMENT_BYTES` each to stay below
//! Cloudflare's 100 MB request-body cap).
use std::ffi::CStr;
use std::fs::File;
use std::io::Write;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use futures_util::stream;
use serde_json::json;
use tokio::sync::{mpsc, oneshot, OwnedSemaphorePermit};
use tokio_tungstenite::tungstenite::Message;
use uuid::Uuid;

pub(super) const MAX_CONCURRENT_TRANSFERS: usize = 8;
pub(super) const MAX_CONCURRENT_PREPARES: usize = 16;
pub(super) const FILE_LIMIT: u64 = 256 * 1024 * 1024;
pub(super) const INLINE_MAX_BYTES: u64 = 256 * 1024;
pub(super) const SEGMENT_BYTES: u64 = 16 * 1024 * 1024;
pub(super) const ZSTD_WINDOW_LOG: u32 = 22;
const MAX_DIR_ENTRIES: usize = 200;
const MAX_DIR_SCAN: usize = 5000;

const READ_CHUNK_BYTES: usize = 64 * 1024;
const ZSTD_LEVEL: i32 = 1;
const UPLOAD_CHANNEL_CAPACITY: usize = 4;
const STALL_TIMEOUT: Duration = Duration::from_secs(20);
// Slightly above Cloudflare's 125 s proxy read timeout so buffered tail drain completes.
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(130);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const POOL_IDLE_TIMEOUT: Duration = Duration::from_secs(30);
const TCP_KEEPALIVE: Duration = Duration::from_secs(30);

/// Shared across control-channel reconnects so reconnecting cannot bypass caps.
pub(super) fn stream_permits() -> &'static Arc<tokio::sync::Semaphore> {
    static PERMITS: OnceLock<Arc<tokio::sync::Semaphore>> = OnceLock::new();
    PERMITS.get_or_init(|| Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_TRANSFERS)))
}

/// Separate pool so streaming uploads and prepare/inline work do not share
/// slots. Note that 16 hung blocking syscalls (e.g. stalled NFS/FUSE) still
/// occupy the prepare pool until the OS returns.
pub(super) fn prepare_permits() -> &'static Arc<tokio::sync::Semaphore> {
    static PERMITS: OnceLock<Arc<tokio::sync::Semaphore>> = OnceLock::new();
    PERMITS.get_or_init(|| Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_PREPARES)))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileStamp {
    size: u64,
    modified: SystemTime,
    ctime: i64,
    ctime_nsec: i64,
}

impl FileStamp {
    fn from_meta(meta: &std::fs::Metadata) -> Option<Self> {
        Some(Self {
            size: meta.len(),
            modified: meta.modified().ok()?,
            ctime: meta.ctime(),
            ctime_nsec: meta.ctime_nsec(),
        })
    }

    fn matches(&self, meta: &std::fs::Metadata) -> bool {
        meta.len() == self.size
            && meta.modified().ok() == Some(self.modified)
            && meta.ctime() == self.ctime
            && meta.ctime_nsec() == self.ctime_nsec
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OpenError {
    NotLinked,
    NestedDirectory,
    NotFound,
    SensitiveFile(&'static str),
    PermissionDenied,
    UnsupportedType,
    TooLarge,
    OpenFailed,
}

impl OpenError {
    fn reason(self) -> &'static str {
        match self {
            Self::NotLinked => "not_linked",
            Self::NestedDirectory => "nested_directory",
            Self::NotFound => "not_found",
            Self::SensitiveFile(_) => "sensitive_file",
            Self::PermissionDenied => "permission_denied",
            Self::UnsupportedType => "unsupported_type",
            Self::TooLarge => "too_large",
            Self::OpenFailed => "open_failed",
        }
    }

    fn rule(self) -> Option<&'static str> {
        match self {
            Self::SensitiveFile(rule) => Some(rule),
            _ => None,
        }
    }
}

enum OpenedTarget {
    File(File, std::fs::Metadata),
    Directory { file: File, resolved: PathBuf },
}

const DENIED_HOME_DIRS: &[&str] = &[
    ".ssh",
    ".gnupg",
    ".aws",
    ".azure",
    ".kube",
    ".docker",
    ".password-store",
    ".longhouse",
];

const DENIED_HOME_SUBDIRS: &[(&str, &str, &str)] = &[
    (".config", "gcloud", ".config/gcloud"),
    (".config", "gh", ".config/gh"),
];

const DENIED_HOME_EXACT_FILES: &[(&str, &str, &str)] = &[
    (".codex", "auth.json", "~/.codex/auth.json"),
    (
        ".claude",
        ".credentials.json",
        "~/.claude/.credentials.json",
    ),
];

const DENIED_SYSTEM_ROOTS: &[(&str, &str)] =
    &[("/proc", "/proc"), ("/sys", "/sys"), ("/dev", "/dev")];

const DENIED_EXTENSIONS: &[(&str, &str)] = &[
    ("env", "*.env"),
    ("pem", "*.pem"),
    ("key", "*.key"),
    ("p12", "*.p12"),
    ("pfx", "*.pfx"),
    ("p8", "*.p8"),
    ("ppk", "*.ppk"),
    ("jks", "*.jks"),
    ("keystore", "*.keystore"),
    ("kdbx", "*.kdbx"),
    ("tfstate", "*.tfstate"),
];

fn match_denied_filename(name: &str) -> Option<&'static str> {
    let lower = name.to_ascii_lowercase();
    if lower == ".env" {
        return Some(".env");
    }
    if lower.starts_with(".env.")
        && !matches!(
            lower.as_str(),
            ".env.example" | ".env.sample" | ".env.template"
        )
    {
        return Some(".env.*");
    }
    match lower.as_str() {
        "env.production" => return Some("env.production"),
        ".netrc" => return Some(".netrc"),
        ".npmrc" => return Some(".npmrc"),
        ".pypirc" => return Some(".pypirc"),
        ".git-credentials" => return Some(".git-credentials"),
        ".pgpass" => return Some(".pgpass"),
        "kubeconfig" => return Some("kubeconfig"),
        "id_rsa" => return Some("id_rsa"),
        "id_ed25519" => return Some("id_ed25519"),
        "id_dsa" => return Some("id_dsa"),
        "id_ecdsa" => return Some("id_ecdsa"),
        _ => {}
    }
    if lower.starts_with("service-account") && lower.ends_with(".json") {
        return Some("service-account*.json");
    }
    if lower.contains(".tfstate.") {
        return Some("*.tfstate.*");
    }
    if !lower.ends_with(".pub")
        && (lower.starts_with("id_rsa.")
            || lower.starts_with("id_ed25519.")
            || (lower.starts_with("id_") && lower.ends_with("_sk")))
    {
        return Some("SSH private key");
    }
    if let Some(ext) = Path::new(&lower).extension().and_then(|e| e.to_str()) {
        for (denied, rule) in DENIED_EXTENSIONS {
            if ext == *denied {
                return Some(rule);
            }
        }
    }
    None
}

fn lower_normal_components(path: &Path) -> Vec<String> {
    path.components()
        .filter_map(|c| match c {
            Component::Normal(os) => Some(os.to_string_lossy().to_ascii_lowercase()),
            _ => None,
        })
        .collect()
}

/// Strip `base` from `target` using ASCII case-insensitive component comparison
/// so default case-insensitive filesystems (macOS APFS) cannot bypass home or
/// system-root checks via casing like `~/.SSH/config`.
fn strip_prefix_icase(target: &Path, base: &Path) -> Option<Vec<String>> {
    if !target.is_absolute() || !base.is_absolute() {
        return None;
    }
    let t = lower_normal_components(target);
    let b = lower_normal_components(base);
    if t.len() < b.len() {
        return None;
    }
    if t[..b.len()] == b[..] {
        Some(t[b.len()..].to_vec())
    } else {
        None
    }
}

/// Short accident guard against streaming credential files through the hosted
/// relay. Checked against both the linked path and the canonicalized target.
fn check_denylist(target: &Path, home: &Path, canon_home: Option<&Path>) -> Option<&'static str> {
    for (root, rule) in DENIED_SYSTEM_ROOTS {
        if strip_prefix_icase(target, Path::new(root)).is_some() {
            return Some(rule);
        }
    }
    for base in std::iter::once(home).chain(canon_home) {
        if let Some(parts) = strip_prefix_icase(target, base) {
            if let Some(first) = parts.first().map(String::as_str) {
                if first == "library" {
                    return Some("~/Library");
                }
                if first == ".longhouse" {
                    return Some(".longhouse");
                }
                for &denied in DENIED_HOME_DIRS {
                    if first == denied {
                        return Some(denied);
                    }
                }
            }
            if parts.len() >= 2 {
                for &(a, b, rule) in DENIED_HOME_SUBDIRS {
                    if parts[0] == a && parts[1] == b {
                        return Some(rule);
                    }
                }
                if parts.len() >= 3
                    && parts[0] == ".local"
                    && parts[1] == "share"
                    && parts[2] == "keyrings"
                {
                    return Some(".local/share/keyrings");
                }
            }
        }
    }
    // Check sensitive credential directories, provider logins, and filenames
    // anywhere in the path (not only directly under $HOME). Keep `Library` and
    // `.longhouse` scoped to $HOME above so `src/library/` and repos named
    // `.longhouse` are not blocked.
    let lower_parts = lower_normal_components(target);
    for (idx, name) in lower_parts.iter().enumerate() {
        for &denied in DENIED_HOME_DIRS {
            if denied != ".longhouse" && name == denied {
                return Some(denied);
            }
        }
        if idx + 1 < lower_parts.len() {
            let next = lower_parts[idx + 1].as_str();
            for &(a, b, rule) in DENIED_HOME_EXACT_FILES {
                if name == a && next == b {
                    return Some(rule);
                }
            }
        }
        if let Some(rule) = match_denied_filename(name) {
            return Some(rule);
        }
    }
    None
}

fn should_compress_path(path: &str) -> bool {
    let ext = Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    !matches!(
        ext.as_str(),
        "png"
            | "jpg"
            | "jpeg"
            | "gif"
            | "webp"
            | "avif"
            | "mp4"
            | "webm"
            | "mov"
            | "m4v"
            | "mp3"
            | "ogg"
            | "wav"
            | "m4a"
            | "flac"
            | "pdf"
            | "zip"
            | "gz"
            | "bz2"
            | "xz"
            | "zst"
            | "7z"
            | "woff"
            | "woff2"
            | "pptx"
            | "xlsx"
            | "docx"
            | "jar"
            | "whl"
    )
}

pub(super) fn shared_http_client() -> Result<&'static reqwest::Client, String> {
    static CLIENT: OnceLock<Result<reqwest::Client, String>> = OnceLock::new();
    match CLIENT.get_or_init(|| {
        crate::runtime_http::client_builder()
            .user_agent(format!(
                "longhouse-engine/{}",
                env!("LONGHOUSE_BUILD_VERSION")
            ))
            .connect_timeout(CONNECT_TIMEOUT)
            .pool_idle_timeout(POOL_IDLE_TIMEOUT)
            .tcp_keepalive(TCP_KEEPALIVE)
            .build()
            .map_err(|err| err.to_string())
    }) {
        Ok(client) => Ok(client),
        Err(err) => Err(err.clone()),
    }
}

fn resolve_linked_target(home: &Path, cwd: &Path, path: &str) -> Result<PathBuf, OpenError> {
    if let Some(rest) = path.strip_prefix("~/") {
        Ok(home.join(rest))
    } else if path == "~" {
        Ok(home.to_path_buf())
    } else if Path::new(path).is_absolute() {
        Ok(PathBuf::from(path))
    } else if !cwd.as_os_str().is_empty() && cwd.is_absolute() {
        Ok(cwd.join(path))
    } else {
        Err(OpenError::NotFound)
    }
}

fn open_target(
    home: &Path,
    cwd: &Path,
    path: &str,
    is_direct: bool,
) -> Result<OpenedTarget, OpenError> {
    let linked_target = resolve_linked_target(home, cwd, path)?;
    let canon_home = std::fs::canonicalize(home).ok();
    if let Some(rule) = check_denylist(&linked_target, home, canon_home.as_deref()) {
        return Err(OpenError::SensitiveFile(rule));
    }
    let resolved = std::fs::canonicalize(&linked_target).map_err(|err| match err.kind() {
        std::io::ErrorKind::NotFound => OpenError::NotFound,
        std::io::ErrorKind::PermissionDenied => OpenError::PermissionDenied,
        _ if err.raw_os_error() == Some(libc::ELOOP) => OpenError::UnsupportedType,
        _ => OpenError::OpenFailed,
    })?;
    if let Some(rule) = check_denylist(&resolved, home, canon_home.as_deref()) {
        return Err(OpenError::SensitiveFile(rule));
    }

    let mut names: Vec<std::ffi::CString> = Vec::new();
    for part in resolved.components() {
        match part {
            Component::RootDir => continue,
            Component::Normal(name) => {
                let s = name.to_str().ok_or(OpenError::OpenFailed)?;
                names.push(std::ffi::CString::new(s).map_err(|_| OpenError::OpenFailed)?);
            }
            _ => return Err(OpenError::OpenFailed),
        }
    }

    // Walk the canonical path component-by-component with O_NOFOLLOW so a swap
    // between canonicalize and open cannot redirect to a denied file.
    let mut file = File::open("/").map_err(|err| match err.kind() {
        std::io::ErrorKind::PermissionDenied => OpenError::PermissionDenied,
        _ => OpenError::OpenFailed,
    })?;
    let last_idx = names.len().saturating_sub(1);
    for (idx, name) in names.iter().enumerate() {
        let mut flags = libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK;
        if idx < last_idx {
            flags |= libc::O_DIRECTORY;
        }
        // SAFETY: live directory fd and NUL-terminated single component.
        let fd = unsafe { libc::openat(file.as_raw_fd(), name.as_ptr(), flags) };
        if fd < 0 {
            let errno = std::io::Error::last_os_error().raw_os_error();
            return Err(match errno {
                Some(libc::ENOENT | libc::ENOTDIR) => OpenError::NotFound,
                Some(libc::EACCES | libc::EPERM) => OpenError::PermissionDenied,
                Some(libc::ELOOP) => OpenError::UnsupportedType,
                _ => OpenError::OpenFailed,
            });
        }
        // SAFETY: openat returned a new owned descriptor.
        file = unsafe { File::from_raw_fd(fd) };
    }

    let meta = file.metadata().map_err(|_| OpenError::OpenFailed)?;
    if meta.is_file() {
        if meta.len() > FILE_LIMIT {
            return Err(OpenError::TooLarge);
        }
        return Ok(OpenedTarget::File(file, meta));
    }
    if meta.is_dir() {
        if !is_direct {
            return Err(OpenError::NestedDirectory);
        }
        return Ok(OpenedTarget::Directory { file, resolved });
    }
    Err(OpenError::UnsupportedType)
}

#[cfg(test)]
fn open(home: &Path, cwd: &Path, path: &str) -> Result<File, OpenError> {
    match open_target(home, cwd, path, true)? {
        OpenedTarget::File(file, _) => Ok(file),
        OpenedTarget::Directory { .. } => Err(OpenError::UnsupportedType),
    }
}

struct DirGuard(*mut libc::DIR);

impl Drop for DirGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: owned DIR* returned by fdopendir.
            unsafe {
                libc::closedir(self.0);
            }
        }
    }
}

struct DirEntryItem {
    name: String,
    kind: &'static str,
    size: Option<u64>,
    previewable: bool,
    blocked_reason: Option<&'static str>,
}

fn dir_entry_rank(item: &DirEntryItem) -> (u8, u8, String) {
    let lower = item.name.to_ascii_lowercase();
    let priority = if item.kind == "file" && lower == "index.html" {
        0
    } else if item.kind == "file" && lower == "readme.md" {
        1
    } else if item.kind == "dir" {
        2
    } else if item.kind == "file" {
        3
    } else {
        4
    };
    (priority, 0, lower)
}

fn read_directory_listing(
    dir_file: &File,
    resolved: &Path,
    home: &Path,
) -> Result<(Vec<DirEntryItem>, bool), OpenError> {
    let canon_home = std::fs::canonicalize(home).ok();
    // SAFETY: dup clones the already-opened directory fd so fdopendir owns its
    // own descriptor and DirGuard::drop closes it without affecting dir_file.
    let dup_fd = unsafe { libc::dup(dir_file.as_raw_fd()) };
    if dup_fd < 0 {
        return Err(OpenError::OpenFailed);
    }
    let dir_ptr = unsafe { libc::fdopendir(dup_fd) };
    if dir_ptr.is_null() {
        unsafe { libc::close(dup_fd) };
        return Err(OpenError::OpenFailed);
    }
    let _guard = DirGuard(dir_ptr);

    let mut entries = Vec::new();
    let mut scanned = 0usize;
    let mut truncated = false;
    loop {
        // SAFETY: dir_ptr is a live DIR* owned exclusively by this call.
        let ent = unsafe { libc::readdir(dir_ptr) };
        if ent.is_null() {
            break;
        }
        scanned += 1;
        if scanned > MAX_DIR_SCAN {
            truncated = true;
            break;
        }
        let c_name = unsafe { CStr::from_ptr((*ent).d_name.as_ptr()) };
        let Ok(name) = c_name.to_str() else {
            continue;
        };
        if name == "." || name == ".." {
            continue;
        }
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        let rc = unsafe {
            libc::fstatat(
                dir_file.as_raw_fd(),
                c_name.as_ptr(),
                &mut st,
                libc::AT_SYMLINK_NOFOLLOW,
            )
        };
        if rc != 0 {
            continue;
        }
        let mode = st.st_mode & libc::S_IFMT;
        let (kind, size) = match mode {
            libc::S_IFREG => ("file", Some(st.st_size.max(0) as u64)),
            libc::S_IFDIR => ("dir", None),
            libc::S_IFLNK => {
                let mut target_st: libc::stat = unsafe { std::mem::zeroed() };
                let trc = unsafe {
                    libc::fstatat(dir_file.as_raw_fd(), c_name.as_ptr(), &mut target_st, 0)
                };
                if trc != 0 {
                    ("other", None)
                } else {
                    match target_st.st_mode & libc::S_IFMT {
                        libc::S_IFREG => ("file", Some(target_st.st_size.max(0) as u64)),
                        libc::S_IFDIR => ("dir", None),
                        _ => ("other", None),
                    }
                }
            }
            _ => ("other", None),
        };
        let entry_path = resolved.join(name);
        let mut blocked_reason = check_denylist(&entry_path, home, canon_home.as_deref());
        if blocked_reason.is_none() && mode == libc::S_IFLNK {
            if let Ok(target) = std::fs::canonicalize(&entry_path) {
                blocked_reason = check_denylist(&target, home, canon_home.as_deref());
            }
        }
        let previewable =
            kind == "file" && blocked_reason.is_none() && size.is_some_and(|s| s <= FILE_LIMIT);
        entries.push(DirEntryItem {
            name: name.to_owned(),
            kind,
            size,
            previewable,
            blocked_reason,
        });
    }

    entries.sort_by_key(dir_entry_rank);
    if entries.len() > MAX_DIR_ENTRIES {
        entries.truncate(MAX_DIR_ENTRIES);
        truncated = true;
    }
    Ok((entries, truncated))
}

fn verify_unchanged(file: &File, stamp: FileStamp) -> bool {
    file.metadata().is_ok_and(|meta| stamp.matches(&meta))
}

fn read_checked_at(
    file: &File,
    buf: &mut [u8],
    offset: u64,
    stamp: FileStamp,
) -> Result<(), &'static str> {
    if file.read_exact_at(buf, offset).is_err() {
        return Err(if verify_unchanged(file, stamp) {
            "read_failed"
        } else {
            "changed_during_read"
        });
    }
    if !verify_unchanged(file, stamp) {
        return Err("changed_during_read");
    }
    Ok(())
}

fn encode_inline_frame(id: Uuid, size: u64, bytes: &[u8]) -> Vec<u8> {
    // UUID (16 bytes), total length (u64 big endian), then raw bytes.
    let mut out = Vec::with_capacity(24 + bytes.len());
    out.extend_from_slice(id.as_bytes());
    out.extend_from_slice(&size.to_be_bytes());
    out.extend_from_slice(bytes);
    out
}

fn read_inline(file: &File, stamp: FileStamp) -> Result<Vec<u8>, &'static str> {
    let total = usize::try_from(stamp.size).map_err(|_| "too_large")?;
    let mut out = vec![0u8; total];
    let mut offset = 0usize;
    while offset < total {
        let end = (offset + READ_CHUNK_BYTES).min(total);
        read_checked_at(file, &mut out[offset..end], offset as u64, stamp)?;
        offset = end;
    }
    if total == 0 && !verify_unchanged(file, stamp) {
        return Err("changed_during_read");
    }
    Ok(out)
}

fn command_error_msg(command_id: &str, code: &str, message: &str) -> Message {
    Message::Text(
        super::command_error(command_id, code, message)
            .to_string()
            .into(),
    )
}

fn command_error_with_rule(command_id: &str, code: &str, message: &str, rule: &str) -> Message {
    let mut val = super::command_error(command_id, code, message);
    if let Some(obj) = val.get_mut("error").and_then(|v| v.as_object_mut()) {
        obj.insert("rule".to_owned(), json!(rule));
    }
    Message::Text(val.to_string().into())
}

pub(super) struct UploadJob {
    session: String,
    ticket: String,
    api_url: String,
    api_token: String,
    file: Arc<File>,
    stamp: FileStamp,
    segment_bytes: u64,
    compress: bool,
    started_at: Instant,
}

impl UploadJob {
    pub(super) async fn run(self, _permit: OwnedSemaphorePermit) {
        let result = self.run_inner().await;
        match result {
            Ok((wire_bytes, segments)) => {
                tracing::info!(
                    session_id = %self.session,
                    outcome = "ok",
                    raw_bytes = self.stamp.size,
                    wire_bytes,
                    compressed = self.compress,
                    segments,
                    elapsed_ms = self.started_at.elapsed().as_millis() as u64,
                    "Session file preview"
                );
            }
            Err((reason, wire_bytes, segments)) => {
                tracing::info!(
                    session_id = %self.session,
                    outcome = "failed",
                    reason,
                    raw_bytes = self.stamp.size,
                    wire_bytes,
                    compressed = self.compress,
                    segments,
                    elapsed_ms = self.started_at.elapsed().as_millis() as u64,
                    "Session file preview"
                );
            }
        }
    }

    async fn run_inner(&self) -> Result<(u64, u32), (&'static str, u64, u32)> {
        if crate::shipping::client::check_tailscale_route(&self.api_url)
            .await
            .is_err()
        {
            return Err(("tailscale_route_unavailable", 0, 0));
        }
        let client = shared_http_client().map_err(|_| ("http_client_failed", 0, 0))?;
        let base = self.api_url.trim_end_matches('/');
        let mut offset = 0u64;
        let mut segment = 0u32;
        let mut total_wire = 0u64;
        while offset < self.stamp.size {
            let seg_len = (self.stamp.size - offset).min(self.segment_bytes);
            let url = format!(
                "{base}/api/agents/preview-streams/{}/{segment}",
                self.ticket
            );
            let (seg_wire, reason) = upload_segment(
                client,
                &url,
                &self.api_token,
                self.file.clone(),
                self.stamp,
                offset,
                seg_len,
                self.compress,
            )
            .await;
            total_wire = total_wire.saturating_add(seg_wire);
            if let Some(reason) = reason {
                return Err((reason, total_wire, segment));
            }
            offset += seg_len;
            segment += 1;
        }
        Ok((total_wire, segment))
    }
}

struct ChannelWriter {
    tx: mpsc::Sender<Result<Vec<u8>, std::io::Error>>,
    buf: Vec<u8>,
    wire_bytes: Arc<std::sync::atomic::AtomicU64>,
}

impl ChannelWriter {
    fn new(
        tx: mpsc::Sender<Result<Vec<u8>, std::io::Error>>,
        wire_bytes: Arc<std::sync::atomic::AtomicU64>,
    ) -> Self {
        Self {
            tx,
            buf: Vec::with_capacity(READ_CHUNK_BYTES),
            wire_bytes,
        }
    }

    fn flush_chunk(&mut self) -> std::io::Result<()> {
        if self.buf.is_empty() {
            return Ok(());
        }
        let chunk = std::mem::replace(&mut self.buf, Vec::with_capacity(READ_CHUNK_BYTES));
        let len = chunk.len() as u64;
        if self.tx.blocking_send(Ok(chunk)).is_err() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "upload receiver dropped",
            ));
        }
        self.wire_bytes
            .fetch_add(len, std::sync::atomic::Ordering::Relaxed);
        Ok(())
    }
}

impl Write for ChannelWriter {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        let mut rest = data;
        while !rest.is_empty() {
            let space = READ_CHUNK_BYTES.saturating_sub(self.buf.len());
            if space == 0 {
                self.flush_chunk()?;
                continue;
            }
            let take = rest.len().min(space);
            self.buf.extend_from_slice(&rest[..take]);
            rest = &rest[take..];
            if self.buf.len() >= READ_CHUNK_BYTES {
                self.flush_chunk()?;
            }
        }
        Ok(data.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.flush_chunk()
    }
}

fn stream_segment_blocking(
    file: &File,
    stamp: FileStamp,
    offset: u64,
    seg_len: u64,
    compress: bool,
    tx: mpsc::Sender<Result<Vec<u8>, std::io::Error>>,
    wire_bytes: Arc<std::sync::atomic::AtomicU64>,
) -> Result<(), &'static str> {
    let mut read_pos = offset;
    let end = offset.saturating_add(seg_len);
    let mut scratch = vec![0u8; READ_CHUNK_BYTES];

    if compress {
        let writer = ChannelWriter::new(tx.clone(), wire_bytes);
        let mut encoder = zstd::stream::write::Encoder::new(writer, ZSTD_LEVEL)
            .map_err(|_| "zstd_init_failed")?;
        encoder
            .window_log(ZSTD_WINDOW_LOG)
            .map_err(|_| "zstd_init_failed")?;
        while read_pos < end {
            let take = (end - read_pos).min(READ_CHUNK_BYTES as u64) as usize;
            if let Err(reason) = read_checked_at(file, &mut scratch[..take], read_pos, stamp) {
                let _ = tx.blocking_send(Err(std::io::Error::other(reason)));
                return Err(reason);
            }
            if encoder.write_all(&scratch[..take]).is_err() {
                return Err("upload_aborted");
            }
            read_pos += take as u64;
        }
        let mut writer = encoder.finish().map_err(|_| "upload_aborted")?;
        if writer.flush().is_err() {
            return Err("upload_aborted");
        }
        Ok(())
    } else {
        while read_pos < end {
            let take = (end - read_pos).min(READ_CHUNK_BYTES as u64) as usize;
            if let Err(reason) = read_checked_at(file, &mut scratch[..take], read_pos, stamp) {
                let _ = tx.blocking_send(Err(std::io::Error::other(reason)));
                return Err(reason);
            }
            if tx.blocking_send(Ok(scratch[..take].to_vec())).is_err() {
                return Err("upload_aborted");
            }
            wire_bytes.fetch_add(take as u64, std::sync::atomic::Ordering::Relaxed);
            read_pos += take as u64;
        }
        Ok(())
    }
}

async fn upload_segment(
    client: &reqwest::Client,
    url: &str,
    api_token: &str,
    file: Arc<File>,
    stamp: FileStamp,
    offset: u64,
    seg_len: u64,
    compress: bool,
) -> (u64, Option<&'static str>) {
    let (tx, rx) = mpsc::channel::<Result<Vec<u8>, std::io::Error>>(UPLOAD_CHANNEL_CAPACITY);
    let wire_bytes = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let wire_reader = wire_bytes.clone();
    let started = Instant::now();
    let last_progress_ms = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let progress_stream = last_progress_ms.clone();
    let reader_handle = tokio::task::spawn_blocking(move || {
        stream_segment_blocking(&file, stamp, offset, seg_len, compress, tx, wire_reader)
    });

    let (eof_tx, eof_rx) = oneshot::channel::<()>();
    let body_stream = stream::unfold((rx, Some(eof_tx)), move |(mut rx, mut eof_tx)| {
        let progress_stream = progress_stream.clone();
        async move {
            match tokio::time::timeout(STALL_TIMEOUT, rx.recv()).await {
                Ok(Some(item)) => {
                    progress_stream.store(
                        started.elapsed().as_millis() as u64,
                        std::sync::atomic::Ordering::Relaxed,
                    );
                    Some((item, (rx, eof_tx)))
                }
                Ok(None) => {
                    progress_stream.store(
                        started.elapsed().as_millis() as u64,
                        std::sync::atomic::Ordering::Relaxed,
                    );
                    if let Some(done) = eof_tx.take() {
                        let _ = done.send(());
                    }
                    None
                }
                Err(_) => {
                    let _ = eof_tx.take();
                    Some((
                        Err(std::io::Error::new(
                            std::io::ErrorKind::TimedOut,
                            "segment read stalled",
                        )),
                        (rx, None),
                    ))
                }
            }
        }
    });

    let mut req = client
        .put(url)
        .header("X-Agents-Token", api_token)
        .header("Content-Type", "application/octet-stream");
    if compress {
        req = req.header("Content-Encoding", "zstd");
    } else {
        req = req.header("Content-Length", seg_len.to_string());
    }
    let send_fut = req.body(reqwest::Body::wrap_stream(body_stream)).send();
    tokio::pin!(send_fut);

    let progress_watch = last_progress_ms.clone();
    let watchdog = async move {
        let mut eof_rx = eof_rx;
        let mut interval = tokio::time::interval(Duration::from_secs(1));
        interval.tick().await;
        loop {
            tokio::select! {
                _ = &mut eof_rx => {
                    // For identity uploads with Content-Length, hyper drops `body_stream`
                    // immediately after reading the final byte without polling for None,
                    // so `eof_rx` resolves with Err(RecvError) on normal completion too.
                    tokio::time::sleep(RESPONSE_TIMEOUT).await;
                    return "response_timeout";
                }
                _ = interval.tick() => {
                    let last = progress_watch.load(std::sync::atomic::Ordering::Relaxed);
                    let now = started.elapsed().as_millis() as u64;
                    if now.saturating_sub(last) >= STALL_TIMEOUT.as_millis() as u64 {
                        return "upload_stalled";
                    }
                }
            }
        }
    };

    let response = tokio::select! {
        res = &mut send_fut => res,
        reason = watchdog => {
            reader_handle.abort();
            return (wire_bytes.load(std::sync::atomic::Ordering::Relaxed), Some(reason));
        }
    };

    let reader_res = tokio::time::timeout(Duration::from_secs(2), reader_handle)
        .await
        .ok()
        .and_then(Result::ok);
    let final_wire = wire_bytes.load(std::sync::atomic::Ordering::Relaxed);
    match (reader_res, response) {
        (Some(Err(reason)), _) => (final_wire, Some(reason)),
        (_, Ok(resp)) if resp.status().is_success() => (final_wire, None),
        (_, Ok(resp)) => {
            tracing::debug!(status = %resp.status(), url, "preview upload rejected");
            (final_wire, Some("upload_rejected"))
        }
        (_, Err(err)) => {
            tracing::debug!(error = %err, url, "preview upload failed");
            (final_wire, Some("upload_failed"))
        }
    }
}

pub(super) fn prepare_file_stream(
    frame: &serde_json::Value,
    db: &Path,
    api_url: &str,
    api_token: Option<&str>,
) -> (Message, Option<UploadJob>) {
    let raw_cid = frame["command_id"].as_str().unwrap_or("");
    let Some(home) = std::env::var_os("HOME") else {
        tracing::info!(
            outcome = "rejected",
            reason = "missing_home",
            "Session file preview"
        );
        return (
            command_error_msg(raw_cid, "unavailable", "File unavailable"),
            None,
        );
    };
    prepare_file_stream_with_home(frame, db, Path::new(&home), api_url, api_token)
}

fn prepare_file_stream_with_home(
    frame: &serde_json::Value,
    db: &Path,
    home: &Path,
    api_url: &str,
    api_token: Option<&str>,
) -> (Message, Option<UploadJob>) {
    let started_at = Instant::now();
    let raw_cid = frame["command_id"].as_str().unwrap_or("");
    let Some(cmd_id) = Uuid::parse_str(raw_cid).ok() else {
        tracing::info!(
            outcome = "rejected",
            reason = "invalid_command_id",
            "Session file preview"
        );
        return (
            command_error_msg(raw_cid, "invalid_command", "Invalid command_id"),
            None,
        );
    };
    let Some(session) = frame["session_id"].as_str() else {
        tracing::info!(
            outcome = "rejected",
            reason = "missing_session_id",
            "Session file preview"
        );
        return (
            command_error_msg(raw_cid, "unavailable", "File unavailable"),
            None,
        );
    };
    if Uuid::parse_str(session).is_err() {
        tracing::info!(
            session_id = %session,
            outcome = "rejected",
            reason = "invalid_session_id",
            "Session file preview"
        );
        return (
            command_error_msg(raw_cid, "unavailable", "File unavailable"),
            None,
        );
    }
    let payload = &frame["payload"];
    let Some(path) = payload["path"].as_str() else {
        tracing::info!(
            session_id = %session,
            outcome = "rejected",
            reason = "missing_path",
            "Session file preview"
        );
        return (
            command_error_msg(raw_cid, "unavailable", "File unavailable"),
            None,
        );
    };
    if path.is_empty() || path.len() > 4096 {
        tracing::info!(
            session_id = %session,
            outcome = "rejected",
            reason = "invalid_path",
            "Session file preview"
        );
        return (
            command_error_msg(raw_cid, "unavailable", "File unavailable"),
            None,
        );
    }
    let inline_max = payload["inline_max"]
        .as_u64()
        .map(|v| v.min(INLINE_MAX_BYTES))
        .unwrap_or(INLINE_MAX_BYTES);
    let segment_bytes = payload["segment_bytes"]
        .as_u64()
        .map(|v| v.clamp(1, SEGMENT_BYTES))
        .unwrap_or(SEGMENT_BYTES);

    let Ok(conn) =
        rusqlite::Connection::open_with_flags(db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
    else {
        tracing::info!(
            session_id = %session,
            outcome = "rejected",
            reason = "db_open_failed",
            "Session file preview"
        );
        return (
            command_error_msg(raw_cid, "unavailable", "File unavailable"),
            None,
        );
    };
    let Some(auth) = crate::state::preview_links::authorize_path(&conn, home, session, path) else {
        tracing::info!(
            session_id = %session,
            path = %path,
            outcome = "rejected",
            reason = OpenError::NotLinked.reason(),
            "Session file preview"
        );
        return (
            command_error_msg(raw_cid, "not_linked", "Path not linked in session"),
            None,
        );
    };
    let (file, meta) = match open_target(home, Path::new(auth.cwd()), path, auth.is_direct()) {
        Ok(OpenedTarget::File(file, meta)) => (file, meta),
        Ok(OpenedTarget::Directory {
            file: dir_file,
            resolved,
        }) => {
            return match read_directory_listing(&dir_file, &resolved, home) {
                Ok((entries, truncated)) => {
                    let display_path = path.trim_end_matches('/');
                    let display_path = if display_path.is_empty() && path.starts_with('/') {
                        "/"
                    } else {
                        display_path
                    };
                    let json_entries: Vec<serde_json::Value> = entries
                        .into_iter()
                        .map(|e| {
                            let mut obj = json!({
                                "name": e.name,
                                "kind": e.kind,
                                "previewable": e.previewable,
                            });
                            if let Some(size) = e.size {
                                obj["size"] = json!(size);
                            }
                            if let Some(reason) = e.blocked_reason {
                                obj["blocked_reason"] = json!(reason);
                            }
                            obj
                        })
                        .collect();
                    tracing::info!(
                        session_id = %session,
                        path = %display_path,
                        outcome = "directory",
                        entries = json_entries.len(),
                        truncated,
                        elapsed_ms = started_at.elapsed().as_millis() as u64,
                        "Session file preview"
                    );
                    let reply = json!({
                        "type": "command_result",
                        "command_id": raw_cid,
                        "ok": true,
                        "result": {
                            "mode": "directory",
                            "path": display_path,
                            "entries": json_entries,
                            "truncated": truncated,
                        },
                    });
                    (Message::Text(reply.to_string().into()), None)
                }
                Err(err) => {
                    tracing::info!(
                        session_id = %session,
                        path = %path,
                        outcome = "rejected",
                        reason = err.reason(),
                        "Session file preview"
                    );
                    (
                        command_error_msg(raw_cid, err.reason(), "Directory unavailable"),
                        None,
                    )
                }
            };
        }
        Err(err) => {
            tracing::info!(
                session_id = %session,
                path = %path,
                outcome = "rejected",
                reason = err.reason(),
                rule = err.rule().unwrap_or(""),
                "Session file preview"
            );
            let msg = if let Some(rule) = err.rule() {
                command_error_with_rule(raw_cid, err.reason(), "Sensitive file blocked", rule)
            } else {
                command_error_msg(raw_cid, err.reason(), "File unavailable")
            };
            return (msg, None);
        }
    };
    let Some(stamp) = FileStamp::from_meta(&meta) else {
        tracing::info!(
            session_id = %session,
            outcome = "rejected",
            reason = "mtime_unavailable",
            "Session file preview"
        );
        return (
            command_error_msg(raw_cid, "unavailable", "File unavailable"),
            None,
        );
    };
    let size = stamp.size;
    if size > FILE_LIMIT {
        tracing::info!(
            session_id = %session,
            outcome = "rejected",
            reason = OpenError::TooLarge.reason(),
            "Session file preview"
        );
        return (
            command_error_msg(raw_cid, "too_large", "File unavailable"),
            None,
        );
    }

    if size <= inline_max {
        return match read_inline(&file, stamp) {
            Ok(bytes) => {
                tracing::info!(
                    session_id = %session,
                    outcome = "inline",
                    raw_bytes = size,
                    wire_bytes = size,
                    compressed = false,
                    elapsed_ms = started_at.elapsed().as_millis() as u64,
                    "Session file preview"
                );
                (
                    Message::Binary(encode_inline_frame(cmd_id, size, &bytes).into()),
                    None,
                )
            }
            Err(reason) => {
                tracing::info!(
                    session_id = %session,
                    outcome = "rejected",
                    reason,
                    raw_bytes = size,
                    elapsed_ms = started_at.elapsed().as_millis() as u64,
                    "Session file preview"
                );
                let code = if reason == "changed_during_read" {
                    "changed"
                } else {
                    "unavailable"
                };
                (command_error_msg(raw_cid, code, "File unavailable"), None)
            }
        };
    }

    let Some(ticket) = payload["ticket"]
        .as_str()
        .and_then(|t| Uuid::parse_str(t).ok())
        .map(|u| u.hyphenated().to_string())
    else {
        tracing::info!(
            session_id = %session,
            outcome = "rejected",
            reason = "invalid_ticket",
            "Session file preview"
        );
        return (
            command_error_msg(raw_cid, "invalid_command", "Invalid ticket"),
            None,
        );
    };
    let Some(api_token) = api_token.filter(|t| !t.trim().is_empty()) else {
        tracing::info!(
            session_id = %session,
            outcome = "rejected",
            reason = "missing_api_token",
            "Session file preview"
        );
        return (
            command_error_msg(raw_cid, "unavailable", "File unavailable"),
            None,
        );
    };

    let reply = json!({
        "type": "command_result",
        "command_id": raw_cid,
        "ok": true,
        "result": {
            "mode": "stream",
            "size": size,
            "segment_bytes": segment_bytes,
        },
    });
    let job = UploadJob {
        session: session.to_owned(),
        ticket,
        api_url: api_url.to_owned(),
        api_token: api_token.to_owned(),
        file: Arc::new(file),
        stamp,
        segment_bytes,
        compress: should_compress_path(path),
        started_at,
    };
    (Message::Text(reply.to_string().into()), Some(job))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_policy_denylist_and_symlinks_and_hardlinks() {
        fn read(home: &Path, cwd: &Path, path: &str) -> Result<Vec<u8>, OpenError> {
            use std::io::Read;
            let mut bytes = Vec::new();
            open(home, cwd, path)?.read_to_end(&mut bytes).unwrap();
            Ok(bytes)
        }
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let cwd = home.join("git/demo");
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::create_dir_all(home.join("git/blog/my-post")).unwrap();
        std::fs::write(home.join("git/blog/my-post/index.html"), b"<h1>hi</h1>").unwrap();
        std::fs::write(home.join("git/blog/my-post/meta.json"), b"{}").unwrap();
        std::fs::create_dir_all(cwd.join("src/library")).unwrap();
        std::fs::write(cwd.join("src/library/mod.rs"), b"pub fn ok() {}").unwrap();
        std::fs::write(cwd.join("tokenizer.py"), b"tok").unwrap();
        std::fs::write(cwd.join("design-tokens.css"), b":root{}").unwrap();
        std::fs::write(cwd.join(".env.example"), b"FOO=").unwrap();
        std::fs::write(cwd.join("id_ed25519.pub"), b"ssh-ed25519 AAA").unwrap();
        std::fs::write(cwd.join("notes.asc"), b"pgp").unwrap();
        std::fs::write(cwd.join("demo.md"), b"ok").unwrap();

        // Cross-repo from $HOME cwd is allowed when linked.
        assert_eq!(
            read(
                home,
                home,
                home.join("git/blog/my-post/index.html").to_str().unwrap()
            )
            .unwrap(),
            b"<h1>hi</h1>"
        );
        // Former false positives are now allowed.
        for name in [
            "src/library/mod.rs",
            "tokenizer.py",
            "design-tokens.css",
            ".env.example",
            "id_ed25519.pub",
            "notes.asc",
            "demo.md",
        ] {
            assert!(open(home, &cwd, name).is_ok(), "should allow {name}");
        }
        // Hardlinks are allowed (no nlink == 1 restriction).
        std::fs::write(home.join("shared.md"), b"hardlink-ok").unwrap();
        std::fs::hard_link(home.join("shared.md"), cwd.join("alias.md")).unwrap();
        assert_eq!(read(home, &cwd, "alias.md").unwrap(), b"hardlink-ok");

        // Symlink to a harmless file resolves and opens.
        std::os::unix::fs::symlink(
            home.join("git/blog/my-post/index.html"),
            cwd.join("linked.html"),
        )
        .unwrap();
        assert_eq!(read(home, &cwd, "linked.html").unwrap(), b"<h1>hi</h1>");

        // Symlink to a sensitive file is rejected after canonicalization.
        std::fs::create_dir_all(home.join(".ssh")).unwrap();
        std::fs::write(home.join(".ssh/id_ed25519"), b"SECRET").unwrap();
        std::os::unix::fs::symlink(home.join(".ssh/id_ed25519"), cwd.join("innocent.txt")).unwrap();
        assert_eq!(
            open(home, &cwd, "innocent.txt").unwrap_err(),
            OpenError::SensitiveFile(".ssh")
        );

        // Dotfile traversal via `..` into `.ssh` is caught by `.ssh` directory rule.
        assert_eq!(
            open(home, &cwd, "../../.ssh/id_ed25519").unwrap_err(),
            OpenError::SensitiveFile(".ssh")
        );
        std::fs::write(home.join(".ssh/config"), b"Host *").unwrap();
        assert_eq!(
            open(home, &cwd, "../../.ssh/config").unwrap_err(),
            OpenError::SensitiveFile(".ssh")
        );

        // ~/Library is blocked, src/library is not.
        std::fs::create_dir_all(home.join("Library/Keychains")).unwrap();
        std::fs::write(home.join("Library/Keychains/login.db"), b"secret").unwrap();
        assert_eq!(
            open(home, &cwd, "~/Library/Keychains/login.db").unwrap_err(),
            OpenError::SensitiveFile("~/Library")
        );

        // Case-insensitive home & system checks (macOS APFS).
        assert_eq!(
            open(home, &cwd, "~/.SSH/config").unwrap_err(),
            OpenError::SensitiveFile(".ssh")
        );
        // Project-local credential dirs & provider logins are blocked anywhere.
        std::fs::create_dir_all(cwd.join(".aws")).unwrap();
        std::fs::write(cwd.join(".aws/credentials"), b"secret").unwrap();
        assert_eq!(
            open(home, &cwd, ".aws/credentials").unwrap_err(),
            OpenError::SensitiveFile(".aws")
        );
        std::fs::create_dir_all(cwd.join(".codex")).unwrap();
        std::fs::write(cwd.join(".codex/auth.json"), b"{}").unwrap();
        assert_eq!(
            open(home, &cwd, ".codex/auth.json").unwrap_err(),
            OpenError::SensitiveFile("~/.codex/auth.json")
        );
        // Directory opened directly succeeds via open_target, rejected for ParentDir.
        assert!(matches!(
            open_target(
                home,
                home,
                home.join("git/blog/my-post").to_str().unwrap(),
                true
            ),
            Ok(OpenedTarget::Directory { .. })
        ));
        assert_eq!(
            open_target(
                home,
                home,
                home.join("git/blog/my-post").to_str().unwrap(),
                false
            )
            .err()
            .unwrap(),
            OpenError::NestedDirectory
        );

        // File size cap still applies.
        File::create(cwd.join("huge"))
            .unwrap()
            .set_len(FILE_LIMIT + 1)
            .unwrap();
        assert_eq!(open(home, &cwd, "huge").unwrap_err(), OpenError::TooLarge);

        // Denied filenames / extensions / provider logins / system paths.
        for (rel, expected_rule) in [
            (".env", ".env"),
            (".env.local", ".env.*"),
            ("env.production", "env.production"),
            ("private.pem", "*.pem"),
            ("id_rsa", "id_rsa"),
            ("bundle.p12", "*.p12"),
            ("service-account-prod.json", "service-account*.json"),
            ("terraform.tfstate", "*.tfstate"),
            ("terraform.tfstate.backup", "*.tfstate.*"),
            ("AuthKey_ABC123.p8", "*.p8"),
            ("kubeconfig", "kubeconfig"),
            ("id_ed25519_sk", "SSH private key"),
            (".netrc", ".netrc"),
            (".npmrc", ".npmrc"),
        ] {
            std::fs::write(cwd.join(rel), b"no").unwrap();
            assert_eq!(
                open(home, &cwd, rel).unwrap_err(),
                OpenError::SensitiveFile(expected_rule),
                "{rel}"
            );
        }
        std::fs::create_dir_all(home.join(".codex")).unwrap();
        std::fs::write(home.join(".codex/auth.json"), b"{}").unwrap();
        assert_eq!(
            open(home, &cwd, "~/.codex/auth.json").unwrap_err(),
            OpenError::SensitiveFile("~/.codex/auth.json")
        );
        std::fs::create_dir_all(home.join(".claude")).unwrap();
        std::fs::write(home.join(".claude/.credentials.json"), b"{}").unwrap();
        assert_eq!(
            open(home, &cwd, "~/.claude/.credentials.json").unwrap_err(),
            OpenError::SensitiveFile("~/.claude/.credentials.json")
        );
        assert_eq!(
            open(home, &cwd, "/proc/self/environ").unwrap_err(),
            OpenError::SensitiveFile("/proc")
        );
        assert_eq!(
            open(home, &cwd, "missing.txt").unwrap_err(),
            OpenError::NotFound
        );
    }

    #[test]
    fn compress_extension_selection() {
        assert!(should_compress_path("Review.html"));
        assert!(should_compress_path("src/main.rs"));
        assert!(should_compress_path("notes.md"));
        assert!(should_compress_path("Makefile"));
        assert!(!should_compress_path("Compare.png"));
        assert!(!should_compress_path("clip.mp4"));
        assert!(!should_compress_path("deck.pptx"));
        assert!(!should_compress_path("report.PDF"));
    }

    #[test]
    fn inline_frame_and_mid_read_mutation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("demo.txt");
        let data = vec![b'a'; 70 * 1024];
        std::fs::write(&path, &data).unwrap();
        let file = File::open(&path).unwrap();
        let stamp = FileStamp::from_meta(&file.metadata().unwrap()).unwrap();
        let got = read_inline(&file, stamp).unwrap();
        assert_eq!(got, data);

        let id = Uuid::new_v4();
        let frame = encode_inline_frame(id, data.len() as u64, &got);
        assert_eq!(&frame[..16], id.as_bytes());
        assert_eq!(
            u64::from_be_bytes(frame[16..24].try_into().unwrap()),
            data.len() as u64
        );
        assert_eq!(&frame[24..], data.as_slice());

        std::fs::write(&path, b"changed").unwrap();
        assert_eq!(
            read_inline(&file, stamp).unwrap_err(),
            "changed_during_read"
        );
    }

    #[test]
    fn directory_listing_sorts_marks_denied_and_allows_direct_children() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let post_dir = home.join("git/drose_io/content/blog/my-post");
        std::fs::create_dir_all(post_dir.join("assets")).unwrap();
        std::fs::write(post_dir.join("meta.json"), b"{}").unwrap();
        std::fs::write(post_dir.join("index.html"), b"<h1>hello</h1>").unwrap();
        std::fs::write(post_dir.join("README.md"), b"# post").unwrap();
        std::fs::write(post_dir.join(".env"), b"KEY=1").unwrap();
        std::fs::write(post_dir.join("alpha.txt"), b"a").unwrap();

        let (dir_file, resolved) =
            match open_target(home, home, post_dir.to_str().unwrap(), true).unwrap() {
                OpenedTarget::Directory { file, resolved } => (file, resolved),
                _ => panic!("expected directory"),
            };
        let (entries, truncated) = read_directory_listing(&dir_file, &resolved, home).unwrap();
        assert!(!truncated);
        let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "index.html",
                "README.md",
                "assets",
                ".env",
                "alpha.txt",
                "meta.json"
            ]
        );
        let env_entry = entries.iter().find(|e| e.name == ".env").unwrap();
        assert!(!env_entry.previewable);
        assert_eq!(env_entry.blocked_reason, Some(".env"));
        let assets_entry = entries.iter().find(|e| e.name == "assets").unwrap();
        assert_eq!(assets_entry.kind, "dir");
        assert!(!assets_entry.previewable);
        let html_entry = entries.iter().find(|e| e.name == "index.html").unwrap();
        assert!(html_entry.previewable);
        assert_eq!(html_entry.size, Some(14));
    }

    #[test]
    fn zstd_streaming_segment_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("page.html");
        let data = "<html><body>hello world</body></html>\n".repeat(4000);
        let data_len = data.len() as u64;
        std::fs::write(&path, data.as_bytes()).unwrap();
        let file = File::open(&path).unwrap();
        let stamp = FileStamp::from_meta(&file.metadata().unwrap()).unwrap();
        let (tx, mut rx) = mpsc::channel(64);
        let wire = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let wire_reader = wire.clone();
        let handle = std::thread::spawn(move || {
            stream_segment_blocking(&file, stamp, 0, data_len, true, tx, wire_reader)
        });
        let mut compressed = Vec::new();
        while let Some(chunk) = rx.blocking_recv() {
            compressed.extend_from_slice(&chunk.unwrap());
        }
        handle.join().unwrap().unwrap();
        assert!(compressed.len() < data.len() / 10);
        assert_eq!(
            wire.load(std::sync::atomic::Ordering::Relaxed) as usize,
            compressed.len()
        );
        let decoded = zstd::stream::decode_all(compressed.as_slice()).unwrap();
        assert_eq!(decoded, data.as_bytes());
    }

    async fn spawn_put_collector() -> (
        String,
        tokio::sync::mpsc::UnboundedReceiver<(String, Vec<(String, String)>, Vec<u8>)>,
        Arc<std::sync::atomic::AtomicUsize>,
    ) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let accepts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let accepts_bg = accepts.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                accepts_bg.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let tx = tx.clone();
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 8192];
                    loop {
                        let header_end = loop {
                            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                                break pos;
                            }
                            let Ok(n) = sock.read(&mut tmp).await else {
                                return;
                            };
                            if n == 0 {
                                return;
                            }
                            buf.extend_from_slice(&tmp[..n]);
                        };
                        let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
                        let mut lines = head.split("\r\n");
                        let req_line = lines.next().unwrap_or("");
                        let path = req_line.split_whitespace().nth(1).unwrap_or("").to_string();
                        let mut headers = Vec::new();
                        let mut content_length: Option<usize> = None;
                        let mut chunked = false;
                        for line in lines {
                            if let Some((k, v)) = line.split_once(':') {
                                let kl = k.trim().to_ascii_lowercase();
                                let vl = v.trim().to_string();
                                if kl == "content-length" {
                                    content_length = vl.parse().ok();
                                } else if kl == "transfer-encoding"
                                    && vl.to_ascii_lowercase().contains("chunked")
                                {
                                    chunked = true;
                                }
                                headers.push((kl, vl));
                            }
                        }
                        let mut rest = buf[header_end + 4..].to_vec();
                        let (body, leftover) = if chunked {
                            let mut out = Vec::new();
                            let mut cursor = 0usize;
                            loop {
                                let line_end = loop {
                                    if let Some(pos) =
                                        rest[cursor..].windows(2).position(|w| w == b"\r\n")
                                    {
                                        break cursor + pos;
                                    }
                                    let Ok(n) = sock.read(&mut tmp).await else {
                                        return;
                                    };
                                    if n == 0 {
                                        return;
                                    }
                                    rest.extend_from_slice(&tmp[..n]);
                                };
                                let size_str =
                                    std::str::from_utf8(&rest[cursor..line_end]).unwrap().trim();
                                let chunk_size =
                                    usize::from_str_radix(size_str.split(';').next().unwrap(), 16)
                                        .unwrap();
                                cursor = line_end + 2;
                                if chunk_size == 0 {
                                    while rest.len() < cursor + 2 {
                                        let Ok(n) = sock.read(&mut tmp).await else {
                                            return;
                                        };
                                        if n == 0 {
                                            return;
                                        }
                                        rest.extend_from_slice(&tmp[..n]);
                                    }
                                    break (out, rest[cursor + 2..].to_vec());
                                }
                                while rest.len() < cursor + chunk_size + 2 {
                                    let Ok(n) = sock.read(&mut tmp).await else {
                                        return;
                                    };
                                    if n == 0 {
                                        return;
                                    }
                                    rest.extend_from_slice(&tmp[..n]);
                                }
                                out.extend_from_slice(&rest[cursor..cursor + chunk_size]);
                                cursor += chunk_size + 2;
                            }
                        } else {
                            let need = content_length.unwrap_or(0);
                            while rest.len() < need {
                                let Ok(n) = sock.read(&mut tmp).await else {
                                    return;
                                };
                                if n == 0 {
                                    return;
                                }
                                rest.extend_from_slice(&tmp[..n]);
                            }
                            let leftover = rest.split_off(need);
                            (rest, leftover)
                        };
                        buf = leftover;
                        let _ = tx.send((path, headers.clone(), body));
                        // Simulate WAN latency after the final byte so Content-Length
                        // body_stream drop races with the watchdog before 200 OK arrives.
                        if !headers.iter().any(|(k, _)| k == "content-encoding") {
                            tokio::time::sleep(Duration::from_millis(150)).await;
                        }
                        if sock
                            .write_all(
                                b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: keep-alive\r\n\r\n",
                            )
                            .await
                            .is_err()
                        {
                            return;
                        }
                    }
                });
            }
        });
        (format!("http://{addr}"), rx, accepts)
    }

    #[tokio::test]
    async fn prepare_and_upload_covers_inline_zstd_raw_multisegment_and_rejections() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let drop_dir = home.join("Drop");
        std::fs::create_dir_all(&drop_dir).unwrap();
        let db_path = home.join("shipper.db");
        let conn = crate::state::db::open_db(Some(&db_path)).unwrap();
        let session = Uuid::new_v4().hyphenated().to_string();

        let empty_path = drop_dir.join("empty.txt");
        let small_path = drop_dir.join("small.md");
        let html_path = drop_dir.join("Review.html");
        let bin_path = drop_dir.join("shot.png");
        let unlinked_path = drop_dir.join("secret_free.txt");

        let small_data = vec![b's'; 10 * 1024];
        let html_data = "<!doctype html><style>body{color:red}</style><p>hi</p>\n".repeat(13_000);
        let mut bin_data = vec![0u8; 1_100_000];
        for (i, b) in bin_data.iter_mut().enumerate() {
            *b = ((i * 31 + 17) % 251) as u8;
        }
        std::fs::write(&empty_path, b"").unwrap();
        std::fs::write(&small_path, &small_data).unwrap();
        std::fs::write(&html_path, html_data.as_bytes()).unwrap();
        std::fs::write(&bin_path, &bin_data).unwrap();
        std::fs::write(&unlinked_path, b"not linked").unwrap();

        let source =
            home.join("rollout-2026-12-19T12-00-00-019c638d-ea04-7983-a845-d0b68a77fa62.jsonl");
        let reply = format!(
            "[a]({}) [b]({}) [c]({}) [d]({})",
            empty_path.display(),
            small_path.display(),
            html_path.display(),
            bin_path.display()
        );
        let rows = [
            serde_json::json!({
                "timestamp": "2026-12-19T12:00:00Z",
                "type": "session_meta",
                "payload": {
                    "id": "019c638d-ea04-7983-a845-d0b68a77fa62",
                    "cwd": home.join("work"),
                    "originator": "codex_exec"
                }
            })
            .to_string(),
            serde_json::json!({
                "timestamp": "2026-12-19T12:00:01Z",
                "type": "response_item",
                "payload": {
                    "type": "message",
                    "role": "assistant",
                    "content": [{ "type": "output_text", "text": reply }]
                }
            })
            .to_string(),
        ];
        std::fs::write(&source, rows.join("\n") + "\n").unwrap();
        let parsed =
            crate::pipeline::parser::parse_session_file_with_provider(&source, 0, Some("codex"))
                .unwrap();
        crate::state::preview_links::observe_with_home(&conn, home, &session, &parsed);
        drop(conn);

        let (api_url, mut rx, accepts) = spawn_put_collector().await;
        let permits = Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_TRANSFERS));

        let make_frame = |path: &Path, seg_bytes: u64, with_sid: bool| {
            let mut f = serde_json::json!({
                "command_id": Uuid::new_v4().hyphenated().to_string(),
                "payload": {
                    "ticket": Uuid::new_v4().hyphenated().to_string(),
                    "path": path.to_string_lossy(),
                    "inline_max": INLINE_MAX_BYTES,
                    "segment_bytes": seg_bytes,
                }
            });
            if with_sid {
                f["session_id"] = serde_json::json!(session);
            }
            f
        };

        // 0-byte inline
        let (msg, job) = prepare_file_stream_with_home(
            &make_frame(&empty_path, SEGMENT_BYTES, true),
            &db_path,
            home,
            &api_url,
            Some("tok"),
        );
        assert!(job.is_none());
        let Message::Binary(bytes) = msg else {
            panic!("expected binary inline")
        };
        assert_eq!(bytes.len(), 24);
        assert_eq!(u64::from_be_bytes(bytes[16..24].try_into().unwrap()), 0);

        // 10 KiB inline
        let (msg, job) = prepare_file_stream_with_home(
            &make_frame(&small_path, SEGMENT_BYTES, true),
            &db_path,
            home,
            &api_url,
            Some("tok"),
        );
        assert!(job.is_none());
        let Message::Binary(bytes) = msg else {
            panic!("expected binary inline")
        };
        assert_eq!(&bytes[24..], small_data.as_slice());

        // 700+ KiB HTML single-segment zstd stream
        let (msg, job) = prepare_file_stream_with_home(
            &make_frame(&html_path, SEGMENT_BYTES, true),
            &db_path,
            home,
            &api_url,
            Some("tok"),
        );
        let Message::Text(text) = msg else {
            panic!("expected text open reply")
        };
        let val: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(val["ok"], true);
        assert_eq!(val["result"]["mode"], "stream");
        assert_eq!(val["result"]["size"], html_data.len() as u64);
        let permit = permits.clone().try_acquire_owned().unwrap();
        job.unwrap().run(permit).await;
        let (req_path, headers, body) = rx.recv().await.unwrap();
        assert!(req_path.ends_with("/0"));
        assert!(headers
            .iter()
            .any(|(k, v)| k == "content-encoding" && v == "zstd"));
        assert!(headers
            .iter()
            .any(|(k, v)| k == "x-agents-token" && v == "tok"));
        assert!(body.len() < html_data.len() / 2);
        assert_eq!(
            zstd::stream::decode_all(body.as_slice()).unwrap(),
            html_data.as_bytes()
        );

        // 1.1 MiB PNG identity stream with Content-Length (delayed 200 OK catches premature EOF abort)
        let (_, job) = prepare_file_stream_with_home(
            &make_frame(&bin_path, SEGMENT_BYTES, true),
            &db_path,
            home,
            &api_url,
            Some("tok"),
        );
        assert!(job.unwrap().run_inner().await.is_ok());
        let (req_path, headers, body) = rx.recv().await.unwrap();
        assert!(req_path.ends_with("/0"));
        assert!(!headers.iter().any(|(k, _)| k == "content-encoding"));
        assert!(headers
            .iter()
            .any(|(k, v)| k == "content-length" && v == &bin_data.len().to_string()));
        assert_eq!(body, bin_data);

        // Multi-segment HTML (256 KiB segments -> 3 PUT requests /0, /1, /2)
        let before_multi = accepts.load(std::sync::atomic::Ordering::SeqCst);
        let (_, job) = prepare_file_stream_with_home(
            &make_frame(&html_path, 256 * 1024, true),
            &db_path,
            home,
            &api_url,
            Some("tok"),
        );
        let permit = permits.clone().try_acquire_owned().unwrap();
        job.unwrap().run(permit).await;
        let mut reassembled = Vec::new();
        for seg in 0..3 {
            let (req_path, headers, body) = rx.recv().await.unwrap();
            assert!(req_path.ends_with(&format!("/{seg}")));
            assert!(headers
                .iter()
                .any(|(k, v)| k == "content-encoding" && v == "zstd"));
            reassembled.extend_from_slice(&zstd::stream::decode_all(body.as_slice()).unwrap());
        }
        assert_eq!(reassembled, html_data.as_bytes());
        assert_eq!(
            accepts.load(std::sync::atomic::Ordering::SeqCst),
            before_multi,
            "multi-segment PUTs should reuse the pooled keep-alive connection"
        );

        // Missing session_id rejected
        let (msg, job) = prepare_file_stream_with_home(
            &make_frame(&small_path, SEGMENT_BYTES, false),
            &db_path,
            home,
            &api_url,
            Some("tok"),
        );
        assert!(job.is_none());
        let Message::Text(text) = msg else {
            panic!("expected error")
        };
        assert!(text.contains("\"ok\":false"));

        // Unlinked file rejected
        let (msg, job) = prepare_file_stream_with_home(
            &make_frame(&unlinked_path, SEGMENT_BYTES, true),
            &db_path,
            home,
            &api_url,
            Some("tok"),
        );
        assert!(job.is_none());
        let Message::Text(text) = msg else {
            panic!("expected error")
        };
        assert!(text.contains("\"ok\":false"));
    }

    #[test]
    fn streamed_segment_aborts_on_mid_read_mutation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mutating.html");
        let data = vec![b'm'; 200 * 1024];
        std::fs::write(&path, &data).unwrap();
        let file = File::open(&path).unwrap();
        let stamp = FileStamp::from_meta(&file.metadata().unwrap()).unwrap();
        // Modify file in place with identical length before reading chunk 0.
        std::fs::write(&path, vec![b'x'; 200 * 1024]).unwrap();
        let (tx, mut rx) = mpsc::channel(16);
        let wire = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let res = stream_segment_blocking(&file, stamp, 0, data.len() as u64, true, tx, wire);
        // Same-second mtime could match on coarse FS; force truncation if still matching.
        if let Err(err) = res {
            assert_eq!(err, "changed_during_read");
            let mut saw_err = false;
            while let Some(item) = rx.blocking_recv() {
                if item.is_err() {
                    saw_err = true;
                }
            }
            assert!(saw_err);
        } else {
            std::fs::write(&path, b"short").unwrap();
            let (tx2, _rx2) = mpsc::channel(16);
            let wire2 = Arc::new(std::sync::atomic::AtomicU64::new(0));
            let res2 =
                stream_segment_blocking(&file, stamp, 0, data.len() as u64, false, tx2, wire2);
            assert_eq!(res2.unwrap_err(), "changed_during_read");
        }
    }
}
