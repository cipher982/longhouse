import SwiftUI

/// Active goal bar in the session dock above the checklist and composer
/// (mirrors web's `SessionGoalStrip`). Collapsed it is one gold-tinted row with
/// the objective, elapsed time/turns, and an honest per-provider "End goal"
/// button; tapping the summary expands the full objective.
struct SessionGoalDockView: View {
    let goal: SessionGoal?
    let sessionId: String
    let provider: String?
    var turns: Int? = nil
    var onEndGoal: ((String) async -> Void)? = nil

    @State private var expanded = false
    @State private var endingGoalKey: String? = nil
    @State private var now = Date()
    @Environment(\.dynamicTypeSize) private var typeSize

    private static var expandedBySession: [String: Bool] = [:]

    private var goalKey: String? {
        guard let goal, goal.trimmedObjective != nil else { return nil }
        return "\(sessionId):\(goal.at):\(goal.objective)"
    }

    private var isEnding: Bool {
        endingGoalKey != nil && endingGoalKey == goalKey
    }

    var body: some View {
        if let goal, let objective = goal.trimmedObjective {
            let endAction = SlashCommandSupport.goalEndAction(for: provider)
            VStack(alignment: .leading, spacing: 8) {
                if isEnding {
                    HStack(spacing: 8) {
                        ProgressView()
                            .controlSize(.small)
                            .tint(Ember.gold)
                        Text(endAction.pendingLabel)
                            .font(.caption)
                            .foregroundStyle(Ember.textSecondary)
                            .lineLimit(2)
                        Spacer(minLength: 0)
                    }
                    .accessibilityIdentifier("session-goal-ending")
                } else {
                    HStack(spacing: 8) {
                        Button {
                            expanded.toggle()
                            Self.expandedBySession[sessionId] = expanded
                        } label: {
                            HStack(spacing: 7) {
                                Image(systemName: "circle.inset.filled")
                                    .font(.caption2.weight(.semibold))
                                    .foregroundStyle(Ember.gold)
                                Text("Goal")
                                    .font(.caption.weight(.semibold))
                                    .foregroundStyle(Ember.gold)
                                    .fixedSize()
                                if !expanded {
                                    Text(objective)
                                        .font(.caption)
                                        .foregroundStyle(Ember.text)
                                        .lineLimit(typeSize.isAccessibilitySize ? 2 : 1)
                                        .truncationMode(.tail)
                                }
                                Spacer(minLength: 4)
                                Text(goal.progressLabel(asOf: now, turns: turns))
                                    .font(.caption2)
                                    .monospacedDigit()
                                    .foregroundStyle(Ember.textMuted)
                                    .lineLimit(1)
                                    .fixedSize()
                            }
                            .frame(maxWidth: .infinity, alignment: .leading)
                            .contentShape(Rectangle())
                        }
                        .buttonStyle(.plain)
                        .accessibilityIdentifier("session-goal-toggle")
                        .accessibilityLabel("Goal: \(objective)")
                        .accessibilityHint(expanded ? "Collapses the goal objective" : "Shows the full goal objective")

                        if let onEndGoal {
                            Button {
                                guard let key = goalKey, !isEnding else { return }
                                endingGoalKey = key
                                Task {
                                    await onEndGoal(endAction.text)
                                }
                            } label: {
                                Text(endAction.buttonLabel)
                                    .font(.caption2.weight(.medium))
                                    .foregroundStyle(Ember.textSecondary)
                                    .padding(.horizontal, 8)
                                    .padding(.vertical, 4)
                                    .background(
                                        RoundedRectangle(cornerRadius: 7, style: .continuous)
                                            .fill(Ember.page.opacity(0.45))
                                            .overlay(
                                                RoundedRectangle(cornerRadius: 7, style: .continuous)
                                                    .strokeBorder(Ember.gold.opacity(0.35), lineWidth: 0.75)
                                            )
                                    )
                            }
                            .buttonStyle(.plain)
                            .fixedSize()
                            .accessibilityIdentifier("session-goal-end-btn")
                        }
                    }

                    if expanded {
                        Rectangle()
                            .fill(Ember.gold.opacity(0.22))
                            .frame(height: 0.75)
                        Text(objective)
                            .font(.caption)
                            .foregroundStyle(Ember.textSecondary)
                            .fixedSize(horizontal: false, vertical: true)
                            .accessibilityIdentifier("session-goal-objective")
                    }
                }
            }
            .padding(.horizontal, 10)
            .padding(.vertical, 8)
            .background(
                RoundedRectangle(cornerRadius: 10, style: .continuous)
                    .fill(
                        LinearGradient(
                            colors: [Ember.gold.opacity(0.14), Ember.gold.opacity(0.05)],
                            startPoint: .leading,
                            endPoint: .trailing
                        )
                    )
                    .overlay(
                        RoundedRectangle(cornerRadius: 10, style: .continuous)
                            .strokeBorder(Ember.gold.opacity(0.35), lineWidth: 0.75)
                    )
            )
            .opacity(isEnding ? 0.78 : 1.0)
            .accessibilityElement(children: .contain)
            .accessibilityIdentifier("session-goal-strip")
            .onAppear {
                now = Date()
                expanded = Self.expandedBySession[sessionId] ?? false
            }
            .onChange(of: sessionId) { _, nextId in
                expanded = Self.expandedBySession[nextId] ?? false
                endingGoalKey = nil
            }
            .onChange(of: goalKey) { _, nextKey in
                if nextKey == nil || nextKey != endingGoalKey {
                    endingGoalKey = nil
                }
            }
            .task(id: goalKey) {
                guard !UITestHooks.holdsAmbientMotion else { return }
                while !Task.isCancelled {
                    try? await Task.sleep(nanoseconds: 30_000_000_000)
                    if !Task.isCancelled { now = Date() }
                }
            }
        }
    }
}

#Preview("Goal dock") {
    let activeGoal = SessionGoal(
        objective: "Convert the rest of the codebase to Rust and verify every test passes.",
        status: "active",
        at: ISO8601DateFormatter().string(from: Date().addingTimeInterval(-4320))
    )
    VStack(spacing: 12) {
        SessionGoalDockView(
            goal: activeGoal,
            sessionId: "preview-goal",
            provider: "antigravity",
            turns: 14,
            onEndGoal: { _ in }
        )
    }
    .padding()
    .background(Ember.page)
}
