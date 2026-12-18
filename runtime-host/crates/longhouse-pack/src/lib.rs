//! Read-only pack-v1 base for immutable objects. New files remain loose. A recipe
//! alternates length-prefixed literal spans and references into zstd blocks.
//! Only a raw record can itself be a recipe, to share embedded media.

use std::collections::VecDeque;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::SystemTime;

use anyhow::{bail, ensure, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use rusqlite::{limits::Limit, Connection, OpenFlags, OptionalExtension};
use sha2::{Digest, Sha256};

pub const LIMIT: usize = 128 << 20;
pub const B64: u64 = 1 << 62;
pub const RECORD: u64 = 1 << 61;
pub const ADDRESS: u64 = RECORD - 1;

/// A negative level denotes an original frame without a checksum.
pub fn compress(payload: &[u8], level: i32) -> Result<Vec<u8>> {
    ensure!(
        matches!(level.unsigned_abs(), 3 | 5 | 7),
        "invalid recipe level"
    );
    ensure!(payload.len() <= LIMIT, "object exceeds pack limit");
    let mut encoder = zstd::bulk::Compressor::new(level.abs())?;
    encoder.include_checksum(level > 0)?;
    Ok(encoder.compress(payload)?)
}

unsafe extern "C" {
    fn lh_pack_compress_156(
        dst: *mut u8,
        capacity: usize,
        src: *const u8,
        len: usize,
        level: i32,
    ) -> usize;
}

/// Historic recipes reproduce the compressed frame, including the exact bytes
/// chosen by the original match finder. Only that encoder runs here.
pub fn compress_legacy(payload: &[u8], level: i32) -> Result<Vec<u8>> {
    ensure!(
        matches!(level.unsigned_abs(), 3 | 5 | 7),
        "invalid recipe level"
    );
    ensure!(payload.len() <= LIMIT, "object exceeds pack limit");
    let mut out = Vec::with_capacity(zstd::zstd_safe::compress_bound(payload.len()));
    // SAFETY: the C bridge only reads the provided slice and writes to a
    // separate allocation with the supplied capacity. It retains no pointers.
    let size = unsafe {
        lh_pack_compress_156(
            out.as_mut_ptr(),
            out.capacity(),
            payload.as_ptr(),
            payload.len(),
            level,
        )
    };
    ensure!(size != 0 && size <= out.capacity(), "legacy encoder failed");
    // SAFETY: a successful one-shot compression initialized exactly size bytes.
    unsafe {
        out.set_len(size);
    }
    Ok(out)
}

fn take<'a>(input: &mut &'a [u8], n: usize) -> Result<&'a [u8]> {
    let (head, rest) = input.split_at_checked(n).context("truncated pack item")?;
    *input = rest;
    Ok(head)
}

fn literal<'a>(input: &mut &'a [u8]) -> Result<&'a [u8]> {
    let len = u32::from_le_bytes(take(input, 4)?.try_into()?);
    take(input, len as usize)
}

pub struct Reader {
    db: Connection,
    blocks: VecDeque<(u64, Vec<u8>)>,
    capacity: usize,
    used: usize,
}

impl Reader {
    pub fn open(path: &Path, cache_bytes: usize) -> Result<Self> {
        let db = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        db.execute_batch("PRAGMA trusted_schema=OFF; PRAGMA query_only=ON;")?;
        // Bound SQLite allocations before reading any potentially damaged BLOB.
        db.set_limit(
            Limit::SQLITE_LIMIT_LENGTH,
            (zstd::zstd_safe::compress_bound(LIMIT) + 1024) as i32,
        )?;
        Ok(Self {
            db,
            blocks: VecDeque::new(),
            capacity: cache_bytes,
            used: 0,
        })
    }

    fn block(&mut self, id: u64) -> Result<Vec<u8>> {
        let compressed: Vec<u8> = self
            .db
            .prepare_cached("SELECT data FROM blocks WHERE id=?")?
            .query_row([id], |row| row.get(0))?;
        let Ok(Some(len)) = zstd::zstd_safe::get_frame_content_size(&compressed) else {
            bail!("missing pack block frame size");
        };
        ensure!(len <= LIMIT as u64, "pack block exceeds limit");
        let block = zstd::bulk::decompress(&compressed, len as usize)?;
        ensure!(block.len() == len as usize, "pack block size mismatch");
        Ok(block)
    }

