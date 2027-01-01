import Foundation
import Testing
@testable import Longhouse

struct SessionModelsTests {
    @Test
    func agentHandoffDecodesOriginChoicesAndPreview() throws {
        let target = """
        {"device_id":"desktop","machine_name":"Desktop","online":true,"is_origin":true,
         "mechanism":"in_place","default_cwd":"/work","workspaces":[],"provider_available":false,
         "other_providers":["codex","pi"]}
        """
        let preview = """
        {"text":"History","estimated_tokens":120,"digest":"reviewed"}
        """
        let origin = try JSONDecoder.snakeCase.decode(SessionContinuationTarget.self, from: Data(target.utf8))
        #expect(origin.otherProviders == ["codex", "pi"])
        let brief = try JSONDecoder.snakeCase.decode(AgentHandoffPreview.self, from: Data(preview.utf8))
        #expect(brief.estimatedTokens == 120)
        #expect(brief.digest == "reviewed")
    }

    @Test
    func productionLiveCatalogWorkspaceEventDecodesBeforeDurability() throws {
        let json = """
        {
          "session_id": "66642747-7977-464a-9073-d9bbb6102ac3",
          "latest_event_id": -7,
          "server_now_ms": 1784251909243,
          "server_fanout_at_ms": 1784251909243,
          "catalog_commit_seq": 41,
          "pubsub_seq": 9,
          "stream_epoch": "runtime-b",
          "transcript_preview": {
            "event_id": 7,
            "text": "visible before durability",
            "role": "assistant",
            "tool_name": null,
            "tool_input_json": null,
            "tool_output_text": null,
            "tool_call_id": null,
            "tool_call_state": null,
            "event_origin": "live_provisional",
            "timestamp": "2026-07-17T01:31:49.243Z",
            "is_provisional": true,
            "is_complete": false,
            "content_cursor": "console:turn:7",
            "is_stale": false,
            "stale_reason": null
          }
        }
        """.data(using: .utf8)!

        let event = try JSONDecoder().decode(SessionWorkspaceStream.WorkspaceChanged.self, from: json)
        #expect(event.latest_event_id == -7)
        #expect(event.catalog_commit_seq == 41)
        #expect(event.stream_epoch == "runtime-b")
        #expect(event.transcript_preview?.text == "visible before durability")
        #expect(event.transcript_preview?.is_provisional == true)
    }

    @Test
    func restartEpochsSurviveConnectedAndReplayGapDecoding() throws {
        let connected = try JSONDecoder().decode(
            SessionWorkspaceStream.Connected.self,
            from: Data(#"{"session_id":"session-1","stream_epoch":"runtime-b","runtime_epoch":"runtime-b","admission":"pending"}"#.utf8)
        )
        let gap = try JSONDecoder().decode(
            SessionWorkspaceStream.ReplayGap.self,
            from: Data(#"{"session_id":"session-1","requested_seq":17,"earliest_seq":null,"latest_seq":0,"reason":"epoch_changed","stream_epoch":"runtime-b"}"#.utf8)
        )
        #expect(connected.stream_epoch == "runtime-b")
        #expect(connected.runtime_epoch == "runtime-b")
        #expect(connected.admission == .pending)
        #expect(gap.stream_epoch == "runtime-b")
    }

    private func runtimeDisplay(activityRecency: String, lifecycle: String = "open") -> SessionRuntimeDisplay {
        SessionRuntimeDisplay(
            truthTier: "managed-local",
            signalTier: "phase_signal",
            state: "running",
            tone: "running",
            headline: "Using Codex",
            detail: nil,
            phaseLabel: "Using Codex",
            compactToolLabel: "Codex",
            isLive: activityRecency == "live" || activityRecency == "recent",
            isExecuting: true,
            needsAttention: false,
            isIdle: false,
            isStalled: false,
            isManagedLocalTruth: true,
            hasSignal: true,
            controlPath: "managed",
            activityRecency: activityRecency,
            lifecycle: lifecycle,
            hostState: "online",
            terminalReason: nil
        )
    }

    private func timelineSummary(
        activityRecency: String,
        lifecycle: String = "open",
        status: TimelineStatusPresentation? = nil
    ) -> SessionSummary {
        let closed = lifecycle == "closed"
        let facts = makeSessionStateFacts(
            activity: closed ? "unknown" : "executing",
            closed: closed,
            tool: "Codex"
        )
        return SessionSummary(
            id: "timeline-stale-contract",
            title: "Managed idle session",
            presenceState: "idle",
            provider: "codex",
            project: "zerg",
            lastActivityAt: "2026-07-10T00:47:16Z",
            runtimeDisplay: runtimeDisplay(activityRecency: activityRecency, lifecycle: lifecycle),
            timelineCard: status.map {
                TimelineCardPresentation(
                    ownership: TimelineBadgePresentation(label: "Managed", tone: "neutral"),
                    status: $0,
                    borderTone: $0.tone
                )
            },
            stateFacts: facts
        )
    }


    @Test
    func timelineSummaryBuildsImmediateIdentitySubtitle() {
        let summary = SessionSummary(
            id: "session-identity",
            title: "Meeting prep",
            presenceState: "idle",
            provider: "codex",
            project: "zerg",
            lastActivityAt: nil,
            deviceId: "clifford",
            homeLabel: "On this Mac",
            runtimeDisplay: runtimeDisplay(activityRecency: "stale")
        )

        #expect(summary.identitySubtitle == "zerg · clifford")
    }

    /// The open session's title carries the place and the context in use. Crons take the
    /// context's place when there is none, and a rate limit shows only when it is close.
    @Test
    func titleNamesThePlaceAndFallsBackToCrons() {
        var detail = ChatUITestWorkspaceClient.makeDetail(
            sessionID: "s", events: [], title: ChatUITestWorkspaceClient.titleForFixture("claude-fidelity")
        )
        #expect(detail.identitySubtitle == "control-plane · cinder")
        #expect(detail.usageLatest?.contextPercent == 13)
        #expect(detail.usageLatest?.highestPressingLimit == "5h 84%")

        detail.usageLatest = SessionUsageLatest(
            label: "Opus", rateLimits: [SessionRateLimit(kind: "5h", percentUsed: 74, resetsAt: nil)]
        )
        #expect(detail.identitySubtitle == "control-plane · cinder · 1 cron")
        #expect(detail.usageLatest?.contextPercent == nil)
        #expect(detail.usageLatest?.highestPressingLimit == nil)
    }
    @Test
    func timelineStaleAnnotationFollowsServerStatusTone() {
        let ready = timelineSummary(
            activityRecency: "stale",
            status: TimelineStatusPresentation(label: "Activity unknown", seenAt: nil, seenAtPrefix: "Checked", tone: "quiet")
        )
        let noSignal = timelineSummary(
            activityRecency: "stale",
            status: TimelineStatusPresentation(
                label: "No live signal",
                seenAt: "2026-07-10T00:47:16Z",
                seenAtPrefix: "Last signal",
                tone: "inactive"
            )
        )
        let closed = timelineSummary(
            activityRecency: "stale",
            lifecycle: "closed",
            status: TimelineStatusPresentation(label: "Closed", seenAt: nil, seenAtPrefix: "Closed", tone: "closed")
        )
        let legacy = timelineSummary(activityRecency: "stale")

        #expect(!ready.shouldAnnotateTimelineStatusAsStale)
        #expect(!noSignal.shouldAnnotateTimelineStatusAsStale)
        #expect(!closed.shouldAnnotateTimelineStatusAsStale)
        #expect(!legacy.shouldAnnotateTimelineStatusAsStale)
    }

    private func apiSessionJSON(id: String = "session-card-contract") -> String {
        """
        {
          "id": "\(id)",
          "summary_title": "Timeline contract",
          "summary": "Backend emits card presentation.",
          "status": "idle",
          "presence_state": "needs_user",
          "presence_tool": null,
          "active_tool": null,
          "display_phase": "Idle",
          "user_state": "active",
          "provider": "claude",
          "project": "zerg",
          "git_branch": "main",
          "started_at": "2026-04-25T19:00:00Z",
          "ended_at": null,
          "home_label": "On this Mac",
          "timeline_anchor_at": "2026-04-25T20:00:00Z",
          "last_activity_at": "2026-04-25T20:00:00Z",
          "user_messages": 3,
          "assistant_messages": 2,
          "tool_calls": 4,
          "thread_root_session_id": "\(id)",
          "thread_head_session_id": "\(id)",
          "thread_continuation_count": 0,
          "capabilities": {
            "live_control_available": true,
            "host_reattach_available": true,
            "reply_to_live_session_available": true
          },
          "session_state": {
            "state_contract_version": 1,
            "presentation_policy_version": 1,
            "mode": "helm",
            "disposition": {"state": "open"},
            "run": {"lifecycle": "running"},
            "activity": {"state": "quiescent"},
            "control": {
              "ownership": "owned",
              "connection": "connected",
              "actions": {
                "start_turn": {"state": "unavailable", "reason": "not_console"},
                "send_input": {"state": "available"},
                "interrupt": {"state": "available"},
                "terminate": {"state": "available"},
                "reattach": {"state": "unavailable", "reason": "already_connected"},
                "resume": {"state": "unavailable", "reason": "already_connected"}
              }
            },
            "transcript": {"convergence": "current", "searchable": true, "live_observation": true},
            "host": {"state": "online"},
            "presentation": {
              "primary": {"key": "idle", "label": "Idle", "tone": "idle"},
              "signal": {"state": "quiet", "valid_until": null},
              "access": {"key": "live_control", "label": "Live control", "tone": "live"}
            }
          },
          "runtime_display": {
            "truth_tier": "managed-local",
            "signal_tier": "phase_signal",
            "state": "needs_user",
            "tone": "idle",
            "headline": "Idle",
            "detail": "Waiting for next prompt",
            "phase_label": "Idle",
            "compact_tool_label": null,
            "is_live": false,
            "is_executing": false,
            "needs_attention": false,
            "is_idle": true,
            "is_stalled": false,
            "is_managed_local_truth": true,
            "has_signal": true,
            "control_path": "managed",
            "activity_recency": "live",
            "lifecycle": "open",
            "host_state": "online",
            "terminal_reason": null
          },
          "timeline_card": {
            "ownership": {"label": "Managed", "tone": "neutral"},
            "status": {"label": "Idle", "tone": "idle", "seen_at": null, "seen_at_prefix": "Updated"},
            "border_tone": "idle"
          }
        }
        """
    }

    @Test
    func canonicalActivityPreservesRawEvidenceAndUnknownAccessibility() throws {
        var object = try #require(JSONSerialization.jsonObject(with: Data(apiSessionJSON().utf8)) as? [String: Any])
        var state = try #require(object["session_state"] as? [String: Any])
        var activity = try #require(state["activity"] as? [String: Any])
        activity["state"] = "unknown"
        activity["raw_kind"] = "provider_future_phase"
        activity["source"] = "claude_native_channel"
        state["activity"] = activity
        object["session_state"] = state
        let data = try JSONSerialization.data(withJSONObject: object)

        let detail = try JSONDecoder.snakeCase.decode(APISessionResponse.self, from: data).sessionDetail
        #expect(detail.stateFacts.activityRawKind == "provider_future_phase")
        #expect(detail.stateFacts.activitySource == "claude_native_channel")

        let summary = timelineSummary(activityRecency: "none")
        let unknown = SessionSummary(
            id: summary.id,
            title: summary.title,
            presenceState: summary.presenceState,
            provider: summary.provider,
            project: summary.project,
            lastActivityAt: summary.lastActivityAt,
            runtimeDisplay: summary.runtimeDisplay,
            timelineCard: summary.timelineCard,
            stateFacts: makeSessionStateFacts(activity: "unknown")
        )
        #expect(TimelineSignal.resolve(for: unknown) == .unknown)
        #expect(unknown.spokenStatusLabel() == "Activity unknown")
    }

    @Test
    func helmIdleOverrideReadsQuietNotUnknown() {
        // Mirrors the server's Helm idle-persistence override
        // (session_state_contract._primary) and web's resolveTimelineSignal:
        // activityState itself is "unknown" (its own short window expired),
        // but a fresher control lease/terminal kept the server's presentation
        // plain "Idle". The dot must agree with that label instead of
        // independently re-deriving "unknown" from the raw activity state.
        let base = timelineSummary(activityRecency: "none")
        let helmIdle = SessionSummary(
            id: base.id,
            title: base.title,
            presenceState: base.presenceState,
            provider: base.provider,
            project: base.project,
            lastActivityAt: base.lastActivityAt,
            runtimeDisplay: base.runtimeDisplay,
            timelineCard: base.timelineCard,
            stateFacts: makeSessionStateFacts(
                activity: "unknown",
                primaryOverride: SessionStateLabel(key: "idle", label: "Idle", tone: "idle", observedAt: nil)
            )
        )
        let signal = TimelineSignal.resolve(for: helmIdle)
        #expect(signal == .quiet)
        #expect(helmIdle.spokenStatusLabel() == "Idle")

        // Without the override (ordinary stale activity, e.g. a stale
        // "thinking"/"running"), the row still reads unknown.
        let ordinaryStale = SessionSummary(
            id: base.id,
            title: base.title,
            presenceState: base.presenceState,
            provider: base.provider,
            project: base.project,
            lastActivityAt: base.lastActivityAt,
            runtimeDisplay: base.runtimeDisplay,
            timelineCard: base.timelineCard,
            stateFacts: makeSessionStateFacts(activity: "unknown")
        )
        #expect(TimelineSignal.resolve(for: ordinaryStale) == .unknown)
    }

    @Test
    func delegatedTimelineSignalUsesItsOwnClockAndPreservesParentAndInteractionPrecedence() {
        let base = timelineSummary(activityRecency: "none")
        let now = LonghouseDateParser.parse("2026-09-25T16:05:00Z")!
        let primary = SessionStateLabel(key: "delegated_work", label: "Background · 1 agent", tone: "active", observedAt: nil)
        var facts = makeSessionStateFacts(
            activity: "quiescent",
            workingSet: "open",
            activityValidUntil: "2026-09-25T16:01:00Z",
            primaryOverride: primary
        )
        facts.delegation = SessionDelegationFacts(
            state: "pending", count: 1, kinds: ["subagent": 1], source: "claude_hook",
            observedAt: "2026-09-25T16:00:00Z", validUntil: "2026-09-25T16:30:00Z", items: nil
        )
        facts = facts.withMirroredSignal()
        func summary(_ facts: SessionStateFacts) -> SessionSummary {
            SessionSummary(
                id: base.id, title: base.title, presenceState: base.presenceState,
                provider: base.provider, project: base.project, lastActivityAt: base.lastActivityAt,
                runtimeDisplay: base.runtimeDisplay, stateFacts: facts
            )
        }
        #expect(TimelineSignal.resolve(for: summary(facts), asOf: now) == .working)
        #expect(!facts.workClaimExpired(asOf: now))
        let expired = LonghouseDateParser.parse("2026-09-25T16:31:00Z")!
        #expect(TimelineSignal.resolve(for: summary(facts), asOf: expired) == .unknown)
        #expect(summary(facts).spokenStatusLabel(asOf: expired) != primary.label)

        var interaction = makeSessionStateFacts(
            activity: "quiescent", pendingInteractionKind: "question",
            activityValidUntil: "2026-09-25T16:01:00Z"
        )
        interaction.delegation = facts.delegation
        #expect(TimelineSignal.resolve(for: summary(interaction), asOf: expired) == .attention)
        #expect(TimelineSignal.resolve(for: summary(interaction), suppressed: true, asOf: now) == .quiet)
    }

    /// VoiceOver says the server's label verbatim while the work claim is
    /// fresh, and the ledger's "Activity uncertain" once its window passed on
    /// the reader's clock -- never a cached "Using Bash".
    @Test
    func spokenStatusIsTheServedLabelWhileItsEvidenceIsFresh() {
        let base = timelineSummary(activityRecency: "none")
        func summary(_ facts: SessionStateFacts) -> SessionSummary {
            SessionSummary(
                id: base.id,
                title: base.title,
                presenceState: base.presenceState,
                provider: base.provider,
                project: base.project,
                lastActivityAt: base.lastActivityAt,
                runtimeDisplay: base.runtimeDisplay,
                timelineCard: base.timelineCard,
                stateFacts: facts
            )
        }
        let now = LonghouseDateParser.parse("2026-08-23T12:05:00Z")!
        let fresh = summary(makeSessionStateFacts(activity: "executing", tool: "Bash", activityValidUntil: "2026-08-23T12:10:00Z"))
        #expect(fresh.spokenStatusLabel(asOf: now) == "Using Bash")
        let thinking = summary(makeSessionStateFacts(activity: "thinking", activityValidUntil: "2026-08-23T12:10:00Z"))
        #expect(thinking.spokenStatusLabel(asOf: now) == "Thinking")

        let later = LonghouseDateParser.parse("2026-08-23T22:10:00Z")!

        for (key, label) in [
            ("ended", "Run failed"),
            ("launch_failed", "Launch failed"),
            ("provider_error", "Usage limit reached"),
        ] {
            let failed = makeSessionStateFacts(
                activity: "unknown",
                activityValidUntil: "2026-08-23T12:01:00Z",
                primaryOverride: SessionStateLabel(key: key, label: label, tone: "blocked", observedAt: nil)
            )
            #expect(summary(failed).spokenStatusLabel(asOf: later) == label)
        }
        #expect(fresh.spokenStatusLabel(asOf: later) == "Activity uncertain")
        // Quiet states carry no work claim to expire.
        let idle = summary(makeSessionStateFacts(activity: "quiescent", activityValidUntil: "2026-08-23T12:10:00Z"))
        #expect(idle.spokenStatusLabel(asOf: later) == "Idle")
        let closed = summary(makeSessionStateFacts(activity: "executing", closed: true, activityValidUntil: "2026-08-23T12:10:00Z"))
        #expect(closed.spokenStatusLabel(asOf: later) == "Closed")

        // An older host or cache without the served signal holds no valid
        // claim: an open row is spoken as uncertain, a closed one as closed.
        var unsignalledFacts = makeSessionStateFacts(activity: "executing", tool: "Bash", activityValidUntil: "2026-08-23T12:10:00Z")
        unsignalledFacts.signal = nil
        #expect(summary(unsignalledFacts).spokenStatusLabel(asOf: now) == "Activity uncertain")
        var unsignalledClosed = makeSessionStateFacts(activity: "executing", closed: true, activityValidUntil: "2026-08-23T12:10:00Z")
        unsignalledClosed.signal = nil
        #expect(summary(unsignalledClosed).spokenStatusLabel(asOf: now) == "Closed")
        let closedFailure = makeSessionStateFacts(
            activity: "unknown",
            closed: true,
            primaryOverride: SessionStateLabel(key: "ended", label: "Run failed", tone: "blocked", observedAt: nil)
        )
        #expect(closedFailure.terminalFailureLabel == nil)
        #expect(summary(closedFailure).spokenStatusLabel(asOf: later) == "Closed")
        let crashed = makeSessionStateFacts(
            activity: "unknown",
            primaryOverride: SessionStateLabel(key: "provider_error", label: "Provider crashed", tone: "blocked", observedAt: nil)
        )
        #expect(crashed.terminalFailureLabel == "Provider crashed")
        #expect(!crashed.modelUnavailable)
        let missingModel = makeSessionStateFacts(
            activity: "unknown",
            primaryOverride: SessionStateLabel(key: "provider_model_unavailable", label: "Model unavailable", tone: "blocked", observedAt: nil)
        )
        #expect(missingModel.terminalFailureLabel == "Model unavailable")
        #expect(missingModel.modelUnavailable)
        #expect(!makeSessionStateFacts(
            activity: "unknown",
            closed: true,
            primaryOverride: SessionStateLabel(key: "provider_model_unavailable", label: "Model unavailable", tone: "blocked", observedAt: nil)
        ).modelUnavailable)
    }

