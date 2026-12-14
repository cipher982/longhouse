import AppKit
import SwiftUI

private func agentName(_ key: String) -> String {
    switch key {
    case "claude": "Claude Code"
    case "omp": "Oh My Pi"
    default: ProviderBrands.displayName(key)
    }
}

struct LocalHistoryView: View {
    @ObservedObject var history: LocalHistory
    let showStatus: () -> Void
    @State private var query = ""
    @State private var provider: String?
    @State private var opened: LocalMatch?
    @State private var sample = false
    @State private var scrollID: UUID?

    private var sources: [String] {
        (history.counts ?? [:]).filter { $0.value > 0 }
            .sorted { $0.value == $1.value ? $0.key < $1.key : $0.value > $1.value }
            .map(\.key)
    }

    private var insight: String {
        guard let first = sources.first else { return "No readable sessions found." }
        if sources.count == 1 {
            if let project = history.sessions.first?.project, !project.isEmpty {
                return "Most recent project in this preview · \(project)"
            }
            return "Saved history from \(agentName(first))"
        }
        let other = history.total - (history.counts?[first] ?? 0)
        return "\(agentName(first)) has the most history. \(other.formatted()) sessions are in other agents."
    }

    var body: some View {
        VStack(spacing: 0) {
            if let opened {
                LocalExchange(hit: opened, query: query) { self.opened = nil }
            } else if history.total > 0 {
                VStack(alignment: .leading, spacing: 6) {
                    Text("\(history.total.formatted()) saved sessions on this Mac")
                        .font(.system(size: 28, weight: .semibold))
                    Text(insight).foregroundStyle(.secondary)
                }
                .frame(maxWidth: .infinity, alignment: .leading)
                .padding(24)
                Divider()
                HStack(spacing: 0) {
                    filters
                    Divider()
                    LocalResults(history: history, provider: provider, query: $query, scrollID: $scrollID) { opened = $0 }
                        .frame(maxWidth: .infinity, maxHeight: .infinity)
                }
            } else {
                start.frame(maxWidth: .infinity, maxHeight: .infinity)
            }
            if let failure = history.failure {
                Label(failure, systemImage: "exclamationmark.triangle").padding(8)
                Link("Download Longhouse for Mac", destination: URL(string: "https://github.com/cipher982/longhouse/releases/latest/download/Longhouse-macos-arm64.dmg")!)
                    .padding(.bottom, 10)
            }
            if history.errors > 0 {
                Text("Some sources could not be read. Check file permissions and scan again.")
                    .foregroundStyle(.secondary).padding(8)
            }
            Divider()
            HStack {
                Label("This scan stays on your Mac.", systemImage: "lock")
                Spacer()
                if history.reading {
                    ProgressView().controlSize(.small)
                    Button("Cancel") { reset() }
                } else if history.counts != nil || history.failure != nil {
                    Button("Scan again") { reset(); history.scan() }
                }
                Button("Connection settings", action: showStatus)
                    .help("View existing sync status or open setup. Scanning does not change sync settings.")
            }
            .padding(16)
        }
        .frame(minWidth: 750, minHeight: 520)
    }

    private func reset() {
        opened = nil
        scrollID = nil
        sample = false
        query = ""
        provider = nil
        history.clear()
    }

    @ViewBuilder private var start: some View {
        VStack(spacing: 16) {
            Image(nsImage: MenuBarBrandIcon.statusItemBaseImage)
                .resizable().scaledToFit().frame(width: 54, height: 54)
            if history.reading {
                ProgressView("Looking for saved sessions…")
            } else if history.counts != nil {
                Text("No readable sessions found").font(.title.bold())
                Text("Save a conversation in Codex or Claude Code on this Mac, then scan again.")
                if sample {
                    GroupBox("Example conversation · Codex") {
                        Text("Why did login hang?\n\nThe gateway had no timeout. I added one and a regression test.")
                            .padding(12)
                    }.frame(maxWidth: 420)
                } else {
                    Button("Show an example") { sample = true }
                }
            } else {
                Text("Find an old coding conversation").font(.largeTitle.bold())
                Text("Longhouse counts sessions in local agent folders and reads Codex and Claude Code messages so you can search them. Closing this window clears the preview.")
                    .foregroundStyle(.secondary).font(.body).multilineTextAlignment(.center)
                    .frame(maxWidth: 430).fixedSize(horizontal: false, vertical: true)
                Button("Scan this Mac") { history.scan() }
                    .keyboardShortcut(.defaultAction).controlSize(.large)
                    .accessibilityIdentifier("history.scan")
                Text("No account required. Existing sync settings stay in effect.")
                    .font(.callout).foregroundStyle(.secondary)
            }
        }.padding(24)
    }

    private var filters: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 6) {
                filter(nil, count: history.total)
                ForEach(sources, id: \.self) { key in
                    filter(key, count: history.counts?[key] ?? 0)
                }
            }.padding(12)
        }.frame(width: 224)
            .background(.quaternary.opacity(0.4))
    }

    private func filter(_ key: String?, count: Int) -> some View {
        let supported = key == nil || key == "codex" || key == "claude"
        return Button {
            provider = key
        } label: {
            HStack {
                if let key { ProviderGlyph(provider: key) }
                VStack(alignment: .leading) {
                    Text(key.map(agentName) ?? "All agents").fontWeight(.medium)
                    if !supported { Text("Count only").foregroundStyle(.secondary).font(.caption) }
                }
                Spacer()
                Text(count.formatted()).monospacedDigit()
            }
            .padding(9).background(provider == key ? Color.accentColor.opacity(0.16) : .clear,
                                   in: RoundedRectangle(cornerRadius: 8))
            .contentShape(Rectangle())
        }.buttonStyle(.plain).disabled(!supported)
    }
}

