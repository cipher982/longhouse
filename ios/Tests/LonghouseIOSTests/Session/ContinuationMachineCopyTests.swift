import Testing
@testable import Longhouse

@Suite("Continue on another machine")
struct ContinuationMachineCopyTests {
    private func target(_ name: String, cwd: String, mechanism: String = "native_fork") -> SessionContinuationTarget {
        SessionContinuationTarget(
            deviceId: name, machineName: name, online: true, isOrigin: false, mechanism: mechanism,
            defaultCwd: cwd, workspaces: [], providerAvailable: true, unavailableReason: nil
        )
    }

    @Test func oneMachineIsNamedAndSeveralAreAChoice() {
        let laptop = target("laptop", cwd: "/home/a/git/x")
        #expect(ContinuationMachineCopy.buttonTitle(for: [laptop]) == "Continue on laptop")
        #expect(ContinuationMachineCopy.buttonTitle(for: [laptop, target("attic", cwd: "~")]) == "Continue on another machine")
    }

    @Test func machinesWithoutTheProjectFolderAreFlaggedAndComeLast() {
        let attic = target("attic", cwd: "~")
        let laptop = target("laptop", cwd: "/home/a/git/x")
        #expect(ContinuationMachineCopy.lacksProjectFolder(attic, originCwd: "/Users/a/git/x"))
        #expect(!ContinuationMachineCopy.lacksProjectFolder(laptop, originCwd: "/Users/a/git/x"))
        #expect(ContinuationMachineCopy.ordered([attic, laptop], originCwd: "/Users/a/git/x").map(\.deviceId) == ["laptop", "attic"])
    }

    @Test func aSessionInTheHomeFolderHasNoProjectFolderToMiss() {
        let attic = target("attic", cwd: "~")
        for home in [nil, "~", "/Users/a", "/home/a/"] as [String?] {
            #expect(!ContinuationMachineCopy.lacksProjectFolder(attic, originCwd: home))
        }
    }

    @Test func historyAndTheOriginalSessionAreStatedPlainly() {
        #expect(ContinuationMachineCopy.history(for: target("a", cwd: "~")) == "Full history")
        #expect(ContinuationMachineCopy.history(for: target("a", cwd: "~", mechanism: "handoff_brief")) == "Summary only")
        #expect(ContinuationMachineCopy.abbreviated("/Users/a/git/x") == "~/git/x")
        #expect(ContinuationMachineCopy.abbreviated("/srv/x") == "/srv/x")
        #expect(ContinuationMachineCopy.originalSessionNote(machineName: "studio", runEnded: true)
            == "The original session stays on studio.")
        #expect(ContinuationMachineCopy.originalSessionNote(machineName: "studio", runEnded: false).contains("may carry on"))
    }
}
