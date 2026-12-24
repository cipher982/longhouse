import Foundation
import XCTest

/// Real-client proof against the disposable loopback Runtime Host-shaped fixture.
///
/// This test runs production SessionView against a disposable loopback HTTP
/// fixture, not a mocked API client or ChatUITestFixtureView. It injects no app
/// state; the real composer selects a synthetic seeded photo through PhotosPicker.
/// The first multipart request records the bytes and drops the acknowledgement;
/// Automatic retry replays the same ID, model, and bytes while the Console turn is
/// active. After process restart, a completed server receipt settles it without
/// a third POST.
@MainActor
final class HTTPOutboxUITests: XCTestCase {
    private static let timeout: TimeInterval = 30

    private struct ProofFailure: Error, CustomStringConvertible {
        let description: String
    }

    private struct FixturePost: Decodable {
        let clientRequestId: String
        let text: String
        let intent: String
        let model: String
        let filename: String
        let mimeType: String
        let attachmentSha256: String
        let attachmentBytes: Int
    }

    private struct FixtureStream: Decodable {
        let number: Int
        let epoch: String
    }

    private struct FixtureTurn: Decodable {
        let turnId: String
        let state: String
    }

    private struct FixtureReceipt: Decodable {
        let clientRequestId: String
        let intent: String
        let status: String
        let disposition: String
        let deliveryStatus: String
        let liveInputId: String
        let turn: FixtureTurn
    }

    private struct FixtureState: Decodable {
        let sessionId: String
        let posts: [FixturePost]
        let receiptEnabled: Bool
        let turnState: String
        let archiveReads: Int
        let receiptRequests: Int
        let servedReceipts: Int
        let lastServedReceipt: FixtureReceipt?
        let streams: [FixtureStream]
        let workspaceReads: [String]
    }

    private struct Configuration {
        let serverURL: URL
        let authToken: String
        let sessionID: String
        let stateURL: URL
        let enableReceiptURL: URL
    }

    override func setUpWithError() throws {
        continueAfterFailure = false
    }

