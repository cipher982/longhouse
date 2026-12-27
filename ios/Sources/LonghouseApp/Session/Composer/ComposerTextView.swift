import SwiftUI
import UIKit
import UniformTypeIdentifiers

/// The composer's text box. A UITextView because SwiftUI's TextField only
/// pastes text: with a screenshot on the clipboard, a long press offered no
/// Paste at all. Here the system Paste takes images too, as in Messages.
struct ComposerTextView: UIViewRepresentable {
    @Binding var text: String
    @Binding var isFocused: Bool
    let placeholder: String
    let maxLines: Int
    /// Nil when this session takes no images; Paste is then text only.
    let onPasteImages: (([Data]) -> Void)?
    /// Hardware Return without Shift. True when it sent.
    let onReturn: () -> Bool
    /// Hardware Tab. True when it queued a follow-up.
    let onTab: () -> Bool

    func makeUIView(context: Context) -> PastingTextView { makeBox(coordinator: context.coordinator) }

    func makeBox(coordinator: Coordinator) -> PastingTextView {
        let view = PastingTextView()
        view.delegate = coordinator
        view.font = .preferredFont(forTextStyle: .body)
        view.adjustsFontForContentSizeCategory = true
        view.textColor = UIColor(Ember.text)
        view.tintColor = UIColor(Ember.gold)
        view.backgroundColor = .clear
        // The inset is inside the view, so a press just above or below the words lands on it.
        view.textContainerInset = UIEdgeInsets(top: 2, left: 0, bottom: 6, right: 0)
        view.textContainer.lineFragmentPadding = 0
        view.isScrollEnabled = false
        view.setContentCompressionResistancePriority(.defaultLow, for: .horizontal)
        view.accessibilityIdentifier = "session-chat-composer"
        // A box that is new on screen can be asked for focus before it has a window (choosing a
        // machine swaps the footer for the composer), and nothing would ask again.
        view.onEnterWindow = { [weak view, weak coordinator] in
            guard let view else { return }
            coordinator?.applyFocus(to: view)
        }
        return view
    }

    func updateUIView(_ view: PastingTextView, context: Context) {
        context.coordinator.parent = self
        if view.text != text { view.text = text }
        view.placeholder = placeholder
        view.onPasteImages = onPasteImages
        view.onReturn = onReturn
        view.onTab = onTab
        // UIKit reports its own focus changes through the delegate. Changing the
        // responder inside a SwiftUI update is not allowed, so it waits a turn and
        // reads the binding again: a later update may have changed its mind.
        guard isFocused != view.isFirstResponder else { return }
        DispatchQueue.main.async { [weak view, coordinator = context.coordinator] in
            guard let view else { return }
            coordinator.applyFocus(to: view)
        }
    }

    func sizeThatFits(_ proposal: ProposedViewSize, uiView view: PastingTextView, context: Context) -> CGSize? {
        guard let width = proposal.width, width > 0, width.isFinite else { return nil }
        let lineHeight = (view.font ?? .preferredFont(forTextStyle: .body)).lineHeight
        let insets = view.textContainerInset.top + view.textContainerInset.bottom
        let cap = ceil(lineHeight * CGFloat(maxLines) + insets)
        let natural = ceil(view.sizeThatFits(CGSize(width: width, height: .greatestFiniteMagnitude)).height)
        let scrolls = natural > cap
        if view.isScrollEnabled != scrolls {
            DispatchQueue.main.async { [weak view] in view?.isScrollEnabled = scrolls }
        }
        return CGSize(width: width, height: min(natural, cap))
    }

    func makeCoordinator() -> Coordinator { Coordinator(parent: self) }

    final class Coordinator: NSObject, UITextViewDelegate {
        var parent: ComposerTextView

        init(parent: ComposerTextView) { self.parent = parent }

        func applyFocus(to view: PastingTextView) {
            guard view.window != nil else { return }
            if parent.isFocused, !view.isFirstResponder {
                view.becomeFirstResponder()
            } else if !parent.isFocused, view.isFirstResponder {
                view.resignFirstResponder()
            }
        }

        func textViewDidChange(_ textView: UITextView) {
            parent.text = textView.text
        }

