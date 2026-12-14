import Foundation

/// Active goal the provider is working toward (`/goal` mode on Codex, OMP or Antigravity).
struct SessionGoal: Codable, Hashable, Sendable {
    let objective: String
    let status: String
    let at: String
    let tokensUsed: Int?
    let tokenBudget: Int?
    let timeUsedSeconds: Int?

    init(
        objective: String,
        status: String,
        at: String,
        tokensUsed: Int? = nil,
        tokenBudget: Int? = nil,
        timeUsedSeconds: Int? = nil
    ) {
        self.objective = objective
        self.status = status
        self.at = at
        self.tokensUsed = tokensUsed
        self.tokenBudget = tokenBudget
        self.timeUsedSeconds = timeUsedSeconds
    }

    var trimmedObjective: String? {
        let trimmed = objective.trimmingCharacters(in: .whitespacesAndNewlines)
        return trimmed.isEmpty ? nil : trimmed
    }

    func elapsedSeconds(asOf now: Date = Date()) -> Int? {
        if let timeUsedSeconds, timeUsedSeconds > 0 {
            return timeUsedSeconds
        }
        if let started = LonghouseDateParser.parse(at) {
            let delta = Int(now.timeIntervalSince(started))
            return delta >= 0 ? delta : nil
        }
        return nil
    }

    static func formatDuration(_ seconds: Int) -> String {
        let whole = max(0, seconds)
        if whole < 60 { return "\(whole)s" }
        let minutes = whole / 60
        if minutes < 60 { return "\(minutes)m" }
        let hours = minutes / 60
        let rem = minutes % 60
        return rem > 0 ? "\(hours)h \(rem)m" : "\(hours)h"
    }

    private static func compactTokens(_ count: Int) -> String {
        if count >= 1_000_000 {
            let scaled = Double(count) / 1_000_000.0
            let formatted = String(format: "%.1f", scaled)
            return formatted.hasSuffix(".0") ? "\(Int(scaled))M" : "\(formatted)M"
        }
        if count >= 1_000 {
            return "\(Int((Double(count) / 1_000.0).rounded()))k"
        }
        return "\(count)"
    }

    func progressLabel(asOf now: Date = Date(), turns: Int? = nil) -> String {
        var parts: [String] = []
        let statusText = status.replacingOccurrences(of: "_", with: " ")
        if statusText != "active" {
            parts.append(statusText)
        }
        if let elapsed = elapsedSeconds(asOf: now), elapsed > 0 {
            parts.append(Self.formatDuration(elapsed))
        }
        if let turns, turns > 0 {
            parts.append("\(turns) \(turns == 1 ? "turn" : "turns")")
        }
        if let tokensUsed, tokensUsed > 0 {
            let budget = tokenBudget.flatMap { $0 > 0 ? " of \(Self.compactTokens($0))" : nil } ?? ""
            parts.append("\(Self.compactTokens(tokensUsed)) tokens\(budget)")
        }
        return parts.isEmpty ? statusText : parts.joined(separator: " · ")
    }

    func headerChipLabel(asOf now: Date = Date()) -> String {
        if let elapsed = elapsedSeconds(asOf: now), elapsed > 0 {
            return "Goal \(Self.formatDuration(elapsed))"
        }
        return "Goal"
    }
}

/// Immediate provider reply when `POST /api/sessions/{id}/input` delivered a slash command.
struct InputCommandReply: Codable, Hashable, Sendable {
    let name: String
    let ran: Bool
    let turnStarted: Bool?
}

/// Shared slash-command classification, composer hints, and per-provider end-goal actions
/// matching `engine/crates/longhouse-core/src/slash_input.rs` and `schemas/managed_providers.yml`.
enum SlashCommandSupport {
    struct ComposerHint: Equatable, Sendable {
        let token: String
        let refused: Bool
        let message: String
    }

    struct GoalEndAction: Equatable, Sendable {
        let text: String
        let buttonLabel: String
        let pendingLabel: String
    }

