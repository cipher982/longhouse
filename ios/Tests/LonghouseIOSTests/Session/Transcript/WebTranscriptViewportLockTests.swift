import Foundation
import UIKit
import WebKit
import XCTest

@testable import Longhouse

/// The reader's viewport holds still while the transcript changes, measured on
/// the native scroll view in the simulator's own WebKit (L2 of
/// scripts/qa/ios-transcript-stability/scenarios.ts).
@MainActor
final class WebTranscriptViewportLockTests: XCTestCase, WKNavigationDelegate {
    private var window: UIWindow!
    private var webView: TranscriptWebView!
    private var finished = false

    private func open() async throws {
        window = UIWindow(frame: CGRect(x: 0, y: 0, width: 390, height: 700))
        webView = TranscriptWebView(frame: CGRect(x: 0, y: 0, width: 390, height: 640))
        webView.scrollView.contentInsetAdjustmentBehavior = .never
        window.addSubview(webView)
        webView.navigationDelegate = self
        window.makeKeyAndVisible()
        finished = false
        webView.loadHTMLString(WebTranscriptView.documentHTMLForTesting, baseURL: nil)
        for _ in 0..<600 where !finished { try await Task.sleep(nanoseconds: 50_000_000) }
        _ = try await webView.evaluateJavaScript(Self.helpers)
    }

    private func shut() {
        webView.removeFromSuperview(); window.isHidden = true; webView = nil; window = nil
    }

    func webView(_ webView: WKWebView, didFinish navigation: WKNavigation!) { finished = true }

    private static let helpers = """
    window.X = (function () {
      var seq = 0;
      function body(tag, n) { var o = ''; for (var i = 0; i < n; i++) o += 'Paragraph ' + tag + '-' + i + ' the quick brown fox jumps over the lazy dog while the build runs.\\n\\n'; return o; }
      var api = {
        row: function (id, n) { return { id: id, kind: 'message', role: 'assistant', body: 'TOK_' + id + '_\\n\\n' + body(id, n) }; },
        rows: function (from, to, n, pre) { var o = []; for (var i = from; i < to; i++) o.push(api.row((pre || 'r') + i, n)); return o; },
        render: function (items, stick, place) { seq++; var s = JSON.stringify({ errorMessage: null, items: items }); window.renderTranscript(btoa(unescape(encodeURIComponent(s))), stick, seq, 'snapshot', place || null); },
        el: function (tok) { return [].slice.call(document.getElementById('root').children).find(function (e) { return e.textContent.indexOf('TOK_' + tok + '_') >= 0; }); },
        top: function (tok) { var e = api.el(tok); return e ? e.getBoundingClientRect().top : null; },
        docY: function (tok) { var e = api.el(tok); return e ? e.getBoundingClientRect().top + window.scrollY : null; },
        go: function (tok, at) { window.setStickToBottom(false); window.scrollTo(0, api.docY(tok) - at); }
      };
      return api;
    })(); 1
    """

    private func js(_ s: String) async throws -> Any? { try await webView.evaluateJavaScript(s + "; 1") }
    private func num(_ s: String) async throws -> Double { ((try await webView.evaluateJavaScript(s)) as? NSNumber)?.doubleValue ?? .nan }
    private func frames(_ n: Int = 4) async throws { for _ in 0..<n { try await Task.sleep(nanoseconds: 60_000_000) } }

    /// The page corrects its scroll synchronously, but WebKit hands that
    /// position to the native scroll view asynchronously; on a stalled runner
    /// the native offset lagged by the whole correction (8,580 pt). Wait for
    /// the two to agree before reading the native offset. A real double move
    /// still fails: it moves `window.scrollY` too.
    private func nativeOffsetSettles() async throws {
        var agreed = 0
        for _ in 0..<100 {
            let page = try await num("window.scrollY")
            if abs(page - Double(webView.scrollView.contentOffset.y)) < 0.5 {
                agreed += 1
                if agreed >= 2 { return }
            } else {
                agreed = 0
            }
            try await Task.sleep(nanoseconds: 50_000_000)
        }
    }

    private func place(_ token: String, at: Int) async throws {
        _ = try await js("X.go('\(token)', \(at))")
        try await frames()
    }

