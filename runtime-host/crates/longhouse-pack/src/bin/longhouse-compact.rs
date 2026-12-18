//! Prepare a private catalog for packing. The input must be a sealed, standalone
//! SQLite snapshot. No raw references or pending render jobs are discarded.
use anyhow::{ensure, Context, Result};
use clap::Parser;
use rusqlite::{Connection, OpenFlags};
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use tempfile::NamedTempFile;

#[derive(Parser)]
struct Args {
    #[arg(long)]
    catalog: PathBuf,
    #[arg(long)]
    sha256: String,
    #[arg(long)]
    output: PathBuf,
    /// Previously verified transfer catalog with proven duplicate retirements.
    /// Requires full pack verification and a pinned digest from that transfer.
    #[arg(long, requires = "prior_sha256")]
    prior: Option<PathBuf>,
    #[arg(long, requires = "prior")]
    prior_sha256: Option<String>,
}

fn omit_superseded(db: &mut Connection) -> Result<usize> {
    // Require both a selected, ready replacement and retained source evidence
    // for every object in the old generation. Incomplete histories stay intact.
    let tx = db.transaction()?;
    tx.execute_batch(
        "CREATE TEMP TABLE omitted(generation_id TEXT PRIMARY KEY);
         INSERT INTO omitted
         SELECT g.generation_id FROM render_generations g
         JOIN sessions s ON s.session_id=g.session_id
         JOIN render_generations a ON a.generation_id=s.current_render_generation
             AND a.session_id=s.session_id AND a.state='current'
         WHERE g.state='superseded' AND s.render_state='ready'
           AND g.generation_id<>s.current_render_generation
           AND NOT EXISTS (SELECT 1 FROM session_tombstones t WHERE t.session_id=s.session_id)
           AND NOT EXISTS (
               SELECT 1 FROM render_objects o
               LEFT JOIN raw_objects r ON r.envelope_id=o.source_envelope_id
                    AND r.session_id=s.session_id AND r.reclaimed_at IS NULL
               WHERE o.generation_id=g.generation_id
                 AND (o.session_id<>s.session_id OR r.envelope_id IS NULL)
           );",
    )?;
    let n = tx.execute(
        "DELETE FROM render_objects WHERE generation_id IN omitted",
        [],
    )?;
    tx.execute_batch(
        "DELETE FROM render_generations WHERE generation_id IN omitted;
                      DROP TABLE omitted;",
    )?;
    tx.commit()?;
    Ok(n)
}

fn digest(mut file: File) -> Result<String> {
    let mut hash = Sha256::new();
    io::copy(&mut file, &mut hash)?;
    Ok(hex::encode(hash.finalize()))
}

fn check_standalone(path: &Path) -> Result<()> {
    for suffix in ["-wal", "-journal", "-shm"] {
        let mut name = path.as_os_str().to_owned();
        name.push(suffix);
        ensure!(
            !Path::new(&name).try_exists()?,
            "unexpected SQLite sidecar {suffix}"
        );
    }
    Ok(())
}

