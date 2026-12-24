import Foundation
import Testing

@testable import Longhouse

/// The activity axis must stop claiming work once its evidence window passes.
///
/// A view holding a snapshot renders whatever it last received for as long as it
/// stays on screen. A wedged turn sends no further frame, so without expiry a
/// correct server and a "Working" bar coexist indefinitely -- ten hours, in the
/// incident this came from.
struct ActivityEvidenceExpiryTests {
    private func at(_ iso: String) -> Date {
        guard let date = LonghouseDateParser.parse(iso) else {
            fatalError("fixture timestamp did not parse: \(iso)")
        }
        return date
    }

    @Test
    func evidenceInsideItsWindowStillReportsWork() {
        let facts = makeSessionStateFacts(activity: "executing", activityValidUntil: "2026-08-23T12:10:00Z")
        #expect(facts.activityEvidenceIsLive(asOf: at("2026-08-23T12:05:00Z")))
    }

    @Test
    func evidencePastItsWindowStopsReportingWork() {
        let facts = makeSessionStateFacts(activity: "executing", activityValidUntil: "2026-08-23T12:10:00Z")
        #expect(!facts.activityEvidenceIsLive(asOf: at("2026-08-23T22:10:00Z")))
    }

    @Test
    func aLiveClaimRequiresAnExplicitUnexpiredInstant() {
        let now = at("2026-08-23T12:10:00Z")
        for raw in [nil, "invalid", "2026-08-23T12:12:00", "2026-08-23T12:10:00Z"] as [String?] {
            var facts = makeSessionStateFacts(activity: "executing", activityValidUntil: raw)
            facts.signal = SessionStateSignal(state: "working", validUntil: raw)
            #expect(!facts.activityEvidenceIsLive(asOf: now))
            #expect(facts.servedSignal(asOf: now) == .unknown)
        }
        #expect(SessionClock.deadline("2026-08-23T07:10:00-05:00") == now)
    }

