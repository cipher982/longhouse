import SwiftUI

/// The agent's plan for the turn, inside the bottom control dock (the web's
/// `SessionChecklistStrip`). Collapsed it is one line and a segmented track,
/// one segment per step, so progress reads without opening it; tapping opens a
/// stepper scrolled to the step being worked on. In-progress steps animate
/// only while the session is working. A finished plan folds to one line
/// ("All 4 done") until the next turn retires it.
struct SessionChecklistDockView: View {
    let checklist: SessionChecklist?
    let sessionId: String
    var isWorking: Bool = false

    @State private var expanded = false
    @State private var stepsHeight: CGFloat = 0
    @Environment(\.dynamicTypeSize) private var typeSize

    private static var expandedBySession: [String: Bool] = [:]

    var body: some View {
        if let checklist, checklist.isVisibleInDock {
            VStack(alignment: .leading, spacing: 8) {
                Button {
                    expanded.toggle()
                    Self.expandedBySession[sessionId] = expanded
                } label: {
                    VStack(alignment: .leading, spacing: 8) {
                        header(checklist)
                        if !expanded && !checklist.isComplete {
                            SessionPlanTrack(items: checklist.items, isWorking: isWorking)
                        }
                    }
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .accessibilityIdentifier("session-checklist-toggle")
                .accessibilityLabel(accessibilitySummary(checklist))
                .accessibilityHint(expanded ? "Collapses the plan" : "Shows every step of the plan")

                if expanded {
                    Rectangle()
                        .fill(Ember.hairline)
                        .frame(height: 0.75)
                    steps(checklist)
                }
            }
            .padding(.horizontal, 12)
            .padding(.top, 8)
            .padding(.bottom, 9)
            .background(
                RoundedRectangle(cornerRadius: 10, style: .continuous)
                    .fill(Ember.raised.opacity(0.6))
                    .overlay(
                        LinearGradient(
                            colors: [(checklist.isComplete ? Ember.sage : Ember.gold).opacity(0.06), .clear],
                            startPoint: .top,
                            endPoint: .center
                        )
                        .clipShape(RoundedRectangle(cornerRadius: 10, style: .continuous))
                    )
                    .overlay(
                        RoundedRectangle(cornerRadius: 10, style: .continuous)
                            .strokeBorder(Ember.hairline, lineWidth: 0.75)
                    )
            )
            .accessibilityElement(children: .contain)
            .accessibilityIdentifier("session-checklist-strip")
            // A finished plan opens folded, even if the reader left it open
            // while it ran.
            .onAppear {
                expanded = !checklist.isComplete && (Self.expandedBySession[sessionId] ?? false)
            }
            .onChange(of: sessionId) { _, nextId in
                expanded = !checklist.isComplete && (Self.expandedBySession[nextId] ?? false)
            }
            // A plan that just finished folds to its one line; it stays open
            // only if the reader opens it again.
            .onChange(of: checklist.isComplete) { _, complete in
                guard complete else { return }
                expanded = false
                Self.expandedBySession[sessionId] = false
            }
        }
    }

    private func header(_ checklist: SessionChecklist) -> some View {
        HStack(spacing: 8) {
            Text("PLAN")
                .font(.caption2.monospaced().weight(.semibold))
                .tracking(0.9)
                .foregroundStyle(Ember.textMuted)
            Text(checklist.progressLabel)
                .font(.caption.weight(.semibold))
                .monospacedDigit()
                .foregroundStyle(checklist.isComplete ? Ember.sage : Ember.text)
                .fixedSize()
            if !expanded, let current = checklist.currentLabel {
                Circle()
                    .fill(Ember.gold)
                    .frame(width: 6, height: 6)
                Text(current)
                    .font(.caption)
                    .foregroundStyle(Ember.textSecondary)
                    .lineLimit(typeSize.isAccessibilitySize ? 2 : 1)
                    .truncationMode(.tail)
            }
            if !expanded, checklist.additionalRunningCount > 0 {
                Text("+\(checklist.additionalRunningCount)")
                    .font(.caption2.weight(.semibold))
                    .monospacedDigit()
                    .foregroundStyle(Ember.gold)
                    .padding(.horizontal, 6)
                    .padding(.vertical, 1)
                    .overlay(Capsule().strokeBorder(Ember.gold.opacity(0.35), lineWidth: 0.75))
                    .fixedSize()
            }
            Spacer(minLength: 0)
            Image(systemName: "chevron.down")
                .font(.caption2.weight(.semibold))
                .foregroundStyle(Ember.textMuted)
                .rotationEffect(.degrees(expanded ? 180 : 0))
        }
    }

    private func steps(_ checklist: SessionChecklist) -> some View {
        let focus = checklist.items.firstIndex { $0.normalizedStatus == .inProgress }
            ?? checklist.items.firstIndex { $0.normalizedStatus == .pending }
        return ScrollViewReader { proxy in
            ScrollView {
                VStack(alignment: .leading, spacing: 0) {
                    if let explanation = checklist.explanation, !explanation.isEmpty {
                        Text(explanation)
                            .font(.caption2)
                            .foregroundStyle(Ember.textMuted)
                            .padding(.bottom, 8)
                    }
                    ForEach(Array(checklist.items.enumerated()), id: \.offset) { index, item in
                        if let group = item.group, !group.isEmpty,
                           index == 0 || checklist.items[index - 1].group != group {
                            Text(group.uppercased())
                                .font(.caption2.monospaced().weight(.semibold))
                                .tracking(0.8)
                                .foregroundStyle(Ember.textMuted)
                                .padding(.leading, 28)
                                .padding(.bottom, 4)
                        }
                        SessionPlanStepRow(
                            item: item,
                            index: index,
                            isLast: index == checklist.items.count - 1,
                            isWorking: isWorking
                        )
                        .id(index)
                    }
                    if checklist.truncated {
                        Text("More steps not shown")
                            .font(.caption2)
                            .foregroundStyle(Ember.textMuted)
                            .padding(.top, 4)
                    }
                }
                .frame(maxWidth: .infinity, alignment: .leading)
                // Room for the running step's halo inside the scroll clip.
                .padding(.horizontal, 4)
                .padding(.vertical, 3)
                .background {
                    GeometryReader { geometry in
                        Color.clear
                            .onAppear { stepsHeight = geometry.size.height }
                            .onChange(of: geometry.size.height) { _, height in stepsHeight = height }
                    }
                }
            }
            // As tall as the steps, up to a cap past which the list scrolls.
            .frame(height: stepsHeight > 0 ? min(stepsHeight, 220) : nil)
            .padding(.horizontal, -4)
            .scrollBounceBehavior(.basedOnSize)
            .onAppear {
                if let focus { proxy.scrollTo(focus, anchor: .center) }
            }
        }
        .accessibilityIdentifier("session-checklist-list")
    }

    private func accessibilitySummary(_ checklist: SessionChecklist) -> String {
        var parts = ["Plan", checklist.progressLabel]
        if let current = checklist.currentLabel { parts.append("now \(current)") }
        if checklist.additionalRunningCount > 0 { parts.append("\(checklist.additionalRunningCount) more running") }
        return parts.joined(separator: ", ")
    }
}

/// One capsule per step: sage when done, gold while in progress (a light
/// sweeps across it while the session works), faint when not started.
private struct SessionPlanTrack: View {
    let items: [SessionChecklistItem]
    let isWorking: Bool

