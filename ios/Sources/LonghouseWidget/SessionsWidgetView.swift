import SwiftUI
import WidgetKit

struct SessionsWidgetView: View {
    let entry: SessionEntry

    @Environment(\.widgetFamily) var family

    var body: some View {
        switch family {
        case .systemSmall:
            smallView
        default:
            mediumView
        }
    }

    private var smallView: some View {
        VStack(alignment: .leading, spacing: 6) {
            HStack(spacing: 5) {
                Image("LonghouseMicro")
                    .resizable()
                    .scaledToFit()
                    .frame(width: 14, height: 14)
                Text("Longhouse")
                    .font(Ember.serif(12, relativeTo: .caption))
                    .foregroundStyle(Ember.textSecondary)
            }

            Spacer()

            if !entry.isSignedIn && !entry.isPlaceholder {
                Image(systemName: "person.crop.circle.badge.questionmark")
                    .font(.system(size: 24))
                    .foregroundStyle(Ember.textSecondary)
                Text(entry.statusTitle ?? "Sign in to get started")
                    .font(.system(size: 11))
                    .foregroundStyle(Ember.textSecondary)
                    .multilineTextAlignment(.leading)
            } else if entry.isStale && entry.sessions.isEmpty {
                Text("Activity uncertain").foregroundStyle(Ember.textSecondary)
            } else if entry.sessions.isEmpty && !entry.isPlaceholder {
                Text("No active sessions")
                    .font(.system(size: 20, weight: .semibold))
                Text("Longhouse is caught up")
                    .font(.system(size: 11))
                    .foregroundStyle(Ember.textSecondary)
            } else {
                Text(widgetMetric.count.map { String($0) } ?? "?")
                    .font(Ember.serif(42, relativeTo: .largeTitle))
                    .foregroundStyle(widgetMetric.color)
                Text(widgetMetric.label)
                    .font(.system(size: 11))
                    .foregroundStyle(Ember.textSecondary)
            }

            Spacer()
        }
        .frame(maxWidth: .infinity, alignment: .leading)
    }

    private var mediumView: some View {
        VStack(alignment: .leading, spacing: 0) {
            HStack {
                HStack(spacing: 5) {
                    Image("LonghouseMicro")
                        .resizable()
                        .scaledToFit()
                        .frame(width: 14, height: 14)
                    Text("Longhouse")
                        .font(Ember.serif(12, relativeTo: .caption))
                }
                .foregroundStyle(Ember.textSecondary)

                Spacer()

                if !entry.sessions.isEmpty || entry.isPlaceholder {
                    Text(widgetMetric.count.map { "\($0) \(widgetMetric.shortLabel)" } ?? widgetMetric.shortLabel)
                        .font(.system(size: 11, weight: .medium))
                        .foregroundStyle(widgetMetric.color)
                }
            }
            .padding(.bottom, 8)

            if !entry.isSignedIn && !entry.isPlaceholder {
                Spacer()
                HStack {
                    Spacer()
                    VStack(spacing: 4) {
                        Image(systemName: "person.crop.circle.badge.questionmark")
                            .font(.system(size: 24))
                            .foregroundStyle(Ember.textSecondary)
                        Text(entry.statusTitle ?? "Not signed in")
                            .font(.system(size: 13, weight: .medium))
                        Text(entry.statusMessage ?? "Open Longhouse to sign in")
                            .font(.system(size: 11))
                            .foregroundStyle(Ember.textSecondary)
                            .multilineTextAlignment(.center)
                    }
                    Spacer()
                }
                Spacer()
            } else if entry.isStale && entry.sessions.isEmpty {
                Text("Activity uncertain").foregroundStyle(Ember.textSecondary)
            } else if entry.sessions.isEmpty && !entry.isPlaceholder {
                Spacer()
                HStack {
                    Spacer()
                    VStack(spacing: 4) {
                        Image(systemName: "checkmark.circle")
                            .font(.system(size: 24))
                            .foregroundStyle(Ember.sage)
                        Text("No active sessions")
                            .font(.system(size: 13, weight: .medium))
                        Text("Longhouse is caught up")
                            .font(.system(size: 11))
                            .foregroundStyle(Ember.textSecondary)
                    }
                    Spacer()
                }
                Spacer()
            } else {
                VStack(spacing: 6) {
                    ForEach(entry.sessions.prefix(3)) { session in
                        SessionRow(session: session, asOf: entry.date, isStale: entry.isStale)
                    }
                }
                Spacer(minLength: 0)
            }
        }
    }

    private var widgetMetric: WidgetMetric {
        let signals = entry.sessions.map { TimelineSignal.resolve(for: $0, asOf: entry.date) }
        let attentionCount = entry.isStale ? 0 : signals.filter { $0 == .attention }.count
        if attentionCount > 0 {
            return WidgetMetric(
                count: attentionCount,
                label: attentionCount == 1 ? "needs permission" : "need permission",
                shortLabel: "permission",
                color: TimelineSignal.attentionColor
            )
        }
        if entry.isStale || signals.contains(.unknown) {
            return WidgetMetric(count: nil, label: "Activity uncertain", shortLabel: "Activity uncertain", color: Ember.textSecondary)
        }
        let active = signals.filter { $0 == .working }.count
        return WidgetMetric(
            count: active,
            label: active == 1 ? "active session" : "active sessions",
            shortLabel: "active",
            color: TimelineSignal.workingColor
        )
    }
}

struct SessionRow: View {
    let session: SessionSummary
    let asOf: Date
    var isStale = false

    var body: some View {
        // Same 3-stop attention signal as the in-app card (shared TimelineSignal):
        // amber = waiting on you, teal = live work, grey = quiet/closed. Widgets
        // don't animate, so the dot is always static — color carries the signal.
        let signal: TimelineSignal = isStale ? .unknown : TimelineSignal.resolve(for: session, asOf: asOf)
        let status = isStale ? "Activity uncertain" : session.spokenStatusLabel(asOf: asOf)

        HStack(spacing: 8) {
            Circle()
                .fill(signal.dotColor)
                .frame(width: 6, height: 6)

            VStack(alignment: .leading, spacing: 1) {
                Text(session.title)
                    .font(.system(size: 12, weight: .medium))
                    .lineLimit(1)

                HStack(spacing: 4) {
                    if let project = session.project {
                        Text(project)
                            .font(.system(size: 10))
                            .foregroundStyle(Ember.textSecondary)
                    }
                    Text(status)
                        .font(.system(size: 10))
                        .foregroundStyle(signal.statusColor.opacity(0.85))
                }
            }

            Spacer()
        }
        .accessibilityElement(children: .ignore)
        .accessibilityLabel("\(session.title), \(status)")
    }
}

private struct WidgetMetric {
    let count: Int?
    let label: String
    let shortLabel: String
    let color: Color
}

#Preview("Medium - Sessions", as: .systemMedium) {
    SessionsWidget()
} timeline: {
    SessionEntry.placeholder
}

#Preview("Medium - Empty", as: .systemMedium) {
    SessionsWidget()
} timeline: {
    SessionEntry.empty
}

#Preview("Small - Sessions", as: .systemSmall) {
    SessionsWidget()
} timeline: {
    SessionEntry.placeholder
}

#Preview("Small - Empty", as: .systemSmall) {
    SessionsWidget()
} timeline: {
    SessionEntry.empty
}
