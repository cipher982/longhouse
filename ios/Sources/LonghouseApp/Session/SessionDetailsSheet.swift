import SwiftUI

/// Everything about a session that is worth having and not worth a permanent
/// place on the screen: what it runs on, what it has used and where it works.
/// Opened from the status in the composer's toolbar and from the actions menu.
struct SessionDetailsSheet: View {
    let detail: SessionDetail
    let connection: SessionRealtimeConnection
    @Environment(\.dismiss) private var dismiss

    var body: some View {
        NavigationStack {
            List {
                section("Usage") {
                    row("Context", detail.usageLatest?.formattedContextPercentOfWindow)
                    row("Cost", detail.usageLatest?.formattedCost)
                    row("Working time", detail.usageLatest?.formattedCumulativeDuration)
                    row("Last turn", detail.lastTurn.flatMap { turn in
                        guard turn.durationMs >= 1_000 else { return nil }
                        return RuntimeElapsed.label(seconds: Double(turn.durationMs) / 1000, precise: true)
                    })
                    ForEach(detail.usageLatest?.rateLimits ?? [], id: \.kind) { limit in
                        row("\(limit.kind) limit", limit.percentUsed.map { "\(Int($0.rounded()))% used" })
                    }
                }
                section("Agent") {
                    row("Agent", ProviderBrands.displayName(detail.provider))
                    row("Model", detail.usageLatest?.model ?? detail.selectedModel)
                    row("Effort", detail.usageLatest?.effort ?? detail.selectedEffort)
                    row("Permissions", detail.permissionModeNotice)
                }
                section("Place") {
                    row("Machine", detail.identityHost ?? detail.targetMachineName)
                    row("Folder", detail.worktree?.path ?? detail.cwd)
                    row("Worktree", detail.worktree?.name)
                    row("Branch", detail.worktree?.branch ?? detail.gitBranch)
                }
                section("Connection") {
                    row("State", detail.runtimeHeadline)
                    row("Control", detail.runtimeCapabilityLabel)
                    row("Updates", connectionLabel)
                }
                if let crons = detail.sessionCrons, !crons.isEmpty {
                    section(crons.count == 1 ? "1 cron" : "\(crons.count) crons") {
                        ForEach(crons) { cron in
                            VStack(alignment: .leading, spacing: 2) {
                                Text(cron.schedule).font(.footnote.monospaced())
                                if let prompt = cron.prompt, !prompt.isEmpty {
                                    Text(prompt)
                                        .font(.footnote)
                                        .foregroundStyle(Ember.textSecondary)
                                        .lineLimit(3)
                                }
                            }
                        }
                    }
                }
            }
            .listSectionSpacing(.compact)
            .environment(\.defaultMinListRowHeight, 36)
            .emberListGround()
            .navigationTitle("Session details")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .confirmationAction) {
                    Button("Done") { dismiss() }
                }
            }
        }
        .presentationDetents([.medium, .large])
        .presentationDragIndicator(.visible)
        .presentationBackground(Ember.page)
        .accessibilityIdentifier("session-details-sheet")
    }

    private var connectionLabel: String {
        switch connection {
        case .connected: return "Live"
        case .connecting: return "Connecting"
        case .disconnected: return "Disconnected"
        }
    }

    private func section(_ title: String, @ViewBuilder content: () -> some View) -> some View {
        Section(title, content: content)
            .listRowBackground(Ember.card)
    }

    @ViewBuilder
    private func row(_ label: String, _ value: String?) -> some View {
        if let value = value?.trimmingCharacters(in: .whitespacesAndNewlines), !value.isEmpty {
            LabeledContent {
                Text(value)
                    .foregroundStyle(Ember.text)
                    .multilineTextAlignment(.trailing)
                    .textSelection(.enabled)
            } label: {
                Text(label).foregroundStyle(Ember.textSecondary)
            }
            .font(.subheadline)
            .listRowInsets(EdgeInsets(top: 7, leading: 16, bottom: 7, trailing: 16))
        }
    }
}
