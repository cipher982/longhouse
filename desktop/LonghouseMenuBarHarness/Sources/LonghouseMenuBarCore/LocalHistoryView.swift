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
    /// Go on to syncing, from the project of the conversation on screen if any.
    /// Absent on a Mac that is already connected.
    var sync: ((String?) -> Void)?
    @State private var query = ""
    @State var opened: LocalMatch?
    @State private var scrollID: UUID?

    var body: some View {
        VStack(spacing: 0) {
            if let opened {
                LocalExchange(hit: opened) { self.opened = nil }
            } else if history.available > 0 {
                LocalResults(history: history, query: $query, scrollID: $scrollID) { opened = $0 }
            } else {
                start.frame(maxWidth: .infinity, maxHeight: .infinity)
            }
            if let failure = history.failure {
                Label(failure, systemImage: "exclamationmark.triangle").padding(8)
                Link("Download Longhouse for Mac", destination: URL(string: "https://github.com/cipher982/longhouse/releases/latest/download/Longhouse-macos-arm64.dmg")!)
                    .padding(.bottom, 10)
            }
            if history.errors > 0 {
                Text("Some folders or files couldn’t be read. Check permissions and scan again.")
                    .foregroundStyle(.secondary).padding(8)
            }
            if let opened, let sync {
                Divider()
                HStack {
                    Label("Nothing has left this Mac.", systemImage: "lock").foregroundStyle(.secondary)
                    Spacer()
                    Button(opened.conversation.folder == nil ? "Sync to your phone…" : "Sync \(opened.conversation.project) to your phone…") {
                        sync(opened.conversation.folder)
                    }.buttonStyle(.borderedProminent)
                }.padding(12)
            }
            if opened == nil && (history.counts != nil || history.reading || history.failure != nil) {
                Divider()
                HStack {
                    Label("Nothing has left this Mac.", systemImage: "lock")
                        .foregroundStyle(.secondary)
                    Spacer()
                    if history.reading {
                        if history.counts != nil { ProgressView().controlSize(.small) }
                        Button("Cancel") { history.clear() }
                    } else if let sync, history.counts != nil {
                        Button("Scan again") { scrollID = nil; history.scan() }
                        Button("Sync to your phone…") { sync(nil) }.buttonStyle(.borderedProminent)
                            .accessibilityIdentifier("history.sync")
                    } else {
                        Button("Scan again") { scrollID = nil; history.scan() }
                    }
                }.padding(16)
            }
        }
        .frame(minWidth: 560, minHeight: 420)
    }

    private var start: some View {
        VStack(spacing: 16) {
            MenuBarBrandIcon.panelImage(tone: .neutral)
                .resizable().scaledToFit().frame(width: 36, height: 36)
            if history.reading {
                ProgressView("Looking for conversations…")
            } else if history.counts != nil {
                Text("No Codex or Claude Code chats found").font(.title2.bold())
                if history.total > 0 { Inventory(history: history) }
                Text("Search works with conversations saved by Codex or Claude Code on this Mac.")
            } else if history.failure == nil {
                Text("Find a past conversation").font(.largeTitle.bold())
                Text("Search everything Claude Code and Codex did on this Mac.")
                    .foregroundStyle(.secondary).frame(maxWidth: 390)
                Button("Look on this Mac") { history.scan() }
                    .keyboardShortcut(.defaultAction).controlSize(.large)
                    .accessibilityIdentifier("history.scan")
                Label("Stays on this Mac. Free, no account.", systemImage: "lock")
                    .foregroundStyle(.secondary)
                if let sync {
                    Text("Syncing to your phone is $20 a month, or free if you host it yourself.")
                        .font(.callout).foregroundStyle(.secondary)
                    Button("I already have a Longhouse") { sync(nil) }.buttonStyle(.link)
                }
            }
        }.multilineTextAlignment(.center).padding(24)
    }
}

private struct Inventory: View {
    @ObservedObject var history: LocalHistory
    var body: some View {
        let agents = (history.counts ?? [:]).filter { $0.value > 0 }
            .sorted { $0.value == $1.value ? $0.key < $1.key : $0.value > $1.value }
        // A Cursor user who searches and finds nothing must know why.
        let searchable = agents.filter { LocalHistory.searchable.contains($0.key) }
        let counted = agents.filter { !LocalHistory.searchable.contains($0.key) }
        let list = { (agents: [(key: String, value: Int)]) in
            agents.map { "\(agentName($0.key)) \($0.value.formatted())" }.joined(separator: "   ·   ")
        }
        Text([list(searchable), counted.isEmpty ? "" : "Also here, not searchable yet: " + list(counted)]
            .filter { !$0.isEmpty }.joined(separator: "\n"))
            .font(.callout).foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)
    }
}

