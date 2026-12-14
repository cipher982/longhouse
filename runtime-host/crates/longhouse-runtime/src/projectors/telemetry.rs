//! Storage telemetry snapshot (`step_storage_telemetry_once`) and IO ledger
//! (`step_io_ledger_once`), including non-blocking disk & cgroup probes.

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::time::Instant;

use anyhow::{anyhow, Result};
use chrono::Utc;
use serde_json::{json, Map, Value};

use crate::context::TenantCancel;
use crate::AppState;

use super::state::StorageTelemetryState;
use super::race_cancel;

const MAX_IO_SAMPLES: usize = 64;
const IO_LEDGER_DIR: &str = ".longhouse-metrics";
const IO_LEDGER_FILE: &str = "io-ledger.jsonl";
const IO_LEDGER_MAX_BYTES: u64 = 64 * 1024 * 1024;
const IO_TRACKED_FILES: &[&str] = &[
    "longhouse-live.db",
    "longhouse-live.db-wal",
    "search.db",
    "search.db-wal",
    "speed.db",
];

// ---------------------------------------------------------------------------
// 8. Storage Telemetry Snapshot & IO Ledger (`step_storage_telemetry_once`, `step_io_ledger_once`)
// ---------------------------------------------------------------------------

/// Refresh the per-tenant cached storage telemetry snapshot from catalogd +
/// non-blocking disk traversal inside `spawn_blocking`.
pub async fn step_storage_telemetry_once(state: &AppState) -> Result<Value> {
    let cancel = &state.lifecycle.cancel;
    let cat_res = race_cancel(
        cancel,
        state
            .catalog
            .call("storage.telemetry.summary.v2", json!({})),
    )
    .await;

    let (summary, last_error) = match cat_res {
        None => return Ok(Value::Null),
        Some(Ok(val)) => (Some(val), None),
        Some(Err(err)) => (None, Some(err.to_string())),
    };

    let data_dir = state.data_dir.clone();
    let objects_root = state.objects_root.clone();
    let cancel_walk = cancel.clone();
    let disk_task = tokio::task::spawn_blocking(move || {
        measure_tenant_disk_usage(&data_dir, &objects_root, &cancel_walk)
    });
    let Some(disk_join) = race_cancel(cancel, disk_task).await else {
        return Ok(Value::Null);
    };
    let (disk_bytes, disk_files, objects_dir_bytes, sqlite_bytes) =
        disk_join.unwrap_or((0, 0, 0, 0));

    {
        let mut guard = state
            .projectors
            .storage_telemetry
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let prev_summary = guard.as_ref().and_then(|s| s.catalog_summary.clone());
        *guard = Some(StorageTelemetryState {
            catalog_summary: summary.or(prev_summary),
            disk_bytes: Some(disk_bytes),
            disk_files: Some(disk_files),
            objects_dir_bytes: Some(objects_dir_bytes),
            sqlite_bytes: Some(sqlite_bytes),
            refreshed_at_unix: Some(Utc::now().timestamp()),
            refreshed_at_mono: Some(Instant::now()),
            last_error,
        });
    }

    Ok(state
        .projectors
        .storage_telemetry_snapshot()
        .unwrap_or(Value::Null))
}

/// Sample cgroup/proc IO, tracked SQLite DB sizes, and catalogd writer stats,
/// updating `ProjectorsRuntimeState` and appending to `<data_dir>/.longhouse-metrics/io-ledger.jsonl`.
pub async fn step_io_ledger_once(state: &AppState) -> Result<Value> {
    let cancel = &state.lifecycle.cancel;
    let catalog_ops = match race_cancel(cancel, state.catalog.call("ping.v2", json!({}))).await {
        None => return Ok(Value::Null),
        Some(Ok(ping)) => {
            let writer = ping.get("writer_admission");
            Some(json!({
                "write_chars_by_op": writer.and_then(|w| w.get("write_chars_by_op")).cloned().unwrap_or_else(|| json!({})),
                "commit_seq": ping.get("commit_seq").cloned().unwrap_or(Value::Null),
            }))
        }
        Some(Err(_)) => None,
    };

    let ingest_snap = {
        let io = state
            .projectors
            .io_ledger
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        json!({
            "envelopes": io.envelopes,
            "source_bytes": io.source_bytes,
            "stored_bytes": io.stored_bytes,
            "wire_bytes": io.wire_bytes,
            "coalesced_preview_frames": io.coalesced_preview_frames,
        })
    };

    let data_dir = state.data_dir.clone();
    let build_commit = state.host.build_info.commit.clone();
    let sample_task = tokio::task::spawn_blocking(move || -> Value {
        let row = json!({
            "build_commit": build_commit,
            "at": Utc::now().to_rfc3339(),
            "api_pid": std::process::id(),
            "cgroup": read_cgroup_io_stat(),
            "memory": read_cgroup_memory(),
            "proc_io": read_self_proc_io(),
            "ingest": ingest_snap,
            "catalog": catalog_ops,
            "files": measure_tracked_db_files(&data_dir),
        });
        let _ = append_io_ledger_row(&data_dir, &row);
        row
    });
    let Some(sample_join) = race_cancel(cancel, sample_task).await else {
        return Ok(Value::Null);
    };
    let sample = sample_join.map_err(|e| anyhow!("io ledger sample join: {e}"))?;

    {
        let mut io = state
            .projectors
            .io_ledger
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if io.samples.len() >= MAX_IO_SAMPLES {
            io.samples.pop_front();
        }
        io.samples.push_back(sample.clone());
    }
    Ok(sample)
}

