//! Click-to-read transcript files. Walk from a trusted directory descriptor so
//! replacing a parent with a symlink during a read cannot escape the workspace.
//!
//! Small files (<= `INLINE_MAX_BYTES`, including 0-byte files) return as a
//! single binary WebSocket frame so they hit the `RTT_b + RTT_e` floor with no
//! extra HTTP handshake. Larger files reply on the WebSocket as soon as the
//! file is opened and stream raw or zstd-compressed bytes over dedicated
//! keep-alive HTTP PUT segments (<= `SEGMENT_BYTES` each to stay below
//! Cloudflare's 100 MB request-body cap).
use std::fs::File;
use std::io::Write;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::{Component, Path};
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
            && meta.nlink() == 1
            && meta.modified().ok() == Some(self.modified)
            && meta.ctime() == self.ctime
            && meta.ctime_nsec() == self.ctime_nsec
    }
}

/// Allow exact `~/.local/state/hatch/runs/hatch_<id>/result.txt` so Hatch
/// review links written by an assistant preview without opening `.local`.
fn is_hatch_result_path(relative: &Path) -> bool {
    let parts: Vec<&str> = relative
        .components()
        .filter_map(|c| match c {
            Component::Normal(os) => os.to_str(),
            _ => None,
        })
        .collect();
    if parts.len() != 6 || relative.components().count() != 6 {
        return false;
    }
    let id = parts[4];
    parts[0] == ".local"
        && parts[1] == "state"
        && parts[2] == "hatch"
        && parts[3] == "runs"
        && parts[5] == "result.txt"
        && id.starts_with("hatch_")
        && id.len() > "hatch_".len()
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'.')
        && !id.contains("..")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OpenError {
    NotAuthorized,
    NotFound,
    PolicyRejected,
    Hardlink,
    TooLarge,
    OpenFailed,
}

impl OpenError {
    fn reason(self) -> &'static str {
        match self {
            Self::NotAuthorized => "not_authorized",
            Self::NotFound => "not_found",
            Self::PolicyRejected => "policy_rejected",
            Self::Hardlink => "hardlink",
            Self::TooLarge => "too_large",
            Self::OpenFailed => "open_failed",
        }
    }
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
            .user_agent(format!("longhouse-engine/{}", env!("CARGO_PKG_VERSION")))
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

