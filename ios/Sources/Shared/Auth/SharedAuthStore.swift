import Foundation
import Security

struct SharedAuthDebugState: Sendable {
    let appGroupAvailable: Bool
    let containerPath: String?
    let serverURL: String?
    let host: String?
    let hasSessionToken: Bool

    var hasCredentials: Bool {
        hasSessionToken
    }
}

/// One opaque bearer token per server host, in the shared Keychain so the
/// widget can read it. There is no refresh token and no expiry: the server
/// decides when a token stops working, and a 401 means signed out.
enum SharedAuthStore {
    static let appGroupIdentifier = "group.ai.longhouse.shared"

    private static let serverURLKey = "longhouse_server_url"
    private static let insecureHTTPOptInKey = "longhouse_insecure_http_opt_in_url"
    private static let sessionTokenStoragePrefix = "session_tokens."
    private static let authGenerationPrefix = "auth_generations."
    private static let keychainService = "ai.longhouse.shared-cookies"

    private static var defaults: UserDefaults? {
        UserDefaults(suiteName: appGroupIdentifier)
    }

    private static var containerURL: URL? {
        FileManager.default.containerURL(forSecurityApplicationGroupIdentifier: appGroupIdentifier)
    }

    static var isAppGroupAvailable: Bool {
        defaults != nil && containerURL != nil
    }

    static func saveServerURL(_ url: String) {
        let value = url.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !value.isEmpty else {
            clearServerURL()
            return
        }
        defaults?.set(value, forKey: serverURLKey)
        if let optedIn = defaults?.string(forKey: insecureHTTPOptInKey), optedIn != normalizedOptInURL(value) {
            defaults?.removeObject(forKey: insecureHTTPOptInKey)
        }
    }

    /// Records that the user opted into plain http to this LAN address (the
    /// iOS form of `longhouse auth --allow-insecure-http`; see `PlaintextHTTP`).
    /// It is tied to the exact address, so it never applies to another server,
    /// and saving a different server URL drops it. Pass nil to clear.
    static func saveInsecureHTTPOptIn(for serverURL: String?) {
        guard let serverURL else {
            defaults?.removeObject(forKey: insecureHTTPOptInKey)
            return
        }
        defaults?.set(normalizedOptInURL(serverURL), forKey: insecureHTTPOptInKey)
    }

    static func hasInsecureHTTPOptIn(for serverURL: String) -> Bool {
        guard let stored = defaults?.string(forKey: insecureHTTPOptInKey) else {
            return false
        }
        return stored == normalizedOptInURL(serverURL)
    }

    /// Whether two server addresses are the same one, as the opt-in compares them.
    static func isSameServerAddress(_ lhs: String, _ rhs: String) -> Bool {
        normalizedOptInURL(lhs) == normalizedOptInURL(rhs)
    }

    private static func normalizedOptInURL(_ url: String) -> String {
        var value = url.trimmingCharacters(in: .whitespacesAndNewlines)
        while value.hasSuffix("/") { value.removeLast() }
        return value.lowercased()
    }

    static func loadServerURL() -> String? {
        let value = defaults?.string(forKey: serverURLKey)?.trimmingCharacters(in: .whitespacesAndNewlines)
        guard let value, !value.isEmpty else {
            return nil
        }
        return value
    }

    /// Generation-fences asynchronous auth work. A response captured before
    /// logout or server switching may finish later, but it cannot become the
    /// active credential after the generation changes.
    static func authGeneration(for serverURL: String) -> String {
        defaults?.string(forKey: authGenerationKey(for: serverURL)) ?? "initial"
    }

    @discardableResult
    static func advanceAuthGeneration(for serverURL: String) -> String {
        let generation = UUID().uuidString
        defaults?.set(generation, forKey: authGenerationKey(for: serverURL))
        return generation
    }

    static func isAuthGenerationCurrent(_ generation: String, for serverURL: String) -> Bool {
        authGeneration(for: serverURL) == generation
    }

    static func clearServerURL() {
        defaults?.removeObject(forKey: serverURLKey)
        defaults?.removeObject(forKey: insecureHTTPOptInKey)
    }

