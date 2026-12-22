import AppKit
import SwiftUI

public enum MenuBarPanelLayout {
    public static let panelWidth: CGFloat = 340
    public static let defaultWindowHeight: CGFloat = 220
    public static let maximumWindowHeight: CGFloat = 560
    static let chromeCornerRadius: CGFloat = 16
    static let chromePadding: CGFloat = 14
}

public enum ControlCenterAccessibilityID {
    public static let panel = "Longhouse.Panel"
    public static let title = "Longhouse.Title"
    public static let subtitle = "Longhouse.Subtitle"
    public static let cardDetail = "Longhouse.Card.Detail"
    public static let primaryAction = "Longhouse.Card.PrimaryAction"
    public static let secondaryAction = "Longhouse.Card.SecondaryAction"
    public static let facts = "Longhouse.Facts"
    public static let search = "Longhouse.Search"
    public static let openLonghouse = "Longhouse.OpenLonghouse"
    public static let refresh = "Longhouse.Refresh"
    public static let more = "Longhouse.More"
    public static let feedback = "Longhouse.Feedback"
}

extension PanelTone {
    var color: Color {
        switch self {
        case .ok: Color(nsColor: .systemGreen)
        case .info: Color(nsColor: .systemBlue)
        case .attention: Color(nsColor: .systemOrange)
        case .problem: Color(nsColor: .systemRed)
        case .neutral: Color.secondary
        }
    }
}

/// The whole panel: header, at most one card saying what to do, a few facts
/// about this Mac, local search, and a footer naming the machine.
public struct ControlCenterView: View {
    let model: ControlCenterModel
    let feedback: ActionFeedback?
    let isRefreshing: Bool
    let perform: (PanelAction) -> Void

    public init(
        model: ControlCenterModel,
        feedback: ActionFeedback?,
        isRefreshing: Bool,
        perform: @escaping (PanelAction) -> Void
    ) {
        self.model = model
        self.feedback = feedback
        self.isRefreshing = isRefreshing
        self.perform = perform
    }

    public var body: some View {
        PanelChrome {
            VStack(alignment: .leading, spacing: 12) {
                header
                if let card = model.card {
                    cardView(card)
                }
                if !model.facts.isEmpty {
                    facts
                }
                if showsSearchRow {
                    searchRow
                }
                if let feedback {
                    feedbackView(feedback)
                }
                if let footer = model.footer {
                    Text(footer)
                        .font(.system(size: 10))
                        .foregroundStyle(Color.secondary.opacity(0.8))
                        .padding(.leading, 2)
                }
            }
        }
        .accessibilityElement(children: .contain)
        .accessibilityIdentifier(ControlCenterAccessibilityID.panel)
    }

    /// Search is always one click away, except when the card already offers it
    /// or there is no reading to act on yet.
    /// Nothing to open before this Mac is connected or before the first reading.
    private var showsOpenButton: Bool {
        model.card?.action != .connect && model.tone != .neutral
    }

    private var showsSearchRow: Bool {
        model.card?.secondaryAction != .searchHistory && model.tone != .neutral
    }

    // MARK: Header

    private var header: some View {
        HStack(alignment: .center, spacing: 10) {
            MenuBarBrandIcon.panelImage(tone: model.tone)
                .resizable()
                .interpolation(.high)
                .frame(width: 30, height: 30)
                .accessibilityHidden(true)

            VStack(alignment: .leading, spacing: 2) {
                Text(model.title)
                    .font(.system(size: 14, weight: .semibold))
                    .foregroundStyle(Color.primary)
                    .fixedSize(horizontal: false, vertical: true)
                    .accessibilityIdentifier(ControlCenterAccessibilityID.title)
                if let subtitle = model.subtitle {
                    Text(subtitle)
                        .font(.system(size: 11))
                        .foregroundStyle(Color.secondary)
                        .fixedSize(horizontal: false, vertical: true)
                        .accessibilityIdentifier(ControlCenterAccessibilityID.subtitle)
                }
            }

            Spacer(minLength: 4)

            HStack(spacing: 0) {
                if showsOpenButton {
                    headerButton("arrow.up.forward.app", label: "Open Longhouse", id: ControlCenterAccessibilityID.openLonghouse) {
                        perform(.openLonghouse)
                    }
                }
                Button {
                    perform(.refresh)
                } label: {
                    if isRefreshing {
                        ProgressView().controlSize(.mini).frame(width: 26, height: 26)
                    } else {
                        headerGlyph("arrow.clockwise")
                    }
                }
                .buttonStyle(.plain)
                .help("Refresh")
                .accessibilityLabel(Text("Refresh"))
                .accessibilityIdentifier(ControlCenterAccessibilityID.refresh)
                moreMenu
            }
        }
    }