        func textViewDidBeginEditing(_ textView: UITextView) {
            if !parent.isFocused { parent.isFocused = true }
        }

        func textViewDidEndEditing(_ textView: UITextView) {
            if parent.isFocused { parent.isFocused = false }
        }
    }
}

final class PastingTextView: UITextView {
    private let placeholderLabel = UILabel()
    var pasteboard: UIPasteboard = .general
    var onPasteImages: (([Data]) -> Void)?
    var onReturn: (() -> Bool)?
    var onTab: (() -> Bool)?
    var onEnterWindow: (() -> Void)?
    var placeholder = "" {
        didSet { if placeholder != oldValue { placeholderLabel.text = placeholder } }
    }

    init() {
        super.init(frame: .zero, textContainer: nil)
        placeholderLabel.font = .preferredFont(forTextStyle: .body)
        placeholderLabel.adjustsFontForContentSizeCategory = true
        placeholderLabel.textColor = .placeholderText
        placeholderLabel.isAccessibilityElement = false
        addSubview(placeholderLabel)
        NotificationCenter.default.addObserver(
            self, selector: #selector(updatePlaceholder), name: UITextView.textDidChangeNotification, object: self
        )
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) { fatalError("init(coder:) is not used") }

    override var text: String! {
        didSet { updatePlaceholder() }
    }

    @objc private func updatePlaceholder() {
        placeholderLabel.isHidden = hasText
    }

    override func didMoveToWindow() {
        super.didMoveToWindow()
        guard window != nil else { return }
        // A turn later: UIKit is still adding the view here, and SwiftUI may be in an update.
        DispatchQueue.main.async { [weak self] in self?.onEnterWindow?() }
    }

    override func layoutSubviews() {
        super.layoutSubviews()
        let inset = textContainerInset
        placeholderLabel.frame = CGRect(
            x: inset.left,
            y: inset.top,
            width: max(0, bounds.width - inset.left - inset.right),
            height: placeholderLabel.intrinsicContentSize.height
        )
    }

    /// An empty box speaks its placeholder, as a text field does.
    override var accessibilityValue: String? {
        get { hasText ? text : placeholder }
        set { super.accessibilityValue = newValue }
    }

    // MARK: Paste

    /// Words win over a picture of them (a copied spreadsheet cell carries both).
    /// A link beside an image is only where the image came from.
    private var pastesImages: Bool {
        onPasteImages != nil && pasteboard.hasImages && (!pasteboard.hasStrings || pasteboard.hasURLs)
    }

    override func canPerformAction(_ action: Selector, withSender sender: Any?) -> Bool {
        if action == #selector(paste(_:)), pastesImages { return true }
        return super.canPerformAction(action, withSender: sender)
    }

    override func paste(_ sender: Any?) {
        guard pastesImages, let onPasteImages else {
            super.paste(sender)
            return
        }
        onPasteImages(Self.imageData(in: pasteboard))
    }

    /// The copied bytes as they are. `items` would decode each image, and encoding a
    /// photo again here would hold the keyboard.
    static func imageData(in pasteboard: UIPasteboard) -> [Data] {
        (0..<pasteboard.numberOfItems).compactMap { index in
            let item = IndexSet(integer: index)
            guard let type = pasteboard.types(forItemSet: item)?.first?
                .first(where: { UTType($0)?.conforms(to: .image) == true }) else { return nil }
            return pasteboard.data(forPasteboardType: type, inItemSet: item)?.first
        }
    }

    // MARK: Hardware keyboard

    override var keyCommands: [UIKeyCommand]? {
        let send = UIKeyCommand(input: "\r", modifierFlags: [], action: #selector(hardwareReturn))
        send.wantsPriorityOverSystemBehavior = true
        let followUp = UIKeyCommand(input: "\t", modifierFlags: [], action: #selector(hardwareTab))
        followUp.wantsPriorityOverSystemBehavior = true
        return [send, followUp]
    }

    @objc private func hardwareReturn() {
        if onReturn?() != true { insertText("\n") }
    }

    @objc private func hardwareTab() {
        if onTab?() != true { insertText("\t") }
    }
}