    var body: some View {
        HStack(spacing: 3) {
            ForEach(Array(items.enumerated()), id: \.offset) { _, item in
                SessionPlanSegment(status: item.normalizedStatus, isWorking: isWorking)
            }
        }
        .frame(height: 4)
        .accessibilityHidden(true)
    }
}

private struct SessionPlanSegment: View {
    let status: SessionChecklistItem.NormalizedStatus
    let isWorking: Bool

    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @State private var sweep = false

    var body: some View {
        Capsule()
            .fill(fill)
            .overlay {
                if status == .inProgress && isWorking && !reduceMotion {
                    GeometryReader { geometry in
                        LinearGradient(colors: [Ember.gold.opacity(0), Ember.gold, Ember.gold.opacity(0)], startPoint: .leading, endPoint: .trailing)
                            .frame(width: geometry.size.width)
                            .offset(x: sweep ? geometry.size.width : -geometry.size.width)
                            .onAppear {
                                withAnimation(.easeInOut(duration: 1.8).repeatForever(autoreverses: false)) { sweep = true }
                            }
                    }
                    .clipShape(Capsule())
                }
            }
            .frame(minWidth: 3, maxWidth: .infinity)
    }

    private var fill: Color {
        switch status {
        case .completed: return Ember.sage
        case .inProgress: return Ember.gold.opacity(isWorking && !reduceMotion ? 0.38 : 0.6)
        case .failed: return Ember.ember
        case .skipped: return Ember.textMuted.opacity(0.25)
        case .pending, .unknown: return Ember.textMuted.opacity(0.18)
        }
    }
}

private struct SessionPlanStepRow: View {
    let item: SessionChecklistItem
    let index: Int
    let isLast: Bool
    let isWorking: Bool

    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @State private var pulse = false

    var body: some View {
        let status = item.normalizedStatus
        HStack(alignment: .top, spacing: 10) {
            node(status)
            Text(item.displayTitle)
                .font(status == .inProgress ? .caption.weight(.medium) : .caption)
                .foregroundStyle(status.textColor)
                .fixedSize(horizontal: false, vertical: true)
                .padding(.top, 2)
        }
        .padding(.bottom, isLast ? 2 : 10)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(alignment: .topLeading) {
            if !isLast {
                Rectangle()
                    .fill(status == .completed ? Ember.sage.opacity(0.45) : Ember.textMuted.opacity(0.3))
                    .frame(width: 1)
                    .padding(.top, 19)
                    .offset(x: 8.5)
            }
        }
        .accessibilityElement(children: .ignore)
        .accessibilityLabel("\(item.displayTitle), \(status.spokenStatus)")
    }

