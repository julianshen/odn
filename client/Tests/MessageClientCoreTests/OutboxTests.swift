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
}
