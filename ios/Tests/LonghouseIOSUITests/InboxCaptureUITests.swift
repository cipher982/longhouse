import XCTest

/// The timeline (the inbox) over its gallery fixture: every kind of session row.
@MainActor
final class TimelineUITests: FixtureUITestCase {
    private func capture(_ app: XCUIApplication, name: String) {
        let shot = XCTAttachment(screenshot: app.screenshot())
        shot.name = name
        shot.lifetime = .keepAlways
        add(shot)
    }

    func testSwipeRevealsDone() {
        let app = FixtureApp.open(FixtureApp.Fixture(environment: ["LONGHOUSE_UI_TEST_INBOX_GALLERY_FIXTURE": "1"], appearance: "dark"))
        let row = app.buttons.matching(NSPredicate(format: "label CONTAINS %@", "Evaluate candidate")).firstMatch
        XCTAssertTrue(row.waitToExist(timeout: 10))
        let done = app.buttons["timeline-row-done-button"]
        XCTAssertFalse(done.exists)
        capture(app, name: "timeline-dark")
        row.swipeLeft()
        XCTAssertTrue(done.waitToExist(timeout: 5))
        capture(app, name: "timeline-swipe")
        done.tap()
        let undo = app.buttons["timeline-done-undo-button"]
        XCTAssertTrue(undo.waitToExist(timeout: 3))
        let unread = app.buttons.matching(NSPredicate(format: "label CONTAINS 'Evaluate candidate' AND label CONTAINS 'unread'")).firstMatch
        XCTAssertFalse(unread.exists)
        capture(app, name: "timeline-history")
        undo.tap()
        XCTAssertTrue(unread.waitToExist(timeout: 5))
    }

    func testOpenSecondSearchResult() {
        let app = FixtureApp.open(FixtureApp.Fixture(environment: ["LONGHOUSE_UI_TEST_INBOX_GALLERY_FIXTURE": "1"]))
        let search = app.searchFields.firstMatch
        XCTAssertTrue(search.waitToExist(timeout: 10))
        search.tap()
        search.typeText("registry cleanup\n")
        let second = app.buttons.matching(NSPredicate(format: "label CONTAINS 'Managed CLI registry cleanup'")).firstMatch
        XCTAssertTrue(second.waitToExist(timeout: 5))
        capture(app, name: "timeline-search")
        second.tap()
        XCTAssertTrue(app.staticTexts["search-2"].waitToExist(timeout: 5))
    }

    func testALinkOpensItsSessionWhileAnotherIsOpen() {
        let app = FixtureApp.open(FixtureApp.Fixture(environment: ["LONGHOUSE_UI_TEST_INBOX_GALLERY_FIXTURE": "1"]))
        for session in ["first-linked", "second-linked"] {
            app.open(URL(string: "ai.longhouse.ios://session/\(session)")!)
            XCTAssertTrue(app.staticTexts[session].waitToExist(timeout: 10), "\(session) did not open")
        }
    }

    /// The timeline lists the gallery's sessions and keeps them through a scroll.
    func testTimelineListsSessionsAndScrolls() {
        let app = FixtureApp.open(FixtureApp.Fixture(environment: ["LONGHOUSE_UI_TEST_INBOX_GALLERY_FIXTURE": "1"]))
        XCTAssertTrue(app.navigationBars["Timeline"].waitToExist(timeout: 20))
        let rows = app.descendants(matching: .any).matching(identifier: "timeline-session-row")
        XCTAssertTrue(rows.firstMatch.waitToExist(timeout: 10), "the timeline rendered no session rows")
        XCTAssertGreaterThan(rows.count, 3, "the gallery fixture has more sessions than this")
        capture(app, name: "timeline-light")
        app.collectionViews["timeline-list"].swipeUp()
        XCTAssertTrue(rows.firstMatch.waitToExist(timeout: 5), "the timeline lost its rows after a scroll")
    }
}

/// Frames of the inbox gallery fixture for before/after visual comparison
/// (`make ios-ui-shot TEST=InboxCaptureUITests/<test>`). Skipped by the smoke plan method
/// by method (a class-level skip would also swallow an explicit -only-testing selection):
/// they capture, they do not gate.
@MainActor
final class InboxCaptureUITests: XCTestCase {
    override func setUpWithError() throws {
        continueAfterFailure = false
    }

    func testCaptureInboxGalleryLight() {
        capture(appearance: "light")
    }

    func testCaptureInboxGalleryDark() {
        capture(appearance: "dark")
    }

    /// The timeline fires scrolling with their rows (live counters, so the
    /// working rows flare and spark). Record the simulator while it runs:
    /// the fires must stay on their rows through drags and momentum.
    func testCaptureHearthScroll() {
        let app = XCUIApplication()
        app.launchEnvironment["LONGHOUSE_UI_TEST_INBOX_GALLERY_FIXTURE"] = "1"
        app.launchEnvironment["LONGHOUSE_UI_TEST_HEARTH_LIVE"] = "1"
        app.launchArguments += ["-LONGHOUSE_UI_TEST_APPEARANCE", "dark"]
        app.launch()

        XCTAssertTrue(app.navigationBars["Timeline"].waitToExist(timeout: 10))
        RunLoop.current.run(until: Date().addingTimeInterval(3))
        let list = app.collectionViews["timeline-list"]
        for _ in 0..<2 {
            list.swipeUp(velocity: .slow)
            RunLoop.current.run(until: Date().addingTimeInterval(1.5))
            let shot = XCTAttachment(screenshot: app.screenshot())
            shot.name = "hearth-scrolled"
            shot.lifetime = .keepAlways
            add(shot)
            list.swipeDown(velocity: .fast)
            RunLoop.current.run(until: Date().addingTimeInterval(1.5))
        }
    }

    private func capture(appearance: String) {
        let app = XCUIApplication()
        app.launchEnvironment["LONGHOUSE_UI_TEST_INBOX_GALLERY_FIXTURE"] = "1"
        app.launchArguments += ["-LONGHOUSE_UI_TEST_APPEARANCE", appearance]
        app.launch()

        XCTAssertTrue(app.navigationBars["Timeline"].waitToExist(timeout: 10))
        // Let the list settle past its first layout pass.
        RunLoop.current.run(until: Date().addingTimeInterval(1))
        let shot = XCTAttachment(screenshot: app.screenshot())
        shot.name = "inbox-gallery-\(appearance)"
        shot.lifetime = .keepAlways
        add(shot)
    }
}
