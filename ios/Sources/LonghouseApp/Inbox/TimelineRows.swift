import OSLog
import SwiftUI
import WidgetKit

struct TimelineSessionCardRow: View {
    let session: SessionSummary
    let role: TimelineRowRole
    var connectivityBanner: TimelineConnectivityBanner = .none
    var revalidating: Bool = false

    var body: some View {
        let signal = TimelineSignal.resolve(for: session, suppressed: connectivityBanner != .none)
        let isAttention = role == .open && session.needsAttention && connectivityBanner == .none
        let isUnread = role == .open && session.stateFacts.unread
        let isReceded = role == .history && (signal == .closed || session.isReceded)
        let edgeColor: Color? = isAttention ? signal.dotColor : nil
        let facts = session.stateFacts
        let expired = facts.workClaimExpired()
        let resting = ["idle", "ready", "closed", "ended"].contains(facts.primary?.key ?? "")
        let showRuntime = !resting || expired || facts.terminalFailureLabel != nil ||
            signal == .working || signal == .attention || isAttention ||
            session.goal?.trimmedObjective != nil || session.shouldAnnotateTimelineStatusAsStale
        let delegated = signal == .quiet && facts.primary?.key == "delegated_work" && !expired
        let titleWeight: Font.Weight = isUnread ? .bold : .regular

        HStack(alignment: .top, spacing: 11) {
            ProviderGlyph(provider: session.provider, size: 30)
                .saturation(isReceded ? 0 : 1)
                .opacity(isReceded ? 0.6 : 1.0)

            VStack(alignment: .leading, spacing: 3) {
                HStack(spacing: 6) {
                    if let project = session.projectLabel {
                        Text(project)
                            .font(.caption.weight(.semibold))
                            .foregroundStyle(isReceded ? Ember.textMuted : Ember.textSecondary)
                            .lineLimit(1)
                    }
                    if let machine = session.timelineMachineLabel {
                        Text("· \(machine)")
                            .font(.caption2.weight(.medium))
                            .foregroundStyle(Ember.textMuted)
                            .lineLimit(1)
                            .layoutPriority(-1)
                    }
                    if let branch = session.timelineBranchBadgeLabel {
                        Text("· \(branch)")
                            .font(.caption2.weight(.medium))
                            .foregroundStyle(Ember.textMuted)
                            .lineLimit(1)
                            .layoutPriority(-1)
                    }
                    Spacer(minLength: 6)
                    if let duration = stateDurationLabel(for: session) {
                        Text(duration)
                            .font(.caption2.weight(.medium))
                            .foregroundStyle(Ember.textMuted)
                            .monospacedDigit()
                    }
                }

                HStack(alignment: .firstTextBaseline, spacing: 7) {
                    if isUnread {
                        Circle()
                            .fill(Ember.sage)
                            .frame(width: 8, height: 8)
                            .alignmentGuide(.firstTextBaseline) { $0[VerticalAlignment.center] + 4 }
                    }
                    Text(session.title)
                        .font(.subheadline.weight(titleWeight))
                        .foregroundStyle(isReceded ? Ember.textSecondary : Ember.text)
                        .lineLimit(2)
                }
                .accessibilityElement(children: .combine)
                .accessibilityLabel(rowAccessibilityLabel(session: session, role: role))

                if isUnread && signal != .working && !isAttention &&
                    ["failed", "cancelled"].contains(session.stateFacts.lastResultOutcome?.lowercased() ?? "") {
                    NewResultLine(session: session)
                } else if showRuntime {
                    CompactRuntimeLine(session: session, signal: signal)
                }
            }
            if role == .open, connectivityBanner == .none,
               (signal == .working && !revalidating) || signal == .attention || delegated {
                TimelineHearthLamp(session: session)
            }
        }
        .padding(.vertical, 11)
        .padding(.horizontal, 12)
        .background(
            Ember.card.opacity(isReceded ? 0.5 : 1.0),
            in: RoundedRectangle(cornerRadius: 14, style: .continuous)
        )
        .overlay(alignment: .leading) {
            if let edgeColor {
                RoundedRectangle(cornerRadius: 1.5)
                    .fill(edgeColor.opacity(0.85))
                    .frame(width: 3)
                    .padding(.vertical, 12)
            }
        }
        .overlay {
            RoundedRectangle(cornerRadius: 14, style: .continuous)
                .stroke(
                    edgeColor?.opacity(0.28) ?? (isReceded ? Ember.hairline.opacity(0.5) : Ember.hairline),
                    lineWidth: 0.8
                )
        }
        .opacity(isReceded ? 0.72 : 1.0)
    }
}

