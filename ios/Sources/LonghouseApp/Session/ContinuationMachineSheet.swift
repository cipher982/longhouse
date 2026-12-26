import SwiftUI

/// Copy and ordering for moving a conversation to another machine. Pure, so tests
/// can hold the wording to the facts the server sent.
enum ContinuationMachineCopy {
    static let homeFolder = "~"

    /// One machine is named on the button; several are a choice made in the sheet.
    static func buttonTitle(for targets: [SessionContinuationTarget]) -> String {
        targets.count == 1 ? "Continue on \(targets[0].machineName)" : "Continue on another machine"
    }

    static func offlineTitle(machineName: String?) -> String {
        "\(machineName ?? "This machine") is offline"
    }

    /// An ended terminal run takes no reply when its machine returns, and only that
    /// machine can say whether it resumes, so the notice promises neither.
    static func offlineDetail(endedHelmRun: Bool, mayStillBeWorking: Bool) -> String {
        if endedHelmRun { return "This session's run has ended." }
        let reply = "You can reply here when it's back."
        return mayStillBeWorking ? "\(reply) The agent may still be working." : reply
    }

    static func history(for target: SessionContinuationTarget) -> String {
        target.mechanism == "native_fork" ? "Full history" : "New chat from a summary"
    }

    static func folder(for target: SessionContinuationTarget) -> String {
        let folder = abbreviated(target.defaultCwd)
        return folder == homeFolder ? "Home folder" : folder
    }

    /// The server falls back to the home folder when the machine has no folder for
    /// this project. A session that itself ran in the home folder has nothing to miss.
    static func lacksProjectFolder(_ target: SessionContinuationTarget, originCwd: String?) -> Bool {
        guard abbreviated(target.defaultCwd) == homeFolder else { return false }
        guard let originCwd else { return false }
        return abbreviated(originCwd) != homeFolder
    }

    /// Machines with the project's folder come first; the server's order holds otherwise.
    static func ordered(_ targets: [SessionContinuationTarget], originCwd: String?) -> [SessionContinuationTarget] {
        targets.filter { !lacksProjectFolder($0, originCwd: originCwd) }
            + targets.filter { lacksProjectFolder($0, originCwd: originCwd) }
    }

    /// `/Users/name/git/app` and `/home/name/git/app` both read `~/git/app`.
    static func abbreviated(_ path: String) -> String {
        var path = path.trimmingCharacters(in: .whitespacesAndNewlines)
        while path.count > 1, path.hasSuffix("/") { path.removeLast() }
        let parts = path.split(separator: "/")
        if path.hasPrefix("/"), parts.count >= 2, parts[0] == "Users" || parts[0] == "home" {
            return ([homeFolder] + parts.dropFirst(2).map(String.init)).joined(separator: "/")
        }
        return path.isEmpty ? homeFolder : path
    }

    static func originalSessionNote(machineName: String?, workFinished: Bool, machineOffline: Bool) -> String {
        let name = machineName ?? "the original machine"
        let stays = "The original session stays on \(name)."
        if workFinished { return stays }
        return machineOffline
            ? "\(stays) Unfinished work there may carry on when it reconnects."
            : "\(stays) Unfinished work there keeps going."
    }
}

/// Where the next message goes: each machine with the folder it would work in and
/// how much of the conversation it gets. Picking a row opens the composer; nothing
/// is sent until the user sends.
struct ContinuationMachineSheet: View {
    let targets: [SessionContinuationTarget]
    let originMachineName: String?
    let originCwd: String?
    let workFinished: Bool
    let machineOffline: Bool
    let onSelect: (SessionContinuationTarget) -> Void

    @Environment(\.dismiss) private var dismiss

