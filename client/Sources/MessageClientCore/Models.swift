import Foundation

public enum MessageSource: String, Codable, Sendable {
    case push
    case sync
    case outbox
}

public enum MessageState: String, Codable, Sendable {
    case pending
    case delivered
    case read
    case failed
}

public struct IncomingMessage: Identifiable, Equatable, Sendable {
    public let id: UUID
    public let conversationID: UUID
    public let senderHandle: String
    public let body: String?
    public let sentAt: Date
    public let receivedAt: Date
    public let sequence: Int64
    public let source: MessageSource

    public init(
        id: UUID,
        conversationID: UUID,
        senderHandle: String,
        body: String?,
        sentAt: Date,
        receivedAt: Date,
        sequence: Int64,
        source: MessageSource
    ) {
        self.id = id
        self.conversationID = conversationID
        self.senderHandle = senderHandle
        self.body = body
        self.sentAt = sentAt
        self.receivedAt = receivedAt
        self.sequence = sequence
        self.source = source
    }
}

public struct StoredMessage: Identifiable, Equatable, Sendable {
    public let id: UUID
    public let conversationID: UUID
    public let senderHandle: String
    public let body: String
    public let sentAt: Date
    public let receivedAt: Date
    public let sequence: Int64
    public let state: MessageState
    public let source: MessageSource
}

public struct ConversationSummary: Identifiable, Equatable, Sendable {
    public let id: UUID
    public let title: String
    public let lastMessagePreview: String
    public let lastActivityAt: Date
    public let unreadCount: Int
}

public enum OutboxState: String, Codable, Sendable {
    case pending
    case failed
    case sent
}

public struct OutboxMessage: Identifiable, Equatable, Sendable {
    public let id: UUID
    public let conversationID: UUID
    public let body: String
    public let createdAt: Date
    public let state: OutboxState
}
