import Foundation
import XCTest
@testable import Longhouse

@MainActor
final class ReadingMemoryStoreTests: XCTestCase {
    private var suiteName: String!
    private var defaults: UserDefaults!

    override func setUp() {
        super.setUp()
        suiteName = "ReadingMemoryStoreTests.\(UUID().uuidString)"
        defaults = UserDefaults(suiteName: suiteName)!
    }

    override func tearDown() {
        defaults.removePersistentDomain(forName: suiteName)
        super.tearDown()
    }

    func testPersistsOpaqueJSONAcrossInstances() {
        let store = ReadingMemoryStore(defaults: defaults)
        let payload = #"{"atBottom":true,"seenThrough":1700000000000,"rowId":null,"rowOffset":0}"#
        store.remember(sessionId: "s1", json: payload)

        let reloaded = ReadingMemoryStore(defaults: defaults)
        XCTAssertEqual(reloaded.recall(sessionId: "s1"), payload)
    }

    func testRejectsMalformedJSONAndEvictsOldestBeyondCap() {
        let store = ReadingMemoryStore(defaults: defaults)
        store.remember(sessionId: "bad", json: "{not-json")
        XCTAssertNil(store.recall(sessionId: "bad"))

        for index in 0..<55 {
            store.remember(
                sessionId: "s\(index)",
                json: #"{"atBottom":true,"seenThrough":\#(index),"rowId":null,"rowOffset":0}"#
            )
        }
        XCTAssertNil(store.recall(sessionId: "s0"))
        XCTAssertNotNil(store.recall(sessionId: "s54"))
    }
}
