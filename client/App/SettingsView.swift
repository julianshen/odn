import SwiftUI

struct SettingsView: View {
    @Environment(\.dismiss) private var dismiss
    @Environment(AppModel.self) private var model
    @State private var bearerToken = ""
    @State private var criticalSounds = false

    var body: some View {
        NavigationStack {
            Form {
                Section("Authentication") {
                    SecureField("Bearer token", text: $bearerToken)
                        .textContentType(.password)
                    Text("The token is stored in Keychain using After First Unlock, This Device Only.")
                        .font(.footnote)
                        .foregroundStyle(.secondary)
                }
                Section("Notification Sound") {
                    Toggle("Critical Alerts", isOn: $criticalSounds)
                    Text("Requires Apple’s Critical Alerts entitlement and explicit permission. Otherwise standard sounds respect Silent Mode and Focus.")
                        .font(.footnote)
                        .foregroundStyle(.secondary)
                }
                Section {
                    Button("Sign Out", role: .destructive) {
                        Task {
                            await model.signOut()
                            dismiss()
                        }
                    }
                }
            }
            .navigationTitle("Settings")
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button("Cancel") { dismiss() }
                }
                ToolbarItem(placement: .confirmationAction) {
                    Button("Save") {
                        Task {
                            if !bearerToken.isEmpty {
                                await model.saveBearerToken(bearerToken)
                            }
                            await model.setCriticalSounds(criticalSounds)
                            dismiss()
                        }
                    }
                }
            }
            .onAppear { criticalSounds = model.criticalSoundEnabled }
        }
    }
}