    func testRealHTTPOutboxRetriesSamePhotoOperationAndSurvivesRelaunch() async throws {
        let configuration = try configuration()
        let app = XCUIApplication()
        app.launchEnvironment = [
            // These are the app's actual headless authentication surface. No
            // fixture selector is provided, so production SessionView renders.
            "LONGHOUSE_HEADLESS_SERVER_URL": configuration.serverURL.absoluteString,
            "LONGHOUSE_HEADLESS_AUTH_TOKEN": configuration.authToken,
            "LONGHOUSE_HEADLESS_OPEN_SESSION": configuration.sessionID,
        ]
        defer {
            retainPickerEvidence(in: app)
            app.terminate()
        }

        app.launch()
        let transcript = app.descendants(matching: .any)["session-chat-transcript"]
        XCTAssertTrue(transcript.waitToExist(timeout: Self.timeout), "headless app did not open the real session transcript")

        let composer = app.textViews["session-chat-composer"]
        let actions = app.buttons["session-chat-compose-actions"]
        XCTAssertTrue(composer.waitToExist(timeout: Self.timeout), "real composer did not load")
        XCTAssertTrue(actions.waitToExist(timeout: Self.timeout), "real composer action menu did not load")

        _ = try await waitForState(configuration, timeout: Self.timeout) { $0.archiveReads > 0 }
        let archiveFrame = XCTAttachment(screenshot: app.screenshot())
        archiveFrame.name = "http-outbox-archive-after-thumbnail-failure"
        archiveFrame.lifetime = .keepAlways
        add(archiveFrame)

        // The composer's toolbar names the model, by the machine's row when it lists the id.
        let selectedModel = app.buttons.matching(
            NSPredicate(format: "identifier == %@ AND label BEGINSWITH 'Model ' AND label CONTAINS[c] %@", "session-model-chip", "5.6-luna")
        ).firstMatch
        XCTAssertTrue(
            selectedModel.waitToExist(timeout: Self.timeout),
            "the session's selected model did not hydrate in the composer before sending"
        )
        // Another agent can take the session over from the same button.
        selectedModel.tap()
        let agent = app.buttons["session-agent-menu-item"]
        XCTAssertTrue(agent.waitToExist(timeout: 5), "the session's other agents are not in the model button's menu")
        app.coordinate(withNormalizedOffset: CGVector(dx: 0.5, dy: 0.3)).tap()
        XCTAssertTrue(waitUntilHittable(actions, timeout: 5))
        actions.tap()

        let attach = app.buttons["session-chat-attach"]
        XCTAssertTrue(attach.waitToExist(timeout: 5), "real attachment action is not available")
        XCTAssertTrue(waitUntilHittable(attach, timeout: 5))
        attach.tap()
        try chooseSeededPhoto(in: app)

        let tray = app.descendants(matching: .any)["session-chat-attachment-tray"]
        guard tray.waitToExist(timeout: Self.timeout) else {
            throw ProofFailure(description: "PhotosPicker selection did not reach the production attachment tray")
        }

        let thumbnail = app.buttons["session-chat-attachment-thumb"]
        XCTAssertTrue(thumbnail.waitToExist(timeout: 5))
        thumbnail.tap()
        let done = app.buttons["session-chat-attachment-preview-done"]
        XCTAssertTrue(done.waitToExist(timeout: 5))
        XCTAssertFalse(app.buttons["Remove"].exists)
        let preview = XCTAttachment(screenshot: app.screenshot())
        preview.name = "photo-preview"
        preview.lifetime = .keepAlways
        add(preview)
        done.tap()
        XCTAssertTrue(thumbnail.waitToExist(timeout: 5))

        let message = "HTTP outbox proof \(UUID().uuidString)"
        composer.tap()
        composer.typeText(message)
        let send = app.buttons["session-chat-send"]
        XCTAssertTrue(send.waitToExist(timeout: 5), "real send control did not load")
        send.tap()

        // The first acknowledgement is dropped. Automatic resend can
        // complete before XCTest sees the first POST, so read both attempts
        // from the fixture's ordered log.
        let retryState = try await waitForState(configuration, timeout: Self.timeout) {
            $0.posts.count == 2 && !$0.receiptEnabled && $0.servedReceipts == 0 && $0.turnState == "active"
        }
        XCTAssertEqual(retryState.sessionId, configuration.sessionID)
        let firstPost = try XCTUnwrap(retryState.posts.first)
        XCTAssertEqual(firstPost.text, message)
        XCTAssertEqual(firstPost.intent, "auto")
        // The saved model hydrates the chip. Only a manual choice sends an override.
        XCTAssertEqual(firstPost.model, "")
        XCTAssertGreaterThan(firstPost.attachmentBytes, 0)
        XCTAssertEqual(firstPost.mimeType, "image/jpeg")
        XCTAssertFalse(firstPost.clientRequestId.isEmpty)
        XCTAssertFalse(
            app.descendants(matching: .any)["session-chat-attachment-tray"].exists,
            "ambiguous send must not restore an image thumbnail into the composer"
        )
        let liveWebView = app.webViews.firstMatch
        XCTAssertTrue(
            liveWebView.images["Attached image"].waitToExist(timeout: Self.timeout),
            "the single retained outbox row should show its bounded attachment summary"
        )

        let retrySend = liveWebView.buttons["Retry"]
        let retryPost = try XCTUnwrap(retryState.posts.last)
        XCTAssertEqual(retryPost.clientRequestId, firstPost.clientRequestId)
        XCTAssertEqual(retryPost.text, firstPost.text)
        XCTAssertEqual(retryPost.model, firstPost.model)
        XCTAssertEqual(retryPost.filename, firstPost.filename)
        XCTAssertEqual(retryPost.mimeType, firstPost.mimeType)
        XCTAssertEqual(retryPost.attachmentSha256, firstPost.attachmentSha256)
        XCTAssertEqual(retryPost.attachmentBytes, firstPost.attachmentBytes)
        XCTAssertTrue(
            waitForWebViewText(liveWebView, containing: "Saved by Longhouse", timeout: Self.timeout),
            "the server accepted the retry and its Console turn runs: one tick until the agent holds it; turn progress belongs to the activity dock"
        )
        XCTAssertFalse(retrySend.exists, "active Console work must not offer another send retry")
        XCTAssertFalse(
            app.descendants(matching: .any)["session-chat-attachment-tray"].exists,
            "accepted Console work must keep image bytes in the outbox, not restore them to the composer"
        )
        let activeFrame = XCTAttachment(screenshot: app.screenshot())
        activeFrame.name = "http-outbox-console-active-after-retry"
        activeFrame.lifetime = .keepAlways
        add(activeFrame)


        app.terminate()
        // Do not fabricate a response in the app. This is the fixture's
        // server-owned receipt becoming available after the process boundary.
        try await enableReceipt(configuration)

        app.launch()
        let reopenedTranscript = app.descendants(matching: .any)["session-chat-transcript"]
        XCTAssertTrue(reopenedTranscript.waitToExist(timeout: Self.timeout), "reopened app did not reach the real transcript")
        let reopenedWebView = app.webViews.firstMatch
        XCTAssertTrue(reopenedWebView.waitToExist(timeout: Self.timeout), "reopened normal app did not expose its WebView transcript")
        XCTAssertTrue(
            waitForWebViewText(reopenedWebView, containing: "HTTP fixture ready.", timeout: Self.timeout),
            "reopened normal app did not render the fixture transcript"
        )
        let finalState = try await waitForState(configuration, timeout: Self.timeout) {
            $0.receiptEnabled
                && $0.turnState == "completed"
                && $0.receiptRequests >= 2
                && $0.servedReceipts >= 1
                && $0.posts.count == 2
                && $0.streams.contains(where: { $0.epoch == "proof-epoch-2" })
                && $0.workspaceReads.contains("proof-epoch-2")
        }
        XCTAssertTrue(
            waitForWebViewText(reopenedWebView, containing: "Delivered", timeout: Self.timeout),
            "a completed Console receipt shows the Delivered mark even without a transcript echo"
        )
        XCTAssertFalse(reopenedWebView.buttons["Retry"].exists)
        let reopenedPhoto = reopenedWebView.images["Attached image"]
        XCTAssertTrue(reopenedPhoto.waitToExist(timeout: Self.timeout))
        reopenedPhoto.tap()
        let close = reopenedWebView.buttons["Close image"]
        XCTAssertTrue(close.waitToExist(timeout: Self.timeout))
        let zoom = XCTAttachment(screenshot: app.screenshot())
        zoom.name = "http-outbox-reopened-photo"
        zoom.lifetime = .keepAlways
        add(zoom)
        close.tap()
        let completedFrame = XCTAttachment(screenshot: app.screenshot())
        completedFrame.name = "http-outbox-console-completed-without-echo"
        completedFrame.lifetime = .keepAlways
        add(completedFrame)
        let finalPost = try XCTUnwrap(finalState.posts.first)
        let retriedPost = try XCTUnwrap(finalState.posts.last)
        // Two HTTP attempts are one idempotent Console operation, with one
        // request identity and one exact attachment payload; relaunch adds no
        // third POST after the completed turn is recovered by ID.
        XCTAssertEqual(finalState.posts.count, 2)
        XCTAssertEqual(finalPost.clientRequestId, firstPost.clientRequestId)
        XCTAssertEqual(retriedPost.clientRequestId, firstPost.clientRequestId)
        XCTAssertEqual(finalPost.model, firstPost.model)
        XCTAssertEqual(retriedPost.model, finalPost.model)
        XCTAssertEqual(finalPost.attachmentSha256, firstPost.attachmentSha256)
        XCTAssertEqual(retriedPost.attachmentSha256, firstPost.attachmentSha256)
        XCTAssertEqual(finalPost.attachmentBytes, firstPost.attachmentBytes)
        XCTAssertEqual(retriedPost.attachmentBytes, firstPost.attachmentBytes)
        let servedReceipt = try XCTUnwrap(finalState.lastServedReceipt)
        XCTAssertEqual(servedReceipt.clientRequestId, firstPost.clientRequestId)
        XCTAssertEqual(servedReceipt.intent, "auto")
        XCTAssertEqual(servedReceipt.disposition, "accepted")
        XCTAssertEqual(servedReceipt.deliveryStatus, "delivered")
        XCTAssertEqual(servedReceipt.status, "delivered")
        XCTAssertEqual(servedReceipt.turn.turnId, "proof-turn-1")
        XCTAssertEqual(servedReceipt.turn.state, "completed")
        let evidence: [String: Any] = [
            "proof": "real-app-http-fixture",
            "session_id": configuration.sessionID,
            "client_request_id": firstPost.clientRequestId,
            "attachment_sha256": firstPost.attachmentSha256,
            "attachment_bytes": firstPost.attachmentBytes,
            "stream_epochs": finalState.streams.map(\.epoch),
            "workspace_reads": finalState.workspaceReads,
            "receipt_requests": finalState.receiptRequests,
            "served_receipts": finalState.servedReceipts,
            "posts_recorded": finalState.posts.count,
            "receipt_enabled_after_relaunch": finalState.receiptEnabled,
            "receipt_status": servedReceipt.status,
            "retried_request_id": retriedPost.clientRequestId,
            "model_override": finalPost.model,
            "turn_state": servedReceipt.turn.state,
            "receipt_disposition": servedReceipt.disposition,
        ]
        let evidenceData = try JSONSerialization.data(withJSONObject: evidence, options: [.prettyPrinted, .sortedKeys])
        let attachment = XCTAttachment(data: evidenceData, uniformTypeIdentifier: "public.json")
        attachment.name = "http-outbox-proof-evidence.json"
        attachment.lifetime = .keepAlways
        add(attachment)
        let reconciledFrame = XCTAttachment(screenshot: app.screenshot())
        reconciledFrame.name = "http-outbox-reconciled-after-relaunch"
        reconciledFrame.lifetime = .keepAlways
        add(reconciledFrame)
    }

