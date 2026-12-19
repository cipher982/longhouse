import Dispatch
import Foundation

/// Where the control center reads this Mac's health from.
public protocol HealthSource: Sendable {
    /// One reading: the decoded snapshot and the exact bytes, which Copy
    /// diagnostics hands over unchanged.
    func load() throws -> (snapshot: HealthSnapshot, raw: Data)
    /// A fixture is read once; a live source is polled.
    var isLive: Bool { get }
    /// The command a failing reading ran, shown to the user.
    var describedCommand: String? { get }
}

public enum HealthSourceError: Error, LocalizedError, Equatable {
    case invalidArguments(String)
    case commandFailed(String)
    case timedOut(seconds: TimeInterval)

    public var errorDescription: String? {
        switch self {
        case let .invalidArguments(message), let .commandFailed(message):
            return message
        case let .timedOut(seconds):
            return "The status check did not finish within \(Int(seconds)) seconds."
        }
    }
}

public struct FixtureHealthSource: HealthSource {
    public let fileURL: URL

    public init(fileURL: URL) {
        self.fileURL = fileURL
    }

    public var isLive: Bool { false }
    public var describedCommand: String? { nil }

    public func load() throws -> (snapshot: HealthSnapshot, raw: Data) {
        let data = try Data(contentsOf: fileURL)
        return (try HealthSnapshot.decode(data), data)
    }
}

/// Runs `longhouse local-health --json`, or an explicit command for tests and
/// the perf soak (`--health-exec /bin/cat --health-arg <file>`).
public struct CommandHealthSource: HealthSource {
    /// `local-health` reads the engine's status file and costs ~30 ms; ten
    /// seconds covers a cold start under launchd without hanging the panel.
    public static let timeoutSeconds: TimeInterval = 10

    /// nil means "find the installed `longhouse` on every reading": a Mac that
    /// installed the app from the DMG gets the CLI from the first-run setup
    /// script while the app is already running.
    let explicitInvocation: (launchPath: String, arguments: [String])?
    let bundlePath: String?

    public init() {
        explicitInvocation = nil
        bundlePath = nil
    }

    public init(launchPath: String, arguments: [String], bundlePath: String? = nil) {
        explicitInvocation = (launchPath, arguments)
        self.bundlePath = bundlePath
    }

    public var isLive: Bool { true }

    public var describedCommand: String? {
        guard let invocation = currentInvocation else { return "longhouse local-health --json" }
        let path = (invocation.launchPath as NSString).abbreviatingWithTildeInPath
        return ([path] + invocation.arguments).joined(separator: " ")
    }

    var currentInvocation: (launchPath: String, arguments: [String])? {
        if let explicitInvocation { return explicitInvocation }
        return LonghouseCLI.resolveExecutable().map { ($0.path, ["local-health", "--json"]) }
    }

    public func load() throws -> (snapshot: HealthSnapshot, raw: Data) {
        let currentBundle = bundlePath ?? Bundle.main.bundleURL.path
        if let blocked = AppBundleLocation.unsupportedBundlePath(currentBundlePath: currentBundle) {
            let snapshot = HealthSnapshot.installLocationBlocked(path: blocked)
            return (snapshot, Self.encode(snapshot))
        }
        guard let invocation = currentInvocation else {
            return (HealthSnapshot.notInstalled, Self.encode(HealthSnapshot.notInstalled))
        }
        let result = try runNativeCommand(
            launchPath: invocation.launchPath,
            arguments: invocation.arguments,
            timeoutSeconds: Self.timeoutSeconds
        )
        guard result.status == 0 else {
            let stderr = String(decoding: result.errorOutput, as: UTF8.self)
                .trimmingCharacters(in: .whitespacesAndNewlines)
            throw HealthSourceError.commandFailed(
                stderr.isEmpty ? "The status check exited with status \(result.status)." : stderr
            )
        }
        return (try HealthSnapshot.decode(result.output), result.output)
    }

    private static func encode(_ snapshot: HealthSnapshot) -> Data {
        let encoder = JSONEncoder()
        encoder.keyEncodingStrategy = .convertToSnakeCase
        encoder.outputFormatting = [.prettyPrinted, .sortedKeys]
        return (try? encoder.encode(snapshot)) ?? Data()
    }
}

/// Run a command with both output streams drained concurrently and a hard
/// deadline.
func runNativeCommand(
    launchPath: String,
    arguments: [String],
    timeoutSeconds: TimeInterval,
    currentDirectory: URL? = nil
) throws -> (status: Int32, output: Data, errorOutput: Data) {
    let stdoutPipe = Pipe()
    let stderrPipe = Pipe()
    let stdout = CommandOutputCapture(handle: stdoutPipe.fileHandleForReading)
    let stderr = CommandOutputCapture(handle: stderrPipe.fileHandleForReading)

    let process = Process()
    process.executableURL = URL(fileURLWithPath: launchPath)
    process.arguments = arguments
    process.currentDirectoryURL = currentDirectory
    process.environment = LonghouseCLI.environment(prependingExecutablePath: launchPath)
    process.standardOutput = stdoutPipe
    process.standardError = stderrPipe
    let didExit = DispatchSemaphore(value: 0)
    process.terminationHandler = { _ in didExit.signal() }
    defer { process.terminationHandler = nil }
    try process.run()
    stdoutPipe.fileHandleForWriting.closeFile()
    stderrPipe.fileHandleForWriting.closeFile()

    let readers = DispatchGroup()
    stdout.startReading(in: readers)
    stderr.startReading(in: readers)
    if didExit.wait(timeout: .now() + timeoutSeconds) == .timedOut {
        process.terminate()
        if didExit.wait(timeout: .now() + 2) == .timedOut, process.isRunning {
            kill(process.processIdentifier, SIGKILL)
            _ = didExit.wait(timeout: .now() + 2)
        }
        throw HealthSourceError.timedOut(seconds: timeoutSeconds)
    }

    readers.wait()
    return (process.terminationStatus, stdout.data, stderr.data)
}

private final class CommandOutputCapture: @unchecked Sendable {
    private let handle: FileHandle
    private let lock = NSLock()
    private var capturedData = Data()

    init(handle: FileHandle) {
        self.handle = handle
    }

    /// A dedicated thread, not a GCD queue: the caller blocks waiting for the
    /// child, and on a small runner every pool thread can be blocked the same
    /// way, so a queued drain never runs and the child stalls on a full pipe.
    func startReading(in group: DispatchGroup) {
        group.enter()
        let thread = Thread { [self] in
            let data = handle.readDataToEndOfFile()
            lock.withLock { capturedData = data }
            group.leave()
        }
        thread.name = "longhouse-command-output"
        thread.start()
    }

    var data: Data {
        lock.withLock { capturedData }
    }
}
