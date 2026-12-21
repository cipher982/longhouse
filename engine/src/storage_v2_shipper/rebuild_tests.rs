//! Phase 2 check: for every transcript fixture, ship it through the real
//! shipper in small envelopes, rebuild each envelope from only the stored
//! raw records and its capture fact, and require the rebuild to equal what
//! the laptop shipped.

use super::*;
use crate::normalize::rebuild::*;
use crate::pipeline::source::CapturedWitness;
use crate::pipeline::source::CAPTURE_WITNESS_FACT_KIND;
use crate::state::db::open_db;
use std::fs;

fn fixtures_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

fn files_in(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries.filter_map(|e| e.ok().map(|e| e.path())).collect();
    paths.sort();
    for path in paths {
        if path.is_dir() {
            files_in(&path, out);
        } else {
            out.push(path);
        }
    }
}

/// `(fixture tree, provider)`. A tree is copied whole so sidecars
/// (subagent meta, workflow scripts, blobs) sit where the shipper looks.
fn fixture_sets() -> Vec<(&'static str, &'static str)> {
    vec![
        ("golden/claude", "claude"),
        ("adversarial/claude", "claude"),
        ("workflows/claude", "claude"),
        ("golden/codex", "codex"),
        ("adversarial/codex", "codex"),
        ("codex", "codex"),
        ("golden/cursor", "cursor"),
        ("golden/antigravity", "antigravity"),
        ("golden/antigravity_legacy_json", "antigravity"),
        ("adversarial/antigravity_legacy_json", "antigravity"),
        ("golden/pi", "pi"),
        ("golden/omp", "omp"),
    ]
}

/// Copy a fixture tree to where the shipper reads it, dated a minute ago: a
/// copy is a brand-new file, and the shipper holds back a never-shipped
/// Antigravity source written in the last few seconds (its managed binding may
/// not be recorded yet), which shipped no Antigravity fixture at all.
fn copy_fixture_tree(source_root: &Path, copy_root: &Path) {
    let mut tree_files = Vec::new();
    files_in(source_root, &mut tree_files);
    let written = std::time::SystemTime::now() - std::time::Duration::from_secs(60);
    for file in tree_files {
        let target = copy_root.join(file.strip_prefix(source_root).unwrap());
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::copy(&file, &target).unwrap();
        fs::File::options()
            .write(true)
            .open(&target)
            .unwrap()
            .set_modified(written)
            .unwrap();
    }
}

fn is_transcript(path: &Path) -> bool {
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();
    (name.ends_with(".jsonl") || name.ends_with(".json"))
        && !name.contains(".expected.")
        && !name.ends_with(".meta.json")
}

#[derive(Clone)]
struct Shipped {
    envelopes: Vec<StorageV2Envelope>,
    media: HashMap<String, Vec<u8>>,
}

fn ship_all(path: &Path, provider: &str, state_dir: &Path, batch_bytes: usize) -> Shipped {
    let mut conn = open_db(Some(&state_dir.join("state.db"))).unwrap();
    let mut shipped = Shipped {
        envelopes: Vec::new(),
        media: HashMap::new(),
    };
    for _ in 0..10_000 {
        let Some(prepared) = prepare::prepare_next_envelope_with_limit(
            &mut conn,
            &crate::storage_v2_shipper::tests::capabilities(),
            path,
            provider,
            None,
            batch_bytes,
        )
        .unwrap() else {
            return shipped;
        };
        pending_source_envelope::acknowledge_and_delete(
            &mut conn,
            prepared.source_epoch,
            &prepared.envelope.expected_envelope_id,
            prepared.range_start,
            prepared.range_end,
        )
        .unwrap();
        for media in &prepared.media_objects {
            shipped
                .media
                .insert(media.sha256.clone(), media.bytes.clone());
        }
        shipped.envelopes.push(prepared.envelope);
    }
    panic!("{} never finished shipping", path.display());
}

fn rebuild_mismatches(shipped: &Shipped) -> Vec<String> {
    let mut problems = Vec::new();
    let mut by_epoch: Vec<(String, Vec<&StorageV2Envelope>)> = Vec::new();
    for envelope in &shipped.envelopes {
        match by_epoch
            .iter_mut()
            .find(|(epoch, _)| *epoch == envelope.source_epoch)
        {
            Some((_, list)) => list.push(envelope),
            None => by_epoch.push((envelope.source_epoch.clone(), vec![envelope])),
        }
    }
    for (_, envelopes) in by_epoch {
        for (index, envelope) in envelopes.iter().enumerate() {
            // The host rebuilds an envelope from everything stored up to it.
            let stored = match StoredSource::from_envelopes(envelopes[..=index].iter().copied()) {
                Ok(stored) => stored,
                Err(error) => {
                    problems.push(format!("{}: {error:#}", envelope.range_start));
                    continue;
                }
            };
            let witness = match envelope_witness(envelope, |sha| shipped.media.get(sha).cloned()) {
                Ok(witness) => witness,
                Err(error) => {
                    problems.push(format!("{error:#}"));
                    continue;
                }
            };
            let rebuilt =
                match with_witness_label(envelope, rebuild_envelope(&stored, envelope, &witness)) {
                    Ok(rebuilt) => rebuilt,
                    Err(error) => {
                        problems.push(format!("{}: {error:#}", envelope.range_start));
                        continue;
                    }
                };
            problems.extend(compare_rebuilt(envelope, &rebuilt));
        }
    }
    problems
}

/// Every difference between what the laptop shipped and what the host
/// rebuilt: render records, session facts, media refs and provider facts.
fn compare_rebuilt(envelope: &StorageV2Envelope, rebuilt: &RebuiltRender) -> Vec<String> {
    let mut problems = Vec::new();
    let shipped_facts: Vec<&StorageV2ProviderFact> = envelope
        .facts
        .iter()
        .filter(|fact| fact.kind != CAPTURE_WITNESS_FACT_KIND)
        .collect();
    let pairs = [
        (
            "render",
            envelope
                .render
                .as_ref()
                .map(|render| serde_json::to_value(&render.records).unwrap())
                .unwrap_or(Value::Null),
            if rebuilt.withheld {
                Value::Null
            } else {
                serde_json::to_value(&rebuilt.records).unwrap()
            },
        ),
        (
            "session",
            serde_json::to_value(&envelope.session).unwrap(),
            serde_json::to_value(&rebuilt.session).unwrap(),
        ),
        (
            "media",
            serde_json::to_value(&envelope.media).unwrap(),
            serde_json::to_value(&rebuilt.media).unwrap(),
        ),
        (
            "facts",
            serde_json::to_value(&shipped_facts).unwrap(),
            serde_json::to_value(&rebuilt.facts).unwrap(),
        ),
    ];
    for (what, shipped, rebuilt) in pairs {
        if shipped != rebuilt {
            problems.push(format!(
                "range {}..{} {what} differs:\n  shipped {shipped}\n  rebuilt {rebuilt}",
                envelope.range_start, envelope.range_end
            ));
        }
    }
    problems
}

fn opencode_envelopes(state: &mut rusqlite::Connection, db_path: &Path) -> Vec<StorageV2Envelope> {
    let mut out = Vec::new();
    while let Some(prepared) = opencode_source::prepare_next_opencode_envelope(
        state,
        &crate::storage_v2_shipper::tests::capabilities(),
        db_path,
    )
    .unwrap()
    {
        pending_source_envelope::acknowledge_and_delete(
            state,
            prepared.source_epoch,
            &prepared.envelope.expected_envelope_id,
            prepared.range_start,
            prepared.range_end,
        )
        .unwrap();
        out.push(prepared.envelope);
    }
    out
}

fn opencode_mismatches(envelopes: &[StorageV2Envelope]) -> Vec<String> {
    let mut problems = Vec::new();
    for (index, envelope) in envelopes.iter().enumerate() {
        let stored: Vec<&StorageV2Envelope> = envelopes[..=index]
            .iter()
            .filter(|earlier| earlier.source_epoch == envelope.source_epoch)
            .collect();
        match with_witness_label(envelope, rebuild_opencode_envelope(&stored, envelope)) {
            Ok(rebuilt) => problems.extend(compare_rebuilt(envelope, &rebuilt)),
            Err(error) => problems.push(format!(
                "range {}..{}: {error:#}",
                envelope.range_start, envelope.range_end
            )),
        }
    }
    problems
}

#[test]
fn host_rebuild_of_opencode_equals_laptop_render() {
    // Rows settle out of order: an assistant message is still being written
    // when its parts ship, so the witness carries it; parts created in the
    // same millisecond sort by load index, which only the laptop knows.
    use crate::storage_v2_shipper::tests::{oc_fixture, oc_now_ms, oc_turn};
    let _guard = crate::console_adapter::agent_state_guard();
    let mut fixture = oc_fixture("ses_rebuild");
    let base = oc_now_ms() - 60_000;
    let mut envelopes = Vec::new();
    for turn in 0..6 {
        let t = base + (turn as i64) * 100;
        let (provider, state, db_path) = (&fixture.provider, &mut fixture.state, &fixture.db_path);
        let mut mid = Vec::new();
        oc_turn(provider, "ses_rebuild", turn, t, 200, &mut || {
            mid.extend(opencode_envelopes(state, db_path));
        });
        envelopes.extend(mid);
        envelopes.extend(opencode_envelopes(state, db_path));
    }
    assert!(envelopes.len() >= 6, "{} envelopes", envelopes.len());
    let mut problems = opencode_mismatches(&envelopes);
    problems.extend(worker_mismatches(&envelopes, &HashMap::new()));
    assert!(problems.is_empty(), "{}", problems.join("\n"));
    let witness_bytes: usize = envelopes
        .iter()
        .flat_map(|envelope| &envelope.facts)
        .filter(|fact| fact.kind == CAPTURE_WITNESS_FACT_KIND)
        .map(|fact| fact.payload.to_string().len())
        .max()
        .unwrap();
    assert!(
        witness_bytes < 16 * 1024,
        "witness is {witness_bytes} bytes"
    );
    assert!(
        envelopes
            .iter()
            .flat_map(|envelope| &envelope.facts)
            .filter(|fact| fact.kind == CAPTURE_WITNESS_FACT_KIND)
            .any(|fact| fact.payload["opencode"]["messages"]
                .as_array()
                .is_some_and(|messages| !messages.is_empty())),
        "no envelope shipped a part ahead of its message; the case is not exercised"
    );

    // The witness is an input: without the part indexes or the unsettled
    // messages the host cannot reproduce the laptop.
    let mut stripped = envelopes.clone();
    for envelope in &mut stripped {
        for fact in &mut envelope.facts {
            if fact.kind == CAPTURE_WITNESS_FACT_KIND {
                fact.payload["opencode"]["part_indexes"] = serde_json::json!([]);
            }
        }
    }
    assert!(!opencode_mismatches(&stripped).is_empty());
}

