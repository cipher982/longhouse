import Foundation

/// Setup against this Mac's own `longhouse` commands. Each step is a child
/// process the window can cancel; none of it needs Terminal.
struct LiveSetup: SetupBackend {
    private static let homeDirectory = FileManager.default.homeDirectoryForCurrentUser

    static var stateRoot: URL {
        if let root = ProcessInfo.processInfo.environment["LONGHOUSE_HOME"], !root.isEmpty {
            return URL(fileURLWithPath: root)
        }
        return homeDirectory.appendingPathComponent(".longhouse")
    }

    /// The address the installer or an earlier sign-in stored.
    static var storedAddress: ServerAddress? {
        guard let data = try? Data(contentsOf: stateRoot.appendingPathComponent("machine/state.json")),
              let state = try? JSONSerialization.jsonObject(with: data) as? [String: Any],
              let url = state["runtime_url"] as? String
        else { return nil }
        return ServerAddress(url)
    }

    static var isConnected: Bool {
        FileManager.default.fileExists(atPath: stateRoot.appendingPathComponent("machine/device-token").path)
    }

    /// The short host name, which is also what this Mac's sessions show.
    static func machineName() -> String {
        var buffer = [CChar](repeating: 0, count: 256)
        guard gethostname(&buffer, buffer.count - 1) == 0 else { return "This Mac" }
        let name = String(decoding: buffer.prefix { $0 != 0 }.map(UInt8.init(bitPattern:)), as: UTF8.self)
        return name.split(separator: ".").first.map(String.init) ?? "This Mac"
    }

    var hasSyncedBefore: Bool {
        FileManager.default.fileExists(atPath: Self.stateRoot.appendingPathComponent("agent/longhouse-shipper.db").path)
    }

    func install() async throws {
        if let executable = LonghouseCLI.resolveExecutable(),
           try await Command(executable.path, ["verify-pair"]).run().status == 0 {
            return
        }
        guard let script = Bundle.main.url(forResource: "install", withExtension: "sh") else {
            throw SetupFailure(
                title: "Longhouse couldn’t be installed", message: "This copy of the app is incomplete. Download it again.",
                details: "install.sh is missing from \(Bundle.main.bundlePath)", retry: .connect
            )
        }
        var environment = ["LONGHOUSE_COMPONENTS": "device", "LONGHOUSE_URL": "", "LONGHOUSE_DEVICE_TOKEN": ""]
        // The background service must understand the choices this app writes.
        if let version = Bundle.main.infoDictionary?["CFBundleShortVersionString"] as? String,
           version.wholeMatch(of: /\d+\.\d+\.\d+/) != nil, version != "0.0.0" {
            environment["LONGHOUSE_INSTALL_VERSION"] = version
        }
        let result = try await Command("/bin/bash", [script.path], environment: environment).run()
        guard result.status == 0, LonghouseCLI.resolveExecutable() != nil else {
            throw SetupFailure(
                title: "Longhouse couldn’t be installed",
                message: "Check your internet connection and free disk space. Nothing was uploaded.",
                details: result.text, retry: .connect
            )
        }
    }

    func connect(to address: ServerAddress, allowUnencrypted: Bool, approving: @escaping @Sendable () async -> Void) async throws {
        // A typo would otherwise open a dead page and leave this window waiting.
        let probe = try await Command("/usr/bin/curl", ["-fsS", "--max-time", "15", address.url + "/api/health"]).run()
        let health = (try? JSONSerialization.jsonObject(with: probe.output)) as? [String: Any]
        guard probe.status == 0, health?["status"] is String else {
            throw SetupFailure(
                title: probe.status == 0 ? "\(address.host) isn’t a Longhouse server" : "\(address.host) didn’t answer",
                message: "Check the address and your internet connection. Nothing was uploaded.",
                details: probe.text, retry: .connect
            )
        }
        await approving()
        var arguments = ["auth", "--url", address.url, "--device", Self.machineName()]
        if allowUnencrypted { arguments.append("--allow-insecure-http") }
        let result = try await longhouse(arguments, retry: .connect)
        guard result.status == 0 else {
            if !allowUnencrypted, !address.isEncrypted, result.text.contains("--allow-insecure-http") {
                throw SetupFailure(
                    title: "\(address.host) isn’t encrypted",
                    message: "Anyone on this network could read your sessions as they upload. Continue only on a network you trust.",
                    details: result.text, retry: .connectUnencrypted
                )
            }
            throw SetupFailure(
                title: "This Mac wasn’t approved",
                message: "Approve it in the browser page that opens. Nothing was uploaded.",
                details: result.text, retry: .connect
            )
        }
    }

    func projects() async throws -> LocalProjects {
        guard let engine = Bundle.main.url(forAuxiliaryExecutable: "longhouse-engine") ?? LonghouseCLI.resolveEngineExecutable() else {
            throw SetupFailure(
                title: "Your projects couldn’t be listed", message: "This copy of the app is incomplete. Download it again.",
                details: "longhouse-engine is missing", retry: .loadProjects
            )
        }
        let result = try await Command(engine.path, ["device", "projects"]).run()
        guard result.status == 0, let list = try? LocalProjects.decode(result.output) else {
            throw SetupFailure(
                title: "Your projects couldn’t be listed", message: "Nothing was uploaded. Try again.",
                details: result.text, retry: .loadProjects
            )
        }
        return list
    }

