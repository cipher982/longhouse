//! Build only from a frozen catalog. Never replace a serving tree in place.
mod format;
mod verify;
mod writer;

use anyhow::{bail, ensure, Context, Result};
use clap::{Parser, Subcommand};
use longhouse_pack::LIMIT;
use rusqlite::{Connection, OpenFlags};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};

#[derive(Parser)]
#[command(about = "Build and check an immutable object pack for a frozen Longhouse catalog")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Emit NUL-separated paths missing from a prior packed base. Ignores loose files.
    Missing(Input),
    /// Verify loose objects and any checksummed base pack against a frozen catalog.
    Coverage(Input),
    /// Create a new objects-v2 tree. Rerun against packed + loose objects to compact again.
    Build {
        #[command(flatten)]
        input: Input,
        /// Include all files below this historical archive directory.
        #[arg(long, conflicts_with = "history_root")]
        history: Option<PathBuf>,
        /// Include archive, media, attachments and tool_outputs below this tenant directory.
        #[arg(long)]
        history_root: Option<PathBuf>,
        /// New directory outside the input tree. The catalog is kept separately.
        #[arg(long)]
        output: PathBuf,
    },
    /// Reconstruct all bytes and compare both catalog membership and proof.
    Verify {
        #[command(flatten)]
        input: Input,
        /// Optionally recover original legacy files under a new directory.
        #[arg(long)]
        extract_history: Option<PathBuf>,
    },
}

#[derive(clap::Args)]
struct Input {
    /// Standalone SQLite snapshot, with no pending journal or WAL.
    #[arg(long)]
    catalog: PathBuf,
    /// SHA-256 of the snapshot.
    #[arg(long)]
    sha256: String,
    /// Filesystem object store root, typically objects-v2.
    #[arg(long)]
    objects: PathBuf,
}

type Hash = [u8; 32];

fn digest(data: &[u8]) -> Hash {
    Sha256::digest(data).into()
}

fn file_hash(path: &Path) -> Result<String> {
    let mut hasher = Sha256::new();
    let mut reader = File::open(path).with_context(|| path.display().to_string())?;
    let mut buf = vec![0; 256 << 10];
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            return Ok(hex::encode(hasher.finalize()));
        }
        hasher.update(&buf[..n]);
    }
}

fn check_catalog(input: &Input) -> Result<()> {
    for suffix in ["-wal", "-journal"] {
        let mut path = input.catalog.as_os_str().to_owned();
        path.push(suffix);
        let path = Path::new(&path);
        ensure!(
            !path.try_exists()? || path.metadata()?.len() == 0,
            "snapshot has outstanding {suffix}"
        );
    }
    ensure!(
        file_hash(&input.catalog)? == input.sha256,
        "catalog hash mismatch"
    );
    Ok(())
}

fn readonly(path: &Path) -> Result<Connection> {
    // A normal read-only SQLite connection may still create WAL sidecars.
    let path = path.canonicalize()?;
    let path = path
        .to_str()
        .context("non-UTF8 path")?
        .replace('%', "%25")
        .replace('?', "%3f")
        .replace('#', "%23");
    let db = Connection::open_with_flags(
        format!("file:{path}?immutable=1"),
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
    )?;
    db.execute_batch("PRAGMA trusted_schema=OFF; PRAGMA query_only=ON;")?;
    Ok(db)
}

fn integrity(db: &Connection) -> Result<()> {
    let result: String = db.query_row("PRAGMA quick_check", [], |row| row.get(0))?;
    ensure!(result == "ok", "SQLite integrity check failed: {result}");
    Ok(())
}

fn safe_relative(key: &str) -> Result<&Path> {
    let path = Path::new(key);
    ensure!(
        !key.is_empty()
            && !key.contains(['\0', '\\'])
            && path.components().all(|c| matches!(c, Component::Normal(_)))
            && !key.split('/').any(|p| p.is_empty() || p == "."),
        "unsafe path {key:?}"
    );
    Ok(path)
}

// Match backup membership. Retired raw may still be the only copy of a record.
// Put media first so raw records can refer to their embedded payloads.
const SOURCE: [&str; 2] = ["media", "raw"];
const RENDER: [&str; 1] = ["render"];