private struct NewResultLine: View {
    let session: SessionSummary

    var body: some View {
        Text(newResultOutcomeLabel(for: session))
            .font(.caption.weight(.semibold))
            .foregroundStyle(newResultStatusColor(for: session))
            .lineLimit(1)
            .accessibilityLabel(newResultStatusText(for: session))
    }
}

struct TimelineSearchResultRow: View {
    let session: SessionSummary
    let query: String

    var body: some View {
        HStack(alignment: .top, spacing: 11) {
            ProviderGlyph(provider: session.provider, size: 30)

            VStack(alignment: .leading, spacing: 4) {
                HStack(spacing: 6) {
                    if let project = session.projectLabel {
                        Text(project)
                            .font(.caption.weight(.semibold))
                            .foregroundStyle(.secondary)
                            .lineLimit(1)
                    }
                    if let machine = session.timelineMachineLabel {
                        Text("· \(machine)")
                            .font(.caption2.weight(.medium))
                            .foregroundStyle(.tertiary)
                            .lineLimit(1)
                    }
                    Spacer(minLength: 6)
                    Text(relativeTime(session.timelineAnchor))
                        .font(.caption2.weight(.medium))
                        .foregroundStyle(.tertiary)
                }

                Text(session.title)
                    .font(.subheadline.weight(.semibold))
                    .foregroundStyle(.primary)
                    .lineLimit(2)

                if let snippet = nonEmpty(session.matchSnippet) {
                    Text(highlightedSnippet(snippet, query: query))
                        .font(.caption)
                        .foregroundStyle(.secondary)
                        .lineLimit(2)
                }

                Text("\(session.providerLabel) · \(session.turnCount) turns")
                    .font(.caption2)
                    .foregroundStyle(.tertiary)
            }
        }
        .padding(.vertical, 11)
        .padding(.horizontal, 12)
        .background(Ember.card, in: RoundedRectangle(cornerRadius: 14, style: .continuous))
        .overlay {
            RoundedRectangle(cornerRadius: 14, style: .continuous)
                .stroke(Ember.hairline, lineWidth: 0.8)
        }
    }
}

private struct CompactRuntimeLine: View {
    let session: SessionSummary
    let signal: TimelineSignal

    var body: some View {
        let sessionStale = signal == .quiet && session.shouldAnnotateTimelineStatusAsStale
        let activeGoal = !session.isReceded && !session.needsAttention && session.goal?.trimmedObjective != nil ? session.goal : nil

        HStack(spacing: 5) {
            if let activeGoal {
                let elapsed = activeGoal.elapsedSeconds().flatMap { $0 > 0 ? SessionGoal.formatDuration($0) : nil }
                let label = ["◉ Goal", session.spokenStatusLabel(), elapsed].compactMap { $0 }.joined(separator: " · ")
                Text(label)
                    .font(.caption.weight(.medium))
                    .foregroundStyle(Ember.gold)
                    .monospacedDigit()
                    .lineLimit(1)
                    .accessibilityIdentifier("session-row-goal-summary")
            } else {
                Text(session.spokenStatusLabel())
                    .font(.caption.weight(.medium))
                    .foregroundStyle(signal.statusColor)
                    .lineLimit(1)
            }
            if sessionStale {
                Text("· stale")
                    .font(.caption2.weight(.semibold))
                    .foregroundStyle(Ember.flame)
                    .lineLimit(1)
            }
        }
        .accessibilityElement(children: .ignore)
        .accessibilityLabel(runtimeBadgeAccessibilityLabel(for: session, stale: sessionStale))
    }
}

