use base64::{engine::general_purpose::STANDARD, Engine};
use longhouse_pack::{compress, read_packed, LIMIT};
use rusqlite::{params, Connection};
use sha2::{Digest, Sha256};
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

fn sha(data: &[u8]) -> String {
    hex::encode(Sha256::digest(data))
}

fn run(cmd: &str, catalog: &Path, objects: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_longhouse-pack"));
    command
        .arg(cmd)
        .arg("--catalog")
        .arg(catalog)
        .arg("--sha256")
        .arg(sha(&fs::read(catalog).unwrap()))
        .arg("--objects")
        .arg(objects);
    command
}

fn success(command: &mut Command) -> Vec<u8> {
    let output = command.output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

fn catalog(path: &Path) -> Connection {
    let db = Connection::open(path).unwrap();
    db.execute_batch("CREATE TABLE raw_objects(object_path,object_hash,compressed_size,session_id,retired_at,reclaimed_at);
    CREATE TABLE session_tombstones(session_id);
    CREATE TABLE render_objects(object_path,object_hash,compressed_size,retired_at);
    CREATE TABLE media_objects(object_path,media_hash,byte_size,state,deleted_at);
    CREATE TABLE session_media_refs(media_hash,state,retired_at);").unwrap();
    db
}

fn install(root: &Path, kind: &str, data: &[u8]) -> String {
    let h = sha(data);
    let key = if kind == "media" {
        format!("media/v2/sha256/{}/{}/{h}.bin", &h[..2], &h[2..4])
    } else {
        format!("{kind}/v2/{}/{h}.zst", &h[..2])
    };
    let path = root.join(&key);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, data).unwrap();
    key
}

#[test]
fn packs_duplicates_and_media_rebuilds_mixed_inputs_and_restores_history() {
    let tmp = tempfile::tempdir().unwrap();
    let path = |name: &str| tmp.path().join(name);
    let snapshot = path("catalog?.db");
    let db = catalog(&snapshot);
    let root = path("loose");
    let image: Vec<u8> = (0..512u32)
        .flat_map(|i| Sha256::digest(i.to_le_bytes()).to_vec())
        .collect();
    let image_key = install(&root, "media", &image);
    db.execute(
        "INSERT INTO media_objects VALUES(?,?,?,'present',NULL)",
        params![image_key, sha(&image), image.len()],
    )
    .unwrap();
    db.execute(
        "INSERT INTO session_media_refs VALUES(?,'active',NULL)",
        [sha(&image)],
    )
    .unwrap();
    let record = format!(r#"{{"image":"{}"}}"#, STANDARD.encode(&image));
    let mut payload = b"LHRAW2\0\0\0\0\0\0\0\0\0\0".to_vec();
    for i in 0..2u64 {
        payload.extend(i.to_be_bytes());
        payload.extend((record.len() as u32).to_be_bytes());
        payload.extend(record.as_bytes());
    }
    let raw = compress(&payload, 3).unwrap();
    let key = install(&root, "raw", &raw);
    db.execute(
        "INSERT INTO raw_objects VALUES(?,?,?,'live',NULL,NULL)",
        params![key, sha(&raw), raw.len()],
    )
    .unwrap();
    db.execute_batch("INSERT INTO raw_objects SELECT object_path,object_hash,compressed_size,'retired',1,NULL FROM raw_objects;
        INSERT INTO raw_objects VALUES('gone','gone',9,'gone',1,NULL),('reclaimed','gone',1,'x',1,1);
        INSERT INTO session_tombstones VALUES ('gone');").unwrap();
    let render = compress(&format!("[{record},{record}]").into_bytes(), 7).unwrap();
    let render_key = install(&root, "render", &render);
    db.execute(
        "INSERT INTO render_objects VALUES(?,?,?,NULL)",
        params![render_key, sha(&render), render.len()],
    )
    .unwrap();
    drop(db);
    fs::create_dir_all(path("tenant/archive")).unwrap();
    let old = compress(
        format!(r#"{{"raw_b64": "{}"}}"#, STANDARD.encode(&record)).as_bytes(),
        -3,
    )
    .unwrap();
    fs::write(path("tenant/archive/file.zst"), &old).unwrap();
    fs::write(path("tenant/unrelated"), b"skip").unwrap();
    let packed = path("packed");
    let coverage = success(&mut run("coverage", &snapshot, &root));
    let totals: serde_json::Value = serde_json::from_slice(&coverage).unwrap();
    assert_eq!(totals["packed"], 0);
    assert_eq!(totals["loose"], 4);
    fs::create_dir(path("lost-pack")).unwrap();
    assert!(!run("coverage", &snapshot, &path("lost-pack"))
        .output()
        .unwrap()
        .status
        .success());
    fs::create_dir(root.join("pack-v1")).unwrap();
    assert!(!run("coverage", &snapshot, &root)
        .output()
        .unwrap()
        .status
        .success());
    fs::remove_dir(root.join("pack-v1")).unwrap();
    let proof = success(
        run("build", &snapshot, &root)
            .arg("--output")
            .arg(&packed)
            .arg("--history-root")
            .arg(path("tenant")),
    );
    let value: serde_json::Value = serde_json::from_slice(&proof).unwrap();
    assert_eq!(
        value["source"]["counts"],
        serde_json::json!({"raw":2,"media":1,"legacy":1})
    );
    let size: i64 = Connection::open(packed.join("pack-v1/source.db"))
        .unwrap()
        .query_row("SELECT SUM(length(data)) FROM blocks", [], |r| r.get(0))
        .unwrap();
    assert!(size < image.len() as i64 + 2048, "image duplicated: {size}");
    assert_eq!(read_packed(&packed, &key, LIMIT).unwrap(), raw);
    assert_eq!(read_packed(&packed, &render_key, LIMIT).unwrap(), render);
    assert_eq!(success(&mut run("verify", &snapshot, &packed)), proof);
    assert!(success(&mut run("missing", &snapshot, &packed)).is_empty());
    let new = b"opaque";
    let next = install(&packed, "render", new);
    let db = Connection::open(&snapshot).unwrap();
    for _ in 0..2 {
        db.execute(
            "INSERT INTO render_objects VALUES(?,?,?,NULL)",
            params![next, sha(new), new.len()],
        )
        .unwrap();
    }
    drop(db);
    assert_eq!(
        success(&mut run("missing", &snapshot, &packed)),
        format!("{next}\0").as_bytes()
    );
    success(&mut run("coverage", &snapshot, &packed));
    let rebuilt = path("rebuilt");
    success(
        run("build", &snapshot, &packed)
            .arg("--output")
            .arg(&rebuilt),
    );
    assert_eq!(read_packed(&rebuilt, &next, LIMIT).unwrap(), new);
    success(
        run("verify", &snapshot, &rebuilt)
            .arg("--extract-history")
            .arg(path("extract")),
    );
    assert_eq!(fs::read(path("extract/archive/file.zst")).unwrap(), old);
    assert!(!path("extract/unrelated").exists());
    fs::write(path("tenant/archive/file.zst"), b"changed").unwrap();
    let fail = run("build", &snapshot, &packed)
        .arg("--output")
        .arg(path("bad"))
        .arg("--history-root")
        .arg(path("tenant"))
        .output()
        .unwrap();
    assert!(!fail.status.success() && !path("bad").exists());
    let overlay = packed.join(&key);
    fs::create_dir_all(overlay.parent().unwrap()).unwrap();
    fs::write(overlay, vec![0; raw.len()]).unwrap();
    assert!(!run("coverage", &snapshot, &packed)
        .output()
        .unwrap()
        .status
        .success());
    let db = Connection::open(rebuilt.join("pack-v1/source.db")).unwrap();
    db.execute("UPDATE blocks SET data=x'00'", []).unwrap();
    drop(db);
    assert!(!run("verify", &snapshot, &rebuilt)
        .output()
        .unwrap()
        .status
        .success());
}

#[test]
fn rejects_bad_snapshot_and_unsafe_or_existing_destinations() {
    let tmp = tempfile::tempdir().unwrap();
    let snapshot = tmp.path().join("db");
    drop(catalog(&snapshot));
    let objects = tmp.path().join("objects");
    fs::create_dir(&objects).unwrap();
    let dest = tmp.path().join("new");
    let build = |output: PathBuf| {
        run("build", &snapshot, &objects)
            .arg("--output")
            .arg(output)
            .output()
            .unwrap()
    };
    assert!(!build(objects.join("new")).status.success());
    assert!(!build(objects.clone()).status.success());
    fs::write(tmp.path().join("db-wal"), b"pending").unwrap();
    assert!(!build(dest.clone()).status.success());
    assert!(!dest.exists());
}

#[test]
fn older_zstd_frames_remain_deduplicated_and_byte_exact() {
    let tmp = tempfile::tempdir().unwrap();
    let snapshot = tmp.path().join("db");
    let db = catalog(&snapshot);
    let root = tmp.path().join("loose");
    let packed = tmp.path().join("packed");
    let payload = (0..4000)
        .map(|i| {
            format!(
                "{{\"counter\":{},\"repeat\":\"{}\"}},",
                i % 127,
                "shared-value".repeat(i % 12)
            )
        })
        .collect::<String>();
    let mut entries = Vec::new();
    let mut needs_legacy = false;
    for level in [-3, 3, 7] {
        let frame = longhouse_pack::compress_legacy(payload.as_bytes(), level).unwrap();
        needs_legacy |= frame != compress(payload.as_bytes(), level).unwrap();
        let key = install(&root, "render", &frame);
        db.execute(
            "INSERT INTO render_objects VALUES(?,?,?,NULL)",
            params![key, sha(&frame), frame.len()],
        )
        .unwrap();
        entries.push((key, frame));
    }
    drop(db);
    success(run("build", &snapshot, &root).arg("--output").arg(&packed));
    let db = Connection::open(packed.join("pack-v1/render.db")).unwrap();
    let recipes: u64 = db
        .query_row("SELECT count(*) FROM files WHERE level != 0", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(recipes, 3);
    assert!(
        needs_legacy,
        "test payload must exercise the legacy encoder"
    );
    for (key, frame) in entries {
        assert_eq!(read_packed(&packed, &key, LIMIT).unwrap(), frame);
    }
}
