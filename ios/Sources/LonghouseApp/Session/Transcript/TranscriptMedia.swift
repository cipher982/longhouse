import CryptoKit
import Foundation
import WebKit

/// The pooled document can have an opaque origin. Resolve only the two
/// transcript image routes against the app's server, independent of cookies.
@MainActor
final class TranscriptMedia: NSObject, WKURLSchemeHandler {
    static let scheme = "lh-media"
    private static let cache: NSCache<NSString, NSData> = {
        let cache = NSCache<NSString, NSData>()
        cache.totalCostLimit = 32 * 1024 * 1024
        return cache
    }()
    private static let session: URLSession = {
        let configuration = URLSessionConfiguration.ephemeral
        configuration.httpShouldSetCookies = false
        configuration.urlCache = nil
        return URLSession(configuration: configuration)
    }()
    private var loads: [ObjectIdentifier: Task<Void, Never>] = [:]
    var serverURL = ""

    static func validPath(_ path: String) -> Bool {
        path.wholeMatch(of: #/\/api\/(?:media\/[a-f0-9]{64}\/blob|sessions\/[a-zA-Z0-9_-]+\/input-attachments\/[a-zA-Z0-9_-]+\/[0-9]+)/#) != nil
    }

    private static func key(_ server: String, _ generation: String, _ path: String) -> NSString {
        "\(TranscriptSnapshot.normalizedServerURL(server))|\(generation)|\(path)" as NSString
    }

    /// Keep the original upload under both its receipt and content address.
    /// No image decoding or base64 encoding on the send/render path.
    static func summaries(_ intent: PendingInputIntent) -> [SubmittedInputAttachmentSummary] {
        intent.displayAttachmentSummaries.enumerated().map { index, summary in
            let path = "/api/sessions/\(intent.sessionId)/input-attachments/\(intent.clientRequestId)/\(index)"
            var url: String?
            if validPath(path), intent.attachments.indices.contains(index) {
                let bytes = intent.attachments[index].data
                if bytes.starts(with: [0xff, 0xd8, 0xff]) {
                    let hash = SHA256.hash(data: bytes).map { String(format: "%02x", $0) }.joined()
                    let data = bytes as NSData
                    for route in [path, "/api/media/\(hash)/blob"] {
                        cache.setObject(data, forKey: key(intent.serverURL, intent.authGeneration, route), cost: bytes.count)
                    }
                    url = "\(scheme)://server\(path)"
                }
            }
            if intent.isDeliveryConfirmed, UUID(uuidString: intent.sessionId) != nil, validPath(path) {
                url = "\(scheme)://server\(path)"
            }
            return SubmittedInputAttachmentSummary(filename: summary.filename, mimeType: summary.mimeType,
                                                   byteSize: summary.byteSize, thumbDataUrl: url)
        }
    }

    func webView(_ webView: WKWebView, start task: any WKURLSchemeTask) {
        let id = ObjectIdentifier(task as AnyObject)
        guard let url = task.request.url, url.host == "server", Self.validPath(url.path),
              let base = URL(string: serverURL), let host = base.host,
              let remote = URL(string: url.path, relativeTo: base)?.absoluteURL,
              remote.host == host, ["https", "http"].contains(remote.scheme ?? "") else {
            task.didFailWithError(URLError(.badURL))
            return
        }
        let server = serverURL
        let generation = SharedAuthStore.authGeneration(for: server)
        let key = Self.key(server, generation, url.path)
        loads[id] = Task {
            defer { loads[id] = nil }
            do {
                let data: Data
                let mime: String
                if let cached = Self.cache.object(forKey: key) {
                    data = cached as Data
                    mime = "image/jpeg"
                } else {
                    var request = URLRequest(url: remote)
                    let auth = await Task.detached(priority: .userInitiated) {
                        SharedAuthStore.authorizationHeader(for: server)
                    }.value
                    try Task.checkCancellation()
                    request.setValue(auth, forHTTPHeaderField: "Authorization")
                    let (bytes, response) = try await Self.session.data(for: request)
                    guard (response as? HTTPURLResponse)?.statusCode == 200,
                          let type = response.mimeType, type.hasPrefix("image/") else {
                        throw URLError(.badServerResponse)
                    }
                    data = bytes
                    mime = type
                }
                guard !Task.isCancelled else { return }
                guard server == serverURL, SharedAuthStore.isAuthGenerationCurrent(generation, for: server) else {
                    throw URLError(.userAuthenticationRequired)
                }
                task.didReceive(URLResponse(url: url, mimeType: mime, expectedContentLength: data.count, textEncodingName: nil))
                task.didReceive(data)
                task.didFinish()
            } catch {
                if !Task.isCancelled { task.didFailWithError(error) }
            }
        }
    }

    func webView(_ webView: WKWebView, stop task: any WKURLSchemeTask) {
        loads.removeValue(forKey: ObjectIdentifier(task as AnyObject))?.cancel()
    }
}
