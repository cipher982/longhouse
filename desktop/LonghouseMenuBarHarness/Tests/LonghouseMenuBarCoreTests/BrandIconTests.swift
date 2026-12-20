import AppKit
import Testing
@testable import LonghouseMenuBarCore

@MainActor
@Test func menuStencilFillsTheBitmapAndOnlyTheBadgeNeedsColor() throws {
    let url = try #require(LonghouseResourceLocator.url(forResource: "LonghouseMenuIcon", withExtension: "png"))
    let data = try Data(contentsOf: url)
    let bitmap = try #require(NSBitmapImageRep(data: data))
    #expect(bitmap.pixelsWide == 36)
    #expect(bitmap.pixelsHigh == 36)
    for edge in [0, 35] {
        #expect((0..<36).contains { (bitmap.colorAt(x: $0, y: edge)?.alphaComponent ?? 0) > 0 })
        #expect((0..<36).contains { (bitmap.colorAt(x: edge, y: $0)?.alphaComponent ?? 0) > 0 })
    }
    #expect(MenuBarBrandIcon.image().isTemplate)
    #expect(MenuBarBrandIcon.image().size == NSSize(width: 18, height: 18))
    #expect(!MenuBarBrandIcon.image(attentionColor: .systemRed).isTemplate)
}
