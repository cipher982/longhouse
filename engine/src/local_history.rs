//! Read-only desktop preview. One inventory followed by newest-first conversations.
//! No machine setup, provider processes, upload queue or on-disk search index.
use std::collections::{BTreeMap, HashSet};
use std::io::{self, Read, Write};
use std::path::Path;

use anyhow::{ensure, Result};
use serde::Serialize;

use crate::discovery::{self, DiscoveredFile};
use crate::pipeline::parser::{parse_source, Role};
use crate::pipeline::source::{MemorySource, NoWitness, SourceIdentity};

// Bound both peak parser input (including compressed rollouts) and the total
// retained by the app. Report omissions rather than returning truncated answers.
const INPUT_LIMIT: u64 = 32 * 1024 * 1024;
const SESSION_LIMIT: usize = 2 * 1024 * 1024;
const PREVIEW_LIMIT: usize = 64 * 1024 * 1024;

#[derive(Serialize)]
struct Turn {
    role: Role,
    text: String,
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
enum Row {
    Inventory {
        counts: BTreeMap<&'static str, usize>,
        errors: u64,
    },
    Session {
        provider: &'static str,
        project: String,
        /// The project as `device projects` names it, so the app can offer to
        /// sync the one being read.
        #[serde(skip_serializing_if = "Option::is_none")]
        folder: Option<std::path::PathBuf>,
        modified: i64,
        turns: Vec<Turn>,
    },
    Done {
        skipped: usize,
        limited: bool,
    },
}

fn conversation(file: &DiscoveredFile) -> Result<Row> {
    let path = &file.path;
    let mut data = Vec::new();
    let mut input: Box<dyn Read> = if crate::compressed_source::is_compressed_transcript(path) {
        Box::new(crate::compressed_source::open_decompressed(path)?)
    } else {
        Box::new(std::fs::File::open(path)?)
    };
    input
        .by_ref()
        .take(INPUT_LIMIT + 1)
        .read_to_end(&mut data)?;
    ensure!(data.len() as u64 <= INPUT_LIMIT, "oversize input");
    let identity = SourceIdentity::from_path(&crate::compressed_source::uncompressed_path(path));
    let source = MemorySource::at(identity, 0, data);
    // Never read what a transcript refers to. `project_key` below only checks
    // which folder is the repository's root.
    let parsed = parse_source(&source, &NoWitness, 0, None, Some(file.provider))?;
    ensure!(!parsed.metadata.is_sidechain, "child session");
    let folder = parsed
        .metadata
        .cwd
        .as_deref()
        .map(crate::import_scope::project_key);
    let project = folder
        .as_deref()
        .and_then(Path::file_name)
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let turns: Vec<_> = parsed
        .events
        .into_iter()
        .filter_map(|event| {
            if !matches!(event.role, Role::User | Role::Assistant)
                || event.tool_name.is_some()
                || event.item.kind.is_some()
            {
                return None;
            }
            let text = event.content_text?;
            (!text.trim().is_empty()).then_some(Turn {
                role: event.role,
                text,
            })
        })
        .collect();
    ensure!(!turns.is_empty(), "no conversation text");
    Ok(Row::Session {
        provider: file.provider,
        project,
        folder,
        modified: file.modified_at_ms,
        turns,
    })
}

// Cursor can keep both a database and a JSONL projection for one conversation.
fn cursor_id(path: &Path) -> Option<uuid::Uuid> {
    let stem = if crate::cursor_store::is_cursor_store_database_path(path) {
        path.parent()?.file_name()?
    } else {
        path.file_stem()?
    };
    uuid::Uuid::parse_str(stem.to_str()?).ok()
}

fn emit(out: &mut impl Write, bytes: &[u8]) -> Result<()> {
    out.write_all(bytes)?;
    out.write_all(b"\n")?;
    out.flush()?;
    Ok(())
}

pub fn run() -> Result<()> {
    let mut out = io::stdout().lock();
    let mut providers = Vec::new();
    let mut errors = 0;
    for mut provider in discovery::configured_provider_roots() {
        if provider.name == "cursor_acp" {
            continue;
        }
        match provider.root.canonicalize() {
            Ok(root) => {
                provider.root = root;
                providers.push(provider);
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => (),
            Err(_) => errors += 1,
        }
    }
    let scan = discovery::discover_files_in_scope(
        &providers,
        &crate::import_scope::ImportScope::all("preview"),
    );
    errors += scan.inventory.scan_error_count;
    let mut counts = BTreeMap::new();
    let mut searchable = Vec::new();
    let mut cursor_ids = HashSet::new();
    for file in scan.files {
        if discovery::is_subagent_transcript(&file.path) {
            continue;
        }
        if file.provider == "cursor"
            && cursor_id(&file.path).is_some_and(|id| !cursor_ids.insert(id))
        {
            continue;
        }
        let count = counts.entry(file.provider).or_default();
        if file.provider == "opencode" {
            match crate::opencode_db::list_opencode_sessions_page(&file.path, usize::MAX >> 1, 0) {
                Ok(rows) => *count += rows.len(),
                Err(_) => errors += 1,
            }
        } else {
            *count += 1;
            if matches!(file.provider, "codex" | "claude") {
                searchable.push(file);
            }
        }
    }
    emit(
        &mut out,
        &serde_json::to_vec(&Row::Inventory { counts, errors })?,
    )?;
    let mut skipped = 0;
    let mut remaining = PREVIEW_LIMIT;
    let mut limited = false;
    for file in searchable {
        let Ok(session) = conversation(&file) else {
            skipped += 1;
            continue;
        };
        let bytes = serde_json::to_vec(&session)?;
        if bytes.len() > SESSION_LIMIT {
            skipped += 1;
            continue;
        }
        if bytes.len() > remaining {
            limited = true;
            break;
        }
        remaining -= bytes.len();
        emit(&mut out, &bytes)?;
    }
    emit(
        &mut out,
        &serde_json::to_vec(&Row::Done { skipped, limited })?,
    )
}