    @Test
    func projectLabelIsAbsentRatherThanInvented() {
        let base = timelineSummary(activityRecency: "none")

        func summary(project: String?) -> SessionSummary {
            SessionSummary(
                id: base.id,
                title: base.title,
                presenceState: base.presenceState,
                provider: base.provider,
                project: project,
                lastActivityAt: base.lastActivityAt,
                runtimeDisplay: base.runtimeDisplay,
                timelineCard: base.timelineCard,
                stateFacts: base.stateFacts
            )
        }

        // A session whose provider keeps cwd outside the transcript has no
        // project at all. The timeline omits the label; it never asserts one.
        #expect(summary(project: nil).projectLabel == nil)
        #expect(summary(project: "").projectLabel == nil)
        #expect(summary(project: "   ").projectLabel == nil)
        #expect(summary(project: "g55").projectLabel == "g55")
        #expect(summary(project: " g55 ").projectLabel == "g55")
    }

    @Test
    func sessionDetailCarriesTheServersSignInNotice() throws {
        let notice = "Claude on cinder needs you to sign in again. Sign in there, or messages will not reach Claude."
        let withNotice = apiSessionJSON().replacingOccurrences(
            of: #""home_label": "On this Mac","#,
            with: #""home_label": "On this Mac", "provider_sign_in_notice": "\#(notice)","#
        )
        let warned = try JSONDecoder.snakeCase
            .decodeSessionFixture(APISessionResponse.self, from: Data(withNotice.utf8))
            .sessionDetail
        let quiet = try JSONDecoder.snakeCase
            .decodeSessionFixture(APISessionResponse.self, from: Data(apiSessionJSON().utf8))
            .sessionDetail

        #expect(warned.providerSignInNotice == notice)
        #expect(quiet.providerSignInNotice == nil)
    }

