import AVFoundation
import Foundation

public enum TonePolicy {
    public static let maximumDuration: TimeInterval = 30
    private static let supportedExtensions: Set<String> = ["caf", "aif", "wav"]

    public static func isSupported(fileExtension: String) -> Bool {
        supportedExtensions.contains(fileExtension.lowercased())
    }

    public static func isValid(duration: TimeInterval) -> Bool {
        duration > 0 && duration <= maximumDuration
    }
}

public enum ToneImportError: LocalizedError, Equatable {
    case unsupportedFormat
    case durationExceedsLimit
    case invalidDuration

    public var errorDescription: String? {
        switch self {
        case .unsupportedFormat:
            "Choose a CAF, AIF, or WAV notification sound."
        case .durationExceedsLimit:
            "Notification sounds must be 30 seconds or shorter."
        case .invalidDuration:
            "The selected audio file has no playable duration."
        }
    }
}

public actor ToneManager {
    private let soundsDirectory: URL
    private let fileManager: FileManager

    public init(containerURL: URL, fileManager: FileManager = .default) throws {
        self.fileManager = fileManager
        soundsDirectory = containerURL.appending(
            path: "Library/Sounds",
            directoryHint: .isDirectory
        )
        try fileManager.createDirectory(
            at: soundsDirectory,
            withIntermediateDirectories: true
        )
    }

    public func importTone(from source: URL) async throws -> String {
        guard TonePolicy.isSupported(fileExtension: source.pathExtension) else {
            throw ToneImportError.unsupportedFormat
        }
        let duration = try await AVURLAsset(url: source).load(.duration).seconds
        guard duration.isFinite, duration > 0 else {
            throw ToneImportError.invalidDuration
        }
        guard TonePolicy.isValid(duration: duration) else {
            throw ToneImportError.durationExceedsLimit
        }

        let filename = "\(UUID().uuidString).\(source.pathExtension.lowercased())"
        let destination = soundsDirectory.appending(path: filename)
        try fileManager.copyItem(at: source, to: destination)
        #if os(iOS)
        try fileManager.setAttributes(
            [.protectionKey: FileProtectionType.completeUntilFirstUserAuthentication],
            ofItemAtPath: destination.path
        )
        #endif
        return filename
    }
}
