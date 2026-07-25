import Foundation
import GRDB

public enum DatabaseFactory {
    public static let appGroupIdentifier = "group.com.example.imessage-replica"
    private static let databaseDirectoryName = "Database"
    private static let databaseFilename = "messages.sqlite"

    public static func makeProductionDatabase() throws -> DatabasePool {
        guard let containerURL = FileManager.default.containerURL(
            forSecurityApplicationGroupIdentifier: appGroupIdentifier) else {
            throw DatabaseFactoryError.appGroupContainerUnavailable(appGroupIdentifier)
        }
        let databaseDirectoryURL = containerURL.appendingPathComponent(
            databaseDirectoryName,
            isDirectory: true)
        let databaseURL = databaseDirectoryURL.appendingPathComponent(databaseFilename)
        return try makeDatabase(at: databaseURL, applyFileProtection: true)
    }

    public static func makeTestDatabase(
        at databaseURL: URL,
        applyFileProtection: Bool = false) throws -> DatabasePool {
        try makeDatabase(at: databaseURL, applyFileProtection: applyFileProtection)
    }

    private static func makeDatabase(
        at databaseURL: URL,
        applyFileProtection: Bool) throws -> DatabasePool {
        let databaseDirectoryURL = databaseURL.deletingLastPathComponent()
        try FileManager.default.createDirectory(
            at: databaseDirectoryURL,
            withIntermediateDirectories: true)

        if applyFileProtection {
            try setFileProtection(on: databaseDirectoryURL)
        }

        var configuration = Configuration()
        configuration.label = "com.example.imessage-replica.database"
        configuration.journalMode = .wal
        configuration.busyMode = .timeout(5)

        let database = try DatabasePool(path: databaseURL.path, configuration: configuration)
        try ensureWAL(database)
        try Schema.migrator().migrate(database)

        if applyFileProtection {
            try protectExistingDatabaseFiles(at: databaseURL)
        }
        return database
    }

    private static func ensureWAL(_ database: DatabasePool) throws {
        let journalMode = try database.read { db in
            try String.fetchOne(db, sql: "PRAGMA journal_mode")
        }
        guard journalMode?.lowercased() == "wal" else {
            throw DatabaseFactoryError.walModeUnavailable(journalMode)
        }
    }

    private static func setFileProtection(on url: URL) throws {
        try FileManager.default.setAttributes(
            [.protectionKey: FileProtectionType.completeUntilFirstUserAuthentication],
            ofItemAtPath: url.path)
    }

    private static func protectExistingDatabaseFiles(at databaseURL: URL) throws {
        let fileManager = FileManager.default
        // The directory protection is inherited by WAL sidecars created or recreated later.
        for url in [
            databaseURL,
            URL(fileURLWithPath: databaseURL.path + "-wal"),
            URL(fileURLWithPath: databaseURL.path + "-shm")
        ] where fileManager.fileExists(atPath: url.path) {
            try setFileProtection(on: url)
        }
    }
}

public enum DatabaseFactoryError: Error, LocalizedError {
    case appGroupContainerUnavailable(String)
    case walModeUnavailable(String?)

    public var errorDescription: String? {
        switch self {
        case let .appGroupContainerUnavailable(identifier):
            return "App Group container is unavailable: \(identifier)"
        case let .walModeUnavailable(mode):
            return "Database is not using WAL journal mode: \(mode ?? "unknown")"
        }
    }
}
