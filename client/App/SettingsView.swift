import SwiftUI

struct SettingsView: View {
    @Environment(\.dismiss) private var dismiss
    @Environment(AppModel.self) private var model
    @State private var bearerToken = ""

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
            }
            .navigationTitle("Settings")
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button("Cancel") { dismiss() }
                }
                ToolbarItem(placement: .confirmationAction) {
                    Button("Save") {
                        Task {
                            await model.saveBearerToken(bearerToken)
                            dismiss()
                        }
                    }
                    .disabled(bearerToken.isEmpty)
                }
            }
        }
    }
}
