import Foundation

public enum ClientEnvironment {
    public static let appGroup = "group.com.example.MessageReplica"
    public static var keychainAccessGroup: String? {
        Bundle.main.object(forInfoDictionaryKey: "KeychainAccessGroup") as? String
    }

    public static func databaseURL(
        fileManager: FileManager = .default
    ) throws -> URL {
        let container = try containerURL(fileManager: fileManager)
        let url = container.appending(path: "Library/Messages.sqlite")
        try fileManager.createDirectory(
            at: url.deletingLastPathComponent(),
            withIntermediateDirectories: true
        )
        return url
    }

    public static func containerURL(
        fileManager: FileManager = .default
    ) throws -> URL {
        #if os(iOS)
        guard let container = fileManager.containerURL(
            forSecurityApplicationGroupIdentifier: appGroup
        ) else {
            throw MessageStoreError.open("App Group container is unavailable")
        }
        #else
        let container = fileManager.temporaryDirectory
            .appending(path: "MessageReplica", directoryHint: .isDirectory)
        #endif
        return container
    }
}
