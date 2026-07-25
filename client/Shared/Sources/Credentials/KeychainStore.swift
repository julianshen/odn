import Foundation
import Security

public enum KeychainAccessibility: String, Sendable, Equatable {
    case afterFirstUnlockThisDeviceOnly
}

public struct KeychainItemAttributes: Sendable, Equatable {
    public let service: String
    public let account: String
    public let accessGroup: String
    public let accessibility: KeychainAccessibility
    public let synchronizable: Bool

    public init(
        service: String,
        account: String,
        accessGroup: String,
        accessibility: KeychainAccessibility = .afterFirstUnlockThisDeviceOnly,
        synchronizable: Bool = false) {
        self.service = service
        self.account = account
        self.accessGroup = accessGroup
        self.accessibility = accessibility
        self.synchronizable = synchronizable
    }
}

public protocol KeychainClient: Sendable {
    func read(attributes: KeychainItemAttributes) throws -> Data?
    func write(_ data: Data, attributes: KeychainItemAttributes) throws
    func delete(attributes: KeychainItemAttributes) throws
}

public enum KeychainError: Error, LocalizedError, Sendable, Equatable {
    case missingAccessGroup
    case invalidCredentialEncoding
    case invalidDeviceID
    case operationFailed(String, Int32)

    public var errorDescription: String? {
        switch self {
        case .missingAccessGroup:
            return "Keychain access group is not configured"
        case .invalidCredentialEncoding:
            return "Credential is not valid UTF-8"
        case .invalidDeviceID:
            return "Stored device identity is not a UUID"
        case let .operationFailed(operation, status):
            return "Keychain operation failed: \(operation) (status \(status))"
        }
    }
}

/// Production Keychain adapter. Tests inject a deterministic KeychainClient;
/// credential values never use UserDefaults or an App Group plist.
public final class SecurityKeychainClient: KeychainClient, @unchecked Sendable {
    public init() {}

    public func read(attributes: KeychainItemAttributes) throws -> Data? {
        var query = baseQuery(attributes)
        query[kSecReturnData as String] = true
        query[kSecMatchLimit as String] = kSecMatchLimitOne

        var result: CFTypeRef?
        let status = SecItemCopyMatching(query as CFDictionary, &result)
        switch status {
        case errSecSuccess:
            guard let data = result as? Data else {
                throw KeychainError.operationFailed("read", status)
            }
            return data
        case errSecItemNotFound:
            return nil
        default:
            throw KeychainError.operationFailed("read", status)
        }
    }

    public func write(_ data: Data, attributes: KeychainItemAttributes) throws {
        var addQuery = baseQuery(attributes)
        addQuery[kSecValueData as String] = data
        addQuery[kSecAttrAccessible as String] = accessibilityValue(attributes.accessibility)

        let addStatus = SecItemAdd(addQuery as CFDictionary, nil)
        if addStatus == errSecSuccess {
            return
        }
        guard addStatus == errSecDuplicateItem else {
            throw KeychainError.operationFailed("write", addStatus)
        }

        let query = baseQuery(attributes)
        let update: [String: Any] = [
            kSecValueData as String: data,
            kSecAttrAccessible as String: accessibilityValue(attributes.accessibility)
        ]
        let updateStatus = SecItemUpdate(query as CFDictionary, update as CFDictionary)
        guard updateStatus == errSecSuccess else {
            throw KeychainError.operationFailed("update", updateStatus)
        }
    }

    public func delete(attributes: KeychainItemAttributes) throws {
        let status = SecItemDelete(baseQuery(attributes) as CFDictionary)
        guard status == errSecSuccess || status == errSecItemNotFound else {
            throw KeychainError.operationFailed("delete", status)
        }
    }

    private func baseQuery(_ attributes: KeychainItemAttributes) -> [String: Any] {
        [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrService as String: attributes.service,
            kSecAttrAccount as String: attributes.account,
            kSecAttrAccessGroup as String: attributes.accessGroup,
            kSecAttrSynchronizable as String: kCFBooleanFalse as Any
        ]
    }

    private func accessibilityValue(_ accessibility: KeychainAccessibility) -> CFString {
        switch accessibility {
        case .afterFirstUnlockThisDeviceOnly:
            return kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly
        }
    }
}

public final class KeychainStore: @unchecked Sendable {
    public static let credentialsService = "com.example.imessage-replica.credentials"

    private enum Credential: String {
        case bearerToken = "bearer_token"
        case deviceID = "device_id"
        case apnsToken = "apns_token"
    }

    private let client: any KeychainClient
    private let service: String
    private let accessGroup: String

    public init(
        client: any KeychainClient = SecurityKeychainClient(),
        service: String = KeychainStore.credentialsService,
        accessGroup: String? = nil) {
        self.client = client
        self.service = service
        self.accessGroup = accessGroup ??
            (Bundle.main.object(forInfoDictionaryKey: "SharedKeychainAccessGroup") as? String ?? "")
    }

    public func bearerToken() throws -> String? {
        try readString(.bearerToken)
    }

    public func setBearerToken(_ value: String) throws {
        try writeString(value, for: .bearerToken)
    }

    public func deleteBearerToken() throws {
        try delete(.bearerToken)
    }

    public func deviceID() throws -> UUID? {
        guard let value = try readString(.deviceID) else { return nil }
        guard let id = UUID(uuidString: value) else {
            throw KeychainError.invalidDeviceID
        }
        return id
    }

    public func setDeviceID(_ value: UUID) throws {
        try writeString(value.uuidString, for: .deviceID)
    }

    public func deleteDeviceID() throws {
        try delete(.deviceID)
    }

    public func apnsToken() throws -> String? {
        try readString(.apnsToken)
    }

    public func setAPNsToken(_ value: String) throws {
        try writeString(value, for: .apnsToken)
    }

    public func deleteAPNsToken() throws {
        try delete(.apnsToken)
    }

    private func readString(_ credential: Credential) throws -> String? {
        let data = try client.read(attributes: attributes(for: credential))
        guard let data else { return nil }
        guard let value = String(data: data, encoding: .utf8) else {
            throw KeychainError.invalidCredentialEncoding
        }
        return value
    }

    private func writeString(_ value: String, for credential: Credential) throws {
        guard let data = value.data(using: .utf8) else {
            throw KeychainError.invalidCredentialEncoding
        }
        try client.write(data, attributes: attributes(for: credential))
    }

    private func delete(_ credential: Credential) throws {
        try client.delete(attributes: attributes(for: credential))
    }

    private func attributes(for credential: Credential) throws -> KeychainItemAttributes {
        guard !accessGroup.isEmpty, !accessGroup.contains("$(") else {
            throw KeychainError.missingAccessGroup
        }
        return KeychainItemAttributes(
            service: service,
            account: credential.rawValue,
            accessGroup: accessGroup)
    }
}
