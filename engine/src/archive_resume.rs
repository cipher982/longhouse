//! Materialize a fresh native child from an authenticated archive. Never
//! write into an existing conversation, even on a move back to the source.
use anyhow::{bail, ensure, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io::{BufRead, BufReader, Write},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    time::Duration,
};
use uuid::Uuid;

pub(crate) async fn restore(
    provider: &str,
    archive: &Path,
    cwd: &Path,
    parent: &str,
    profile: Option<&str>,
) -> Result<(String, Option<PathBuf>)> {
    ensure!(!parent.is_empty(), "Missing parent identity");
    let child = Uuid::now_v7();
    if provider == "opencode" {
        let id = format!("ses_{}", child.simple());
        let data = opencode_import(archive, cwd, parent, &id)?;
        let import = archive.with_extension("json");
        serde_json::to_writer(private_file(&import)?, &data)?;
        let mut command = tokio::process::Command::new(
            std::env::var_os("LONGHOUSE_OPENCODE_BIN").unwrap_or_else(|| "opencode".into()),
        );
        command
            .current_dir(cwd)
            .arg("import")
            .arg(import)
            .kill_on_drop(true)
            .stdin(std::process::Stdio::null());
        let result = tokio::time::timeout(Duration::from_secs(30), command.output()).await??;
        ensure!(
            result.status.success(),
            "OpenCode import failed ({})",
            result.status
        );
        return Ok((id, None));
    }
    let id = child.to_string();
    let now = chrono::Utc::now();
    let stamp = now.format("%Y-%m-%dT%H-%M-%S");
    let filename = format!("{stamp}_{id}.jsonl");
    let dest = match provider {
        "codex" => crate::fork_staging::codex_home_dir()?
            .join("sessions")
            .join(now.format("%Y/%m/%d").to_string())
            .join(format!("rollout-{stamp}-{id}.jsonl")),
        "pi" => crate::pi_session::prepare_session(cwd, None, None, None)?
            .session_dir
            .join(filename),
        "omp" => crate::omp_session::session_dir_for_launch(cwd, profile)?.join(filename),
        "cursor" => crate::cursor_visibility::cursor_chat_roots()
            .pop()
            .context("Cursor home missing")?
            .join(format!(
                "{:x}",
                md5::compute(cwd.as_os_str().as_encoded_bytes())
            ))
            .join(&id)
            .join("store.db"),
        _ => bail!("No archive reader for {provider}"),
    };
    let dir = dest.parent().context("Missing destination directory")?;
    if !dir.exists() {
        crate::codex_attachments::create_dir_owner_only(dir)?;
    }
    let tmp = dir.join(format!(".{id}.partial"));
    let publish = || -> Result<()> {
        let file = private_file(&tmp)?;
        if provider == "cursor" {
            drop(file);
            cursor_store(archive, &tmp, parent, &id)?;
        } else {
            rewrite_header(archive, file, provider, cwd, parent, &id)?;
        }
        // A hard link publishes a complete file without replacing a prior one.
        fs::hard_link(&tmp, &dest)?;
        Ok(())
    };
    let result = publish();
    let _ = fs::remove_file(&tmp);
    result?;
    Ok((id, matches!(provider, "pi" | "omp").then_some(dest)))
}

fn private_file(path: &Path) -> Result<File> {
    Ok(OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?)
}

fn rewrite_header(
    archive: &Path,
    mut file: File,
    provider: &str,
    cwd: &Path,
    parent: &str,
    id: &str,
) -> Result<()> {
    let mut header = false;
    let mut body = false;
    for line in BufReader::new(File::open(archive)?).lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let mut row: Value = serde_json::from_str(&line)?;
        let kind = if provider == "codex" {
            "session_meta"
        } else {
            "session"
        };
        if row["type"] == kind {
            ensure!(!header, "Multiple session headers");
            let meta = if provider == "codex" {
                &mut row["payload"]
            } else {
                &mut row
            };
            ensure!(
                meta["id"] == parent,
                "Archive identity does not match parent"
            );
            ensure!(
                meta["history_base"].is_null(),
                "This rollout requires an earlier archive"
            );
            meta["id"] = json!(id);
            meta["cwd"] = json!(cwd);
            serde_json::to_writer(&file, &row)?;
            writeln!(file)?;
            header = true;
        } else {
            ensure!(
                header || (provider == "omp" && row["type"] == "title"),
                "Expected {kind} header"
            );
            // Preserve OMP's fixed-width title slot and every native event.
            writeln!(file, "{line}")?;
            body |= header;
        }
    }
    ensure!(header && body, "Empty session archive");
    Ok(())
}

fn field<'a>(row: &'a Value, name: &str) -> Result<&'a str> {
    row[name]
        .as_str()
        .with_context(|| format!("Missing {name} in native record"))
}

