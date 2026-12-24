import SwiftUI

/// What the card's border says about the session.
private enum SessionSignalMaterialKind: Equatable {
    case working
    case exception
    case settled
}

/// The one card that holds the composer and the session's status. It is flat and
/// keeps its colour; only the border changes, amber while the agent works and
/// ember while the session waits for the user.
struct SessionSignalField<Content: View>: View {
    let detail: SessionDetail
    @ViewBuilder let content: Content

    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @Environment(\.colorScheme) private var colorScheme
    @Environment(\.scenePhase) private var scenePhase
    @State private var fieldNow = Date()

    private var materialKind: SessionSignalMaterialKind {
        switch detail.ledgerEvidence(asOf: fieldNow) {
        case .working: return .working
        // Reserved for a state the user owns, and the only one the ledger raises
        // that way is an unresolved interaction: a question or an approval. "No
        // current observation" is information rather than an alarm.
        case .attention: return .exception
        case .uncertain, .quiet: return .settled
        }
    }

    private var workDeadlineKey: String {
        "\(detail.id):\(detail.stateFacts.primary?.key ?? ""):\(detail.stateFacts.workClaimValidUntil ?? "")"
    }

    var body: some View {
        let shape = RoundedRectangle(cornerRadius: 24, style: .continuous)
        content
            .padding(.horizontal, 14)
            .padding(.top, 12)
            .padding(.bottom, 7)
            .frame(maxWidth: .infinity, alignment: .leading)
            .background(Ember.card, in: shape)
            .overlay {
                shape
                    .strokeBorder(borderColor, lineWidth: 1)
                    .animation(reduceMotion ? nil : .easeOut(duration: 0.36), value: materialKind)
                    .allowsHitTesting(false)
            }
            .shadow(color: .black.opacity(colorScheme == .dark ? 0.28 : 0.12), radius: 16, y: 5)
            // A work claim that expires on this clock stops looking live at once.
            .task(id: workDeadlineKey) {
                fieldNow = Date()
                guard let deadline = detail.stateFacts.workClaimValidUntil.flatMap(LonghouseDateParser.parse) else {
                    return
                }
                let remaining = deadline.timeIntervalSinceNow
                if remaining > 0 {
                    try? await Task.sleep(nanoseconds: UInt64(remaining * 1_000_000_000))
                }
                if !Task.isCancelled { fieldNow = Date() }
            }
            .onChange(of: scenePhase) { _, phase in
                if phase == .active { fieldNow = Date() }
            }
            .accessibilityElement(children: .contain)
    }

    private var borderColor: Color {
        switch materialKind {
        case .working: return Ember.flame.opacity(0.42)
        case .exception: return TranscriptPalette.attention.opacity(0.48)
        case .settled: return Ember.border.opacity(0.9)
        }
    }
}
