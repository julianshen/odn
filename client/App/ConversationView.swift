import MessageClientCore
import SwiftUI

struct ConversationView: View {
    @Environment(AppModel.self) private var model
    let conversationID: UUID
    @State private var draft = ""

    private var messages: [StoredMessage] {
        model.messages(in: conversationID)
    }

    var body: some View {
        VStack(spacing: 0) {
            ScrollView {
                LazyVStack(spacing: 8) {
                    ForEach(messages) { message in
                        MessageBubble(message: message)
                    }
                }
                .padding()
            }
            Divider()
            HStack(alignment: .bottom) {
                TextField("Message", text: $draft, axis: .vertical)
                    .textFieldStyle(.roundedBorder)
                Button("Send", systemImage: "arrow.up.circle.fill", action: send)
                    .labelStyle(.iconOnly)
                    .font(.title2)
                    .disabled(draft.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
            }
            .padding()
        }
        .navigationTitle("Conversation")
        .navigationBarTitleDisplayMode(.inline)
    }

    private func send() {
        let body = draft.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !body.isEmpty else { return }
        draft = ""
        Task { await model.send(body, in: conversationID) }
    }
}

private struct MessageBubble: View {
    let message: StoredMessage

    var body: some View {
        VStack(alignment: .leading, spacing: 3) {
            Text(message.senderHandle).font(.caption).foregroundStyle(.secondary)
            Text(message.body.isEmpty ? "Downloading message…" : message.body)
            Text(message.sentAt, style: .time)
                .font(.caption2)
                .foregroundStyle(.secondary)
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .padding(10)
        .background(.secondary.opacity(0.12), in: RoundedRectangle(cornerRadius: 14))
    }
}