    private struct Policy {
        let helmRefuse: Bool
        let consoleRefuse: Bool
        let refuseReason: String?
        let pickers: Set<String>
        let readsLeadingSlashModes: Set<String>
        let confirmation: String // "provider_reply", "transcript", "none"
    }

    private static let policies: [String: Policy] = [
        "antigravity": Policy(
            helmRefuse: false,
            consoleRefuse: false,
            refuseReason: nil,
            pickers: ["agents", "artifact", "config", "diff", "feedback", "keybindings", "mcp", "model", "permissions", "plugin", "resume", "settings", "statusline", "tasks", "voice"],
            readsLeadingSlashModes: ["console", "helm"],
            confirmation: "transcript"
        ),
        "claude": Policy(
            helmRefuse: false,
            consoleRefuse: false,
            refuseReason: nil,
            pickers: ["agents", "allowed-tools", "bashes", "checkpoint", "config", "continue", "diff", "doctor", "export", "help", "hooks", "ide", "keybindings", "login", "mcp", "memory", "model", "output-style", "permissions", "plugin", "plugins", "privacy-settings", "resume", "rewind", "sandbox", "settings", "skills", "status", "tasks", "terminal-setup", "theme", "tui", "upgrade", "usage", "workflows"],
            readsLeadingSlashModes: [],
            confirmation: "provider_reply"
        ),
        "codex": Policy(
            helmRefuse: false,
            consoleRefuse: false,
            refuseReason: nil,
            pickers: ["agents", "approvals", "approve", "config", "daybreak", "experimental", "fast", "hooks", "keymap", "model", "permissions", "personality", "pets", "presets", "resume", "review", "setup-default-sandbox", "skills", "statusline", "subagents", "theme", "title", "tui"],
            readsLeadingSlashModes: [],
            confirmation: "provider_reply"
        ),
        "cursor": Policy(
            helmRefuse: false,
            consoleRefuse: true,
            refuseReason: "Cursor's headless mode has no slash commands",
            pickers: ["config", "copy", "feedback", "help", "mcp", "model", "plugin", "resume", "rewind", "sandbox"],
            readsLeadingSlashModes: ["helm"],
            confirmation: "none"
        ),
        "omp": Policy(
            helmRefuse: true,
            consoleRefuse: false,
            refuseReason: "OMP gives extensions no way to run a command as typed in a terminal session",
            pickers: ["agents", "context", "copy", "debug", "extensions", "git", "guided-goal", "hotkeys", "hub", "local", "model", "open", "plan-review", "record", "resume", "settings", "stats", "trace", "tree"],
            readsLeadingSlashModes: ["console"],
            confirmation: "provider_reply"
        ),
        "opencode": Policy(
            helmRefuse: false,
            consoleRefuse: false,
            refuseReason: nil,
            pickers: ["agents", "connect", "continue", "editor", "export", "help", "mcps", "models", "move", "org", "orgs", "rename", "resume", "sessions", "skills", "status", "switch-org", "themes", "timeline", "variants"],
            readsLeadingSlashModes: [],
            confirmation: "provider_reply"
        ),
        "pi": Policy(
            helmRefuse: false,
            consoleRefuse: false,
            refuseReason: nil,
            pickers: ["fork", "login", "model", "resume", "scoped-models", "settings", "thinking", "tree", "trust"],
            readsLeadingSlashModes: ["console"],
            confirmation: "provider_reply"
        ),
    ]

    static func providerDisplayName(_ provider: String?) -> String {
        switch (provider ?? "").trimmingCharacters(in: .whitespacesAndNewlines).lowercased() {
        case "antigravity": return "Antigravity"
        case "claude": return "Claude"
        case "codex": return "Codex"
        case "cursor": return "Cursor"
        case "omp": return "OMP"
        case "opencode": return "OpenCode"
        case "pi": return "Pi"
        default:
            let trimmed = provider?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
            return trimmed.isEmpty ? "the agent" : trimmed
        }
    }

