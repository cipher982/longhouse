//! What every agent Longhouse launches is told about running here: the
//! `session_start` text of `schemas/coordination_contract.yml`.
//!
//! Claude and Cursor read it from their session-start hooks, and a Helm session
//! that holds the coordination tools reads it at the head of their instructions.
//! The Console adapters without a hook add it here. It never replaces the user's
//! own instructions: Pi and OMP drop `APPEND_SYSTEM.md` when
//! `--append-system-prompt` is passed, so they get a one-handler extension.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use serde_json::Value;

pub fn text() -> &'static str {
    static NOTE: OnceLock<String> = OnceLock::new();
    NOTE.get_or_init(|| {
        let contract: Value =
            serde_json::from_str(include_str!("coordination_contract.generated.json"))
                .expect("the generated coordination contract is valid JSON");
        contract["session_start"]
            .as_str()
            .expect("the coordination contract carries session_start")
            .to_string()
    })
}

/// Pi keeps a named section across turns and patches it only when it changes.
const PI_EXTENSION: &str = r#"export default (pi) => {
  pi.on("before_agent_start", (event) => {
    event.systemPromptOptions.sections.longhouse = "__LONGHOUSE_NOTE__";
  });
};
"#;

/// A subagent answers its parent, not the user.
const OMP_EXTENSION: &str = r#"export default (pi) => {
  pi.on("before_agent_start", (event, ctx) => {
    if (ctx?.agent?.kind === "sub") return;
    return { systemPrompt: [...event.systemPrompt, "__LONGHOUSE_NOTE__"] };
  });
};
"#;

/// Write the Pi extension into a run directory, for `-e <path>`.
pub fn write_pi_extension(run_dir: &Path) -> std::io::Result<PathBuf> {
    write_extension(run_dir, PI_EXTENSION)
}

/// Write the OMP extension into a run directory, for `-e <path>`.
pub fn write_omp_extension(run_dir: &Path) -> std::io::Result<PathBuf> {
    write_extension(run_dir, OMP_EXTENSION)
}

fn write_extension(run_dir: &Path, source: &str) -> std::io::Result<PathBuf> {
    let path = run_dir.join("longhouse-session-note.ts");
    let note = Value::from(text()).to_string();
    crate::cursor_hooks::atomic_write(
        &path,
        source.replace("\"__LONGHOUSE_NOTE__\"", &note).as_bytes(),
    )?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_note_says_how_to_show_a_file_and_names_no_coordination_tool() {
        assert!(text().contains("`[label](/absolute/path/shot.png)`"));
        for tool in ["`peers`", "`inbox`", "`tail`", "`send`", "`reply`"] {
            assert!(!text().contains(tool), "Console has no {tool}");
        }
    }

    #[test]
    fn the_console_extensions_carry_the_note() {
        let dir = tempfile::tempdir().unwrap();
        let note = Value::from(text()).to_string();
        for write in [write_pi_extension, write_omp_extension] {
            let source = std::fs::read_to_string(write(dir.path()).unwrap()).unwrap();
            assert!(source.contains(&note));
            assert!(!source.contains("__LONGHOUSE_NOTE__"));
        }
    }
}
