import Foundation

/// Splits a byte stream into SSE lines the way the spec reads them: a line
/// ends at LF, CRLF or CR, and an empty line is an event boundary that must
/// be delivered as an empty string.
///
/// `URLSession.AsyncBytes.lines` cannot be used for this: it collapses
/// consecutive terminators, so the blank line between two CRLF-delimited
/// events never surfaces and a parser waiting on it never dispatches.
/// The server frames every event with CRLF.
enum SSELineReader {
    struct Buffer {
        private var pending: [UInt8] = []
        private var sawCR = false

        mutating func consume(_ byte: UInt8) -> String? {
            let afterCR = sawCR
            sawCR = byte == 13
            if afterCR && byte == 10 { return nil }
            if sawCR || byte == 10 { return takeLine() }
            pending.append(byte)
            return nil
        }

        mutating func finish() -> String? {
            pending.isEmpty ? nil : takeLine()
        }

        private mutating func takeLine() -> String {
            defer { pending.removeAll(keepingCapacity: true) }
            return String(decoding: pending, as: UTF8.self)
        }
    }

    static func lines<Bytes: AsyncSequence & Sendable>(
        from bytes: Bytes
    ) -> AsyncThrowingStream<String, Error> where Bytes.Element == UInt8 {
        AsyncThrowingStream { continuation in
            let task = Task {
                var buffer = Buffer()
                do {
                    for try await byte in bytes {
                        if Task.isCancelled { break }
                        if let line = buffer.consume(byte) { continuation.yield(line) }
                    }
                    if let line = buffer.finish() { continuation.yield(line) }
                    continuation.finish()
                } catch {
                    continuation.finish(throwing: error)
                }
            }
            continuation.onTermination = { _ in task.cancel() }
        }
    }
}