// A transfer proof covers a retired object with records at the same positions
// in one live epoch of the same session and source. Reusing a signed-off
// catalog requires the whole set of possible witnesses to survive unchanged.
// Never infer proof from a matching source ID, byte count or record hash alone.
fn reuse_prior(db: &mut Connection, path: &Path, expected: &str) -> Result<usize> {
    let path = path.canonicalize()?;
    check_standalone(&path)?;
    ensure!(
        digest(File::open(&path)?)? == expected,
        "prior catalog digest mismatch"
    );
    let name = path.to_str().context("invalid prior path")?;
    ensure!(!name.contains(['%', '?', '#']), "ambiguous prior path");
    db.execute(
        "ATTACH DATABASE ? AS prior",
        [format!("file:{name}?mode=ro&immutable=1")],
    )?;
    let tx = db.transaction()?;
    let same:bool=tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM main.catalog_meta n JOIN prior.catalog_meta p
              ON p.singleton=n.singleton AND p.catalog_id=n.catalog_id AND p.commit_seq<=n.commit_seq
              WHERE n.singleton=1)", [],|r|r.get(0))?;
    ensure!(same, "unrelated or newer prior catalog");
    tx.execute_batch(
        "PRAGMA prior.cache_size=-262144;
        CREATE TEMP TABLE changed(session_id TEXT PRIMARY KEY);
        INSERT OR IGNORE INTO changed SELECT session_id FROM main.session_tombstones;
        INSERT OR IGNORE INTO changed SELECT session_id FROM prior.session_tombstones;
        INSERT OR IGNORE INTO changed
        SELECT p.session_id FROM prior.raw_objects p
        WHERE p.retired_at IS NULL AND p.reclaimed_at IS NULL AND NOT EXISTS (
            SELECT 1 FROM main.raw_objects n WHERE n.envelope_id=p.envelope_id
              AND n.session_id=p.session_id AND n.tenant_id=p.tenant_id
              AND n.machine_id=p.machine_id AND n.provider=p.provider
              AND n.opaque_source_id=p.opaque_source_id AND n.source_epoch=p.source_epoch
              AND n.object_hash=p.object_hash AND n.payload_hash=p.payload_hash
              AND n.range_start=p.range_start AND n.range_end=p.range_end
              AND n.retired_at IS NULL AND n.reclaimed_at IS NULL
        );
        CREATE TEMP TABLE witnessed AS SELECT DISTINCT session_id,machine_id,provider,opaque_source_id
          FROM prior.raw_objects WHERE retired_at IS NULL AND reclaimed_at IS NULL;
        CREATE INDEX witnesses ON witnessed(session_id,machine_id,provider,opaque_source_id);")?;
    let count = tx.execute(
        "UPDATE main.raw_objects AS n SET reclaimed_at=p.reclaimed_at
         FROM prior.raw_objects AS p JOIN witnessed AS w
           USING(session_id,machine_id,provider,opaque_source_id)
         WHERE p.reclaimed_at IS NOT NULL AND p.retired_at IS NOT NULL
           AND p.session_id NOT IN changed AND n.envelope_id=p.envelope_id
           AND n.session_id=p.session_id AND n.tenant_id=p.tenant_id
           AND n.machine_id=p.machine_id AND n.provider=p.provider
           AND n.opaque_source_id=p.opaque_source_id AND n.source_epoch=p.source_epoch
           AND n.object_hash=p.object_hash AND n.payload_hash=p.payload_hash
           AND n.range_start=p.range_start AND n.range_end=p.range_end
           AND n.retired_at=p.retired_at AND n.reclaimed_at IS NULL",
        [],
    )?;
    tx.execute_batch("DROP TABLE changed; DROP TABLE witnessed;")?;
    tx.commit()?;
    db.execute_batch("DETACH DATABASE prior;")?;
    check_standalone(&path)?;
    Ok(count)
}

