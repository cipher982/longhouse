import AppKit
import CoreImage.CIFilterBuiltins
import SwiftUI

private enum Links {
    static let hosted = URL(string: "https://longhouse.ai/signup")!
    static let selfHost = URL(string: "https://longhouse.ai/docs/quickstart#self-host")!
    static let security = URL(string: "https://longhouse.ai/security")!
    /// Same public beta link as the website and the "ready" email.
    static let iPhone = URL(string: "https://testflight.apple.com/join/CmEd5kY7")!
}

/// Connect this Mac, choose projects, watch them sync.
struct SetupView: View {
    @ObservedObject var setup: SetupModel
    /// What the background service last reported, for progress.
    var health: HealthSnapshot?
    var back: (() -> Void)?
    var done: () -> Void = {}

    var body: some View {
        Group {
            switch setup.phase {
            case .address: AddressStep(setup: setup, back: back)
            case .installing: WaitingStep(title: "Getting this Mac ready…", detail: "Nothing uploads until you choose projects.", cancel: setup.cancel)
            case .checking: WaitingStep(title: "Finding \(setup.server?.host ?? "your Longhouse")…", detail: nil, cancel: setup.cancel)
            case .approving:
                WaitingStep(
                    title: "Approve this Mac in your browser",
                    detail: "Sign in to \(setup.server?.host ?? "your Longhouse") if asked, then select “Connect this device”. You choose what to sync next.",
                    cancel: setup.cancel, again: { setup.connect() }
                )
            case .loadingProjects: WaitingStep(title: "Listing your projects…", detail: "The list stays on this Mac.", cancel: nil)
            case .choosing: ProjectsStep(setup: setup)
            case .saving: WaitingStep(title: "Starting…", detail: nil, cancel: nil)
            case .syncing: SyncingStep(setup: setup, health: health, done: done)
            case let .failed(failure): FailedStep(setup: setup, failure: failure)
            }
        }
        .frame(minWidth: 620, maxWidth: .infinity, minHeight: 460, maxHeight: .infinity)
    }
}

private struct AddressStep: View {
    @ObservedObject var setup: SetupModel
    let back: (() -> Void)?
    @FocusState private var focused: Bool

    var body: some View {
        VStack(spacing: 0) {
            VStack(spacing: 14) {
                Text("Connect this Mac").font(.largeTitle.bold())
                Text("Your Longhouse address").foregroundStyle(.secondary)
                TextField("yourname.longhouse.ai", text: $setup.typedAddress)
                    .textFieldStyle(.roundedBorder).controlSize(.large).frame(width: 340)
                    .focused($focused).onAppear { focused = setup.typedAddress.isEmpty }
                    .onSubmit { setup.connect() }
                    .accessibilityIdentifier("setup.address")
                Button(setup.address.map { "Connect to \($0.host)" } ?? "Connect") { setup.connect() }
                    .buttonStyle(.borderedProminent).controlSize(.large)
                    .keyboardShortcut(.defaultAction).disabled(setup.address == nil)
                    .accessibilityIdentifier("setup.connect")
                Text("This sends the name of this Mac, “\(setup.machineName)”, and nothing else. You choose what to sync next.")
                    .font(.callout).foregroundStyle(.secondary).frame(maxWidth: 400)
                VStack(spacing: 10) {
                    Text("No Longhouse yet?").foregroundStyle(.secondary)
                    HStack {
                        Link(destination: Links.hosted) { Text("Get Hosted, $20 a month") }
                        Link(destination: Links.selfHost) { Text("Self-host for free") }
                    }.buttonStyle(.bordered)
                }.padding(.top, 20)
            }
            .multilineTextAlignment(.center).frame(maxWidth: .infinity, maxHeight: .infinity)
            if let back {
                Footer { Button("Back to search", systemImage: "chevron.left", action: back) } trailing: { EmptyView() }
            }
        }
    }
}

private struct WaitingStep: View {
    let title: String
    let detail: String?
    let cancel: (() -> Void)?
    var again: (() -> Void)?

    var body: some View {
        VStack(spacing: 14) {
            ProgressView().controlSize(.regular)
            Text(title).font(.title2.bold())
            if let detail { Text(detail).foregroundStyle(.secondary).frame(maxWidth: 400) }
            HStack {
                if let cancel { Button("Cancel", action: cancel).keyboardShortcut(.cancelAction) }
                if let again { Button("Open the page again", action: again) }
            }.padding(.top, 6)
        }
        .multilineTextAlignment(.center).padding(24)
    }
}

private struct ProjectsStep: View {
    @ObservedObject var setup: SetupModel

