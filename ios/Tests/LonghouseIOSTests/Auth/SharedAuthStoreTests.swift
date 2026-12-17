import Foundation
import Testing
@testable import Longhouse

struct SharedAuthStoreTests {
    @Test
    func insecureHTTPOptInCoversOnlyTheAddressItWasGivenFor() throws {
        guard SharedAuthStore.isAppGroupAvailable else {
            return
        }
        let previousServer = SharedAuthStore.loadServerURL()
        defer {
            SharedAuthStore.saveInsecureHTTPOptIn(for: nil)
            if let previousServer { SharedAuthStore.saveServerURL(previousServer) } else { SharedAuthStore.clearServerURL() }
        }

        SharedAuthStore.saveInsecureHTTPOptIn(for: "http://192.168.1.20:8080/")
        #expect(SharedAuthStore.hasInsecureHTTPOptIn(for: "http://192.168.1.20:8080"))
        #expect(SharedAuthStore.hasInsecureHTTPOptIn(for: "HTTP://192.168.1.20:8080/"))
        #expect(!SharedAuthStore.hasInsecureHTTPOptIn(for: "http://192.168.1.99:8080"))
        #expect(SharedAuthStore.isSameServerAddress(" http://192.168.1.20:8080/ ", "HTTP://192.168.1.20:8080"))
        #expect(!SharedAuthStore.isSameServerAddress("http://192.168.1.20:8080", "http://192.168.1.20:9090"))

        // Saving the same server keeps it; saving a different one drops it.
        SharedAuthStore.saveServerURL("http://192.168.1.20:8080")
        #expect(SharedAuthStore.hasInsecureHTTPOptIn(for: "http://192.168.1.20:8080"))
        SharedAuthStore.saveServerURL("http://192.168.1.99:8080")
        #expect(!SharedAuthStore.hasInsecureHTTPOptIn(for: "http://192.168.1.20:8080"))
        #expect(!SharedAuthStore.hasInsecureHTTPOptIn(for: "http://192.168.1.99:8080"))

        SharedAuthStore.saveInsecureHTTPOptIn(for: "http://192.168.1.99:8080")
        SharedAuthStore.clearServerURL()
        #expect(!SharedAuthStore.hasInsecureHTTPOptIn(for: "http://192.168.1.99:8080"))
    }

    @Test
    func sessionTokenRoundTripsPerHostAndFeedsTheBearerHeader() throws {
        guard SharedAuthStore.isAppGroupAvailable else {
            return
        }
        let serverURL = "https://session-token-test.longhouse.ai"
        SharedAuthStore.clearSessionToken(for: serverURL)
        #expect(SharedAuthStore.sessionToken(for: serverURL) == nil)
        #expect(SharedAuthStore.authorizationHeader(for: serverURL) == nil)

        #expect(SharedAuthStore.saveSessionToken(" lhs_abc ", for: serverURL))
        #expect(SharedAuthStore.sessionToken(for: serverURL) == "lhs_abc")
        #expect(SharedAuthStore.authorizationHeader(for: serverURL) == "Bearer lhs_abc")
        // The path and case of the URL do not matter: one entry per host.
        #expect(SharedAuthStore.sessionToken(for: "https://SESSION-token-test.longhouse.ai/x") == "lhs_abc")
        let state = SharedAuthStore.debugState(for: serverURL)
        #expect(state.hasSessionToken)
        #expect(state.hasCredentials)

        SharedAuthStore.clearSessionToken(for: serverURL)
        #expect(SharedAuthStore.sessionToken(for: serverURL) == nil)
        #expect(!SharedAuthStore.debugState(for: serverURL).hasCredentials)
    }

    @Test
    func blankTokenIsNotStored() throws {
        guard SharedAuthStore.isAppGroupAvailable else {
            return
        }
        let serverURL = "https://blank-token-test.longhouse.ai"
        SharedAuthStore.clearSessionToken(for: serverURL)
        #expect(!SharedAuthStore.saveSessionToken("  \n", for: serverURL))
        #expect(SharedAuthStore.sessionToken(for: serverURL) == nil)
    }

    @Test
    func staleGenerationCannotInstallAToken() throws {
        guard SharedAuthStore.isAppGroupAvailable else {
            return
        }
        let serverURL = "https://generation-test.longhouse.ai"
        SharedAuthStore.clearSessionToken(for: serverURL)
        let oldGeneration = SharedAuthStore.authGeneration(for: serverURL)
        let currentGeneration = SharedAuthStore.advanceAuthGeneration(for: serverURL)

        #expect(!SharedAuthStore.saveSessionToken("lhs_stale", for: serverURL, expectedGeneration: oldGeneration))
        #expect(SharedAuthStore.sessionToken(for: serverURL) == nil)

        #expect(SharedAuthStore.saveSessionToken("lhs_current", for: serverURL, expectedGeneration: currentGeneration))
        #expect(SharedAuthStore.sessionToken(for: serverURL) == "lhs_current")
        SharedAuthStore.clearSessionToken(for: serverURL)
    }
}
