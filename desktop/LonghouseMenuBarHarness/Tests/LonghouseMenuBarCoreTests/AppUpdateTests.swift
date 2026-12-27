import Testing
@testable import LonghouseMenuBarCore

struct AppUpdateTests {
    private func follow(_ app: String?, _ version: String?, _ channel: String? = "release") -> String? {
        AppUpdate.releaseToInstall(app: app, engine: .init(version: version, channel: channel))
    }

    @Test func theAppFollowsANewerReleaseOnly() {
        #expect(follow("0.1.9", "0.1.10") == "0.1.10")
        #expect(follow("0.1.10", "0.1.10") == nil)
        // A rollback of the Machine Agent does not take the app back.
        #expect(follow("0.1.10", "0.1.9") == nil)
        #expect(AppUpdate.releaseToInstall(app: "0.1.9", engine: nil) == nil)
    }

    @Test func aBuildMadeOnThisMacNeitherFollowsNorLeads() {
        #expect(follow("0.1.9-local", "0.1.10") == nil)
        #expect(follow("0.0.0", "0.1.10") == nil)
        #expect(follow(nil, "0.1.10") == nil)
        #expect(follow("0.1.9", "0.1.10", "dev") == nil)
        #expect(follow("0.1.9", nil) == nil)
    }
}
