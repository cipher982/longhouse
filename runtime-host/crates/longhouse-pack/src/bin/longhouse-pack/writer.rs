use super::{
    digest, entries, file_hash,
    format::{Builder, Item},
    readonly, safe_relative, verify, RENDER, SOURCE,
};
use anyhow::{ensure, Context, Result};
use longhouse_pack::{Reader, LIMIT};
use rayon::prelude::*;
use rusqlite::Connection;
use std::fs::{self, File};
use std::io::Read;
use std::path::Path;

// Decode frames concurrently, then consume them in catalog order to keep object
// placement deterministic. Don't queue an entire tenant's payloads in RAM.
struct Sink<'a> {
    db: &'a Connection,
    builder: Builder,
    batch: Vec<Item>,
    bytes: usize,
    count: u64,
}

impl Sink<'_> {
    fn add(&mut self, item: Item) -> Result<()> {
        self.bytes += item.data.len();
        self.batch.push(item);
        if self.bytes >= 8 << 20 || self.batch.len() >= 8 {
            self.drain()?;
        }
        Ok(())
    }
    fn drain(&mut self) -> Result<()> {
        let prepared: Vec<_> = self.batch.par_drain(..).map(Item::prepare).collect();
        self.bytes = 0;
        for item in prepared {
            self.builder.add(self.db, item?)?;
            self.count += 1;
            if self.count.is_multiple_of(25000) {
                eprintln!("built {} files", self.count);
            }
        }
        Ok(())
    }
}

fn read(path: &Path) -> Result<Vec<u8>> {
    ensure!(path.is_file(), "expected regular file {}", path.display());
    let mut data = Vec::new();
    File::open(path)?
        .take(LIMIT as u64 + 1)
        .read_to_end(&mut data)?;
    ensure!(data.len() <= LIMIT, "oversized file {}", path.display());
    Ok(data)
}

fn walk(root: &Path, dir: &Path, sink: &mut Sink) -> Result<()> {
    ensure!(
        dir.is_dir() && !dir.is_symlink(),
        "unsafe history root {}",
        dir.display()
    );
    let mut children = fs::read_dir(dir)?
        .map(|e| e.map(|f| f.path()))
        .collect::<std::io::Result<Vec<_>>>()?;
    children.sort();
    for path in children {
        ensure!(!path.is_symlink(), "unsafe history file {}", path.display());
        if path.is_dir() {
            walk(root, &path, sink)?;
            continue;
        }
        let key = path
            .strip_prefix(root)?
            .to_str()
            .context("non-UTF8 history path")?;
        safe_relative(key)?;
        let kind = if key.starts_with("archive/") && key.ends_with(".zst") {
            "legacy"
        } else {
            "side"
        };
        let data = read(&path)?;
        sink.add(Item {
            kind,
            path: Some(key.to_owned()),
            hash: digest(&data),
            data,
        })?;
    }
    Ok(())
}