    private func configuration() throws -> Configuration {
        let environment = ProcessInfo.processInfo.environment
        let names = [
            "LONGHOUSE_HEADLESS_SERVER_URL",
            "LONGHOUSE_HEADLESS_AUTH_TOKEN",
            "LONGHOUSE_HEADLESS_OPEN_SESSION",
        ]
        if names.allSatisfy({ environment[$0] == nil }) {
            throw XCTSkip("HTTP outbox proof requires the isolated fixture runner")
        }
        func required(_ name: String) throws -> String {
            guard let value = environment[name]?.trimmingCharacters(in: .whitespacesAndNewlines), !value.isEmpty else {
                throw ProofFailure(description: "Missing \(name)")
            }
            return value
        }
        let rawServerURL = try required("LONGHOUSE_HEADLESS_SERVER_URL")
        guard let serverURL = URL(string: rawServerURL),
              ["http", "https"].contains(serverURL.scheme?.lowercased() ?? ""),
              serverURL.user == nil,
              serverURL.password == nil,
              serverURL.query == nil,
              serverURL.fragment == nil,
              ["127.0.0.1", "localhost", "::1"].contains(serverURL.host?.lowercased() ?? "") else {
            throw ProofFailure(description: "HTTP outbox proof only accepts a loopback fixture URL")
        }
        let authToken = try required("LONGHOUSE_HEADLESS_AUTH_TOKEN")
        let sessionID = try required("LONGHOUSE_HEADLESS_OPEN_SESSION")
        guard UUID(uuidString: sessionID) != nil else {
            throw ProofFailure(description: "LONGHOUSE_HEADLESS_OPEN_SESSION must be a UUID")
        }
        let rawStateURL = try required("LONGHOUSE_HTTP_PROOF_STATE_URL")
        let rawEnableReceiptURL = try required("LONGHOUSE_HTTP_PROOF_ENABLE_RECEIPT_URL")
        guard let stateURL = URL(string: rawStateURL),
              let enableReceiptURL = URL(string: rawEnableReceiptURL) else {
            throw ProofFailure(description: "HTTP proof control URLs are invalid")
        }
        guard stateURL.scheme == serverURL.scheme,
              enableReceiptURL.scheme == serverURL.scheme,
              stateURL.host == serverURL.host,
              enableReceiptURL.host == serverURL.host,
              ["/__proof/state", "/__proof/state/"].contains(stateURL.path),
              ["/__proof/enable-receipt", "/__proof/enable-receipt/"].contains(enableReceiptURL.path) else {
            throw ProofFailure(description: "HTTP proof control URLs must share the loopback fixture host")
        }
        return Configuration(
            serverURL: serverURL,
            authToken: authToken,
            sessionID: sessionID,
            stateURL: stateURL,
            enableReceiptURL: enableReceiptURL
        )
    }

