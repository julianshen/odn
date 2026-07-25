import Foundation
import Security

/// The small Security.framework seam used by KeychainStore. Tests can capture
/// the complete dictionaries without requiring a signed device entitlement.
public protocol SecItemAdapter: AnyObject {
    func copyMatching(_ query: [String: Any]) -> (status: Int32, data: Data?)
    func add(_ attributes: [String: Any]) -> Int32
    func update(_ query: [String: Any], attributes: [String: Any]) -> Int32
    func delete(_ query: [String: Any]) -> Int32
}

/// Production adapter backed directly by Security.framework.
public final class SecurityKeychainClient: SecItemAdapter, @unchecked Sendable {
    public init() {}

    public func copyMatching(_ query: [String: Any]) -> (status: Int32, data: Data?) {
        var result: CFTypeRef?
        let status = SecItemCopyMatching(query as CFDictionary, &result)
        return (status, result as? Data)
    }

    public func add(_ attributes: [String: Any]) -> Int32 {
        SecItemAdd(attributes as CFDictionary, nil)
    }

    public func update(_ query: [String: Any], attributes: [String: Any]) -> Int32 {
        SecItemUpdate(query as CFDictionary, attributes as CFDictionary)
    }

    public func delete(_ query: [String: Any]) -> Int32 {
        SecItemDelete(query as CFDictionary)
    }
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

public final class KeychainStore: @unchecked Sendable {
    public static let credentialsService = "com.example.imessage-replica.credentials"

    private enum Credential: String {
        case bearerToken = "bearer_token"
        case deviceID = "device_id"
        case apnsToken = "apns_token"
    }

    private let adapter: any SecItemAdapter
    private let service: String
    private let accessGroup: String

    public init(
        adapter: any SecItemAdapter = SecurityKeychainClient(),
        service: String = KeychainStore.credentialsService,
        accessGroup: String? = nil) {
        self.adapter = adapter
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
        let result = adapter.copyMatching(try baseQuery(for: credential, returningData: true))
        switch result.status {
        case errSecSuccess:
            guard let data = result.data else {
                throw KeychainError.operationFailed("read", result.status)
            }
            guard let value = String(data: data, encoding: .utf8) else {
                throw KeychainError.invalidCredentialEncoding
            }
            return value
        case errSecItemNotFound:
            return nil
        default:
            throw KeychainError.operationFailed("read", result.status)
        }
    }

    private func writeString(_ value: String, for credential: Credential) throws {
        guard let data = value.data(using: .utf8) else {
            throw KeychainError.invalidCredentialEncoding
        }
        let attributes = try baseQuery(for: credential, returningData: false)
        var addAttributes = attributes
        addAttributes[kSecValueData as String] = data
        addAttributes[kSecAttrAccessible as String] = kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly

        let addStatus = adapter.add(addAttributes)
        if addStatus == errSecSuccess {
            return
        }
        guard addStatus == errSecDuplicateItem else {
            throw KeychainError.operationFailed("write", addStatus)
        }

        let update: [String: Any] = [
            kSecValueData as String: data,
            kSecAttrAccessible as String: kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly
        ]
        let updateStatus = adapter.update(attributes, attributes: update)
        guard updateStatus == errSecSuccess else {
            throw KeychainError.operationFailed("update", updateStatus)
        }
    }

    private func delete(_ credential: Credential) throws {
        let status = adapter.delete(try baseQuery(for: credential, returningData: false))
        guard status == errSecSuccess || status == errSecItemNotFound else {
            throw KeychainError.operationFailed("delete", status)
        }
    }

    private func baseQuery(for credential: Credential, returningData: Bool) throws -> [String: Any] {
        guard !accessGroup.isEmpty, !accessGroup.contains("$(") else {
            throw KeychainError.missingAccessGroup
        }
        var query: [String: Any] = [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrService as String: service,
            kSecAttrAccount as String: credential.rawValue,
            kSecAttrAccessGroup as String: accessGroup,
            kSecAttrSynchronizable as String: kCFBooleanFalse as Any
        ]
        if returningData {
            query[kSecReturnData as String] = true
            query[kSecMatchLimit as String] = kSecMatchLimitOne
        }
        return query
    }
}