    fn item(&mut self, address: u64) -> Result<Vec<u8>> {
        ensure!(address <= ADDRESS, "invalid pack address");
        let id = address >> 32;
        let offset = address as u32 as usize;
        let block = if let Some(pos) = self.blocks.iter().position(|(num, _)| *num == id) {
            self.blocks.remove(pos).unwrap().1
        } else {
            let block = self.block(id)?;
            self.used += block.len();
            block
        };
        let data = block
            .get(offset..)
            .context("invalid pack offset")
            .and_then(|mut tail| literal(&mut tail).map(<[u8]>::to_vec));
        self.blocks.push_back((id, block));
        while self.used > self.capacity {
            self.used -= self.blocks.pop_front().unwrap().1.len();
        }
        data
    }

    fn expand(&mut self, mut recipe: &[u8], nested: bool) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        loop {
            let data = literal(&mut recipe)?;
            ensure!(data.len() <= LIMIT - out.len(), "oversize pack literal");
            out.extend_from_slice(data);
            if recipe.is_empty() {
                return Ok(out);
            }
            let ptr = u64::from_le_bytes(take(&mut recipe, 8)?.try_into()?);
            ensure!(ptr >> 63 == 0, "invalid pack reference");
            let mut data = self.item(ptr & ADDRESS)?;
            if ptr & RECORD != 0 {
                ensure!(!nested, "invalid nested record");
                data = self.expand(&data, true)?;
            }
            if ptr & B64 != 0 {
                let len = data.len().div_ceil(3) * 4;
                ensure!(len <= LIMIT - out.len(), "oversize base64 reference");
                let offset = out.len();
                out.resize(offset + len, 0);
                STANDARD.encode_slice(data, &mut out[offset..])?;
            } else {
                ensure!(data.len() <= LIMIT - out.len(), "oversize pack reference");
                out.extend_from_slice(&data);
            }
        }
    }

    pub fn decode(
        &mut self,
        digest: &[u8],
        size: usize,
        level: i32,
        address: u64,
    ) -> Result<Vec<u8>> {
        ensure!(
            digest.len() == 32 && size <= LIMIT,
            "invalid packed object metadata"
        );
        let item = self.item(address)?;
        let matches = |bytes: &[u8]| bytes.len() == size && &Sha256::digest(bytes)[..] == digest;
        let data = if level == 0 {
            item
        } else {
            let payload = self.expand(&item, false)?;
            let encoded = compress(&payload, level)?;
            if matches(&encoded) {
                return Ok(encoded);
            }
            compress_legacy(&payload, level)?
        };
        ensure!(matches(&data), "packed object hash or size mismatch");
        Ok(data)
    }

    pub fn get(&mut self, kind: &str, digest: &[u8], bound: usize) -> Result<Vec<u8>> {
        let (size, level, address) = self
            .db
            .prepare_cached(
                "SELECT size,level,address FROM files WHERE kind=? AND digest=? LIMIT 1",
            )?
            .query_row((kind, digest), |row| {
                Ok((row.get::<_, usize>(0)?, row.get(1)?, row.get(2)?))
            })
            .optional()?
            .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?;
        ensure!(size <= bound, "packed object exceeds read bound");
        self.decode(digest, size, level, address)
    }
}

/// A fixed budget across *all* tenants and blocking workers. Readers are checked
/// out while decoding so independent reads don't serialize on a shared lock.
static IDLE: Mutex<VecDeque<(Identity, Reader)>> = Mutex::new(VecDeque::new());

#[derive(PartialEq)]
struct Identity {
    path: PathBuf,
    size: u64,
    modified: SystemTime,
    #[cfg(unix)]
    inode: (u64, u64, i64, i64),
}

impl Identity {
    fn new(path: PathBuf) -> Result<Self> {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        let meta = path.symlink_metadata()?;
        ensure!(meta.is_file(), "invalid pack database");
        Ok(Self {
            path,
            size: meta.len(),
            modified: meta.modified()?,
            #[cfg(unix)]
            inode: (meta.dev(), meta.ino(), meta.ctime(), meta.ctime_nsec()),
        })
    }
}

