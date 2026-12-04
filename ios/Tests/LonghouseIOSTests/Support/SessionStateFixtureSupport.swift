import Foundation
@testable import Longhouse

func makeSessionStateFacts(
    activity: String = "unknown",
    owned: Bool = true,
    mode: String? = nil,
    pendingInteractionKind: String? = nil,
    pendingInteractionCanRespond: Bool? = nil,
    launchState: String? = nil,
    closed: Bool = false,
    /// Overrides the run axis independently of `closed`. Exiting a terminal
    /// ends the run without closing the session, and that combination is what
    /// the ended-Helm presentation has to get right.
    runLifecycle overrideRunLifecycle: String? = nil,
    runId: String? = nil,
    resumeAvailable: Bool = false,
    branchAvailable: Bool? = nil,
    reattachAvailable: Bool = false,
    tool: String? = nil,
    startTurnAvailable: Bool = false,
    sendInputAvailable: Bool? = nil,
    accessLabel: String? = nil,
    workingSet overrideWorkingSet: String? = nil,
    unread: Bool = false,
    lastResultAt: String? = nil,
    lastResultOutcome: String? = nil,
    doneAt: String? = nil,
    transcriptConvergence: String = "current",
    commitSeq: Int? = nil,
    activityValidUntil: String? = nil,
    /// Overrides the computed primary label -- for cases the `activity`
    /// switch below cannot express, such as the server's Helm
    /// idle-persistence override presenting key "idle" while `activityState`
    /// itself is still "unknown" (its own window expired, but a fresher
    /// control lease/terminal kept the presentation plain "Idle").
    primaryOverride: SessionStateLabel? = nil
) -> SessionStateFacts {
    let available = SessionStateAction(state: "available", reason: nil)
    let canRespond = pendingInteractionCanRespond ?? (pendingInteractionKind != nil)
    let unavailable = SessionStateAction(state: "unavailable", reason: "fixture_not_granted")
    let primary: SessionStateLabel = primaryOverride ?? {
        if closed { return SessionStateLabel(key: "closed", label: "Closed", tone: "closed", observedAt: nil) }
        if pendingInteractionKind != nil && canRespond {
            let approval = pendingInteractionKind == "permission" || pendingInteractionKind == "approval" || pendingInteractionKind == "plan_approval"
            return SessionStateLabel(
                key: approval ? "needs_approval" : "needs_answer",
                label: approval ? "Needs approval" : "Needs your answer",
                tone: "blocked",
                observedAt: nil
            )
        }
        switch activity {
        case "executing": return SessionStateLabel(key: "executing", label: tool.map { "Using \($0)" } ?? "Running", tone: "running", observedAt: nil)
        case "thinking": return SessionStateLabel(key: "thinking", label: "Thinking", tone: "thinking", observedAt: nil)
        case "quiescent": return SessionStateLabel(key: "idle", label: "Idle", tone: "idle", observedAt: nil)
        // The server has no `blocked` rung: a raw provider block is not a headline.
        case "stalled": return SessionStateLabel(key: "stalled", label: "Stalled", tone: "stalled", observedAt: nil)
        default: return SessionStateLabel(key: "activity_unknown", label: "Activity unknown", tone: "quiet", observedAt: nil)
        }
    }()
    return SessionStateFacts(
        contractVersion: 1,
        presentationPolicyVersion: 1,
        mode: mode ?? (owned ? "helm" : "shadow"),
        dispositionState: closed ? "closed" : "open",
        dispositionCloseReason: closed ? "user_closed" : nil,
        launchState: launchState,
        runLifecycle: overrideRunLifecycle ?? (closed ? "ended" : "running"),
        runId: runId,
        activityState: activity,
        activityRawKind: nil,
        activityTool: tool,
        activitySource: nil,
        activityObservedAt: nil,
        activityValidUntil: activityValidUntil,
        controlOwnership: owned ? "owned" : "unowned",
        controlConnection: owned ? "connected" : "not_applicable",
        // Mirror the server's _working_set rule so fixtures cannot drift.
        workingSet: overrideWorkingSet ?? (closed
            ? "history"
            : (pendingInteractionKind != nil || activity == "thinking" || activity == "executing")
                ? "open"
                : "history"),
        unread: unread,
        lastResultAt: lastResultAt,
        lastResultOutcome: lastResultOutcome,
        doneAt: doneAt,
        startTurn: startTurnAvailable ? available : unavailable,
        sendInput: (sendInputAvailable ?? owned) ? available : unavailable,
        interrupt: owned ? available : unavailable,
        terminate: owned ? available : unavailable,
        reattach: reattachAvailable ? available : unavailable,
        resume: resumeAvailable ? available : unavailable,
        // Branching is strictly narrower than Resume, so a fixture that can
        // resume can also branch unless a test says otherwise.
        branch: (branchAvailable ?? resumeAvailable) ? available : unavailable,
        pendingInteractionKind: pendingInteractionKind,
        pendingInteractionCanRespond: pendingInteractionKind == nil ? nil : canRespond,
        transcriptConvergence: transcriptConvergence,
        primary: primary,
        // The server drops the access label entirely for an ended Helm run:
        // access and continuation are separate axes.
        access: overrideRunLifecycle == "ended" ? nil : SessionStateLabel(
            key: accessLabel == nil ? (owned ? "live_control" : "search_only") : "control_unknown",
            label: accessLabel ?? (owned ? "Live control" : "Search only"),
            tone: accessLabel == nil ? (owned ? "live" : "search") : "quiet",
            observedAt: nil
        ),
        transcript: nil,
        commitSeq: commitSeq
    ).withMirroredSignal()
}

func addingSessionStateFacts(
    _ facts: SessionStateFacts,
    to data: Data,
    sessionKey: String? = nil
) throws -> Data {
    var root = try JSONSerialization.jsonObject(with: data) as! [String: Any]
    let encoder = JSONEncoder()
    encoder.keyEncodingStrategy = .convertToSnakeCase
    let factsObject = try JSONSerialization.jsonObject(with: encoder.encode(facts))
    if let sessionKey {
        var session = root[sessionKey] as! [String: Any]
        session["state_facts"] = factsObject
        root[sessionKey] = session
    } else {
        root["state_facts"] = factsObject
    }
    return try JSONSerialization.data(withJSONObject: root)
}

extension JSONDecoder {
    func decodeSessionFixture<T: Decodable>(_ type: T.Type, from data: Data) throws -> T {
        try decode(type, from: data)
    }
}