    private func chooseSeededPhoto(in app: XCUIApplication) throws {
        // On current PhotosPicker runtimes, asset tiles are exposed as Images
        // in the PhotosViewService hierarchy, not collection-view cells. The
        // first PXGGridLayout-Info tile is the proof seed: the isolated driver
        // imports it as the newest asset before the picker opens.
        let pickerApplications: [(String, XCUIApplication)] = [
            ("PhotosUIService", XCUIApplication(bundleIdentifier: "com.apple.PhotosUIService")),
            ("PhotosViewService", XCUIApplication(bundleIdentifier: "com.apple.PhotosViewService")),
            ("host app", app),
        ]

        for (name, picker) in pickerApplications {
            let photo = picker.images.matching(identifier: "PXGGridLayout-Info").firstMatch
            guard photo.waitToExist(timeout: 5) else { continue }
            guard waitUntilEnabled(photo, timeout: 5) else {
                throw ProofFailure(description: "\(name) PhotosPicker seeded photo was not accessibility-enabled")
            }
            let frame = photo.frame
            guard frame.width > 0, frame.height > 0 else {
                throw ProofFailure(description: "\(name) PhotosPicker seeded photo had no surfaced geometry")
            }

            // PhotosPicker exposes the tile as an enabled, visible Image, but
            // XCUITest does not mark that noninteractive accessibility element
            // hittable. Tap the center of the surfaced tile instead of using a
            // hardcoded screen coordinate.
            photo.coordinate(withNormalizedOffset: CGVector(dx: 0.5, dy: 0.5)).tap()

            let done = picker.buttons["Done"]
            guard done.waitToExist(timeout: 5),
                  waitUntilEnabled(done, timeout: 5),
                  waitUntilHittable(done, timeout: 5),
                  done.isEnabled else {
                throw ProofFailure(description: "\(name) PhotosPicker did not expose an enabled Done action")
            }
            done.tap()
            return
        }

        throw ProofFailure(description: "seeded simulator Photos asset was not visible in the PhotosPicker grid")
    }

