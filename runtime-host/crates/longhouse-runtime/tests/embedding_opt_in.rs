use serde_json::Value;
use std::process::Command;

#[test]
fn model_files_and_socket_are_not_permission_to_embed() {
    for flag in [None, Some("0"), Some("invalid"), Some("true"), Some("1")] {
        let mut command = Command::new(env!("CARGO_BIN_EXE_longhouse-server"));
        command
            .args(["config", "show", "--json"])
            .env_clear()
            .env("LONGHOUSE_EMBED_MODEL_DIR", "/model")
            .env("LONGHOUSE_EMBEDDER_URL", "unix:///run/embedd.sock");
        if let Some(value) = flag {
            command.env("LONGHOUSE_EMBEDDINGS_ENABLED", value);
        }
        let output = command.output().unwrap();
        assert!(output.status.success(), "{:?}", output.stderr);
        let config: Value = serde_json::from_slice(&output.stdout).unwrap();
        let enabled = flag == Some("1");
        assert_eq!(
            config["host"]["embedder"]["remote_url"].is_string(),
            enabled
        );
        assert_eq!(config["host"]["embedder"]["model_dir"].is_string(), enabled);
        assert_eq!(
            config["tenant"]["projectors"]["embeddings_projector_disabled"],
            !enabled
        );
    }
}