    @Test
    func responseAcrossSleepCannotExtendADeadline() throws {
        let response = try #require(HTTPURLResponse(
            url: URL(string: "https://example.org/api/timeline/")!, statusCode: 200,
            httpVersion: nil, headerFields: ["Date": "Sun, 23 Aug 2026 12:00:00 GMT"]
        ))
        let now = at("2026-08-23T12:10:00Z")
        #expect(SessionClock.sample(response, elapsed: .seconds(600), now: now) == nil)
        #expect(SessionClock.sample(response, elapsed: .milliseconds(2001), now: now) == nil)
        #expect(SessionClock.sample(response, elapsed: .milliseconds(500), now: now) == -598.5)
    }

    @Test
    func fractionalSecondWindowsParse() {
        let facts = makeSessionStateFacts(activity: "executing", activityValidUntil: "2026-08-23T12:10:00.123456Z")
        #expect(facts.activityEvidenceIsLive(asOf: at("2026-08-23T12:09:00Z")))
        #expect(!facts.activityEvidenceIsLive(asOf: at("2026-08-23T12:11:00Z")))
    }

    @Test
    func ledgerStopsWorkAtExpiryEvenWhenViewerIsConnected() {
        let facts = makeSessionStateFacts(
            activity: "executing",
            activityValidUntil: "2026-08-23T12:10:00Z"
        )
        #expect(
            facts.ledgerEvidence(asOf: at("2026-08-23T12:11:00Z")) == .uncertain
        )
    }

    @Test
    func aLiveWindowKeepsItsClaimOnEveryViewerTransport() {
        // The socket is not provider evidence. `connecting` is the ordinary
        // first frame of every open and every return from the background, and
        // `disconnected` says only that updates are not arriving -- neither is a
        // statement about the provider, so neither may rewrite the claim.
        let facts = makeSessionStateFacts(
            activity: "executing",
            activityValidUntil: "2026-08-23T12:10:00Z"
        )
        #expect(facts.ledgerEvidence(asOf: at("2026-08-23T12:05:00Z")) == .working)
        #expect(facts.ledgerEvidence(asOf: at("2026-08-23T12:09:59Z")) == .working)
    }

    @Test
    func anIdleSessionStaysQuietOnEveryViewerTransport() {
        let facts = makeSessionStateFacts(activity: "quiescent", activityValidUntil: nil)
        #expect(facts.ledgerEvidence(asOf: at("2026-08-23T12:05:00Z")) == .quiet)
    }

    @Test
    func aPendingInteractionOutranksAnExpiredWindow() {
        let facts = makeSessionStateFacts(
            activity: "executing",
            pendingInteractionKind: "approval",
            activityValidUntil: "2026-08-23T12:10:00Z"
        )
        #expect(
            facts.ledgerEvidence(asOf: at("2026-08-23T12:11:00Z")) == .attention
        )
    }

    @Test
    func delegatedDetailWorkUsesItsOwnWindowAndPreservesParentAndInteractionPrecedence() {
        let primary = SessionStateLabel(
            key: "delegated_work", label: "Background", tone: "active", observedAt: nil
        )
        var facts = makeSessionStateFacts(
            activity: "quiescent",
            workingSet: "open",
            activityValidUntil: "2026-08-23T12:01:00Z",
            primaryOverride: primary
        )
        facts.delegation = SessionDelegationFacts(
            state: "pending", count: 1, kinds: ["subagent": 1], source: "claude_hook",
            observedAt: "2026-08-23T12:00:00Z", validUntil: "2026-08-23T12:30:00Z", items: nil
        )
        facts = facts.withMirroredSignal()
        #expect(facts.ledgerEvidence(asOf: at("2026-08-23T12:05:00Z")) == .working)
        #expect(facts.ledgerEvidence(asOf: at("2026-08-23T12:30:00Z")) == .uncertain)
        // The server serves delegated work only once the parent loop is
        // quiescent, so "delegated over an expired parent" is no longer an
        // input the app has to fence.

        var interaction = makeSessionStateFacts(
            activity: "quiescent", pendingInteractionKind: "question",
            activityValidUntil: "2026-08-23T12:01:00Z"
        )
        interaction.delegation = facts.delegation
        #expect(interaction.ledgerEvidence(asOf: at("2026-08-23T12:05:00Z")) == .attention)

        let passivePrimary = SessionStateLabel(
            key: "delegated_work", label: "Background · 1 command", tone: "idle", observedAt: nil
        )
        var passiveFacts = makeSessionStateFacts(
            activity: "quiescent",
            activityValidUntil: "2026-08-23T12:01:00Z",
            primaryOverride: passivePrimary
        )
        passiveFacts.delegation = SessionDelegationFacts(
            state: "pending", count: 1, kinds: ["shell": 1], source: "claude_hook",
            observedAt: "2026-08-23T12:00:00Z", validUntil: "2026-08-23T12:30:00Z", items: nil
        )
        passiveFacts = passiveFacts.withMirroredSignal()
        #expect(passiveFacts.servedSignal(asOf: at("2026-08-23T12:05:00Z")) == .quiet)
        #expect(passiveFacts.ledgerEvidence(asOf: at("2026-08-23T12:05:00Z")) == .quiet)
        #expect(passiveFacts.servedSignal(asOf: at("2026-08-23T12:30:00Z")) == .unknown)
        #expect(passiveFacts.ledgerEvidence(asOf: at("2026-08-23T12:30:00Z")) == .uncertain)
    }

    @Test
    func aPayloadWithoutTheServedSignalReadsUncertain() {
        // An older host or cache: no served signal means no valid claim,
        // whatever the headline says. Missing evidence is uncertain, never
        // quiet, and the app does not rebuild the axis.
        var facts = makeSessionStateFacts(activity: "executing", activityValidUntil: "2026-08-23T12:30:00Z")
        facts.signal = nil
        let now = at("2026-08-23T12:05:00Z")
        #expect(facts.workClaimValidUntil == nil)
        #expect(facts.workClaimExpired(asOf: now))
        #expect(facts.servedSignal(asOf: now) == .unknown)
        #expect(facts.ledgerEvidence(asOf: now) == .uncertain)
    }

    @Test
    func startingUsesItsServedWorkClaimRatherThanTheQuietParentClock() {
        let primary = SessionStateLabel(key: "starting", label: "Starting", tone: "active", observedAt: nil)
        var facts = makeSessionStateFacts(
            activity: "quiescent", launchState: "dispatched", runLifecycle: "starting", workingSet: "open",
            activityValidUntil: "2026-08-23T12:01:00Z", primaryOverride: primary
        )
        facts.signal = SessionStateSignal(state: "working", validUntil: "2026-08-23T12:06:00Z")
        #expect(facts.ledgerEvidence(asOf: at("2026-08-23T12:05:00Z")) == .working)
        #expect(facts.workClaimExpired(asOf: at("2026-08-23T12:06:00Z")))
    }

    @Test
    func elapsedStopsAtExpiryWithoutCountingFutureValidity() {
        let now = at("2026-08-23T12:05:00Z")
        let future = at("2026-08-23T12:10:00Z")
        let expired = at("2026-08-23T12:04:00Z")
        #expect(RuntimeElapsed.observedEnd(validUntil: future, now: now) == now)
        #expect(RuntimeElapsed.observedEnd(validUntil: expired, now: now) == expired)
    }

    @Test
    func recoveryRequiresAnInterruptionAndANewProviderObservation() {
        var status = SessionLedgerNoticeState()
        let now = at("2026-08-23T12:05:00Z")
        let original = SessionProviderEvidenceIdentity(observedAt: "first", state: "executing", tool: "Read", source: "provider")
        let fresh = SessionProviderEvidenceIdentity(observedAt: "second", state: "executing", tool: "Read", source: "provider")
        status.observe(state: .uncertain, evidence: nil, resultAt: nil, now: now)
        status.observe(state: .working, evidence: original, resultAt: nil, now: now)
        #expect(status.notice == nil)
        status.observe(state: .uncertain, evidence: original, resultAt: nil, now: now)
        status.observe(state: .working, evidence: original, resultAt: nil, now: now)
        #expect(status.notice == nil)
        status.observe(state: .working, evidence: fresh, resultAt: nil, now: now)
        #expect(status.notice == .restored)
        let deadline = status.until
        status.observe(state: .working, evidence: fresh, resultAt: nil, now: now.addingTimeInterval(1))
        #expect(status.until == deadline)
        status.observe(state: .uncertain, evidence: fresh, resultAt: nil, now: now)
        #expect(status.notice == nil)
    }

    @Test
    func newWorkOrApprovalSupersedesCompletionNotices() {
        var status = SessionLedgerNoticeState()
        let now = at("2026-08-23T12:05:00Z")
        status.observe(state: .working, evidence: nil, resultAt: nil, now: now)
        status.observe(state: .quiet, evidence: nil, resultAt: "result-1", now: now)
        #expect(status.notice == .finished)
        status.observe(state: .working, evidence: nil, resultAt: "result-1", now: now)
        #expect(status.notice == nil)
        status.observe(state: .quiet, evidence: nil, resultAt: "result-2", now: now)
        status.observe(state: .attention, evidence: nil, resultAt: "result-2", now: now)
        #expect(status.notice == nil)
    }


    @Test
    func pendingInteractionKeepsAttentionAboveAnExpiredWindow() {
        let facts = makeSessionStateFacts(
            activity: "executing",
            pendingInteractionKind: "approval",
            activityValidUntil: "2026-08-23T12:10:00Z"
        )
        #expect(
            facts.ledgerEvidence(
                asOf: at("2026-08-23T12:11:00Z")
            ) == .attention
        )
    }
}
