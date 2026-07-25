import Foundation
import SQLite3

public enum StoreLocation: Sendable {
    case memory
    case file(URL)
}

public enum MessageStoreError: Error {
    case open(String)
    case sqlite(String)
    case invalidRow
}

public final class MessageStore: @unchecked Sendable {
    private let database: OpaquePointer
    private let lock = NSLock()

    public init(location: StoreLocation) throws {
        let path: String
        switch location {
        case .memory:
            path = ":memory:"
        case .file(let url):
            try FileManager.default.createDirectory(
                at: url.deletingLastPathComponent(),
                withIntermediateDirectories: true
            )
            path = url.path
        }

        var handle: OpaquePointer?
        guard sqlite3_open_v2(
            path,
            &handle,
            SQLITE_OPEN_CREATE | SQLITE_OPEN_READWRITE | SQLITE_OPEN_FULLMUTEX,
            nil
        ) == SQLITE_OK, let handle else {
            throw MessageStoreError.open("Unable to open SQLite database")
        }
        database = handle

        do {
            try execute("PRAGMA journal_mode = WAL")
            try execute("PRAGMA foreign_keys = ON")
            try migrate()
            if case .file(let url) = location {
                try protectSQLiteFiles(at: url)
            }
        } catch {
            sqlite3_close(handle)
            throw error
        }
    }

    deinit {
        sqlite3_close(database)
    }

    public func ingest(_ message: IncomingMessage) throws {
        try synchronized {
            try execute("BEGIN IMMEDIATE")
            do {
                let existingBody: String? = try scalarText(
                    "SELECT body FROM messages WHERE message_id = ?",
                    binds: [.text(message.id.uuidString)]
                )
                let body = message.body ?? existingBody ?? ""
                let source = message.body == nil && existingBody != nil
                    ? MessageSource.push
                    : message.source

                try execute(
                    """
                    INSERT INTO messages
                      (message_id, conversation_id, sender_handle, body, sent_at,
                       received_at, seq, state, source)
                    VALUES (?, ?, ?, ?, ?, ?, ?, 'delivered', ?)
                    ON CONFLICT(message_id) DO UPDATE SET
                      body = CASE WHEN excluded.body = '' THEN messages.body ELSE excluded.body END,
                      sender_handle = excluded.sender_handle,
                      received_at = MAX(messages.received_at, excluded.received_at),
                      seq = CASE WHEN excluded.seq > 0 THEN excluded.seq ELSE messages.seq END,
                      state = CASE WHEN messages.state = 'read' THEN 'read' ELSE 'delivered' END,
                      source = CASE WHEN excluded.body = '' THEN messages.source ELSE excluded.source END
                    """,
                    binds: [
                        .text(message.id.uuidString),
                        .text(message.conversationID.uuidString),
                        .text(message.senderHandle),
                        .text(body),
                        .double(message.sentAt.timeIntervalSince1970),
                        .double(message.receivedAt.timeIntervalSince1970),
                        .integer(message.sequence),
                        .text(source.rawValue),
                    ]
                )

                let inserted = sqlite3_changes(database) > 0 && existingBody == nil
                try execute(
                    """
                    INSERT INTO conversations
                      (conversation_id, title, last_message_preview, last_activity_at, unread_count)
                    VALUES (?, ?, ?, ?, ?)
                    ON CONFLICT(conversation_id) DO UPDATE SET
                      last_message_preview = CASE
                        WHEN excluded.last_activity_at >= conversations.last_activity_at
                        THEN excluded.last_message_preview ELSE conversations.last_message_preview END,
                      last_activity_at = MAX(conversations.last_activity_at, excluded.last_activity_at),
                      unread_count = conversations.unread_count + excluded.unread_count
                    """,
                    binds: [
                        .text(message.conversationID.uuidString),
                        .text(message.senderHandle),
                        .text(body),
                        .double(message.sentAt.timeIntervalSince1970),
                        .integer(inserted ? 1 : 0),
                    ]
                )
                try recomputeHighWatermark()
                try execute("COMMIT")
            } catch {
                try? execute("ROLLBACK")
                throw error
            }
        }
    }

