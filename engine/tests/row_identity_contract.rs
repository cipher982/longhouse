//! A transcript row's id is permanent.
//!
//! The id the parser gives a row (`uuid` in `parse --dump-events`, served as
//! the row's `id`) comes from the provider's own id for the record, or from its
//! place in the source (byte offset, step index, part id) plus a suffix, never
//! from a clock, the text or the render generation. Clients merge transcript
//! pages by it, so a parser revision that renamed rows would make every open
//! page see new rows where it held old ones. This snapshots the ids of every
//! golden transcript: a change that renames a row fails here and has to be a
//! decision (`transcript-revision-sync.md`, "Row identity").
//!
//! ```bash
//! UPDATE_GOLDENS=1 cargo test -p longhouse-engine --test row_identity_contract
//! ```
//!
//! A host rebuild reproducing the laptop's rows, ids included, is checked by
//! `storage_v2_shipper::rebuild_tests`.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde::{Deserialize, Serialize};
use serde_json::Value;

fn engine_bin() -> PathBuf {
    if let Some(bin) = option_env!("CARGO_BIN_EXE_longhouse-engine") {
        let path = PathBuf::from(bin);
        if path.exists() {
            return path;
        }
    }
    std::env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .parent()
                .expect("engine/ must live below the repo root")
                .join(".build")
                .join("cargo-target")
        })
        .join("release")
        .join("longhouse-engine")
}

fn fixtures_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

/// `(golden directory, provider)`. Cursor stores and OpenCode databases are
/// rendered from snapshots by other paths; their rows take the provider's own
/// blob and part ids.
const SETS: &[(&str, &str)] = &[
    ("antigravity", "antigravity"),
    ("antigravity_legacy_json", "antigravity"),
    ("claude", "claude"),
    ("codex", "codex"),
    ("cursor", "cursor"),
    ("omp", "omp"),
    ("opencode", "opencode"),
    ("pi", "pi"),
];

#[derive(Debug, Serialize, Deserialize, PartialEq)]
struct RowIds {
    ids: Vec<String>,
}

fn transcripts(dir: &Path) -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = std::fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("read {}: {e}", dir.display()))
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| {
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            let transcript = name.ends_with(".jsonl")
                || (name.ends_with(".json") && dir.ends_with("antigravity_legacy_json"));
            transcript && !name.contains(".expected.") && !name.ends_with(".meta.json")
        })
        .collect();
    found.sort();
    found
}

fn row_ids(path: &Path, provider: &str) -> Vec<String> {
    let output = Command::new(engine_bin())
        .args(["parse", "--dump-events", "--provider", provider])
        .arg(path)
        .output()
        .unwrap_or_else(|e| panic!("run engine: {e}"));
    assert!(
        output.status.success(),
        "parse {} failed:\n{}",
        path.display(),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(|line| {
            let event: Value = serde_json::from_str(line).expect("event JSON");
            event["uuid"]
                .as_str()
                .unwrap_or_else(|| panic!("{}: an event without an id", path.display()))
                .to_string()
        })
        .collect()
}

#[test]
fn every_golden_transcript_keeps_its_row_ids() {
    let update = std::env::var("UPDATE_GOLDENS").is_ok();
    let mut checked = 0;
    let mut problems = Vec::new();
    for (dir, provider) in SETS {
        let source_dir = fixtures_dir().join("golden").join(dir);
        for path in transcripts(&source_dir) {
            let ids = row_ids(&path, provider);
            let name = path.file_name().unwrap().to_string_lossy().to_string();
            // Unique within one transcript: a keyed merge would fold two rows into one.
            let mut seen = HashSet::new();
            for id in &ids {
                if !seen.insert(id) {
                    problems.push(format!("{dir}/{name}: id {id} names two rows"));
                }
            }
            let expected_path = fixtures_dir()
                .join("row_ids")
                .join(dir)
                .join(format!("{name}.ids.json"));
            let actual = RowIds { ids };
            if update {
                std::fs::create_dir_all(expected_path.parent().unwrap()).unwrap();
                let json = serde_json::to_string_pretty(&actual).unwrap();
                std::fs::write(&expected_path, json + "\n").unwrap();
            } else {
                let expected: RowIds = std::fs::read_to_string(&expected_path)
                    .ok()
                    .and_then(|text| serde_json::from_str(&text).ok())
                    .unwrap_or_else(|| {
                        panic!(
                            "missing {}; run UPDATE_GOLDENS=1 cargo test -p longhouse-engine --test row_identity_contract",
                            expected_path.display()
                        )
                    });
                if expected != actual {
                    let kept: HashSet<&String> = actual.ids.iter().collect();
                    let renamed: Vec<&String> = expected
                        .ids
                        .iter()
                        .filter(|id| !kept.contains(id))
                        .take(5)
                        .collect();
                    problems.push(format!(
                        "{dir}/{name}: row ids changed ({} before, {} now; gone: {renamed:?})",
                        expected.ids.len(),
                        actual.ids.len()
                    ));
                }
            }
            checked += 1;
        }
    }
    assert!(checked >= 30, "only {checked} golden transcripts found");
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}
