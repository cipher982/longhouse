//! The native OMP session header: what a transcript says about itself, and the id Longhouse derives
//! from it. The source parser needs only this part of OMP, not its discovery or launch binding.

use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::Path;

use anyhow::{bail, Context, Result};
use serde_json::Value;
use uuid::Uuid;

const MAX_HEADER_SCAN_BYTES: u64 = 1024 * 1024;

pub(crate) const MAX_RECORD_BYTES: usize = 8 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OmpSessionHeader {
    pub native_id: String,
    pub cwd: String,
    pub timestamp: Option<String>,
    pub parent_session: Option<String>,
}

fn parse_record(line: &str) -> Option<Value> {
    serde_json::from_str(line.trim()).ok()
}

/// Read the native header without applying filename conventions. Explicit
/// `--resume <path>` accepts arbitrary filenames; the native layout predicate
/// applies its timestamp/id suffix check separately during discovery.
pub fn read_session_header(path: &Path) -> Result<OmpSessionHeader> {
    let metadata = fs::symlink_metadata(path)
        .with_context(|| format!("reading OMP source metadata: {}", path.display()))?;
    if !metadata.file_type().is_file() {
        bail!("OMP source is not a regular file: {}", path.display());
    }
    if let Some(header) = header_cache::lookup(path, &metadata) {
        return Ok(header);
    }
    let header = read_session_header_uncached(path)?;
    header_cache::store(path, &metadata, &header);
    Ok(header)
}

/// Session headers by file identity. Every transcript write event asks for
/// the header of the file it touched, and the open+read was ~6% of the
/// engine's busy samples with six live sessions in the steady-state soak. An
/// appended session file keeps its header; a file replaced by rename has a new
/// inode, and one rewritten in place shrinks first, so either reads afresh.
mod header_cache {
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;

    use super::OmpSessionHeader;

    const MAX_ENTRIES: usize = 4096;

    struct Entry {
        device: u64,
        inode: u64,
        len: u64,
        header: OmpSessionHeader,
    }

    static CACHE: Mutex<Option<HashMap<PathBuf, Entry>>> = Mutex::new(None);

    #[cfg(unix)]
    fn identity(metadata: &std::fs::Metadata) -> (u64, u64) {
        use std::os::unix::fs::MetadataExt;
        (metadata.dev(), metadata.ino())
    }

    #[cfg(not(unix))]
    fn identity(_metadata: &std::fs::Metadata) -> (u64, u64) {
        (0, 0)
    }

    pub(super) fn lookup(path: &Path, metadata: &std::fs::Metadata) -> Option<OmpSessionHeader> {
        if !cfg!(unix) {
            return None;
        }
        let (device, inode) = identity(metadata);
        let mut cache = CACHE.lock().ok()?;
        let entry = cache.as_mut()?.get_mut(path)?;
        if entry.device != device || entry.inode != inode || metadata.len() < entry.len {
            return None;
        }
        entry.len = metadata.len();
        Some(entry.header.clone())
    }

    pub(super) fn store(path: &Path, metadata: &std::fs::Metadata, header: &OmpSessionHeader) {
        if !cfg!(unix) {
            return;
        }
        let (device, inode) = identity(metadata);
        let Ok(mut cache) = CACHE.lock() else {
            return;
        };
        let cache = cache.get_or_insert_with(HashMap::new);
        if cache.len() >= MAX_ENTRIES && !cache.contains_key(path) {
            cache.clear();
        }
        cache.insert(
            path.to_path_buf(),
            Entry {
                device,
                inode,
                len: metadata.len(),
                header: header.clone(),
            },
        );
    }
}

/// Header failure that may resolve while OMP finishes flushing its first record.
#[derive(Debug)]
pub(crate) struct HeaderNotMaterialized(pub(crate) String);

impl std::fmt::Display for HeaderNotMaterialized {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for HeaderNotMaterialized {}

pub(crate) fn is_transient_header_error(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause.is::<HeaderNotMaterialized>()
            || cause
                .downcast_ref::<std::io::Error>()
                .is_some_and(|io_err| io_err.kind() == std::io::ErrorKind::NotFound)
    })
}

fn read_session_header_uncached(path: &Path) -> Result<OmpSessionHeader> {
    let file =
        File::open(path).with_context(|| format!("opening OMP source: {}", path.display()))?;
    read_session_header_from(file, path)
}

/// Read the session header from transcript bytes. `label` names the source in
/// errors; it is never opened.
pub fn read_session_header_from(
    source: impl std::io::Read,
    label: &Path,
) -> Result<OmpSessionHeader> {
    let path = label;
    let mut reader = BufReader::new(source);
    let mut line = String::new();
    let mut scanned = 0_u64;
    loop {
        line.clear();
        let bytes = reader.read_line(&mut line)?;
        if bytes == 0 {
            return Err(HeaderNotMaterialized(format!(
                "OMP source has no session header: {}",
                path.display()
            ))
            .into());
        }
        scanned = scanned.saturating_add(bytes as u64);
        if scanned > MAX_HEADER_SCAN_BYTES {
            bail!("OMP session header exceeds scan limit: {}", path.display());
        }
        if line.trim().is_empty() {
            continue;
        }
        let Some(value) = parse_record(&line) else {
            if !line.ends_with('\n') {
                return Err(HeaderNotMaterialized("malformed OMP header".to_string()).into());
            }
            bail!("malformed OMP header");
        };
        let kind = value
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if kind == "title" {
            continue;
        }
        if kind != "session" {
            bail!("OMP source does not begin with a session header");
        }
        if let Some(provider) = value
            .get("provider")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|provider| !provider.is_empty())
        {
            anyhow::ensure!(
                matches!(
                    provider.to_ascii_lowercase().as_str(),
                    "omp" | "oh-my-pi" | "@oh-my-pi/pi-coding-agent"
                ),
                "OMP session header contains foreign provider metadata: {provider}"
            );
        }
        let native_id = value
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| anyhow::anyhow!("OMP session header has no opaque id"))?
            .to_string();
        let cwd = value
            .get("cwd")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| anyhow::anyhow!("OMP session header has no cwd"))?
            .to_string();
        return Ok(OmpSessionHeader {
            native_id,
            cwd,
            timestamp: value
                .get("timestamp")
                .and_then(Value::as_str)
                .map(str::to_string),
            parent_session: value
                .get("parentSession")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string),
        });
    }
}

/// Longhouse identity is derived from OMP's opaque native id only. A native
/// file move therefore keeps the same Longhouse session while its exact source
/// path and source epoch remain independent facts.
pub fn deterministic_session_id(native_id: &str) -> String {
    Uuid::new_v5(
        &Uuid::NAMESPACE_URL,
        format!("longhouse:omp:{native_id}").as_bytes(),
    )
    .to_string()
}
