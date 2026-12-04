//! Verifies 100% byte/field parity of Rust `longhouse_core::state_projector`
//! against a local JSONL golden corpus captured from real sessions, and reports
//! throughput/latency speedup vs Python.

use anyhow::{Context, Result};
use longhouse_core::state_projector::{project_catalog_session_facts, GoldenCorpusRow};
use serde_json::Value;
use std::env;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::time::Instant;

fn diff_values(path: &str, expected: &Value, actual: &Value, diffs: &mut Vec<String>) {
    if expected == actual {
        return;
    }
    match (expected, actual) {
        (Value::Object(exp_map), Value::Object(act_map)) => {
            for (k, exp_v) in exp_map {
                let child = if path.is_empty() {
                    k.clone()
                } else {
                    format!("{path}.{k}")
                };
                match act_map.get(k) {
                    Some(act_v) => diff_values(&child, exp_v, act_v, diffs),
                    None => diffs.push(format!("{child}: missing in actual (expected {exp_v})")),
                }
            }
            for (k, act_v) in act_map {
                if !exp_map.contains_key(k) {
                    let child = if path.is_empty() {
                        k.clone()
                    } else {
                        format!("{path}.{k}")
                    };
                    diffs.push(format!("{child}: unexpected in actual ({act_v})"));
                }
            }
        }
        _ => diffs.push(format!("{path}: expected={expected} actual={actual}")),
    }
}

fn main() -> Result<()> {
    let corpus_path = env::args().nth(1).unwrap_or_else(|| {
        eprintln!("usage: golden_parity <corpus.jsonl>");
        std::process::exit(2);
    });
    let file = File::open(&corpus_path).with_context(|| format!("opening {corpus_path}"))?;
    let reader = BufReader::new(file);
    let mut rows: Vec<GoldenCorpusRow> = Vec::new();
    for (idx, line) in reader.lines().enumerate() {
        let line = line.with_context(|| format!("reading line {}", idx + 1))?;
        if line.trim().is_empty() {
            continue;
        }
        let parsed: GoldenCorpusRow = serde_json::from_str(&line)
            .with_context(|| format!("parsing JSON on line {}", idx + 1))?;
        rows.push(parsed);
    }

    let started = Instant::now();
    let mut exact_matches = 0usize;
    let mut anchor_matches = 0usize;
    let mut mismatch_samples: Vec<String> = Vec::new();

    for (idx, item) in rows.iter().enumerate() {
        let projected =
            project_catalog_session_facts(&item.row, item.commit_seq, &item.observed_at);
        let actual_state = serde_json::to_value(&projected.session_state)?;
        let mut diffs = Vec::new();
        diff_values("", &item.expected_session_state, &actual_state, &mut diffs);
        if diffs.is_empty() {
            exact_matches += 1;
        } else if mismatch_samples.len() < 15 {
            let sid = item
                .row
                .pointer("/facts/catalog/session_id")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            mismatch_samples.push(format!(
                "row[{idx}] session={sid} ({} diffs):\n  {}",
                diffs.len(),
                diffs.into_iter().take(6).collect::<Vec<_>>().join("\n  ")
            ));
        }
        let norm_expected_anchor = item
            .expected_timeline_anchor_at
            .as_deref()
            .map(|s| s.replace("+00:00", "Z"));
        if projected.timeline_anchor_at == norm_expected_anchor {
            anchor_matches += 1;
        } else if mismatch_samples.len() < 15 {
            let sid = item
                .row
                .pointer("/facts/catalog/session_id")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            mismatch_samples.push(format!(
                "row[{idx}] session={sid} anchor mismatch: expected={:?} actual={:?}",
                norm_expected_anchor, projected.timeline_anchor_at
            ));
        }
    }
    let elapsed = started.elapsed();

    println!(
        "Golden parity: {exact_matches}/{} session_state exact, {anchor_matches}/{} timeline_anchor exact in {:.2}ms ({:.3}ms/row)",
        rows.len(),
        rows.len(),
        elapsed.as_secs_f64() * 1000.0,
        (elapsed.as_secs_f64() * 1000.0) / (rows.len().max(1) as f64),
    );
    if !mismatch_samples.is_empty() {
        eprintln!("\nSample mismatches:\n{}", mismatch_samples.join("\n\n"));
        std::process::exit(1);
    }
    Ok(())
}
