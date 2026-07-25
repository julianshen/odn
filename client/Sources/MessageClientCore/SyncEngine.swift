import Foundation

public actor SyncEngine {
    private let store: MessageStore
    private let api: any MessagingAPI
    private let pageSize: Int

    public init(
        store: MessageStore,
        api: any MessagingAPI,
        pageSize: Int = 100
    ) {
        self.store = store
        self.api = api
        self.pageSize = pageSize
    }

    public func synchronize(token: String, deviceID: UUID) async throws {
        var cursor = try store.highWatermark()
        while true {
            let messages = try await api.sync(
                token: token,
                deviceID: deviceID,
                since: cursor,
                limit: pageSize
            )
            for message in messages {
                try store.ingest(message)
            }
            let next = try store.highWatermark()
            guard messages.count == pageSize, next > cursor else { break }
            cursor = next
        }

        let highWatermark = try store.highWatermark()
        try await api.acknowledge(
            token: token,
            deviceID: deviceID,
            sequence: highWatermark
        )
    }

    public func flushOutbox(token: String) async {
        guard let messages = try? store.outbox() else { return }
        for message in messages {
            do {
                try await api.send(token: token, message: message)
                try store.markOutbox(message.id, state: .sent)
            } catch {
                try? store.markOutbox(message.id, state: .failed)
            }
        }
    }
}
