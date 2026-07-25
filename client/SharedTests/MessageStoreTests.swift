import Foundation
import GRDB
import Shared
import XCTest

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

    func testAC_9_3_walConcurrentAccess() async throws {
        let databaseURL = try temporaryDatabaseURL()
        defer { try? FileManager.default.removeItem(at: databaseURL) }

        let appPool = try DatabaseFactory.makeTestDatabase(at: databaseURL)
        let nsePool = try DatabaseFactory.makeTestDatabase(at: databaseURL)
        let appStore = MessageStore(database: appPool)
        let nseStore = MessageStore(database: nsePool)
        let writeCount = 60

        try await withThrowingTaskGroup(of: Void.self) { group in
            for index in 0..<writeCount {
                let concurrentMessage = message(
                    messageID: "concurrent-\(index)",
                    seq: Int64(index + 1))
                group.addTask {
                    let targetStore = index.isMultiple(of: 2) ? appStore : nseStore
                    try targetStore.upsertMessage(concurrentMessage)
                }
                group.addTask {
                    let targetStore = index.isMultiple(of: 2) ? nseStore : appStore
                    _ = try targetStore.messageCount()
                }
            }
            try await group.waitForAll()
        }

        XCTAssertEqual(try appStore.messageCount(), writeCount)
        XCTAssertEqual(try nseStore.messageCount(), writeCount)
        XCTAssertEqual(try appStore.journalMode(), "wal")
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
