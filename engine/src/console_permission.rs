//! Thin re-export of [`longhouse_core::console_permission`].
//!
//! Kept at `engine/src/console_permission.rs` so `ARCHITECTURE.md` and every
//! Console launcher keep a single stable module path. Cross-crate contract
//! tests that inspect `engine/src/` files live here.

pub use longhouse_core::console_permission::*;

#[cfg(test)]
mod tests {
    use super::*;

    /// Console-capable providers come from the managed-provider schema, so a
    /// new Console provider cannot ship without a posture.
    fn console_providers() -> Vec<String> {
        let contracts: serde_json::Value =
            serde_json::from_str(include_str!("managed_provider_contracts.generated.json"))
                .unwrap();
        contracts["providers"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|entry| {
                entry["console_adapter"]
                    .as_str()
                    .is_some_and(|adapter| !adapter.trim().is_empty())
            })
            .map(|entry| entry["provider"].as_str().unwrap().to_string())
            .collect()
    }

    #[test]
    fn every_console_provider_has_a_bypass_posture() {
        let providers = console_providers();
        assert!(providers.len() >= 7, "schema lists {providers:?}");
        for provider in &providers {
            let posture = console_posture(provider)
                .unwrap_or_else(|| panic!("{provider} is Console-capable but has no posture"));
            let stated = match posture.mechanism {
                Mechanism::Flags => !posture.argv.is_empty(),
                Mechanism::ProtocolSettings => {
                    posture.approval_policy.is_some() && posture.sandbox.is_some()
                }
                Mechanism::ProtocolApproval | Mechanism::NoPermissionSystem => {
                    !posture.note.is_empty()
                }
            };
            assert!(stated, "{provider} posture states no bypass");
        }
        for posture in CONSOLE_POSTURES {
            assert!(
                providers.iter().any(|p| p == posture.provider),
                "posture for {} which is not Console-capable",
                posture.provider
            );
        }
    }

    /// Helm passes through the user's own flags and adds no permission flag.
    /// The Helm launchers build argv inline, so this scans their non-test
    /// source for the bypass flags that belong to Console. (Cursor Helm's
    /// explicit `auto_approve` choice is covered by a behavior test beside its
    /// argv builder; Codex Helm's own `--dangerously-bypass-approvals-and-sandbox`
    /// is only ever the user's typed flag, forwarded.)
    #[test]
    fn helm_launchers_never_add_a_console_bypass_flag() {
        let mut forbidden: Vec<&str> = CONSOLE_POSTURES
            .iter()
            .flat_map(|posture| posture.argv.iter().copied())
            .filter(|arg| !matches!(*arg, "--trust" | "--force"))
            .collect();
        forbidden.extend(["--yolo", "--approval-mode"]);
        let helm_sources: [(&str, &str); 8] = [
            ("longhouse.rs", include_str!("longhouse.rs")),
            ("pi_helm_launcher.rs", include_str!("pi_helm_launcher.rs")),
            ("omp_helm_launcher.rs", include_str!("omp_helm_launcher.rs")),
            ("opencode_bridge.rs", include_str!("opencode_bridge.rs")),
            ("claude_helm_live.rs", include_str!("claude_helm_live.rs")),
            (
                "antigravity_helm_live.rs",
                include_str!("antigravity_helm_live.rs"),
            ),
            (
                "cursor_helm_launcher.rs",
                include_str!("cursor_helm_launcher.rs"),
            ),
            ("codex_bridge.rs", include_str!("codex_bridge.rs")),
        ];
        for (name, source) in helm_sources {
            let production = source.split("#[cfg(test)]").next().unwrap();
            for flag in &forbidden {
                let literal = format!("\"{flag}\"");
                let found = production
                    .lines()
                    .filter(|line| !line.trim_start().starts_with("//"))
                    .any(|line| line.contains(&literal));
                // Cursor Helm keeps one explicit-request branch, tested apart.
                let allowed = name == "cursor_helm_launcher.rs" && *flag == "--approve-mcps";
                // The Codex bridge's own CLI takes --auto-approve from its
                // caller (a QA canary), never from a Helm launch.
                let bridge = name == "codex_bridge.rs" && *flag == "--auto-approve";
                assert!(
                    !found || allowed || bridge,
                    "{name} adds {flag}: Helm must pass through only the user's own flags"
                );
            }
        }
    }
}
