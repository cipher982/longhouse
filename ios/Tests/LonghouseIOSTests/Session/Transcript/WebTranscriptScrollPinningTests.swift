import Foundation
import UIKit
import WebKit
import XCTest

@testable import Longhouse

/// Behavioural regression tests for transcript scroll pinning.
///
/// These drive the real transcript document in a real WKWebView and assert on
/// its native UIScrollView. The regression was a frozen native contentOffset,
/// so DOM-only scrollY assertions are not an adequate guard.
@MainActor
final class WebTranscriptScrollPinningTests: XCTestCase, WKNavigationDelegate {
    private var window: UIWindow!
    private var webView: TranscriptWebView!
    private var nativeViewportCoordinator: WebTranscriptView.Coordinator?
    private var documentNavigationFinished = false
    private var documentNavigationError: Error?

    override func setUp() async throws {
        window = UIWindow(frame: CGRect(x: 0, y: 0, width: 320, height: 640))
        webView = TranscriptWebView(frame: CGRect(x: 0, y: 0, width: 320, height: 400))
        webView.scrollView.contentInsetAdjustmentBehavior = .never
        window.addSubview(webView)
        webView.navigationDelegate = self
        window.makeKeyAndVisible()
        try await loadTranscriptDocument()
    }

    override func tearDown() async throws {
        nativeViewportCoordinator = nil
        webView.navigationDelegate = nil
        webView.removeFromSuperview()
        webView = nil
        window.isHidden = true
        window = nil
    }

    func webView(_ webView: WKWebView, didFinish navigation: WKNavigation!) {
        guard self.webView === webView else { return }
        documentNavigationFinished = true
    }

    func webView(_ webView: WKWebView, didFail navigation: WKNavigation!, withError error: Error) {
        recordNavigationFailure(error, for: webView)
    }

    func webView(
        _ webView: WKWebView,
        didFailProvisionalNavigation navigation: WKNavigation!,
        withError error: Error
    ) {
        recordNavigationFailure(error, for: webView)
    }

    private func recordNavigationFailure(_ error: Error, for webView: WKWebView) {
        guard self.webView === webView else { return }
        documentNavigationError = error
        documentNavigationFinished = true
    }

    /// Recreate the exact native failure state: the viewport has shrunk but
    /// UIScrollView still holds the old bottom offset. The DOM resize hook must
    /// move the native scroll view to its new maximum.
    func testViewportResizeRepinsFrozenNativeContentOffset() async throws {
        try await render(rowCount: 40, stick: true)
        try await assertNativePinnedToBottom("initial render")
        let oldBottom = webView.scrollView.contentOffset.y

        try await resizeViewport(height: 240)
        webView.scrollView.setContentOffset(CGPoint(x: 0, y: oldBottom), animated: false)
        XCTAssertGreaterThan(nativeMaxScrollOffset() - oldBottom, 100, "the forced offset must reproduce hidden tail rows")

        _ = try await evaluate("window.dispatchEvent(new Event('resize')); 1")
        try await assertNativePinnedToBottom("after the viewport resize event")
    }

    /// Content can grow without a render when media resolves. ResizeObserver
    /// owns that path and must reconcile the native offset as root grows.
    func testContentResizeRepinsNativeContentOffset() async throws {
        try await render(rowCount: 40, stick: true)
        try await assertNativePinnedToBottom("initial render")
        let oldBottom = webView.scrollView.contentOffset.y

        _ = try await evaluate(
            "document.getElementById('root').insertAdjacentHTML('beforeend', '<div id=delayed-growth style=\"height:240px\"></div>'); 1"
        )
        try await waitUntil("content size grows") {
            self.nativeMaxScrollOffset() - oldBottom > 150
        }
        try await assertNativePinnedToBottom("after root content grew")
    }

