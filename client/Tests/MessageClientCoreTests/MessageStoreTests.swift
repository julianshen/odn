import Foundation
import Testing
@testable import MessageClientCore

@Suite("Message store")
struct MessageStoreTests {
    @Test("Push and sync copies deduplicate and the complete copy wins")
    func deduplicatesMessageCopies() throws {
        let store = try MessageStore(location: .memory)
        let id = UUID()
        let conversationID = UUID()

        try store.ingest(.init(
            id: id,
            conversationID: conversationID,
            senderHandle: "alice",
            body: nil,
            sentAt: Date(timeIntervalSince1970: 100),
            receivedAt: Date(timeIntervalSince1970: 101),
            sequence: 1,
            source: .push
        ))
        try store.ingest(.init(
            id: id,
            conversationID: conversationID,
            senderHandle: "alice",
            body: "Complete body",
            sentAt: Date(timeIntervalSince1970: 100),
            receivedAt: Date(timeIntervalSince1970: 102),
            sequence: 1,
            source: .sync
        ))

        let messages = try store.messages(in: conversationID)
        #expect(messages.count == 1)
        #expect(messages[0].body == "Complete body")
        #expect(messages[0].source == .sync)
    }

    @Test("High watermark only advances through contiguous sequences")
    func advancesOnlyThroughContiguousSequences() throws {
        let store = try MessageStore(location: .memory)
        let conversationID = UUID()

        try store.ingest(message(sequence: 1, conversationID: conversationID))
        try store.ingest(message(sequence: 3, conversationID: conversationID))
        #expect(try store.highWatermark() == 1)

        try store.ingest(message(sequence: 2, conversationID: conversationID))
        #expect(try store.highWatermark() == 3)
    }

    @Test("Conversation summary is updated atomically with ingestion")
    func updatesConversationSummary() throws {
        let store = try MessageStore(location: .memory)
        let conversationID = UUID()

        try store.ingest(message(
            sequence: 1,
            conversationID: conversationID,
            body: "Latest"
        ))

        let conversation = try #require(store.conversations().first)
        #expect(conversation.id == conversationID)
        #expect(conversation.lastMessagePreview == "Latest")
        #expect(conversation.unreadCount == 1)
    }

    @Test("Server conversation bootstrap creates offline summaries without erasing messages")
    func bootstrapsConversation() throws {
        let store = try MessageStore(location: .memory)
        let conversationID = UUID()
        try store.ingest(message(
            sequence: 1,
            conversationID: conversationID,
            body: "Keep me"
        ))

        try store.upsertConversation(
            id: conversationID,
            memberHandles: ["alice", "bob"]
        )

        let conversation = try #require(store.conversations().first)
        #expect(conversation.title == "alice, bob")
        #expect(conversation.lastMessagePreview == "Keep me")
        #expect(conversation.unreadCount == 1)
    }

    private func message(
        sequence: Int64,
        conversationID: UUID,
        body: String = "body"
    ) -> IncomingMessage {
        IncomingMessage(
            id: UUID(),
            conversationID: conversationID,
            senderHandle: "alice",
            body: body,
            sentAt: Date(timeIntervalSince1970: TimeInterval(sequence)),
            receivedAt: Date(timeIntervalSince1970: TimeInterval(sequence)),
            sequence: sequence,
            source: .sync
        )
    }
}