/// Only the original canonical key may resolve to a packed object. A missing
/// file or index entry reports NotFound. Corruption and unsafe paths are fatal.
pub fn read_packed(root: &Path, key: &str, bound: usize) -> Result<Vec<u8>> {
    let kind = key.split('/').next().unwrap_or_default();
    let name = Path::new(key)
        .file_stem()
        .and_then(|s| s.to_str())
        .context("invalid object key")?;
    let mut digest = [0; 32];
    hex::decode_to_slice(name, &mut digest)?;
    ensure!(
        !name.bytes().any(|b| b.is_ascii_uppercase()),
        "noncanonical digest"
    );
    let canonical = match kind {
        "raw" | "render" => format!("{kind}/v2/{}/{name}.zst", &name[..2]),
        "media" => format!("media/v2/sha256/{}/{}/{name}.bin", &name[..2], &name[2..4]),
        _ => bail!("unknown pack object kind"),
    };
    ensure!(key == canonical, "noncanonical object key");
    let dir = root.canonicalize()?.join("pack-v1");
    ensure!(dir.symlink_metadata()?.is_dir(), "invalid pack directory");
    let db = if kind == "render" {
        "render.db"
    } else {
        "source.db"
    };
    let id = Identity::new(dir.join(db))?;
    let cached = {
        let mut idle = IDLE.lock().unwrap();
        idle.iter()
            .position(|(key, _)| key == &id)
            .and_then(|index| idle.remove(index))
    };
    let mut reader = match cached {
        Some((_, reader)) => reader,
        None => Reader::open(&id.path, 8 << 20)?,
    };
    let data = reader.get(kind, &digest, bound)?;
    let mut idle = IDLE.lock().unwrap();
    if idle.len() >= 4 {
        idle.pop_front();
    }
    idle.push_back((id, reader));
    Ok(data)
}