    private var moreMenu: some View {
        Menu {
            Button(PanelAction.searchHistory.title + "…") { perform(.searchHistory) }
            if model.card?.action != .connect {
                Button(PanelAction.chooseProjects.title + "…") { perform(.chooseProjects) }
            }
            Divider()
            Button(PanelAction.showDetails.title) { perform(.showDetails) }
            Button(PanelAction.openLogs.title) { perform(.openLogs) }
            Button(PanelAction.copyDiagnostics.title) { perform(.copyDiagnostics) }
            Divider()
            Button(PanelAction.quit.title) { perform(.quit) }
        } label: {
            headerGlyph("ellipsis")
        }
        .menuStyle(.borderlessButton)
        .menuIndicator(.hidden)
        .fixedSize()
        .help("More")
        .accessibilityLabel(Text("More"))
        .accessibilityIdentifier(ControlCenterAccessibilityID.more)
    }

    private func headerButton(_ systemImage: String, label: String, id: String, action: @escaping () -> Void) -> some View {
        Button(action: action) { headerGlyph(systemImage) }
            .buttonStyle(.plain)
            .help(label)
            .accessibilityLabel(Text(label))
            .accessibilityIdentifier(id)
    }

    private func headerGlyph(_ systemImage: String) -> some View {
        Image(systemName: systemImage)
            .font(.system(size: 12, weight: .medium))
            .foregroundStyle(Color.secondary)
            .frame(width: 26, height: 26)
            .contentShape(Rectangle())
    }

    // MARK: Card

