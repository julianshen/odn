import Foundation
import GRDB
import Shared
import XCTest

private final class ErrorBox: @unchecked Sendable {
    private let lock = NSLock()
    private var storedError: Error?

    func store(_ error: Error) {
        lock.lock()
        storedError = error
        lock.unlock()
    }

    var value: Error? {
        lock.lock()
        defer { lock.unlock() }
        return storedError
    }
}

final class MessageStoreTests: XCTestCase {
    func testAC_9_1_upsertDeduplicates() throws {
        let databaseURL = try temporaryDatabaseURL()
        defer { try? FileManager.default.removeItem(at: databaseURL) }

        let pool = try DatabaseFactory.makeTestDatabase(at: databaseURL)
        let store = MessageStore(database: pool)
        let pushMessage = message(source: .push, body: "push copy")
        let syncMessage = MessageInput(
            messageID: pushMessage.messageID,
            conversationID: pushMessage.conversationID,
            senderHandle: pushMessage.senderHandle,
            body: "sync copy",
            sentAt: pushMessage.sentAt,
            receivedAt: pushMessage.receivedAt,
            seq: pushMessage.seq,
            state: .delivered,
            source: .sync)

        try store.upsertMessage(pushMessage)
        try store.upsertMessage(syncMessage)

        XCTAssertEqual(try store.messageCount(), 1)
        XCTAssertEqual(try store.message(withID: pushMessage.messageID)?.source, .sync)
        XCTAssertEqual(try store.conversation(withID: pushMessage.conversationID)?.unreadCount, 1)
    }

    func testMarkReadUpdatesConversationUnreadCount() throws {
        let databaseURL = try temporaryDatabaseURL()
        defer { try? FileManager.default.removeItem(at: databaseURL) }

        let pool = try DatabaseFactory.makeTestDatabase(at: databaseURL)
        let store = MessageStore(database: pool)
        let unreadMessage = message()
        try store.upsertMessage(unreadMessage)
        try store.markRead(messageID: unreadMessage.messageID)

        XCTAssertEqual(try store.message(withID: unreadMessage.messageID)?.state, .read)
        XCTAssertEqual(try store.conversation(withID: unreadMessage.conversationID)?.unreadCount, 0)
    }

    func testAC_9_2_contiguousSeqStopsAtGap() throws {
        let databaseURL = try temporaryDatabaseURL()
        defer { try? FileManager.default.removeItem(at: databaseURL) }

        let pool = try DatabaseFactory.makeTestDatabase(at: databaseURL)
        let store = MessageStore(database: pool)
        for seq in [7, 1, 5, 3, 2] {
            try store.upsertMessage(message(messageID: "message-\(seq)", seq: Int64(seq)))
        }

        XCTAssertEqual(try store.highestContiguousSeq(), 3)
    }

    func testAC_9_3_walConcurrentAccess() throws {
        let databaseURL = try temporaryDatabaseURL()
        defer { try? FileManager.default.removeItem(at: databaseURL) }

        let appPool = try DatabaseFactory.makeTestDatabase(at: databaseURL)
        let nsePool = try DatabaseFactory.makeTestDatabase(at: databaseURL)
        let readHeld = DispatchSemaphore(value: 0)
        let releaseRead = DispatchSemaphore(value: 0)
        let readCompleted = DispatchSemaphore(value: 0)
        let writeFinished = expectation(description: "pool B write finishes")
        let readError = ErrorBox()
        let writeError = ErrorBox()
        var readReleased = false
        defer {
            if !readReleased {
                releaseRead.signal()
            }
        }

        DispatchQueue.global().async {
            do {
                try appPool.read { db in
                    _ = try Int.fetchOne(db, sql: "SELECT COUNT(*) FROM messages")
                    readHeld.signal()
                    releaseRead.wait()
                }
            } catch {
                readError.store(error)
            }
            readCompleted.signal()
        }

        XCTAssertEqual(readHeld.wait(timeout: .now() + 5), .success)
        DispatchQueue.global().async {
            do {
                try nsePool.write { db in
                    try db.execute(
                        sql: "INSERT OR IGNORE INTO conversations (conversation_id, title) VALUES (?, ?)",
                        arguments: ["concurrent-conversation", "Conversation"])
                }
            } catch {
                writeError.store(error)
            }
            writeFinished.fulfill()
        }

        wait(for: [writeFinished], timeout: 5)
        XCTAssertNil(writeError.value)
        XCTAssertEqual(
            readCompleted.wait(timeout: .now()),
            .timedOut,
            "pool A must still hold its read transaction while pool B writes")

        releaseRead.signal()
        readReleased = true
        XCTAssertEqual(readCompleted.wait(timeout: .now() + 5), .success)
        XCTAssertNil(readError.value)
        XCTAssertEqual(try MessageStore(database: appPool).journalMode(), "wal")
    }

    private func message(
        messageID: String = "message-1",
        seq: Int64 = 1,
        source: MessageSource = .push,
        body: String = "hello") -> MessageInput {
        let timestamp = Date(timeIntervalSince1970: 1_700_000_000 + Double(seq))
        return MessageInput(
            messageID: messageID,
            conversationID: "conversation-1",
            senderHandle: "+15551234567",
            body: body,
            sentAt: timestamp,
            receivedAt: timestamp,
            seq: seq,
            state: .delivered,
            source: source)
    }

    private func temporaryDatabaseURL() throws -> URL {
        let directory = FileManager.default.temporaryDirectory
            .appendingPathComponent("imessage-replica-tests", isDirectory: true)
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
        return directory.appendingPathComponent(UUID().uuidString).appendingPathExtension("sqlite")
    }
}