    /// WebKit anchors scrolling by itself since iOS 27; beside the page's own
    /// correction it moved the reader by every change twice (8,200 pt for one
    /// page of history). One owner, whatever arrives.
    func testTheRowBeingReadDoesNotMove() async throws {
        let scenarios: [(String, String, Int, String)] = [
            ("older history", "r30", 200, "X.render(X.rows(-30,60,4), false)"),
            ("older history at the very top", "r0", 12, "X.render(X.rows(-30,60,4), false)"),
            ("three updates in one frame", "r30", 200, "X.render(X.rows(-10,60,4), false);X.render(X.rows(-20,60,4), false);X.render(X.rows(-30,60,4), false)"),
            ("a row above grows", "r30", 200, "var a=X.rows(0,60,4); a[10]=X.row('r10',30); X.render(a,false)"),
            ("a row above shrinks", "r30", 200, "var a=X.rows(0,60,4); a[10]=X.row('r10',1); X.render(a,false)"),
            ("rows above are dropped", "r30", 200, "X.render(X.rows(8,60,4), false)"),
            ("rows arrive below", "r30", 200, "X.render(X.rows(0,70,4), false)"),
            ("layout grows above without a render", "r30", 200, "X.el('r10').insertAdjacentHTML('beforeend','<div style=\"height:500px\"></div>')"),
            ("rows above get new ids", "r30", 200, "var a=X.rows(0,60,4); for (var i=15;i<29;i++) a[i]=X.row('z'+i,6); X.render(a,false)"),
            ("the row itself is rebuilt under older history", "r30", 0, "var a=X.rows(-30,60,4); a[60].body += 'x'; X.render(a,false)"),
        ]
        // One document: a new web view takes over a second to start. Emptying it drops every row the last scenario left.
        try await open()
        defer { shut() }
        for (name, token, at, script) in scenarios {
            _ = try await js("X.render([], true); X.render(X.rows(0,60,4), true)")
            try await frames()
            try await place(token, at: at)
            let before = try await num("X.top('\(token)')")
            _ = try await js(script)
            try await frames(6)
            try await nativeOffsetSettles()
            let onScreen = try await num("X.docY('\(token)')") - Double(webView.scrollView.contentOffset.y)
            XCTAssertEqual(onScreen, before, accuracy: 2, name)
        }
    }

    /// Nothing is drawn while the page is moving under the reader; it is drawn
    /// once the page rests. A status-bar tap is the one motion a test can start.
    func testUpdatesWaitForTheReaderToStopMoving() async throws {
        try await open()
        defer { shut() }
        let coordinator = WebTranscriptView.Coordinator()
        coordinator.webView = webView
        coordinator.adoptDocument(serverURL: "https://example.longhouse.ai", loaded: true)
        defer { coordinator.prepareForReuse() }
        func send(_ count: Int) {
            let inputs = (0..<count).map { index in
                SubmittedInput(
                    id: "input-\(index)", clientRequestId: "input-\(index)", text: "message \(index)",
                    intent: "auto", phase: .failed, serverInputId: nil, lastError: nil, createdAt: Date()
                )
            }
            coordinator.send(
                WebTranscriptView.preparedPayload(
                    projectionItems: [], submittedInputs: inputs, errorMessage: nil, contentRevision: UInt64(count)
                ),
                to: webView, diagnosticsEnabled: false, onNearTop: nil, onNeedsMoreHistory: nil,
                onDiagnostics: nil, onLifecycle: nil, onFrameFailed: nil, onFrameRendered: nil
            )
        }
        func rows() async throws -> Double { try await num("document.querySelectorAll('#root > .submitted').length") }
        send(3)
        try await frames(8)
        let shown = try await rows()
        XCTAssertEqual(shown, 3)
        XCTAssertTrue(coordinator.scrollViewShouldScrollToTop(webView.scrollView))
        send(5)
        try await frames(8)
        let held = try await rows()
        XCTAssertEqual(held, 3, "drawn while the page was moving")
        coordinator.scrollViewDidScrollToTop(webView.scrollView)
        try await frames(8)
        let released = try await rows()
        XCTAssertEqual(released, 5, "not drawn once the page rested")
    }

    /// WebKit kills a background content process; the reload must not lose the place.
    func testAReloadedDocumentOpensWhereTheReaderWas() async throws {
        try await open()
        defer { shut() }
        _ = try await js("X.render(X.rows(0,60,4), true)")
        try await frames()
        try await place("r30", at: -40)
        let before = try await num("X.top('r30')")
        let json = (try await webView.evaluateJavaScript("JSON.stringify(window.readingPlace())")) as? String ?? "null"
        finished = false
        webView.loadHTMLString(WebTranscriptView.documentHTMLForTesting, baseURL: nil)
        for _ in 0..<600 where !finished { try await Task.sleep(nanoseconds: 50_000_000) }
        _ = try await webView.evaluateJavaScript(Self.helpers)
        _ = try await js("X.render(X.rows(0,60,4), false, \(json))")
        try await frames(6)
        try await nativeOffsetSettles()
        let after = try await num("X.docY('r30')") - Double(webView.scrollView.contentOffset.y)
        XCTAssertEqual(after, before, accuracy: 2)
    }
}
