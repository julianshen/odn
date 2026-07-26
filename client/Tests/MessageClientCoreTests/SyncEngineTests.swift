import Foundation
import Testing
@testable import MessageClientCore

struct SyncEngineTests {
    @Test("Sync ingests pages, closes gaps, and acknowledges the contiguous watermark")
    func closesGapsAndAcknowledges() async throws {
        let store = try MessageStore(location: .memory)
        let conversationID = UUID()
        try store.ingest(incoming(sequence: 2, conversationID: conversationID))
        let api = FakeMessagingAPI(syncMessages: [
            incoming(sequence: 1, conversationID: conversationID),
            incoming(sequence: 3, conversationID: conversationID),
        ])
        let deviceID = UUID()
        let engine = SyncEngine(store: store, api: api)

        try await engine.synchronize(token: "token", deviceID: deviceID)

        #expect(try store.highWatermark() == 3)
        #expect(await api.acknowledgements == [3])
    }

    private func incoming(sequence: Int64, conversationID: UUID) -> IncomingMessage {
        IncomingMessage(
            id: UUID(),
            conversationID: conversationID,
            senderHandle: "alice",
            body: "\(sequence)",
            sentAt: Date(timeIntervalSince1970: TimeInterval(sequence)),
            receivedAt: Date(timeIntervalSince1970: TimeInterval(sequence)),
            sequence: sequence,
            source: .sync
        )
    }
}

private actor FakeMessagingAPI: MessagingAPI {
    let syncMessages: [IncomingMessage]
    var acknowledgements: [Int64] = []

    init(syncMessages: [IncomingMessage]) {
        self.syncMessages = syncMessages
    }

    func sync(token: String, deviceID: UUID, since: Int64, limit: Int) async throws -> [IncomingMessage] {
        syncMessages.filter { $0.sequence > since }
    }

    func acknowledge(token: String, deviceID: UUID, sequence: Int64) async throws {
        acknowledgements.append(sequence)
    }

    func send(token: String, message: OutboxMessage) async throws {}
}
