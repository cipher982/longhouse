import SwiftUI

struct SubagentBadge: View {
    let count: Int
    let open: () -> Void

    var body: some View {
        Button(action: open) {
            HStack(spacing: 4) {
                Image(systemName: "person.2.fill")
                Text("\(count)").monospacedDigit()
            }
            .font(.caption.weight(.semibold))
            .foregroundStyle(Ember.gold)
            .padding(.horizontal, 9)
            .padding(.vertical, 5)
            .background(Ember.gold.opacity(0.14), in: Capsule())
            .frame(minWidth: 44, minHeight: 44)
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .fixedSize()
        .accessibilityLabel(count == 1 ? "1 active subagent" : "\(count) active subagents")
        .accessibilityIdentifier("session-subagents")
    }
}

struct SubagentRosterView: View {
    @ObservedObject var model: SessionViewModel
    @State private var path: [SessionRoute] = []
    let refresh: () -> Void
    @Environment(\.dismiss) private var dismiss
    @Environment(\.scenePhase) private var scenePhase

    var body: some View {
        NavigationStack(path: $path) {
            SwiftUI.TimelineView(.periodic(from: .now, by: 5)) { context in
                let groups = Dictionary(grouping: model.roster.entries) { $0.status(at: context.date).isActive }
                let active = groups[true] ?? []
                let history = groups[false] ?? []
                ScrollView {
                    LazyVStack(alignment: .leading, spacing: 0) {
                        Text(summary(active.isEmpty ? history : active, now: context.date))
                            .font(.subheadline.weight(.medium))
                            .foregroundStyle(Ember.textSecondary)
                            .padding(.vertical, 16)
                        ForEach(active + history) { entry in
                            if !active.isEmpty && entry.id == history.first?.id {
                                Text("History")
                                    .font(.subheadline.weight(.medium))
                                    .foregroundStyle(Ember.textSecondary)
                                    .padding(.vertical, 16)
                                    .accessibilityAddTraits(.isHeader)
                            }
                            Divider()
                            if let id = entry.sessionId {
                                NavigationLink(value: SessionRoute(sessionId: id, fallbackTitle: entry.title)) {
                                    row(entry, now: context.date, linked: true)
                                }
                                .buttonStyle(.plain)
                                .accessibilityIdentifier("session-subagent-\(id)")
                                .accessibilityHint("Open transcript")
                            } else {
                                row(entry, now: context.date, linked: false)
                            }
                        }
                    }
                    .padding(.horizontal, 18)
                }
            }
            .background(Ember.page)
            // Push inside this cover. Dismissing before routing would flash
            // the parent chat and lose the reader's place in the roster.
            .navigationDestination(for: SessionRoute.self) { route in
                SessionView(
                    sessionId: route.sessionId,
                    fallbackTitle: route.fallbackTitle,
                    viewModel: SessionViewModel(
                        apiFactory: model.apiFactory,
                        streamFactory: model.streamFactory,
                        enableRealtime: model.enableRealtime,
                        snapshotStore: model.snapshotStore,
                        pendingInputStore: model.pendingInputStore
                    ),
                    onOpenSubagent: { path.append(SessionRoute(sessionId: $0, fallbackTitle: "Subagent")) },
                    onOpenSession: { path.append(SessionRoute(sessionId: $0, fallbackTitle: "Session")) }
                )
            }
            .navigationTitle("Subagents")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .topBarLeading) {
                    Button("Back to chat", systemImage: "xmark") { dismiss() }
                        .accessibilityIdentifier("subagents-back")
                }
            }
        }
        .task(id: scenePhase == .active && path.isEmpty) {
            // A worker can write without an event on its parent's stream.
            guard scenePhase == .active, path.isEmpty else { return }
            while !Task.isCancelled {
                refresh()
                try? await Task.sleep(for: .seconds(10))
            }
        }
    }

    private func summary(_ entries: [SubagentRoster.Entry], now: Date) -> String {
        let counts = Dictionary(grouping: entries) { $0.status(at: now) }
        let order = entries.map { $0.status(at: now) }
        var seen: Set<SubagentRoster.Status> = []
        let parts = order.filter { seen.insert($0).inserted }.compactMap { state -> String? in
            guard let count = counts[state]?.count else { return nil }
            return "\(count) \(state.rawValue.lowercased())"
        }
        return parts.isEmpty ? "No subagents" : parts.joined(separator: "  ·  ")
    }

    private func row(_ entry: SubagentRoster.Entry, now: Date, linked: Bool) -> some View {
        let status = entry.status(at: now)
        return HStack(alignment: .firstTextBaseline, spacing: 10) {
            Image(systemName: status.symbol)
                .foregroundStyle(status.color)
                .frame(width: 20)
            VStack(alignment: .leading, spacing: 5) {
                Text(entry.title)
                    .font(.body.weight(.semibold))
                    .foregroundStyle(Ember.text)
                    .lineLimit(3)
                if let detail = entry.detail(at: now), !detail.isEmpty, detail != entry.title {
                    Text(detail)
                        .font(.subheadline)
                        .foregroundStyle(Ember.textSecondary)
                        .lineLimit(3)
                }
                HStack(spacing: 6) {
                    Text(status.rawValue).foregroundStyle(status.color)
                    if let activity = entry.lastActivity {
                        Text("·")
                        if entry.reference != nil {
                            Text("Started \(activity, style: .relative) ago")
                        } else {
                            Text("Last active \(activity, style: .relative) ago")
                        }
                    }
                }
                .font(.caption.weight(.medium))
                if let child = entry.child {
                    Text([child.metadata?.originKind == "hatch_automation" ? "Hatch" : nil,
                          ProviderBrands.displayName(child.provider), child.model,
                          entry.level > 1 ? "Level \(entry.level)" : nil]
                        .compactMap { $0 }.joined(separator: " · "))
                        .font(.caption)
                } else if entry.sessionId == nil {
                    Text("Transcript unavailable").font(.caption)
                }
            }
            .foregroundStyle(Ember.textSecondary)
            .multilineTextAlignment(.leading)
            Spacer(minLength: 0)
            if linked {
                Image(systemName: "chevron.right").font(.caption.weight(.semibold)).foregroundStyle(.secondary)
            }
        }
        .padding(.vertical, 15)
        .contentShape(Rectangle())
        .accessibilityElement(children: .combine)
    }
}

private extension SubagentRoster.Status {
    var color: Color {
        switch self {
        case .failed, .blocked: Ember.signalFaultText
        case .queued, .starting, .running: Ember.gold
        case .waiting: Ember.signalAttentionText
        case .finished: Ember.signalLiveText
        case .idle, .unknown, .cancelled: Ember.textSecondary
        }
    }

    var symbol: String {
        switch self {
        case .failed, .blocked: "exclamationmark.triangle"
        case .cancelled: "stop.circle"
        case .queued, .starting, .running: "circle.dotted"
        case .waiting: "hourglass"
        case .finished: "checkmark.circle"
        case .idle, .unknown: "clock"
        }
    }
}
