import MessageClientCore
import SwiftUI

struct ConversationListView: View {
    @Environment(AppModel.self) private var model
    @State private var showingSettings = false
    @State private var showingNewConversation = false

    var body: some View {
        NavigationStack {
            Group {
                if model.conversations.isEmpty {
                    ContentUnavailableView(
                        "No Conversations",
                        systemImage: "message",
                        description: Text("Your conversations will remain available here offline.")
                    )
                } else {
                    List(model.conversations) { conversation in
                        NavigationLink(value: conversation.id) {
                            ConversationRow(conversation: conversation)
                        }
                    }
                }
            }
            .navigationTitle("Messages")
            .navigationDestination(for: UUID.self) { id in
                ConversationView(conversationID: id)
            }
            .toolbar {
                ToolbarItem(placement: .topBarLeading) {
                    if model.isSynchronizing { ProgressView() }
                }
                ToolbarItem(placement: .topBarTrailing) {
                    Menu {
                        Button("New Conversation", systemImage: "square.and.pencil") {
                            showingNewConversation = true
                        }
                        Button("Settings", systemImage: "gear") { showingSettings = true }
                    } label: {
                        Label("Actions", systemImage: "ellipsis.circle")
                    }
                }
            }
            .refreshable { await model.synchronize() }
            .sheet(isPresented: $showingSettings) { SettingsView() }
            .sheet(isPresented: $showingNewConversation) { NewConversationView() }
            .alert(
                "Sync Error",
                isPresented: Binding(
                    get: { model.lastError != nil },
                    set: { if !$0 { model.lastError = nil } }
                )
            ) {
                Button("OK") { model.lastError = nil }
            } message: {
                Text(model.lastError ?? "")
            }
        }
    }
}

private struct NewConversationView: View {
    @Environment(\.dismiss) private var dismiss
    @Environment(AppModel.self) private var model
    @State private var handles = ""

    private var parsedHandles: [String] {
        handles.split(separator: ",").map {
            $0.trimmingCharacters(in: .whitespacesAndNewlines)
        }.filter { !$0.isEmpty }
    }

    var body: some View {
        NavigationStack {
            Form {
                TextField("alice@example.com, bob@example.com", text: $handles)
                    .textInputAutocapitalization(.never)
                    .autocorrectionDisabled()
            }
            .navigationTitle("New Conversation")
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button("Cancel") { dismiss() }
                }
                ToolbarItem(placement: .confirmationAction) {
                    Button("Create") {
                        Task {
                            await model.createConversation(handles: parsedHandles)
                            dismiss()
                        }
                    }
                    .disabled(parsedHandles.isEmpty)
                }
            }
        }
    }
}

private struct ConversationRow: View {
    let conversation: ConversationSummary

    var body: some View {
        HStack {
            VStack(alignment: .leading, spacing: 4) {
                Text(conversation.title).font(.headline)
                Text(conversation.lastMessagePreview)
                    .font(.subheadline)
                    .foregroundStyle(.secondary)
                    .lineLimit(1)
            }
            Spacer()
            if conversation.unreadCount > 0 {
                Text("\(conversation.unreadCount)")
                    .font(.caption.bold())
                    .foregroundStyle(.white)
                    .padding(6)
                    .background(.blue, in: Circle())
                    .accessibilityLabel("\(conversation.unreadCount) unread")
            }
        }
    }
}
