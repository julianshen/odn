import Foundation
import Testing
@testable import MessageClientCore

struct OutboxTests {
    @Test("Failed send remains retryable with its original idempotency key")
    func retainsFailedMessage() throws {
        let store = try MessageStore(location: .memory)
        let messageID = UUID()
        let conversationID = UUID()
        try store.enqueue(
            id: messageID,
            conversationID: conversationID,
            body: "hello",
            createdAt: Date(timeIntervalSince1970: 100)
        )

        try store.markOutbox(messageID, state: .failed)
        let pending = try #require(store.outbox().first)

        #expect(pending.id == messageID)
        #expect(pending.state == .failed)
        #expect(pending.body == "hello")
    }

    @Test("Sent messages leave the retry queue")
    func removesSentMessage() throws {
        let store = try MessageStore(location: .memory)
        let id = UUID()
        try store.enqueue(id: id, conversationID: UUID(), body: "hello", createdAt: Date())
        try store.markOutbox(id, state: .sent)

        #expect(try store.outbox().isEmpty)
    }

    @Test("Queued messages appear immediately and retain failed state")
    func optimisticMessageState() throws {
        let store = try MessageStore(location: .memory)
        let id = UUID()
        let conversationID = UUID()
        try store.upsertConversation(id: conversationID, memberHandles: ["alice"])

        try store.enqueue(
            id: id,
            conversationID: conversationID,
            body: "offline message",
            createdAt: Date(timeIntervalSince1970: 100)
        )
        #expect(try store.messages(in: conversationID).first?.state == .pending)

        try store.markOutbox(id, state: .failed)
        #expect(try store.messages(in: conversationID).first?.state == .failed)
    }

    @Test("Server delivery reconciles optimistic message without duplication")
    func reconcilesServerCopy() throws {
        let store = try MessageStore(location: .memory)
        let id = UUID()
        let conversationID = UUID()
        try store.enqueue(
            id: id,
            conversationID: conversationID,
            body: "hello",
            createdAt: Date(timeIntervalSince1970: 100)
        )
        try store.ingest(IncomingMessage(
            id: id,
            conversationID: conversationID,
            senderHandle: "me@example.com",
            body: "hello",
            sentAt: Date(timeIntervalSince1970: 100),
            receivedAt: Date(timeIntervalSince1970: 101),
            sequence: 9,
            source: .sync
        ))

        let messages = try store.messages(in: conversationID)
        #expect(messages.count == 1)
        #expect(messages[0].sequence == 9)
        #expect(messages[0].state == .delivered)
    }
}