private struct LocalResults: View {
    @ObservedObject var history: LocalHistory
    @Binding var query: String
    @Binding var scrollID: UUID?
    let open: (LocalMatch) -> Void
    @State private var hits: [LocalMatch] = []
    @State private var searching = true
    @FocusState private var focused: Bool

    private struct Request: Equatable {
        let query: String
        let count: Int
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            Text(history.available == 1 ? "1 conversation to search" : "\(history.available.formatted()) conversations to search")
                .font(.title.bold())
            Inventory(history: history)
            TextField("Search Codex and Claude Code", text: $query)
                .textFieldStyle(.roundedBorder).controlSize(.large)
                .focused($focused).onAppear { focused = true }
                .onSubmit { if !searching, let first = hits.first { open(first) } }
                .accessibilityIdentifier("history.search")
            Text(coverage).foregroundStyle(.secondary).font(.callout)
            if history.limited || history.skipped > 0 {
                Text(history.limited ? "Only recent conversations fit in this preview." :
                     "\(history.skipped) skipped. Some sessions are too large, empty, nested or unreadable.")
                    .font(.caption).foregroundStyle(.secondary)
            }
            if hits.isEmpty {
                Spacer()
                Text(emptyLabel).frame(maxWidth: .infinity).foregroundStyle(.secondary)
                Spacer()
            } else {
                ScrollView {
                    LazyVStack(alignment: .leading, spacing: 0) {
                        ForEach(hits) { hit in
                            Button { open(hit) } label: {
                                result(hit)
                            }.buttonStyle(.plain)
                            Divider()
                        }
                    }.scrollTargetLayout()
                }.scrollPosition(id: $scrollID)
            }
        }
        .padding(22)
        .onChange(of: query) {
            hits = []
            scrollID = nil
        }
        .task(id: Request(query: query, count: history.sessions.count)) {
            searching = true
            let sessions = history.sessions
            let phrase = query
            let search = Task.detached(priority: .userInitiated) {
                LocalMatch.search(sessions, query: phrase)
            }
            let matches = await withTaskCancellationHandler { await search.value } onCancel: { search.cancel() }
            guard !Task.isCancelled else { return }
            hits = matches
            searching = false
        }
    }

    private func result(_ hit: LocalMatch) -> some View {
        let chat = hit.conversation
        let date = Date(timeIntervalSince1970: Double(chat.modified) / 1000)
        return HStack(alignment: .top, spacing: 12) {
            ProviderGlyph(provider: chat.provider, size: 22)
            VStack(alignment: .leading, spacing: 4) {
                Text(verbatim: hit.excerpt ?? chat.title).fontWeight(.medium).lineLimit(2)
                Text([agentName(chat.provider), chat.project, date.formatted(date: .abbreviated, time: .omitted)]
                    .filter { !$0.isEmpty }.joined(separator: " · "))
                    .font(.caption).foregroundStyle(.secondary).lineLimit(1)
            }
            Spacer()
            Image(systemName: "chevron.right").foregroundStyle(.tertiary)
        }.padding(.vertical, 12).contentShape(Rectangle())
    }

    private var coverage: String {
        let count = history.sessions.count
        let messages = history.messages == 1 ? "1 message" : "\(history.messages.formatted()) messages"
        if count == history.available {
            return "\(messages) in \(count == 1 ? "1 searchable session" : "\(count.formatted()) searchable sessions")"
        }
        return "\(count.formatted()) of \(history.available.formatted()) sessions ready to search"
    }

    private var emptyLabel: String {
        if history.reading || searching { return "Looking through your conversations…" }
        if history.sessions.isEmpty { return "No readable messages found." }
        return "No matches. Try a project name or a shorter phrase."
    }
}

private struct LocalExchange: View {
    let hit: LocalMatch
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
                                .background(index == hit.turn ? Color.accentColor.opacity(0.12) : .clear,
                                            in: RoundedRectangle(cornerRadius: 10))
                                .id(index)
                        }
                    }
                }.onAppear {
                    if let index = hit.turn { reader.scrollTo(index, anchor: .top) }
                }
            }
        }.padding(20)
    }
}