/// Slim status strip for sustained host updates and connection faults.
/// Updating claims are calm and passive; pull to refresh remains the existing
/// retry path for faults.
struct ConnectionStatusStrip: View {
    let banner: TimelineConnectivityBanner

    var body: some View {
        if let style = style(for: banner) {
            HStack(spacing: 8) {
                if let symbol = style.symbol {
                    Image(systemName: symbol)
                        .font(.caption2.weight(.semibold))
                }
                VStack(alignment: .leading, spacing: 2) {
                    Text(style.label)
                        .font(.caption.weight(.semibold))
                    if let detail = style.detail {
                        Text(detail)
                            .font(.caption2)
                            .fixedSize(horizontal: false, vertical: true)
                    }
                }
                .frame(maxWidth: .infinity, alignment: .leading)
            }
            .foregroundStyle(style.foreground)
            .padding(.horizontal, 12)
            .padding(.vertical, 7)
            .frame(maxWidth: .infinity, alignment: .leading)
            .background(style.background, in: RoundedRectangle(cornerRadius: 10, style: .continuous))
            .accessibilityElement(children: .ignore)
            .accessibilityLabel(style.accessibilityLabel)
        }
    }

    private struct Style {
        let label: String
        let symbol: String?
        let foreground: Color
        let background: Color
        var detail: String? = nil

        var accessibilityLabel: String {
            detail.map { "\(label), \($0)" } ?? label
        }
    }

    private func style(for banner: TimelineConnectivityBanner) -> Style? {
        switch banner {
        case .none:
            return nil
        case .updating:
            return Style(
                label: HostLinkCopy.updatingHeadline,
                symbol: "arrow.triangle.2.circlepath",
                foreground: Ember.textSecondary,
                background: Ember.raised.opacity(0.75),
                detail: HostLinkCopy.updatingDetail
            )
        case .slowUpdate(let elapsed):
            return Style(
                label: HostLinkCopy.slowUpdateHeadline,
                symbol: "hourglass",
                foreground: Ember.signalAttentionText,
                background: Ember.signalAttention.opacity(0.12),
                detail: "\(elapsed) elapsed"
            )
        case .refreshing, .retrying:
            return Style(label: banner == .refreshing ? "Refreshing timeline…" : "Refresh failed. Retrying…",
                         symbol: "arrow.triangle.2.circlepath",
                         foreground: Ember.textSecondary,
                         background: Ember.raised.opacity(0.75))
        case .offline:
            return Style(label: "Offline", symbol: "exclamationmark.triangle.fill",
                         foreground: Ember.ember,
                         background: Ember.ember.opacity(0.12))
        case .authRequired:
            return Style(label: "Sign in required", symbol: "person.crop.circle.badge.exclamationmark",
                         foreground: Ember.ember,
                         background: Ember.ember.opacity(0.12))
        }
    }
}


private func nonEmpty(_ value: String?) -> String? {
    guard let trimmed = value?.trimmingCharacters(in: .whitespacesAndNewlines), !trimmed.isEmpty else {
        return nil
    }
    return trimmed
}

// TimelineSignal lives in shared session models so the app card and the
// home-screen widget share one definition. Use TimelineSignal.resolve.

private func relativeTime(_ value: String?) -> String {
    guard let date = parseLonghouseDate(value) else { return "Recent" }
    let formatter = RelativeDateTimeFormatter()
    formatter.unitsStyle = .abbreviated
    return formatter.localizedString(for: date, relativeTo: Date())
}