    public func messages(in conversationID: UUID) throws -> [StoredMessage] {
        try synchronized {
            try query(
                """
                SELECT message_id, conversation_id, sender_handle, body, sent_at,
                       received_at, seq, state, source
                FROM messages WHERE conversation_id = ?
                ORDER BY sent_at ASC, seq ASC
                """,
                binds: [.text(conversationID.uuidString)]
            ) { statement in
                guard
                    let id = UUID(uuidString: columnText(statement, 0)),
                    let conversationID = UUID(uuidString: columnText(statement, 1)),
                    let state = MessageState(rawValue: columnText(statement, 7)),
                    let source = MessageSource(rawValue: columnText(statement, 8))
                else { throw MessageStoreError.invalidRow }
                return StoredMessage(
                    id: id,
                    conversationID: conversationID,
                    senderHandle: columnText(statement, 2),
                    body: columnText(statement, 3),
                    sentAt: Date(timeIntervalSince1970: sqlite3_column_double(statement, 4)),
                    receivedAt: Date(timeIntervalSince1970: sqlite3_column_double(statement, 5)),
                    sequence: sqlite3_column_int64(statement, 6),
                    state: state,
                    source: source
                )
            }
        }
    }

    public func conversations() throws -> [ConversationSummary] {
        try synchronized {
            try query(
                """
                SELECT conversation_id, title, last_message_preview, last_activity_at, unread_count
                FROM conversations ORDER BY last_activity_at DESC
                """
            ) { statement in
                guard let id = UUID(uuidString: columnText(statement, 0)) else {
                    throw MessageStoreError.invalidRow
                }
                return ConversationSummary(
                    id: id,
                    title: columnText(statement, 1),
                    lastMessagePreview: columnText(statement, 2),
                    lastActivityAt: Date(timeIntervalSince1970: sqlite3_column_double(statement, 3)),
                    unreadCount: Int(sqlite3_column_int64(statement, 4))
                )
            }
        }
    }

    public func upsertConversation(id: UUID, memberHandles: [String]) throws {
        let title = memberHandles.sorted().joined(separator: ", ")
        try synchronized {
            try execute(
                """
                INSERT INTO conversations
                  (conversation_id, title, last_message_preview, last_activity_at, unread_count)
                VALUES (?, ?, '', 0, 0)
                ON CONFLICT(conversation_id) DO UPDATE SET title = excluded.title
                """,
                binds: [.text(id.uuidString), .text(title)]
            )
        }
    }

    public func setTone(_ filename: String?, for conversationID: UUID) throws {
        try synchronized {
            try execute(
                "UPDATE conversations SET tone_name = ? WHERE conversation_id = ?",
                binds: [
                    filename.map(Bind.text) ?? .null,
                    .text(conversationID.uuidString),
                ]
            )
        }
    }

    public func tone(for conversationID: UUID) throws -> String? {
        try synchronized {
            try scalarText(
                "SELECT tone_name FROM conversations WHERE conversation_id = ?",
                binds: [.text(conversationID.uuidString)]
            )
        }
    }

    public func markRead(conversationID: UUID) throws {
        try synchronized {
            try execute("BEGIN IMMEDIATE")
            do {
                try execute(
                    "UPDATE messages SET state = 'read' WHERE conversation_id = ?",
                    binds: [.text(conversationID.uuidString)]
                )
                try execute(
                    "UPDATE conversations SET unread_count = 0 WHERE conversation_id = ?",
                    binds: [.text(conversationID.uuidString)]
                )
                try execute("COMMIT")
            } catch {
                try? execute("ROLLBACK")
                throw error
            }
        }
    }

    public func resetAccountData() throws {
        try synchronized {
            try execute("BEGIN IMMEDIATE")
            do {
                try execute("DELETE FROM outbox")
                try execute("DELETE FROM messages")
                try execute("DELETE FROM conversations")
                try execute(
                    "UPDATE sync_state SET device_seq_high = 0, last_full_sync_at = NULL WHERE singleton = 1"
                )
                try execute("COMMIT")
            } catch {
                try? execute("ROLLBACK")
                throw error
            }
        }
    }

    public func highWatermark() throws -> Int64 {
        try synchronized {
            try scalarInt("SELECT device_seq_high FROM sync_state WHERE singleton = 1") ?? 0
        }
    }