    var body: some View {
        NavigationStack {
            List {
                Section {
                    if targets.isEmpty {
                        Text("No other machine is available right now.")
                            .foregroundStyle(Ember.textSecondary)
                    }
                    ForEach(ContinuationMachineCopy.ordered(targets, originCwd: originCwd)) { target in
                        Button { onSelect(target) } label: { row(target) }
                            .accessibilityIdentifier("session-continue-on-\(target.deviceId)")
                    }
                } footer: {
                    Text(ContinuationMachineCopy.originalSessionNote(
                        machineName: originMachineName, workFinished: workFinished, machineOffline: machineOffline
                    ))
                        .foregroundStyle(Ember.textSecondary)
                }
                .listRowBackground(Ember.raised)
            }
            .scrollContentBackground(.hidden)
            .background(Ember.page)
            .navigationTitle("Continue on another machine")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button("Cancel") { dismiss() }
                }
            }
        }
        .presentationDetents([.medium, .large])
    }

    private func row(_ target: SessionContinuationTarget) -> some View {
        let lacksFolder = ContinuationMachineCopy.lacksProjectFolder(target, originCwd: originCwd)
        return HStack(spacing: 12) {
            VStack(alignment: .leading, spacing: 3) {
                Text(target.machineName)
                    .font(.body.weight(.semibold))
                    .foregroundStyle(Ember.text)
                Text("\(ContinuationMachineCopy.folder(for: target)) · \(ContinuationMachineCopy.history(for: target))")
                    .font(.footnote)
                    .foregroundStyle(Ember.textSecondary)
                if lacksFolder {
                    // Not a Label: a List gives a Label's icon its own wide column.
                    HStack(spacing: 5) {
                        Image(systemName: "exclamationmark.triangle").accessibilityHidden(true)
                        Text("No folder for this project")
                    }
                    .font(.footnote)
                    .foregroundStyle(Ember.signalAttentionText)
                }
            }
            Spacer(minLength: 0)
            Image(systemName: "chevron.right")
                .font(.footnote.weight(.semibold))
                .foregroundStyle(Ember.textMuted)
                .accessibilityHidden(true)
        }
        .padding(.vertical, 4)
        .contentShape(Rectangle())
        .accessibilityElement(children: .combine)
    }
}

/// Replaces the status line when the session's machine is unreachable: one fact and
/// what it means for replying.
struct MachineOfflineNotice: View {
    let machineName: String?
    let endedHelmRun: Bool
    let mayStillBeWorking: Bool

    var body: some View {
        HStack(alignment: .firstTextBaseline, spacing: 8) {
            Image(systemName: "wifi.slash")
                .font(.footnote.weight(.semibold))
                .foregroundStyle(Ember.ember)
                .accessibilityHidden(true)
            VStack(alignment: .leading, spacing: 2) {
                Text(ContinuationMachineCopy.offlineTitle(machineName: machineName))
                    .font(.subheadline.weight(.semibold))
                    .foregroundStyle(Ember.text)
                Text(ContinuationMachineCopy.offlineDetail(endedHelmRun: endedHelmRun, mayStillBeWorking: mayStillBeWorking))
                    .font(.footnote)
                    .foregroundStyle(Ember.textSecondary)
            }
            .fixedSize(horizontal: false, vertical: true)
        }
        .accessibilityElement(children: .combine)
        .accessibilityIdentifier("session-machine-offline")
    }
}

/// The one primary action of a composer that cannot send. Ink on true gold: the
/// system's prominent style put parchment on gold at 1.7:1.
struct FooterPrimaryButton: View {
    let title: String
    let action: () -> Void

    var body: some View {
        Button(action: action) {
            Text(title)
                .font(.subheadline.weight(.semibold))
                .foregroundStyle(Ember.textInverse)
                .multilineTextAlignment(.center)
                .padding(.horizontal, 12)
                .padding(.vertical, 10)
                .frame(maxWidth: .infinity, minHeight: 44)
                .background(Ember.goldFill, in: RoundedRectangle(cornerRadius: 14, style: .continuous))
                .contentShape(Rectangle())
        }
        .buttonStyle(DimsWhenPressed())
    }

    private struct DimsWhenPressed: ButtonStyle {
        func makeBody(configuration: Configuration) -> some View {
            configuration.label.opacity(configuration.isPressed ? 0.7 : 1)
        }
    }
}