    /// Every sideways scroller WebKit composites is a native UIScrollView the
    /// main thread pays for on each frame, so their number must follow the
    /// viewport and not the length of the chat (sideScrollers.ts).
    func testOnlyCodeNearTheViewportHasANativeScrollView() async throws {
        let line = String(repeating: "a_very_long_name_that_overflows ", count: 8)
        try await render(rowCount: 300, stick: true, content: { "Row \($0)\n\n```\n\(line)\n```" })
        try await waitUntil("code at the bottom scrolls sideways") { self.sideScrollers().count > 0 }
        XCTAssertLessThan(sideScrollers().count, 40)

        try await setStickToBottom(false)
        webView.scrollView.setContentOffset(.zero, animated: false)
        try await waitUntil("code at the top scrolls sideways") {
            self.sideScrollers().contains { scroller in
                scroller.contentSize.width > scroller.bounds.width
                    && self.webView.bounds.intersects(scroller.convert(scroller.bounds, to: self.webView))
            }
        }
        XCTAssertLessThan(sideScrollers().count, 40)
    }

    private func sideScrollers() -> [UIScrollView] {
        func all(_ view: UIView) -> [UIScrollView] {
            view.subviews.flatMap { (($0 as? UIScrollView).map { [$0] } ?? []) + all($0) }
        }
        return all(webView.scrollView)
    }

    /// A retained append can update WebKit's native content size after the
    /// JavaScript frame callback. Native observation must still clamp a sticky
    /// scroll view when the DOM deliberately does not do that work.
    func testRetainedAppendRepinsNativeContentOffset() async throws {
        attachNativeViewportHook()
        try await render(rowCount: 40, stick: true, mode: "retained")
        try await assertNativePinnedToBottom("initial render")
        let oldBottom = webView.scrollView.contentOffset.y

        // Keep native stickiness true, but tell the DOM not to re-pin. The
        // second payload reuses all 40 existing roots and appends one row.
        try await render(rowCount: 41, stick: false, mode: "retained", sequence: 2)
        try await waitUntil("native content size grows") {
            self.nativeMaxScrollOffset() > oldBottom
        }
        try await assertNativePinnedToBottom("after native content size grew")
    }

    func testRetainedAppendKeepsDOMAndNativeScrollPositionsAligned() async throws {
        attachNativeViewportHook()
        try await render(rowCount: 40, stick: true, mode: "retained")
        try await render(rowCount: 41, stick: true, mode: "retained", sequence: 2)
        try await assertNativePinnedToBottom("after retained append")
        let domOffset = try await number("window.scrollY")
        let domMaximum = try await number("Math.max(0, document.documentElement.scrollHeight - window.innerHeight)")
        XCTAssertEqual(domOffset, domMaximum, accuracy: 1)
        XCTAssertEqual(domOffset, Double(webView.scrollView.contentOffset.y), accuracy: 1)
    }

    /// Re-pinning must not fight a user who deliberately scrolled up. Native
    /// owns that intent; a viewport change must not silently re-stick.
    func testUnpinnedTranscriptIsNotRepinnedByAViewportChange() async throws {
        let coordinator = attachNativeViewportHook()
        try await render(rowCount: 40, stick: true)
        try await setStickToBottom(false)

        // Record the same intent natively that a real drag toward older messages
        // does, so the native re-pin is under test here too, then assert the
        // intent actually landed. finishUserScroll infers it from where the drag
        // started and ended, and an assertion further down cannot tell "the fix
        // re-pinned a session it should not have" apart from "the fixture never
        // became unpinned in the first place".
        coordinator.scrollViewWillBeginDragging(webView.scrollView)
        webView.scrollView.setContentOffset(.zero, animated: false)
        // Mutating UIScrollView directly does not update the document's scrollY.
        // A real drag updates both sides through WebKit's scroll bridge; without
        // mirroring that event here, WebKit restores its still-bottom DOM offset
        // on the next viewport change and hides the native behavior under test.
        _ = try await evaluate("window.scrollTo(0, 0); 1")
        try await settle()
        coordinator.scrollViewDidEndDragging(webView.scrollView, willDecelerate: false)
        try await settle()
        XCTAssertFalse(
            coordinator.isStickingToBottomForTesting,
            "precondition: the simulated drag must have cleared the native stick-to-bottom intent"
        )
        XCTAssertEqual(
            webView.scrollView.contentOffset.y,
            0,
            accuracy: 1,
            "precondition: the simulated drag must leave native content at the requested older-message position"
        )
        let domOffset = try await number("window.scrollY")
        XCTAssertEqual(
            domOffset,
            0,
            accuracy: 1,
            "precondition: the simulated drag must update the document scroll position too"
        )

        try await resizeViewport(height: 240)
        try await settle()

        XCTAssertEqual(
            webView.scrollView.contentOffset.y,
            0,
            accuracy: 1,
            "A viewport change must not re-pin a deliberately scrolled-up transcript"
        )
    }