    var body: some View {
        VStack(spacing: 0) {
            VStack(alignment: .leading, spacing: 10) {
                Text(setup.server.map { "What should sync to \($0.host)?" } ?? "What should sync?").font(.title.bold())
                Text("Projects you leave unticked never upload, old sessions or new. Transcripts can include code and secrets, and Longhouse does not remove them.")
                    .foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)
                HStack {
                    if !setup.list.projects.isEmpty {
                        Button("Tick projects used in the last 30 days") { setup.tickRecent() }
                    }
                    if !setup.ticked.isEmpty { Button("Clear") { setup.ticked = [] } }
                    Spacer()
                    Link("How Longhouse stores them", destination: Links.security)
                }.buttonStyle(.link).font(.callout)
            }.padding([.horizontal, .top], 22).padding(.bottom, 12)
            Divider()
            if setup.list.projects.isEmpty {
                ContentUnavailableView(
                    "No projects yet", systemImage: "folder",
                    description: Text("Use a coding agent on this Mac, then choose projects from the menu bar icon.")
                ).frame(maxHeight: .infinity)
            } else {
                ScrollView {
                    LazyVStack(spacing: 0) {
                        ForEach(setup.shown) { project in
                            ProjectRow(project: project, home: setup.home, on: Binding(
                                get: { setup.ticked.contains(project.path) },
                                set: { on in
                                    if on { setup.ticked.insert(project.path) } else { setup.ticked.remove(project.path) }
                                }
                            ))
                            Divider().padding(.leading, 48)
                        }
                        notes.padding(.horizontal, 22).padding(.vertical, 12)
                    }
                }
            }
            Footer {
                Toggle("Include past sessions", isOn: $setup.includePast).toggleStyle(.checkbox)
            } trailing: {
                Text(summary).foregroundStyle(.secondary)
                Button(setup.ticked.count == 1 ? "Sync 1 project" : "Sync \(setup.ticked.isEmpty ? "" : "\(setup.ticked.count) ")projects") { setup.sync() }
                    .buttonStyle(.borderedProminent).disabled(setup.ticked.isEmpty)
                    .accessibilityIdentifier("setup.sync")
            }
        }
    }

    private var notes: some View {
        VStack(alignment: .leading, spacing: 6) {
            if setup.goneCount > 0 {
                Toggle(setup.goneCount == 1 ? "Show 1 folder that no longer exists" : "Show \(setup.goneCount.formatted()) folders that no longer exist", isOn: $setup.showsGone).toggleStyle(.checkbox)
            }
            if setup.list.unplaced > 0 {
                Text(setup.list.unplaced == 1 ? "1 session has no recorded folder and stays on this Mac."
                    : "\(setup.list.unplaced.formatted()) sessions have no recorded folder and stay on this Mac.")
            }
            if setup.list.errors > 0 { Text("Some folders couldn’t be read, so counts may be low.") }
        }
        .font(.callout).foregroundStyle(.secondary).frame(maxWidth: .infinity, alignment: .leading)
    }

    private var summary: String {
        let chosen = setup.tickedProjects
        guard !chosen.isEmpty else { return "Tick at least one project" }
        guard setup.includePast else { return "New sessions only" }
        let sessions = chosen.reduce(0) { $0 + $1.sessions }
        let bytes = chosen.reduce(Int64(0)) { $0 + $1.bytes }
        return [sessions == 1 ? "1 session" : "\(sessions.formatted()) sessions", bytes > 0 ? ProjectRow.size(bytes) : nil]
            .compactMap { $0 }.joined(separator: ", ")
    }
}

private struct ProjectRow: View {
    let project: LocalProject
    let home: String
    @Binding var on: Bool

    static func size(_ bytes: Int64) -> String { bytes.formatted(.byteCount(style: .file)) }

    var body: some View {
        Toggle(isOn: $on) {
            HStack(spacing: 12) {
                VStack(alignment: .leading, spacing: 2) {
                    Text(verbatim: project.name(home: home)).fontWeight(.medium).lineLimit(1)
                    Text(verbatim: project.place(home: home)).font(.caption).foregroundStyle(.secondary)
                        .lineLimit(1).truncationMode(.middle)
                }.help(project.path)
                Spacer(minLength: 8)
                HStack(spacing: 4) {
                    ForEach(project.agents.keys.sorted(), id: \.self) { ProviderGlyph(provider: $0, size: 16) }
                }
                Text(project.sessions == 1 ? "1 session" : "\(project.sessions.formatted()) sessions").frame(width: 96, alignment: .trailing)
                Text(project.bytes > 0 ? Self.size(project.bytes) : "").frame(width: 70, alignment: .trailing)
                Text(project.lastUsed.formatted(date: .abbreviated, time: .omitted)).frame(width: 92, alignment: .trailing)
            }
            .font(.callout).monospacedDigit().contentShape(Rectangle())
        }
        .toggleStyle(.checkbox).padding(.horizontal, 22).padding(.vertical, 8)
        .accessibilityLabel(Text(verbatim: "\(project.name(home: home)), \(project.sessions) sessions"))
    }
}

private struct SyncingStep: View {
    @ObservedObject var setup: SetupModel
    let health: HealthSnapshot?
    let done: () -> Void
    /// The most conversations seen waiting: the import's size, for the bar.
    @State private var most = 0