    private func waitUntilEnabled(_ element: XCUIElement, timeout: TimeInterval) -> Bool {
        let expectation = XCTNSPredicateExpectation(
            predicate: NSPredicate(format: "enabled == true"),
            object: element
        )
        return XCTWaiter.wait(for: [expectation], timeout: timeout) == .completed
    }

    private func waitUntilHittable(_ element: XCUIElement, timeout: TimeInterval) -> Bool {
        let expectation = XCTNSPredicateExpectation(
            predicate: NSPredicate(format: "hittable == true"),
            object: element
        )
        return XCTWaiter.wait(for: [expectation], timeout: timeout) == .completed
    }

    private func retainPickerEvidence(in app: XCUIApplication) {
        let screenshot = XCTAttachment(screenshot: app.screenshot())
        screenshot.name = "http-outbox-picker-failure-screenshot"
        screenshot.lifetime = .keepAlways
        add(screenshot)

        let hostAccessibility = XCTAttachment(
            data: Data(app.debugDescription.utf8),
            uniformTypeIdentifier: "public.plain-text"
        )
        hostAccessibility.name = "http-outbox-picker-host-a11y"
        hostAccessibility.lifetime = .keepAlways
        add(hostAccessibility)

    }

    private func waitForWebViewText(
        _ webView: XCUIElement,
        containing value: String,
        timeout: TimeInterval
    ) -> Bool {
        let deadline = Date().addingTimeInterval(timeout)
        while Date() < deadline {
            if let snapshot = try? webView.snapshot(),
               snapshotContains(snapshot, value: value) {
                return true
            }
            RunLoop.current.run(until: Date().addingTimeInterval(0.25))
        }
        return false
    }

    private func snapshotContains(_ node: XCUIElementSnapshot, value: String) -> Bool {
        if node.label.contains(value) { return true }
        return node.children.contains { snapshotContains($0, value: value) }
    }


    private func waitForState(
        _ configuration: Configuration,
        timeout: TimeInterval,
        where predicate: (FixtureState) -> Bool
    ) async throws -> FixtureState {
        let deadline = Date().addingTimeInterval(timeout)
        var lastError: Error?
        while Date() < deadline {
            do {
                let state = try await fetchState(configuration)
                if predicate(state) { return state }
            } catch {
                lastError = error
            }
            try await Task.sleep(nanoseconds: 250_000_000)
        }
        throw ProofFailure(description: "Timed out waiting for fixture state: \(lastError.map { String(describing: $0) } ?? "predicate unmet")")
    }

    private func fetchState(_ configuration: Configuration) async throws -> FixtureState {
        var request = URLRequest(url: configuration.stateURL, cachePolicy: .reloadIgnoringLocalCacheData)
        request.setValue("Bearer \(configuration.authToken)", forHTTPHeaderField: "Authorization")
        let session = URLSession(configuration: .ephemeral)
        defer { session.invalidateAndCancel() }
        let (data, response) = try await session.data(for: request)
        guard let http = response as? HTTPURLResponse, http.statusCode == 200 else {
            throw ProofFailure(description: "fixture state endpoint did not return HTTP 200")
        }
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        return try decoder.decode(FixtureState.self, from: data)
    }

    private func enableReceipt(_ configuration: Configuration) async throws {
        var request = URLRequest(url: configuration.enableReceiptURL)
        request.httpMethod = "POST"
        request.setValue("Bearer \(configuration.authToken)", forHTTPHeaderField: "Authorization")
        let session = URLSession(configuration: .ephemeral)
        defer { session.invalidateAndCancel() }
        let (_, response) = try await session.data(for: request)
        guard let http = response as? HTTPURLResponse, http.statusCode == 200 else {
            throw ProofFailure(description: "fixture receipt enable endpoint did not return HTTP 200")
        }
    }
}