    /// Cheap guard against a JavaScript error in the transcript document —
    /// a syntax or TypeError in that 700-line string literal fails silently in
    /// production, because Swift cannot validate it at build time.
    func testRenderTranscriptCompletesWithoutJavaScriptError() async throws {
        let metrics = try await render(rowCount: 8, stick: true)
        XCTAssertNotNil(metrics["dom_ms"], "renderTranscript must return its timing metrics")
        let rows = try await number("document.querySelectorAll('#root > *').length")
        XCTAssertEqual(rows, 8, accuracy: 0, "Every payload row must reach the DOM")
    }

    /// A compact grouped tail can be slightly taller than the viewport while
    /// still leaving older history inaccessible. The native geometry callback
    /// must request another page before the user has to discover that dead end.
    func testNearlyScrollableTailRequestsOlderHistory() async throws {
        let coordinator = attachNativeViewportHook()
        var fillRequests = 0
        coordinator.setNeedsMoreHistoryHandlerForTesting { fillRequests += 1 }

        try await render(rowCount: 1, stick: true)
        let initialRequests = fillRequests

        _ = try await evaluate("document.getElementById('root').style.height = '450px'; 1")
        try await waitUntil("native content becomes slightly taller than the viewport") {
            self.nativeMaxScrollOffset() > 20
        }
        coordinator.contentSizeDidChange(on: webView)
        try await waitUntil("compact tail requests older history") {
            fillRequests > initialRequests
        }
    }

    /// The production trigger, not a synthetic one.
    ///
    /// `testViewportResizeRepinsFrozenNativeContentOffset` hand-dispatches a
    /// `resize` event, so it proves the DOM handler while assuming WebKit
    /// delivers that event on a native frame change. This asserts the native
    /// path instead: the DOM is explicitly told NOT to stick, so the only thing
    /// that can land the scroll view on the last row is `layoutSubviews`.
    ///
    func testNativeFrameChangeAloneRepinsWithoutTheDOMResizeHandler() async throws {
        attachNativeViewportHook()

        try await render(rowCount: 40, stick: true)
        try await assertNativePinnedToBottom("initial render")
        try await setStickToBottom(false)

        // Shrink, as the control card growing or the keyboard appearing does.
        try await resizeNativeFrameOnly(height: 240)
        try await assertNativePinnedToBottom("after the frame shrank")

        // Grow back, as dismissing the keyboard does. This is the direction that
        // left an unpainted band the height of whatever went away.
        try await resizeNativeFrameOnly(height: 400)
        try await assertNativePinnedToBottom("after the frame grew back")
    }

