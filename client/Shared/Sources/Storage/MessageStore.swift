import Foundation
import GRDB

public enum MessageState: String, Sendable, Equatable {
    case delivered
    case read
}

public enum MessageSource: String, Sendable, Equatable {
    case push
    case sync
}

public struct MessageInput: Sendable, Equatable {
    public let messageID: String
    public let conversationID: String
    public let senderHandle: String
    public let body: String
    public let sentAt: Date
    public let receivedAt: Date
    public let seq: Int64?
    public let state: MessageState
    public let source: MessageSource

    public init(
        messageID: String,
        conversationID: String,
        senderHandle: String,
        body: String,
        sentAt: Date,
        receivedAt: Date,
        seq: Int64?,
        state: MessageState,
        source: MessageSource) {
        self.messageID = messageID
        self.conversationID = conversationID
        self.senderHandle = senderHandle
        self.body = body
        self.sentAt = sentAt
        self.receivedAt = receivedAt
        self.seq = seq
        self.state = state
        self.source = source
    }
}

public struct StoredMessage: Sendable, Equatable {
    public let messageID: String
    public let conversationID: String
    public let senderHandle: String
    public let body: String
    public let sentAt: Date
    public let receivedAt: Date
    public let seq: Int64?
    public let state: MessageState
    public let source: MessageSource
}

public struct StoredConversation: Sendable, Equatable {
    public let conversationID: String
    public let title: String
    public let lastMessagePreview: String
    public let lastActivityAt: Date?
    public let unreadCount: Int
}

public final class MessageStore: @unchecked Sendable {
    private let database: DatabasePool

    public init(database: DatabasePool) {
        self.database = database
    }

    public func upsertMessage(_ message: MessageInput) throws {
        try database.write { db in
            let previousConversationID = try String.fetchOne(
                db,
                sql: "SELECT conversation_id FROM messages WHERE message_id = ?",
                arguments: [message.messageID])

            try db.execute(
                sql: """
                    INSERT OR IGNORE INTO conversations
                        (conversation_id, title, last_message_preview, last_activity_at, unread_count)
                    VALUES (?, ?, '', NULL, 0)
                    """,
                arguments: [message.conversationID, message.conversationID])

            try db.execute(
                sql: """
                    INSERT INTO messages
                        (message_id, conversation_id, sender_handle, body, sent_at, received_at, seq, state, source)
                    VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)
                    ON CONFLICT(message_id) DO UPDATE SET
                        conversation_id = excluded.conversation_id,
                        sender_handle = excluded.sender_handle,
                        body = excluded.body,
                        sent_at = excluded.sent_at,
                        received_at = excluded.received_at,
                        seq = COALESCE(excluded.seq, messages.seq),
                        state = CASE
                            WHEN messages.state = 'read' THEN 'read'
                            ELSE excluded.state
                        END,
                        source = excluded.source
                    """,
                arguments: [
                    message.messageID,
                    message.conversationID,
                    message.senderHandle,
                    message.body,
                    message.sentAt.timeIntervalSince1970,
                    message.receivedAt.timeIntervalSince1970,
                    message.seq,
                    message.state.rawValue,
                    message.source.rawValue
                ])

            if let previousConversationID, previousConversationID != message.conversationID {
                try refreshConversation(previousConversationID, in: db)
            }
            try refreshConversation(message.conversationID, in: db)
        }
    }

    public func highestContiguousSeq() throws -> Int64 {
        try database.read { db in
            let sequences = try Int64.fetchAll(
                db,
                sql: "SELECT DISTINCT seq FROM messages WHERE seq IS NOT NULL AND seq > 0 ORDER BY seq ASC")
            var expected: Int64 = 1
            for sequence in sequences {
                if sequence < expected {
                    continue
                }
                if sequence != expected {
                    break
                }
                expected += 1
            }
            return expected - 1
        }
    }

    public func markRead(messageID: String) throws {
        try database.write { db in
            guard let conversationID = try String.fetchOne(
                db,
                sql: "SELECT conversation_id FROM messages WHERE message_id = ?",
                arguments: [messageID]) else {
                return
            }
            try db.execute(
                sql: "UPDATE messages SET state = 'read' WHERE message_id = ?",
                arguments: [messageID])
            try refreshConversation(conversationID, in: db)
        }
    }

    public func messageCount() throws -> Int {
        try database.read { db in
            try Int.fetchOne(db, sql: "SELECT COUNT(*) FROM messages") ?? 0
        }
    }

    public func message(withID messageID: String) throws -> StoredMessage? {
        try database.read { db in
            guard let row = try Row.fetchOne(
                db,
                sql: "SELECT * FROM messages WHERE message_id = ?",
                arguments: [messageID]) else {
                return nil
            }
            return decodeMessage(row)
        }
    }

    public func conversation(withID conversationID: String) throws -> StoredConversation? {
        try database.read { db in
            guard let row = try Row.fetchOne(
                db,
                sql: "SELECT * FROM conversations WHERE conversation_id = ?",
                arguments: [conversationID]) else {
                return nil
            }
            return decodeConversation(row)
        }
    }

    public func journalMode() throws -> String {
        try database.read { db in
            try String.fetchOne(db, sql: "PRAGMA journal_mode") ?? ""
        }
    }

    private func refreshConversation(_ conversationID: String, in db: Database) throws {
        guard let latest = try Row.fetchOne(
            db,
            sql: """
                SELECT body, sent_at
                FROM messages
                WHERE conversation_id = ?
                ORDER BY sent_at DESC, COALESCE(seq, -1) DESC, message_id DESC
                LIMIT 1
                """,
            arguments: [conversationID]) else {
            try db.execute(
                sql: """
                    UPDATE conversations
                    SET last_message_preview = '', last_activity_at = NULL, unread_count = 0
                    WHERE conversation_id = ?
                    """,
                arguments: [conversationID])
            return
        }
        let unreadCount = try Int.fetchOne(
            db,
            sql: "SELECT COUNT(*) FROM messages WHERE conversation_id = ? AND state = 'delivered'",
            arguments: [conversationID]) ?? 0
        let preview: String = latest["body"]
        let activity: Double = latest["sent_at"]
        try db.execute(
            sql: """
                UPDATE conversations
                SET last_message_preview = ?, last_activity_at = ?, unread_count = ?
                WHERE conversation_id = ?
                """,
            arguments: [preview, activity, unreadCount, conversationID])
    }

    private func decodeMessage(_ row: Row) -> StoredMessage {
        let state: String = row["state"]
        let source: String = row["source"]
        let sentAt: Double = row["sent_at"]
        let receivedAt: Double = row["received_at"]
        let seq: Int64? = row["seq"]
        return StoredMessage(
            messageID: row["message_id"],
            conversationID: row["conversation_id"],
            senderHandle: row["sender_handle"],
            body: row["body"],
            sentAt: Date(timeIntervalSince1970: sentAt),
            receivedAt: Date(timeIntervalSince1970: receivedAt),
            seq: seq,
            state: MessageState(rawValue: state)!,
            source: MessageSource(rawValue: source)!)
    }

    private func decodeConversation(_ row: Row) -> StoredConversation {
        let activity: Double? = row["last_activity_at"]
        return StoredConversation(
            conversationID: row["conversation_id"],
            title: row["title"],
            lastMessagePreview: row["last_message_preview"],
            lastActivityAt: activity.map { Date(timeIntervalSince1970: $0) },
            unreadCount: row["unread_count"])
    }
}