    public func enqueue(
        id: UUID,
        conversationID: UUID,
        body: String,
        createdAt: Date
    ) throws {
        try synchronized {
            try execute("BEGIN IMMEDIATE")
            do {
                let common: [Bind] = [
                    .text(id.uuidString),
                    .text(conversationID.uuidString),
                    .text(body),
                    .double(createdAt.timeIntervalSince1970),
                ]
                try execute(
                    """
                    INSERT OR IGNORE INTO outbox
                      (message_id, conversation_id, body, created_at, send_state)
                    VALUES (?, ?, ?, ?, 'pending')
                    """,
                    binds: common
                )
                try execute(
                    """
                    INSERT OR IGNORE INTO messages
                      (message_id, conversation_id, sender_handle, body, sent_at,
                       received_at, seq, state, source)
                    VALUES (?, ?, 'You', ?, ?, ?, 0, 'pending', 'outbox')
                    """,
                    binds: [
                        .text(id.uuidString),
                        .text(conversationID.uuidString),
                        .text(body),
                        .double(createdAt.timeIntervalSince1970),
                        .double(createdAt.timeIntervalSince1970),
                    ]
                )
                try execute(
                    """
                    UPDATE conversations
                    SET last_message_preview = ?, last_activity_at = MAX(last_activity_at, ?)
                    WHERE conversation_id = ?
                    """,
                    binds: [
                        .text(body),
                        .double(createdAt.timeIntervalSince1970),
                        .text(conversationID.uuidString),
                    ]
                )
                try execute("COMMIT")
            } catch {
                try? execute("ROLLBACK")
                throw error
            }
        }
    }

    public func markOutbox(_ id: UUID, state: OutboxState) throws {
        try synchronized {
            if state == .sent {
                try execute(
                    "UPDATE messages SET state = 'delivered' WHERE message_id = ?",
                    binds: [.text(id.uuidString)]
                )
                try execute(
                    "DELETE FROM outbox WHERE message_id = ?",
                    binds: [.text(id.uuidString)]
                )
            } else {
                try execute(
                    "UPDATE outbox SET send_state = ? WHERE message_id = ?",
                    binds: [.text(state.rawValue), .text(id.uuidString)]
                )
                try execute(
                    "UPDATE messages SET state = ? WHERE message_id = ?",
                    binds: [.text(state.rawValue), .text(id.uuidString)]
                )
            }
        }
    }

    public func outbox() throws -> [OutboxMessage] {
        try synchronized {
            try query(
                """
                SELECT message_id, conversation_id, body, created_at, send_state
                FROM outbox ORDER BY created_at ASC
                """
            ) { statement in
                guard
                    let id = UUID(uuidString: columnText(statement, 0)),
                    let conversationID = UUID(uuidString: columnText(statement, 1)),
                    let state = OutboxState(rawValue: columnText(statement, 4))
                else { throw MessageStoreError.invalidRow }
                return OutboxMessage(
                    id: id,
                    conversationID: conversationID,
                    body: columnText(statement, 2),
                    createdAt: Date(timeIntervalSince1970: sqlite3_column_double(statement, 3)),
                    state: state
                )
            }
        }
    }

    private func migrate() throws {
        try execute(
            """
            CREATE TABLE IF NOT EXISTS conversations (
              conversation_id TEXT PRIMARY KEY,
              title TEXT NOT NULL,
              last_message_preview TEXT NOT NULL DEFAULT '',
              last_activity_at REAL NOT NULL DEFAULT 0,
              unread_count INTEGER NOT NULL DEFAULT 0,
              tone_name TEXT
            );
            CREATE TABLE IF NOT EXISTS messages (
              message_id TEXT PRIMARY KEY,
              conversation_id TEXT NOT NULL,
              sender_handle TEXT NOT NULL,
              body TEXT NOT NULL,
              sent_at REAL NOT NULL,
              received_at REAL NOT NULL,
              seq INTEGER NOT NULL,
              state TEXT NOT NULL,
              source TEXT NOT NULL
            );
            CREATE UNIQUE INDEX IF NOT EXISTS messages_seq ON messages(seq) WHERE seq > 0;
            CREATE TABLE IF NOT EXISTS sync_state (
              singleton INTEGER PRIMARY KEY CHECK(singleton = 1),
              device_seq_high INTEGER NOT NULL DEFAULT 0,
              last_full_sync_at REAL
            );
            INSERT OR IGNORE INTO sync_state(singleton, device_seq_high) VALUES (1, 0);
            CREATE TABLE IF NOT EXISTS outbox (
              message_id TEXT PRIMARY KEY,
              conversation_id TEXT NOT NULL,
              body TEXT NOT NULL,
              created_at REAL NOT NULL,
              send_state TEXT NOT NULL
            );
            """
        )
        let hasToneColumn = try scalarInt(
            "SELECT COUNT(*) FROM pragma_table_info('conversations') WHERE name = 'tone_name'"
        ) ?? 0
        if hasToneColumn == 0 {
            try execute("ALTER TABLE conversations ADD COLUMN tone_name TEXT")
        }
    }