    /// Reopening a session paints the cached rows, then the fresh tail brings
    /// the reply that arrived while the reader was away. The view updates in
    /// this order (`updateUIView`): the facts land while the cached rows are
    /// still on screen, and the reply renders after them. The reader opens at
    /// the message they sent, not at the end of the reply.
    func testReplyThatArrivedWhileAwayOpensAtItsTurnStart() async throws {
        let sessionId = "return-\(UUID().uuidString)"
        defer { ReadingMemoryStore.shared.forget(sessionId: sessionId) }
        let sentAt = "2026-05-02T20:10:00Z"
        let seen = try XCTUnwrap(ISO8601DateFormatter().date(from: sentAt)).timeIntervalSince1970 * 1000
        ReadingMemoryStore.shared.remember(
            sessionId: sessionId,
            json: "{\"atBottom\":true,\"seenThrough\":\(Int(seen)),\"rowId\":null,\"rowOffset\":0}"
        )
        var cached = (1...12).map { index in
            projectionItem(makeAssistantEvent(id: index, content: "Earlier reply \(index) with enough text to wrap over several lines and overflow the viewport."), sessionId)
        }
        cached.append(projectionItem(makeAssistantEvent(id: 20, role: "user", content: "SENT_TOKEN", timestamp: sentAt), sessionId))
        let reply = Array(repeating: "A paragraph of the unread reply.", count: 40).joined(separator: "\n\n")
        let fresh = cached + [
            projectionItem(makeAssistantEvent(id: 21, content: reply, timestamp: "2026-05-02T20:12:00Z"), sessionId)
        ]

        let coordinator = attachNativeViewportHook()
        coordinator.isLoaded = true
        update(coordinator, sessionId: sessionId, items: cached, revision: 1, factsLoaded: false)
        try await waitForRows(13)
        try await assertNativePinnedToBottom("cached rows")

        update(coordinator, sessionId: sessionId, items: fresh, revision: 2, factsLoaded: true)
        try await waitForRows(14)
        try await settle()
        let top = try await number(
            "[...document.querySelectorAll('.row.message.user')].find(n => n.textContent.includes('SENT_TOKEN')).getBoundingClientRect().top"
        )
        XCTAssertEqual(top, 12, accuracy: 2, "the reader must open at the message that started the unread turn")
        XCTAssertFalse(coordinator.isStickingToBottomForTesting)
    }

    /// The calls `updateUIView` makes, in its order.
    private func update(
        _ coordinator: WebTranscriptView.Coordinator,
        sessionId: String,
        items: [SessionProjectionItem],
        revision: UInt64,
        factsLoaded: Bool
    ) {
        coordinator.configureReadingSession(
            sessionId: sessionId,
            unread: false,
            activityState: "quiescent",
            activeCallCount: 0,
            factsLoaded: factsLoaded,
            contentRevision: revision
        )
        coordinator.applyLateReturnContextIfNeeded(to: webView)
        coordinator.send(
            contentIdentity: .init(serverURL: "", revision: revision, transcriptReadThrough: nil, retryRevision: 0),
            preparationInput: .init(
                serverURL: nil, projectionItems: items, subagents: [], submittedInputs: [], errorMessage: nil,
                contentRevision: revision, transcriptReadThrough: nil, retryRevision: 0,
                sourceRevision: nil, sourceOperation: nil
            ),
            to: webView,
            diagnosticsEnabled: false,
            onNearTop: nil, onNeedsMoreHistory: nil, onDiagnostics: nil,
            onLifecycle: nil, onFrameFailed: nil, onFrameRendered: nil
        )
    }

    private func waitForRows(_ count: Int) async throws {
        let deadline = ContinuousClock().now.advanced(by: Self.webKitCeiling)
        while ContinuousClock().now < deadline {
            if try await number("document.querySelectorAll('.row.message').length") == Double(count) { return }
            try await Task.sleep(for: .milliseconds(50))
        }
        XCTFail("Timed out waiting for \(count) message rows")
    }

    private func projectionItem(_ event: SessionEvent, _ sessionId: String) -> SessionProjectionItem {
        SessionProjectionItem(
            kind: "event", sessionId: sessionId, timestamp: event.timestamp, event: event,
            continuedFromSessionId: nil, continuationKind: nil, originLabel: nil,
            parentOriginLabel: nil, parentContinuationKind: nil, branchedFromEventId: nil
        )
    }

