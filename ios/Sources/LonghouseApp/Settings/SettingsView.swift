import SwiftUI

@MainActor
struct SettingsView: View {
    @EnvironmentObject var appState: AppState
    @Environment(\.dismiss) private var dismiss
    @State private var showingServerSheet = false
    @State private var showingSignOutConfirm = false

    var body: some View {
        NavigationStack {
            Form {
                Section("Server") {
                    HStack {
                        Text(displayServer)
                            .lineLimit(1)
                            .truncationMode(.middle)
                        Spacer()
                        Button("Change") { showingServerSheet = true }
                            .font(.callout)
                            .foregroundStyle(Ember.gold)
                    }
                }
                Section {
                    NavigationLink {
                        MachinesView()
                    } label: {
                        Label("Machines", systemImage: "desktopcomputer")
                    }
                }
                .listRowBackground(Ember.card)

                Section {
                    Button(role: .destructive) {
                        showingSignOutConfirm = true
                    } label: {
                        Label("Sign out", systemImage: "rectangle.portrait.and.arrow.right")
                            .foregroundStyle(Ember.ember)
                    }
                }
                .listRowBackground(Ember.card)

                Section {
                    LabeledContent("Version", value: appVersion)
                } footer: {
                    Text("Longhouse for iPhone")
                        .font(.caption2)
                }
                .listRowBackground(Ember.card)
            }
            .emberListGround()
            .navigationTitle("Settings")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .confirmationAction) {
                    Button("Done") { dismiss() }
                }
            }
            .sheet(isPresented: $showingServerSheet) {
                ServerConfigSheet()
            }
            .confirmationDialog(
                "Sign out of Longhouse?",
                isPresented: $showingSignOutConfirm,
                titleVisibility: .visible
            ) {
                Button("Sign out", role: .destructive) { appState.signOut() }
                Button("Cancel", role: .cancel) { }
            }
        }
    }

    private var displayServer: String {
        let trimmed = appState.serverURL.trimmingCharacters(in: .whitespacesAndNewlines)
        return trimmed.isEmpty ? "Not configured" : trimmed
    }

    private var appVersion: String {
        switch BuildIdentityLoader.loadFromMainBundle() {
        case .success(let identity):
            return identity.qualifiedVersion
        case .failure(.resourceMissing):
            return "build identity missing"
        case .failure(.decodeFailed):
            return "build identity: decode failed"
        case .failure(.invalidPayload(let reason)):
            return "build identity: invalid (\(reason))"
        }
    }
}

#Preview("Settings sheet") {
    SettingsView()
        .environmentObject(AppState())
        .emberChrome()
}
