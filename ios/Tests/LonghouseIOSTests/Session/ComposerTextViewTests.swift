import Testing
import UIKit
import UniformTypeIdentifiers
@testable import Longhouse

@MainActor
struct ComposerTextViewTests {
    private let png = UIGraphicsImageRenderer(size: CGSize(width: 4, height: 4)).pngData { $0.fill(CGRect(x: 0, y: 0, width: 4, height: 4)) }

    private func withBox(_ items: [[String: Any]], _ body: (PastingTextView, @escaping () -> [Data]) -> Void) {
        let pasteboard = UIPasteboard.withUniqueName()
        defer { UIPasteboard.remove(withName: pasteboard.name) }
        pasteboard.items = items
        let view = PastingTextView()
        view.pasteboard = pasteboard
        var pasted: [Data] = []
        view.onPasteImages = { pasted = $0 }
        body(view) { pasted }
    }

    @Test func anImagePastesAsItsOwnBytes() {
        withBox([[UTType.png.identifier: png]]) { view, pasted in
            #expect(view.canPerformAction(#selector(UIResponder.paste(_:)), withSender: nil))
            view.paste(nil)
            #expect(pasted() == [png])
            #expect(view.text.isEmpty)
        }
    }

    @Test func wordsWinOverAPictureOfThem() {
        withBox([[UTType.png.identifier: png, UTType.utf8PlainText.identifier: "42"]]) { view, pasted in
            view.paste(nil)
            #expect(pasted().isEmpty)
        }
    }

    @Test func aSessionThatTakesNoImagesGetsNone() {
        withBox([[UTType.png.identifier: png]]) { view, pasted in
            view.onPasteImages = nil
            view.paste(nil)
            #expect(pasted().isEmpty)
        }
    }

    @Test func anEmptyBoxSpeaksItsPlaceholder() {
        let view = PastingTextView()
        view.placeholder = "Message"
        #expect(view.accessibilityValue == "Message")
        view.text = "hello"
        #expect(view.accessibilityValue == "hello")
    }
}