    private func cardView(_ card: PanelCard) -> some View {
        let tint = model.tone.color
        return VStack(alignment: .leading, spacing: 10) {
            Text(card.detail)
                .font(.system(size: 12))
                .foregroundStyle(Color.primary.opacity(0.9))
                .fixedSize(horizontal: false, vertical: true)
                .textSelection(.enabled)
                .accessibilityIdentifier(ControlCenterAccessibilityID.cardDetail)

            if card.action != nil || card.secondaryAction != nil {
                HStack(spacing: 14) {
                    if let action = card.action {
                        Button(action.title) { perform(action) }
                            .buttonStyle(.borderedProminent)
                            .tint(model.tone == .info ? Color.accentColor : tint)
                            .controlSize(.regular)
                            .accessibilityIdentifier(ControlCenterAccessibilityID.primaryAction)
                    }
                    if let secondary = card.secondaryAction {
                        Button(secondary.title) { perform(secondary) }
                            .buttonStyle(.plain)
                            .font(.system(size: 12, weight: .medium))
                            .foregroundStyle(Color.secondary)
                            .accessibilityIdentifier(ControlCenterAccessibilityID.secondaryAction)
                    }
                }
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .padding(12)
        .background(RoundedRectangle(cornerRadius: 12, style: .continuous).fill(tint.opacity(0.10)))
        .overlay(RoundedRectangle(cornerRadius: 12, style: .continuous).strokeBorder(tint.opacity(0.22), lineWidth: 1))
    }

    // MARK: Facts and search

    private var facts: some View {
        VStack(alignment: .leading, spacing: 6) {
            ForEach(model.facts) { fact in
                HStack(alignment: .firstTextBaseline, spacing: 8) {
                    Circle()
                        .fill(fact.tone.color)
                        .frame(width: 6, height: 6)
                        .alignmentGuide(.firstTextBaseline) { $0[VerticalAlignment.center] + 4 }
                    Text(fact.text)
                        .font(.system(size: 12))
                        .foregroundStyle(Color.primary.opacity(0.85))
                        .fixedSize(horizontal: false, vertical: true)
                }
                .accessibilityElement(children: .combine)
            }
        }
        .padding(.horizontal, 4)
        .accessibilityElement(children: .contain)
        .accessibilityIdentifier(ControlCenterAccessibilityID.facts)
    }

    private var searchRow: some View {
        Button {
            perform(.searchHistory)
        } label: {
            HStack(spacing: 8) {
                Image(systemName: "magnifyingglass")
                    .font(.system(size: 11, weight: .medium))
                Text(PanelAction.searchHistory.title)
                    .font(.system(size: 12))
                Spacer()
            }
            .foregroundStyle(Color.primary.opacity(0.85))
            .padding(.horizontal, 10)
            .padding(.vertical, 7)
            .background(RoundedRectangle(cornerRadius: 8, style: .continuous).fill(Color.primary.opacity(0.06)))
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .accessibilityIdentifier(ControlCenterAccessibilityID.search)
    }

    private func feedbackView(_ feedback: ActionFeedback) -> some View {
        let (symbol, tint): (String, Color) = switch feedback.style {
        case .info: ("info.circle.fill", PanelTone.info.color)
        case .success: ("checkmark.circle.fill", PanelTone.ok.color)
        case .failure: ("exclamationmark.triangle.fill", PanelTone.problem.color)
        }
        return HStack(alignment: .firstTextBaseline, spacing: 8) {
            Image(systemName: symbol).foregroundStyle(tint)
            VStack(alignment: .leading, spacing: 2) {
                Text(feedback.title).font(.system(size: 12, weight: .medium))
                if let detail = feedback.detail, !detail.isEmpty {
                    Text(detail)
                        .font(.system(size: 11))
                        .foregroundStyle(Color.secondary)
                        .fixedSize(horizontal: false, vertical: true)
                        .textSelection(.enabled)
                }
            }
        }
        .font(.system(size: 12))
        .padding(.horizontal, 4)
        .accessibilityElement(children: .combine)
        .accessibilityIdentifier(ControlCenterAccessibilityID.feedback)
    }
}

/// The live panel: the store's model, actions routed to the runner.
public struct ControlCenterRootView: View {
    @ObservedObject private var store: StatusStore
    private let runner: ActionRunner

    public init(store: StatusStore, runner: ActionRunner) {
        self.store = store
        self.runner = runner
    }

    public var body: some View {
        ControlCenterView(
            model: store.model,
            feedback: store.feedback,
            isRefreshing: store.isRefreshing
        ) { action in
            runner.run(action, store: store)
        }
    }
}

/// Liquid Glass on macOS 26, the popover material before it.
struct PanelChrome<Content: View>: View {
    let content: Content

    init(@ViewBuilder content: () -> Content) {
        self.content = content()
    }

    var body: some View {
        ZStack(alignment: .topLeading) {
            PanelMaterialBackground(cornerRadius: MenuBarPanelLayout.chromeCornerRadius)
            content.padding(MenuBarPanelLayout.chromePadding)
        }
        .frame(width: MenuBarPanelLayout.panelWidth, alignment: .topLeading)
        .fixedSize(horizontal: false, vertical: true)
        .clipShape(RoundedRectangle(cornerRadius: MenuBarPanelLayout.chromeCornerRadius, style: .continuous))
    }
}

struct PanelMaterialBackground: NSViewRepresentable {
    let cornerRadius: CGFloat

    func makeNSView(context: Context) -> NSView {
        #if compiler(>=6.2)
        if #available(macOS 26.0, *) {
            let glass = NSGlassEffectView()
            glass.cornerRadius = cornerRadius
            return glass
        }
        #endif
        let view = NSVisualEffectView()
        view.material = .popover
        view.blendingMode = .behindWindow
        view.state = .active
        return view
    }

    func updateNSView(_ nsView: NSView, context: Context) {
        #if compiler(>=6.2)
        if #available(macOS 26.0, *) {
            (nsView as? NSGlassEffectView)?.cornerRadius = cornerRadius
        }
        #endif
    }
}
