import Foundation
import GRDB
import Shared
import XCTest

final class DatabaseTests: XCTestCase {
    func testAC_9_5_schemaInvariantsAndMigrationAreIdempotent() throws {
        let (databaseURL, directoryURL) = try temporaryDatabaseURL()
        defer { try? FileManager.default.removeItem(at: directoryURL) }

        let pool = try DatabaseFactory.makeTestDatabase(at: databaseURL)
        let migrator = Schema.migrator()
        try migrator.migrate(pool)
        try migrator.migrate(pool)

        XCTAssertEqual(
            try pool.read { db in try Int.fetchOne(db, sql: "SELECT id FROM sync_state") },
            1)
        XCTAssertThrowsError(try pool.write { db in
            try db.execute(sql: "DELETE FROM sync_state WHERE id = 1")
        })
        XCTAssertThrowsError(try pool.write { db in
            try db.execute(
                sql: "INSERT INTO sync_state (id, device_seq_high) VALUES (2, 0)")
        })

        try pool.write { db in
            try db.execute(
                sql: "INSERT INTO conversations (conversation_id, title) VALUES (?, ?)",
                arguments: ["conversation-1", "Conversation"])
        }
        XCTAssertThrowsError(try pool.write { db in
            try insertMessage(seq: 0, id: "message-zero", in: db)
        })
        try pool.write { db in
            try insertMessage(seq: 1, id: "message-one", in: db)
        }
        XCTAssertThrowsError(try pool.write { db in
            try insertMessage(seq: 1, id: "message-duplicate", in: db)
        })
    }

    private func insertMessage(seq: Int64, id: String, in db: Database) throws {
        try db.execute(
            sql: """
                INSERT INTO messages (
                    message_id, conversation_id, sender_handle, body,
                    sent_at, received_at, seq, state, source)
                VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)
                """,
            arguments: [
                id,
                "conversation-1",
                "+15551234567",
                "hello",
                1_700_000_000,
                1_700_000_000,
                seq,
                "delivered",
                "push"
            ])
    }

    private func temporaryDatabaseURL() throws -> (database: URL, directory: URL) {
        let directory = FileManager.default.temporaryDirectory
            .appendingPathComponent("imessage-replica-tests")
            .appendingPathComponent(UUID().uuidString, isDirectory: true)
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
        return (directory.appendingPathComponent("messages.sqlite"), directory)
    }
}