#[test]
fn host_rebuild_reproduces_a_conversation_reset_boundary() {
    // A managed session that moves to a new provider session opens the new
    // source with a reset boundary. Which provider session came before is
    // laptop knowledge, so it rides the witness.
    let dir = tempfile::tempdir().unwrap();
    let old_provider_id = "018f0c3a-7b2d-7f10-8a11-000000000001";
    let new_provider_id = "018f0c3a-7b2d-7f10-8a11-000000000002";
    let managed_session_id = "018f0c3a-7b2d-7f10-8a11-000000000042";
    let path_for = |id: &str| dir.path().join(format!("{id}.jsonl"));
    for (id, uuid, text, minute) in [
        (old_provider_id, "old-user", "before", "00"),
        (new_provider_id, "new-user", "after", "01"),
    ] {
        fs::write(
            path_for(id),
            format!(
                "{{\"type\":\"user\",\"sessionId\":\"{id}\",\"uuid\":\"{uuid}\",\"timestamp\":\"2026-07-12T12:{minute}:00Z\",\"message\":{{\"content\":\"{text}\"}}}}\n"
            ),
        )
        .unwrap();
    }
    let mut conn = open_db(Some(&dir.path().join("state.db"))).unwrap();
    let binding = crate::state::session_binding::SessionBinding::new(&conn);
    for id in [old_provider_id, new_provider_id] {
        binding
            .bind(
                &fs::canonicalize(path_for(id)).unwrap().to_string_lossy(),
                managed_session_id,
                "claude",
            )
            .unwrap();
    }
    let mut shipped = Shipped {
        envelopes: Vec::new(),
        media: HashMap::new(),
    };
    for id in [old_provider_id, new_provider_id] {
        let prepared = prepare::prepare_next_envelope_with_limit(
            &mut conn,
            &crate::storage_v2_shipper::tests::capabilities(),
            &path_for(id),
            "claude",
            None,
            usize::MAX / 2,
        )
        .unwrap()
        .unwrap();
        pending_source_envelope::acknowledge_and_delete(
            &mut conn,
            prepared.source_epoch,
            &prepared.envelope.expected_envelope_id,
            prepared.range_start,
            prepared.range_end,
        )
        .unwrap();
        shipped.envelopes.push(prepared.envelope);
    }
    let boundary_count = |envelope: &StorageV2Envelope| {
        envelope
            .render
            .as_ref()
            .map(|render| {
                render
                    .records
                    .iter()
                    .filter(|record| record.branch_kind.as_deref() == Some("conversation_reset"))
                    .count()
            })
            .unwrap_or(0)
    };
    assert_eq!(boundary_count(&shipped.envelopes[1]), 1);
    let problems = rebuild_mismatches(&shipped);
    assert!(problems.is_empty(), "{}", problems.join("\n"));

    let mut without = shipped.clone();
    for fact in &mut without.envelopes[1].facts {
        if fact.kind == CAPTURE_WITNESS_FACT_KIND {
            fact.payload
                .as_object_mut()
                .unwrap()
                .remove("previous_provider_session_id");
        }
    }
    assert!(!rebuild_mismatches(&without).is_empty());
}

#[test]
fn host_rebuild_keeps_a_longhouse_fork_visible() {
    // A fork Longhouse started is bound to its own thread on the laptop,
    // which keeps it in the default timeline. Only the laptop's binding
    // says so; the witness carries it.
    use crate::storage_v2_shipper::tests::{codex_forked_child_lines, FORK_CHILD_THREAD};
    let dir = tempfile::tempdir().unwrap();
    let path = dir
        .path()
        .join("rollout-2026-02-15T10-00-00-dddd1111.jsonl");
    fs::write(&path, codex_forked_child_lines()).unwrap();
    let mut conn = open_db(Some(&dir.path().join("state.db"))).unwrap();
    crate::state::session_binding::SessionBinding::new(&conn)
        .bind_for_thread(
            &stable_source_path(&path).to_string_lossy(),
            "019d2869-1111-7222-8333-aaaaaaaaaaaa",
            "codex",
            Some(FORK_CHILD_THREAD),
        )
        .unwrap();
    let prepared = prepare::prepare_next_envelope_with_limit(
        &mut conn,
        &crate::storage_v2_shipper::tests::capabilities(),
        &path,
        "codex",
        None,
        usize::MAX / 2,
    )
    .unwrap()
    .unwrap();
    assert!(!prepared.envelope.session.hidden_from_default_timeline);
    let shipped = Shipped {
        envelopes: vec![prepared.envelope],
        media: HashMap::new(),
    };
    let problems = rebuild_mismatches(&shipped);
    assert!(problems.is_empty(), "{}", problems.join("\n"));
    let mut without = shipped.clone();
    for fact in &mut without.envelopes[0].facts {
        if fact.kind == CAPTURE_WITNESS_FACT_KIND {
            fact.payload
                .as_object_mut()
                .unwrap()
                .remove("managed_binding_is_exact");
        }
    }
    assert!(!rebuild_mismatches(&without).is_empty());
}

#[test]
fn host_rebuild_withholds_the_render_the_laptop_withheld() {
    // A Cursor agent transcript with no clock and no events ships raw only;
    // the host must not mint a render for it either.
    let dir = tempfile::tempdir().unwrap();
    let transcripts = dir.path().join("agent-transcripts");
    fs::create_dir_all(&transcripts).unwrap();
    let path = transcripts.join("not-a-uuid.jsonl");
    fs::write(&path, "{}\n").unwrap();
    let shipped = ship_all(&path, "cursor", dir.path(), usize::MAX / 2);
    assert!(!shipped.envelopes.is_empty());
    assert!(shipped
        .envelopes
        .iter()
        .all(|envelope| envelope.render.is_none()));
    let problems = rebuild_mismatches(&shipped);
    assert!(problems.is_empty(), "{}", problems.join("\n"));
    let mut without = Shipped {
        envelopes: shipped.envelopes.clone(),
        media: HashMap::new(),
    };
    for envelope in &mut without.envelopes {
        for fact in &mut envelope.facts {
            if fact.kind == CAPTURE_WITNESS_FACT_KIND {
                fact.payload
                    .as_object_mut()
                    .unwrap()
                    .remove("render_withheld");
            }
        }
    }
    assert!(!rebuild_mismatches(&without).is_empty());
}