private struct LocalResults: View {
    @ObservedObject var history: LocalHistory
    let provider: String?
    @Binding var query: String
    @Binding var scrollID: UUID?
    let open: (LocalMatch) -> Void
    @State private var hits: [LocalMatch] = []
    @State private var searching = false
    @State private var openedProvider: String?

    private struct Request: Equatable {
        let query: String
        let provider: String?
        let count: Int
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            TextField("Search projects, questions and replies", text: $query)
                .textFieldStyle(.roundedBorder).controlSize(.large)
                .accessibilityIdentifier("history.search")
            Text("\(history.messages.formatted()) messages in \(history.sessions.count) of \(history.available) Codex and Claude Code sessions")
                .foregroundStyle(.secondary).font(.callout)
            if history.limited || history.skipped > 0 {
                Text(history.limited ? "Preview limit reached. Older sessions may be missing." :
                     "\(history.skipped) skipped. Some sessions are too large, empty, nested or unreadable.")
                    .font(.caption).foregroundStyle(.secondary)
            }
            if hits.isEmpty {
                Spacer()
                Text(emptyLabel).frame(maxWidth: .infinity).foregroundStyle(.secondary)
                    .multilineTextAlignment(.center)
                Spacer()
            } else {
                ScrollView {
                    LazyVStack(alignment: .leading, spacing: 0) {
                        ForEach(hits) { hit in
                            Button { open(hit) } label: {
                                HStack(alignment: .top, spacing: 12) {
                                    ProviderGlyph(provider: hit.conversation.provider, size: 22)
                                    VStack(alignment: .leading, spacing: 4) {
                                        Text(hit.conversation.title).fontWeight(.medium).lineLimit(1)
                                        if !query.isEmpty {
                                            Text(String(hit.conversation.turns[hit.turn].text.prefix(250)))
                                                .lineLimit(2)
                                        }
                                        Text([agentName(hit.conversation.provider), hit.conversation.project,
                                              Date(timeIntervalSince1970: Double(hit.conversation.modified) / 1000)
                                                .formatted(date: .abbreviated, time: .omitted)]
                                            .filter { !$0.isEmpty }.joined(separator: " · "))
                                            .font(.caption).foregroundStyle(.secondary)
                                    }
                                    Spacer()
                                    Image(systemName: "chevron.right").foregroundStyle(.tertiary)
                                }.padding(.vertical, 12).contentShape(Rectangle())
                            }.buttonStyle(.plain)
                            Divider()
                        }
                    }.scrollTargetLayout()
                }
                .scrollPosition(id: $scrollID)
                .onChange(of: provider) { scrollID = nil }
                .onChange(of: query) { scrollID = nil }
            }
        }
        .padding(20)
        .task(id: Request(query: query, provider: provider, count: history.sessions.count)) {
            searching = true
            let sessions = history.sessions
            let phrase = query
            let filter = provider
            if openedProvider != filter { hits = [] }
            openedProvider = filter
            let search = Task.detached(priority: .userInitiated) {
                LocalMatch.search(sessions, query: phrase, provider: filter)
            }
            let matches = await withTaskCancellationHandler { await search.value } onCancel: { search.cancel() }
            guard !Task.isCancelled else { return }
            hits = matches
            searching = false
        }
    }

    private var emptyLabel: String {
        if history.available == 0 { return "Search currently covers Codex and Claude Code." }
        if history.reading || searching { return "Looking through your conversations…" }
        return query.isEmpty ? "No readable messages in this selection." : "No matches in this preview."
    }
}

private struct LocalExchange: View {
    let hit: LocalMatch
    let query: String
    let back: () -> Void

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            HStack {
                Button("Back to search", systemImage: "chevron.left", action: back).keyboardShortcut(.cancelAction)
                Spacer()
                Text(agentName(hit.conversation.provider)).fontWeight(.medium)
                Text(hit.conversation.project).foregroundStyle(.secondary).lineLimit(1)
            }
            Divider()
            ScrollViewReader { reader in
                ScrollView {
                    LazyVStack(alignment: .leading, spacing: 14) {
                        ForEach(hit.conversation.turns.indices, id: \.self) { index in
                            let turn = hit.conversation.turns[index]
                            VStack(alignment: .leading, spacing: 6) {
                                Text(turn.role == "user" ? "User" : agentName(hit.conversation.provider))
                                    .font(.callout.bold()).foregroundStyle(.secondary)
                                Text(verbatim: turn.text).textSelection(.enabled)
                                    .frame(maxWidth: .infinity, alignment: .leading)
                            }.padding(12)
                                .background(index == hit.turn && !query.isEmpty ? Color.accentColor.opacity(0.12) : .clear,
                                            in: RoundedRectangle(cornerRadius: 10))
                                .id(index)
                        }
                    }
                }.onAppear { reader.scrollTo(hit.turn, anchor: .top) }
            }
        }.padding(20)
    }
}
