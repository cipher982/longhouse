import Foundation
import Testing
@testable import Longhouse
@Suite(.serialized)
struct LonghouseAPITests {
    @Test
    func cutShortEmptySearchIsARetryableFailureNotNoMatch() throws {
        let data = try #require("""
        {"sessions": [], "degraded": [{"lane": "lexical", "status_code": 503, "code": "search_cut_short",
          "message": "The search was cut short before it reached every match. Try again."}]}
        """.data(using: .utf8))
        let list = try JSONDecoder.snakeCase.decode(TimelineCardList.self, from: data)
        #expect(list.degraded.searchWasCutShort)
        #expect(throws: LonghouseAPIError.self) {
            try LonghouseAPI.refuseCutShortEmptyPage(sessionCount: list.sessions.count, degraded: list.degraded)
        }
        // Results that did arrive are shown; only an empty cut-short page is refused.
        try LonghouseAPI.refuseCutShortEmptyPage(sessionCount: 3, degraded: list.degraded)
        let plain = try JSONDecoder.snakeCase.decode(TimelineCardList.self, from: Data(#"{"sessions": []}"#.utf8))
        #expect(!plain.degraded.searchWasCutShort)
        try LonghouseAPI.refuseCutShortEmptyPage(sessionCount: 0, degraded: plain.degraded)
    }

    @Test
    func resumeIntentDecodesTerminalHandoff() throws {
        let data = try #require("""
        {
          "session_id": "session-1",
          "provider": "codex",
          "machine_id": "cinder",
          "machine_label": "David's Mac",
          "cwd": "/workspace/longhouse",
          "available": true,
          "reason": null,
          "argv": ["longhouse", "codex", "--resume-session", "session-1"],
          "command": "longhouse codex --resume-session session-1",
          "handoff": "terminal_command"
        }
        """.data(using: .utf8))

        let intent = try JSONDecoder.snakeCase.decode(SessionResumeIntent.self, from: data)
        #expect(intent.sessionId == "session-1")
        #expect(intent.machineId == "cinder")
        #expect(intent.machineLabel == "David's Mac")
        #expect(intent.available)
        #expect(intent.command == "longhouse codex --resume-session session-1")
    }

    @Test
    func searchUsesTheBrowserTimelineRoute() throws {
        // Search authenticates with the browser cookie, so it MUST hit
        // /api/timeline/*, NOT the device-token-gated /api/agents/* sibling.
        let baseURL = try #require(URL(string: "https://demo.longhouse.ai"))

        let url = LonghouseAPI.searchURL(
            baseURL: baseURL,
            query: "provider channel",
            daysBack: 90,
            limit: 25
        )
        let components = try #require(URLComponents(url: url, resolvingAgainstBaseURL: false))

        #expect(components.path == "/api/timeline/sessions")
        #expect(!components.path.contains("/agents/"))
        #expect(components.queryItems == [
            URLQueryItem(name: "query", value: "provider channel"),
            URLQueryItem(name: "days_back", value: "90"),
            URLQueryItem(name: "limit", value: "25"),
        ])
    }

    @Test
    func searchOmitsDaysBackByDefaultToCoverAllIndexedHistory() throws {
        // No date-range picker exists on iOS, so a search with no explicit
        // `daysBack` must not silently narrow to a recent window: it omits
        // the parameter entirely and lets the server search everything.
        let baseURL = try #require(URL(string: "https://demo.longhouse.ai"))

        let url = LonghouseAPI.searchURL(
            baseURL: baseURL,
            query: "provider channel",
            daysBack: nil,
            limit: 25
        )
        let components = try #require(URLComponents(url: url, resolvingAgainstBaseURL: false))

        #expect(components.queryItems == [
            URLQueryItem(name: "query", value: "provider channel"),
            URLQueryItem(name: "limit", value: "25"),
        ])
    }

    @Test
    func workspaceSuggestionsURLUsesCookieAuthTimelinePath() throws {
        // Regression guard: the launch sheet authenticates with the browser
        // cookie, so this MUST hit /api/timeline/*, NOT the device-token-gated
        // /api/agents/* sibling. Pointing it at /api/agents/* 401s on device.
        let baseURL = try #require(URL(string: "https://demo.longhouse.ai"))

        let url = LonghouseAPI.workspaceSuggestionsURL(baseURL: baseURL, deviceId: "cinder", limit: 12)
        let components = try #require(URLComponents(url: url, resolvingAgainstBaseURL: false))

        #expect(components.host == "demo.longhouse.ai")
        #expect(components.path == "/api/timeline/machines/cinder/workspaces")
        #expect(!components.path.contains("/agents/"))
        #expect(components.queryItems == [URLQueryItem(name: "limit", value: "12")])
    }

    @Test
    func sessionWorkspaceURLIncludesLimitAndBranchMode() throws {
        let baseURL = try #require(URL(string: "https://demo.longhouse.ai"))

        let url = LonghouseAPI.sessionWorkspaceURL(
            baseURL: baseURL,
            id: "session-1",
            limit: 200,
            branchMode: "head"
        )
        let components = try #require(URLComponents(url: url, resolvingAgainstBaseURL: false))

        #expect(components.scheme == "https")
        #expect(components.host == "demo.longhouse.ai")
        #expect(components.path == "/api/timeline/sessions/session-1/workspace")
        #expect(components.queryItems == [
            URLQueryItem(name: "limit", value: "200"),
            URLQueryItem(name: "branch_mode", value: "head"),
        ])
    }


    @Test
    func sessionDetailURLUsesLightweightTimelineRoute() throws {
        let baseURL = try #require(URL(string: "https://demo.longhouse.ai"))

        let url = LonghouseAPI.sessionDetailURL(baseURL: baseURL, id: "session-1")

        #expect(url.path == "/api/timeline/sessions/session-1")
        #expect(URLComponents(url: url, resolvingAgainstBaseURL: false)?.queryItems?.isEmpty ?? true)
    }

    @Test
    func sessionMobileTailURLIncludesTailPagingFields() throws {
        let baseURL = try #require(URL(string: "https://demo.longhouse.ai"))

        let url = LonghouseAPI.sessionMobileTailURL(
            baseURL: baseURL,
            id: "session-1",
            limit: 50,
            offset: 100,
            branchMode: "head",
            snapshotEventId: "42",
            cursor: "generation-qualified-cursor"
        )
        let components = try #require(URLComponents(url: url, resolvingAgainstBaseURL: false))

        #expect(components.path == "/api/timeline/sessions/session-1/mobile-tail")
        #expect(components.queryItems == [
            URLQueryItem(name: "limit", value: "50"),
            URLQueryItem(name: "offset", value: "100"),
            URLQueryItem(name: "branch_mode", value: "head"),
            URLQueryItem(name: "detail", value: "lite"),
            URLQueryItem(name: "inputs", value: "rows"),
            URLQueryItem(name: "snapshot_event_id", value: "42"),
            URLQueryItem(name: "cursor", value: "generation-qualified-cursor"),
        ])
    }

    // The server picks the window (14 days, or a demo corpus's whole
    // history); a hardcoded 14 hid a demo corpus's aged sessions.
    @Test
    func timelineStreamURLLeavesTheWindowToTheServer() throws {
        let baseURL = try #require(URL(string: "https://longhouse.ai"))

        let url = TimelineSessionsStream.streamURL(baseURL: baseURL, daysBack: nil, limit: 30)
        let components = try #require(URLComponents(url: url, resolvingAgainstBaseURL: false))
        #expect(components.queryItems?.contains { $0.name == "days_back" } == false)

        #expect(components.queryItems?.contains(URLQueryItem(name: "snapshot", value: "true")) == true)
        let narrowed = TimelineSessionsStream.streamURL(baseURL: baseURL, daysBack: 7, limit: 30)
        let narrowedItems = try #require(URLComponents(url: narrowed, resolvingAgainstBaseURL: false)?.queryItems)
        #expect(narrowedItems.contains(URLQueryItem(name: "days_back", value: "7")))
    }

    @Test
    func sessionWorkspaceStreamURLSkipsInitialSnapshotByDefault() throws {
        let baseURL = try #require(URL(string: "https://demo.longhouse.ai"))

        let url = SessionWorkspaceStream.streamURL(baseURL: baseURL, sessionId: "session-1")
        let components = try #require(URLComponents(url: url, resolvingAgainstBaseURL: false))

        #expect(components.path == "/api/timeline/sessions/session-1/workspace/stream")
        #expect(components.queryItems == [
            URLQueryItem(name: "skip_initial", value: "true"),
            URLQueryItem(name: "include_state", value: "true"),
            URLQueryItem(name: "projection_delta", value: "true"),
            URLQueryItem(name: "inputs", value: "rows"),
        ])
    }

    @Test
    func sessionWorkspaceStreamURLIncludesKnownWorkspaceFingerprint() throws {
        let baseURL = try #require(URL(string: "https://demo.longhouse.ai"))

        let url = SessionWorkspaceStream.streamURL(
            baseURL: baseURL,
            sessionId: "session-1",
            knownWorkspaceFingerprint: "sha256:cached"
        )
        let components = try #require(URLComponents(url: url, resolvingAgainstBaseURL: false))

        #expect(components.path == "/api/timeline/sessions/session-1/workspace/stream")
        #expect(components.queryItems == [
            URLQueryItem(name: "skip_initial", value: "true"),
            URLQueryItem(name: "include_state", value: "true"),
            URLQueryItem(name: "projection_delta", value: "true"),
            URLQueryItem(name: "inputs", value: "rows"),
            URLQueryItem(name: "known_workspace_fingerprint", value: "sha256:cached"),
        ])
    }

    @Test
    func structuredErrorParsingDecodesHTTPExceptionDetail() throws {
        let data = try #require("""
        {
          "detail": {
            "error_code": "turn_ended",
            "message": "Active turn already ended."
          }
        }
        """.data(using: .utf8))

        let error = LonghouseAPI.parseStructuredError(statusCode: 409, data: data)

        guard case let .structured(status, code, message)? = error else {
            Issue.record("expected structured error, got \(String(describing: error))")
            return
        }
        #expect(status == 409)
        #expect(code == "turn_ended")
        #expect(message == "Active turn already ended.")
    }

    @Test
    func sessionInputErrorsDistinguishRejectionsFromUnknownOutcomes() throws {
        let rejected = try #require("""
        {"detail": "unsupported attachment type: None"}
        """.data(using: .utf8))
        guard case let .httpRejected(status, message)? = LonghouseAPI.parseSessionInputError(
            statusCode: 400,
            data: rejected
        ) else {
            Issue.record("expected a definitive session-input rejection")
            return
        }
        #expect(status == 400)
        #expect(message == "unsupported attachment type: None")

        guard case nil = LonghouseAPI.parseSessionInputError(statusCode: 404, data: rejected) else {
            Issue.record("plain non-400 4xx replies retain their existing classification")
            return
        }

        let turnEnded = try #require("""
        {"detail": {"error_code": "turn_ended", "message": "Active turn already ended."}}
        """.data(using: .utf8))
        guard case let .structured(status, code, message)? = LonghouseAPI.parseSessionInputError(
            statusCode: 409,
            data: turnEnded
        ) else {
            Issue.record("expected structured turn-ended semantics")
            return
        }
        #expect(status == 409)
        #expect(code == "turn_ended")
        #expect(message == "Active turn already ended.")
    }

    @Test
    func runtimeRestartingBodyRetainsClaimAndRetryAfter() throws {
        let data = try #require("""
        {
          "code": "runtime_restarting",
          "retryable": true,
          "runtime_epoch": "candidate-2",
          "admission": "pending",
          "claim": {
            "state": "updating",
            "runtime_epoch": "candidate-2",
            "attempt_id": "attempt-1",
            "phase": "readiness",
            "expected_back_by": "2026-10-06T12:00:00Z",
            "deadline": "2026-10-06T12:05:00Z",
            "cutoff": "2026-10-06T12:16:00Z"
          }
        }
        """.data(using: .utf8))

        guard case let .runtimeRestarting(claim, retryAfter)? = LonghouseAPI.parseRuntimeRestartingError(
            statusCode: 503,
            data: data,
            retryAfter: 0
        ) else {
            Issue.record("expected a typed runtime-restarting response")
            return
        }
        #expect(retryAfter == 1)
        #expect(claim?.state == .updating)
        #expect(claim?.runtimeEpoch == "candidate-2")
        #expect(claim?.attemptId == "attempt-1")
        #expect(claim?.expectedBackBy == "2026-10-06T12:00:00Z")
        #expect(LonghouseAPI.parseRuntimeRestartingError(statusCode: 502, data: data) == nil)
    }

    @Test
    func structuredErrorParsingAlsoAcceptsCodeField() throws {
        let data = try #require("""
        {
          "detail": {
            "code": "send_failed",
            "message": "Session is not managed_local"
          }
        }
        """.data(using: .utf8))

        let error = LonghouseAPI.parseStructuredError(statusCode: 502, data: data)

        guard case let .structured(status, code, message)? = error else {
            Issue.record("expected structured error, got \(String(describing: error))")
            return
        }
        #expect(status == 502)
        #expect(code == "send_failed")
        #expect(message == "Session is not managed_local")
    }

    @Test
    func structuredErrorParsingAcceptsBareLegacyErrorBody() throws {
        let data = try #require("""
        {
          "error_code": "send_failed",
          "error": "Control channel returned 502"
        }
        """.data(using: .utf8))

        let error = LonghouseAPI.parseStructuredError(statusCode: 502, data: data)

        guard case let .structured(status, code, message)? = error else {
            Issue.record("expected structured error, got \(String(describing: error))")
            return
        }
        #expect(status == 502)
        #expect(code == "send_failed")
        #expect(message == "Control channel returned 502")
    }

    @Test
    func reportHandoffRetriesOnlyReplaySafeFailures() {
        #expect(
            LonghouseAPIError.structured(
                status: 409,
                errorCode: "turn_start_outcome_unknown",
                message: ""
            ).isRetryableReportHandoff
        )
        #expect(
            LonghouseAPIError.structured(
                status: 409,
                errorCode: "catalog_unavailable",
                message: ""
            ).isRetryableReportHandoff
        )
        #expect(
            !LonghouseAPIError.structured(
                status: 502,
                errorCode: "provider_launch_failed",
                message: ""
            ).isRetryableReportHandoff
        )
        #expect(LonghouseAPIError.serviceUnavailable.isRetryableReportHandoff)
        #expect(LonghouseAPIError.upstreamFailed.isRetryableReportHandoff)
        #expect(!LonghouseAPIError.conflict.isRetryableReportHandoff)
        #expect(!LonghouseAPIError.requestFailed.isRetryableReportHandoff)

        if case .serviceUnavailable = LonghouseAPIError.from(statusCode: 408) {
        } else {
            Issue.record("408 should be retryable service unavailability")
        }
        if case .serviceUnavailable = LonghouseAPIError.from(statusCode: 429) {
        } else {
            Issue.record("429 should be retryable service unavailability")
        }
        if case .upstreamFailed = LonghouseAPIError.from(statusCode: 500) {
        } else {
            Issue.record("bodyless 500 should be retryable upstream failure")
        }
    }

    @Test
    func sendInputDecodeFailureUsesDomainErrorCopy() throws {
        let data = try #require("""
        {
          "input_id": 7
        }
        """.data(using: .utf8))

        do {
            _ = try LonghouseAPI.decodeSessionInputResponse(data)
            Issue.record("expected decodeSessionInputResponse to throw")
        } catch let LonghouseAPIError.unexpectedResponse(message) {
            #expect(message.contains("unexpected send response"))
            #expect(!message.contains("data couldn't be read"))
        } catch {
            Issue.record("expected unexpectedResponse, got \(error)")
        }
    }

    @Test
    func sendInputDecodesConsoleTurnReceipt() throws {
        let data = try #require("""
        {
          "outcome": "sent",
          "input_id": null,
          "live_input_id": "turn-1",
          "client_request_id": "request-1",
          "turn": {"turn_id": "turn-1", "run_id": "run-1", "state": "active", "is_fresh": true, "started_at": "2026-12-16T04:35:53Z", "transcript_started_at": "2026-12-16T04:35:52Z"},
          "intent": "auto",
          "queued": []
        }
        """.data(using: .utf8))

        let response = try LonghouseAPI.decodeSessionInputResponse(data)
        #expect(response.turn?.turnId == "turn-1")
        #expect(response.turn?.runId == "run-1")
        #expect(response.turn?.isFresh == true)
        #expect(response.turn?.startedAt == "2026-12-16T04:35:53Z")
        #expect(response.turn?.transcriptStartedAt == "2026-12-16T04:35:52Z")
    }

    @Test
    func sendInputDecodesUnknownOutcomeWithoutMappingItToQueued() throws {
        let data = try #require("""
        {
          "outcome": "unknown",
          "input_id": null,
          "live_input_id": "live-1",
          "client_request_id": "request-1",
          "intent": "auto",
          "queued": []
        }
        """.data(using: .utf8))

        let response = try LonghouseAPI.decodeSessionInputResponse(data)
        #expect(response.outcome == .unknown)
        #expect(response.clientRequestId == "request-1")
    }
    @Test
    func sendInputDecodesDispositionAndDeliveryStatusSeparatelyFromOutcome() throws {
        let data = try #require("""
        {
          "outcome": "sent",
          "disposition": "accepted",
          "delivery_status": "delivering",
          "input_id": null,
          "live_input_id": "turn-1",
          "client_request_id": "request-1",
          "turn": {"turn_id": "turn-1", "run_id": "run-1", "state": "active"},
          "intent": "auto",
          "queued": []
        }
        """.data(using: .utf8))
        let response = try LonghouseAPI.decodeSessionInputResponse(data)
        #expect(response.outcome == .sent)
        #expect(response.disposition == .accepted)
        #expect(response.deliveryStatus == "delivering")
        #expect(response.turn?.state == "active")
    }

    @Test
    func sendInputDecodesCanonicalReceiptAndCommandReply() throws {
        let data = try #require("""
        {
          "outcome": "sent",
          "disposition": "accepted",
          "input_id": null,
          "live_input_id": "live-cmd-1",
          "client_request_id": "req-cmd-1",
          "intent": "steer",
          "queued": [],
          "command": {"name": "compact", "ran": true, "turn_started": false},
          "receipt": {
            "live_input_id": "live-cmd-1",
            "client_request_id": "req-cmd-1",
            "text": "/compact",
            "intent": "steer",
            "status": "delivered",
            "delivery_status": "delivered",
            "disposition": "accepted",
            "delivery": "delivered",
            "command": {"name": "compact", "ran": true, "turn_started": false}
          }
        }
        """.data(using: .utf8))

        let response = try LonghouseAPI.decodeSessionInputResponse(data)
        #expect(response.outcome == .sent)
        #expect(response.disposition == .accepted)
        #expect(response.deliveryStatus == "delivered")
        #expect(response.command == InputCommandReply(name: "compact", ran: true, turnStarted: false))
        let receipt = try #require(response.receipt)
        #expect(receipt.clientRequestId == "req-cmd-1")
        #expect(receipt.delivery == "delivered")
        #expect(receipt.deliveryStatus == "delivered")
        #expect(receipt.intent == "steer")
        #expect(receipt.command == InputCommandReply(name: "compact", ran: true, turnStarted: false))
    }

    @Test
    func sendInputPreservesStructuredTurnEndedOperationError() async throws {
        APIRequestMockURLProtocol.handler = { request in
            let body = """
            {
              "detail": {
                "error_code": "turn_ended",
                "message": "The active turn already ended.",
                "disposition": "accepted",
                "delivery_status": "failed",
                "client_request_id": "turn-ended-1",
                "input_id": 7
              }
            }
            """
            let response = HTTPURLResponse(
                url: request.url!,
                statusCode: 409,
                httpVersion: nil,
                headerFields: ["Content-Type": "application/json"]
            )!
            return (response, Data(body.utf8))
        }
        defer { APIRequestMockURLProtocol.handler = nil }

        let configuration = URLSessionConfiguration.ephemeral
        configuration.protocolClasses = [APIRequestMockURLProtocol.self]
        let api = LonghouseAPI(
            baseURL: try #require(URL(string: "https://demo.longhouse.ai")),
            readOnly: true,
            urlSession: URLSession(configuration: configuration)
        )

        do {
            _ = try await api.sendInput(
                id: "session-1",
                text: "too late",
                intent: "steer",
                clientRequestId: "turn-ended-1"
            )
            Issue.record("expected a structured turn-ended operation error")
        } catch let error as SessionInputOperationError {
            #expect(error.errorCode == "turn_ended")
            #expect(error.disposition == .accepted)
            #expect(error.deliveryStatus == "failed")
            #expect(error.clientRequestId == "turn-ended-1")
            #expect(error.inputId == 7)
        } catch {
            Issue.record("expected an operation error, got \(error)")
        }
    }

    @Test
    func exactReceiptLookupTreatsLegacyCancelledRowAsAcceptedOwnership() async throws {
        APIRequestMockURLProtocol.handler = { request in
            let payload = """
            [{
              "client_request_id": "legacy-request-1",
              "intent": "auto",
              "status": "cancelled",
              "last_error": "cancelled before delivery"
            }]
            """
            let response = HTTPURLResponse(
                url: request.url!,
                statusCode: 200,
                httpVersion: nil,
                headerFields: ["Content-Type": "application/json"]
            )!
            return (response, Data(payload.utf8))
        }
        defer { APIRequestMockURLProtocol.handler = nil }

        let configuration = URLSessionConfiguration.ephemeral
        configuration.protocolClasses = [APIRequestMockURLProtocol.self]
        let api = LonghouseAPI(
            baseURL: try #require(URL(string: "https://demo.longhouse.ai")),
            readOnly: true,
            urlSession: URLSession(configuration: configuration)
        )
        let receipt = try #require(
            try await api.sessionInputReceipt(id: "session-1", clientRequestId: "legacy-request-1")
        )
        #expect(receipt.disposition == .accepted)
        #expect(receipt.deliveryStatus == "cancelled")
    }

    @Test
    func exactReceiptLookupCarriesTheProvidersCommandAnswer() async throws {
        APIRequestMockURLProtocol.handler = { request in
            let payload = """
            [{
              "client_request_id": "command-request-1",
              "intent": "auto",
              "status": "delivered",
              "command": {"name": "goal", "ran": true, "turn_started": false}
            }]
            """
            let response = HTTPURLResponse(
                url: request.url!,
                statusCode: 200,
                httpVersion: nil,
                headerFields: ["Content-Type": "application/json"]
            )!
            return (response, Data(payload.utf8))
        }
        defer { APIRequestMockURLProtocol.handler = nil }

        let configuration = URLSessionConfiguration.ephemeral
        configuration.protocolClasses = [APIRequestMockURLProtocol.self]
        let api = LonghouseAPI(
            baseURL: try #require(URL(string: "https://demo.longhouse.ai")),
            readOnly: true,
            urlSession: URLSession(configuration: configuration)
        )
        let receipt = try #require(
            try await api.sessionInputReceipt(id: "session-1", clientRequestId: "command-request-1")
        )
        #expect(receipt.command == InputCommandReply(name: "goal", ran: true, turnStarted: false))
    }

    @Test
    func exactReceiptLookupPreservesDeliveryUnknownError() async throws {
        let error = "delivery_unknown: provider response not confirmed"
        APIRequestMockURLProtocol.handler = { request in
            let payload = """
            [{
              "client_request_id": "unknown-request-1",
              "intent": "auto",
              "status": "failed",
              "last_error": "\(error)"
            }]
            """
            let response = HTTPURLResponse(
                url: request.url!,
                statusCode: 200,
                httpVersion: nil,
                headerFields: ["Content-Type": "application/json"]
            )!
            return (response, Data(payload.utf8))
        }
        defer { APIRequestMockURLProtocol.handler = nil }

        let configuration = URLSessionConfiguration.ephemeral
        configuration.protocolClasses = [APIRequestMockURLProtocol.self]
        let api = LonghouseAPI(
            baseURL: try #require(URL(string: "https://demo.longhouse.ai")),
            readOnly: true,
            urlSession: URLSession(configuration: configuration)
        )
        let receipt = try #require(
            try await api.sessionInputReceipt(id: "session-1", clientRequestId: "unknown-request-1")
        )

        #expect(receipt.disposition == .accepted)
        #expect(receipt.deliveryStatus == "failed")
        #expect(receipt.error == error)
    }

    @Test
    func exactReceiptLookupShowsTheServerSentenceNotTheStoredCode() async throws {
        let stored = "steer_failed: Codex Console turn 5677f350 did not take the steer: app-server closed"
        let sentence = "Codex did not take this message. Send it again; if it keeps failing, check the session on its machine."
        APIRequestMockURLProtocol.handler = { request in
            let payload = """
            [{
              "client_request_id": "plain-request-1",
              "intent": "steer",
              "status": "failed",
              "last_error": "\(stored)",
              "last_error_code": "steer_failed",
              "last_error_retryable": true,
              "last_error_message": "\(sentence)"
            }]
            """
            let response = HTTPURLResponse(
                url: request.url!,
                statusCode: 200,
                httpVersion: nil,
                headerFields: ["Content-Type": "application/json"]
            )!
            return (response, Data(payload.utf8))
        }
        defer { APIRequestMockURLProtocol.handler = nil }

        let configuration = URLSessionConfiguration.ephemeral
        configuration.protocolClasses = [APIRequestMockURLProtocol.self]
        let api = LonghouseAPI(
            baseURL: try #require(URL(string: "https://demo.longhouse.ai")),
            readOnly: true,
            urlSession: URLSession(configuration: configuration)
        )
        let receipt = try #require(
            try await api.sessionInputReceipt(id: "session-1", clientRequestId: "plain-request-1")
        )

        #expect(receipt.error == stored)
        #expect(receipt.errorCode == "steer_failed")
        #expect(receipt.retryable)
        #expect(receipt.displayError == sentence)
    }

    @Test
    func sendErrorCarriesTheServerRetryVerdict() throws {
        func parse(_ body: String) throws -> SessionInputOperationError? {
            LonghouseAPI.parseSessionInputOperationError(statusCode: 424, data: try #require(body.data(using: .utf8)))
        }
        let signedOut = try #require(try parse("""
        {"detail": {"error_code": "provider_auth_required", "message": "Sign in", "disposition": "accepted", "delivery_status": "failed", "retryable": true}}
        """))
        #expect(signedOut.retryable)
        let started = try #require(try parse("""
        {"detail": {"error_code": "run_failed", "message": "Turn failed", "disposition": "accepted", "delivery_status": "failed", "retryable": false}}
        """))
        #expect(!started.retryable)
        let silent = try #require(try parse("""
        {"detail": {"error_code": "provider_auth_required", "message": "Sign in", "disposition": "accepted", "delivery_status": "failed"}}
        """))
        #expect(!silent.retryable)
    }

    @Test
    func reportTurnCarriesReportAndIdempotencyIdentitiesAcrossRetry() async throws {
        let capture = APIRequestCapture()
        APIRequestMockURLProtocol.handler = { request in
            capture.store(request, body: requestBody(request))
            let body = """
            {
              "outcome": "sent",
              "input_id": null,
              "live_input_id": "turn-1",
              "client_request_id": "report-request-1",
              "turn": {"turn_id": "turn-1", "run_id": "run-1", "state": "active"},
              "intent": "auto",
              "queued": []
            }
            """
            let isFirstAttempt = capture.loadBodies().count == 1
            let response = HTTPURLResponse(
                url: request.url!,
                statusCode: isFirstAttempt ? 503 : 200,
                httpVersion: nil,
                headerFields: ["Content-Type": "application/json"]
            )!
            return (response, isFirstAttempt ? Data() : Data(body.utf8))
        }
        defer { APIRequestMockURLProtocol.handler = nil }

        let configuration = URLSessionConfiguration.ephemeral
        configuration.protocolClasses = [APIRequestMockURLProtocol.self]
        let api = LonghouseAPI(
            baseURL: try #require(URL(string: "https://demo.longhouse.ai")),
            readOnly: true,
            urlSession: URLSession(configuration: configuration)
        )

        do {
            _ = try await api.sendInput(
                id: "session-1",
                text: "Investigate the report",
                intent: "auto",
                clientRequestId: "report-request-1",
                reportID: "report-1"
            )
            Issue.record("expected the first dispatch attempt to fail")
        } catch let error as LonghouseAPIError {
            #expect(error.isRetryableReportHandoff)
        } catch {
            Issue.record("expected a retryable handoff failure, got \(error)")
        }
        _ = try await api.sendInput(
            id: "session-1",
            text: "Investigate the report",
            intent: "auto",
            clientRequestId: "report-request-1",
            reportID: "report-1"
        )

        let request = try #require(capture.load())
        #expect(request.httpMethod == "POST")
        #expect(request.url?.path == "/api/sessions/session-1/input")
        let bodies = capture.loadBodies()
        #expect(bodies.count == 2)
        for body in bodies {
            let object = try #require(JSONSerialization.jsonObject(with: body) as? [String: Any])
            #expect(object["report_id"] as? String == "report-1")
            #expect(object["client_request_id"] as? String == "report-request-1")
        }
    }

    @Test
    func sendInputAndLaunchRequestsEncodeNormalizedEffort() async throws {
        let capture = APIRequestCapture()
        APIRequestMockURLProtocol.handler = { request in
            capture.store(request, body: requestBody(request))
            let path = request.url?.path ?? ""
            let body: String
            if path.hasSuffix("/input") {
                body = """
                {
                  "outcome": "sent",
                  "input_id": null,
                  "live_input_id": "turn-1",
                  "client_request_id": "req-effort-1",
                  "turn": {"turn_id": "turn-1", "run_id": "run-1", "state": "active"},
                  "intent": "auto",
                  "queued": []
                }
                """
            } else {
                body = """
                {
                  "session_id": "sess-new",
                  "thread_id": "thread-new",
                  "created": true
                }
                """
            }
            let response = HTTPURLResponse(
                url: request.url!,
                statusCode: 200,
                httpVersion: nil,
                headerFields: ["Content-Type": "application/json"]
            )!
            return (response, Data(body.utf8))
        }
        defer { APIRequestMockURLProtocol.handler = nil }

        let configuration = URLSessionConfiguration.ephemeral
        configuration.protocolClasses = [APIRequestMockURLProtocol.self]
        let api = LonghouseAPI(
            baseURL: try #require(URL(string: "https://demo.longhouse.ai")),
            readOnly: true,
            urlSession: URLSession(configuration: configuration)
        )

        _ = try await api.sendInput(
            id: "session-1",
            text: "Hello",
            intent: "auto",
            clientRequestId: "req-effort-1",
            model: "amazon-bedrock/global.openai.gpt-6.2-sol",
            effort: " XHIGH "
        )
        _ = try await api.createConsoleSession(
            deviceId: "workbench",
            provider: "omp",
            cwd: "/Users/example/git/project",
            model: "amazon-bedrock/global.openai.gpt-6.2-sol",
            effort: "High"
        )
        _ = try await api.sendInput(
            id: "session-2",
            text: "Variant turn",
            intent: "auto",
            clientRequestId: "req-effort-2",
            model: "gemini-4-hydrogen-xhigh",
            effort: nil
        )

        let bodies = capture.loadBodies()
        #expect(bodies.count == 3)
        let sendObj = try #require(JSONSerialization.jsonObject(with: bodies[0]) as? [String: Any])
        #expect(sendObj["model"] as? String == "amazon-bedrock/global.openai.gpt-6.2-sol")
        #expect(sendObj["effort"] as? String == "xhigh")

        let launchObj = try #require(JSONSerialization.jsonObject(with: bodies[1]) as? [String: Any])
        #expect(launchObj["model"] as? String == "amazon-bedrock/global.openai.gpt-6.2-sol")
        #expect(launchObj["effort"] as? String == "high")

        let variantObj = try #require(JSONSerialization.jsonObject(with: bodies[2]) as? [String: Any])
        #expect(variantObj["model"] as? String == "gemini-4-hydrogen-xhigh")
        #expect(variantObj["effort"] == nil)
    }

    @Test
    func sendInputEncodesExplicitNullsForDefaultResetInJSONAndMultipart() async throws {
        let capture = APIRequestCapture()
        APIRequestMockURLProtocol.handler = { request in
            capture.store(request, body: requestBody(request))
            let body = """
            {
              "outcome": "sent",
              "client_request_id": "req-reset",
              "intent": "auto",
              "queued": []
            }
            """
            let response = HTTPURLResponse(
                url: request.url!,
                statusCode: 200,
                httpVersion: nil,
                headerFields: ["Content-Type": "application/json"]
            )!
            return (response, Data(body.utf8))
        }
        defer { APIRequestMockURLProtocol.handler = nil }

        let configuration = URLSessionConfiguration.ephemeral
        configuration.protocolClasses = [APIRequestMockURLProtocol.self]
        let api = LonghouseAPI(
            baseURL: try #require(URL(string: "https://demo.longhouse.ai")),
            readOnly: true,
            urlSession: URLSession(configuration: configuration)
        )

        _ = try await api.sendInput(
            id: "session-1",
            text: "reset to default",
            intent: "auto",
            clientRequestId: "req-reset",
            includeModel: true,
            model: nil,
            includeEffort: true,
            effort: nil
        )
        _ = try await api.sendInput(
            id: "session-1",
            text: "unchanged",
            intent: "auto",
            clientRequestId: "req-unchanged",
            includeModel: false,
            model: nil,
            includeEffort: false,
            effort: nil
        )

        let bodies = capture.loadBodies()
        #expect(bodies.count == 2)
        let resetObj = try #require(JSONSerialization.jsonObject(with: bodies[0]) as? [String: Any])
        #expect(resetObj["model"] is NSNull)
        #expect(resetObj["effort"] is NSNull)

        let unchangedObj = try #require(JSONSerialization.jsonObject(with: bodies[1]) as? [String: Any])
        #expect(unchangedObj["model"] == nil)
        #expect(unchangedObj["effort"] == nil)

        let multipartReset = LonghouseAPI.buildMultipartBody(
            boundary: "B",
            text: "reset photo",
            intent: "auto",
            clientRequestId: "req-mp",
            includeModel: true,
            model: nil,
            includeEffort: true,
            effort: nil,
            attachments: []
        )
        let multipartText = String(decoding: multipartReset, as: UTF8.self)
        #expect(multipartText.contains("name=\"model\"\r\n\r\n\r\n"))
        #expect(multipartText.contains("name=\"effort\"\r\n\r\n\r\n"))
    }

    @Test
    func updateSessionConfigSendsPatchWithExplicitNullsAndDecodesResponse() async throws {
        let capture = APIRequestCapture()
        APIRequestMockURLProtocol.handler = { request in
            capture.store(request, body: requestBody(request))
            let body = """
            {
              "session_id": "session-1",
              "selected_model": "opus",
              "selected_effort": null
            }
            """
            let response = HTTPURLResponse(
                url: request.url!,
                statusCode: 200,
                httpVersion: nil,
                headerFields: ["Content-Type": "application/json"]
            )!
            return (response, Data(body.utf8))
        }
        defer { APIRequestMockURLProtocol.handler = nil }

        let configuration = URLSessionConfiguration.ephemeral
        configuration.protocolClasses = [APIRequestMockURLProtocol.self]
        let api = LonghouseAPI(
            baseURL: try #require(URL(string: "https://demo.longhouse.ai")),
            readOnly: true,
            urlSession: URLSession(configuration: configuration)
        )

        let saved = try await api.updateSessionConfig(
            id: "session-1",
            includeModel: true,
            model: "opus",
            includeEffort: true,
            effort: nil
        )
        #expect(saved.sessionId == "session-1")
        #expect(saved.selectedModel == "opus")
        #expect(saved.selectedEffort == nil)

        let req = try #require(capture.load())
        #expect(req.httpMethod == "PATCH")
        #expect(req.url?.path == "/api/timeline/sessions/session-1/config")
        let body = try #require(capture.loadBodies().first)
        let obj = try #require(JSONSerialization.jsonObject(with: body) as? [String: Any])
        #expect(obj["model"] as? String == "opus")
        #expect(obj["effort"] is NSNull)
    }

    @Test
    func launchErrorParsingAcceptsErrorCodeField() throws {
        let data = try #require("""
        {
          "detail": {
            "error_code": "cwd_not_found",
            "message": "Directory does not exist"
          }
        }
        """.data(using: .utf8))

        let error = LonghouseAPI.parseLaunchError(statusCode: 400, data: data)

        guard case let .structured(status, code, message)? = error else {
            Issue.record("expected structured error, got \(String(describing: error))")
            return
        }
        #expect(status == 400)
        #expect(code == "cwd_not_found")
        #expect(message == "Directory does not exist")
    }

    @Test
    func launchErrorParsingAcceptsCodeField() throws {
        let data = try #require("""
        {
          "detail": {
            "code": "machine_offline",
            "message": "Machine is offline"
          }
        }
        """.data(using: .utf8))

        let error = LonghouseAPI.parseLaunchError(statusCode: 409, data: data)

        guard case let .structured(status, code, message)? = error else {
            Issue.record("expected structured error, got \(String(describing: error))")
            return
        }
        #expect(status == 409)
        #expect(code == "machine_offline")
        #expect(message == "Machine is offline")
    }

    @Test
    func machineLaunchDecodesUnavailableProvidersAndToleratesOlderHosts() throws {
        let current = try #require("""
        {
          "blocked_by": null,
          "providers": [{"provider": "omp"}],
          "default_provider": "omp",
          "unavailable_providers": [
            {"provider": "claude", "reason": "not_authenticated", "remediation": "Sign in to claude on this machine"}
          ]
        }
        """.data(using: .utf8))
        let older = try #require("""
        {"blocked_by": null, "providers": [{"provider": "codex"}], "default_provider": "codex"}
        """.data(using: .utf8))

        let decoded = try JSONDecoder.snakeCase.decode(MachineLaunchProjection.self, from: current)
        #expect(decoded.providers.map(\.provider) == ["omp"])
        #expect(decoded.unavailableProviders == [
            MachineLaunchUnavailableProvider(provider: "claude", reason: "not_authenticated", remediation: "Sign in to claude on this machine")
        ])
        #expect(try JSONDecoder.snakeCase.decode(MachineLaunchProjection.self, from: older).unavailableProviders.isEmpty)
    }

    @Test
    func machineDirectoryEntryUsesCanonicalLaunchProjection() throws {
        let data = try #require("""
        {
          "machines": [
            {
              "device_id": "cinder",
              "machine_name": "cinder",
              "online": true,
              "control_channel_status": "connected",
              "supports": [],
              "last_seen_at": "2026-05-24T00:00:00Z",
              "engine_build": "dev",
              "launch": {
                "blocked_by": null,
                "providers": [{"provider": "codex", "execution_lifetimes": ["live_control"]}],
                "default_provider": "codex",
                "default_execution_lifetime": "live_control"
              }
            },
            {
              "device_id": "offline",
              "machine_name": "offline",
              "online": true,
              "control_channel_status": "disconnected",
              "supports": [],
              "last_seen_at": null,
              "engine_build": null,
              "launch": {
                "blocked_by": "control_down",
                "providers": [],
                "default_provider": null,
                "default_execution_lifetime": null
              }
            }
          ]
        }
        """.data(using: .utf8))

        let decoded = try JSONDecoder.snakeCase.decode(MachineDirectoryResponse.self, from: data)

        #expect(decoded.machines[0].isLaunchable)
        #expect(!decoded.machines[1].isLaunchable)
        #expect(decoded.machines[1].launch.blockedBy == "control_down")
    }

    @Test
    func compactWorkspacePathReplacesUserHomePrefix() {
        #expect(LonghouseAPI.compactWorkspacePath("/Users/example/git/zerg/longhouse") == "~/git/zerg/longhouse")
        #expect(LonghouseAPI.compactWorkspacePath("/var/app-data/longhouse") == "/var/app-data/longhouse")
    }

    @Test
    func serverDateParserAcceptsFractionalAndPlainISO8601() throws {
        let fractional = try #require(LonghouseAPI.parseServerDate("2026-07-08T12:34:56.789Z"))
        let plain = try #require(LonghouseAPI.parseServerDate("2026-07-08T12:34:56Z"))

        #expect(abs(fractional.timeIntervalSince1970 - 1_783_514_096.789) < 0.001)
        #expect(abs(plain.timeIntervalSince1970 - 1_783_514_096.0) < 0.001)
        #expect(LonghouseAPI.parseServerDate(nil) == nil)
        #expect(LonghouseAPI.parseServerDate("") == nil)
    }

    @Test
    func workspaceSuggestionsResponseDecodesSnakeCase() throws {
        let json = """
        {
          "device_id": "cinder",
          "workspaces": [
            {
              "path": "/Users/example/git/zerg/longhouse",
              "label": "longhouse (main)",
              "git_repo": "git@github.com:cipher982/longhouse.git",
              "git_branch": "main",
              "score": 22590.0,
              "last_used_at": "2026-06-03T00:00:00Z",
              "session_count": 422
            },
            {
              "path": "/Users/example",
              "label": "~",
              "git_repo": null,
              "git_branch": null,
              "score": 5310.0,
              "last_used_at": null,
              "session_count": 120
            }
          ]
        }
        """
        let decoded = try JSONDecoder.snakeCase.decode(
            WorkspaceSuggestionsResponse.self,
            from: Data(json.utf8)
        )
        #expect(decoded.deviceId == "cinder")
        #expect(decoded.workspaces.count == 2)
        let first = decoded.workspaces[0]
        #expect(first.path == "/Users/example/git/zerg/longhouse")
        #expect(first.label == "longhouse (main)")
        #expect(first.gitRepo == "git@github.com:cipher982/longhouse.git")
        #expect(first.gitBranch == "main")
        #expect(first.sessionCount == 422)
        #expect(decoded.workspaces[1].gitRepo == nil)
    }

    @Test
    func machineDirectoryEntryDefaultProviderPrefersCodex() throws {
        let json = """
        {
          "device_id": "cinder",
          "machine_name": "cinder",
          "online": true,
          "control_channel_status": "connected",
          "supports": ["codex.turn_start", "claude.turn_start", "opencode.turn_start"],
          "control_operations_by_provider": {
            "codex": ["turn_start"],
            "claude": ["turn_start"],
            "opencode": ["turn_start"]
          },
          "last_seen_at": null,
          "engine_build": "dev",
          "launch": {
            "blocked_by": null,
            "providers": [
              {"provider": "claude", "execution_lifetimes": ["live_control"]},
              {"provider": "codex", "execution_lifetimes": ["one_shot", "live_control"]},
              {"provider": "opencode", "execution_lifetimes": ["live_control"]}
            ],
            "default_provider": "codex",
            "default_execution_lifetime": "one_shot"
          }
        }
        """
        let entry = try JSONDecoder.snakeCase.decode(MachineDirectoryEntry.self, from: Data(json.utf8))
        #expect(entry.consoleLaunchProviders == ["claude", "codex", "opencode"])
        #expect(entry.controlOperationsByProvider["codex"] == ["turn_start"])
        #expect(entry.defaultProvider == "codex")
        #expect(entry.isLaunchable)
    }

    @Test
    func machineDirectoryEntryTreatsConsoleAdapterAsLaunchable() throws {
        let json = """
        {
          "device_id": "cinder",
          "machine_name": "cinder",
          "online": true,
          "control_channel_status": "connected",
          "supports": ["codex.turn_start"],
          "control_operations_by_provider": {
            "codex": ["turn_start"]
          },
          "last_seen_at": null,
          "engine_build": "dev",
          "launch": {
            "blocked_by": null,
            "providers": [{"provider": "codex", "execution_lifetimes": ["one_shot"]}],
            "default_provider": "codex",
            "default_execution_lifetime": "one_shot"
          }
        }
        """
        let entry = try JSONDecoder.snakeCase.decode(MachineDirectoryEntry.self, from: Data(json.utf8))
        #expect(entry.consoleLaunchProviders == ["codex"])
        #expect(entry.defaultProvider == "codex")
        #expect(entry.isLaunchable)
    }

    @Test
    func structuredErrorParsingIgnoresUnstructuredDetail() throws {
        let data = try #require("""
        {
          "detail": "Session is busy."
        }
        """.data(using: .utf8))

        #expect(LonghouseAPI.parseStructuredError(statusCode: 409, data: data) == nil)
    }
    @Test
    @MainActor
    func timelineBugReportContextCarriesSurfaceWithoutSession() throws {
        let context = try #require(
            JSONSerialization.jsonObject(
                with: BugReportContext.timeline(serverURL: "https://demo.longhouse.ai")
            ) as? [String: Any]
        )

        #expect(context["surface"] as? String == "timeline")
        #expect(context["server_url"] as? String == "https://demo.longhouse.ai")
        #expect(context["source_session_id"] == nil)
        #expect(context["diagnostics"] is [Any])
    }

}
private final class APIRequestCapture: @unchecked Sendable {
    private let lock = NSLock()
    private var storedRequest: URLRequest?
    private var storedBodies: [Data] = []

    func store(_ request: URLRequest, body: Data?) {
        lock.lock()
        storedRequest = request
        if let body {
            storedBodies.append(body)
        }
        lock.unlock()
    }

    func load() -> URLRequest? {
        lock.lock()
        defer { lock.unlock() }
        return storedRequest
    }

    func loadBodies() -> [Data] {
        lock.lock()
        defer { lock.unlock() }
        return storedBodies
    }
}

private func requestBody(_ request: URLRequest) -> Data? {
    if let body = request.httpBody {
        return body
    }
    guard let stream = request.httpBodyStream else {
        return nil
    }
    stream.open()
    defer { stream.close() }
    var data = Data()
    var buffer = [UInt8](repeating: 0, count: 4096)
    while stream.hasBytesAvailable {
        let count = stream.read(&buffer, maxLength: buffer.count)
        if count <= 0 {
            break
        }
        data.append(buffer, count: count)
    }
    return data
}

private final class APIRequestMockURLProtocol: URLProtocol {
    nonisolated(unsafe) static var handler: (@Sendable (URLRequest) throws -> (HTTPURLResponse, Data))?

    override class func canInit(with request: URLRequest) -> Bool {
        true
    }

    override class func canonicalRequest(for request: URLRequest) -> URLRequest {
        request
    }

    override func startLoading() {
        guard let handler = Self.handler else {
            client?.urlProtocol(self, didFailWithError: URLError(.badServerResponse))
            return
        }
        do {
            let (response, data) = try handler(request)
            client?.urlProtocol(self, didReceive: response, cacheStoragePolicy: .notAllowed)
            client?.urlProtocol(self, didLoad: data)
            client?.urlProtocolDidFinishLoading(self)
        } catch {
            client?.urlProtocol(self, didFailWithError: error)
        }
    }

    override func stopLoading() {}
}
