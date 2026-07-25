import Foundation
import GRDB
import XCTest

final class DatabaseProtectionTests: XCTestCase {
    func testAC_9_4_protectsDatabaseAndExistingWALFiles() throws {
        let (databaseURL, directoryURL) = try temporaryDatabaseURL()
        defer { try? FileManager.default.removeItem(at: directoryURL) }

        let pool = try DatabaseFactory.makeTestDatabase(
            at: databaseURL,
            applyFileProtection: true)
        try pool.write { db in
            try db.execute(
                sql: "INSERT INTO conversations (conversation_id, title) VALUES (?, ?)",
                arguments: ["conversation-1", "Conversation"])
        }
        _ = try pool.read { db in
            try Int.fetchOne(db, sql: "SELECT COUNT(*) FROM conversations")
        }

        let protection = FileProtectionType.completeUntilFirstUserAuthentication
        let directoryAttributes = try FileManager.default.attributesOfItem(atPath: directoryURL.path)
        XCTAssertEqual(directoryAttributes[.protectionKey] as? FileProtectionType, protection)
        for suffix in ["", "-wal", "-shm"] {
            let fileURL = URL(fileURLWithPath: databaseURL.path + suffix)
            XCTAssertTrue(FileManager.default.fileExists(atPath: fileURL.path))
            let attributes = try FileManager.default.attributesOfItem(atPath: fileURL.path)
            XCTAssertEqual(attributes[.protectionKey] as? FileProtectionType, protection)
        }
    }

    private func temporaryDatabaseURL() throws -> (database: URL, directory: URL) {
        let directory = FileManager.default.temporaryDirectory
            .appendingPathComponent("imessage-replica-protection-tests")
            .appendingPathComponent(UUID().uuidString, isDirectory: true)
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
        return (directory.appendingPathComponent("messages.sqlite"), directory)
    }
}