    private func recomputeHighWatermark() throws {
        let current = try scalarInt(
            "SELECT device_seq_high FROM sync_state WHERE singleton = 1"
        ) ?? 0
        var next = current
        while try scalarInt("SELECT 1 FROM messages WHERE seq = ?", binds: [.integer(next + 1)]) != nil {
            next += 1
        }
        if next != current {
            try execute(
                "UPDATE sync_state SET device_seq_high = ? WHERE singleton = 1",
                binds: [.integer(next)]
            )
        }
    }

    private func synchronized<T>(_ operation: () throws -> T) throws -> T {
        lock.lock()
        defer { lock.unlock() }
        return try operation()
    }

    private enum Bind {
        case text(String)
        case integer(Int64)
        case double(Double)
        case null
    }

    private func execute(_ sql: String, binds: [Bind] = []) throws {
        if binds.isEmpty {
            guard sqlite3_exec(database, sql, nil, nil, nil) == SQLITE_OK else {
                throw sqliteError()
            }
            return
        }

        var statement: OpaquePointer?
        guard sqlite3_prepare_v2(database, sql, -1, &statement, nil) == SQLITE_OK,
              let statement else { throw sqliteError() }
        defer { sqlite3_finalize(statement) }
        try bind(binds, to: statement)
        guard sqlite3_step(statement) == SQLITE_DONE else { throw sqliteError() }
    }

    private func query<T>(
        _ sql: String,
        binds: [Bind] = [],
        map: (OpaquePointer) throws -> T
    ) throws -> [T] {
        var statement: OpaquePointer?
        guard sqlite3_prepare_v2(database, sql, -1, &statement, nil) == SQLITE_OK,
              let statement else { throw sqliteError() }
        defer { sqlite3_finalize(statement) }
        try bind(binds, to: statement)
        var rows: [T] = []
        while sqlite3_step(statement) == SQLITE_ROW {
            try rows.append(map(statement))
        }
        return rows
    }

    private func scalarText(_ sql: String, binds: [Bind] = []) throws -> String? {
        let values: [String?] = try query(sql, binds: binds) { statement in
            guard sqlite3_column_type(statement, 0) != SQLITE_NULL else {
                return nil
            }
            return columnText(statement, 0)
        }
        return values.first ?? nil
    }

    private func scalarInt(_ sql: String, binds: [Bind] = []) throws -> Int64? {
        try query(sql, binds: binds) { sqlite3_column_int64($0, 0) }.first
    }

    private func bind(_ values: [Bind], to statement: OpaquePointer) throws {
        for (offset, value) in values.enumerated() {
            let index = Int32(offset + 1)
            let result: Int32
            switch value {
            case .text(let value):
                result = sqlite3_bind_text(statement, index, value, -1, SQLITE_TRANSIENT)
            case .integer(let value):
                result = sqlite3_bind_int64(statement, index, value)
            case .double(let value):
                result = sqlite3_bind_double(statement, index, value)
            case .null:
                result = sqlite3_bind_null(statement, index)
            }
            guard result == SQLITE_OK else { throw sqliteError() }
        }
    }

    private func columnText(_ statement: OpaquePointer, _ index: Int32) -> String {
        guard let value = sqlite3_column_text(statement, index) else { return "" }
        return String(cString: value)
    }

    private func sqliteError() -> MessageStoreError {
        MessageStoreError.sqlite(String(cString: sqlite3_errmsg(database)))
    }

    private func protectSQLiteFiles(at databaseURL: URL) throws {
        #if os(iOS)
        let fileManager = FileManager.default
        let paths = [
            databaseURL.path,
            databaseURL.path + "-wal",
            databaseURL.path + "-shm",
        ]
        for path in paths where fileManager.fileExists(atPath: path) {
            try fileManager.setAttributes(
                [.protectionKey: FileProtectionType.completeUntilFirstUserAuthentication],
                ofItemAtPath: path
            )
        }
        #endif
    }
}

private let SQLITE_TRANSIENT = unsafeBitCast(-1, to: sqlite3_destructor_type.self)