    /// Wire the production `layoutSubviews` hook to a real coordinator.
    @discardableResult
    private func attachNativeViewportHook() -> WebTranscriptView.Coordinator {
        let coordinator = WebTranscriptView.Coordinator()
        coordinator.webView = webView
        coordinator.observeContentSize(on: webView)
        webView.onViewportHeightChange = { [weak webView] previous, height in
            guard let webView else { return }
            coordinator.viewportHeightDidChange(from: previous, to: height, on: webView)
        }
        nativeViewportCoordinator = coordinator
        return coordinator
    }

    /// Change only the native frame: no `dispatchEvent`, no JS at all.
    private func resizeNativeFrameOnly(height: CGFloat) async throws {
        webView.frame = CGRect(x: 0, y: 0, width: webView.frame.width, height: height)
        webView.layoutIfNeeded()
        window.layoutIfNeeded()
        try await settle()
    }

    // MARK: - Harness

    private func loadTranscriptDocument() async throws {
        documentNavigationFinished = false
        documentNavigationError = nil
        guard webView.loadHTMLString(WebTranscriptView.documentHTMLForTesting, baseURL: nil) != nil else {
            throw NSError(
                domain: "WebTranscriptScrollPinningTests",
                code: 1,
                userInfo: [NSLocalizedDescriptionKey: "WebKit did not start loading the transcript document."]
            )
        }
        let clock = ContinuousClock()
        let deadline = clock.now.advanced(by: Self.webKitCeiling)
        while !documentNavigationFinished && clock.now < deadline {
            try await Task.sleep(nanoseconds: 50_000_000)
        }
        if let documentNavigationError {
            throw documentNavigationError
        }
        guard documentNavigationFinished else {
            throw NSError(
                domain: "WebTranscriptScrollPinningTests",
                code: 2,
                userInfo: [NSLocalizedDescriptionKey: "Timed out waiting for the transcript navigation to finish."]
            )
        }
        let ready = try await webView.evaluateJavaScript("typeof window.renderTranscript === 'function'")
        guard (ready as? Bool) == true else {
            throw NSError(
                domain: "WebTranscriptScrollPinningTests",
                code: 3,
                userInfo: [NSLocalizedDescriptionKey: "The loaded transcript document lacks window.renderTranscript."]
            )
        }
    }

    @discardableResult
    private func render(
        rowCount: Int,
        stick: Bool,
        mode: String = "snapshot",
        sequence: Int = 1,
        content: ((Int) -> String)? = nil
    ) async throws -> [String: Any] {
        let items: [SessionProjectionItem] = (0..<rowCount).map { index in
            let event = makeAssistantEvent(
                id: index + 1,
                // Long enough that the document overflows any test viewport.
                content: content?(index + 1) ?? "Assistant row \(index + 1) with enough body text to wrap across several lines and give the transcript real height to scroll through."
            )
            return SessionProjectionItem(
                kind: "event", sessionId: "session-1", timestamp: event.timestamp, event: event,
                continuedFromSessionId: nil, continuationKind: nil, originLabel: nil,
                parentOriginLabel: nil, parentContinuationKind: nil, branchedFromEventId: nil
            )
        }
        let payload = WebTranscriptView.preparedPayload(
            projectionItems: items,
            submittedInputs: [],
            errorMessage: nil
        )
        let value = try await evaluate(
            "window.renderTranscript('\(payload.base64)', \(stick ? "true" : "false"), \(sequence), '\(mode)');"
        )
        try await settle()
        return value as? [String: Any] ?? [:]
    }

    private func setStickToBottom(_ stick: Bool) async throws {
        _ = try await evaluate("window.setStickToBottom(\(stick ? "true" : "false")); 1")
    }

    /// Resize the native frame and wait for the web process to actually see it.
    /// The frame change crosses a process boundary, so `window.innerHeight` lags
    /// the assignment; returning early lets the next step render against the
    /// old viewport.
    private func resizeViewport(height: CGFloat) async throws {
        webView.frame = CGRect(x: 0, y: 0, width: webView.frame.width, height: height)
        webView.layoutIfNeeded()
        window.layoutIfNeeded()
        let clock = ContinuousClock()
        let deadline = clock.now.advanced(by: Self.webKitCeiling)
        while clock.now < deadline {
            if abs(try await number("window.innerHeight") - Double(height)) <= 1 { break }
            try await Task.sleep(nanoseconds: 50_000_000)
        }
        try await settle()
    }