pub fn is_missing(err: &anyhow::Error) -> bool {
    err.downcast_ref::<io::Error>()
        .is_some_and(|e| e.kind() == io::ErrorKind::NotFound)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    const FIRST: u64 = 1 << 32;

    fn bytes(data: &[u8]) -> Vec<u8> {
        [(data.len() as u32).to_le_bytes().as_slice(), data].concat()
    }

    fn reference(prefix: &[u8], ptr: u64, suffix: &[u8]) -> Vec<u8> {
        [bytes(prefix), ptr.to_le_bytes().to_vec(), bytes(suffix)].concat()
    }

    fn fixture(root: &Path, kind: &str, original: &[u8], level: i32, items: &[Vec<u8>]) -> PathBuf {
        let dir = root.join("pack-v1");
        fs::create_dir_all(&dir).unwrap();
        let name = if kind == "render" {
            "render.db"
        } else {
            "source.db"
        };
        let path = dir.join(name);
        let db = Connection::open(&path).unwrap();
        db.execute_batch("CREATE TABLE blocks(id INTEGER PRIMARY KEY,data BLOB);
            CREATE TABLE files(kind TEXT,digest BLOB,size INTEGER,level INTEGER,address INTEGER,path TEXT);").unwrap();
        for (i, item) in items.iter().enumerate() {
            db.execute(
                "INSERT INTO blocks VALUES (?,?)",
                (i + 1, zstd::bulk::compress(&bytes(item), 6).unwrap()),
            )
            .unwrap();
        }
        db.execute(
            "INSERT INTO files VALUES (?,?,?,?,?,NULL)",
            (
                kind,
                Sha256::digest(original).to_vec(),
                original.len(),
                level,
                FIRST,
            ),
        )
        .unwrap();
        path
    }

    #[test]
    fn reconstructs_a_recipe_that_changed_between_encoders() {
        // Hash and size measured using the original 1.5.6 compressor.
        let mut payload = Vec::new();
        for i in 0..60 {
            payload.extend_from_slice(
                format!(
                    r#"{{"role":"user","content":"task {}","index":{},"digest":"{}","more":"{}"}}"#,
                    i % 17,
                    i,
                    hex::encode(Sha256::digest(format!("test{i}/0"))),
                    "repeat".repeat(i % 11)
                )
                .as_bytes(),
            );
        }
        let hash = "1c6117610ac99b16fe742f79f782088a35a5c8e111dc0676d01a80190df834dc";
        let original = compress_legacy(&payload, 3).unwrap();
        assert_eq!(hex::encode(Sha256::digest(&original)), hash);
        assert_eq!(original.len(), 2686);
        assert_eq!(zstd::zstd_safe::version_number(), 10600);
        assert_ne!(compress(&payload, 3).unwrap(), original);
        let dir = tempfile::tempdir().unwrap();
        fixture(dir.path(), "raw", &original, 3, &[bytes(&payload)]);
        let key = format!("raw/v2/{}/{hash}.zst", &hash[..2]);
        assert_eq!(read_packed(dir.path(), &key, LIMIT).unwrap(), original);
    }

    #[test]
    fn legacy_encoder_fixture_and_opaque_frames_roundtrip() {
        // Fixed checksum-bearing level-3 frame from the 1.5.6 pack encoder.
        let payload=br#"{"role":"user","content":"task 0","index":0,"digest":"3188a6045bdd9c1cd3d18706a18b64f0203126a18f4d6abd4031daa6b40bd96d","more":""}"#;
        let original=hex::decode("28b52ffd2482750300a2c7181a7049dcee2a9e888c50882f4bfcffafc16f88127ad56f3afdcf108b3fbd5d3bbc9cf5608547e92ea7c1c36a950f62a4410391a30ae52a0a50b2e195eb60568183ba08a5793d20f00ba6279a19e1e50828bc4d9e9eb04e585b2f77fd104f6f4373570402008d194f3e985099159314").unwrap();
        let hash = hex::encode(Sha256::digest(&original));
        for (level, item) in [(3, bytes(payload)), (0, original.clone())] {
            let dir = tempfile::tempdir().unwrap();
            fixture(dir.path(), "render", &original, level, &[item]);
            let key = format!("render/v2/{}/{hash}.zst", &hash[..2]);
            assert_eq!(
                read_packed(dir.path(), &key, original.len()).unwrap(),
                original
            );
            assert!(read_packed(dir.path(), &key, original.len() - 1).is_err());
            assert!(read_packed(dir.path(), &format!("render/../{key}"), LIMIT).is_err());
        }
    }

    #[test]
    fn shared_image_nested_record_and_signed_levels() {
        let dir = tempfile::tempdir().unwrap();
        let raw = br#"{"image":"AP8="}"#;
        let original = compress(raw, -5).unwrap();
        let recipe = reference(b"", (2 * FIRST) | RECORD, b"");
        let record = reference(br#"{"image":""#, (3 * FIRST) | B64, br#""}"#);
        let path = fixture(
            dir.path(),
            "raw",
            &original,
            -5,
            &[recipe, record, vec![0, 255]],
        );
        let digest = Sha256::digest(&original);
        let mut reader = Reader::open(&path, 0).unwrap();
        assert_eq!(reader.get("raw", &digest, LIMIT).unwrap(), original);
        assert_eq!(reader.used, 0);
        for ptr in [0, FIRST + 12, FIRST + u64::from(u32::MAX), RECORD | FIRST] {
            assert!(reader.decode(&digest, original.len(), -5, ptr).is_err());
        }
        assert!(reader.decode(&digest, original.len(), 5, FIRST).is_err());
        assert!(reader
            .decode(&digest, original.len(), i32::MIN, FIRST)
            .is_err());
        assert!(reader
            .expand(&reference(b"", FIRST | RECORD, b""), true)
            .is_err());
        assert_eq!(reader.get("raw", &digest, LIMIT).unwrap(), original);
    }

    #[test]
    fn a_different_tenant_or_replaced_pack_cannot_use_a_cached_block() {
        let dir = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        let original = b"first";
        let hash = hex::encode(Sha256::digest(original));
        let key = format!("media/v2/sha256/{}/{}/{hash}.bin", &hash[..2], &hash[2..4]);
        let path = fixture(dir.path(), "media", original, 0, &[original.to_vec()]);
        assert_eq!(read_packed(dir.path(), &key, LIMIT).unwrap(), original);
        assert!(is_missing(
            &read_packed(second.path(), &key, LIMIT).unwrap_err()
        ));
        let corrupt = fixture(second.path(), "media", original, 0, &[b"wrong".to_vec()]);
        assert!(!is_missing(
            &read_packed(second.path(), &key, LIMIT).unwrap_err()
        ));
        fs::rename(&corrupt, &path).unwrap();
        assert!(read_packed(dir.path(), &key, LIMIT).is_err());
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(path, corrupt).unwrap();
            assert!(read_packed(second.path(), &key, LIMIT)
                .unwrap_err()
                .to_string()
                .contains("invalid pack database"));
        }
    }
}
