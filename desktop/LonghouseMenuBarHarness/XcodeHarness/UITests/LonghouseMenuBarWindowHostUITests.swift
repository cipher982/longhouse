import XCTest

/// Clicks the real panel in a window host and checks what the buttons did
/// through the action log (`--effect-mode log-only` changes nothing).
final class LonghouseMenuBarWindowHostUITests: XCTestCase {
    override func setUpWithError() throws {
        continueAfterFailure = false
    }

    @MainActor
    func testNotRunningOffersRepairAndDetails() throws {
        let actionLogURL = makeTemporaryFileURL(named: "actions.jsonl")
        defer { try? FileManager.default.removeItem(at: actionLogURL.deletingLastPathComponent()) }

        let app = launchApp(fixture: "not-running", actionLogURL: actionLogURL)
        let window = app.windows.firstMatch
        XCTAssertTrue(window.waitForExistence(timeout: 5), "Window host did not appear")
        XCTAssertTrue(app.staticTexts["Longhouse isn't running"].waitForExistence(timeout: 5))

        let repair = app.buttons[ID.primaryAction]
        XCTAssertTrue(repair.waitForExistence(timeout: 5))
        XCTAssertEqual(repair.label, "Repair")
        repair.tap()
        app.buttons[ID.search].tap()

        let actions = try waitForActionRecords(at: actionLogURL, count: 2)
        XCTAssertEqual(actions.map(\.action), ["repair", "searchHistory"])
        XCTAssertEqual(Set(actions.map(\.title)), ["Longhouse isn't running"])
        attachScreenshot(of: window, named: "not-running")
    }

    @MainActor
    func testSetupOffersConnectAndSearch() throws {
        let actionLogURL = makeTemporaryFileURL(named: "actions.jsonl")
        defer { try? FileManager.default.removeItem(at: actionLogURL.deletingLastPathComponent()) }

        let app = launchApp(fixture: "setup-required", actionLogURL: actionLogURL)
        let window = app.windows.firstMatch
        XCTAssertTrue(window.waitForExistence(timeout: 5))
        XCTAssertTrue(app.staticTexts["Not connected yet"].waitForExistence(timeout: 5))

        app.buttons[ID.primaryAction].tap()
        app.buttons[ID.secondaryAction].tap()

        let actions = try waitForActionRecords(at: actionLogURL, count: 2)
        XCTAssertEqual(actions.map(\.action), ["connect", "searchHistory"])
        XCTAssertFalse(app.buttons[ID.search].exists, "Search shows once, inside the setup card")
        attachScreenshot(of: window, named: "setup-required")
    }

    @MainActor
    func testHealthyShowsFactsAndOpensLonghouse() throws {
        let actionLogURL = makeTemporaryFileURL(named: "actions.jsonl")
        defer { try? FileManager.default.removeItem(at: actionLogURL.deletingLastPathComponent()) }

        let app = launchApp(fixture: "healthy", actionLogURL: actionLogURL)
        let window = app.windows.firstMatch
        XCTAssertTrue(window.waitForExistence(timeout: 5))
        XCTAssertTrue(app.staticTexts["Syncing"].waitForExistence(timeout: 5))
        XCTAssertFalse(app.buttons[ID.primaryAction].exists, "A healthy Mac has nothing to fix")
        XCTAssertLessThanOrEqual(window.frame.height, 400, "A healthy panel stays small")

        app.buttons[ID.openLonghouse].tap()
        let actions = try waitForActionRecords(at: actionLogURL, count: 1)
        XCTAssertEqual(actions.map(\.action), ["openLonghouse"])
        attachScreenshot(of: window, named: "healthy")
    }

    // MARK: Helpers

    @MainActor
    private func launchApp(fixture: String, actionLogURL: URL) -> XCUIApplication {
        let app = XCUIApplication()
        app.launchArguments = [
            "-ApplePersistenceIgnoreState", "YES",
            "--input", fixtureURL(named: fixture).path,
            "--effect-mode", "log-only",
            "--action-log", actionLogURL.path,
        ]
        app.launch()
        app.activate()
        return app
    }

    private func attachScreenshot(of window: XCUIElement, named name: String) {
        let attachment = XCTAttachment(screenshot: window.screenshot())
        attachment.name = name
        attachment.lifetime = .keepAlways
        add(attachment)
    }

    private func fixtureURL(named name: String) -> URL {
        URL(fileURLWithPath: #filePath)
            .deletingLastPathComponent()
            .deletingLastPathComponent()
            .appendingPathComponent("../Fixtures/\(name).json")
            .standardizedFileURL
    }

    private func makeTemporaryFileURL(named name: String) -> URL {
        let directory = URL(fileURLWithPath: NSTemporaryDirectory())
            .appendingPathComponent("longhouse-menubar-xcuitests", isDirectory: true)
            .appendingPathComponent(UUID().uuidString, isDirectory: true)
        try? FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
        return directory.appendingPathComponent(name)
    }

    private func waitForActionRecords(at logURL: URL, count: Int, timeout: TimeInterval = 5) throws -> [ActionRecord] {
        let deadline = Date().addingTimeInterval(timeout)
        while Date() < deadline {
            if let text = try? String(contentsOf: logURL, encoding: .utf8) {
                let lines = text.split(whereSeparator: \.isNewline).map(String.init).filter { !$0.isEmpty }
                if lines.count >= count {
                    return try lines.prefix(count).map(ActionRecord.init(jsonLine:))
                }
            }
            RunLoop.current.run(until: Date().addingTimeInterval(0.1))
        }
        XCTFail("Timed out waiting for \(count) action log records at \(logURL.path)")
        return []
    }
}

private struct ActionRecord: Decodable {
    let action: String
    let title: String

    init(jsonLine: String) throws {
        self = try JSONDecoder().decode(ActionRecord.self, from: Data(jsonLine.utf8))
    }
}

/// Mirrors `ControlCenterAccessibilityID` in LonghouseMenuBarCore.
private enum ID {
    static let primaryAction = "Longhouse.Card.PrimaryAction"
    static let secondaryAction = "Longhouse.Card.SecondaryAction"
    static let search = "Longhouse.Search"
    static let openLonghouse = "Longhouse.OpenLonghouse"
}
