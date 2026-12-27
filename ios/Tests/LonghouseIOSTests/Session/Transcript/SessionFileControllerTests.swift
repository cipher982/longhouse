import Foundation
import Network
import Testing
import UIKit

@testable import Longhouse

@MainActor
@Suite(.serialized)
struct SessionFileControllerTests {
    /// A server that sends the headers and a quarter of a 4 MiB file, then
    /// stalls: the label has to say how much of the file is here.
    @Test
    func loadingCountsTheBytesOfTheFile() async throws {
        let total = 4 * 1_048_576
        let listener = try NWListener(using: .tcp, on: .any)
        listener.newConnectionHandler = { connection in
            connection.start(queue: .global())
            connection.receive(minimumIncompleteLength: 1, maximumLength: 65_536) { _, _, _, _ in
                let head = "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: \(total)\r\n\r\n"
                connection.send(content: Data(head.utf8) + Data(count: total / 4), completion: .contentProcessed { _ in })
            }
        }
        listener.start(queue: .global())
        defer { listener.cancel() }
        for _ in 0..<250 where (listener.port?.rawValue ?? 0) == 0 {
            try await Task.sleep(for: .milliseconds(20))
        }
        let port = try #require(listener.port?.rawValue)

        let controller = SessionFileController()
        controller.loadViewIfNeeded()
        controller.load(
            base: try #require(URL(string: "http://127.0.0.1:\(port)")),
            session: UUID().uuidString,
            path: "/tmp/clip.mp4",
            lines: nil
        )
        defer { controller.viewDidDisappear(false) }

        let expected = "Loading 1.0 MiB of 4.0 MiB…"
        for _ in 0..<250 where Self.label(in: controller.view)?.text != expected {
            try await Task.sleep(for: .milliseconds(20))
        }
        #expect(Self.label(in: controller.view)?.text == expected)
        let bar = try #require(Self.first(UIProgressView.self, in: controller.view))
        #expect(abs(bar.progress - 0.25) < 0.01)
    }

    private static func label(in view: UIView) -> UILabel? {
        first(UILabel.self, in: view)
    }

    private static func first<V: UIView>(_: V.Type, in view: UIView) -> V? {
        if let found = view as? V { return found }
        return view.subviews.lazy.compactMap { first(V.self, in: $0) }.first
    }
}