fn open(home: &Path, cwd: &Path, path: &str) -> Result<File, OpenError> {
    let target = if let Some(rest) = path.strip_prefix("~/") {
        home.join(rest)
    } else {
        cwd.join(path)
    };
    let relative = target
        .strip_prefix(home)
        .map_err(|_| OpenError::PolicyRejected)?;
    let project = cwd.strip_prefix(home).ok();
    let in_project =
        project.is_some_and(|p| p.components().next().is_some()) && target.starts_with(cwd);
    let hatch_result = is_hatch_result_path(relative);
    if !(relative.starts_with("Drop") || in_project || hatch_result) {
        return Err(OpenError::PolicyRejected);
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
            | "p8"
            | "tfstate"
    ) {
        return Err(OpenError::PolicyRejected);
    }
    // Run all lexical policy checks before opening any directory descriptor so
    // name rejections do not depend on whether parent directories exist.
    let mut names: Vec<std::ffi::CString> = Vec::new();
    for (idx, part) in relative.components().enumerate() {
        let Component::Normal(name) = part else {
            return Err(OpenError::PolicyRejected);
        };
        let name = name.to_str().ok_or(OpenError::PolicyRejected)?;
        let lower = name.to_ascii_lowercase();
        let allow_dot_local = hatch_result && idx == 0 && name == ".local";
        if (name.starts_with('.') && !allow_dot_local)
            || matches!(
                lower.as_str(),
                "library"
                    | "appdata"
                    | "id_rsa"
                    | "id_ed25519"
                    | "id_dsa"
                    | "id_ecdsa"
                    | "kubeconfig"
                    | "env.production"
            )
            || lower.starts_with("id_rsa.")
            || lower.starts_with("id_ed25519.")
            || (lower.starts_with("id_") && lower.ends_with("_sk"))
            || (lower.starts_with("service-account") && lower.ends_with(".json"))
            || lower.contains(".tfstate.")
            || ["credential", "secret", "token", "password", "private_key"]
                .iter()
                .any(|key| lower.contains(key))
        {
            return Err(OpenError::PolicyRejected);
        }
        names.push(std::ffi::CString::new(name).map_err(|_| OpenError::PolicyRejected)?);
    }
    let mut file = File::open(home).map_err(|_| OpenError::OpenFailed)?;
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
                Some(libc::ELOOP) => OpenError::PolicyRejected,
                _ => OpenError::OpenFailed,
            });
        }
        // SAFETY: openat returned a new owned descriptor.
        file = unsafe { File::from_raw_fd(fd) };
    }
    let meta = file.metadata().map_err(|_| OpenError::OpenFailed)?;
    if !meta.is_file() {
        return Err(OpenError::PolicyRejected);
    }
    if meta.nlink() != 1 {
        return Err(OpenError::Hardlink);
    }
    if meta.len() > FILE_LIMIT {
        return Err(OpenError::TooLarge);
    }
    Ok(file)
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
    let Some(cwd) = crate::state::preview_links::authorized_cwd(&conn, home, session, path) else {
        tracing::info!(
            session_id = %session,
            outcome = "rejected",
            reason = OpenError::NotAuthorized.reason(),
            "Session file preview"
        );
        return (
            command_error_msg(raw_cid, "unavailable", "File unavailable"),
            None,
        );
    };
    let file = match open(home, Path::new(&cwd), path) {
        Ok(file) => file,
        Err(err) => {
            tracing::info!(
                session_id = %session,
                outcome = "rejected",
                reason = err.reason(),
                "Session file preview"
            );
            let code = match err {
                OpenError::TooLarge => "too_large",
                OpenError::PolicyRejected | OpenError::Hardlink => "policy_rejected",
                _ => "unavailable",
            };
            return (command_error_msg(raw_cid, code, "File unavailable"), None);
        }
    };
    let Ok(meta) = file.metadata() else {
        tracing::info!(
            session_id = %session,
            outcome = "rejected",
            reason = "stat_failed",
            "Session file preview"
        );
        return (
            command_error_msg(raw_cid, "unavailable", "File unavailable"),
            None,
        );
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
    fn preview_scope() {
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
            assert!(read(home, &cwd, name).is_err());
        }
        std::fs::write(home.join("outside.md"), b"no").unwrap();
        std::fs::hard_link(home.join("outside.md"), cwd.join("alias.md")).unwrap();
        assert_eq!(
            read(home, &cwd, "alias.md").unwrap_err(),
            OpenError::Hardlink
        );
        assert!(read(home, &cwd, home.join("outside.md").to_str().unwrap()).is_err());
        let other = home.join("Code/demo");
        std::fs::create_dir_all(&other).unwrap();
        for name in ["report.pptx", "page.html", "model.unknown", "Makefile"] {
            std::fs::write(other.join(name), b"ok").unwrap();
            assert!(open(home, &other, name).is_ok());
            assert!(open(home, home, other.join(name).to_str().unwrap()).is_err());
        }
        File::create(cwd.join("huge"))
            .unwrap()
            .set_len(FILE_LIMIT + 1)
            .unwrap();
        assert_eq!(open(home, &cwd, "huge").unwrap_err(), OpenError::TooLarge);
        for name in [
            ".env.txt",
            "credentials.txt",
            "private.pem",
            "id_rsa",
            "bundle.p12",
        ] {
            std::fs::write(cwd.join(name), b"no").unwrap();
            assert_eq!(
                open(home, &cwd, name).unwrap_err(),
                OpenError::PolicyRejected
            );
        }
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
    fn hatch_result_allowlist_and_sensitive_names() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let cwd = home.join("git/demo");
        std::fs::create_dir_all(&cwd).unwrap();
        let run_dir = home.join(".local/state/hatch/runs/hatch_20261219T000000Z_abc123");
        std::fs::create_dir_all(&run_dir).unwrap();
        std::fs::write(run_dir.join("result.txt"), b"review ok").unwrap();
        std::fs::write(run_dir.join("request.txt"), b"no").unwrap();
        std::fs::write(run_dir.join("stdout.jsonl"), b"no").unwrap();
        let nested = run_dir.join("sub");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(nested.join("result.txt"), b"no").unwrap();

        let ok_path = run_dir.join("result.txt");
        assert!(open(home, &cwd, ok_path.to_str().unwrap()).is_ok());
        assert_eq!(
            open(home, &cwd, run_dir.join("request.txt").to_str().unwrap()).unwrap_err(),
            OpenError::PolicyRejected
        );
        assert_eq!(
            open(home, &cwd, run_dir.join("stdout.jsonl").to_str().unwrap()).unwrap_err(),
            OpenError::PolicyRejected
        );
        assert_eq!(
            open(home, &cwd, nested.join("result.txt").to_str().unwrap()).unwrap_err(),
            OpenError::PolicyRejected
        );
        std::fs::write(home.join(".local/other.txt"), b"no").unwrap();
        assert_eq!(
            open(home, &cwd, home.join(".local/other.txt").to_str().unwrap()).unwrap_err(),
            OpenError::PolicyRejected
        );
        for name in [
            "service-account-prod.json",
            "terraform.tfstate",
            "terraform.tfstate.backup",
            "AuthKey_ABC123.p8",
            "kubeconfig",
            "id_ed25519_sk",
            "env.production",
        ] {
            std::fs::write(cwd.join(name), b"no").unwrap();
            assert_eq!(
                open(home, &cwd, name).unwrap_err(),
                OpenError::PolicyRejected,
                "{name}"
            );
        }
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