    @Test
    func sessionDetailDecodesActivePauseRequest() throws {
        let pauseRequestJSON = """
        {
          "id": "pause-storage",
          "session_id": "session-card-contract",
          "runtime_key": "codex:session-card-contract",
          "kind": "structured_question",
          "status": "pending",
          "provider": "codex",
          "can_respond": true,
          "title": "Choose storage",
          "summary": "Codex needs a storage decision.",
          "tool_name": "requestUserInput",
          "questions": [
            {
              "id": "storage",
              "header": "Storage",
              "question": "Which storage backend should I implement?",
              "multi_select": false,
              "options": [
                {"label": "SQLite", "description": "Keep it local.", "value": "sqlite"},
                {"label": "Postgres", "description": "Use managed DB.", "value": "postgres"}
              ]
            }
          ],
          "occurred_at": "2026-04-25T20:01:00Z",
          "last_seen_at": "2026-04-25T20:01:05Z",
          "resolved_at": null,
          "expires_at": null
        }
        """
        let json = apiSessionJSON()
            .replacingOccurrences(
                of: #""activity": {"state": "quiescent"}"#,
                with: #""activity": {"state": "blocked"}, "pending_interaction": {"id": "pause-storage", "kind": "structured_question", "can_respond": true}"#
            )
            .replacingOccurrences(
                of: #""primary": {"key": "idle", "label": "Idle", "tone": "idle"}"#,
                with: #""primary": {"key": "needs_answer", "label": "Needs answer", "tone": "blocked"}"#
            )
            .replacingOccurrences(
                of: #""signal": {"state": "quiet", "valid_until": null}"#,
                with: #""signal": {"state": "attention", "valid_until": null}"#
            )
            .replacingOccurrences(of: #""headline": "Idle","#, with: #""headline": "Needs answer","#)
            .replacingOccurrences(of: #""detail": "Waiting for next prompt","#, with: #""detail": "Codex needs a storage decision.","#)
            .replacingOccurrences(of: #""phase_label": "Idle","#, with: #""phase_label": "Needs answer","#)
            .replacingOccurrences(of: #""needs_attention": false,"#, with: #""needs_attention": true,"#)
            .replacingOccurrences(
                of: #""terminal_reason": null"#,
                with: #""terminal_reason": null, "pause_request": \#(pauseRequestJSON)"#
            )
        let decoded = try JSONDecoder.snakeCase.decodeSessionFixture(APISessionResponse.self, from: Data(json.utf8)).sessionDetail
        let pauseRequest = try #require(decoded.activePauseRequest)

        #expect(decoded.runtimeDisplay.needsAttention)
        #expect(pauseRequest.id == "pause-storage")
        #expect(pauseRequest.canRespond)
        #expect(pauseRequest.questions.first?.id == "storage")
        #expect(pauseRequest.questions.first?.options.first?.label == "SQLite")
        #expect(pauseRequest.questions.first?.options.first?.value == "sqlite")
    }

    @Test
    func runtimeDockExpandsOnlyForAnswerableInteractions() throws {
        let now = LonghouseDateParser.parse("2026-09-25T16:05:00Z")!
        for canRespond in [false, true] {
            let response = canRespond ? "true" : "false"
            let interaction = #""activity": {"state": "quiescent"}, "pending_interaction": {"id": "pause-dock", "kind": "question", "can_respond": \#(response)}"#
            var json = apiSessionJSON()
                .replacingOccurrences(of: #""activity": {"state": "quiescent"}"#, with: interaction)
            if canRespond {
                json = json
                    .replacingOccurrences(
                        of: #""primary": {"key": "idle", "label": "Idle", "tone": "idle"}"#,
                        with: #""primary": {"key": "needs_answer", "label": "Needs answer", "tone": "blocked"}"#
                    )
                    .replacingOccurrences(
                        of: #""signal": {"state": "quiet", "valid_until": null}"#,
                        with: #""signal": {"state": "attention", "valid_until": null}"#
                    )
            }
            let detail = try JSONDecoder.snakeCase
                .decodeSessionFixture(APISessionResponse.self, from: Data(json.utf8))
                .sessionDetail
            let ledger = detail.ledgerEvidence(asOf: now)

            #expect(sessionRuntimeDockShouldExpand(detail: detail, ledger: ledger) == canRespond)
        }
    }

    /// The transcript's live line says what the agent is doing, so the dock says only that a
    /// turn runs. Every state the live line has no word for keeps the server's own label.
    @Test
    func runtimeDockLeavesTheStepOfAPlainTurnToTheLiveLine() throws {
        func detail(primary key: String) throws -> SessionDetail {
            let json = apiSessionJSON().replacingOccurrences(
                of: #""primary": {"key": "idle", "label": "Idle", "tone": "idle"}"#,
                with: #""primary": {"key": "\#(key)", "label": "Served label", "tone": "thinking"}"#
            )
            let detail = try JSONDecoder.snakeCase
                .decodeSessionFixture(APISessionResponse.self, from: Data(json.utf8))
                .sessionDetail
            #expect(detail.stateFacts.primary?.key == key)
            return detail
        }
        for key in ["thinking", "executing", "compacting"] {
            let working = try detail(primary: key)
            #expect(sessionRuntimeDockTurnLabel(detail: working, ledger: .working, hasClock: true) == "Turn")
            #expect(sessionRuntimeDockTurnLabel(detail: working, ledger: .working, hasClock: false) == "Working")
            #expect(sessionRuntimeDockTurnLabel(detail: working, ledger: .uncertain, hasClock: true) == nil)
        }
        for key in ["delegated_work", "needs_approval", "stalled", "idle"] {
            #expect(sessionRuntimeDockTurnLabel(detail: try detail(primary: key), ledger: .working, hasClock: true) == nil)
        }
    }

    @Test
    func runtimeDockDoesNotExpandForControlFaultWhenUnavailableFooterOwnsMessage() throws {
        let detail = try makeConsoleDetail(
            startTurnReason: "machine_offline",
            controlConnection: "disconnected",
            accessLabel: SessionStateLabel(
                key: "machine_offline",
                label: "Machine offline",
                tone: "degraded",
                observedAt: nil
            ),
            servedReason: "The machine running this session is offline. Sending resumes when it reconnects."
        )
        #expect(detail.controlBlock == .machineOffline)
        #expect(!SessionComposerControlState.isVisible(for: detail))
        #expect(!sessionRuntimeDockShouldExpand(detail: detail, ledger: .quiet))
    }


    @Test
    func sessionDetailDoesNotOfferUnanswerablePauseRequest() throws {
        let pauseRequestJSON = """
        {
          "id": "pause-unanswerable",
          "session_id": "session-card-contract",
          "runtime_key": "claude:session-card-contract",
          "kind": "structured_question",
          "status": "pending",
          "provider": "claude",
          "can_respond": false,
          "title": "Choose storage",
          "summary": "No response can be sent.",
          "tool_name": "requestUserInput",
          "questions": [],
          "occurred_at": "2026-04-25T20:01:00Z",
          "last_seen_at": "2026-04-25T20:01:05Z",
          "resolved_at": null,
          "expires_at": null
        }
        """
        let json = apiSessionJSON()
            .replacingOccurrences(
                of: #""activity": {"state": "quiescent"}"#,
                with: #""activity": {"state": "quiescent"}, "pending_interaction": {"id": "pause-unanswerable", "kind": "question", "can_respond": false}"#
            )
            .replacingOccurrences(
                of: #""terminal_reason": null"#,
                with: #""terminal_reason": null, "pause_request": \#(pauseRequestJSON)"#
            )
        let detail = try JSONDecoder.snakeCase
            .decodeSessionFixture(APISessionResponse.self, from: Data(json.utf8))
            .sessionDetail

        #expect(detail.activePauseRequest == nil)
        #expect(detail.shouldShowAttentionFallback == false)
    }

    @Test
    func sessionDetailDoesNotShowAttentionFallbackForTerminalFailure() throws {
        let json = apiSessionJSON()
            .replacingOccurrences(
                of: #""run": {"lifecycle": "running"}"#,
                with: #""run": {"lifecycle": "ended", "end_reason": "run_failed"}"#
            )
            .replacingOccurrences(
                of: #""activity": {"state": "quiescent"}"#,
                with: #""activity": {"state": "blocked"}, "pending_interaction": {"id": "pause-failed", "kind": "question", "can_respond": false}"#
            )
            .replacingOccurrences(
                of: #""primary": {"key": "idle", "label": "Idle", "tone": "idle"}"#,
                with: #""primary": {"key": "ended", "label": "Run failed", "tone": "blocked"}"#
            )
            .replacingOccurrences(
                of: #""signal": {"state": "quiet", "valid_until": null}"#,
                with: #""signal": {"state": "attention", "valid_until": null}"#
            )
            .replacingOccurrences(of: #""state": "needs_user","#, with: #""state": "blocked","#)
            .replacingOccurrences(of: #""tone": "idle","#, with: #""tone": "blocked","#)
            .replacingOccurrences(of: #""headline": "Idle","#, with: #""headline": "Run failed","#)
            .replacingOccurrences(of: #""detail": "Waiting for next prompt","#, with: #""detail": "The process exited with an error.","#)
            .replacingOccurrences(of: #""phase_label": "Idle","#, with: #""phase_label": "Run failed","#)
            .replacingOccurrences(of: #""needs_attention": false,"#, with: #""needs_attention": true,"#)
            .replacingOccurrences(of: #""is_idle": true,"#, with: #""is_idle": false,"#)
            .replacingOccurrences(of: #""terminal_reason": null"#, with: #""terminal_reason": "provider_exit""#)
        let detail = try JSONDecoder.snakeCase
            .decodeSessionFixture(APISessionResponse.self, from: Data(json.utf8))
            .sessionDetail

        #expect(detail.stateFacts.terminalFailureLabel == "Run failed")
        #expect(detail.shouldShowAttentionFallback == false)
    }

    @Test
    func sessionDetailShowsAttentionFallbackWhenAServedQuestionHasNoPauseRequest() throws {
        let json = apiSessionJSON()
            .replacingOccurrences(
                of: #""activity": {"state": "quiescent"}"#,
                with: #""activity": {"state": "quiescent"}, "pending_interaction": {"id": "pause-missing", "kind": "question", "can_respond": true}"#
            )
            .replacingOccurrences(
                of: #""primary": {"key": "idle", "label": "Idle", "tone": "idle"}"#,
                with: #""primary": {"key": "needs_answer", "label": "Needs answer", "tone": "blocked"}"#
            )
            .replacingOccurrences(
                of: #""signal": {"state": "quiet", "valid_until": null}"#,
                with: #""signal": {"state": "attention", "valid_until": null}"#
            )
        let detail = try JSONDecoder.snakeCase
            .decodeSessionFixture(APISessionResponse.self, from: Data(json.utf8))
            .sessionDetail

        #expect(detail.activePauseRequest == nil)
        #expect(detail.shouldShowAttentionFallback)
    }

    @Test
    func sessionDetailDoesNotShowAttentionFallbackForBlockedActivityAlone() throws {
        let json = apiSessionJSON()
            .replacingOccurrences(
                of: #""activity": {"state": "quiescent"}"#,
                with: #""activity": {"state": "blocked"}"#
            )
            .replacingOccurrences(
                of: #""primary": {"key": "idle", "label": "Idle", "tone": "idle"}"#,
                with: #""primary": {"key": "activity_unknown", "label": "Activity unknown", "tone": "quiet"}"#
            )
            .replacingOccurrences(
                of: #""signal": {"state": "quiet", "valid_until": null}"#,
                with: #""signal": {"state": "unknown", "valid_until": null}"#
            )
        let detail = try JSONDecoder.snakeCase
            .decodeSessionFixture(APISessionResponse.self, from: Data(json.utf8))
            .sessionDetail

        #expect(detail.stateFacts.activityState == "blocked")
        #expect(detail.stateFacts.hasAnswerablePendingInteraction == false)
        #expect(detail.shouldShowAttentionFallback == false)
    }

    @Test
    func workspaceStreamStateDeltaDecodesSessionDetailInline() throws {
        let sessionJSON = apiSessionJSON()
        let frameJSON = """
        {
          "session_id": "session-1",
          "pubsub_seq": 42,
          "server_now_ms": 1764810000000,
          "state": {
            "session": \(sessionJSON),
            "transcript_revision": 7,
            "workspace_revision": {"fingerprint": "rev-7", "latest_event_id": 0}
          }
        }
        """
        let frame = try JSONDecoder.snakeCase.decode(
            SessionWorkspaceStream.StateDeltaFrame.self,
            from: Data(frameJSON.utf8)
        )
        #expect(frame.sessionId == "session-1")
        #expect(frame.pubsubSeq == 42)
        #expect(frame.state.session.sessionDetail.id == frame.state.session.id)
    }

    @Test
    func sessionDetailDisplayTitleUsesTimelineTitle() throws {
        let json = apiSessionJSON()
            .replacingOccurrences(
                of: #""summary_title": "Timeline contract","#,
                with: #""summary_title": "Now wiring retries", "timeline_title": "Open menu bar sessions","#
            )
        let decoded = try JSONDecoder.snakeCase.decodeSessionFixture(APISessionResponse.self, from: Data(json.utf8)).sessionDetail

        #expect(decoded.displayTitle == "Open menu bar sessions")
    }

    @Test
    func sessionDetailHasNoClientTitleLadder() throws {
        // The server always serves timeline_title; summary_title and the first
        // message are its inputs, not a second ladder in the app.
        let json = apiSessionJSON()
            .replacingOccurrences(
                of: #""summary_title": "Timeline contract","#,
                with: #""summary_title": "Generated", "timeline_title": null, "first_user_message": "Fix the menu bar hover lag","#
            )
        let decoded = try JSONDecoder.snakeCase.decodeSessionFixture(APISessionResponse.self, from: Data(json.utf8)).sessionDetail

        #expect(decoded.displayTitle == "Untitled session")
    }

    @Test
    func sessionWorkspaceDecodesThreadProjectionEventsAndSeams() throws {
        let json = """
        {
          "session": {
            "id": "session-child",
            "provider": "codex",
            "project": "zerg",
            "cwd": "/Users/example/git/zerg",
            "git_branch": "main",
            "summary": "Move iOS to workspace",
            "summary_title": "iOS Workspace",
            "presence_state": "idle",
            "presence_tool": null,
            "user_state": "active",
            "status": "idle",
            "last_activity_at": "2026-05-02T20:00:00Z",
            "display_phase": "Idle",
            "active_tool": null,
            "home_label": "On this Mac",
            "origin_label": "On this Mac",
            "capabilities": {
              "live_control_available": true,
              "host_reattach_available": true,
              "reply_to_live_session_available": true,
              "can_follow_up": true,
              "can_steer_active_turn": false,
              "display_label": "Live on this Mac",
              "display_detail": "Longhouse can send prompts into this live session.",
              "display_tone": "success"
            },
            "runtime_display": {
              "truth_tier": "managed-local",
              "signal_tier": "phase_signal",
              "state": "idle",
              "tone": "idle",
              "headline": "Idle",
              "detail": null,
              "phase_label": "Idle",
              "compact_tool_label": null,
              "is_live": false,
              "is_executing": false,
              "needs_attention": false,
              "is_idle": true,
              "is_stalled": false,
              "is_managed_local_truth": true,
              "has_signal": true,
              "control_path": "managed",
              "activity_recency": "recent",
              "lifecycle": "open",
              "host_state": "online",
              "terminal_reason": null
            }
          },
          "thread": {
            "root_session_id": "session-root",
            "head_session_id": "session-child",
            "sessions": [
              {
                "id": "session-child",
                "provider": "codex",
                "project": "zerg",
                "user_state": "active",
                "capabilities": {
                  "live_control_available": true,
                  "host_reattach_available": true,
                  "reply_to_live_session_available": true
                },
                "runtime_display": {
                  "truth_tier": "managed-local",
                  "signal_tier": "phase_signal",
                  "state": "idle",
                  "tone": "idle",
                  "headline": "Idle",
                  "detail": null,
                  "phase_label": "Idle",
                  "compact_tool_label": null,
                  "is_live": false,
                  "is_executing": false,
                  "needs_attention": false,
                  "is_idle": true,
                  "is_stalled": false,
                  "is_managed_local_truth": true,
                  "has_signal": true,
                  "control_path": "managed",
                  "activity_recency": "recent",
                  "lifecycle": "open",
                  "host_state": "online",
                  "terminal_reason": null
                }
              }
            ]
          },
          "projection": {
            "root_session_id": "session-root",
            "focus_session_id": "session-child",
            "head_session_id": "session-child",
            "path_session_ids": ["session-root", "session-child"],
            "items": [
              {
                "kind": "event",
                "session_id": "session-root",
                "timestamp": "2026-05-02T19:59:00Z",
                "event": {
                  "id": 10,
                  "role": "user",
                  "content_text": "Can you migrate iOS?",
                  "tool_name": null,
                  "tool_input_json": null,
                  "tool_output_text": null,
                  "tool_call_id": null,
                  "timestamp": "2026-05-02T19:59:00Z",
                  "in_active_context": true,
                  "is_head_branch": true
                }
              },
              {
                "kind": "seam",
                "session_id": "session-child",
                "timestamp": "2026-05-02T20:00:00Z",
                "continued_from_session_id": "session-root",
                "continuation_kind": "local",
                "origin_label": "On this Mac",
                "parent_origin_label": "Hosted",
                "parent_continuation_kind": "cloud",
                "branched_from_event_id": 10
              }
            ],
            "total": 2,
            "page_offset": 0,
            "branch_mode": "head",
            "abandoned_events": 0
          }
        }
        """.data(using: .utf8)!

        let workspace = try JSONDecoder.snakeCase.decodeSessionFixture(SessionWorkspaceResponse.self, from: json)

        #expect(workspace.session.id == "session-child")
        #expect(workspace.thread.rootSessionId == "session-root")
        #expect(workspace.thread.sessions.map(\.id) == ["session-child"])
        #expect(workspace.projection.pathSessionIds == ["session-root", "session-child"])
        #expect(workspace.projection.items.map(\.kind) == ["event", "seam"])
        #expect(workspace.projection.items[0].id == "event:10")
        #expect(workspace.projection.items[1].id == "seam:session-child:2026-05-02T20:00:00Z")
        #expect(workspace.projection.items[1].continuedFromSessionId == "session-root")
        #expect(workspace.events.map(\.id) == ["10"])
    }

    @Test
    func sessionEventToolInputJSONPreservesOriginalKeys() throws {
        let json = """
        {
          "id": 42,
          "role": "assistant",
          "content_text": null,
          "tool_name": "edit",
          "tool_input_json": {
            "file_path": "/tmp/example.swift",
            "nested_value": {
              "inner_key": "kept"
            }
          },
          "tool_output_text": null,
          "tool_call_id": "call-1",
          "timestamp": "2026-05-15T20:00:00Z",
          "in_active_context": true,
          "is_head_branch": true
        }
        """.data(using: .utf8)!

        let event = try JSONDecoder.snakeCase.decodeSessionFixture(SessionEvent.self, from: json)

        #expect(event.toolInputString("file_path") == "/tmp/example.swift")
        #expect(event.toolInputString("filePath") == nil)
        guard case let .object(nested)? = event.toolInputJSON?["nested_value"] else {
            Issue.record("expected nested_value object")
            return
        }
        #expect(nested["inner_key"] == .string("kept"))
        #expect(nested["innerKey"] == nil)
    }

    @Test
    func sessionEventPreservesStringToolInput() throws {
        let json = Data(#"{"id":"codex-exec","role":"assistant","tool_name":"exec","tool_input_json":"const r = await tools.exec_command({cmd:\"pwd\"})","tool_call_id":"call-1","timestamp":"2026-07-23T12:00:00Z"}"#.utf8)

        let event = try JSONDecoder.snakeCase.decodeSessionFixture(SessionEvent.self, from: json)

        #expect(event.toolInputJSON == nil)
        #expect(event.toolInputValue == .string(#"const r = await tools.exec_command({cmd:"pwd"})"#))
    }

    @Test
    func sessionEventDecodesFailedToolStateAndToleratesUnknownOnes() throws {
        func state(_ raw: String) throws -> ToolCallState? {
            let json = Data(#"{"id":"call-1","role":"assistant","tool_name":"run_command","tool_call_id":"c1","tool_call_state":"\#(raw)","timestamp":"2026-12-02T12:00:00Z"}"#.utf8)
            return try JSONDecoder.snakeCase.decodeSessionFixture(SessionEvent.self, from: json).toolCallState
        }

        #expect(try state("failed") == .failed)
        #expect(try state("dropped") == .dropped)
        // A state this build does not know is terminal, never a decode error.
        #expect(try state("cancelled_by_newer_server") == .completed)
    }

    @Test
    func headlineIsTheServedStateWithoutTheRunningCall() throws {
        func headline(_ primary: String) throws -> String {
            let json = apiSessionJSON()
                .replacingOccurrences(of: #""activity": {"state": "quiescent"}"#, with: #""activity": {"state": "executing"}"#)
            var detail = try #require(try JSONSerialization.jsonObject(with: Data(json.utf8)) as? [String: Any])
            var facts = try #require(detail["session_state"] as? [String: Any])
            var presentation = facts["presentation"] as? [String: Any] ?? [:]
            presentation["primary"] = try JSONSerialization.jsonObject(with: Data(primary.utf8))
            facts["presentation"] = presentation
            detail["session_state"] = facts
            return try JSONDecoder.snakeCase
                .decodeSessionFixture(APISessionResponse.self, from: JSONSerialization.data(withJSONObject: detail))
                .sessionDetail.runtimeHeadline
        }
        #expect(try headline(#"{"key": "executing", "label": "3 calls running · 1 subagent", "main_label": "Working", "tone": "running"}"#) == "Working")
        // A server that does not serve the short label yet.
        #expect(try headline(#"{"key": "executing", "label": "Running a command", "tone": "running"}"#) == "Running a command")
    }

    @Test
    func sessionEventIdentitySupportsStorageV2AndLegacyJSON() throws {
        let legacy = Data(#"{"id":42,"role":"user","timestamp":"2026-07-12T00:00:00Z","in_active_context":true,"is_head_branch":true}"#.utf8)
        let storage = Data(#"{"event_id":"evt_sha256_abc","cursor":"opaque-generation-cursor","timestamp":"2026-07-12T00:00:01Z","role":"assistant","content_text":"done","tool_name":null,"tool_input_json":null,"tool_output_text":null,"tool_call_id":null,"thread_id":"thread-1","branch_kind":"head"}"#.utf8)

        let legacyEvent = try JSONDecoder.snakeCase.decodeSessionFixture(SessionEvent.self, from: legacy)
        let storageEvent = try JSONDecoder.snakeCase.decodeSessionFixture(SessionEvent.self, from: storage)

        #expect(legacyEvent.id == "42")
        #expect(legacyEvent.legacyNumericId == 42)
        #expect(storageEvent.id == "evt_sha256_abc")
        #expect(storageEvent.legacyNumericId == nil)
        #expect(storageEvent.cursor == "opaque-generation-cursor")
        #expect(storageEvent.threadId == "thread-1")
        #expect(storageEvent.isHeadBranch)
        #expect(legacyEvent.isOrdered(before: storageEvent) == true)
    }

    @Test
    func storageV2SessionEventsPageDecodesGenerationQualifiedCursor() throws {
        let json = Data(#"{"v":2,"session_id":"session-1","generation_id":"generation-1","events":[{"event_id":"event-1","cursor":"cursor-1","timestamp":"2026-07-12T00:00:00Z","role":"user","content_text":"hello","tool_name":null,"tool_input_json":null,"tool_output_text":null,"tool_call_id":null,"thread_id":null,"branch_kind":"head"}],"next_cursor":"cursor-1","has_more":true,"total":2}"#.utf8)

        let page = try JSONDecoder.snakeCase.decodeSessionFixture(SessionEventsPage.self, from: json)

        #expect(page.generationId == "generation-1")
        #expect(page.events.first?.id == "event-1")
        #expect(page.nextCursor == "cursor-1")
        #expect(page.hasMore)
    }

    @Test
    func sessionEventDecodesInputOriginStates() throws {
        let longhouseJSON = """
        {
          "id": 43,
          "role": "user",
          "content_text": "sent from ios",
          "tool_name": null,
          "tool_input_json": null,
          "tool_output_text": null,
          "tool_call_id": null,
          "timestamp": "2026-05-02T20:00:00Z",
          "in_active_context": true,
          "is_head_branch": true,
          "input_origin": {
            "authored_via": "longhouse",
            "session_input_id": 7,
            "client_request_id": "ios-origin-1",
            "attachment_urls": ["/api/sessions/s/input-attachments/ios-origin-1/0"]
          }
        }
        """.data(using: .utf8)!
        let omittedJSON = """
        {
          "id": 44,
          "role": "assistant",
          "content_text": "ack",
          "tool_name": null,
          "tool_input_json": null,
          "tool_output_text": null,
          "tool_call_id": null,
          "timestamp": "2026-05-02T20:00:01Z",
          "in_active_context": true,
          "is_head_branch": true
        }
        """.data(using: .utf8)!
        let unknownJSON = """
        {
          "id": 45,
          "role": "user",
          "content_text": "future origin",
          "tool_name": null,
          "tool_input_json": null,
          "tool_output_text": null,
          "tool_call_id": null,
          "timestamp": "2026-05-02T20:00:02Z",
          "in_active_context": true,
          "is_head_branch": true,
          "input_origin": {
            "authored_via": "watch",
            "session_input_id": null,
            "client_request_id": null
          }
        }
        """.data(using: .utf8)!

        let longhouse = try JSONDecoder.snakeCase.decodeSessionFixture(SessionEvent.self, from: longhouseJSON)
        let omitted = try JSONDecoder.snakeCase.decodeSessionFixture(SessionEvent.self, from: omittedJSON)
        let unknown = try JSONDecoder.snakeCase.decodeSessionFixture(SessionEvent.self, from: unknownJSON)

        #expect(longhouse.inputOrigin?.authoredVia == .longhouse)
        #expect(longhouse.inputOrigin?.sessionInputId == 7)
        #expect(longhouse.inputOrigin?.clientRequestId == "ios-origin-1")
        #expect(longhouse.inputOrigin?.attachmentUrls == ["/api/sessions/s/input-attachments/ios-origin-1/0"])
        #expect(omitted.inputOrigin == nil)
        #expect(unknown.inputOrigin?.authoredVia == .unknown("watch"))
    }

    @Test
    func generatedAPIEventToolInputJSONPreservesOriginalKeys() throws {
        let json = """
        {
          "id": 43,
          "role": "assistant",
          "content_text": null,
          "tool_name": "edit",
          "tool_input_json": {
            "file_path": "/tmp/generated.swift"
          },
          "tool_output_text": null,
          "tool_call_id": "call-2",
          "timestamp": "2026-05-15T20:00:00Z",
          "in_active_context": true,
          "is_head_branch": true
        }
        """.data(using: .utf8)!

        let event = try JSONDecoder.snakeCase.decodeSessionFixture(APIEventResponse.self, from: json)

        #expect(event.toolInputJson?.objectValue?["file_path"] == .string("/tmp/generated.swift"))
        #expect(event.toolInputJson?.objectValue?["filePath"] == nil)
    }

    @Test
    func generatedAPIEventPreservesStringToolInput() throws {
        let json = Data(#"{"id":"codex-exec","role":"assistant","tool_name":"exec","tool_input_json":"fixture wrapper","timestamp":"2026-07-23T12:00:00Z"}"#.utf8)

        let event = try JSONDecoder.snakeCase.decodeSessionFixture(APIEventResponse.self, from: json)

        #expect(event.toolInputJson == .string("fixture wrapper"))
        #expect(event.sessionEvent.toolInputValue == .string("fixture wrapper"))
    }

    @Test
    func generatedAPIEventCarriesFailedStateAndToleratesUnknownOnes() throws {
        func state(_ raw: String) throws -> ToolCallState? {
            let json = Data(#"{"id":7,"role":"assistant","tool_name":"run_command","tool_call_id":"c1","tool_call_state":"\#(raw)","timestamp":"2026-12-02T12:00:00Z"}"#.utf8)
            return try JSONDecoder.snakeCase.decodeSessionFixture(APIEventResponse.self, from: json).sessionEvent.toolCallState
        }

        #expect(try state("failed") == .failed)
        #expect(try state("running") == .running)
        #expect(try state("cancelled_by_newer_server") == .completed)
    }

    @Test
    func apiSessionWorkspaceResponseAdaptsGeneratedDTOs() throws {
        let sessionJSON = apiSessionJSON(id: "workspace-session")
        let json = """
        {
          "session": \(sessionJSON),
          "thread": {
            "root_session_id": "workspace-session",
            "head_session_id": "workspace-session",
            "sessions": [\(sessionJSON)]
          },
          "projection": {
            "root_session_id": "workspace-session",
            "focus_session_id": "workspace-session",
            "head_session_id": "workspace-session",
            "path_session_ids": ["workspace-session"],
            "items": [
              {
                "kind": "event",
                "session_id": "workspace-session",
                "timestamp": "2026-05-15T20:00:00Z",
                "event": {
                  "id": 44,
                  "role": "assistant",
                  "content_text": null,
                  "tool_name": "edit",
                  "tool_input_json": {"file_path": "/tmp/workspace.swift"},
                  "tool_output_text": null,
                  "tool_call_id": "call-3",
                  "timestamp": "2026-05-15T20:00:00Z",
                  "in_active_context": true,
                  "is_head_branch": true
                }
              }
            ],
            "total": 1,
            "page_offset": 0,
            "branch_mode": "head",
            "abandoned_events": 0
          },
          "workspace_revision": {
            "latest_event_id": 44,
            "latest_session_updated_at": "2026-05-15T20:00:00Z",
            "latest_runtime_signal_at": null,
            "runtime_version_sum": 0,
            "pause_request_count": 0,
            "pause_request_fingerprint": null,
            "managed_control_count": 0,
            "managed_control_fingerprint": null,
            "live_preview_updated_at": null,
            "thread_session_count": 1,
            "fingerprint": "sha256:workspace"
          }
        }
        """.data(using: .utf8)!

        let apiWorkspace = try JSONDecoder.snakeCase.decodeSessionFixture(APISessionWorkspaceResponse.self, from: json)
        let workspace = apiWorkspace.sessionWorkspaceResponse

        #expect(workspace.session.id == "workspace-session")
        #expect(workspace.thread.sessions.map(\.id) == ["workspace-session"])
        #expect(workspace.events.map(\.id) == ["44"])
        #expect(workspace.events.first?.toolInputString("file_path") == "/tmp/workspace.swift")
        #expect(workspace.workspaceRevision?.fingerprint == "sha256:workspace")
    }

    @Test
    func generatedControlResponsesAdaptToDomainModels() throws {
        let inputJSON = """
        {
          "outcome": "queued",
          "input_id": 10,
          "intent": "steer",
          "queued": [
            {
              "id": 10,
              "text": "update this turn",
              "intent": "steer",
              "status": "failed",
              "last_error": "turn_ended",
              "created_at": "2026-04-26T23:12:00Z"
            }
          ]
        }
        """.data(using: .utf8)!

        let input = try JSONDecoder.snakeCase.decodeSessionFixture(APISessionInputResponse.self, from: inputJSON).sessionInputResponse

        #expect(input.outcome == .queued)
        #expect(input.visibleFailedInputCount == 0)
    }

    @Test
    func endedTurnSteerIsHiddenByItsCodeWhateverItsStoredDetail() throws {
        let json = """
        {
          "outcome": "sent",
          "intent": "steer",
          "queued": [
            {
              "id": 11,
              "text": "too late",
              "intent": "steer",
              "status": "failed",
              "last_error": "turn_ended: Codex Console turn 5677f350 did not take the steer: turn_not_steerable",
              "last_error_code": "turn_ended",
              "last_error_message": "The turn finished before your message arrived, so it was not added. Send it again to start a new turn.",
              "created_at": "2026-12-08T02:30:00Z"
            },
            {
              "id": 12,
              "text": "broken",
              "intent": "steer",
              "status": "failed",
              "last_error": "steer_failed: app-server closed",
              "last_error_code": "steer_failed",
              "last_error_message": "Codex did not take this message. Send it again.",
              "created_at": "2026-12-08T02:31:00Z"
            }
          ]
        }
        """.data(using: .utf8)!

        let input = try JSONDecoder.snakeCase.decodeSessionFixture(APISessionInputResponse.self, from: json).sessionInputResponse

        #expect(input.visibleFailedInputCount == 1)
        #expect(input.queued.last?.lastErrorMessage == "Codex did not take this message. Send it again.")
    }

    @Test
    func timelineBranchBadgeUsesOnlyRealGitBranch() {
        let branchSession = SessionSummary(
            id: "session-branch",
            title: "Branch session",
            presenceState: "idle",
            provider: "codex",
            project: "zerg",
            lastActivityAt: nil,
            gitBranch: " main ",
            homeLabel: "cinder",
            headOriginLabel: "Cloud",
            runtimeDisplay: SessionRuntimeDisplay.widgetPlaceholder(state: "idle", phase: "Idle", tone: "idle")
        )
        let originOnlySession = SessionSummary(
            id: "session-origin",
            title: "Origin session",
            presenceState: "idle",
            provider: "opencode",
            project: "email-agent",
            lastActivityAt: nil,
            gitBranch: nil,
            homeLabel: "cinder",
            headOriginLabel: "email production-mode validation",
            runtimeDisplay: SessionRuntimeDisplay.widgetPlaceholder(state: "idle", phase: "Idle", tone: "idle")
        )
        let headSession = SessionSummary(
            id: "session-head",
            title: "Detached session",
            presenceState: "idle",
            provider: "codex",
            project: "zerg",
            lastActivityAt: nil,
            gitBranch: "HEAD",
            runtimeDisplay: SessionRuntimeDisplay.widgetPlaceholder(state: "idle", phase: "Idle", tone: "idle")
        )

        #expect(branchSession.timelineBranchBadgeLabel == "main")
        #expect(originOnlySession.timelineBranchBadgeLabel == nil)
        #expect(headSession.timelineBranchBadgeLabel == nil)
    }

    @Test
    func sessionDetailDecodesRuntimeState() throws {
        let json = """
        {
          "id": "session-1",
          "provider": "codex",
          "project": "zerg",
          "cwd": "/Users/example/git/zerg",
          "git_branch": "main",
          "summary": "Fix mobile control",
          "summary_title": "Mobile Control",
          "presence_state": "needs_user",
          "presence_tool": null,
          "user_state": "active",
          "status": "idle",
          "last_activity_at": "2026-04-25T20:00:00Z",
          "display_phase": "Idle",
          "active_tool": null,
          "home_label": "On this Mac",
          "origin_label": "On this Mac",
          "capabilities": {
            "live_control_available": true,
            "host_reattach_available": true,
            "reply_to_live_session_available": true,
            "display_label": "Live on this Mac",
            "display_detail": "Longhouse can send prompts into this live session.",
            "display_tone": "success"
          },
          "runtime_display": {
            "truth_tier": "managed-local",
            "signal_tier": "phase_signal",
            "state": "needs_user",
            "tone": "idle",
            "headline": "Idle",
            "detail": null,
            "phase_label": "Idle",
            "compact_tool_label": null,
            "is_live": false,
            "is_executing": false,
            "needs_attention": false,
            "is_idle": true,
            "is_stalled": false,
            "is_managed_local_truth": true,
            "has_signal": true,
            "control_path": "managed",
            "activity_recency": "live",
            "lifecycle": "open",
            "host_state": "online",
            "terminal_reason": null
          }
        }
        """.data(using: .utf8)!

        let data = try addingSessionStateFacts(
            makeSessionStateFacts(activity: "quiescent"),
            to: json
        )
        let detail = try JSONDecoder.snakeCase.decodeSessionFixture(SessionDetail.self, from: data)

        #expect(detail.canSendLive)
        #expect(detail.runtimeCapabilityLabel == "Live control")
        #expect(detail.runtimeCapabilityTone == "success")
        #expect(detail.runtimePhaseLabel == "Idle")
        #expect(detail.controlHealthMessage == nil)
    }

    @Test
    func headOnlyTimelineCardDecodesTheSameSummaryAsTheFullCard() throws {
        let sessionJSON = apiSessionJSON()
        let json = """
        {
          "sessions": [
            {
              "thread_id": "session-card-contract",
              "timeline_anchor_at": "2026-04-25T20:05:00Z",
              "head_origin_label": "On this Mac",
              "head": \(sessionJSON),
              "detail": \(sessionJSON),
              "root": \(sessionJSON),
              "continuation_count": 0
            }
          ],
          "total": 1,
          "has_real_sessions": true
        }
        """
        let full = try JSONDecoder.snakeCase.decodeSessionFixture(APITimelineSessionsListResponse.self, from: Data(json.utf8))
        let headOnly = try JSONDecoder.snakeCase.decodeSessionFixture(TimelineCardList.self, from: Data(json.utf8))
        #expect(headOnly.sessions.map(\.sessionSummary) == full.sessions.map(\.sessionSummary))

        // The app never needed detail or root; a card without them still decodes.
        let lean = """
        {"sessions": [{"thread_id": "t", "timeline_anchor_at": null, "head_origin_label": null, "head": \(sessionJSON)}]}
        """
        let leanDecoded = try JSONDecoder.snakeCase.decodeSessionFixture(TimelineCardList.self, from: Data(lean.utf8))
        #expect(leanDecoded.sessions.count == 1)
    }

    /// The timeline fire reads the card's archive counters; a counter the
    /// adapter drops reads as zero and silences that event channel.
    @Test
    func timelineCardCarriesTheArchiveCountersTheHearthReads() throws {
        let json = """
        {"sessions": [{"thread_id": "t", "timeline_anchor_at": null, "head_origin_label": null, "head": \(apiSessionJSON())}]}
        """
        let summary = try #require(
            try JSONDecoder.snakeCase.decodeSessionFixture(TimelineCardList.self, from: Data(json.utf8)).sessions.first
        ).sessionSummary
        #expect(summary.userMessages == 3)
        #expect(summary.assistantMessages == 2)
        #expect(summary.toolCalls == 4)
        let snapshot = HearthSnapshot(session: summary, suppressed: false, now: Date())
        #expect(snapshot.assistantMessages == 2)
        #expect(snapshot.toolCalls == 4)
    }

    @Test
    func apiTimelineSessionsListResponseDecodesTimelineCardContract() throws {
        let sessionJSON = apiSessionJSON()
        let json = """
        {
          "sessions": [
            {
              "thread_id": "session-card-contract",
              "timeline_anchor_at": "2026-04-25T20:05:00Z",
              "head_origin_label": "On this Mac",
              "head": \(sessionJSON),
              "detail": \(sessionJSON),
              "root": \(sessionJSON),
              "continuation_count": 0
            }
          ],
          "total": 1,
          "has_real_sessions": true
        }
        """

        let decoded = try JSONDecoder.snakeCase.decodeSessionFixture(APITimelineSessionsListResponse.self, from: Data(json.utf8))
        let card = try #require(decoded.sessions.first)
        let session = card.head
        let summary = card.sessionSummary

        #expect(card.timelineAnchorAt == "2026-04-25T20:05:00Z")
        #expect(session.timelineAnchorAt == "2026-04-25T20:00:00Z")
        #expect(summary.timelineAnchorAt == "2026-04-25T20:05:00Z")
        #expect(session.timelineCard.ownership.label == "Managed")
        #expect(session.timelineCard.status.label == "Idle")
        #expect(session.timelineCard.borderTone == "idle")
        #expect(session.runtimeDisplay.controlPath.rawValue == "managed")
        #expect(session.runtimeDisplay.hostState.rawValue == "online")
        #expect(summary.timelineCard?.ownership.label == "Managed")

        let pendingSessionJSON = sessionJSON
            .replacingOccurrences(of: #""summary_title": "Timeline contract","#, with: #""summary_title": null,"#)
            .replacingOccurrences(
                of: #""summary": "Backend emits card presentation.","#,
                with: #"""
          "summary": null,
          "summary_status": "pending",
          "first_user_message": "Investigate stuck generated summary cards.",
          "timeline_title": "Investigate stuck generated summary cards.",
          """#
            )
        let pendingJSON = """
        {
          "sessions": [
            {
              "thread_id": "session-card-contract",
              "timeline_anchor_at": "2026-04-25T20:05:00Z",
              "head_origin_label": "On this Mac",
              "head": \(pendingSessionJSON),
              "detail": \(pendingSessionJSON),
              "root": \(pendingSessionJSON),
              "continuation_count": 0
            }
          ],
          "total": 1,
          "has_real_sessions": true
        }
        """
        let pendingDecoded = try JSONDecoder.snakeCase.decodeSessionFixture(APITimelineSessionsListResponse.self, from: Data(pendingJSON.utf8))
        let pendingSummary = try #require(pendingDecoded.sessions.first?.sessionSummary)

        #expect(pendingSummary.title == "Investigate stuck generated summary cards.")
        #expect(pendingSummary.summaryStatusValue == .pending)
        // No frozen/live summary title yet, so there is no subordinate drift line.
        #expect(pendingSummary.driftTitle == nil)
    }

    @Test
    func sessionSummaryManagementAxisComesFromStateFacts() {
        let summary = SessionSummary(
            id: "session-control-offline",
            title: "Offline managed session",
            presenceState: "needs_user",
            provider: "claude",
            project: "zerg",
            lastActivityAt: "2026-04-25T20:00:00Z",
            status: "idle",
            runtimeDisplay: SessionRuntimeDisplay(
                truthTier: "managed-local",
                signalTier: "phase_signal",
                state: "needs_user",
                tone: "idle",
                headline: "Idle",
                detail: nil,
                phaseLabel: "Idle",
                compactToolLabel: nil,
                isLive: false,
                isExecuting: false,
                needsAttention: false,
                isIdle: true,
                isStalled: false,
                isManagedLocalTruth: true,
                hasSignal: true,
                controlPath: "managed",
                activityRecency: "stale",
                lifecycle: "open",
                hostState: "offline",
                terminalReason: nil
            ),
            stateFacts: makeSessionStateFacts(activity: "quiescent")
        )

        #expect(summary.managementLabel == "Managed")
        #expect(summary.managementTone == "neutral")
    }

    @Test
    func missingFactsDoNotFabricateAttentionFromLegacyDisplay() {
        let summary = SessionSummary(
            id: "session-stalled-managed",
            title: "Finished work",
            presenceState: "needs_user",
            provider: "codex",
            project: "bar",
            lastActivityAt: "2026-04-28T13:21:51Z",
            status: "active",
            displayPhase: "Idle",
            runtimeDisplay: SessionRuntimeDisplay(
                truthTier: "stale",
                signalTier: "phase_signal",
                state: "needs_user",
                tone: "idle",
                headline: "Inactive",
                detail: nil,
                phaseLabel: "Inactive",
                compactToolLabel: nil,
                isLive: false,
                isExecuting: false,
                needsAttention: false,
                isIdle: false,
                isStalled: false,
                isManagedLocalTruth: false,
                hasSignal: true,
                controlPath: "managed",
                activityRecency: "stale",
                lifecycle: "open",
                hostState: "unknown",
                terminalReason: nil
            )
        )

        #expect(!summary.needsAttention)
        #expect(summary.stateFacts.dispositionState == "unknown")
    }

    @Test
    func sessionDetailMarksImportedSessionsReadOnly() throws {
        let json = """
        {
          "id": "session-2",
          "provider": "gemini",
          "project": "bar",
          "cwd": null,
          "git_branch": null,
          "summary": null,
          "summary_title": null,
          "presence_state": "idle",
          "presence_tool": null,
          "user_state": "active",
          "status": "idle",
          "last_activity_at": null,
          "display_phase": null,
          "active_tool": null,
          "home_label": null,
          "origin_label": null,
          "capabilities": {
            "composer_disabled_reason": "This imported session is searchable, but Longhouse cannot steer it.",
            "live_control_available": false,
            "host_reattach_available": false,
            "reply_to_live_session_available": false,
            "display_label": "Read only",
            "display_detail": "This imported session is searchable, but Longhouse cannot steer it.",
            "display_tone": "neutral"
          },
          "runtime_display": {
            "truth_tier": "fresh",
            "signal_tier": "none",
            "state": null,
            "tone": "neutral",
            "headline": "Read only",
            "detail": "This imported session is searchable, but Longhouse cannot steer it.",
            "phase_label": "Inactive",
            "compact_tool_label": null,
            "is_live": false,
            "is_executing": false,
            "needs_attention": false,
            "is_idle": true,
            "is_stalled": false,
            "is_managed_local_truth": false,
            "has_signal": false,
            "control_path": "unmanaged",
            "activity_recency": "none",
            "lifecycle": "open",
            "host_state": "unknown",
            "terminal_reason": null
          }
        }
        """.data(using: .utf8)!

        let data = try addingSessionStateFacts(
            makeSessionStateFacts(activity: "unknown", owned: false),
            to: json
        )
        let detail = try JSONDecoder.snakeCase.decodeSessionFixture(SessionDetail.self, from: data)

        #expect(detail.isReadOnly)
        #expect(detail.runtimeCapabilityLabel == "Search only")
        #expect(detail.runtimeCapabilityTone == "neutral")
        #expect(detail.runtimeHeadline == "Activity unknown")
        #expect(detail.runtimeDetail == nil)
        #expect(detail.controlHealthMessage == "This imported session is searchable, but Longhouse cannot steer it.")
        #expect(detail.runtimePhaseLabel == "Activity unknown")
    }

    @Test
    func sessionDetailPrefersServerReadOnlyInputModeOverReattachFallback() throws {
        let json = """
        {
          "id": "session-live-no-send",
          "provider": "codex",
          "project": "zerg",
          "cwd": null,
          "git_branch": null,
          "summary": null,
          "summary_title": null,
          "presence_state": "idle",
          "presence_tool": null,
          "user_state": "active",
          "status": "idle",
          "last_activity_at": null,
          "display_phase": null,
          "active_tool": null,
          "home_label": "On this Mac",
          "origin_label": "On this Mac",
          "capabilities": {
            "live_control_available": true,
            "host_reattach_available": true,
            "reply_to_live_session_available": false,
            "input_mode": "read_only",
            "default_input_intent": "none",
            "composer_enabled": false,
            "composer_disabled_reason": "This imported session is searchable, but Longhouse cannot steer it.",
            "send_disabled_reason": "input_not_supported"
          },
          "runtime_display": {
            "truth_tier": "fresh",
            "signal_tier": "none",
            "state": null,
            "tone": "neutral",
            "headline": "Read only",
            "detail": null,
            "phase_label": "Inactive",
            "compact_tool_label": null,
            "is_live": false,
            "is_executing": false,
            "needs_attention": false,
            "is_idle": true,
            "is_stalled": false,
            "is_managed_local_truth": false,
            "has_signal": false,
            "control_path": "unmanaged",
            "activity_recency": "none",
            "lifecycle": "open",
            "host_state": "unknown",
            "terminal_reason": null
          }
        }
        """.data(using: .utf8)!

        let shadowData = try addingSessionStateFacts(
            makeSessionStateFacts(activity: "unknown", owned: false),
            to: json
        )
        let detail = try JSONDecoder.snakeCase.decodeSessionFixture(SessionDetail.self, from: shadowData)

        #expect(!detail.canSendLive)
        #expect(!detail.isControlOffline)
        #expect(detail.isReadOnly)
        #expect(detail.runtimeCapabilityLabel == "Search only")
        #expect(detail.runtimeCapabilityTone == "neutral")
        #expect(detail.runtimeHeadline == "Activity unknown")
        #expect(detail.controlHealthMessage == "This imported session is searchable, but Longhouse cannot steer it.")

        let legacyComposerPayload = String(decoding: json, as: UTF8.self)
            .replacingOccurrences(of: #""composer_enabled": false"#, with: #""composer_enabled": true"#)
        let legacyComposerData = try addingSessionStateFacts(
            makeSessionStateFacts(activity: "unknown", owned: false),
            to: Data(legacyComposerPayload.utf8)
        )
        let legacyComposer = try JSONDecoder.snakeCase.decodeSessionFixture(
            SessionDetail.self,
            from: legacyComposerData
        )
        #expect(!legacyComposer.canSendLive)

        let consolePayload = String(decoding: json, as: UTF8.self)
            .replacingOccurrences(of: #""input_mode": "read_only""#, with: #""input_mode": "console", "can_start_turn": true"#)
            .replacingOccurrences(of: #""composer_enabled": false"#, with: #""composer_enabled": true"#)
        let consoleData = try addingSessionStateFacts(
            makeSessionStateFacts(
                activity: "quiescent",
                mode: "console",
                startTurnAvailable: true
            ),
            to: Data(consolePayload.utf8)
        )
        let console = try JSONDecoder.snakeCase.decodeSessionFixture(
            SessionDetail.self,
            from: consoleData
        )
        #expect(console.canSendLive)
        #expect(!console.isReadOnly)
        #expect(console.runtimeCapabilityLabel == "Live control")
        #expect(console.controlHealthMessage == nil)

        let importedPayload = consolePayload.replacingOccurrences(
            of: #""can_start_turn": true"#,
            with: #""can_start_turn": true, "continuation_escalates_approval": true, "composer_placeholder": "Continue in Console""#
        )
        let importedData = try addingSessionStateFacts(
            makeSessionStateFacts(
                owned: false, mode: "shadow", startTurnAvailable: true, sendInputAvailable: false,
                activityValidUntil: "2025-01-01T00:00:00Z"
            ),
            to: Data(importedPayload.utf8)
        )
        let imported = try JSONDecoder.snakeCase.decodeSessionFixture(SessionDetail.self, from: importedData)
        #expect(imported.canSendLive)
        #expect(imported.sendsViaConsole)
        #expect(imported.continuationEscalatesApproval)
        #expect(!imported.isReadOnly)
        #expect(SessionComposerControlState.isVisible(for: imported))
        #expect(SessionComposerControlState.placeholder(for: imported, asOf: .distantFuture) == "Continue in Console")
    }

    @Test
    @MainActor
    func composerExpiresTurnActionsWithoutRevokingSend() throws {
        let json = """
        {
          "id": "session-composer",
          "provider": "codex",
          "project": "zerg",
          "cwd": "/Users/example/git/zerg",
          "git_branch": "main",
          "summary": "Composer session",
          "summary_title": "Composer session",
          "presence_state": "running",
          "presence_tool": null,
          "user_state": "active",
          "status": "running",
          "last_activity_at": null,
          "display_phase": null,
          "active_tool": null,
          "home_label": "On this Mac",
          "origin_label": "On this Mac",
          "capabilities": {
            "live_control_available": true,
            "host_reattach_available": true,
            "reply_to_live_session_available": true,
            "can_follow_up": true,
            "can_steer_active_turn": true,
            "attach_images": true,
            "display_label": "Live on this Mac",
            "display_detail": "Longhouse can send prompts into this live session.",
            "display_tone": "success",
            "input_mode": "live",
            "default_input_intent": "steer",
            "composer_enabled": true,
            "composer_placeholder": "Send a message to the live Codex session...",
            "composer_disabled_reason": null
          },
          "runtime_display": {
            "truth_tier": "fresh",
            "signal_tier": "none",
            "state": null,
            "tone": "inactive",
            "headline": "Inactive",
            "detail": null,
            "phase_label": "Inactive",
            "compact_tool_label": null,
            "is_live": false,
            "is_executing": false,
            "needs_attention": false,
            "is_idle": true,
            "is_stalled": false,
            "is_managed_local_truth": false,
            "has_signal": false,
            "control_path": "unmanaged",
            "activity_recency": "none",
            "lifecycle": "open",
            "host_state": "unknown",
            "terminal_reason": null
          }
        }
        """.data(using: .utf8)!

        let data = try addingSessionStateFacts(
            makeSessionStateFacts(activity: "executing", activityValidUntil: "2026-09-10T12:00:00Z"),
            to: json
        )
        let detail = try JSONDecoder.snakeCase.decodeSessionFixture(SessionDetail.self, from: data)

        let deadline = try #require(LonghouseDateParser.parse("2026-09-10T12:00:00Z"))
        let before = deadline.addingTimeInterval(-1)
        let after = deadline.addingTimeInterval(1)
        // The button sends `auto` whatever this device believes; the server
        // turns it into a steer on arrival. The hint only labels the button.
        #expect(SessionComposerControlState.primaryIntent == "auto")
        #expect(SessionComposerControlState.primaryActionHint(for: detail, asOf: before) == "steer")
        #expect(SessionComposerControlState.showsSecondaryFollowUpAction(for: detail, asOf: before))
        // Images ride a steer or a queue like text, so the picker stays open mid-turn.
        #expect(detail.attachImagesEnabled)

        #expect(detail.canSendLive)
        #expect(SessionComposerControlState.primaryActionHint(for: detail, asOf: after) == "auto")
        #expect(!SessionComposerControlState.showsSecondaryFollowUpAction(for: detail, asOf: after))
        #expect(detail.attachImagesEnabled)
        #expect(SessionComposerControlState.sendAccessibilityLabel(for: detail, asOf: before) == "Send to this turn")
        #expect(SessionComposerControlState.sendAccessibilityLabel(for: detail, asOf: after) == "Send")
        #expect(SessionComposerControlState.sendIcon(for: detail, asOf: before) == "arrow.up")
        // Follow up is the secondary action and sends `follow_up`.
        #expect(SessionComposerControlState.followUpIntent == "follow_up")

        // A provider that cannot steer: the server holds an `auto` send until
        // the turn ends, so the primary button reads as Follow up and there is
        // no second choice to offer.
        let cannotSteerJSON = String(decoding: json, as: UTF8.self)
            .replacingOccurrences(of: "\"can_steer_active_turn\": true", with: "\"can_steer_active_turn\": false")
            .replacingOccurrences(of: "\"default_input_intent\": \"steer\"", with: "\"default_input_intent\": \"follow_up\"")
        let cannotSteer = try JSONDecoder.snakeCase.decodeSessionFixture(
            SessionDetail.self,
            from: try addingSessionStateFacts(
                makeSessionStateFacts(activity: "executing", activityValidUntil: "2026-09-10T12:00:00Z"),
                to: Data(cannotSteerJSON.utf8)
            )
        )
        #expect(!cannotSteer.canSteerActiveTurn)
        #expect(cannotSteer.canFollowUp)
        #expect(SessionComposerControlState.primaryActionHint(for: cannotSteer, asOf: before) == "follow_up")
        #expect(!SessionComposerControlState.showsSecondaryFollowUpAction(for: cannotSteer, asOf: before))
        #expect(SessionComposerControlState.sendAccessibilityLabel(for: cannotSteer, asOf: before) == "Follow up")
        #expect(SessionComposerControlState.sendIcon(for: cannotSteer, asOf: before) == "clock.arrow.circlepath")
        #expect(SessionComposerControlState.primaryActionHint(for: cannotSteer, asOf: after) == "auto")

        // Console takes images with steer and queue too.
        let consoleData = try addingSessionStateFacts(
            makeSessionStateFacts(
                activity: "executing",
                mode: "console",
                startTurnAvailable: true,
                activityValidUntil: "2026-09-10T12:00:00Z"
            ),
            to: json
        )
        var console = try JSONDecoder.snakeCase.decodeSessionFixture(SessionDetail.self, from: consoleData)
        console.originKind = "console"
        #expect(console.attachImagesEnabled)
        #expect(SessionComposerControlState.primaryActionHint(for: console, asOf: before) == "steer")
        #expect(SessionComposerControlState.showsSecondaryFollowUpAction(for: console, asOf: before))
    }

    @Test
    func closedComposer() throws {
        let json = """
        {
          "id": "closed-stale-live",
          "provider": "codex",
          "project": "zerg",
          "cwd": "/Users/example/git/zerg",
          "git_branch": "main",
          "summary": "Closed session",
          "summary_title": "Closed session",
          "presence_state": "idle",
          "presence_tool": null,
          "user_state": "active",
          "status": "idle",
          "last_activity_at": null,
          "display_phase": null,
          "active_tool": null,
          "home_label": "On this Mac",
          "origin_label": "On this Mac",
          "capabilities": {
            "live_control_available": true,
            "host_reattach_available": true,
            "reply_to_live_session_available": true,
            "can_follow_up": true,
            "can_steer_active_turn": true,
            "display_label": "Closed",
            "display_detail": "This session has ended.",
            "display_tone": "neutral",
            "input_mode": "read_only",
            "default_input_intent": "none",
            "composer_enabled": true,
            "composer_placeholder": "Send a message to the live Codex session...",
            "composer_disabled_reason": "This session is closed."
          },
          "runtime_display": {
            "truth_tier": "managed-local",
            "signal_tier": "phase_signal",
            "state": null,
            "tone": "closed",
            "headline": "Closed",
            "detail": "This session has ended.",
            "phase_label": "Closed",
            "compact_tool_label": null,
            "is_live": false,
            "is_executing": false,
            "needs_attention": false,
            "is_idle": true,
            "is_stalled": false,
            "is_managed_local_truth": true,
            "has_signal": true,
            "control_path": "managed",
            "activity_recency": "stale",
            "lifecycle": "closed",
            "host_state": "online",
            "terminal_reason": "provider_signal"
          }
        }
        """.data(using: .utf8)!

        let data = try addingSessionStateFacts(
            makeSessionStateFacts(activity: "quiescent", closed: true),
            to: json
        )
        let detail = try JSONDecoder.snakeCase.decodeSessionFixture(SessionDetail.self, from: data)

        #expect(!detail.canSendLive)
        #expect(detail.attachImagesEnabled == false)
        #expect(detail.controlHealthMessage == "This session is closed.")
    }

    @Test
    func managedLaunchPlaceholderCanDraftBeforeSendIsReady() throws {
        let json = """
        {
          "id": "launching-session",
          "title": "codex",
          "provider": "codex",
          "project": "zerg",
          "cwd": null,
          "git_branch": null,
          "summary": null,
          "summary_title": null,
          "presence_state": null,
          "presence_tool": null,
          "user_state": "active",
          "status": "active",
          "last_activity_at": "2026-07-09T00:05:20Z",
          "display_phase": "Launching",
          "active_tool": null,
          "home_label": "cinder",
          "origin_label": "iOS",
          "capabilities": {
            "live_control_available": false,
            "host_reattach_available": false,
            "reply_to_live_session_available": false,
            "can_follow_up": false,
            "can_steer_active_turn": false,
            "display_label": "Launching",
            "display_detail": "Setting up Codex on cinder.",
            "display_tone": "accent",
            "input_mode": "read_only",
            "default_input_intent": "none",
            "composer_enabled": false,
            "composer_placeholder": "Message Codex",
            "composer_disabled_reason": "Setting up Codex.",
            "send_disabled_reason": "read_only"
          },
          "runtime_display": {
            "truth_tier": "fresh",
            "signal_tier": "none",
            "state": null,
            "tone": "active",
            "headline": "Launching",
            "detail": "Waiting for the machine to start the session.",
            "phase_label": "Launching",
            "compact_tool_label": null,
            "is_live": false,
            "is_executing": true,
            "needs_attention": false,
            "is_idle": false,
            "is_stalled": false,
            "is_managed_local_truth": false,
            "has_signal": true,
            "control_path": "managed",
            "activity_recency": "recent",
            "lifecycle": "open",
            "host_state": "online",
            "terminal_reason": null,
            "pause_request": null
          }
        }
        """.data(using: .utf8)!

        let data = try addingSessionStateFacts(
            makeSessionStateFacts(
                activity: "unknown",
                launchState: "pending",
                sendInputAvailable: false,
                accessLabel: "Control unknown"
            ),
            to: json
        )
        let detail = try JSONDecoder.snakeCase.decodeSessionFixture(SessionDetail.self, from: data)

        #expect(!detail.canSendLive)
        #expect(detail.canDraftBeforeSendReady)
        #expect(detail.runtimeCapabilityLabel == "Control unknown")
        #expect(detail.controlHealthMessage == "Session is still starting.")
        #expect(detail.launchSetupStatusLabel == "Setting up Codex")
    }

    @Test
    func endedHelmRunReadsAsRestingNotAsAControlFault() throws {
        // Exiting a terminal ends the run without closing the session. Ending
        // the run clears the durable run id, which by design rejects every
        // run-bound control head, so control reads owned/unknown — and this
        // used to render `.controlUnknown`: an orange fault triangle and
        // "Longhouse can't confirm the control link right now", for a session
        // that simply finished and can be resumed.
        let facts = makeSessionStateFacts(
            activity: "unknown",
            runLifecycle: "ended",
            resumeAvailable: true,
            sendInputAvailable: false
        )
        let detail = try makeDetail(
            facts: facts,
            json: detailJSON(servedReason: "This session's run has ended. Resume it to keep going.")
        )

        #expect(!detail.canSendLive)
        #expect(detail.controlBlock == .runEnded)
        #expect(!detail.isControlOffline)
        #expect(detail.runtimeCapabilityLabel == nil)
        #expect(detail.controlHealthMessage == "This session's run has ended. Resume it to keep going.")
    }

    @Test
    func anEndedRunOutranksAStaleReattachButNotAnUnreachableMachine() throws {
        // Reattach eligibility is projected from a durable connection row that
        // never consults the run, so a stale row would offer "Reattach" for a
        // run that is over. An unreachable machine still wins over both: it is
        // the fact the user can act on, and it is why Resume is unavailable.
        let staleReattach = makeSessionStateFacts(
            activity: "unknown",
            runLifecycle: "ended",
            resumeAvailable: true,
            reattachAvailable: true,
            sendInputAvailable: false
        )
        #expect(try makeDetail(facts: staleReattach).controlBlock == .runEnded)

        let offline = try makeDetail(
            facts: makeSessionStateFacts(
                activity: "unknown",
                runLifecycle: "ended",
                sendInputAvailable: false
            ),
            json: hostDetailJSON("offline")
        )
        #expect(offline.controlBlock == .machineOffline)
    }

    @Test
    func anUnreachableHostRetractsAWorkClaimWithoutInventingAnAlarm() throws {
        // The host axis may retract work the activity window has not retired
        // yet. It may never turn a session that is simply idle into "Activity
        // uncertain" because the machine stopped answering: the warm escalation
        // for an unreachable machine belongs to the control axis, which is the
        // one that owns the action (`controlBlock == .machineOffline` above).
        let working = try makeDetail(
            facts: makeSessionStateFacts(
                activity: "executing",
                activityValidUntil: "2030-01-01T00:00:00Z"
            ),
            json: hostDetailJSON("offline")
        )
        #expect(working.ledgerEvidence(asOf: Date()) == .uncertain)

        let idle = try makeDetail(
            facts: makeSessionStateFacts(activity: "quiescent", activityValidUntil: nil),
            json: hostDetailJSON("offline")
        )
        #expect(idle.ledgerEvidence(asOf: Date()) == .quiet)
    }

    /// A dropped connection says nothing about the work, and nobody has
    /// anything to do about it: no retraction, no alarm.
    @Test
    func aReconnectingMachineKeepsItsWorkClaimAndRaisesNoAlarm() throws {
        let working = try makeDetail(
            facts: makeSessionStateFacts(
                activity: "executing",
                activityValidUntil: "2030-01-01T00:00:00Z"
            ),
            json: hostDetailJSON("reconnecting")
        )
        #expect(working.ledgerEvidence(asOf: Date()) == .working)

        let console = try makeConsoleDetail(
            startTurnReason: "machine_reconnecting",
            controlConnection: "disconnected",
            accessLabel: SessionStateLabel(
                key: "machine_reconnecting",
                label: "Reconnecting",
                tone: "inactive",
                observedAt: nil
            ),
            servedReason: "Longhouse just lost its connection to this machine. The agent may still be working."
        )
        #expect(console.controlBlock == .machineReconnecting)
        #expect(!console.isControlOffline)
        #expect(console.runtimeCapabilityLabel == "Reconnecting")
    }

    @Test
    func sessionInputResponseDecodesSentOutcome() throws {
        let json = """
        {
          "outcome": "sent",
          "input_id": 42,
          "intent": "auto",
          "queued": []
        }
        """.data(using: .utf8)!

        let response = try JSONDecoder.snakeCase.decodeSessionFixture(SessionInputResponse.self, from: json)
        #expect(response.outcome == .sent)
        #expect(response.inputId == 42)
        #expect(response.queued.isEmpty)
    }

    @Test
    func sessionInputResponseDecodesQueuedOutcome() throws {
        let json = """
        {
          "outcome": "queued",
          "input_id": 7,
          "intent": "auto",
          "queued": [
            {
              "id": 7,
              "text": "hold this thought",
              "intent": "auto",
              "status": "queued",
              "last_error": null,
              "created_at": "2026-04-26T23:00:00Z"
            }
          ]
        }
        """.data(using: .utf8)!

        let response = try JSONDecoder.snakeCase.decodeSessionFixture(SessionInputResponse.self, from: json)
        #expect(response.outcome == .queued)
        #expect(response.queued.count == 1)
        #expect(response.queued.first?.status == .queued)
        #expect(response.queued.first?.text == "hold this thought")
        #expect(response.pendingInputCount == 1)
        #expect(response.visibleFailedInputCount == 0)
    }

    /// 2026-10-01: one message sent from the phone, "2 messages queued". The
    /// second was the release coordinator's `continue` to the same session, parked
    /// since 01:19 and invisible on the phone. The count was right and said nothing
    /// about whose message the other one was.
    @Test
    func queueCountNamesTheMessagesAnotherSenderParked() throws {
        let json = """
        {
          "outcome": "queued",
          "client_request_id": "ios-FF4C5568-6033-4EC8-AC2C-6D90BDACD37B",
          "intent": "follow_up",
          "queued": [
            {
              "live_input_id": "90088d2b-db7f-4abb-8642-b1e857d67f87",
              "client_request_id": "ios-FF4C5568-6033-4EC8-AC2C-6D90BDACD37B",
              "text": "When does the verbose bg agent text dump issue get fixed on my phone.",
              "intent": "follow_up",
              "status": "queued",
              "created_at": "2026-10-01T01:45:33Z"
            },
            {
              "live_input_id": "472dd94e-4612-4563-842c-18010e78858e",
              "client_request_id": "d978c0f2b6fc47d8acd8e24fc687cbab",
              "text": "Coordinator (acf5fa9e): your OMP background work landed.",
              "intent": "follow_up",
              "status": "queued",
              "created_at": "2026-10-01T01:19:05Z"
            }
          ]
        }
        """.data(using: .utf8)!

        let response = try JSONDecoder.snakeCase.decodeSessionFixture(SessionInputResponse.self, from: json)
        #expect(response.pendingInputCount == 2)
        #expect(response.queuedElsewhereCount(excluding: ["ios-FF4C5568-6033-4EC8-AC2C-6D90BDACD37B"]) == 1)
        #expect(
            SessionComposerControlState.queuedIndicatorText(total: 2, elsewhere: 1)
                == "2 messages (1 from another sender) wait for this turn to end."
        )
        #expect(
            SessionComposerControlState.queuedIndicatorText(total: 1, elsewhere: 1)
                == "1 message (from another sender) waits for this turn to end."
        )
        #expect(
            SessionComposerControlState.queuedIndicatorText(total: 1, elsewhere: 0)
                == "1 message waits for this turn to end."
        )
    }

    @Test
    func followUpIntentDecodesFromTheWire() throws {
        #expect(SessionInputIntent.followUp.rawValue == "follow_up")
        #expect(SessionInputIntent(rawValue: "follow_up") == .followUp)
        #expect(SessionInputIntent(rawValue: "queue") == nil)

        let json = """
        {
          "outcome": "queued",
          "intent": "follow_up",
          "queued": [
            {"id": 3, "text": "after this", "intent": "follow_up", "status": "queued"}
          ]
        }
        """.data(using: .utf8)!
        let response = try JSONDecoder.snakeCase.decodeSessionFixture(SessionInputResponse.self, from: json)
        #expect(response.intent == .followUp)
        #expect(response.queued.first?.intent == .followUp)
        let encoded = String(decoding: try JSONEncoder().encode(response.intent), as: UTF8.self)
        #expect(encoded == "\"follow_up\"")

        let unknown = """
        {"outcome": "queued", "intent": "later", "queued": []}
        """.data(using: .utf8)!
        #expect(throws: DecodingError.self) {
            try JSONDecoder.snakeCase.decodeSessionFixture(SessionInputResponse.self, from: unknown)
        }
    }

    /// The g55 composer on 2026-10-01 would have read "1 queued message failed to
    /// send" for the duplicate "Stop it all" the coordinator relayed and that
    /// expired unread: not a message this phone sent.
    @Test
    func anotherSendersExpiredMessageIsNotThisPhonesFailedSend() throws {
        let json = """
        {
          "outcome": "sent",
          "intent": "auto",
          "queued": [
            {
              "live_input_id": "15c448e2-f217-4a87-b310-6105a269cca5",
              "client_request_id": "893b955584e040dd96de308470c0c9e0",
              "text": "Stop it all.",
              "intent": "follow_up",
              "status": "failed",
              "last_error": "delivery_expired: session input expired before delivery",
              "created_at": "2026-10-01T04:32:53Z"
            },
            {
              "live_input_id": "7ce135aa-3236-43f1-af46-c81d5dc3aaf6",
              "client_request_id": "ios-FA93E7FD-2ADB-494D-A494-2173D6312602",
              "text": "Stop it all.",
              "intent": "auto",
              "status": "failed",
              "last_error": "send failed",
              "created_at": "2026-10-01T04:04:58Z"
            }
          ]
        }
        """.data(using: .utf8)!

        let response = try JSONDecoder.snakeCase.decodeSessionFixture(SessionInputResponse.self, from: json)
        #expect(response.visibleFailedInputCount == 2)
        #expect(
            response.visibleFailedInputCount(ownClientRequestIds: ["ios-FA93E7FD-2ADB-494D-A494-2173D6312602"]) == 1
        )
        #expect(response.visibleFailedInputCount(ownClientRequestIds: []) == 0)
    }

    @Test
    func aDetailFetchedBeforeASendDoesNotZeroTheQueueLine() {
        // The send was accepted as queued; the next detail refresh was fetched
        // before it landed and does not hold the receipt yet.
        let counts = QueuedInputIndicator.counts(
            receipts: [],
            ownClientRequestIds: ["ios-A"],
            ownQueuedClientRequestIds: ["ios-A"]
        )
        #expect(counts.total == 1)
        #expect(counts.elsewhere == 0)

        // Once the receipt is served it is counted once, not twice.
        let served = QueuedInputIndicator.counts(
            receipts: [
                SessionInputReceipt(clientRequestId: "ios-A", intent: "follow_up", status: "queued", createdAt: nil, eventId: nil),
            ],
            ownClientRequestIds: ["ios-A"],
            ownQueuedClientRequestIds: ["ios-A"]
        )
        #expect(served.total == 1)
    }

    @Test
    func queuedIndicatorFollowsTheServedReceiptsNotTheLastSend() {
        func receipt(_ id: String?, _ status: String) -> SessionInputReceipt {
            SessionInputReceipt(clientRequestId: id, intent: "follow_up", status: status, createdAt: nil, eventId: nil)
        }
        let queued = QueuedInputIndicator.counts(
            receipts: [
                receipt("ios-A", "queued"),
                receipt("d978c0f2b6fc47d8acd8e24fc687cbab", "queued"),
                receipt("ios-SECOND-PHONE", "queued"),
                receipt("ios-B", "delivered"),
                receipt("directed-input-1996", "failed"),
            ],
            ownClientRequestIds: ["ios-A"]
        )
        // Another device's message is as invisible here as an agent's.
        #expect(queued.total == 3)
        #expect(queued.elsewhere == 2)

        // The agent's message expired and this phone's was delivered: nothing is
        // left to claim, however many were queued when the last send returned.
        let drained = QueuedInputIndicator.counts(
            receipts: [receipt("ios-A", "delivered"), receipt("d978c0f2b6fc47d8acd8e24fc687cbab", "failed")],
            ownClientRequestIds: ["ios-A"]
        )
        #expect(drained.total == 0)
        #expect(drained.elsewhere == 0)
    }

    @Test
    func sessionInputResponseDoesNotCountUnknownDeliveryAsQueued() throws {
        let json = """
        {
          "outcome": "unknown",
          "intent": "auto",
          "queued": [
            {
              "id": 7,
              "text": "do not claim queued",
              "intent": "auto",
              "status": "delivering",
              "last_error": "delivery_unknown",
              "created_at": "2026-04-26T23:00:00Z"
            }
          ]
        }
        """.data(using: .utf8)!

        let response = try JSONDecoder.snakeCase.decodeSessionFixture(SessionInputResponse.self, from: json)
        #expect(response.outcome == .unknown)
        #expect(response.pendingInputCount == 0)
    }

    @Test
    func sessionCapabilitiesDecodesSteerAndQueueFlags() throws {
        let json = """
        {
          "live_control_available": true,
          "host_reattach_available": true,
          "reply_to_live_session_available": true,
          "can_follow_up": true,
          "can_steer_active_turn": true,
          "display_label": "Live on this Mac",
          "display_detail": "Longhouse can send prompts into this live session.",
          "display_tone": "success"
        }
        """.data(using: .utf8)!

        let caps = try JSONDecoder.snakeCase.decodeSessionFixture(SessionCapabilities.self, from: json)
        #expect(caps.canFollowUp == true)
        #expect(caps.canSteerActiveTurn == true)
    }

    @Test
    func sessionInputResponseSurfacesFailedRow() throws {
        let json = """
        {
          "outcome": "queued",
          "input_id": 9,
          "intent": "auto",
          "queued": [
            {
              "id": 9,
              "text": "retry me",
              "intent": "auto",
              "status": "failed",
              "last_error": "provider unavailable",
              "created_at": "2026-04-26T23:10:00Z"
            }
          ]
        }
        """.data(using: .utf8)!

        let response = try JSONDecoder.snakeCase.decodeSessionFixture(SessionInputResponse.self, from: json)
        #expect(response.queued.first?.status == .failed)
        #expect(response.queued.first?.lastError == "provider unavailable")
        #expect(response.pendingInputCount == 0)
        #expect(response.visibleFailedInputCount == 1)
    }

    @Test
    func sessionInputResponseHidesTurnEndedSteerFailureFromFailedCount() throws {
        let json = """
        {
          "outcome": "queued",
          "input_id": 10,
          "intent": "steer",
          "queued": [
            {
              "id": 10,
              "text": "update this turn",
              "intent": "steer",
              "status": "failed",
              "last_error": "turn_ended",
              "created_at": "2026-04-26T23:12:00Z"
            }
          ]
        }
        """.data(using: .utf8)!

        let response = try JSONDecoder.snakeCase.decodeSessionFixture(SessionInputResponse.self, from: json)
        #expect(response.pendingInputCount == 0)
        #expect(response.visibleFailedInputCount == 0)
    }

    /// A finished Console run on a reachable machine that advertises no turn
    /// adapter is not an outage. It used to render as an orange "Control
    /// degraded / Control is offline until the host reconnects" — a fault tone,
    /// a control-plane word Console has no lease for, and a reconnect claim
    /// about a host that never disconnected.
    @Test
    func consoleWithoutATurnAdapterExplainsItselfWithoutClaimingAnOutage() throws {
        let detail = try makeConsoleDetail(
            startTurnReason: "adapter_unavailable",
            controlConnection: "degraded",
            accessLabel: SessionStateLabel(
                key: "console_no_turn_path",
                label: "Can't send",
                tone: "inactive",
                observedAt: nil
            ),
            servedReason: "This session's machine isn't accepting new turns."
        )

        #expect(!detail.canSendLive)
        #expect(detail.controlBlock == .noTurnPath)
        #expect(!detail.isControlOffline)
        #expect(detail.runtimeCapabilityTone == "neutral")
        #expect(detail.runtimeCapabilityLabel == "Can't send")
        #expect(detail.controlHealthMessage == "This session's machine isn't accepting new turns.")
    }

    /// The one Console blocker that IS an outage keeps the loud treatment and
    /// the reconnect sentence, because here the host really is unreachable.
    @Test
    func consoleOnAnOfflineMachineStaysLoudAndSaysSo() throws {
        let detail = try makeConsoleDetail(
            startTurnReason: "machine_offline",
            controlConnection: "disconnected",
            accessLabel: SessionStateLabel(
                key: "machine_offline",
                label: "Machine offline",
                tone: "degraded",
                observedAt: nil
            ),
            servedReason: "The machine running this session is offline. Sending resumes when it reconnects."
        )

        #expect(detail.controlBlock == .machineOffline)
        #expect(detail.isControlOffline)
        #expect(detail.runtimeCapabilityTone == "warning")
        #expect(
            detail.controlHealthMessage
                == "The machine running this session is offline. Sending resumes when it reconnects."
        )
    }

    private func makeConsoleDetail(
        startTurnReason: String,
        controlConnection: String,
        accessLabel: SessionStateLabel,
        servedReason: String? = nil
    ) throws -> SessionDetail {
        let json = """
        {
          "id": "session-console-blocked",
          "provider": "codex",
          "project": "provider-console-codex",
          "cwd": "/w",
          "git_branch": null,
          "summary": null,
          "summary_title": null,
          "presence_state": "idle",
          "presence_tool": null,
          "user_state": "active",
          "status": "idle",
          "last_activity_at": null,
          "display_phase": null,
          "active_tool": null,
          "home_label": null,
          "origin_label": null,
          "capabilities": {
            "live_control_available": false,
            "host_reattach_available": false,
            "reply_to_live_session_available": false,
            "input_mode": "console",
            "default_input_intent": "none",
            "composer_enabled": false,
            "composer_disabled_reason": \(servedReason.map { "\"\($0)\"" } ?? "null"),
            "send_disabled_reason": "control_offline"
          },
          "runtime_display": {
            "truth_tier": "fresh",
            "signal_tier": "none",
            "state": null,
            "tone": "closed",
            "headline": "Ended",
            "detail": null,
            "phase_label": "Inactive",
            "compact_tool_label": null,
            "is_live": false,
            "is_executing": false,
            "needs_attention": false,
            "is_idle": true,
            "is_stalled": false,
            "is_managed_local_truth": false,
            "has_signal": false,
            "control_path": "managed",
            "activity_recency": "none",
            "lifecycle": "open",
            "host_state": "online",
            "terminal_reason": "run_completed"
          }
        }
        """.data(using: .utf8)!

        let base = makeSessionStateFacts(activity: "unknown", mode: "console")
        let unavailable = SessionStateAction(state: "unavailable", reason: "fixture_not_granted")
        let facts = SessionStateFacts(
            contractVersion: base.contractVersion,
            presentationPolicyVersion: base.presentationPolicyVersion,
            mode: "console",
            dispositionState: "open",
            dispositionCloseReason: nil,
            launchState: nil,
            runLifecycle: "ended",
            activityState: "unknown",
            activityRawKind: nil,
            activityTool: nil,
            activitySource: nil,
            activityObservedAt: nil,
            activityValidUntil: nil,
            controlOwnership: "owned",
            controlConnection: controlConnection,
            workingSet: "history",
            unread: false,
            lastResultAt: nil,
            lastResultOutcome: nil,
            startTurn: SessionStateAction(state: "unavailable", reason: startTurnReason),
            sendInput: SessionStateAction(state: "unavailable", reason: "use_start_turn"),
            interrupt: unavailable,
            terminate: unavailable,
            reattach: SessionStateAction(state: "unavailable", reason: "not_helm"),
            resume: SessionStateAction(state: "unavailable", reason: "not_helm"),
            branch: SessionStateAction(state: "unavailable", reason: "not_helm"),
            pendingInteractionKind: nil,
            transcriptConvergence: "current",
            primary: SessionStateLabel(key: "ended", label: "Ended", tone: "closed", observedAt: nil),
            access: accessLabel,
            transcript: nil,
            commitSeq: nil
        )
        return try makeDetail(facts: facts, json: json)
    }

    /// Decode a SessionDetail around one set of state facts. The surrounding
    /// JSON is inert here: every assertion in these tests reads the facts.
    private func makeDetail(facts: SessionStateFacts, json: Data? = nil) throws -> SessionDetail {
        let data = try addingSessionStateFacts(facts, to: json ?? minimalDetailJSON)
        return try JSONDecoder.snakeCase.decodeSessionFixture(SessionDetail.self, from: data)
    }

    /// The server's `composer_disabled_reason`, which the app renders verbatim.
    private func detailJSON(servedReason: String) -> Data {
        String(decoding: minimalDetailJSON, as: UTF8.self)
            .replacingOccurrences(
                of: "\"composer_disabled_reason\": null",
                with: "\"composer_disabled_reason\": \"\(servedReason)\""
            )
            .data(using: .utf8)!
    }

    private func hostDetailJSON(_ state: String) -> Data {
        let text = String(decoding: minimalDetailJSON, as: UTF8.self)
            .replacingOccurrences(of: "\"host_state\": \"online\"", with: "\"host_state\": \"\(state)\"")
        return text.data(using: .utf8)!
    }

    private var minimalDetailJSON: Data {
        """
        {
          "id": "session-detail-fixture",
          "provider": "codex",
          "project": "p",
          "cwd": "/w",
          "git_branch": null,
          "summary": null,
          "summary_title": null,
          "presence_state": "idle",
          "presence_tool": null,
          "user_state": "active",
          "status": "idle",
          "last_activity_at": null,
          "display_phase": null,
          "active_tool": null,
          "home_label": null,
          "origin_label": null,
          "capabilities": {
            "live_control_available": false,
            "host_reattach_available": false,
            "reply_to_live_session_available": false,
            "input_mode": "read_only",
            "default_input_intent": "none",
            "composer_enabled": false,
            "composer_disabled_reason": null,
            "send_disabled_reason": "control_offline"
          },
          "runtime_display": {
            "truth_tier": "fresh",
            "signal_tier": "none",
            "state": null,
            "tone": "closed",
            "headline": "Ended",
            "detail": null,
            "phase_label": "Inactive",
            "compact_tool_label": null,
            "is_live": false,
            "is_executing": false,
            "needs_attention": false,
            "is_idle": true,
            "is_stalled": false,
            "is_managed_local_truth": false,
            "has_signal": false,
            "control_path": "managed",
            "activity_recency": "none",
            "lifecycle": "open",
            "host_state": "online",
            "terminal_reason": "run_completed"
          }
        }
        """.data(using: .utf8)!
    }
    @Test
    func delegationRetentionIsFencedToTheProviderRun() throws {
        let task = SessionDelegationTask(
            id: "agent-1",
            kind: "subagent",
            status: "running",
            description: "Retained only within the same run",
            firstObservedAt: "2026-09-25T16:00:00Z",
            startedAt: nil,
            lastActivityAt: "2026-09-25T16:01:00Z",
            sessionId: nil
        )
        let delegation = SessionDelegationFacts(
            state: "pending",
            count: 1,
            kinds: ["subagent": 1],
            source: "ui_test",
            observedAt: "2026-09-25T16:01:00Z",
            validUntil: "2026-09-25T16:30:00Z",
            items: [task]
        )
        var previousFacts = makeSessionStateFacts(activity: "quiescent", runId: "run-a")
        previousFacts.delegation = delegation
        let previous = try makeDetail(facts: previousFacts)

        let sameRun = try makeDetail(facts: makeSessionStateFacts(activity: "quiescent", runId: "run-a"))
        #expect(sameRun.preservingOptionalEnrichment(from: previous).stateFacts.delegation == delegation)

        let newRun = try makeDetail(facts: makeSessionStateFacts(activity: "quiescent", runId: "run-b"))
        #expect(newRun.preservingOptionalEnrichment(from: previous).stateFacts.delegation == nil)
    }

    @Test
    func preservingOptionalEnrichmentDoesNotResurrectClearedSelectedModelOrEffort() throws {
        var previous = try makeDetail(facts: makeSessionStateFacts(activity: "quiescent", runId: "run-a"))
        previous.selectedModel = "opus"
        previous.selectedEffort = "xhigh"

        let cleared = try makeDetail(facts: makeSessionStateFacts(activity: "quiescent", runId: "run-a"))
        #expect(cleared.selectedModel == nil)
        #expect(cleared.selectedEffort == nil)

        let merged = cleared.preservingOptionalEnrichment(from: previous)
        #expect(merged.selectedModel == nil)
        #expect(merged.selectedEffort == nil)
    }

    @Test
    func aStreamPlaceholderKeepsTheGoalAndSyncWarningButAWorkspaceReadClearsThem() throws {
        var previous = try makeDetail(facts: makeSessionStateFacts(activity: "quiescent", runId: "run-a"))
        previous.goal = SessionGoal(objective: "Ship it", status: "active", at: "2026-12-23T18:00:00Z")
        previous.syncWarning = SessionSyncWarning(
            status: "stalled", deviceId: "laptop", headline: "Sync stalled", detail: nil
        )
        let pushed = try makeDetail(facts: makeSessionStateFacts(activity: "quiescent", runId: "run-a"))

        let streamed = pushed.fillingStreamPlaceholders(from: previous)
        #expect(streamed.goal == previous.goal)
        #expect(streamed.syncWarning == previous.syncWarning)

        let read = pushed.preservingOptionalEnrichment(from: previous)
        #expect(read.goal == nil)
        #expect(read.syncWarning == nil)
    }

    @Test
    func bypassIsNotWorthANoticeInEitherSpelling() throws {
        var detail = try makeDetail(facts: makeSessionStateFacts(activity: "quiescent", runId: "run-a"))
        for silent in [nil, "", "default", "bypass", "bypassPermissions"] {
            detail.permissionMode = silent
            #expect(detail.permissionModeNotice == nil)
        }
        detail.permissionMode = "plan"
        #expect(detail.permissionModeNotice == "plan mode")
    }
}

struct BranchAvailabilityTests {
    /// Only the approval refusals get words. The provider not forking yet is
    /// not actionable, and everything inherited from Resume is already
    /// explained by the Resume footer, so saying it again would describe one
    /// refusal two ways.
    @Test
    func onlyApprovalReasonsAreWorthSaying() {
        #expect(branchReasonLabel("permission_mode_unknown")?.contains("couldn't verify") == true)
        #expect(branchReasonLabel("permission_mode_unsupported")?.contains("ran with them") == true)
        #expect(branchReasonLabel("fork_unsupported") == nil)
        #expect(branchReasonLabel("machine_offline") == nil)
        #expect(branchReasonLabel(nil) == nil)
    }

    /// Branch is strictly narrower than Resume: a session may be resumable and
    /// still not branchable, and the phone must render the narrower fact.
    @Test
    func branchIsSeparateFromResumeOnTheStateFacts() {
        let facts = makeSessionStateFacts(owned: true, resumeAvailable: true, branchAvailable: false)
        #expect(facts.resume.isAvailable)
        #expect(!facts.branch.isAvailable)
    }
}

struct SessionDelegationFactsTests {
    @Test
    func namedItemsPreserveProviderStatusAndIdentity() {
        let task = SessionDelegationTask(
            id: "agent-1",
            kind: "subagent",
            status: "provider_waiting",
            description: "Review the migration",
            firstObservedAt: "2026-09-25T16:00:00Z",
            startedAt: "2026-09-25T16:01:00Z",
            lastActivityAt: "2026-09-25T16:02:00Z",
            sessionId: "019fc50b-1111-4111-8111-111111111111"
        )
        let facts = SessionDelegationFacts(
            state: "pending",
            count: 1,
            kinds: ["subagent": 1],
            source: "claude_hook",
            observedAt: "2026-09-25T16:02:00Z",
            validUntil: "2026-09-25T16:30:00Z",
            items: [task]
        )

        #expect(facts.items?.first?.status == "provider_waiting")
        #expect(facts.items?.first?.sessionId == task.sessionId)
        #expect(facts.items?.first?.startedAt == task.startedAt)
    }

    @Test
    func nilAndEmptyItemsRemainDistinct() {
        let aggregate = SessionDelegationFacts(
            state: "pending",
            count: 2,
            kinds: ["shell": 2],
            source: "claude_hook",
            observedAt: nil,
            validUntil: nil,
            items: nil
        )
        let empty = SessionDelegationFacts(
            state: "none",
            count: 0,
            kinds: [:],
            source: "claude_hook",
            observedAt: nil,
            validUntil: nil,
            items: []
        )

        #expect(aggregate.items == nil)
        #expect(empty.items?.isEmpty == true)
        #expect(aggregate.count == 2)
        #expect(empty.count == 0)
    }

    @Test
    func expiryIsLocalAndDoesNotRequireFreshNetworkData() {
        let facts = SessionDelegationFacts(
            state: "pending",
            count: 1,
            kinds: ["monitor": 1],
            source: "claude_hook",
            observedAt: "2026-09-25T15:00:00Z",
            validUntil: "2026-09-25T16:00:00Z",
            items: []
        )
        let afterExpiry = LonghouseDateParser.parse("2026-09-25T16:00:01Z")!
        #expect(!facts.isValid(asOf: afterExpiry))
    }
    @Test
    func categoryBucketsUseCanonicalTaskKinds() {
        #expect(SessionDelegationCategory(kind: "subagent") == .agents)
        #expect(SessionDelegationCategory(kind: "agent") == .agents)
        #expect(SessionDelegationCategory(kind: "shell") == .commands)
        #expect(SessionDelegationCategory(kind: "bash") == .commands)
        #expect(SessionDelegationCategory(kind: "command") == .commands)
        #expect(SessionDelegationCategory(kind: "monitor") == .monitors)
        #expect(SessionDelegationCategory(kind: "async_monitor") == .monitors)
        #expect(SessionDelegationCategory(kind: "agentic-shell") == .other)
    }

    @Test
    func usageLatestFormatsCostDurationAndWindowPercentage() {
        let usage = SessionUsageLatest(
            label: "Opus 5.5 · 126k ctx",
            model: "claude-opus-5-5",
            effort: "high",
            contextTokens: 126_000,
            contextWindow: 1_000_000,
            contextWindowSource: "derived",
            outputTokens: 27,
            thinkingTokens: 320,
            usedPercent: 12.6,
            costUsd: 53.89,
            cumulativeDurationMs: 28_860_000
        )
        #expect(usage.formattedContextPercentOfWindow == "13% of 1.0M")
        #expect(usage.formattedCost == "$53.89")
        #expect(usage.formattedCumulativeDuration == "8h 1m")
        #expect(RuntimeElapsed.compactTokens(194_200) == "194.2k tok")
        #expect(RuntimeElapsed.compactTokens(42_000) == "42k tok")
    }

    @Test
    func apiEventAdapterPreservesWithheldReasoningCommentaryAndIntentFromItemFacts() throws {
        let withheldJSON = """
        {
          "id": "e-withheld",
          "role": "system",
          "content_text": null,
          "interaction_kind": "provider_reasoning",
          "item": {"kind": "reasoning", "visibility": "withheld"},
          "timestamp": "2026-11-15T18:00:00Z"
        }
        """.data(using: .utf8)!
        let toolJSON = """
        {
          "id": "e-tool",
          "role": "assistant",
          "tool_name": "Bash",
          "item": {"intent": "Run unit tests"},
          "timestamp": "2026-11-15T18:00:01Z"
        }
        """.data(using: .utf8)!
        let commentaryJSON = """
        {
          "id": "e-commentary",
          "role": "assistant",
          "content_text": "Checking fixtures next.",
          "item": {"phase": "commentary", "phase_source": "derived"},
          "timestamp": "2026-11-15T18:00:02Z"
        }
        """.data(using: .utf8)!

        let withheldEvent = try JSONDecoder.snakeCase.decode(APIEventResponse.self, from: withheldJSON).sessionEvent
        let toolEvent = try JSONDecoder.snakeCase.decode(APIEventResponse.self, from: toolJSON).sessionEvent
        let commentaryEvent = try JSONDecoder.snakeCase.decode(APIEventResponse.self, from: commentaryJSON).sessionEvent

        #expect(withheldEvent.reasoningWithheld)
        #expect(toolEvent.toolIntent == "Run unit tests")
        #expect(commentaryEvent.messagePhase == "commentary")
    }

    @Test
    func unexpectedResumeStopDistinguishesCleanUserExitFromCrashOrSignal() {
        #expect(!isUnexpectedResumeStop("user_closed"))
        #expect(!isUnexpectedResumeStop("remote_terminate"))
        #expect(!isUnexpectedResumeStop("bridge_stop"))
        #expect(!isUnexpectedResumeStop(nil))
        #expect(isUnexpectedResumeStop("provider_exit"))
        #expect(isUnexpectedResumeStop("provider_signal"))
        #expect(isUnexpectedResumeStop("process_gone"))
        #expect(isUnexpectedResumeStop("owner_gone"))
    }

    @Test
    func planProgressNeverCountsInProgressStepsAsDone() {
        let plan = SessionChecklist(
            items: [
                SessionChecklistItem(id: nil, title: "Audit commit", status: "in_progress", activeTitle: "Auditing commit", group: nil),
                SessionChecklistItem(id: nil, title: "Profile the build cache", status: "in_progress", activeTitle: nil, group: nil),
                SessionChecklistItem(id: nil, title: "Check the alert dashboard", status: "pending", activeTitle: nil, group: nil),
            ],
            counts: SessionChecklistCounts(total: 3, done: 0, inProgress: 2),
            currentTitle: "Audit commit",
            updatedAt: "2026-12-02T21:40:00Z",
            providerTool: "update_steps",
            explanation: nil,
            truncated: false,
            state: "active"
        )
        #expect(plan.progressLabel == "0 of 3 done")
        #expect(plan.currentLabel == "Auditing commit")
        #expect(plan.additionalRunningCount == 1)

        let done = SessionChecklist(
            items: [SessionChecklistItem(id: nil, title: "Only step", status: "done", activeTitle: nil, group: nil)],
            counts: SessionChecklistCounts(total: 1, done: 1, inProgress: 0),
            currentTitle: "Only step",
            updatedAt: "2026-12-02T21:40:00Z",
            providerTool: "update_steps",
            explanation: nil,
            truncated: false,
            state: "complete"
        )
        #expect(done.progressLabel == "All 1 done")
        #expect(done.currentLabel == nil)
        #expect(done.additionalRunningCount == 0)
    }
}