    private var waiting: Int? { health?.engineStatus?.payload?.archiveBacklog?.pendingSessions }
    private var hasUploaded: Bool { health?.lastUploadDate != nil }

    var body: some View {
        VStack(spacing: 0) {
            HStack(alignment: .top, spacing: 28) {
                VStack(alignment: .leading, spacing: 14) {
                    Text(title).font(.title.bold())
                    if let waiting, waiting > 0 {
                        ProgressView(value: Double(max(most - waiting, 0)), total: Double(max(most, 1)))
                        Text("\(waiting.formatted()) conversations left, newest first. You can close this window.")
                    } else if hasUploaded {
                        Label("Your sessions are up to date.", systemImage: "checkmark.circle.fill").foregroundStyle(.green)
                    } else if setup.includePast {
                        ProgressView().controlSize(.small)
                        Text("Looking through your projects. You can close this window.")
                    } else {
                        Text("Waiting for your next session. Start Claude Code or another agent in a project you chose and it appears in your timeline.")
                    }
                    Text("The menu bar icon shows what is syncing and tells you when an agent starts in a new project.")
                        .foregroundStyle(.secondary)
                    if setup.syncedCount > 0 {
                        Button("Change projects") { setup.choose(server: nil) }.buttonStyle(.link)
                    }
                    Spacer()
                }.frame(maxWidth: .infinity, alignment: .leading)
                VStack(spacing: 10) {
                    if let code = Self.code(for: Links.iPhone) {
                        Image(nsImage: code).interpolation(.none).resizable().frame(width: 132, height: 132)
                            .padding(8).background(.white, in: RoundedRectangle(cornerRadius: 10))
                            .accessibilityLabel(Text("QR code for the iPhone app"))
                    }
                    Text("Now on your phone").font(.headline)
                    Text("Scan for the iPhone app, then sign in with \(setup.server?.host ?? "the same address"). Read any session and answer an agent while you are away.")
                        .font(.callout).foregroundStyle(.secondary).multilineTextAlignment(.center)
                    Link("Open the link here", destination: Links.iPhone).font(.callout)
                }.frame(width: 210)
            }.padding(26)
            Footer { EmptyView() } trailing: {
                Button("Close", action: done)
                if let server = setup.server, let url = URL(string: server.url) {
                    Button("Open timeline") { NSWorkspace.shared.open(url) }
                        .buttonStyle(.borderedProminent).keyboardShortcut(.defaultAction)
                }
            }
        }
        .onChange(of: waiting, initial: true) { most = max(most, waiting ?? 0) }
    }

    private var title: String {
        switch setup.syncedCount {
        case 0: "This Mac is connected"
        case 1: "Syncing 1 project"
        default: "Syncing \(setup.syncedCount) projects"
        }
    }

    private static func code(for url: URL) -> NSImage? {
        let filter = CIFilter.qrCodeGenerator()
        filter.message = Data(url.absoluteString.utf8)
        guard let output = filter.outputImage,
              let image = CIContext().createCGImage(output, from: output.extent) else { return nil }
        return NSImage(cgImage: image, size: output.extent.size)
    }
}

private struct FailedStep: View {
    @ObservedObject var setup: SetupModel
    let failure: SetupFailure
    @State private var showsDetails = false

    var body: some View {
        VStack(spacing: 14) {
            Image(systemName: "exclamationmark.triangle").font(.largeTitle).foregroundStyle(.orange)
            Text(failure.title).font(.title2.bold())
            Text(failure.message).foregroundStyle(.secondary).frame(maxWidth: 420)
            Button(failure.retry == .connectUnencrypted ? "Connect anyway" : "Try again") { setup.retry(failure.retry) }
                .buttonStyle(.borderedProminent).controlSize(.large)
            HStack(spacing: 18) {
                if [.connect, .connectUnencrypted].contains(failure.retry) {
                    Button("Change address", action: setup.cancel)
                }
                if !failure.details.isEmpty {
                    Button(showsDetails ? "Hide details" : "Details") { showsDetails.toggle() }
                }
            }.buttonStyle(.link)
            if showsDetails {
                ScrollView {
                    Text(verbatim: failure.details).font(.caption.monospaced()).textSelection(.enabled)
                        .frame(maxWidth: .infinity, alignment: .leading).padding(10)
                }
                .frame(maxWidth: 520, maxHeight: 150)
                .background(.quaternary.opacity(0.5), in: RoundedRectangle(cornerRadius: 8))
            }
        }
        .multilineTextAlignment(.center).padding(24)
    }
}

private struct Footer<Leading: View, Trailing: View>: View {
    @ViewBuilder let leading: Leading
    @ViewBuilder let trailing: Trailing

    var body: some View {
        VStack(spacing: 0) {
            Divider()
            HStack(spacing: 12) {
                leading
                Spacer()
                trailing
            }.padding(.horizontal, 18).padding(.vertical, 12)
        }
    }
}
