#if DEBUG
import Foundation

extension SessionStateFacts {
    /// Fixture-only mirror of the server's `session_state_contract._signal`.
    ///
    /// Previews, UI-test fixtures and unit tests hand-build state facts; a real
    /// host always serves `presentation.signal`, so fixtures must too. This
    /// recomputes it from the headline the fixture chose. Never used by
    /// production code: the app reads the served value.
    func withMirroredSignal() -> SessionStateFacts {
        var copy = self
        copy.signal = Self.mirroredSignal(primary: primary, activityState: activityState,
                                          activityValidUntil: activityValidUntil,
                                          delegationValidUntil: delegation?.validUntil,
                                          workingSet: workingSet)
        return copy
    }

    static func mirroredSignal(
        primary: SessionStateLabel?,
        activityState: String,
        activityValidUntil: String?,
        delegationValidUntil: String?,
        workingSet: String = "open"
    ) -> SessionStateSignal {
        guard let primary else { return SessionStateSignal(state: "unknown", validUntil: nil) }
        if primary.key == "closed" || primary.tone == "closed" {
            return SessionStateSignal(state: "closed", validUntil: nil)
        }
        let signal: SessionStateSignal
        if primary.tone == "blocked" || primary.tone == "stalled" {
            signal = SessionStateSignal(
                state: "attention",
                validUntil: primary.key == "stalled" ? activityValidUntil : nil
            )
        } else if ["running", "thinking", "active"].contains(primary.tone) {
            let validUntil: String?
            if primary.key == "delegated_work" {
                validUntil = delegationValidUntil
            } else if activityState == "thinking" || activityState == "executing" {
                validUntil = activityValidUntil
            } else {
                validUntil = nil
            }
            signal = SessionStateSignal(state: "working", validUntil: validUntil)
        } else if primary.key == "delegated_work" && primary.tone == "idle" {
            signal = SessionStateSignal(state: "quiet", validUntil: delegationValidUntil)
        } else if ["idle", "ready"].contains(primary.key) {
            signal = SessionStateSignal(state: "quiet", validUntil: nil)
        } else {
            signal = SessionStateSignal(state: "unknown", validUntil: nil)
        }
        if workingSet != "open", signal.state == "working" || signal.state == "attention" {
            return SessionStateSignal(state: "quiet", validUntil: nil)
        }
        if signal.validUntil == nil && (signal.state == "working" || primary.key == "stalled" || primary.key == "delegated_work") {
            return SessionStateSignal(state: signal.state, validUntil: "2099-01-01T00:00:00Z")
        }
        return signal
    }
}
#endif
