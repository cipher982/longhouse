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
        #expect(ContinuationMachineCopy.lacksProjectFolder(target("b", cwd: ""), originCwd: "/Users/a/git/x"))
        #expect(ContinuationMachineCopy.lacksProjectFolder(target("b", cwd: "/home/b/"), originCwd: "/Users/a/git/x"))
        #expect(!ContinuationMachineCopy.lacksProjectFolder(laptop, originCwd: "/Users/a/git/x"))
        #expect(ContinuationMachineCopy.ordered([attic, laptop], originCwd: "/Users/a/git/x").map(\.deviceId) == ["laptop", "attic"])
    }

    @Test func aSessionInTheHomeFolderHasNoProjectFolderToMiss() {
        let attic = target("attic", cwd: "~")
        for home in [nil, "~", "~/", "/Users/a", "/home/a/"] as [String?] {
            #expect(!ContinuationMachineCopy.lacksProjectFolder(attic, originCwd: home))
        }
    }

    @Test func historyAndTheOriginalSessionAreStatedPlainly() {
        #expect(ContinuationMachineCopy.history(for: target("a", cwd: "~")) == "Full history")
        #expect(ContinuationMachineCopy.history(for: target("a", cwd: "~", mechanism: "handoff_brief")) == "New chat from a summary")
        #expect(ContinuationMachineCopy.abbreviated("/Users/a/git/x") == "~/git/x")
        #expect(ContinuationMachineCopy.abbreviated("/srv/x") == "/srv/x")
        #expect(ContinuationMachineCopy.folder(for: target("a", cwd: "~")) == "Home folder")
        func note(finished: Bool, offline: Bool) -> String {
            ContinuationMachineCopy.originalSessionNote(machineName: "studio", workFinished: finished, machineOffline: offline)
        }
        #expect(note(finished: true, offline: true) == "The original session stays on studio.")
        #expect(note(finished: false, offline: true).contains("when it reconnects"))
        #expect(!note(finished: false, offline: false).contains("reconnects"))
    }

    @Test func theOfflineNoticePromisesOnlyWhatTheSessionCanDo() {
        typealias Copy = ContinuationMachineCopy
        #expect(Copy.offlineTitle(machineName: "studio") == "studio is offline")
        #expect(Copy.offlineDetail(endedHelmRun: false, mayStillBeWorking: false) == "You can reply here when it's back.")
        #expect(Copy.offlineDetail(endedHelmRun: false, mayStillBeWorking: true).hasSuffix("The agent may still be working."))
        #expect(Copy.offlineDetail(endedHelmRun: true, mayStillBeWorking: true) == "This session's run has ended.")
    }
}