fn measure_tenant_disk_usage(
    data_dir: &Path,
    objects_root: &Path,
    cancel: &TenantCancel,
) -> (u64, u64, u64, u64) {
    let mut disk_bytes: u64 = 0;
    let mut disk_files: u64 = 0;
    let mut sqlite_bytes: u64 = 0;
    let canonical_objects = fs::canonicalize(objects_root).ok();

    let mut stack = vec![data_dir.to_path_buf()];
    while let Some(dir) = stack.pop() {
        if cancel.is_cancelled() {
            break;
        }
        if let Some(ref co) = canonical_objects {
            if fs::canonicalize(&dir).ok().as_ref() == Some(co) {
                continue;
            }
        }
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            if cancel.is_cancelled() {
                break;
            }
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_symlink() {
                continue;
            }
            if ft.is_dir() {
                stack.push(entry.path());
            } else if ft.is_file() {
                if let Ok(meta) = entry.metadata() {
                    let len = meta.len();
                    disk_bytes = disk_bytes.saturating_add(len);
                    disk_files = disk_files.saturating_add(1);
                    let name = entry.file_name().to_string_lossy().to_string();
                    if name.ends_with(".db")
                        || name.ends_with(".db-wal")
                        || name.ends_with(".db-shm")
                    {
                        sqlite_bytes = sqlite_bytes.saturating_add(len);
                    }
                }
            }
        }
    }

    let mut objects_dir_bytes: u64 = 0;
    let mut obj_stack = vec![objects_root.to_path_buf()];
    while let Some(dir) = obj_stack.pop() {
        if cancel.is_cancelled() {
            break;
        }
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            if cancel.is_cancelled() {
                break;
            }
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_symlink() {
                continue;
            }
            if ft.is_dir() {
                obj_stack.push(entry.path());
            } else if ft.is_file() {
                if let Ok(meta) = entry.metadata() {
                    objects_dir_bytes = objects_dir_bytes.saturating_add(meta.len());
                }
            }
        }
    }

    (disk_bytes, disk_files, objects_dir_bytes, sqlite_bytes)
}

fn measure_tracked_db_files(data_dir: &Path) -> Value {
    let mut out = Map::new();
    for name in IO_TRACKED_FILES {
        if let Ok(meta) = fs::metadata(data_dir.join(name)) {
            out.insert((*name).to_string(), json!({ "bytes": meta.len() }));
        }
    }
    Value::Object(out)
}

fn read_cgroup_io_stat() -> Value {
    let Ok(text) = fs::read_to_string("/sys/fs/cgroup/io.stat") else {
        return Value::Null;
    };
    let mut totals: BTreeMap<String, u64> = BTreeMap::new();
    for line in text.lines() {
        for field in line.split_whitespace().skip(1) {
            if let Some((k, v)) = field.split_once('=') {
                if let Ok(n) = v.parse::<u64>() {
                    *totals.entry(k.to_string()).or_insert(0) += n;
                }
            }
        }
    }
    serde_json::to_value(totals).unwrap_or(Value::Null)
}

fn read_cgroup_memory() -> Value {
    let Ok(current_raw) = fs::read_to_string("/sys/fs/cgroup/memory.current") else {
        return Value::Null;
    };
    let mut map = Map::new();
    if let Ok(current) = current_raw.trim().parse::<u64>() {
        map.insert("current".to_string(), Value::from(current));
    }
    if let Ok(stat) = fs::read_to_string("/sys/fs/cgroup/memory.stat") {
        for line in stat.lines() {
            if let Some((k, v)) = line.split_once(' ') {
                if matches!(k, "anon" | "file" | "workingset_refault_file") {
                    if let Ok(n) = v.trim().parse::<u64>() {
                        map.insert(k.to_string(), Value::from(n));
                    }
                }
            }
        }
    }
    Value::Object(map)
}

fn read_self_proc_io() -> Value {
    let Ok(text) = fs::read_to_string("/proc/self/io") else {
        return Value::Null;
    };
    let mut map = Map::new();
    for line in text.lines() {
        if let Some((k, v)) = line.split_once(':') {
            if let Ok(n) = v.trim().parse::<u64>() {
                map.insert(k.trim().to_string(), Value::from(n));
            }
        }
    }
    Value::Object(map)
}

fn append_io_ledger_row(data_dir: &Path, row: &Value) -> Result<()> {
    let dir = data_dir.join(IO_LEDGER_DIR);
    fs::create_dir_all(&dir)?;
    let path = dir.join(IO_LEDGER_FILE);
    if let Ok(meta) = fs::metadata(&path) {
        if meta.len() > IO_LEDGER_MAX_BYTES {
            let rotated = dir.join(format!("{IO_LEDGER_FILE}.1"));
            let _ = fs::rename(&path, &rotated);
        }
    }
    let mut file = OpenOptions::new().create(true).append(true).open(&path)?;
    let line = serde_json::to_string(row)?;
    writeln!(file, "{line}")?;
    Ok(())
}

pub(super) fn compute_storage_totals_from_summary(summary: &Value) -> (Option<u64>, Option<u64>) {
    let Some(objects) = summary.get("objects").and_then(Value::as_object) else {
        return (None, None);
    };
    let mut total: u64 = 0;
    let mut all_present = true;
    for kind in ["raw", "render", "media"] {
        match objects
            .get(kind)
            .and_then(|o| o.get("bytes"))
            .and_then(Value::as_u64)
        {
            Some(b) => total = total.saturating_add(b),
            None => all_present = false,
        }
    }
    let raw_source = objects
        .get("raw")
        .and_then(|o| o.get("source_bytes"))
        .and_then(Value::as_u64);
    let media_bytes = objects
        .get("media")
        .and_then(|o| o.get("bytes"))
        .and_then(Value::as_u64);
    let history = match (raw_source, media_bytes) {
        (Some(r), Some(m)) => Some(r.saturating_add(m)),
        _ => None,
    };
    (all_present.then_some(total), history)
}