    private func assertNativePinnedToBottom(
        _ context: String,
        file: StaticString = #filePath,
        line: UInt = #line
    ) async throws {
        try await waitUntil(context) {
            let maxScroll = self.nativeMaxScrollOffset()
            return maxScroll > 0
                && abs(self.webView.scrollView.contentOffset.y - maxScroll) <= 2
        }
        let offset = webView.scrollView.contentOffset.y
        let maxScroll = nativeMaxScrollOffset()
        XCTAssertGreaterThan(maxScroll, 0, "\(context): document must overflow the viewport for this test to mean anything", file: file, line: line)
        XCTAssertEqual(
            offset,
            maxScroll,
            accuracy: 2,
            "\(context): native scroll view must remain pinned to its last row",
            file: file,
            line: line
        )
    }

    private func nativeMaxScrollOffset() -> CGFloat {
        max(0, webView.scrollView.contentSize.height - webView.scrollView.bounds.height)
    }

    private func waitUntil(
        _ context: String,
        timeout: Duration = WebTranscriptScrollPinningTests.webKitCeiling,
        condition: () -> Bool
    ) async throws {
        let clock = ContinuousClock()
        let deadline = clock.now.advanced(by: timeout)
        while clock.now < deadline {
            if condition() { return }
            try await Task.sleep(for: .milliseconds(50))
        }
        XCTFail("Timed out waiting for \(context)")
    }

    /// Ceiling for anything that waits on WebKit's frame clock or layout.
    ///
    /// Every wait below returns the moment its condition holds, so a generous
    /// ceiling costs nothing on a healthy machine. It only decides how long a
    /// stalled WebKit gets to recover before the test calls it a failure. On a
    /// hosted macOS VM the simulator's GPU process can stop answering for ten
    /// seconds or more before WebKit's watchdog replaces it; requestAnimationFrame
    /// does not fire meanwhile, and the old 10s and 3s ceilings failed
    /// testContentResizeRepinsNativeContentOffset with "frame did not settle"
    /// (run 36604632609). Killing the GPU process for 12s reproduces that failure.
    private static let webKitCeiling: Duration = .seconds(45)
    private static let webKitCeilingMilliseconds = 45_000

    /// Two frames: `scrollToBottom` re-scrolls inside a requestAnimationFrame,
    /// and the resize re-pin schedules one of its own.
    private func settle() async throws {
        try await withCheckedThrowingContinuation { (continuation: CheckedContinuation<Void, Error>) in
            webView.callAsyncJavaScript(
                """
                return await Promise.race([
                    new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(() => resolve(1)))),
                    new Promise((_, reject) => setTimeout(() => reject(new Error("frame did not settle")), \(Self.webKitCeilingMilliseconds)))
                ]);
                """,
                arguments: [:],
                in: nil,
                in: .page
            ) { result in
                continuation.resume(with: result.map { _ in () })
            }
        }
    }

    private func evaluate(_ javaScript: String) async throws -> Any? {
        try await webView.evaluateJavaScript(javaScript)
    }

    private func number(_ expression: String) async throws -> Double {
        let value = try await evaluate("Number(\(expression))")
        return (value as? NSNumber)?.doubleValue ?? .nan
    }

    private func makeAssistantEvent(
        id: Int,
        role: String = "assistant",
        content: String,
        timestamp: String = "2026-05-02T20:00:00Z"
    ) -> SessionEvent {
        SessionEvent(
            id: id,
            role: role,
            contentText: content,
            toolName: nil,
            toolInputJSON: nil,
            toolOutputText: nil,
            toolCallId: nil,
            toolCallState: nil,
            timestamp: timestamp,
            inActiveContext: true,
            isHeadBranch: true,
            inputOrigin: nil
        )
    }
}