fn history(
    base: &Path,
    reader: Option<&mut Reader>,
    history: Option<&Path>,
    tenant: Option<&Path>,
    sink: &mut Sink,
) -> Result<()> {
    const ROOTS: [&str; 4] = ["archive", "media", "attachments", "tool_outputs"];
    if let Some(root) = tenant {
        ensure!(root.is_dir(), "missing history root");
    }
    // Preserve older historical data even when the operator no longer has a
    // separate legacy tree. A replacement must be byte-identical.
    if let Some(reader) = reader {
        let db = readonly(base)?;
        let mut stmt=db.prepare("SELECT kind,path,digest,size,level,address FROM files WHERE path IS NOT NULL ORDER BY rowid")?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let key: String = row.get(1)?;
            let rel = safe_relative(&key)?;
            let hash: [u8; 32] = row.get(2)?;
            let from_tenant = tenant.filter(|_| ROOTS.iter().any(|root| rel.starts_with(root)));
            if let Some(root) = history.or(from_tenant) {
                let path = root.join(rel);
                if path.try_exists()? {
                    ensure!(
                        path.is_file()
                            && path.canonicalize()? == root.canonicalize()?.join(rel)
                            && file_hash(&path)? == hex::encode(hash),
                        "conflicting history {key}"
                    );
                    continue;
                }
            }
            let kind = match row.get::<_, String>(0)?.as_str() {
                "legacy" => "legacy",
                "side" => "side",
                _ => anyhow::bail!("invalid historical kind"),
            };
            let data = reader.decode(&hash, row.get(3)?, row.get(4)?, row.get(5)?)?;
            sink.add(Item {
                kind,
                path: Some(key),
                hash,
                data,
            })?;
        }
    }
    if let Some(root) = history {
        walk(root, root, sink)?;
    }
    if let Some(root) = tenant {
        for key in ROOTS {
            let dir = root.join(key);
            ensure!(!dir.is_symlink(), "unsafe history directory");
            if dir.try_exists()? {
                walk(root, &dir, sink)?;
            }
        }
    }
    Ok(())
}

pub fn build(
    catalog: &Connection,
    root: &Path,
    pack: &Path,
    all: Option<&Path>,
    tenant: Option<&Path>,
) -> Result<()> {
    let root = root.canonicalize()?;
    let prior = root.join("pack-v1");
    ensure!(!prior.is_symlink(), "unsafe input pack");
    let existing = if prior.try_exists()? {
        Some(verify::proof(&root)?)
    } else {
        None
    };
    for (name, kinds) in [("source", SOURCE.as_slice()), ("render", RENDER.as_slice())] {
        let base = prior.join(format!("{name}.db"));
        let mut reader = if let Some(proof) = &existing {
            ensure!(
                !base.is_symlink() && proof[name]["sha256"] == file_hash(&base)?,
                "input pack checksum mismatch"
            );
            Some(Reader::open(&base, 128 << 20)?)
        } else {
            None
        };
        let dest = pack.join(format!("{name}.db"));
        let db = Connection::open(&dest)?;
        // Temporary files live exclusively in an unpublished staging directory.
        db.execute_batch("PRAGMA journal_mode=OFF;
            PRAGMA synchronous=OFF;
            PRAGMA cache_size=-131072;
            BEGIN;
            CREATE TABLE blocks(id INTEGER PRIMARY KEY,data BLOB NOT NULL);
            CREATE TABLE files(kind TEXT,digest BLOB,size INTEGER,level INTEGER,address INTEGER,path TEXT);")?;
        let mut sink = Sink {
            db: &db,
            builder: Builder::default(),
            batch: Vec::new(),
            bytes: 0,
            count: 0,
        };
        for &kind in kinds {
            entries(catalog, kind, |key, hash, size| {
                let path = root.join(key);
                ensure!(!path.is_symlink(), "object is a symlink");
                let data = if path.try_exists()? {
                    ensure!(path.canonicalize()? == path, "unsafe loose path");
                    read(&path)?
                } else {
                    reader
                        .as_mut()
                        .context("missing loose object and pack")?
                        .get(kind, &hash, size)?
                };
                ensure!(data.len() == size, "size mismatch");
                sink.add(Item {
                    kind,
                    path: None,
                    hash,
                    data,
                })
            })?;
        }
        if name == "source" {
            history(&base, reader.as_mut(), all, tenant, &mut sink)?;
        }
        sink.drain()?;
        let count = sink.count;
        sink.builder.finish(&db)?;
        db.execute_batch(
            "CREATE INDEX lookup ON files(kind,digest);
            CREATE UNIQUE INDEX history_paths ON files(path) WHERE path IS NOT NULL;
            COMMIT;",
        )?;
        db.close().map_err(|(_, e)| e)?;
        File::open(dest)?.sync_all()?;
        eprintln!("{name} complete: {count} files");
    }
    Ok(())
}