fn opencode_import(archive: &Path, cwd: &Path, parent: &str, id: &str) -> Result<Value> {
    let mut info = Value::Null;
    let mut messages = BTreeMap::new();
    let mut parts = BTreeMap::new();
    for line in BufReader::new(File::open(archive)?).lines() {
        let row: Value = serde_json::from_str(&line?)?;
        ensure!(
            row["provider_session_id"] == parent,
            "Unexpected OpenCode session"
        );
        match field(&row, "kind")? {
            "session" => {
                info = json!({"id":id,"slug":"continued","version":row["version"],"title":row["title"],"directory":cwd,"projectID":"global","time":{"created":row["time_created"],"updated":row["time_updated"]}})
            }
            "message" => {
                messages.insert(
                    field(&row, "message_id")?.to_owned(),
                    serde_json::from_str::<Value>(field(&row, "message_data")?)?,
                );
            }
            "part" => {
                parts.insert(
                    field(&row, "part_id")?.to_owned(),
                    (
                        field(&row, "message_id")?.to_owned(),
                        serde_json::from_str::<Value>(field(&row, "part_data")?)?,
                    ),
                );
            }
            kind => bail!("Unknown OpenCode record {kind}"),
        }
    }
    ensure!(
        info.is_object() && !messages.is_empty() && !parts.is_empty(),
        "Incomplete OpenCode session"
    );
    // IDs are database-wide keys and determine replay order. Allocate fresh
    // ordered IDs, including for parts, then remap every parent edge.
    let ids: BTreeMap<_, _> = messages
        .keys()
        .map(|key| (key.clone(), format!("msg_{}", Uuid::now_v7().simple())))
        .collect();
    let mut output = Vec::new();
    let mut by_message = BTreeMap::<String, Vec<Value>>::new();
    for (_, (mid, mut data)) in parts {
        ensure!(data.is_object(), "Invalid OpenCode part");
        data["sessionID"] = json!(id);
        data["messageID"] = json!(ids.get(&mid).context("Missing part owner")?);
        data["id"] = json!(format!("prt_{}", Uuid::now_v7().simple()));
        by_message.entry(mid).or_default().push(data);
    }
    for (mid, mut data) in messages {
        ensure!(data.is_object(), "Invalid OpenCode message");
        data["sessionID"] = json!(id);
        data["id"] = json!(ids[&mid]);
        if let Some(key) = data["parentID"].as_str() {
            data["parentID"] = json!(ids.get(key).context("Missing message parent")?);
        }
        output.push(json!({"info":data,"parts":by_message.remove(&mid).unwrap_or_default()}));
    }
    Ok(json!({"info":info,"messages":output}))
}

fn cursor_store(archive: &Path, dest: &Path, parent: &str, id: &str) -> Result<()> {
    use crate::cursor_store::{decode_hex, hex_bytes};
    let mut db = rusqlite::Connection::open(dest)?;
    let tx = db.transaction()?;
    tx.execute_batch("CREATE TABLE meta(key TEXT PRIMARY KEY,value TEXT); CREATE TABLE blobs(id TEXT PRIMARY KEY,data BLOB);")?;
    let mut root = None;
    for line in BufReader::new(File::open(archive)?).lines() {
        let row: Value = serde_json::from_str(&line?)?;
        if row.get("conversation_uuid").is_none() {
            continue;
        } // JSONL projection
        ensure!(
            row["conversation_uuid"] == parent,
            "Unexpected Cursor conversation"
        );
        match field(&row, "kind")? {
            "meta" => {
                let key = field(&row, "meta_key")?;
                let mut bytes = STANDARD.decode(field(&row, "meta_value_bytes_b64")?)?;
                if key == "0" {
                    let mut meta: Value = serde_json::from_slice(&decode_hex(&bytes)?)?;
                    ensure!(meta["agentId"] == parent, "Cursor agent identity mismatch");
                    meta["agentId"] = json!(id);
                    root = Some(field(&meta, "latestRootBlobId")?.to_owned());
                    bytes = hex_bytes(&serde_json::to_vec(&meta)?).into_bytes();
                }
                tx.execute(
                    "INSERT OR REPLACE INTO meta VALUES (?1,?2)",
                    (key, String::from_utf8(bytes)?),
                )?;
            }
            kind @ ("blob" | "root_reference" | "root_observation") => {
                let (key, body) = if kind == "root_observation" {
                    ("root_blob_id", "root_blob_bytes_b64")
                } else {
                    ("blob_id", "blob_bytes_b64")
                };
                tx.execute(
                    "INSERT OR REPLACE INTO blobs VALUES (?1,?2)",
                    (field(&row, key)?, STANDARD.decode(field(&row, body)?)?),
                )?;
            }
            other => bail!("Unknown Cursor record {other}"),
        }
    }
    let root = root.context("Missing Cursor root")?;
    tx.query_row("SELECT 1 FROM blobs WHERE id=?1", [root], |_| Ok(()))
        .context("Missing Cursor root blob")?;
    tx.commit()?;
    Ok(())
}
