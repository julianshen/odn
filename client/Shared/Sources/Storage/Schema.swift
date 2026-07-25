import GRDB

public enum Schema {
    public static func migrator() -> DatabaseMigrator {
        var migrator = DatabaseMigrator()
        migrator.registerMigration("v1") { db in
            try db.execute(sql: """
                CREATE TABLE conversations (
                    conversation_id TEXT PRIMARY KEY NOT NULL,
                    title TEXT NOT NULL,
                    last_message_preview TEXT NOT NULL DEFAULT '',
                    last_activity_at REAL,
                    unread_count INTEGER NOT NULL DEFAULT 0 CHECK (unread_count >= 0)
                );

                CREATE TABLE messages (
                    message_id TEXT PRIMARY KEY NOT NULL,
                    conversation_id TEXT NOT NULL,
                    sender_handle TEXT NOT NULL,
                    body TEXT NOT NULL,
                    sent_at REAL NOT NULL,
                    received_at REAL NOT NULL,
                    seq INTEGER CHECK (seq > 0),
                    state TEXT NOT NULL CHECK (state IN ('delivered', 'read')),
                    source TEXT NOT NULL CHECK (source IN ('push', 'sync')),
                    FOREIGN KEY (conversation_id) REFERENCES conversations(conversation_id)
                );

                CREATE INDEX messages_conversation_activity
                    ON messages (conversation_id, sent_at DESC, seq DESC);
                CREATE UNIQUE INDEX messages_seq ON messages (seq);

                CREATE TABLE sync_state (
                    id INTEGER PRIMARY KEY CHECK (id = 1),
                    device_seq_high INTEGER NOT NULL DEFAULT 0,
                    last_full_sync_at REAL
                );

                CREATE TRIGGER sync_state_singleton_insert
                BEFORE INSERT ON sync_state
                WHEN EXISTS (SELECT 1 FROM sync_state)
                BEGIN
                    SELECT RAISE(ABORT, 'sync_state is a singleton');
                END;

                CREATE TRIGGER sync_state_protect_singleton
                BEFORE DELETE ON sync_state
                WHEN OLD.id = 1
                BEGIN
                    SELECT RAISE(ABORT, 'sync_state row cannot be deleted');
                END;

                INSERT INTO sync_state (id, device_seq_high, last_full_sync_at)
                VALUES (1, 0, NULL);

                CREATE TABLE outbox (
                    message_id TEXT PRIMARY KEY NOT NULL,
                    conversation_id TEXT NOT NULL,
                    body TEXT NOT NULL,
                    created_at REAL NOT NULL,
                    send_state TEXT NOT NULL CHECK (send_state IN ('pending', 'sent', 'failed'))
                );

                CREATE INDEX conversations_activity
                    ON conversations (last_activity_at DESC, conversation_id);
                CREATE INDEX outbox_created_at ON outbox (created_at);
                """)
        }
        return migrator
    }
}