    private static func isCommandNameChar(_ scalar: UnicodeScalar) -> Bool {
        let v = scalar.value
        return (v >= 48 && v <= 57) // 0-9
            || (v >= 65 && v <= 90) // A-Z
            || (v >= 97 && v <= 122) // a-z
            || scalar == "_" || scalar == "-" || scalar == ":" || scalar == "."
    }

    static func parseCommand(_ text: String) -> (name: String, args: String)? {
        let trimmed = text.drop(while: { $0.isWhitespace })
        guard trimmed.first == "/" else { return nil }
        let after = trimmed.dropFirst()
        if after.first == "/" { return nil }
        let end = after.firstIndex(where: { $0.isWhitespace }) ?? after.endIndex
        let name = String(after[..<end])
        guard !name.isEmpty, name.unicodeScalars.allSatisfy(isCommandNameChar) else { return nil }
        let args = String(after[end...]).trimmingCharacters(in: .whitespacesAndNewlines)
        return (name, args)
    }

    static func evaluateComposerHint(
        provider: String?,
        mode: String?,
        text: String,
        hasAttachments: Bool
    ) -> ComposerHint? {
        let trimmed = text.drop(while: { $0.isWhitespace })
        guard trimmed.first == "/" else { return nil }
        let key = (provider ?? "").trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        let policy = policies[key]
        let label = providerDisplayName(provider)
        let normalizedMode = (mode ?? "").trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        let readsLeadingSlash = policy?.readsLeadingSlashModes.contains(normalizedMode) ?? false

        if trimmed.hasPrefix("//") {
            let inner = String(trimmed.dropFirst())
            if let parsed = parseCommand(inner), readsLeadingSlash {
                return ComposerHint(
                    token: "//\(parsed.name)",
                    refused: true,
                    message: "\(label) reads /\(parsed.name) as a command, so //\(parsed.name) cannot reach the model as text here. Reword it without a leading slash."
                )
            }
            return ComposerHint(
                token: "//",
                refused: false,
                message: "Sends as plain text (one leading slash is dropped)."
            )
        }

        guard let parsed = parseCommand(text) else { return nil }
        let token = "/\(parsed.name)"

        let modeRefuses = (normalizedMode == "helm" && policy?.helmRefuse == true)
            || (normalizedMode == "console" && policy?.consoleRefuse == true)
        if modeRefuses {
            let why = policy?.refuseReason ?? "\(label) cannot run commands sent from the app"
            return ComposerHint(
                token: token,
                refused: true,
                message: "\(token) won't be sent: \(why). Run it in the terminal, or start with // to send it as text."
            )
        }
        if parsed.args.isEmpty, policy?.pickers.contains(parsed.name) == true {
            return ComposerHint(
                token: token,
                refused: true,
                message: "\(token) opens a picker nobody can answer from here. Add a choice (\(token) <choice>) or run it in the terminal."
            )
        }
        if hasAttachments {
            return ComposerHint(
                token: token,
                refused: true,
                message: "\(token) cannot carry attachments. Send the command on its own, then attach images in a message."
            )
        }
        let article = label.first.map { "aeiouAEIOU".contains($0) ? "an" : "a" } ?? "a"
        let escapeTip = readsLeadingSlash ? "" : " Start with // to send it as text."
        return ComposerHint(
            token: token,
            refused: false,
            message: "Sends \(token) as \(article) \(label) command.\(escapeTip)"
        )
    }

    static func goalEndAction(for provider: String?) -> GoalEndAction {
        let key = (provider ?? "").trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        let label = providerDisplayName(provider)
        if key == "codex" || key == "omp" {
            return GoalEndAction(
                text: "/goal clear",
                buttonLabel: "End goal",
                pendingLabel: "Ending \(label) goal…"
            )
        }
        return GoalEndAction(
            text: "Cancel the goal.",
            buttonLabel: "End goal",
            pendingLabel: "Asked \(label) to end the goal · waiting for it to confirm"
        )
    }
}
