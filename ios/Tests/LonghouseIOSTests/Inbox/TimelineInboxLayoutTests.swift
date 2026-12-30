import Foundation
import Testing
@testable import Longhouse

struct TimelineInboxLayoutTests {
    @Test
    func partitionsCanonicalFactsIntoOpenAndHistoryWithoutDuplication() {
        let needs = session(
            id: "needs",
            facts: makeSessionStateFacts(
                activity: "blocked",
                pendingInteractionKind: "permission",
                workingSet: "open"
            ),
            startedAt: "2026-08-01T12:00:00Z"
        )
        let quietOpen = session(
            id: "quiet-open",
            facts: makeSessionStateFacts(activity: "quiescent", workingSet: "open"),
            startedAt: "2026-08-01T10:00:00Z"
        )
        let unreadConsole = session(
            id: "open-unread",
            facts: makeSessionStateFacts(
                activity: "quiescent",
                mode: "console",
                runLifecycle: "ended",
                workingSet: "open",
                unread: true,
                lastResultAt: "2026-08-01T11:30:00Z",
                lastResultOutcome: "completed"
            ),
            startedAt: "2026-08-01T11:00:00Z"
        )
        let doneConsole = session(
            id: "done-console",
            facts: makeSessionStateFacts(
                activity: "quiescent",
                mode: "console",
                runLifecycle: "ended",
                workingSet: "history",
                unread: false,
                lastResultAt: "2026-08-01T10:00:00Z",
                lastResultOutcome: "completed",
                doneAt: "2026-08-01T12:30:00Z"
            ),
            startedAt: "2026-08-01T08:00:00Z"
        )
        let recent = session(
            id: "recent",
            facts: makeSessionStateFacts(activity: "quiescent", workingSet: "history"),
            startedAt: "2026-08-01T11:00:00Z"
        )

        let layout = buildTimelineInboxLayout([
            recent, doneConsole, unreadConsole, needs, quietOpen,
        ])

        #expect(layout.open.map(\.id) == ["needs", "open-unread", "quiet-open"])
        #expect(layout.history.map(\.id) == ["done-console", "recent"])
        #expect(unreadConsole.canMarkDone == true)
        #expect(needs.canMarkDone == false)
        #expect(doneConsole.canMarkDone == false)
        #expect(doneConsole.stateFacts.canReopenConsole == true)

        let allIDs = layout.open + layout.history
        #expect(allIDs.count == Set(allIDs.map(\.id)).count)
        #expect(Set(allIDs.map(\.id)) == Set([
            "needs", "quiet-open", "open-unread", "done-console", "recent",
        ]))
    }

    @Test
    func stalledWithoutExplicitInteractionStaysOpenWithoutAttentionFlag() {
        let stalled = session(
            id: "stalled",
            facts: makeSessionStateFacts(activity: "stalled", workingSet: "open")
        )

        let layout = buildTimelineInboxLayout([stalled])

        #expect(stalled.needsAttention == false)
        #expect(layout.open.map(\.id) == ["stalled"])
    }

    @Test
    func needsAttentionIncludesOnlyAnswerableInteractionsInPlace() {
        let answerableEnded = session(
            id: "answerable-ended",
            facts: makeSessionStateFacts(
                activity: "quiescent",
                pendingInteractionKind: "question",
                pendingInteractionCanRespond: true,
                runLifecycle: "ended",
                workingSet: "open"
            )
        )
        let providerLocal = session(
            id: "provider-local",
            facts: makeSessionStateFacts(
                activity: "quiescent",
                pendingInteractionKind: "question",
                pendingInteractionCanRespond: false,
                workingSet: "open"
            )
        )

        let layout = buildTimelineInboxLayout([answerableEnded, providerLocal])

        #expect(layout.open.map(\.id) == ["answerable-ended", "provider-local"])
        #expect(answerableEnded.needsAttention == true)
        #expect(providerLocal.needsAttention == false)
        #expect(TimelineSignal.resolve(for: answerableEnded) == .attention)
        #expect(TimelineSignal.resolve(for: providerLocal) == .quiet)
    }

    @Test
    func providerAuthenticationSignalsAttentionWithoutAnAnswerableQuestion() {
        let authRequired = session(
            id: "auth-required",
            facts: makeSessionStateFacts(
                activity: "quiescent",
                workingSet: "open",
                primaryOverride: SessionStateLabel(
                    key: "provider_auth_required",
                    label: "Sign-in needed",
                    tone: "blocked",
                    observedAt: nil
                )
            )
        )

        #expect(authRequired.stateFacts.hasAnswerablePendingInteraction == false)
        #expect(TimelineSignal.resolve(for: authRequired) == .attention)
    }

    @Test
    func failedRunRetainsItsLabelWithoutAResponseWait() {
        let now = LonghouseDateParser.parse("2026-09-25T16:05:00Z")!
        let failed = session(
            id: "failed-run",
            facts: makeSessionStateFacts(
                activity: "blocked",
                workingSet: "open",
                activityValidUntil: "2026-09-25T16:10:00Z",
                primaryOverride: SessionStateLabel(key: "ended", label: "Run failed", tone: "blocked", observedAt: nil)
            )
        )

        #expect(failed.stateFacts.hasAnswerablePendingInteraction == false)
        #expect(TimelineSignal.resolve(for: failed, asOf: now) == .attention)
        #expect(failed.spokenStatusLabel(asOf: now) == "Run failed")
    }

    @Test
    func sectionsKeepAFrozenOrderWhileTheEvidenceClockMoves() {
        // Two snapshots of the same two open sessions. Between them every
        // anchor moved — the engine re-stamps heads for idle sessions too, so
        // an anchor is not a stable thing to sort on. Starts did not move.
        let olderFirst = session(
            id: "older",
            facts: makeSessionStateFacts(activity: "quiescent", workingSet: "open"),
            startedAt: "2026-08-01T10:00:00Z",
            anchorAt: "2026-08-01T10:00:00Z"
        )
        let newerFirst = session(
            id: "newer",
            facts: makeSessionStateFacts(activity: "quiescent", workingSet: "open"),
            startedAt: "2026-08-01T11:00:00Z",
            anchorAt: "2026-08-01T11:00:00Z"
        )
        let olderSecond = session(
            id: "older",
            facts: makeSessionStateFacts(activity: "quiescent", workingSet: "open"),
            startedAt: "2026-08-01T10:00:00Z",
            anchorAt: "2026-08-01T12:30:00Z"
        )
        let newerSecond = session(
            id: "newer",
            facts: makeSessionStateFacts(activity: "quiescent", workingSet: "open"),
            startedAt: "2026-08-01T11:00:00Z",
            anchorAt: "2026-08-01T12:00:00Z"
        )

        let first = buildTimelineInboxLayout([olderFirst, newerFirst]).open.map(\.id)
        let second = buildTimelineInboxLayout([olderSecond, newerSecond]).open.map(\.id)

        #expect(first == ["newer", "older"])
        #expect(second == first)
    }

    @Test
    func aReopenedSessionComesFirstInOpenAndAJustDoneOneFirstInHistory() {
        var reopenedFacts = makeSessionStateFacts(activity: "quiescent", workingSet: "open")
        reopenedFacts.openedAt = "2026-08-01T11:00:00Z"
        var doneFacts = makeSessionStateFacts(activity: "quiescent", workingSet: "history")
        doneFacts.doneAt = "2026-08-01T11:30:00Z"
        let layout = buildTimelineInboxLayout([
            session(
                id: "launched-later",
                facts: makeSessionStateFacts(activity: "quiescent", workingSet: "open"),
                startedAt: "2026-08-01T10:00:00Z"
            ),
            session(id: "reopened", facts: reopenedFacts, startedAt: "2026-07-20T10:00:00Z"),
            session(
                id: "recent",
                facts: makeSessionStateFacts(activity: "quiescent", workingSet: "history"),
                startedAt: "2026-08-01T10:30:00Z"
            ),
            session(id: "just-done", facts: doneFacts, startedAt: "2026-07-20T10:00:00Z"),
        ])

        #expect(layout.open.map(\.id) == ["reopened", "launched-later"])
        #expect(layout.history.map(\.id) == ["just-done", "recent"])
    }

    @Test
    func recentFloatsTheSessionTheOwnerLastSentInputTo() {
        // Recent sorts by the later of the owner's last composer input and
        // the start/close time; input never moves open work.
        func facts(workingSet: String, input: String?) -> SessionStateFacts {
            var facts = makeSessionStateFacts(activity: "quiescent", workingSet: workingSet)
            facts.lastUserInputAt = input
            return facts
        }
        let console = session(
            id: "console",
            facts: facts(workingSet: "history", input: "2026-08-01T11:30:00Z"),
            startedAt: "2026-07-25T10:00:00Z"
        )
        let newer = session(
            id: "newer",
            facts: facts(workingSet: "history", input: nil),
            startedAt: "2026-08-01T11:00:00Z"
        )
        let openOld = session(
            id: "open-old",
            facts: facts(workingSet: "open", input: "2026-08-01T11:45:00Z"),
            startedAt: "2026-08-01T09:00:00Z"
        )
        let openNew = session(
            id: "open-new",
            facts: facts(workingSet: "open", input: nil),
            startedAt: "2026-08-01T10:00:00Z"
        )

        let layout = buildTimelineInboxLayout([newer, console, openOld, openNew])

        #expect(layout.history.map(\.id) == ["console", "newer"])
        #expect(layout.open.map(\.id) == ["open-new", "open-old"])
    }

    @Test
    func exitedHelmSessionSignalsClosedAndRecedesWithoutClosingDisposition() {
        let now = LonghouseDateParser.parse("2026-08-01T12:15:00Z")!
        let exitedHelm = SessionSummary(
            id: "exited-helm",
            title: "Session exited-helm",
            presenceState: "quiescent",
            provider: "claude",
            project: "longhouse",
            lastActivityAt: "2026-08-01T12:10:00Z",
            startedAt: "2026-08-01T09:00:00Z",
            homeLabel: "cinder",
            timelineAnchorAt: "2026-08-01T12:10:00Z",
            runtimeDisplay: runtimeDisplay(
                for: makeSessionStateFacts(
                    activity: "quiescent",
                    runLifecycle: "ended",
                    workingSet: "history",
                    primaryOverride: SessionStateLabel(
                        key: "ended",
                        label: "Ended",
                        tone: "closed",
                        observedAt: "2026-08-01T12:10:00Z"
                    )
                )
            ),
            stateFacts: makeSessionStateFacts(
                activity: "quiescent",
                runLifecycle: "ended",
                workingSet: "history",
                primaryOverride: SessionStateLabel(
                    key: "ended",
                    label: "Ended",
                    tone: "closed",
                    observedAt: "2026-08-01T12:10:00Z"
                )
            )
        )
        let olderRecent = session(
            id: "older-recent",
            facts: makeSessionStateFacts(activity: "quiescent", workingSet: "history"),
            startedAt: "2026-08-01T11:00:00Z",
            anchorAt: "2026-08-01T11:00:00Z"
        )

        #expect(exitedHelm.isClosed == false)
        #expect(exitedHelm.isReceded == true)
        #expect(TimelineSignal.resolve(for: exitedHelm, asOf: now) == .closed)
        #expect(exitedHelm.spokenStatusLabel(asOf: now) == "Ended")
        #expect(stateDurationLabel(for: exitedHelm) == nil)
        #expect(HearthSnapshot(session: exitedHelm, suppressed: false, now: now).mode == .ended)

        let layout = buildTimelineInboxLayout([olderRecent, exitedHelm])
        #expect(layout.history.map(\.id) == ["exited-helm", "older-recent"])
    }

    @Test
    func residentCapKeepsEveryOpenRowAndCutsHistoryInstead() {
        // The quiet-but-open Helm row carries the oldest anchor, so a naive
        // prefix(limit) drops exactly the session the server tiered into view.
        let quietOpen = session(
            id: "quiet-open",
            facts: makeSessionStateFacts(activity: "quiescent", workingSet: "open")
        )
        let history = (0..<6).map {
            session(id: "history-\($0)", facts: makeSessionStateFacts(activity: "quiescent", workingSet: "history"))
        }

        let capped = SessionSummary.residentCap(history + [quietOpen], limit: 3)

        #expect(capped.count == 3)
        #expect(capped.first?.id == "quiet-open")
        #expect(capped.dropFirst().map(\.id) == ["history-0", "history-1"])
    }

    @Test
    func driftTitleIsAnEchoWhenItStartsWithATruncatedHeadline() {
        // The same rule as web's getDriftTitle: a headline cut with "…" whose
        // text the live title starts with says nothing new on a "now:" line.
        func summary(title: String, drift: String?) -> SessionSummary {
            SessionSummary(
                id: "s",
                title: title,
                presenceState: "thinking",
                provider: "codex",
                project: "longhouse",
                lastActivityAt: "2026-08-01T12:00:00Z",
                summaryTitle: drift,
                runtimeDisplay: runtimeDisplay(for: makeSessionStateFacts(activity: "thinking", workingSet: "open")),
                stateFacts: makeSessionStateFacts(activity: "thinking", workingSet: "open")
            )
        }
        #expect(summary(title: "Fix the timeline rail…", drift: "Fix the timeline rail ordering bug").driftTitle == nil)
        #expect(summary(title: "Fix  the rail", drift: "Fix the rail").driftTitle == nil)
        #expect(summary(title: "Fix the rail", drift: "Ship the outbox").driftTitle == "Ship the outbox")
        #expect(summary(title: "Fix the rail", drift: "  ").driftTitle == nil)
    }

    @Test
    func residentCapKeepsAnOlderOpenConsoleSession() {
        // The server admits open Console sessions by predicate, so a burst of
        // newer history must not push an open Console row off the phone's list.
        let olderOpenConsole = session(
            id: "older-open-console",
            facts: makeSessionStateFacts(
                activity: "quiescent",
                mode: "console",
                runLifecycle: "ended",
                workingSet: "open",
                unread: true,
                lastResultAt: "2026-08-01T10:00:00Z",
                lastResultOutcome: "completed"
            )
        )
        let history = (0..<6).map {
            session(id: "history-\($0)", facts: makeSessionStateFacts(activity: "quiescent", workingSet: "history"))
        }

        let capped = SessionSummary.residentCap(history + [olderOpenConsole], limit: 3)

        #expect(capped.count == 3)
        #expect(capped.map(\.id).contains("older-open-console"))
    }

    @Test
    func passiveDelegatedWorkResolvesToBackgroundHearthWhileFresh() {
        let now = LonghouseDateParser.parse("2026-08-01T12:05:00Z")!
        let expired = LonghouseDateParser.parse("2026-08-01T12:30:00Z")!
        var facts = makeSessionStateFacts(
            activity: "quiescent",
            workingSet: "open",
            primaryOverride: SessionStateLabel(
                key: "delegated_work",
                label: "Background · 1 command",
                tone: "idle",
                observedAt: "2026-08-01T12:00:00Z"
            )
        )
        facts.delegation = SessionDelegationFacts(
            state: "pending",
            count: 1,
            kinds: ["shell": 1],
            source: "claude_hook",
            observedAt: "2026-08-01T12:00:00Z",
            validUntil: "2026-08-01T12:30:00Z",
            items: nil
        )
        facts = facts.withMirroredSignal()

        let passiveRow = session(id: "passive-shell", facts: facts)
        #expect(TimelineSignal.resolve(for: passiveRow, asOf: now) == .quiet)
        #expect(HearthSnapshot(session: passiveRow, suppressed: false, now: now).mode == .background)
        #expect(HearthSnapshot(session: passiveRow, suppressed: true, now: now).mode == .idle)
        #expect(HearthSnapshot(session: passiveRow, suppressed: false, now: expired).mode == .idle)
    }

    @Test
    func historyHearthSnapshotsRestEvenWhenTheServedSignalIsLive() {
        let now = LonghouseDateParser.parse("2026-08-01T12:05:00Z")!
        var liveFacts = makeSessionStateFacts(activity: "executing", workingSet: "history")
        liveFacts.signal = SessionStateSignal(state: "working", validUntil: "2099-01-01T00:00:00Z")
        let liveHistory = session(id: "live-history", facts: liveFacts)
        #expect(TimelineSignal.resolve(for: liveHistory, asOf: now) == .working)
        #expect(HearthSnapshot(session: liveHistory, suppressed: false, now: now).mode == .working)
        #expect(HearthSnapshot(session: liveHistory, suppressed: false, resting: true, now: now).mode == .idle)

        let closedHistory = session(
            id: "closed-history",
            facts: makeSessionStateFacts(activity: "quiescent", closed: true, workingSet: "history")
        )
        #expect(HearthSnapshot(session: closedHistory, suppressed: false, resting: true, now: now).mode == .ended)
    }

    private func session(
        id: String,
        facts: SessionStateFacts,
        startedAt: String? = nil,
        anchorAt: String? = nil
    ) -> SessionSummary {
        SessionSummary(
            id: id,
            title: "Session \(id)",
            presenceState: facts.activityState,
            provider: "codex",
            project: "longhouse",
            lastActivityAt: "2026-08-01T12:00:00Z",
            startedAt: startedAt,
            homeLabel: "cube",
            timelineAnchorAt: anchorAt ?? "2026-08-01T12:00:00Z",
            runtimeDisplay: runtimeDisplay(for: facts),
            stateFacts: facts
        )
    }

    private func runtimeDisplay(for facts: SessionStateFacts) -> SessionRuntimeDisplay {
        SessionRuntimeDisplay(
            truthTier: "fixture",
            signalTier: "fixture",
            state: facts.activityState,
            tone: facts.activityState,
            headline: facts.activityState,
            detail: nil,
            phaseLabel: facts.activityState,
            compactToolLabel: nil,
            isLive: facts.workingSet == "open",
            isExecuting: facts.activityState == "executing",
            needsAttention: facts.hasAnswerablePendingInteraction,
            isIdle: facts.activityState == "quiescent",
            isStalled: facts.activityState == "stalled",
            isManagedLocalTruth: true,
            hasSignal: true,
            controlPath: "managed",
            activityRecency: "recent",
            lifecycle: facts.workingSet,
            hostState: "online",
            terminalReason: nil
        )
    }
}