private func newResultOutcomeLabel(for session: SessionSummary) -> String {
    switch session.stateFacts.lastResultOutcome?.lowercased() {
    case "failed": return "Failed"
    case "cancelled": return "Cancelled"
    default: return "Finished"
    }
}

private func newResultStatusText(for session: SessionSummary) -> String {
    let outcome = newResultOutcomeLabel(for: session)
    guard let date = parseLonghouseDate(session.stateFacts.lastResultAt) else { return outcome }
    return "\(outcome) · \(compactDuration(since: date)) ago"
}

private func newResultStatusColor(for session: SessionSummary) -> Color {
    switch session.stateFacts.lastResultOutcome?.lowercased() {
    case "failed": return Ember.ember
    case "cancelled": return Ember.textSecondary
    default: return Ember.sage
    }
}

private func rowAccessibilityLabel(
    session: SessionSummary,
    role: TimelineRowRole
) -> String {
    let unread = role == .open && session.stateFacts.unread
    if role == .open && session.needsAttention {
        let prefix = unread ? "unread, needs you" : "needs you"
        return "\(session.title), \(prefix), \(session.spokenStatusLabel())"
    }
    if role == .open && session.stateFacts.unread {
        return "\(session.title), unread, \(newResultStatusText(for: session))"
    }
    return "\(session.title), \(session.spokenStatusLabel())"
}

private func highlightedSnippet(_ value: String, query: String) -> AttributedString {
    var attributed = AttributedString(value)
    let needle = query.trimmingCharacters(in: .whitespacesAndNewlines)
    guard !needle.isEmpty else { return attributed }

    var searchStart = value.startIndex
    while searchStart < value.endIndex,
          let match = value.range(
              of: needle,
              options: [.caseInsensitive, .diacriticInsensitive],
              range: searchStart..<value.endIndex
          ) {
        if let lower = AttributedString.Index(match.lowerBound, within: attributed),
           let upper = AttributedString.Index(match.upperBound, within: attributed) {
            attributed[lower..<upper].foregroundColor = .primary
            attributed[lower..<upper].backgroundColor = Color.accentColor.opacity(0.28)
        }
        searchStart = match.upperBound
    }
    return attributed
}

private func parseLonghouseDate(_ value: String?) -> Date? {
    guard let value else { return nil }
    return LonghouseDateParser.parse(value)
}

// MARK: - Liveness + duration helpers (RuntimeBadge)

/// How long ago the row last moved ("50m ago"). `timelineAnchor` is the
/// server's progress timestamp, not how long the session has
/// been in its current state, so the label says "ago" rather than reading as
/// a duration beside the status. Nil for closed sessions.
func stateDurationLabel(for session: SessionSummary) -> String? {
    // Use the receded state (disposition closed or run ended), matching the
    // dot/accent and signal so closed or exited rows never show a live counter.
    if session.isReceded { return nil }
    guard let date = parseLonghouseDate(session.timelineAnchor), date <= SessionClock.serverTime(Date()) else { return nil }
    return "\(compactDuration(since: date)) ago"
}

private func runtimeBadgeAccessibilityLabel(for session: SessionSummary, stale: Bool) -> String {
    var parts = [session.spokenStatusLabel()]
    if stale {
        parts.append("stale")
    }
    return parts.joined(separator: ", ")
}

/// Compact, no-"ago" duration: "5s", "12s", "3m", "1h", "2d".
func compactDuration(since date: Date) -> String {
    let interval = max(0, SessionClock.serverTime(Date()).timeIntervalSince(date))
    let seconds = Int(interval)
    if seconds < 60 { return "\(seconds)s" }
    let minutes = seconds / 60
    if minutes < 60 { return "\(minutes)m" }
    let hours = minutes / 60
    if hours < 24 { return "\(hours)h" }
    let days = hours / 24
    return "\(days)d"
}
