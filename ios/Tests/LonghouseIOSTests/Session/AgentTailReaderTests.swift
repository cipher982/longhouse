import Foundation
import Testing

@testable import Longhouse

@MainActor
struct AgentTailReaderTests {
    /// Answers each ask with one more row, and records what was asked.
    private actor Host {
        private(set) var asks: [(id: String, ask: TranscriptAsk)] = []
        var fails = false

        func answer(_ id: String, _ ask: TranscriptAsk) throws -> TranscriptAnswer {
            asks.append((id, ask))
            if fails { throw URLError(.timedOut) }
            let count = asks.filter { $0.id == id }.count
            let item = try TestWorkspaceFactory.make(eventId: count, content: "Row \(count)").projection.items[0]
            let row = TranscriptRow(hash: String(format: "%08d", count), item: item)
            return TranscriptAnswer(
                sessionId: id, rows: [.row(row)], start: "c\(count)", hasOlder: true, total: count,
                transcriptRevision: count, branchMode: "head", session: nil
            )
        }

        func setFails(_ value: Bool) { fails = value }
        func count(_ id: String) -> Int { asks.filter { $0.id == id }.count }
    }

    private func reader(_ host: Host) -> AgentTailReader {
        let reader = AgentTailReader(gap: .milliseconds(20))
        reader.ask = { try await host.answer($0, $1) }
        return reader
    }

    private func eventually(_ condition: () async -> Bool) async -> Bool {
        for _ in 0..<200 {
            if await condition() { return true }
            try? await Task.sleep(for: .milliseconds(10))
        }
        return false
    }

    @Test
    func readsTheNewestRowsOfEachFollowedAgentAndNamesWhatItHolds() async {
        let host = Host()
        let reader = reader(host)
        var changes = 0
        reader.onChange = { changes += 1 }
        reader.follow([("a", "1"), ("b", nil)])
        #expect(await eventually { reader.tails.count == 2 })
        #expect(changes == 2)
        // The same list again asks for nothing.
        reader.follow([("a", "1"), ("b", nil)])
        reader.wrote(["a", "nobody"])
        #expect(await eventually { await host.count("a") == 2 })
        let asks = await host.asks
        #expect(asks.allSatisfy { $0.ask.limit == AgentTailReader.rows && !$0.ask.session })
        #expect(asks.last?.ask.have == "00000001")
        #expect(await host.count("b") == 1)
        #expect(await host.count("nobody") == 0)
    }

    @Test
    func aBurstOfWritesSharesOneRead() async {
        let host = Host()
        let reader = reader(host)
        reader.follow([("a", "1")])
        // Before the first read has begun, it covers them all.
        for _ in 0..<50 { reader.wrote(["a"]) }
        #expect(await eventually { reader.holds("a") })
        #expect(await host.count("a") == 1)
        for _ in 0..<50 { reader.wrote(["a"]) }
        #expect(await eventually { await host.count("a") == 2 })
        try? await Task.sleep(for: .milliseconds(100))
        #expect(await host.count("a") == 2)
    }

    @Test
    func dropsAnAgentThatLeftTheListAndAsksAgainAfterAPause() async {
        let host = Host()
        let reader = reader(host)
        reader.follow([("a", "1"), ("b", "1")])
        #expect(await eventually { reader.tails.count == 2 })
        reader.follow([("a", "1")])
        #expect(reader.tails.keys.sorted() == ["a"])
        reader.pause()
        #expect(reader.holds("a"))
        reader.follow([("a", "1")])
        #expect(await eventually { await host.count("a") == 2 })
    }

    /// With or without a time it last wrote.
    @Test(arguments: ["1", nil])
    func aFailedReadIsAskedAgainByTheNextList(lastActivityAt: String?) async {
        let host = Host()
        await host.setFails(true)
        let reader = reader(host)
        reader.follow([("a", lastActivityAt)])
        #expect(await eventually { await host.count("a") == 1 })
        await host.setFails(false)
        #expect(await eventually {
            reader.follow([("a", lastActivityAt)])
            return reader.holds("a")
        })
    }

    @Test
    func aListThatCameBeforeThereWasAnyoneToAskIsReadByTheNext() async {
        let host = Host()
        let reader = AgentTailReader(gap: .milliseconds(20))
        reader.follow([("a", "1")])
        #expect(reader.follows("a"))
        reader.ask = { try await host.answer($0, $1) }
        reader.follow([("a", "1")])
        #expect(await eventually { reader.holds("a") })
    }
}
