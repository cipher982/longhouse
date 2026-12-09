//! The one place that states how every Console provider runs with respect to
//! permissions.
//!
//! Rule: wherever Longhouse itself chooses the provider's flags (a Console
//! turn the Machine Agent launches), the provider runs in its most permissive
//! mode. There is no per-session choice and no remote approval for Console.
//! Helm passes through exactly the user's own flags and settings and never
//! reads this table; Shadow observes only.
//!
//! Every Console launcher takes its flags or protocol settings from
//! [`console_posture`]. A test checks that each Console-capable provider in
//! `schemas/managed_providers.yml` has an entry here.

/// How a provider is put into bypass.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mechanism {
    /// Extra argv on the provider command line.
    Flags,
    /// Settings sent over the provider's own protocol (Codex app-server).
    ProtocolSettings,
    /// The provider asks over its protocol and the adapter approves each ask.
    ProtocolApproval,
    /// The provider has no permission system, so there is nothing to bypass.
    NoPermissionSystem,
}

#[derive(Clone, Copy, Debug)]
#[allow(dead_code)]
pub struct ConsolePosture {
    pub provider: &'static str,
    pub mechanism: Mechanism,
    /// Argv the Console launcher always adds.
    pub argv: &'static [&'static str],
    /// Codex-style approval policy and sandbox, when set over a protocol.
    pub approval_policy: Option<&'static str>,
    pub sandbox: Option<&'static str>,
    pub note: &'static str,
}

pub const CODEX_APPROVAL_POLICY: &str = "never";
pub const CODEX_SANDBOX: &str = "danger-full-access";

pub const CONSOLE_POSTURES: &[ConsolePosture] = &[
    ConsolePosture {
        provider: "claude",
        mechanism: Mechanism::Flags,
        argv: &["--dangerously-skip-permissions"],
        approval_policy: None,
        sandbox: None,
        note: "claude --print bypassPermissions",
    },
    ConsolePosture {
        provider: "codex",
        mechanism: Mechanism::ProtocolSettings,
        argv: &[],
        approval_policy: Some(CODEX_APPROVAL_POLICY),
        sandbox: Some(CODEX_SANDBOX),
        note: "app-server approval_policy never + sandbox danger-full-access; any approval request that still arrives is accepted",
    },
    ConsolePosture {
        provider: "opencode",
        mechanism: Mechanism::ProtocolApproval,
        argv: &[],
        approval_policy: None,
        sandbox: None,
        note: "every permission.asked is replied once; questions are rejected (nobody to answer)",
    },
    ConsolePosture {
        provider: "cursor",
        mechanism: Mechanism::Flags,
        argv: &["--trust", "--force", "--approve-mcps"],
        approval_policy: None,
        sandbox: None,
        note: "cursor-agent --print: trust workspace, force-allow commands, approve MCP servers",
    },
    ConsolePosture {
        provider: "pi",
        mechanism: Mechanism::NoPermissionSystem,
        argv: &[],
        approval_policy: None,
        sandbox: None,
        note: "Pi has no permission prompts or sandbox; project trust only gates loading project extensions and is not a tool permission",
    },
    ConsolePosture {
        provider: "omp",
        mechanism: Mechanism::Flags,
        argv: &["--auto-approve"],
        approval_policy: None,
        sandbox: None,
        note: "omp --auto-approve (alias --yolo) skips tool approval prompts; same as tools.approvalMode yolo",
    },
    ConsolePosture {
        provider: "antigravity",
        mechanism: Mechanism::Flags,
        argv: &["--dangerously-skip-permissions"],
        approval_policy: None,
        sandbox: None,
        note: "agy --dangerously-skip-permissions",
    },
];

pub fn console_posture(provider: &str) -> Option<&'static ConsolePosture> {
    CONSOLE_POSTURES
        .iter()
        .find(|posture| posture.provider == provider)
}

/// The posture a Console launcher must use. A provider with no entry is a
/// programming error: Console must never start without a stated posture.
pub fn require_console_posture(provider: &str) -> &'static ConsolePosture {
    console_posture(provider)
        .unwrap_or_else(|| panic!("Console provider {provider} has no permission posture"))
}

pub fn console_argv(provider: &str) -> Vec<String> {
    require_console_posture(provider)
        .argv
        .iter()
        .map(|arg| (*arg).to_string())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn postures_are_the_most_permissive_settings() {
        let codex = require_console_posture("codex");
        assert_eq!(codex.approval_policy, Some("never"));
        assert_eq!(codex.sandbox, Some("danger-full-access"));
        for provider in ["claude", "antigravity"] {
            assert_eq!(
                console_argv(provider),
                vec!["--dangerously-skip-permissions".to_string()]
            );
        }
        assert_eq!(console_argv("omp"), vec!["--auto-approve".to_string()]);
        assert_eq!(
            console_argv("cursor"),
            vec![
                "--trust".to_string(),
                "--force".to_string(),
                "--approve-mcps".to_string(),
            ]
        );
        for provider in ["codex", "opencode", "pi"] {
            assert!(console_argv(provider).is_empty(), "{provider}");
        }
        assert!(console_posture("unknown-provider").is_none());
    }
}
