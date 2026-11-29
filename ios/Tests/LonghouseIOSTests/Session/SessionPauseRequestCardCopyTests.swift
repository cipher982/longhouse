import Foundation
import Testing

@testable import Longhouse

/// The pause card names each request kind the way the web panel does
/// (`web/src/features/session/SessionPauseRequestPanel.tsx`). A plan approval
/// is an approve/reject decision, not a question.
struct SessionPauseRequestCardCopyTests {
    @Test func planApprovalReadsAsAPlanApproval() {
        #expect(SessionPauseRequestCard.eyebrow(kind: "plan_approval") == "Plan approval")
        #expect(SessionPauseRequestCard.fallbackTitle(kind: "plan_approval") == "Plan approval")
    }

    @Test func permissionAndQuestionKeepTheirWords() {
        #expect(SessionPauseRequestCard.eyebrow(kind: "permission_prompt") == "Permission")
        #expect(SessionPauseRequestCard.fallbackTitle(kind: "permission_prompt") == "Tool permission")
        #expect(SessionPauseRequestCard.eyebrow(kind: "question") == "Needs answer")
        #expect(SessionPauseRequestCard.fallbackTitle(kind: "question") == "Provider question")
    }
}