fn entries(
    db: &Connection,
    kind: &'static str,
    mut visit: impl FnMut(&str, Hash, usize) -> Result<()>,
) -> Result<()> {
    let sql = match kind {
        "media" => {
            "SELECT object_path,media_hash,byte_size FROM media_objects m
             WHERE state='present' AND deleted_at IS NULL AND EXISTS (
              SELECT 1 FROM session_media_refs r WHERE r.media_hash=m.media_hash
              AND r.state='active' AND r.retired_at IS NULL) ORDER BY m.rowid"
        }
        "raw" => {
            "SELECT object_path,object_hash,compressed_size FROM raw_objects o
             WHERE reclaimed_at IS NULL AND (retired_at IS NULL OR NOT EXISTS (
              SELECT 1 FROM session_tombstones t WHERE t.session_id=o.session_id)) ORDER BY o.rowid"
        }
        "render" => {
            "SELECT object_path,object_hash,compressed_size FROM render_objects
             WHERE retired_at IS NULL ORDER BY rowid"
        }
        _ => bail!("invalid object kind"),
    };
    let mut stmt = db.prepare(sql)?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let key: String = row.get(0)?;
        let sha: String = row.get(1)?;
        let size: usize = row.get(2)?;
        let mut hash = [0; 32];
        hex::decode_to_slice(&sha, &mut hash)?;
        ensure!(
            size <= LIMIT && !sha.bytes().any(|b| b.is_ascii_uppercase()),
            "bad catalog entry"
        );
        let expected = if kind == "media" {
            format!("media/v2/sha256/{}/{}/{sha}.bin", &sha[..2], &sha[2..4])
        } else {
            format!("{kind}/v2/{}/{sha}.zst", &sha[..2])
        };
        ensure!(key == expected, "noncanonical catalog key {key}");
        visit(&key, hash, size).with_context(|| format!("catalog object {key}"))?;
    }
    Ok(())
}

fn staged(
    output: &Path,
    forbidden: &[&Path],
    build: impl FnOnce(&Path) -> Result<Value>,
) -> Result<Value> {
    let parent = output.parent().context("missing parent")?;
    let parent = if parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent
    }
    .canonicalize()?;
    let output = parent.join(output.file_name().context("missing output name")?);
    ensure!(
        !output.try_exists()? && !output.is_symlink(),
        "destination exists"
    );
    for path in forbidden {
        ensure!(
            !output.starts_with(path.canonicalize()?),
            "destination inside input"
        );
    }
    let temp = tempfile::tempdir_in(&parent)?;
    let proof = build(temp.path())?;
    File::open(temp.path())?.sync_all()?;
    fs::rename(temp.path(), output)?;
    File::open(parent)?.sync_all()?;
    Ok(proof)
}

fn run(command: Command) -> Result<Value> {
    let input = match &command {
        Command::Build { input, .. }
        | Command::Verify { input, .. }
        | Command::Missing(input)
        | Command::Coverage(input) => input,
    };
    ensure!(input.objects.is_dir(), "missing objects directory");
    check_catalog(input)?;
    let catalog = readonly(&input.catalog)?;
    integrity(&catalog)?;
    match &command {
        Command::Missing(_) | Command::Coverage(_) => {
            verify::mixed(input, &catalog, matches!(command, Command::Missing(_)))
        }
        Command::Build {
            history,
            history_root,
            output,
            ..
        } => {
            let mut forbidden = vec![input.objects.as_path()];
            forbidden.extend(history.as_deref());
            forbidden.extend(history_root.as_deref());
            staged(output, &forbidden, |stage| {
                let pack = stage.join("pack-v1");
                fs::create_dir(&pack)?;
                writer::build(
                    &catalog,
                    &input.objects,
                    &pack,
                    history.as_deref(),
                    history_root.as_deref(),
                )?;
                let proof = verify::check(&catalog, &input.sha256, &pack, None)?;
                check_catalog(input)?;
                let mut file = File::create_new(pack.join("proof.json"))?;
                serde_json::to_writer(&mut file, &proof)?;
                file.flush()?;
                file.sync_all()?;
                File::open(&pack)?.sync_all()?;
                Ok(proof)
            })
        }
        Command::Verify {
            extract_history, ..
        } => {
            let pack = input.objects.join("pack-v1");
            let expected = verify::proof(&input.objects)?;
            ensure!(expected["catalog_sha256"] == input.sha256, "wrong snapshot");
            let verify = |extract: Option<&Path>| {
                let proof = verify::check(&catalog, &input.sha256, &pack, extract)?;
                // Compare archive checksums and reconstructed sizes across encoder versions.
                let mut expected = expected.clone();
                expected["zstd_version"] = proof["zstd_version"].clone();
                ensure!(
                    proof == expected,
                    "verification failed: pack differs from proof"
                );
                check_catalog(input)?;
                Ok(proof)
            };
            match extract_history {
                Some(path) => staged(path, &[&input.objects], |temp| verify(Some(temp))),
                None => verify(None),
            }
        }
    }
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    rayon::ThreadPoolBuilder::new()
        .num_threads(std::thread::available_parallelism()?.get().min(8))
        .build_global()?;
    let missing = matches!(cli.command, Command::Missing(_));
    let report = run(cli.command)?;
    if !missing {
        println!("{}", report);
    }
    Ok(())
}
