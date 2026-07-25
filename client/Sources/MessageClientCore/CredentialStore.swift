import Foundation
import Security

public enum CredentialKey: String, Sendable {
    case bearerToken
    case deviceID
    case apnsToken
    case criticalSoundEnabled
}

public enum CredentialError: Error {
    case status(OSStatus)
    case invalidData
}

public final class CredentialStore: @unchecked Sendable {
    private let service: String
    private let accessGroup: String?

    public init(
        service: String = "com.example.MessageReplica.credentials",
        accessGroup: String? = nil
    ) {
        self.service = service
        self.accessGroup = accessGroup
    }

    public func set(_ value: String, for key: CredentialKey) throws {
        let data = Data(value.utf8)
        var query = baseQuery(key)
        SecItemDelete(query as CFDictionary)
        query[kSecValueData as String] = data
        query[kSecAttrAccessible as String] =
            kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly
        let status = SecItemAdd(query as CFDictionary, nil)
        guard status == errSecSuccess else { throw CredentialError.status(status) }
    }

    public func value(for key: CredentialKey) throws -> String? {
        var query = baseQuery(key)
        query[kSecReturnData as String] = true
        query[kSecMatchLimit as String] = kSecMatchLimitOne
        var item: CFTypeRef?
        let status = SecItemCopyMatching(query as CFDictionary, &item)
        if status == errSecItemNotFound { return nil }
        guard status == errSecSuccess else { throw CredentialError.status(status) }
        guard let data = item as? Data, let value = String(data: data, encoding: .utf8) else {
            throw CredentialError.invalidData
        }
        return value
    }

    public func deviceID() throws -> UUID {
        if let value = try value(for: .deviceID), let id = UUID(uuidString: value) {
            return id
        }
        let id = UUID()
        try set(id.uuidString, for: .deviceID)
        return id
    }

    public func removeAll() throws {
        let status = SecItemDelete(baseQuery(nil) as CFDictionary)
        guard status == errSecSuccess || status == errSecItemNotFound else {
            throw CredentialError.status(status)
        }
    }

    private func baseQuery(_ key: CredentialKey?) -> [String: Any] {
        var query: [String: Any] = [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrService as String: service,
        ]
        if let key {
            query[kSecAttrAccount as String] = key.rawValue
        }
        if let accessGroup {
            query[kSecAttrAccessGroup as String] = accessGroup
        }
        return query
    }
}
