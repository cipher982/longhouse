use super::{entries, file_hash, integrity, readonly, safe_relative, Hash, Input, RENDER, SOURCE};
use anyhow::{ensure, Context, Result};
use longhouse_pack::{Reader, LIMIT};
use rayon::prelude::*;
use rusqlite::{params, Connection};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File};
use std::io::Write;
use std::path::Path;

pub fn proof(root: &Path) -> Result<Value> {
    let dir = root.join("pack-v1");
    ensure!(
        dir.is_dir() && !dir.is_symlink(),
        "missing or unsafe pack directory"
    );
    let mut file = dir.join("proof.json");
    // Original transport archives carried proof.json alongside pack-v1.
    if !file.try_exists()? {
        file = root.join("proof.json");
    }
    ensure!(
        file.is_file() && !file.is_symlink() && file.metadata()?.len() < 1 << 20,
        "invalid pack proof"
    );
    Ok(serde_json::from_reader(File::open(file)?)?)
}

fn inventory(db: &Connection, kind: &str) -> Result<HashMap<Hash, (usize, u64)>> {
    let mut map = HashMap::new();
    let mut stmt = db.prepare("SELECT digest,size FROM files NOT INDEXED WHERE kind=?")?;
    let mut rows = stmt.query([kind])?;
    while let Some(row) = rows.next()? {
        let hash: Hash = row.get(0)?;
        let size: usize = row.get(1)?;
        let (stored, count) = map.entry(hash).or_insert((size, 0));
        ensure!(size <= LIMIT && size == *stored, "invalid pack entry size");
        *count += 1;
    }
    Ok(map)
}