fn compact(args: Args) -> Result<()> {
    let parent = args
        .output
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    ensure!(!args.output.try_exists()?, "output already exists");
    check_standalone(&args.output)?;
    let source = args.catalog.canonicalize()?;
    check_standalone(&source)?;
    let mut input = File::open(&source)?;
    let mut header = [0u8; 20];
    input.read_exact(&mut header)?;
    let wal = header[18..] == [2, 2];
    let mut scratch = NamedTempFile::new_in(parent)?;
    io::copy(&mut File::open(&source)?, &mut scratch)?;
    check_standalone(&source)?;
    ensure!(
        digest(File::open(scratch.path())?)? == args.sha256,
        "catalog digest mismatch"
    );
    let mut db = Connection::open_with_flags(
        scratch.path(),
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_URI,
    )?;
    db.execute_batch(
        "PRAGMA trusted_schema=OFF; PRAGMA journal_mode=OFF; PRAGMA synchronous=OFF;
                      PRAGMA temp_store=MEMORY; PRAGMA cache_size=-262144;",
    )?;
    let seq: i64 = db.query_row(
        "SELECT commit_seq FROM catalog_meta WHERE singleton=1",
        [],
        |r| r.get(0),
    )?;
    let removed = omit_superseded(&mut db)?;
    let reused = match (&args.prior, &args.prior_sha256) {
        (Some(path), Some(expected)) => reuse_prior(&mut db, path, expected)?,
        (None, None) => 0,
        _ => anyhow::bail!("prior catalog and digest must be provided together"),
    };
    let out = NamedTempFile::new_in(parent)?;
    db.execute(
        "VACUUM INTO ?1",
        [out.path().to_str().context("invalid output path")?],
    )?;
    drop(db);
    drop(scratch);
    let check = Connection::open_with_flags(out.path(), OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    if wal {
        check.execute_batch("PRAGMA journal_mode=WAL;")?;
    }
    let result: String = check.query_row("PRAGMA quick_check", [], |r| r.get(0))?;
    ensure!(result == "ok", "integrity check failed: {result}");
    check.close().map_err(|(_, e)| e)?;
    check_standalone(out.path())?;
    out.as_file().sync_all()?;
    let hash = digest(File::open(out.path())?)?;
    let bytes = out.as_file().metadata()?.len();
    out.persist_noclobber(&args.output)?;
    fs::File::open(parent)?.sync_all()?;
    println!(
        "{}",
        serde_json::json!({"sha256":hash,"bytes":bytes,"reused_retirements":reused,"omitted_renders":removed,"commit_seq":seq})
    );
    Ok(())
}

fn main() -> Result<()> {
    compact(Args::parse())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn previous_retirements_need_identical_objects_and_all_live_witnesses() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let old = tmp.path().join("old.db");
        let schema="CREATE TABLE catalog_meta(singleton,catalog_id,commit_seq);
            INSERT INTO catalog_meta VALUES (1,'id',10);
            CREATE TABLE session_tombstones(session_id);
            CREATE TABLE raw_objects(session_id,machine_id,provider,opaque_source_id,source_epoch,
            tenant_id,envelope_id PRIMARY KEY,object_hash,payload_hash,range_start,range_end,retired_at,reclaimed_at);
            INSERT INTO raw_objects VALUES ('s','m','p','o','e','t','live','a','b',0,1,NULL,NULL),
              ('s','m','p','o','old','t','old','c','d',0,1,'past','date');";
        Connection::open(&old)?.execute_batch(schema)?;
        let hash = digest(File::open(&old)?)?;
        for (mutation, n) in [
            ("", 1),
            (
                "UPDATE raw_objects SET object_hash='x' WHERE envelope_id='old'",
                0,
            ),
            (
                "UPDATE raw_objects SET retired_at='today' WHERE envelope_id='live'",
                0,
            ),
            (
                "UPDATE raw_objects SET session_id='other' WHERE envelope_id='live'",
                0,
            ),
            ("INSERT INTO session_tombstones VALUES ('s')", 0),
        ] {
            let mut db = Connection::open_in_memory()?;
            db.execute_batch(schema)?;
            db.execute_batch("UPDATE raw_objects SET reclaimed_at=NULL")?;
            db.execute_batch(mutation)?;
            assert_eq!(reuse_prior(&mut db, &old, &hash)?, n);
        }
        Ok(())
    }

    #[test]
    fn only_superseded_rebuildable_renders_are_omitted_from_the_copy() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let catalog = tmp.path().join("source.db");
        let output = tmp.path().join("compact.db");
        Connection::open(&catalog)?.execute_batch(
            "PRAGMA journal_mode=WAL;
             CREATE TABLE catalog_meta(singleton,commit_seq);
             INSERT INTO catalog_meta VALUES (1,99);
             CREATE TABLE sessions(session_id, current_render_generation, render_state);
             INSERT INTO sessions VALUES ('s','selected','ready');
             CREATE TABLE session_tombstones(session_id);
             CREATE TABLE raw_objects(session_id,envelope_id,reclaimed_at);
             INSERT INTO raw_objects VALUES ('s','r',NULL);
             CREATE TABLE render_generations(generation_id,session_id,state);
             INSERT INTO render_generations VALUES ('selected','s','current'),('p','s','pending'),
                 ('old','s','superseded'),('missing','s','superseded');
             CREATE TABLE render_objects(generation_id,session_id,source_envelope_id);
             INSERT INTO render_objects VALUES ('selected','s','r'),('p','s','r'),
                 ('old','s','r'),('missing','s','gone');",
        )?;
        let hash = digest(File::open(&catalog)?)?;
        let run = |sha256| {
            compact(Args {
                catalog: catalog.clone(),
                output: output.clone(),
                prior: None,
                prior_sha256: None,
                sha256,
            })
        };
        assert!(run("bad".into()).is_err());
        assert!(!output.exists());
        run(hash.clone())?;
        assert!(run(hash.clone()).is_err());
        assert_eq!(hash, digest(File::open(&catalog)?)?);
        let target = Connection::open(&output)?;
        let names: String = target.query_row(
            "SELECT group_concat(generation_id ORDER BY generation_id) FROM render_objects",
            [],
            |r| r.get(0),
        )?;
        assert_eq!(names, "missing,p,selected");
        Ok(())
    }
}