#[test]
fn render_does_not_depend_on_where_envelopes_were_cut() {
    // The served timeline must be a function of the transcript, not of how
    // the shipper happened to batch it: whole-file and 512-byte envelopes
    // render the same rows (apart from each row's index within its own
    // envelope).
    let _guard = crate::console_adapter::agent_state_guard();
    let scratch = tempfile::tempdir().unwrap();
    let previous_home = std::env::var_os("LONGHOUSE_HOME");
    unsafe {
        std::env::set_var("LONGHOUSE_HOME", scratch.path().join("longhouse"));
    }
    let rows = |shipped: &Shipped| -> Vec<Value> {
        let mut rows: Vec<Value> = shipped
            .envelopes
            .iter()
            .flat_map(|envelope| {
                envelope
                    .render
                    .iter()
                    .flat_map(|render| render.records.iter())
            })
            .map(|record| {
                let mut value = serde_json::to_value(record).unwrap();
                value.as_object_mut().unwrap().remove("raw_record_ordinal");
                value
            })
            .collect();
        rows.sort_by_key(|row| row.to_string());
        rows
    };
    let mut failures = Vec::new();
    for (tree, provider) in fixture_sets() {
        let source_root = fixtures_root().join(tree);
        let mut files = Vec::new();
        files_in(&source_root, &mut files);
        for fixture in files.into_iter().filter(|path| is_transcript(path)) {
            let relative = fixture.strip_prefix(&source_root).unwrap();
            let mut renders = Vec::new();
            for batch_bytes in [usize::MAX / 2, 512] {
                let case = tempfile::tempdir().unwrap();
                let copy_root = case.path().join("src");
                copy_fixture_tree(&source_root, &copy_root);
                let path = copy_root.join(relative);
                renders.push(rows(&ship_all(&path, provider, case.path(), batch_bytes)));
            }
            if renders[0] != renders[1] {
                let whole: std::collections::HashSet<String> =
                    renders[0].iter().map(Value::to_string).collect();
                let cut: std::collections::HashSet<String> =
                    renders[1].iter().map(Value::to_string).collect();
                failures.push(format!(
                    "{tree}/{}: only whole {:?}\n  only cut {:?}",
                    relative.display(),
                    whole.difference(&cut).take(2).collect::<Vec<_>>(),
                    cut.difference(&whole).take(2).collect::<Vec<_>>()
                ));
            }
        }
    }
    unsafe {
        match previous_home {
            Some(value) => std::env::set_var("LONGHOUSE_HOME", value),
            None => std::env::remove_var("LONGHOUSE_HOME"),
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn host_rebuild_resolves_provider_blobs_from_shipped_media() {
    // A pasted image lives in the provider's blob store, not the
    // transcript. The host has only the shipped media object, keyed by the
    // same digest, and must render the same row from it.
    use sha2::{Digest, Sha256};
    let _guard = crate::console_adapter::agent_state_guard();
    let dir = tempfile::tempdir().unwrap();
    let blob_bytes = b"\x89PNG\r\nblob-backed image".to_vec();
    let digest = format!("{:x}", Sha256::digest(&blob_bytes));
    let blob_dir = dir.path().join("agent").join("blobs");
    fs::create_dir_all(&blob_dir).unwrap();
    fs::write(blob_dir.join(&digest), &blob_bytes).unwrap();
    let session_dir = dir.path().join("agent").join("sessions").join("cwd");
    fs::create_dir_all(&session_dir).unwrap();
    let path = session_dir.join("session.jsonl");
    let header = r#"{"type":"session","id":"omp-native","cwd":"/tmp/longhouse-test","timestamp":"2026-11-14T10:00:00Z"}"#;
    let line = format!(
        r#"{{"type":"message","id":"omp-user","timestamp":"2026-11-14T10:00:01Z","message":{{"role":"user","content":[{{"type":"text","text":"look at this"}},{{"type":"image","data":"blob:sha256:{digest}","mimeType":"image/png"}}]}}}}"#
    );
    fs::write(&path, format!("{header}\n{line}\n")).unwrap();

    let shipped = ship_all(&path, "omp", dir.path(), usize::MAX / 2);
    assert_eq!(shipped.media.get(&digest), Some(&blob_bytes));
    let problems = rebuild_mismatches(&shipped);
    assert!(problems.is_empty(), "{}", problems.join("\n"));

    // Without the media the host must not invent the row it cannot see.
    let without_media = Shipped {
        envelopes: shipped.envelopes.clone(),
        media: HashMap::new(),
    };
    assert!(
        !rebuild_mismatches(&without_media).is_empty(),
        "the blob is an input: dropping it must change the rebuild"
    );
}

/// Rebuild through the worker protocol, as the Runtime Host will: each
/// epoch serialized to one request line, answers read back from stdout.
fn worker_mismatches(
    envelopes: &[StorageV2Envelope],
    media: &HashMap<String, Vec<u8>>,
) -> Vec<String> {
    worker_mismatches_in(envelopes, media, false)
}

/// Each envelope sent to the worker by itself, as the host's ingest does,
/// for the providers the Machine Agent stops shipping a render for: their
/// render must not need the epoch's earlier records.
fn single_envelope_mismatches(
    envelopes: &[StorageV2Envelope],
    media: &HashMap<String, Vec<u8>>,
) -> Vec<String> {
    let alone: Vec<StorageV2Envelope> = envelopes
        .iter()
        .filter(|envelope| super::HOST_RENDERS_ALONE.contains(&envelope.provider.as_str()))
        .cloned()
        .collect();
    worker_mismatches_in(&alone, media, true)
        .into_iter()
        .map(|problem| format!("alone: {problem}"))
        .collect()
}

fn worker_mismatches_in(
    envelopes: &[StorageV2Envelope],
    media: &HashMap<String, Vec<u8>>,
    alone: bool,
) -> Vec<String> {
    let mut epochs: Vec<Vec<&StorageV2Envelope>> = Vec::new();
    for envelope in envelopes {
        match epochs
            .iter_mut()
            .find(|epoch| !alone && epoch[0].source_epoch == envelope.source_epoch)
        {
            Some(epoch) => epoch.push(envelope),
            None => epochs.push(vec![envelope]),
        }
    }
    // Each request gets the host's spool: its records end to end, then the media.
    let spool_dir = tempfile::tempdir().unwrap();
    let mut input = String::new();
    for (index, epoch) in epochs.iter().enumerate() {
        let first = epoch[0];
        let mut spool = Vec::new();
        let mut wire = Vec::new();
        for envelope in epoch {
            let mut records = Vec::new();
            for record in &envelope.records {
                let bytes = record.bytes().unwrap();
                records.push(serde_json::json!({"source_position": record.source_position, "length": bytes.len()}));
                spool.extend(bytes);
            }
            wire.push(serde_json::json!({
                "range_start": envelope.range_start,
                "range_end": envelope.range_end,
                "records": records,
                "facts": envelope.facts,
                "media": envelope.media,
            }));
        }
        let mut media_ranges = HashMap::new();
        for (sha, bytes) in media {
            media_ranges.insert(
                sha.clone(),
                serde_json::json!({"offset": spool.len(), "length": bytes.len()}),
            );
            spool.extend(bytes);
        }
        let path = spool_dir.path().join(format!("spool-{index}"));
        fs::write(&path, spool).unwrap();
        let request = serde_json::json!({
            "id": index,
            "provider": first.provider,
            "session_id": first.session_id,
            "source_epoch": first.source_epoch,
            "epoch_opened_at": first.epoch_opened_at,
            "range_kind": first.range_kind,
            "spool": path,
            "envelopes": wire,
            "media": media_ranges,
        });
        input.push_str(&serde_json::to_string(&request).unwrap());
        input.push('\n');
    }
    let mut output = Vec::new();
    serve_normalize_worker(input.as_bytes(), &mut output).unwrap();
    // Each epoch answers one line per envelope, then its closing line.
    let mut answers: Vec<(Value, Vec<Value>)> = Vec::new();
    let mut streamed = Vec::new();
    for line in String::from_utf8(output).unwrap().lines() {
        let value: Value = serde_json::from_str(line).unwrap();
        if value["done"] == true {
            answers.push((value, std::mem::take(&mut streamed)));
        } else if value["begin"] == true {
            assert!(
                streamed.is_empty(),
                "an opening line after envelope answers"
            );
            assert_eq!(value["revision"], Value::from(normalizer_revision()));
        } else {
            streamed.push(value["envelope"].clone());
        }
    }
    assert!(
        streamed.is_empty(),
        "envelope answers after the last closing line"
    );
    let mut problems = Vec::new();
    for (epoch, (response, envelope_answers)) in epochs.iter().zip(answers) {
        if let Some(error) = response.get("error") {
            problems.push(format!("worker error: {error}"));
            continue;
        }
        assert_eq!(response["envelope_count"], Value::from(epoch.len()));
        for (envelope, answer) in epoch.iter().zip(&envelope_answers) {
            if let Some(error) = answer.get("error") {
                problems.push(format!(
                    "range {}..{}: {error}",
                    envelope.range_start, envelope.range_end
                ));
                continue;
            }
            let render = &answer["render"];
            let shipped_facts: Vec<&StorageV2ProviderFact> = envelope
                .facts
                .iter()
                .filter(|fact| fact.kind != CAPTURE_WITNESS_FACT_KIND)
                .collect();
            let pairs = [
                (
                    "render",
                    envelope
                        .render
                        .as_ref()
                        .map(|r| serde_json::to_value(&r.records).unwrap())
                        .unwrap_or(Value::Null),
                    if render["withheld"].as_bool() == Some(true) {
                        Value::Null
                    } else {
                        render["records"].clone()
                    },
                ),
                (
                    "session",
                    serde_json::to_value(&envelope.session).unwrap(),
                    render["session"].clone(),
                ),
                (
                    "media",
                    serde_json::to_value(&envelope.media).unwrap(),
                    render["media"].clone(),
                ),
                (
                    "facts",
                    serde_json::to_value(&shipped_facts).unwrap(),
                    render["facts"].clone(),
                ),
            ];
            for (what, shipped, rebuilt) in pairs {
                if shipped != rebuilt {
                    problems.push(format!(
                        "worker range {}..{} {what} differs:\n  shipped {shipped}\n  rebuilt {rebuilt}",
                        envelope.range_start, envelope.range_end
                    ));
                }
            }
        }
    }
    problems
}

#[test]
fn a_host_rebuild_names_the_generation_the_shipper_mints() {
    let session = Uuid::new_v4();
    let request = |provider: &str, range_kind: &str| EpochRequest {
        id: Value::Null,
        provider: provider.to_string(),
        session_id: session.to_string(),
        source_epoch: Uuid::new_v4().to_string(),
        epoch_opened_at: "2026-11-15T00:00:00Z".to_string(),
        range_kind: range_kind.to_string(),
        spool: None,
        envelopes: Vec::new(),
        media: HashMap::new(),
    };
    let file = epoch_generation(&request("claude", "byte_offset")).unwrap();
    assert_eq!(
        file["generation_id"],
        Value::from(render_generation_id(session).to_string())
    );
    assert_eq!(file["parser_revision"], Value::from(PARSER_REVISION));
    assert_eq!(file["ordering_revision"], Value::from(ORDERING_REVISION));
    let cursor = epoch_generation(&request("cursor", "record_ordinal")).unwrap();
    assert_eq!(
        cursor["generation_id"],
        Value::from(cursor_render_generation_id(&session.to_string()).to_string())
    );
    assert_eq!(
        cursor["parser_revision"],
        Value::from(CURSOR_PARSER_REVISION)
    );
    // A Cursor JSONL transcript goes through the file parser.
    let cursor_file = epoch_generation(&request("cursor", "byte_offset")).unwrap();
    assert_eq!(cursor_file["parser_revision"], Value::from(PARSER_REVISION));
    // Grok Build writes Cursor's store, so its epochs are Cursor's generation.
    let grok = epoch_generation(&request("grok", "record_ordinal")).unwrap();
    assert_eq!(grok, cursor);
}

#[test]
fn normalize_worker_answers_errors_and_keeps_serving() {
    let input = "not json\n{\"provider\":\"claude\",\"session_id\":\"s\",\"source_epoch\":\"e\",\"epoch_opened_at\":\"2026-11-14T00:00:00Z\",\"range_kind\":\"byte_offset\",\"envelopes\":[]}\n";
    let mut output = Vec::new();
    serve_normalize_worker(input.as_bytes(), &mut output).unwrap();
    let lines: Vec<Value> = String::from_utf8(output)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    // A bad request answers only its closing line; a readable one opens first.
    assert_eq!(lines.len(), 3);
    assert_eq!(lines[1]["begin"], Value::from(true));
    let lines = [&lines[0], &lines[2]];
    assert!(lines[0]["done"].as_bool().unwrap());
    assert!(lines[1]["done"].as_bool().unwrap());
    assert!(lines[0]["error"]
        .as_str()
        .unwrap()
        .starts_with("bad request"));
    assert_eq!(lines[0]["revision"], Value::from(normalizer_revision()));
    assert!(lines[1]["error"]
        .as_str()
        .unwrap()
        .contains("no stored envelopes"));
    // Session "s" is not a UUID, so no file-parser generation is named.
    assert!(lines[1].get("generation").is_none());
}

/// A Hatch run's transcript ships like any other, carrying the launch label
/// Hatch wrote for it, and a host rebuild from the shipped envelope (with
/// no access to the label file) reaches the same session facts.
#[test]
fn launch_label_ships_in_the_witness_and_rebuilds() {
    let _guard = crate::console_adapter::agent_state_guard();
    let scratch = tempfile::tempdir().unwrap();
    let home = scratch.path().join("longhouse");
    let previous_home = std::env::var_os("LONGHOUSE_HOME");
    unsafe {
        std::env::set_var("LONGHOUSE_HOME", &home);
    }
    let session_id = "6f1e2d3c-4b5a-4978-8a6b-5c4d3e2f1a0b";
    let caller = "99999999-8888-4777-8666-555555555555";
    let label_dir = home.join("provider-session-metadata").join("claude");
    fs::create_dir_all(&label_dir).unwrap();
    fs::write(
        label_dir.join(format!("{session_id}.json")),
        format!(
            r#"{{"provider":"claude","provider_session_id":"{session_id}","origin_kind":"hatch_automation","launch_actor":"automation","launch_surface":"hatch","hatch_run_id":"hatch_test","parent_longhouse_session_id":"{caller}"}}"#
        ),
    )
    .unwrap();
    let case = tempfile::tempdir().unwrap();
    let path = case.path().join(format!("{session_id}.jsonl"));
    fs::write(
        &path,
        format!(
            "{{\"type\":\"user\",\"uuid\":\"019c638d-0000-0000-0000-0000000000c1\",\"sessionId\":\"{session_id}\",\"timestamp\":\"2026-12-03T00:00:00Z\",\"message\":{{\"role\":\"user\",\"content\":\"review this\"}},\"cwd\":\"/tmp/proj\"}}\n\
             {{\"type\":\"assistant\",\"uuid\":\"019c638d-0000-0000-0000-0000000000c2\",\"sessionId\":\"{session_id}\",\"timestamp\":\"2026-12-03T00:00:01Z\",\"message\":{{\"role\":\"assistant\",\"content\":[{{\"type\":\"text\",\"text\":\"looks fine\"}}]}},\"cwd\":\"/tmp/proj\"}}\n"
        ),
    )
    .unwrap();
    let shipped = ship_all(&path, "claude", case.path(), usize::MAX / 2);
    // The host has neither the transcript nor the label file.
    drop(case);
    fs::remove_dir_all(&home).unwrap();
    let problems = rebuild_mismatches(&shipped);
    unsafe {
        match previous_home {
            Some(value) => std::env::set_var("LONGHOUSE_HOME", value),
            None => std::env::remove_var("LONGHOUSE_HOME"),
        }
    }
    assert!(!shipped.envelopes.is_empty());
    for envelope in &shipped.envelopes {
        let session = &envelope.session;
        assert_eq!(session.origin_kind.as_deref(), Some("hatch_automation"));
        assert_eq!(session.launch_actor.as_deref(), Some("automation"));
        assert_eq!(session.launch_surface.as_deref(), Some("hatch"));
        assert_eq!(session.parent_longhouse_session_id.as_deref(), Some(caller));
        let witness = envelope
            .facts
            .iter()
            .find(|fact| fact.kind == CAPTURE_WITNESS_FACT_KIND)
            .expect("capture witness");
        assert_eq!(
            witness.payload["launch_label"]["hatch_run_id"].as_str(),
            Some("hatch_test")
        );
    }
    assert!(problems.is_empty(), "rebuild differs: {problems:?}");
    // The witness is what carries the label: without it the host would
    // rebuild an unlabelled session.
    let mut without = shipped.clone();
    for envelope in &mut without.envelopes {
        for fact in &mut envelope.facts {
            if fact.kind == CAPTURE_WITNESS_FACT_KIND {
                fact.payload.as_object_mut().unwrap().remove("launch_label");
            }
        }
    }
    assert!(!rebuild_mismatches(&without).is_empty());
}

#[test]
fn host_rebuild_from_shipped_envelopes_equals_laptop_render() {
    let _guard = crate::console_adapter::agent_state_guard();
    let scratch = tempfile::tempdir().unwrap();
    let previous_home = std::env::var_os("LONGHOUSE_HOME");
    unsafe {
        std::env::set_var("LONGHOUSE_HOME", scratch.path().join("longhouse"));
    }
    let mut failures = Vec::new();
    let mut checked = 0usize;
    for (tree, provider) in fixture_sets() {
        let source_root = fixtures_root().join(tree);
        let mut files = Vec::new();
        files_in(&source_root, &mut files);
        for fixture in files.into_iter().filter(|path| is_transcript(path)) {
            let relative = fixture.strip_prefix(&source_root).unwrap();
            // Whole envelopes and many small ones: a resumed parse must
            // rebuild from stored raw exactly as the first one does.
            for batch_bytes in [usize::MAX / 2, 512] {
                let case = tempfile::tempdir().unwrap();
                let copy_root = case.path().join("src");
                copy_fixture_tree(&source_root, &copy_root);
                let path = copy_root.join(relative);
                let shipped = ship_all(&path, provider, case.path(), batch_bytes);
                checked += shipped.envelopes.len();
                // The host has none of the laptop's files: delete them
                // before rebuilding, so a hidden disk read cannot pass.
                drop(case);
                assert!(!path.exists());
                for problem in rebuild_mismatches(&shipped)
                    .into_iter()
                    .chain(worker_mismatches(&shipped.envelopes, &shipped.media))
                    .chain(single_envelope_mismatches(
                        &shipped.envelopes,
                        &shipped.media,
                    ))
                {
                    failures.push(format!(
                        "{tree}/{} (batch {batch_bytes}): {problem}",
                        relative.display()
                    ));
                }
            }
        }
    }
    unsafe {
        match previous_home {
            Some(value) => std::env::set_var("LONGHOUSE_HOME", value),
            None => std::env::remove_var("LONGHOUSE_HOME"),
        }
    }
    assert!(checked > 0, "no envelopes were shipped");
    assert!(
        failures.is_empty(),
        "{} of the rebuilt envelopes differ from what the laptop shipped:\n{}",
        failures.len(),
        failures.join("\n")
    );
}

// ---- Derived Antigravity witnesses ----

/// What the Runtime Host derives for an Antigravity envelope shipped before
/// capture witnesses (server `zerg/services/derived_witness.py`): the format
/// from the bytes of the epoch's first envelope, the session id as the location, the
/// epoch's opening as the clock. Its probe changes what the host does not
/// store: the location, and the clock of a range past the stream's start.
fn derived_antigravity_witnesses(
    epoch: &[&StorageV2Envelope],
    envelope: &StorageV2Envelope,
) -> Option<(CapturedWitness, CapturedWitness)> {
    let records: Vec<Vec<u8>> = epoch[0]
        .records
        .iter()
        .map(|record| record.bytes().unwrap())
        .collect();
    let alone = epoch.len() == 1 && epoch[0].range_start == 0;
    let one_value = |bytes: &[u8]| serde_json::from_slice::<Value>(bytes).is_ok();
    let first = records.first()?;
    let format = if one_value(first) {
        if !first[..first.len().saturating_sub(1)].contains(&b'\n') {
            // One line: JSONL, unless it is a minified document alone in its epoch.
            if records.len() > 1 || !alone {
                "jsonl"
            } else {
                return None;
            }
        } else if alone && records.len() == 1 {
            "json_document"
        } else {
            return None;
        }
    } else {
        let opening = first
            .split(|byte| *byte == b'\n')
            .next()
            .unwrap_or_default();
        match serde_json::from_slice::<Value>(opening) {
            Ok(Value::Object(_)) => "jsonl",
            _ => return None,
        }
    };
    let witness = |location: &str, clock: &str| -> CapturedWitness {
        serde_json::from_value(serde_json::json!({
            "identity": {"format": format, "location_session_id": location, "codex_rollout": false},
            "fallback_time": clock,
        }))
        .unwrap()
    };
    let probe_clock = if envelope.range_start == 0 && epoch[0].range_start == 0 {
        envelope.epoch_opened_at.clone()
    } else {
        "1970-01-02T00:00:00Z".to_string()
    };
    let probe_location = Uuid::new_v5(&Uuid::NAMESPACE_URL, b"derived-witness-probe").to_string();
    Some((
        witness(&envelope.session_id, &envelope.epoch_opened_at),
        witness(&probe_location, &probe_clock),
    ))
}

/// Wherever the host would accept a derived Antigravity witness (the probe
/// renders the same, and no screenshot went unresolved), the render equals
/// the one rendered from the witness the laptop captured. Legacy JSON
/// documents (Gemini `logs.json` and session files) are always accepted.
#[test]
fn derived_antigravity_witness_renders_as_the_captured_one() {
    let _guard = crate::console_adapter::agent_state_guard();
    let scratch = tempfile::tempdir().unwrap();
    let previous_home = std::env::var_os("LONGHOUSE_HOME");
    unsafe {
        std::env::set_var("LONGHOUSE_HOME", scratch.path().join("longhouse"));
    }
    let records_of = |rebuilt: &RebuiltRender| serde_json::to_value(&rebuilt.records).unwrap();
    let mut failures = Vec::new();
    let (mut accepted, mut documents, mut refused) = (0usize, 0usize, 0usize);
    for (tree, provider) in fixture_sets()
        .into_iter()
        .filter(|(_, provider)| *provider == "antigravity")
    {
        let source_root = fixtures_root().join(tree);
        let mut files = Vec::new();
        files_in(&source_root, &mut files);
        for fixture in files.into_iter().filter(|path| is_transcript(path)) {
            let relative = fixture.strip_prefix(&source_root).unwrap();
            for batch_bytes in [usize::MAX / 2, 512] {
                let case = tempfile::tempdir().unwrap();
                let copy_root = case.path().join("src");
                copy_fixture_tree(&source_root, &copy_root);
                let path = copy_root.join(relative);
                let shipped = ship_all(&path, provider, case.path(), batch_bytes);
                drop(case);
                let mut epochs: Vec<Vec<&StorageV2Envelope>> = Vec::new();
                for envelope in &shipped.envelopes {
                    match epochs
                        .iter_mut()
                        .find(|epoch| epoch[0].source_epoch == envelope.source_epoch)
                    {
                        Some(epoch) => epoch.push(envelope),
                        None => epochs.push(vec![envelope]),
                    }
                }
                let name = format!("{tree}/{} (batch {batch_bytes})", relative.display());
                for epoch in &epochs {
                    // The host spools the whole stored epoch for every envelope of it.
                    let stored = StoredSource::from_envelopes(epoch.iter().copied()).unwrap();
                    for envelope in epoch {
                        let captured = envelope_witness(envelope, |_| None).unwrap();
                        let Some((derived, probe)) = derived_antigravity_witnesses(epoch, envelope)
                        else {
                            refused += 1;
                            continue;
                        };
                        if derived.identity.format != captured.identity.format {
                            failures.push(format!(
                                "{name} range {}: derived format {:?}, captured {:?}",
                                envelope.range_start,
                                derived.identity.format,
                                captured.identity.format
                            ));
                            continue;
                        }
                        let is_document = captured.identity.format
                            == crate::pipeline::source::SourceFormat::JsonDocument;
                        let real = rebuild_envelope(&stored, envelope, &captured).unwrap();
                        let from_derived = rebuild_envelope(&stored, envelope, &derived).unwrap();
                        let from_probe = rebuild_envelope(&stored, envelope, &probe).unwrap();
                        let names_unknown_image = from_derived.records.iter().any(|record| {
                            record
                                .tool_output_text
                                .as_deref()
                                .is_some_and(|text| text.contains("[image unavailable: "))
                        });
                        if records_of(&from_derived) != records_of(&from_probe)
                            || names_unknown_image
                        {
                            if is_document {
                                failures.push(format!(
                                    "{name}: a JSON document's derived render was refused"
                                ));
                            }
                            refused += 1;
                            continue;
                        }
                        accepted += 1;
                        documents += usize::from(is_document);
                        if records_of(&from_derived) != records_of(&real) {
                            failures.push(format!(
                                "{name} range {}..{}: accepted derived render differs:\n  captured {}\n  derived  {}",
                                envelope.range_start,
                                envelope.range_end,
                                records_of(&real),
                                records_of(&from_derived)
                            ));
                        }
                    }
                }
            }
        }
    }
    unsafe {
        match previous_home {
            Some(value) => std::env::set_var("LONGHOUSE_HOME", value),
            None => std::env::remove_var("LONGHOUSE_HOME"),
        }
    }
    assert!(
        failures.is_empty(),
        "{} derived Antigravity witnesses render differently:\n{}",
        failures.len(),
        failures.join("\n")
    );
    assert!(documents > 0, "no JSON document was derived");
    assert!(accepted > documents, "no JSONL envelope was derived");
    eprintln!("derived Antigravity witnesses: {accepted} accepted ({documents} documents), {refused} refused");
}

// ---- Cursor store ----

const CURSOR_CONVERSATION: &str = "7c1d2e3f-4a5b-4c6d-8e7f-9a0b1c2d3e4f";
const MANAGED_SESSION: &str = "018f0c3a-7b2d-7f10-8a11-1234567890ab";

fn blob_id(byte: u8) -> String {
    format!("{byte:02x}").repeat(32)
}

fn hex_text(text: &str) -> String {
    text.bytes().map(|byte| format!("{byte:02x}")).collect()
}

/// A Cursor store: `meta['0']` names the root, the root lists messages.
fn write_cursor_store(path: &Path, root_byte: u8, messages: &[(u8, serde_json::Value)]) {
    let store = rusqlite::Connection::open(path).unwrap();
    store
        .execute_batch(
            "CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value BLOB);
             CREATE TABLE IF NOT EXISTS blobs (id TEXT PRIMARY KEY, data BLOB);",
        )
        .unwrap();
    let root_id = blob_id(root_byte);
    let metadata = format!(
        r#"{{"agentId":"{CURSOR_CONVERSATION}","latestRootBlobId":"{root_id}","createdAt":1773403200000}}"#
    );
    store
        .execute(
            "INSERT OR REPLACE INTO meta (key, value) VALUES ('0', ?1)",
            [hex_text(&metadata)],
        )
        .unwrap();
    let mut root = Vec::new();
    for (byte, message) in messages {
        root.extend_from_slice(&[0x0a, 0x20]);
        root.extend_from_slice(&[*byte; 32]);
        store
            .execute(
                "INSERT OR IGNORE INTO blobs (id, data) VALUES (?1, ?2)",
                rusqlite::params![blob_id(*byte), serde_json::to_vec(message).unwrap()],
            )
            .unwrap();
    }
    store
        .execute(
            "INSERT OR IGNORE INTO blobs (id, data) VALUES (?1, ?2)",
            rusqlite::params![root_id, root],
        )
        .unwrap();
}

fn user(text: &str) -> serde_json::Value {
    serde_json::json!({"role":"user","content":[{"type":"text","text":format!("<user_query>{text}</user_query>")}]})
}

fn assistant(text: &str) -> serde_json::Value {
    serde_json::json!({"role":"assistant","content":[
        {"type":"reasoning","text":format!("thinking about {text}")},
        {"type":"text","text":text},
        {"type":"tool-call","toolName":"Shell","toolCallId":format!("call-{text}"),"args":{"command":"ls"}}
    ]})
}

fn first_turns() -> Vec<(u8, serde_json::Value)> {
    vec![
        (0x11, user("do work")),
        (0x12, assistant("first answer")),
        (0x13, user("Briefly inform the user about the task result")),
        (0x14, assistant("auto answer")),
    ]
}

fn later_turns() -> Vec<(u8, serde_json::Value)> {
    let mut turns = first_turns();
    turns.push((0x15, user("keep going")));
    turns.push((0x16, assistant("second answer")));
    turns
}

fn ship_cursor(conn: &mut rusqlite::Connection, path: &Path, batch: u64) -> Vec<StorageV2Envelope> {
    let mut shipped = Vec::new();
    for _ in 0..10_000 {
        match super::cursor_store_source::prepare_next_cursor_envelope_outcome_with_limit(
            conn,
            &crate::storage_v2_shipper::tests::capabilities(),
            path,
            batch,
        )
        .unwrap()
        {
            CursorPreparationOutcome::Envelope(prepared) => {
                pending_source_envelope::acknowledge_and_delete(
                    conn,
                    prepared.source_epoch,
                    &prepared.envelope.expected_envelope_id,
                    prepared.range_start,
                    prepared.range_end,
                )
                .unwrap();
                shipped.push(prepared.envelope);
            }
            CursorPreparationOutcome::Continue => continue,
            CursorPreparationOutcome::Current | CursorPreparationOutcome::WaitingOnClaim => {
                return shipped;
            }
        }
    }
    panic!("Cursor store never finished shipping");
}

/// Rebuild every envelope from what the host holds and compare.
fn cursor_rebuild_mismatches(envelopes: &[StorageV2Envelope]) -> Vec<String> {
    let mut problems = Vec::new();
    for (index, envelope) in envelopes.iter().enumerate() {
        let stored: Vec<&StorageV2Envelope> = envelopes[..=index]
            .iter()
            .filter(|earlier| earlier.source_epoch == envelope.source_epoch)
            .collect();
        let rebuilt = match with_witness_label(envelope, rebuild_cursor_envelope(&stored, envelope))
        {
            Ok(rebuilt) => rebuilt,
            Err(error) => {
                problems.push(format!("{}: {error:#}", envelope.range_start));
                continue;
            }
        };
        problems.extend(compare_rebuilt(envelope, &rebuilt));
    }
    problems
}

struct CursorCase {
    envelopes: Vec<StorageV2Envelope>,
}

/// Ship a store, grow it by one turn, ship again. `managed` binds it to a
/// launch with hook receipts whose last turn failed.
fn run_cursor_case(batch: u64, prompt_history: bool, managed: bool) -> CursorCase {
    run_cursor_case_with_label(batch, prompt_history, managed, None)
}

/// `hatch_caller`, when set, writes the launch label Hatch writes for a
/// Cursor run it started, naming that caller.
fn run_cursor_case_with_label(
    batch: u64,
    prompt_history: bool,
    managed: bool,
    hatch_caller: Option<&str>,
) -> CursorCase {
    let _guard = crate::console_adapter::agent_state_guard();
    let dir = tempfile::tempdir().unwrap();
    let store_dir = dir
        .path()
        .join("cursor/chats/workspace")
        .join(CURSOR_CONVERSATION);
    fs::create_dir_all(&store_dir).unwrap();
    fs::write(
        store_dir.join("meta.json"),
        serde_json::to_vec(&serde_json::json!({
            "schemaVersion": 1,
            "createdAtMs": 1_773_403_200_000_i64,
            "updatedAtMs": 1_773_403_260_000_i64,
            "cwd": "/tmp/longhouse-test/cursor-project",
        }))
        .unwrap(),
    )
    .unwrap();
    if prompt_history {
        fs::write(
            store_dir.join("prompt_history.json"),
            serde_json::to_vec(&serde_json::json!(["do work", "keep going", "unrelated"])).unwrap(),
        )
        .unwrap();
    }
    if let Some(caller) = hatch_caller {
        let label_dir = dir
            .path()
            .join("longhouse/provider-session-metadata/cursor");
        fs::create_dir_all(&label_dir).unwrap();
        fs::write(
            label_dir.join(format!("{CURSOR_CONVERSATION}.json")),
            format!(
                r#"{{"provider":"cursor","provider_session_id":"{CURSOR_CONVERSATION}","origin_kind":"hatch_automation","launch_actor":"automation","launch_surface":"hatch","hatch_run_id":"hatch_cursor","parent_longhouse_session_id":"{caller}"}}"#
            ),
        )
        .unwrap();
    }
    let helm = dir.path().join("longhouse/managed-local/cursor-helm");
    if managed {
        fs::create_dir_all(helm.join("binding-probes")).unwrap();
        fs::create_dir_all(helm.join("hook-events")).unwrap();
        fs::write(
            helm.join("binding-probes")
                .join(format!("{MANAGED_SESSION}.json")),
            serde_json::to_vec(&serde_json::json!({
                "schema_version": 2,
                "provider": "cursor",
                "status": "observed",
                "session_id": MANAGED_SESSION,
                "thread_id": "thread-main",
                "launch_id": "launch-1",
                "conversation_uuid": CURSOR_CONVERSATION,
                // The managed session ran this conversation before: its
                // first envelope opens with a reset boundary.
                "previous_conversation_uuids": ["5f0e1d2c-3b4a-4968-8776-655443322110"],
                "hook_observed_at": "2026-07-17T00:00:00Z"
            }))
            .unwrap(),
        )
        .unwrap();
    }
    let write_receipts = |rows: &[serde_json::Value]| {
        if !managed {
            return;
        }
        let text = rows
            .iter()
            .map(|row| row.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        fs::write(
            helm.join("hook-events")
                .join(format!("{MANAGED_SESSION}.ndjson")),
            format!("{text}\n"),
        )
        .unwrap();
    };
    let receipt = |event: &str, generation: &str, payload: serde_json::Value| {
        let mut payload = payload;
        payload["generation_id"] = serde_json::json!(generation);
        serde_json::json!({
            "conversation_id": CURSOR_CONVERSATION,
            "event": event,
            "launch_id": "launch-1",
            "observed_at": "2026-07-17T00:01:00Z",
            "payload": payload,
        })
    };
    let first_receipts = vec![
        receipt(
            "beforeSubmitPrompt",
            "g1",
            serde_json::json!({"prompt":"do work"}),
        ),
        receipt(
            "afterAgentResponse",
            "g1",
            serde_json::json!({"text":"first answer"}),
        ),
        receipt("stop", "g1", serde_json::json!({"status":"completed"})),
    ];
    let mut later_receipts = first_receipts.clone();
    later_receipts.push(receipt(
        "beforeSubmitPrompt",
        "g2",
        serde_json::json!({"prompt":"keep going"}),
    ));
    later_receipts.push(receipt("stop", "g2", serde_json::json!({"status":"error"})));

    let path = store_dir.join("store.db");
    let envelopes = temp_env::with_vars(
        [
            (
                "CURSOR_HOME",
                Some(dir.path().join("cursor").into_os_string()),
            ),
            (
                "XDG_CONFIG_HOME",
                Some(dir.path().join("config").into_os_string()),
            ),
            (
                "LONGHOUSE_HOME",
                Some(dir.path().join("longhouse").into_os_string()),
            ),
        ],
        || {
            let mut conn = open_db(Some(&dir.path().join("state.db"))).unwrap();
            write_cursor_store(&path, 0xa1, &first_turns());
            write_receipts(&first_receipts);
            let mut envelopes = ship_cursor(&mut conn, &path, batch);
            write_cursor_store(&path, 0xa2, &later_turns());
            write_receipts(&later_receipts);
            envelopes.extend(ship_cursor(&mut conn, &path, batch));
            envelopes
        },
    );
    CursorCase { envelopes }
}

#[test]
fn host_rebuilds_cursor_store_envelopes_from_stored_records_and_witness() {
    let mut checked = 0;
    let mut failures = Vec::new();
    for (batch, prompt_history, managed) in [
        (u64::MAX / 2, false, false),
        (1, false, false),
        (u64::MAX / 2, true, false),
        (u64::MAX / 2, true, true),
        (1, true, true),
    ] {
        let case = run_cursor_case(batch, prompt_history, managed);
        assert!(
            case.envelopes
                .iter()
                .any(|envelope| envelope.render.is_some()),
            "case (batch {batch}, history {prompt_history}, managed {managed}) rendered nothing"
        );
        let witness_bytes = case
            .envelopes
            .iter()
            .map(|envelope| {
                serde_json::to_vec(&envelope.facts[0].payload)
                    .unwrap()
                    .len()
            })
            .max()
            .unwrap();
        eprintln!(
            "cursor case batch={batch} history={prompt_history} managed={managed}: {} envelopes, largest witness {witness_bytes} bytes",
            case.envelopes.len()
        );
        checked += case.envelopes.len();
        for problem in cursor_rebuild_mismatches(&case.envelopes) {
            failures.push(format!(
                "(batch {batch}, history {prompt_history}, managed {managed}) {problem}"
            ));
        }
    }
    assert!(checked > 0);
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn cursor_rebuild_depends_on_the_witness_answers() {
    // The managed case exercises suppression, the failure row, the thread
    // and the typed-prompt labels: blanking the witness answers must break
    // the rebuild, or the check above proves nothing.
    let case = run_cursor_case(u64::MAX / 2, true, true);
    assert!(
        case.envelopes
            .iter()
            .any(|envelope| envelope.facts[0].payload["cursor"]
                .get("previous_provider_session_id")
                .is_some()),
        "the managed case must ship a reset boundary"
    );
    assert!(cursor_rebuild_mismatches(&case.envelopes).is_empty());
    // Each answer on its own is load-bearing.
    for field in [
        "typed_prompts",
        "suppressed",
        "abandoned",
        "turn_failure",
        "thread_id",
        "previous_provider_session_id",
    ] {
        let mut stripped = case.envelopes.clone();
        for envelope in &mut stripped {
            envelope.facts[0].payload["cursor"]
                .as_object_mut()
                .unwrap()
                .remove(field);
        }
        assert!(
            !cursor_rebuild_mismatches(&stripped).is_empty(),
            "stripping {field} from the witness did not change the rebuild"
        );
    }
}

/// A `hatch grok` run lands in the Cursor store like any conversation.
/// Hatch's label must hide it under its caller, and the host must reach
/// the same answer from the witness alone.
#[test]
fn cursor_store_hatch_run_is_labelled_and_rebuilds() {
    let caller = "135de895-2fb9-4901-b961-a20dbd3278f0";
    let case = run_cursor_case_with_label(u64::MAX / 2, false, false, Some(caller));
    assert!(!case.envelopes.is_empty());
    for envelope in &case.envelopes {
        let session = &envelope.session;
        assert_eq!(session.origin_kind.as_deref(), Some("hatch_automation"));
        assert_eq!(session.launch_actor.as_deref(), Some("automation"));
        assert_eq!(session.launch_surface.as_deref(), Some("hatch"));
        assert!(session.hidden_from_default_timeline);
        assert_eq!(session.parent_longhouse_session_id.as_deref(), Some(caller));
        assert_eq!(
            envelope.facts[0].payload["launch_label"]["hatch_run_id"].as_str(),
            Some("hatch_cursor")
        );
    }
    assert!(cursor_rebuild_mismatches(&case.envelopes).is_empty());
    // A Runtime Host's envelopes carry the Longhouse session id and no
    // provider session id; the label must still apply there.
    let mut as_host = case.envelopes.clone();
    for envelope in &mut as_host {
        envelope.session.provider_session_id = None;
    }
    for (index, envelope) in as_host.iter().enumerate() {
        let stored: Vec<&StorageV2Envelope> = as_host[..=index]
            .iter()
            .filter(|earlier| earlier.source_epoch == envelope.source_epoch)
            .collect();
        let rebuilt =
            with_witness_label(envelope, rebuild_cursor_envelope(&stored, envelope)).unwrap();
        assert_eq!(
            rebuilt.session.origin_kind.as_deref(),
            Some("hatch_automation")
        );
        assert_eq!(
            rebuilt.session.parent_longhouse_session_id.as_deref(),
            Some(caller)
        );
    }
    let mut stripped = case.envelopes.clone();
    for envelope in &mut stripped {
        envelope.facts[0]
            .payload
            .as_object_mut()
            .unwrap()
            .remove("launch_label");
    }
    assert!(
        !cursor_rebuild_mismatches(&stripped).is_empty(),
        "the witness label must decide the rebuilt origin"
    );

    // Without a label the same store stays an ordinary Cursor session.
    let plain = run_cursor_case(u64::MAX / 2, false, false);
    assert!(plain
        .envelopes
        .iter()
        .all(|envelope| envelope.session.origin_kind.as_deref() == Some("cursor_store")));
}

// ---- Cursor compaction history ----

/// A Cursor store after compactions: the root lists its messages (field 1)
/// and every compaction archive (field 13, oldest first). Each archive lists
/// the messages it summarized away (field 1), repeats the summary text
/// (field 2), carries a count this reader skips (field 3) and names the
/// summary message (field 4), as real stores do (2026-12-10).
fn write_compacted_cursor_store(
    path: &Path,
    root_byte: u8,
    messages: &[(u8, serde_json::Value)],
    archives: &[(u8, Vec<u8>, u8)],
) {
    write_cursor_store(path, root_byte, messages);
    let store = rusqlite::Connection::open(path).unwrap();
    let id_field = |field: u8, byte: u8| {
        let mut out = vec![(field << 3) | 2, 0x20];
        out.extend_from_slice(&[byte; 32]);
        out
    };
    let mut root: Vec<u8> = messages
        .iter()
        .flat_map(|(byte, _)| id_field(1, *byte))
        .collect();
    for (archive_byte, archived, summary_byte) in archives {
        let mut archive: Vec<u8> = archived
            .iter()
            .flat_map(|byte| id_field(1, *byte))
            .collect();
        archive.extend([0x12, 0x07]);
        archive.extend(b"Summary");
        archive.extend([0x18, 0x04]);
        archive.extend(id_field(4, *summary_byte));
        store
            .execute(
                "INSERT OR IGNORE INTO blobs (id, data) VALUES (?1, ?2)",
                rusqlite::params![blob_id(*archive_byte), archive],
            )
            .unwrap();
        root.extend(id_field(13, *archive_byte));
    }
    store
        .execute(
            "INSERT OR REPLACE INTO blobs (id, data) VALUES (?1, ?2)",
            rusqlite::params![blob_id(root_byte), root],
        )
        .unwrap();
}

fn cursor_system(text: &str) -> serde_json::Value {
    serde_json::json!({"role":"system","content":text})
}

fn cursor_user_info(text: &str) -> serde_json::Value {
    serde_json::json!({"role":"user","content":[{"type":"text","text":format!("<user_info>{text}</user_info>")}]})
}

fn cursor_summary(text: &str) -> serde_json::Value {
    serde_json::json!({
        "role":"user",
        "content": format!("Your conversation was summarized due to context constraints.\n<summary_content>{text}</summary_content>"),
        "providerOptions":{"cursor":{"isSummary":true}}
    })
}

/// The conversation rows of an epoch in order: every envelope's render rows
/// but system context and reasoning.
fn served_records<'a>(
    envelopes: &'a [StorageV2Envelope],
    epoch: &str,
) -> Vec<&'a StorageV2RenderRecord> {
    let mut rows: Vec<&StorageV2RenderRecord> = envelopes
        .iter()
        .filter(|envelope| envelope.source_epoch == epoch)
        .filter_map(|envelope| envelope.render.as_ref())
        .flat_map(|render| render.records.iter())
        .filter(|record| record.role != "system" || record.item.compaction.is_some())
        .filter(|record| record.branch_kind.as_deref() != Some("reasoning"))
        .collect();
    rows.sort_by_key(|record| {
        (
            record.order_time_us,
            record.source_position,
            record.event_subordinal,
        )
    });
    rows
}

fn served_rows(envelopes: &[StorageV2Envelope], epoch: &str) -> Vec<(String, String)> {
    served_records(envelopes, epoch)
        .into_iter()
        .map(|record| {
            let text = record.content_text.clone().unwrap_or_default();
            if record.item.compaction.is_some() {
                ("compaction".to_string(), text)
            } else {
                (record.role.clone(), text)
            }
        })
        .filter(|(role, text)| !(role == "assistant" && text.is_empty()))
        .collect()
}

fn texts(rows: &[(String, String)]) -> Vec<String> {
    rows.iter()
        .map(|(role, text)| {
            if role == "compaction" {
                let summary = text
                    .split("<summary_content>")
                    .nth(1)
                    .and_then(|rest| rest.split("</summary_content>").next())
                    .unwrap_or_default();
                format!("compaction: {summary}")
            } else {
                format!("{role}: {text}")
            }
        })
        .collect()
}

/// Cursor compacts by writing a short new root. The served session must keep
/// every message from before each compaction, each compaction as its row in
/// the place Cursor compacted, and a host must rebuild it from the stored
/// records and the witness alone. A parser revision replay keeps it all too.
#[test]
fn cursor_compactions_keep_the_whole_conversation_and_rebuild_on_the_host() {
    for batch in [u64::MAX / 2, 1] {
        let _guard = crate::console_adapter::agent_state_guard();
        let dir = tempfile::tempdir().unwrap();
        let store_dir = dir
            .path()
            .join("cursor/chats/workspace")
            .join(CURSOR_CONVERSATION);
        fs::create_dir_all(&store_dir).unwrap();
        let path = store_dir.join("store.db");
        let (p1, a1, p2, a2, a3, p3, a4, a5) = (0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17, 0x18);
        let (summary_one, summary_two, archive_one, archive_two) = (0x21, 0x22, 0x31, 0x32);
        temp_env::with_vars(
            [
                (
                    "CURSOR_HOME",
                    Some(dir.path().join("cursor").into_os_string()),
                ),
                (
                    "XDG_CONFIG_HOME",
                    Some(dir.path().join("config").into_os_string()),
                ),
                (
                    "LONGHOUSE_HOME",
                    Some(dir.path().join("longhouse").into_os_string()),
                ),
            ],
            || {
                let mut conn = open_db(Some(&dir.path().join("state.db"))).unwrap();
                let mut envelopes = Vec::new();
                // Before any compaction.
                write_cursor_store(
                    &path,
                    0xa1,
                    &[
                        (0x01, cursor_system("system one")),
                        (0x02, cursor_user_info("info one")),
                        (p1, user("do work")),
                        (a1, assistant("first answer")),
                        (p2, user("keep going")),
                        (a2, assistant("working on it")),
                    ],
                );
                envelopes.extend(ship_cursor(&mut conn, &path, batch));
                // Compacted mid-turn: the prompt in progress is carried into
                // the new root ahead of the summary.
                write_compacted_cursor_store(
                    &path,
                    0xa2,
                    &[
                        (0x03, cursor_system("system two")),
                        (0x04, cursor_user_info("info two")),
                        (p2, user("keep going")),
                        (summary_one, cursor_summary("first summary")),
                        (a3, assistant("after the first compaction")),
                    ],
                    &[(archive_one, vec![p1, a1, p2, a2], summary_one)],
                );
                envelopes.extend(ship_cursor(&mut conn, &path, batch));
                // Compacted again as a prompt arrived: the prompt follows the
                // summary in the new root.
                // a4 answered the third request before the second compaction;
                // only the archive lists it now.
                rusqlite::Connection::open(&path)
                    .unwrap()
                    .execute(
                        "INSERT INTO blobs (id, data) VALUES (?1, ?2)",
                        rusqlite::params![
                            blob_id(a4),
                            serde_json::to_vec(&assistant("third answer")).unwrap()
                        ],
                    )
                    .unwrap();
                write_compacted_cursor_store(
                    &path,
                    0xa3,
                    &[
                        (0x05, cursor_system("system three")),
                        (0x06, cursor_user_info("info three")),
                        (summary_two, cursor_summary("second summary")),
                        (p3, user("third request")),
                        (a5, assistant("after the second compaction")),
                    ],
                    &[
                        (archive_one, vec![p1, a1, p2, a2], summary_one),
                        (archive_two, vec![p2, a3, p3, a4], summary_two),
                    ],
                );
                envelopes.extend(ship_cursor(&mut conn, &path, batch));

                let expected = vec![
                    "user: do work",
                    "assistant: first answer",
                    "user: keep going",
                    "assistant: working on it",
                    "compaction: first summary",
                    "assistant: after the first compaction",
                    "user: third request",
                    "assistant: third answer",
                    "compaction: second summary",
                    "assistant: after the second compaction",
                ];
                let latest = envelopes.last().unwrap().source_epoch.clone();
                assert_eq!(
                    texts(&served_rows(&envelopes, &latest)),
                    expected,
                    "batch {batch}: the epoch after two compactions serves the whole conversation"
                );
                let mismatches = cursor_rebuild_mismatches(&envelopes);
                assert!(
                    mismatches.is_empty(),
                    "batch {batch}: {}",
                    mismatches.join("\n")
                );

                // The archives decide the rebuild: a witness without them
                // indexes the current root alone and rebuilds differently.
                let mut stripped = envelopes.clone();
                for envelope in &mut stripped {
                    envelope.facts[0].payload["cursor"]
                        .as_object_mut()
                        .unwrap()
                        .remove("compaction_archives");
                }
                assert!(
                    !cursor_rebuild_mismatches(&stripped).is_empty(),
                    "batch {batch}: stripping compaction_archives did not change the rebuild"
                );

                // A parser revision bump replays the store from the start and
                // still serves every compaction's history.
                let opaque = cursor_store::cursor_opaque_source_id(CURSOR_CONVERSATION);
                let epoch = source_epoch::active_source_epoch(&conn, "cursor", &opaque)
                    .unwrap()
                    .unwrap();
                conn.execute(
                    "UPDATE source_epoch_registry SET source_revision = 'cursor-store-render-old'
                     WHERE source_epoch = ?1",
                    [epoch.to_string()],
                )
                .unwrap();
                let replay = ship_cursor(&mut conn, &path, batch);
                let replayed = replay.last().unwrap().source_epoch.clone();
                assert_ne!(replayed, epoch.to_string());
                assert_eq!(
                    texts(&served_rows(&replay, &replayed)),
                    expected,
                    "batch {batch}: a replay serves the whole conversation"
                );
                let mut all = envelopes;
                all.extend(replay);
                let mismatches = cursor_rebuild_mismatches(&all);
                assert!(
                    mismatches.is_empty(),
                    "batch {batch}: {}",
                    mismatches.join("\n")
                );
            },
        );
    }
}

/// An epoch spooled by an engine from before compaction archives were read
/// (before `cursor-store-render-v12`) holds the root observation early and an
/// archive blob wherever the blob walk reached it, later. Drained by this
/// engine, an envelope that ends past the root observation but before the
/// archive must still carry the root order, or the host cannot rebuild it.
#[test]
fn cursor_envelope_before_a_stored_archive_carries_the_root_order() {
    let _guard = crate::console_adapter::agent_state_guard();
    let dir = tempfile::tempdir().unwrap();
    let store_dir = dir
        .path()
        .join("cursor/chats/workspace")
        .join(CURSOR_CONVERSATION);
    fs::create_dir_all(&store_dir).unwrap();
    let path = store_dir.join("store.db");
    let (p1, a1, p2, a2, a3) = (0x11, 0x12, 0x13, 0x14, 0x15);
    let (summary, archive) = (0x21, 0x31);
    temp_env::with_vars(
        [
            (
                "CURSOR_HOME",
                Some(dir.path().join("cursor").into_os_string()),
            ),
            (
                "XDG_CONFIG_HOME",
                Some(dir.path().join("config").into_os_string()),
            ),
            (
                "LONGHOUSE_HOME",
                Some(dir.path().join("longhouse").into_os_string()),
            ),
        ],
        || {
            write_cursor_store(
                &path,
                0xa1,
                &[
                    (p1, user("do work")),
                    (a1, assistant("first answer")),
                    (p2, user("keep going")),
                    (a2, assistant("working on it")),
                ],
            );
            write_compacted_cursor_store(
                &path,
                0xa2,
                &[
                    (0x03, cursor_system("system two")),
                    (summary, cursor_summary("the summary")),
                    (a3, assistant("after the compaction")),
                ],
                &[(archive, vec![p1, a1, p2, a2], summary)],
            );
            let mut conn = open_db(Some(&dir.path().join("state.db"))).unwrap();
            // Spool the epoch without shipping any of it.
            let CursorPreparationOutcome::Envelope(first) =
                super::cursor_store_source::prepare_next_cursor_envelope_outcome_with_limit(
                    &mut conn,
                    &crate::storage_v2_shipper::tests::capabilities(),
                    &path,
                    u64::MAX / 2,
                )
                .unwrap()
            else {
                panic!("the first capture prepares an envelope");
            };
            let epoch = first.source_epoch;
            conn.execute(
                "DELETE FROM pending_source_envelope WHERE source_epoch = ?1",
                [epoch.to_string()],
            )
            .unwrap();
            // Lay the records out as the older engine did: the root
            // observation ahead of the archive blob.
            let records = crate::state::cursor_store_records::cursor_records_from(
                &conn,
                epoch,
                0,
                u64::MAX / 2,
                u64::MAX / 2,
            )
            .unwrap();
            let position_of = |wanted: &dyn Fn(&serde_json::Value) -> bool| {
                records
                    .iter()
                    .find(|record| wanted(&serde_json::from_slice(&record.bytes).unwrap()))
                    .map(|record| record.source_position as i64)
                    .unwrap()
            };
            let root_observation = position_of(&|value| value["kind"] == "root_observation");
            let archive_blob = position_of(&|value| {
                value["kind"] == "blob" && value["blob_id"] == blob_id(archive).as_str()
            });
            assert!(
                archive_blob < root_observation,
                "this engine records the archive first"
            );
            for (from, to) in [
                (archive_blob, -1),
                (root_observation, archive_blob),
                (-1, root_observation),
            ] {
                conn.execute(
                    "UPDATE cursor_store_raw_record SET source_position = ?1
                     WHERE source_epoch = ?2 AND source_position = ?3",
                    rusqlite::params![to, epoch.to_string(), from],
                )
                .unwrap();
            }
            conn.execute(
                "UPDATE source_epoch_registry SET source_revision = 'cursor-store-render-v11'
                 WHERE source_epoch = ?1",
                [epoch.to_string()],
            )
            .unwrap();

            // One record per envelope: one envelope ends right after the
            // root observation, before the archive.
            let envelopes = ship_cursor(&mut conn, &path, 1);
            assert!(
                envelopes
                    .iter()
                    .any(|envelope| envelope.source_epoch == epoch.to_string()),
                "the older epoch drains"
            );
            let mismatches = cursor_rebuild_mismatches(&envelopes);
            assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
        },
    );
}

// ---- Grok Build: Cursor's harness in Grok's own store ----

const GROK_SESSION: &str = "0b7d0c3e-4a51-4c4e-9a3e-6f1d2c9b8a70";

/// A Grok Build 2.x session as Grok 2.0.25 writes it (measured 2026-12-20;
/// `cursor_store::StoreLayout::GrokAgentHost`): the `ItemTable` manifest names
/// the root, `cursorDiskKV` holds each blob under `agentKv:blob:<id>`, and the
/// messages are Cursor's.
/// `turns` is the root's turn list (field 8), one `(blob, bytes)` per turn and
/// step; the first of each turn's is the turn itself.
fn write_grok_store(
    path: &Path,
    root_byte: u8,
    messages: &[(u8, serde_json::Value)],
    turns: &[Vec<(u8, Vec<u8>)>],
) {
    let store = rusqlite::Connection::open(path).unwrap();
    store
        .execute_batch(
            "CREATE TABLE IF NOT EXISTS ItemTable (key TEXT UNIQUE ON CONFLICT REPLACE, value BLOB);
             CREATE TABLE IF NOT EXISTS cursorDiskKV (key TEXT UNIQUE ON CONFLICT REPLACE, value BLOB);",
        )
        .unwrap();
    let root_id = blob_id(root_byte);
    store
        .execute(
            "INSERT INTO ItemTable (key, value) VALUES ('agentHost:sessionManifest', ?1)",
            [format!(
                r#"{{"manifestVersion":1,"sessionId":"{GROK_SESSION}","latestRootBlobIdHex":"{root_id}","origin":"host-native","createdAtMs":1797809654087,"migratedBlobCount":0}}"#
            )],
        )
        .unwrap();
    let mut root = Vec::new();
    for (byte, message) in messages {
        root.extend_from_slice(&[0x0a, 0x20]);
        root.extend_from_slice(&[*byte; 32]);
        store
            .execute(
                "INSERT OR IGNORE INTO cursorDiskKV (key, value) VALUES (?1, ?2)",
                rusqlite::params![
                    format!("agentKv:blob:{}", blob_id(*byte)),
                    serde_json::to_vec(message).unwrap()
                ],
            )
            .unwrap();
    }
    for turn in turns {
        root.extend(field(8, &[turn[0].0; 32]));
        for (byte, bytes) in turn {
            store
                .execute(
                    "INSERT OR IGNORE INTO cursorDiskKV (key, value) VALUES (?1, ?2)",
                    rusqlite::params![format!("agentKv:blob:{}", blob_id(*byte)), bytes],
                )
                .unwrap();
        }
    }
    store
        .execute(
            "INSERT OR IGNORE INTO cursorDiskKV (key, value) VALUES (?1, ?2)",
            rusqlite::params![format!("agentKv:blob:{root_id}"), root],
        )
        .unwrap();
}

/// A length-delimited protobuf field short enough for a one-byte length.
fn field(number: u8, bytes: &[u8]) -> Vec<u8> {
    let mut out = vec![number << 3 | 2, u8::try_from(bytes.len()).unwrap()];
    assert!(number < 16 && bytes.len() < 128);
    out.extend_from_slice(bytes);
    out
}

/// A varint field holding an epoch-ms time.
fn time_field(number: u8, mut at_ms: i64) -> Vec<u8> {
    let key = u16::from(number) << 3;
    let mut out = if key < 0x80 {
        vec![key as u8]
    } else {
        vec![key as u8 | 0x80, (key >> 7) as u8]
    };
    while at_ms >= 0x80 {
        out.push(at_ms as u8 | 0x80);
        at_ms >>= 7;
    }
    out.push(at_ms as u8);
    out
}

const GROK_CREATED_AT_MS: i64 = 1_797_809_654_087;

/// One turn as Grok records it: the prompt sent `prompt_at` ms after the
/// session began, and the reply complete at `reply_at`.
fn grok_turn(blob: u8, prompt: (&str, i64), reply: (&str, i64)) -> Vec<(u8, Vec<u8>)> {
    let ids = [field(1, &[blob + 1; 32]), field(2, &[blob + 2; 32])].concat();
    vec![
        (blob, field(1, &ids)),
        (
            blob + 1,
            [
                field(1, prompt.0.as_bytes()),
                time_field(25, GROK_CREATED_AT_MS + prompt.1),
            ]
            .concat(),
        ),
        (
            blob + 2,
            field(
                1,
                &[
                    field(1, reply.0.as_bytes()),
                    time_field(2, GROK_CREATED_AT_MS + reply.1 - 40),
                    time_field(3, GROK_CREATED_AT_MS + reply.1),
                ]
                .concat(),
            ),
        ),
    ]
}

/// Grok Build 2.x writes Cursor's store into its own container. Its sessions
/// ship under their own provider, source and session ids, render as Cursor's
/// do, and a host's normalizer rebuilds them from the stored records alone.
#[test]
fn grok_store_ships_as_its_own_provider_and_rebuilds_on_the_host() {
    for batch in [u64::MAX / 2, 1] {
        let _guard = crate::console_adapter::agent_state_guard();
        let dir = tempfile::tempdir().unwrap();
        let session_dir = dir
            .path()
            .join("grok/agent-host/sessions")
            .join(GROK_SESSION);
        fs::create_dir_all(&session_dir).unwrap();
        fs::write(
            session_dir.join("meta.json"),
            serde_json::to_vec(&serde_json::json!({
                "schemaVersion": 1,
                "sessionId": GROK_SESSION,
                "origin": "host-native",
                "createdAtMs": 1_797_809_654_087_i64,
                "updatedAtMs": 1_797_809_657_490_i64,
                "title": "Count lines in hello file",
                "isArchived": false,
                "workspacePaths": ["/tmp/longhouse-test/grok-project"],
            }))
            .unwrap(),
        )
        .unwrap();
        let path = session_dir.join("session.sqlite");
        let envelopes = temp_env::with_vars(
            [
                (
                    "CURSOR_HOME",
                    Some(dir.path().join("cursor").into_os_string()),
                ),
                (
                    "XDG_CONFIG_HOME",
                    Some(dir.path().join("config").into_os_string()),
                ),
                (
                    "LONGHOUSE_HOME",
                    Some(dir.path().join("longhouse").into_os_string()),
                ),
            ],
            || {
                let mut conn = open_db(Some(&dir.path().join("state.db"))).unwrap();
                let turns = [
                    grok_turn(0x61, ("do work", 800), ("first answer", 9_000)),
                    grok_turn(
                        0x64,
                        ("Briefly inform the user about the task result", 17_000),
                        ("auto answer", 19_500),
                    ),
                    grok_turn(
                        0x67,
                        ("keep going", 3_600_000),
                        ("second answer", 3_660_000),
                    ),
                ];
                write_grok_store(&path, 0xa1, &first_turns(), &turns[..2]);
                let mut envelopes = ship_cursor(&mut conn, &path, batch);
                write_grok_store(&path, 0xa2, &later_turns(), &turns);
                envelopes.extend(ship_cursor(&mut conn, &path, batch));
                envelopes
            },
        );
        assert!(
            envelopes.iter().any(|envelope| envelope.render.is_some()),
            "batch {batch} rendered nothing"
        );
        let layout = cursor_store::StoreLayout::GrokAgentHost;
        for envelope in &envelopes {
            assert_eq!(envelope.provider, "grok");
            assert_eq!(
                envelope.opaque_source_id,
                format!("grok-store-v1:{GROK_SESSION}")
            );
            assert_eq!(
                envelope.session_id,
                layout.longhouse_session_id(GROK_SESSION)
            );
            assert_eq!(
                envelope.session.provider_session_id.as_deref(),
                Some(GROK_SESSION)
            );
            assert_eq!(
                envelope.session.cwd.as_deref(),
                Some("/tmp/longhouse-test/grok-project")
            );
        }
        let epoch = envelopes.last().unwrap().source_epoch.clone();
        assert_eq!(
            texts(&served_rows(&envelopes, &epoch)),
            vec![
                "user: do work",
                "assistant: first answer",
                "user: Briefly inform the user about the task result",
                "assistant: auto answer",
                "user: keep going",
                "assistant: second answer",
            ],
            "batch {batch}"
        );
        // Each row is dated by its own step, not by the start of the session,
        // and the session by its last reply, which Grok's sidecar misses.
        assert_eq!(
            served_records(&envelopes, &epoch)
                .iter()
                .filter(|record| record
                    .content_text
                    .as_deref()
                    .is_some_and(|text| !text.is_empty()))
                .map(|record| record.order_time_us / 1_000 - GROK_CREATED_AT_MS)
                .collect::<Vec<_>>(),
            vec![800, 9_000, 17_000, 19_500, 3_600_000, 3_660_000],
            "batch {batch}"
        );
        // The host keeps the latest an envelope reported.
        let last_activity = envelopes
            .iter()
            .map(|envelope| {
                DateTime::parse_from_rfc3339(&envelope.session.last_activity_at)
                    .unwrap()
                    .timestamp_millis()
            })
            .max();
        assert_eq!(
            last_activity,
            Some(GROK_CREATED_AT_MS + 3_660_000),
            "batch {batch}"
        );
        let mut problems = cursor_rebuild_mismatches(&envelopes);
        problems.extend(worker_mismatches(&envelopes, &HashMap::new()));
        assert!(
            problems.is_empty(),
            "batch {batch}: {}",
            problems.join("\n")
        );
    }
}