/// A sealed pack must contain every catalog occurrence, even if two sessions
/// reference identical bytes. The original Python verifier allowed no extras.
fn exact(catalog: &Connection, db: &Connection, kinds: &[&'static str]) -> Result<()> {
    for &kind in kinds {
        let mut packed = inventory(db, kind)?;
        entries(catalog, kind, |_, hash, size| {
            let (n, count) = packed.get_mut(&hash).context("missing entry")?;
            ensure!(
                size == *n && *count > 0,
                "incorrect size or occurrence count"
            );
            *count -= 1;
            Ok(())
        })?;
        ensure!(
            packed.values().all(|(_, n)| *n == 0),
            "extra {kind} in pack"
        );
    }
    Ok(())
}

/// During a move an older base may contain extra records. A loose file wins
/// unconditionally, so a damaged loose copy must fail even if the pack is good.
pub fn mixed(input: &Input, catalog: &Connection, missing: bool) -> Result<Value> {
    let root = input.objects.canonicalize()?;
    let base = root.join("pack-v1");
    let proof = if base.try_exists()? || base.is_symlink() {
        Some(proof(&root)?)
    } else {
        ensure!(!missing, "missing requires a prior pack");
        None
    };
    let mut out = std::io::BufWriter::new(std::io::stdout().lock());
    let (mut packed, mut loose) = (0u64, 0u64);
    for (name, kinds) in [("source", SOURCE.as_slice()), ("render", RENDER.as_slice())] {
        let db = if let Some(proof) = &proof {
            let path = base.join(format!("{name}.db"));
            ensure!(
                path.is_file() && !path.is_symlink() && proof[name]["sha256"] == file_hash(&path)?,
                "wrong {name} checksum"
            );
            Some(readonly(&path)?)
        } else {
            None
        };
        for &kind in kinds {
            let files = match &db {
                Some(db) => inventory(db, kind)?,
                None => HashMap::new(),
            };
            let mut seen = HashSet::new();
            entries(catalog, kind, |key, hash, size| {
                let path = root.join(key);
                if !missing && (path.try_exists()? || path.is_symlink()) {
                    ensure!(
                        path.is_file()
                            && path.canonicalize()? == path
                            && path.metadata()?.len() == size as u64
                            && file_hash(&path)? == hex::encode(hash),
                        "corrupt loose file"
                    );
                    loose += 1;
                } else if let Some((n, _)) = files.get(&hash) {
                    ensure!(*n == size, "pack size mismatch");
                    packed += 1;
                } else if missing {
                    if seen.insert(hash) {
                        out.write_all(key.as_bytes())?;
                        out.write_all(&[0])?;
                    }
                } else {
                    anyhow::bail!("missing object");
                }
                Ok(())
            })?;
        }
    }
    out.flush()?;
    Ok(json!({"packed":packed,"loose":loose,"catalog_sha256":input.sha256}))
}

#[derive(Default)]
struct Stats {
    counts: BTreeMap<String, u64>,
    bytes: u64,
}

fn part(path: &Path, name: &str, first: i64, last: i64, extract: Option<&Path>) -> Result<Stats> {
    let mut reader = Reader::open(path, 64 << 20)?;
    let db = readonly(path)?;
    let mut stmt=db.prepare("SELECT rowid,kind,path,digest,size,level,address FROM files WHERE rowid BETWEEN ? AND ? ORDER BY rowid")?;
    let mut rows = stmt.query(params![first, last])?;
    let mut stats = Stats::default();
    while let Some(row) = rows.next()? {
        let id: i64 = row.get(0)?;
        let kind: String = row.get(1)?;
        let key: Option<String> = row.get(2)?;
        let hash: Hash = row.get(3)?;
        let data = reader
            .decode(&hash, row.get(4)?, row.get(5)?, row.get(6)?)
            .with_context(|| format!("{name} file {id} reconstruction"))?;
        if let Some(key) = key {
            ensure!(
                name == "source" && matches!(kind.as_str(), "side" | "legacy"),
                "unexpected historical file"
            );
            let rel = safe_relative(&key)?;
            if let Some(extract) = extract {
                let dest = extract.join(rel);
                fs::create_dir_all(dest.parent().context("missing parent")?)?;
                let mut file = File::create_new(&dest)?;
                file.write_all(&data)?;
            }
        } else {
            ensure!(
                match name {
                    "source" => SOURCE.contains(&kind.as_str()),
                    _ => kind == "render",
                },
                "unexpected object kind"
            );
        }
        *stats.counts.entry(kind).or_default() += 1;
        stats.bytes += data.len() as u64;
        if id % 25000 == 0 {
            eprintln!("verified {name} row {id}");
        }
    }
    Ok(stats)
}

pub fn check(
    catalog: &Connection,
    sha: &str,
    pack: &Path,
    extract: Option<&Path>,
) -> Result<Value> {
    let v = zstd::zstd_safe::version_number();
    let mut report = json!({"catalog_sha256":sha,"zstd_version":[v/10000,v/100%100,v%100]});
    for (name, kinds) in [("source", SOURCE.as_slice()), ("render", RENDER.as_slice())] {
        let path = pack.join(format!("{name}.db"));
        ensure!(
            path.is_file() && !path.is_symlink(),
            "invalid {name} archive"
        );
        let db = readonly(&path)?;
        integrity(&db)?;
        exact(catalog, &db, kinds)?;
        let (n, max): (i64, i64) = db.query_row(
            "SELECT count(*), coalesce(max(rowid),0) FROM files",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        ensure!(n == max, "invalid archive row numbers");
        // Contiguous ranges keep the decoder's decompressed blocks hot.
        let mut stats = Stats::default();
        let parts = (1..=n)
            .step_by(50000)
            .collect::<Vec<_>>()
            .into_par_iter()
            .map(|first| part(&path, name, first, first + 49999, extract))
            .collect::<Result<Vec<_>>>()?;
        for part in parts {
            stats.bytes += part.bytes;
            for (kind, count) in part.counts {
                *stats.counts.entry(kind).or_default() += count;
            }
        }
        ensure!(
            stats.counts.values().sum::<u64>() == n as u64,
            "missing archive rows"
        );
        report[name] = json!({"counts":stats.counts,"reconstructed_bytes":stats.bytes,
            "archive_bytes":path.metadata()?.len(),"sha256":file_hash(&path)?});
    }
    Ok(report)
}
