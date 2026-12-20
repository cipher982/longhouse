import AppKit
import SwiftUI

@MainActor
public enum MenuBarBrandIcon {
    public static func panelImage(tone: PanelTone) -> Image {
        Image(nsImage: panelBaseImage(for: tone))
    }

    private static func statusImage(named resource: String, template: Bool) -> NSImage {
        guard let url = LonghouseResourceLocator.url(forResource: resource, withExtension: "png"),
              let image = NSImage(contentsOf: url) else {
            return NSImage(systemSymbolName: "circle.dotted", accessibilityDescription: "Longhouse") ?? NSImage()
        }

        image.size = NSSize(width: 18, height: 18)
        image.isTemplate = template
        return image
    }

    private static let stencil = statusImage(named: "LonghouseMenuIcon", template: true)
    // AppKit would tint the dot too. The outlined face stays legible on both menu bar colors.
    private static let outlined = statusImage(named: "LonghouseMenuAttentionIcon", template: false)

    public static func image(attentionColor: NSColor? = nil) -> NSImage {
        guard let attentionColor else { return stencil }
        let image = outlined

        let rendered = NSImage(size: image.size)
        rendered.lockFocus()
        image.draw(in: NSRect(origin: .zero, size: image.size))

        let badgeSize: CGFloat = 6
        let badgeRect = NSRect(
            x: image.size.width - badgeSize - 1,
            y: image.size.height - badgeSize - 1,
            width: badgeSize,
            height: badgeSize
        )
        let haloRect = badgeRect.insetBy(dx: -1.2, dy: -1.2)
        NSColor(calibratedWhite: 0.08, alpha: 0.92).setFill()
        NSBezierPath(ovalIn: haloRect).fill()
        attentionColor.setFill()
        NSBezierPath(ovalIn: badgeRect).fill()
        rendered.unlockFocus()
        rendered.isTemplate = false
        return rendered
    }

    private static func panelBaseImage(for tone: PanelTone) -> NSImage {
        let resourceName = panelResourceName(for: tone)
        if let nsImage = NSImage(named: resourceName) {
            return nsImage
        }
        if let url = LonghouseResourceLocator.url(forResource: resourceName, withExtension: "png"),
           let nsImage = NSImage(contentsOf: url) {
            return nsImage
        }
        return NSImage(systemSymbolName: "circle.dotted", accessibilityDescription: "Longhouse") ?? NSImage()
    }

    private static func panelResourceName(for tone: PanelTone) -> String {
        switch tone {
        case .ok: "LonghousePanelIconGreen"
        case .attention: "LonghousePanelIconYellow"
        case .problem: "LonghousePanelIconRed"
        case .info, .neutral: "LonghousePanelIconGray"
        }
    }
}