    /// Stores the token unless the auth generation moved since the caller
    /// captured it (logout or account switch while the request was in flight).
    @discardableResult
    static func saveSessionToken(
        _ token: String,
        for serverURL: String,
        expectedGeneration: String? = nil
    ) -> Bool {
        let value = token.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !value.isEmpty, let data = value.data(using: .utf8) else {
            return false
        }
        let generation = expectedGeneration ?? authGeneration(for: serverURL)
        guard isAuthGenerationCurrent(generation, for: serverURL) else {
            return false
        }
        return saveKeychainData(data, account: sessionTokenStorageKey(for: serverURL))
    }

    static func sessionToken(for serverURL: String) -> String? {
        guard let data = loadKeychainData(account: sessionTokenStorageKey(for: serverURL)),
              let token = String(data: data, encoding: .utf8)?
                  .trimmingCharacters(in: .whitespacesAndNewlines),
              !token.isEmpty else {
            return nil
        }
        return token
    }

    static func hasSessionToken(for serverURL: String) -> Bool {
        sessionToken(for: serverURL) != nil
    }

    static func authorizationHeader(for serverURL: String) -> String? {
        sessionToken(for: serverURL).map { "Bearer \($0)" }
    }

    static func clearSessionToken(for serverURL: String) {
        deleteKeychainData(account: sessionTokenStorageKey(for: serverURL))
    }

    private static func normalizedHost(for serverURL: String) -> String? {
        URL(string: serverURL)?.host?.trimmingCharacters(in: CharacterSet(charactersIn: ".")).lowercased()
    }

    static func debugState(for serverURL: String?) -> SharedAuthDebugState {
        let resolvedServerURL = serverURL ?? loadServerURL()
        return SharedAuthDebugState(
            appGroupAvailable: isAppGroupAvailable,
            containerPath: containerURL?.path,
            serverURL: resolvedServerURL,
            host: resolvedServerURL.flatMap(normalizedHost(for:)),
            hasSessionToken: resolvedServerURL.map(hasSessionToken(for:)) ?? false
        )
    }

    private static func sessionTokenStorageKey(for serverURL: String) -> String {
        sessionTokenStoragePrefix + (normalizedHost(for: serverURL) ?? serverURL)
    }

    private static func authGenerationKey(for serverURL: String) -> String {
        authGenerationPrefix + (normalizedHost(for: serverURL) ?? serverURL)
    }


    // MARK: - Keychain storage (shared via app group entitlement)

    private static func keychainQuery(account: String) -> [String: Any] {
        [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrService as String: keychainService,
            kSecAttrAccount as String: account,
            kSecAttrAccessGroup as String: appGroupIdentifier,
        ]
    }

    /// Always `ThisDeviceOnly`: everything stored here is a credential, and a
    /// non-`ThisDeviceOnly` item rides an encrypted backup and restores onto a
    /// different device.
    @discardableResult
    private static func saveKeychainData(_ data: Data, account: String) -> Bool {
        let query = keychainQuery(account: account)
        var attributes: [String: Any] = [kSecValueData as String: data]
        let updateStatus = SecItemUpdate(query as CFDictionary, attributes as CFDictionary)
        if updateStatus == errSecSuccess {
            return true
        }
        guard updateStatus == errSecItemNotFound else {
            return false
        }
        attributes[kSecAttrAccessible as String] = kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly
        var addQuery = query
        addQuery[kSecValueData as String] = data
        addQuery[kSecAttrAccessible as String] = kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly
        return SecItemAdd(addQuery as CFDictionary, nil) == errSecSuccess
    }

    private static func loadKeychainData(account: String) -> Data? {
        var query = keychainQuery(account: account)
        query[kSecReturnData as String] = true
        query[kSecMatchLimit as String] = kSecMatchLimitOne
        var result: AnyObject?
        let status = SecItemCopyMatching(query as CFDictionary, &result)
        guard status == errSecSuccess else { return nil }
        return result as? Data
    }

    private static func deleteKeychainData(account: String) {
        SecItemDelete(keychainQuery(account: account) as CFDictionary)
    }
}
