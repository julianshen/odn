import Foundation
import GRDB

public enum DatabaseFactory {
    public static let appGroupIdentifier = "group.com.example.imessage-replica"
    private static let databaseFilename = "messages.sqlite"

    public static func makeProductionDatabase() throws -> DatabasePool {
        guard let containerURL = FileManager.default.containerURL(
            forSecurityApplicationGroupIdentifier: appGroupIdentifier) else {
            throw DatabaseFactoryError.appGroupContainerUnavailable(appGroupIdentifier)
        }
        let databaseURL = containerURL.appendingPathComponent(databaseFilename)
        return try makeDatabase(at: databaseURL, applyFileProtection: true)
    }

    public static func makeTestDatabase(at databaseURL: URL) throws -> DatabasePool {
        try makeDatabase(at: databaseURL, applyFileProtection: false)
    }

    private static func makeDatabase(
        at databaseURL: URL,
        applyFileProtection: Bool) throws -> DatabasePool {
        try FileManager.default.createDirectory(
            at: databaseURL.deletingLastPathComponent(),
            withIntermediateDirectories: true)

        var configuration = Configuration()
        configuration.label = "com.example.imessage-replica.database"
        configuration.journalMode = .wal
        configuration.busyMode = .timeout(5)

        let database = try DatabasePool(path: databaseURL.path, configuration: configuration)
        try Schema.migrator().migrate(database)

        if applyFileProtection {
            try protectDatabaseFiles(at: databaseURL)
        }
        return database
    }

    private static func protectDatabaseFiles(at databaseURL: URL) throws {
        let fileManager = FileManager.default
        let protection: [FileAttributeKey: Any] = [
            .protectionKey: FileProtectionType.completeUntilFirstUserAuthentication
        ]
        for url in [
            databaseURL,
            URL(fileURLWithPath: databaseURL.path + "-wal"),
            URL(fileURLWithPath: databaseURL.path + "-shm")
        ] where fileManager.fileExists(atPath: url.path) {
            try fileManager.setAttributes(protection, ofItemAtPath: url.path)
        }
    }
}

public enum DatabaseFactoryError: Error, LocalizedError {
    case appGroupContainerUnavailable(String)

    public var errorDescription: String? {
        switch self {
        case let .appGroupContainerUnavailable(identifier):
            return "App Group container is unavailable: \(identifier)"
        }
    }
}