    @ViewBuilder
    private func node(_ status: SessionChecklistItem.NormalizedStatus) -> some View {
        ZStack {
            switch status {
            case .completed:
                Circle().fill(Ember.sage)
                Image(systemName: "checkmark")
                    .font(.system(size: 8, weight: .heavy))
                    .foregroundStyle(Ember.card)
            case .inProgress:
                Circle().fill(Ember.card)
                Circle().strokeBorder(Ember.gold, lineWidth: 1)
                Circle().fill(Ember.gold).frame(width: 6, height: 6)
            case .failed:
                Circle().fill(Ember.ember.opacity(0.2))
                Image(systemName: "xmark")
                    .font(.system(size: 7, weight: .heavy))
                    .foregroundStyle(Ember.ember)
            case .skipped:
                Circle().fill(Ember.card)
                Circle().strokeBorder(Ember.textMuted.opacity(0.6), style: StrokeStyle(lineWidth: 1, dash: [2, 2]))
                Image(systemName: "minus")
                    .font(.system(size: 7, weight: .heavy))
                    .foregroundStyle(Ember.textMuted)
            case .pending, .unknown:
                Circle().fill(Ember.card)
                Circle().strokeBorder(Ember.textMuted.opacity(0.45), lineWidth: 1)
                Text("\(index + 1)")
                    .font(.system(size: 9, weight: .semibold, design: .monospaced))
                    .foregroundStyle(Ember.textMuted)
            }
        }
        .frame(width: 18, height: 18)
        .overlay {
            if status == .inProgress {
                Circle()
                    .strokeBorder(Ember.gold.opacity(pulse ? 0.05 : 0.16), lineWidth: 3)
                    .padding(-3)
            }
        }
        .onAppear {
            guard status == .inProgress, isWorking, !reduceMotion else { return }
            withAnimation(.easeInOut(duration: 1).repeatForever(autoreverses: true)) { pulse = true }
        }
    }
}

private extension SessionChecklistItem.NormalizedStatus {
    var textColor: Color {
        switch self {
        case .inProgress: return Ember.text
        case .completed, .skipped: return Ember.textMuted
        case .failed: return Ember.ember
        case .pending, .unknown: return Ember.textSecondary
        }
    }

    var spokenStatus: String {
        switch self {
        case .completed: return "done"
        case .inProgress: return "in progress"
        case .failed: return "failed"
        case .skipped: return "skipped"
        case .pending, .unknown: return "not started"
        }
    }
}

#if DEBUG
private let previewPlan = SessionChecklist(
    items: [
        SessionChecklistItem(id: "1", title: "Audit the previous commit", status: "done", activeTitle: nil, group: nil),
        SessionChecklistItem(id: "2", title: "Profile the build cache", status: "in_progress", activeTitle: nil, group: nil),
        SessionChecklistItem(id: "3", title: "Check the alert dashboard", status: "in_progress", activeTitle: nil, group: nil),
        SessionChecklistItem(id: "4", title: "Patch the service config", status: "failed", activeTitle: nil, group: "Repair"),
        SessionChecklistItem(id: "5", title: "Write up findings", status: "pending", activeTitle: nil, group: "Repair"),
    ],
    counts: SessionChecklistCounts(total: 5, done: 1, inProgress: 2),
    currentTitle: "Profile the build cache",
    updatedAt: "2026-12-02T21:40:00Z",
    providerTool: "update_steps",
    explanation: nil,
    truncated: false,
    state: "active"
)

private let previewDonePlan = SessionChecklist(
    items: [
        SessionChecklistItem(id: "1", title: "Kill livelocked git fetch", status: "completed", activeTitle: nil, group: nil),
        SessionChecklistItem(id: "2", title: "Gate Kopia backup on battery", status: "completed", activeTitle: nil, group: nil),
    ],
    counts: SessionChecklistCounts(total: 2, done: 2, inProgress: 0),
    currentTitle: nil,
    updatedAt: "2026-11-28T16:24:24Z",
    providerTool: "update_steps",
    explanation: nil,
    truncated: false,
    state: "complete"
)

private struct SessionPlanPreviewShell: View {
    init() {
        SessionChecklistDockView.previewExpand("preview-expanded")
    }

    var body: some View {
        VStack(spacing: 12) {
            SessionChecklistDockView(checklist: previewPlan, sessionId: "preview-collapsed", isWorking: true)
            SessionChecklistDockView(checklist: previewPlan, sessionId: "preview-expanded", isWorking: true)
            SessionChecklistDockView(checklist: previewDonePlan, sessionId: "preview-done")
        }
        .padding()
        .frame(maxHeight: .infinity, alignment: .top)
        .background(Ember.card)
    }
}

extension SessionChecklistDockView {
    static func previewExpand(_ sessionId: String) {
        expandedBySession[sessionId] = true
    }
}

#Preview("Plan Dock — Dark") {
    SessionPlanPreviewShell()
        .preferredColorScheme(.dark)
}

#Preview("Plan Dock — Light") {
    SessionPlanPreviewShell()
        .preferredColorScheme(.light)
}
#endif