    func save(_ projects: [(path: String, past: Bool)]) async throws {
        let choice = ["projects": projects.map { ["path": $0.path, "past": $0.past] as [String: Any] }]
        let result = try await longhouse(
            ["machine", "scope", "--select"], input: JSONSerialization.data(withJSONObject: choice), retry: .save
        )
        guard result.status == 0 else {
            throw SetupFailure(
                title: "Your choice couldn’t be saved", message: "Nothing was uploaded. Update Longhouse and try again.",
                details: result.text, retry: projects.isEmpty ? .connect : .save
            )
        }
    }

    func startSyncing() async throws {
        let result = try await longhouse(["machine", "repair", "--repair-service", "--json"], retry: .save)
        let verdict = RepairResult.feedback(for: result.output)
        guard result.status == 0, verdict.style != .failure else {
            throw SetupFailure(
                title: "Syncing couldn’t start", message: "Your choice is saved. Try again to start the background service.",
                details: [verdict.title, verdict.detail, result.text].compactMap { $0 }.joined(separator: "\n"), retry: .save
            )
        }
        // Lets the web and phone start Claude Code here. Search and sync work without it.
        if FileManager.default.fileExists(atPath: Self.homeDirectory.appendingPathComponent(".claude").path) {
            _ = try? await longhouse(["claude", "configure"], retry: .save)
        }
    }

    private func longhouse(_ arguments: [String], input: Data? = nil, retry: SetupFailure.Retry) async throws -> Command.Result {
        guard let executable = LonghouseCLI.resolveExecutable() else {
            throw SetupFailure(
                title: "Longhouse isn’t installed", message: "Try again to install it. Nothing was uploaded.",
                details: "The longhouse command was not found.", retry: .connect
            )
        }
        return try await Command(executable.path, arguments, input: input).run()
    }
}

/// Waits for a child process from Swift concurrency. `waitUntilExit` waits on the
/// calling thread's run loop, and there it can miss the exit and never return.
struct ProcessExit: Sendable {
    private let process: Process
    private let exited: AsyncStream<Never>

    /// Create this before `process.run()`.
    init(of process: Process) {
        let (exited, exit) = AsyncStream.makeStream(of: Never.self)
        process.terminationHandler = { _ in exit.finish() }
        self.process = process
        self.exited = exited
    }

    func status() async throws -> Int32 {
        for await _ in exited {}
        // Cancelling also ends the wait, before there is a status to read.
        try Task.checkCancellation()
        return process.terminationStatus
    }
}

/// A child process that ends when its task is cancelled.
struct Command: Sendable {
    struct Result: Sendable {
        let status: Int32
        let output: Data
        let errorOutput: Data
        var text: String {
            [errorOutput, output].map { String(decoding: $0, as: UTF8.self) }.joined(separator: "\n")
                .replacing(/\u{1B}\[[0-9;]*m/, with: "")
                .trimmingCharacters(in: .whitespacesAndNewlines)
        }
    }

    let path: String
    let arguments: [String]
    let environment: [String: String]
    let input: Data?

    init(_ path: String, _ arguments: [String], environment: [String: String] = [:], input: Data? = nil) {
        self.path = path
        self.arguments = arguments
        self.environment = environment
        self.input = input
    }

    func run() async throws -> Result {
        let process = Process()
        process.executableURL = URL(fileURLWithPath: path)
        process.arguments = arguments
        process.environment = LonghouseCLI.environment(prependingExecutablePath: path).merging(environment) { $1 }
        process.currentDirectoryURL = FileManager.default.homeDirectoryForCurrentUser
        let output = Pipe(), errors = Pipe(), stdin = Pipe()
        process.standardOutput = output
        process.standardError = errors
        process.standardInput = input == nil ? FileHandle.nullDevice : stdin
        let exit = ProcessExit(of: process)
        try Task.checkCancellation()
        try process.run()
        if let input {
            try? stdin.fileHandleForWriting.write(contentsOf: input)
            try? stdin.fileHandleForWriting.close()
        }
        // Both pipes drain at once, so neither can fill and stall the child.
        let out = Task.detached { await Self.drain(output.fileHandleForReading) }
        let err = Task.detached { await Self.drain(errors.fileHandleForReading) }
        let (outData, errData) = await withTaskCancellationHandler {
            await (out.value, err.value)
        } onCancel: {
            process.terminate()
        }
        return Result(status: try await exit.status(), output: outData, errorOutput: errData)
    }

    private static func drain(_ handle: FileHandle) async -> Data {
        await withCheckedContinuation { done in
            DispatchQueue.global(qos: .userInitiated).async {
                done.resume(returning: (try? handle.readToEnd()) ?? Data())
            }
        }
    }
}
