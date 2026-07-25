import Foundation
import Security
import Shared
import XCTest
@testable import App

final class RegistrationTests: XCTestCase {
    func testAC_10_1_credentialsProtectionClass() throws {
        let keychain = RecordingKeychainClient()
        let store = KeychainStore(
            client: keychain,
            service: "com.example.imessage-replica.tests",
            accessGroup: "TEAMID.com.example.imessage-replica.shared-keychain")

        try store.setBearerToken(UUID().uuidString)
        try store.setDeviceID(UUID(uuidString: "AAAAAAAA-BBBB-CCCC-DDDD-EEEEEEEEEEEE")!)
        try store.setAPNsToken("aabbcc")

        XCTAssertEqual(Set(keychain.writes.map(\.attributes.accessibility)), [.afterFirstUnlockThisDeviceOnly])
        XCTAssertTrue(keychain.writes.allSatisfy { $0.attributes.accessGroup == "TEAMID.com.example.imessage-replica.shared-keychain" })
        XCTAssertTrue(keychain.writes.allSatisfy { !$0.attributes.synchronizable })
        XCTAssertTrue(keychain.writes.allSatisfy { $0.attributes.service == "com.example.imessage-replica.tests" })
        XCTAssertNil(UserDefaults.standard.string(forKey: "bearerToken"))
        XCTAssertNil(UserDefaults.standard.string(forKey: "device_id"))
        XCTAssertNil(UserDefaults.standard.string(forKey: "apns_token"))

        // Simulator Keychain access groups can be unavailable when tests run
        // unsigned. When available, query the production item directly and
        // verify the actual accessibility attribute; the recording client
        // above remains the deterministic protection-class assertion.
        if let appBundle = Bundle(identifier: "com.example.imessage-replica"),
           let accessGroup = appBundle.object(forInfoDictionaryKey: "SharedKeychainAccessGroup") as? String,
           !accessGroup.contains("$(") {
            let service = "com.example.imessage-replica.simulator-\(UUID().uuidString)"
            let actualStore = KeychainStore(
                client: SecurityKeychainClient(),
                service: service,
                accessGroup: accessGroup)
            do {
                try actualStore.setBearerToken(UUID().uuidString)
                var query: [String: Any] = [
                    kSecClass as String: kSecClassGenericPassword,
                    kSecAttrService as String: service,
                    kSecAttrAccount as String: "bearer_token",
                    kSecAttrAccessGroup as String: accessGroup,
                    kSecReturnAttributes as String: true,
                    kSecMatchLimit as String: kSecMatchLimitOne
                ]
                var result: CFTypeRef?
                XCTAssertEqual(SecItemCopyMatching(query as CFDictionary, &result), errSecSuccess)
                let attributes = result as? [String: Any]
                XCTAssertEqual(
                    attributes?[kSecAttrAccessible as String] as? String,
                    kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly as String)
                try actualStore.deleteBearerToken()
                query.removeAll()
            } catch KeychainError.operationFailed(_, let status)
                where status == errSecMissingEntitlement || status == errSecParam || status == errSecInteractionNotAllowed {
                // Unsigned simulator tests may not receive the production
                // access-group entitlement. The fake assertions remain active.
            }
        }
    }

    func testAC_10_2_rotationTriggersReregister() async throws {
        let keychain = RecordingKeychainClient()
        let store = KeychainStore(client: keychain, accessGroup: "TEAMID.shared")
        try store.setBearerToken(UUID().uuidString)
        let api = RecordingRegistrationAPI()
        let registrar = DeviceRegistrar(
            credentials: store,
            registrationAPI: api,
            deviceIDGenerator: FixedDeviceIDGenerator("11111111-2222-3333-4444-555555555555"),
            environment: .sandbox)

        try await registrar.didRegisterForRemoteNotifications(token: Data([0x01, 0x02]))
        try await registrar.didRegisterForRemoteNotifications(token: Data([0x01, 0x02]))
        try await registrar.didRegisterForRemoteNotifications(token: Data([0x03, 0x04]))

        XCTAssertEqual(api.requests.map(\.apnsToken), ["0102", "0304"])
        XCTAssertEqual(Set(api.requests.map(\.deviceID)).count, 1)
        XCTAssertEqual(try store.apnsToken(), "0304")
    }

    func testFailedRegistrationRemainsRetryable() async throws {
        let keychain = RecordingKeychainClient()
        let store = KeychainStore(client: keychain, accessGroup: "TEAMID.shared")
        try store.setBearerToken(UUID().uuidString)
        let api = RecordingRegistrationAPI(failuresRemaining: 1)
        let registrar = DeviceRegistrar(
            credentials: store,
            registrationAPI: api,
            deviceIDGenerator: FixedDeviceIDGenerator("11111111-2222-3333-4444-555555555555"),
            environment: .sandbox)

        await XCTAssertThrowsErrorAsync {
            try await registrar.didRegisterForRemoteNotifications(token: Data([0xaa]))
        }
        XCTAssertNil(try store.apnsToken())

        try await registrar.didRegisterForRemoteNotifications(token: Data([0xaa]))
        XCTAssertEqual(api.requests.count, 2)
        XCTAssertEqual(try store.apnsToken(), "aa")
    }

    func testStableDeviceID() async throws {
        let keychain = RecordingKeychainClient()
        let store = KeychainStore(client: keychain, accessGroup: "TEAMID.shared")
        try store.setBearerToken(UUID().uuidString)
        let api = RecordingRegistrationAPI()
        let expectedID = UUID(uuidString: "11111111-2222-3333-4444-555555555555")!
        let registrar = DeviceRegistrar(
            credentials: store,
            registrationAPI: api,
            deviceIDGenerator: FixedDeviceIDGenerator(expectedID.uuidString),
            environment: .sandbox)

        try await registrar.didRegisterForRemoteNotifications(token: Data([0x01]))
        try await registrar.didRegisterForRemoteNotifications(token: Data([0x02]))

        XCTAssertEqual(try store.deviceID(), expectedID)
        XCTAssertEqual(api.requests.map(\.deviceID), [expectedID.uuidString, expectedID.uuidString])
    }

    func testConcurrentDuplicateCallbackCoalescing() async throws {
        let keychain = RecordingKeychainClient()
        let store = KeychainStore(client: keychain, accessGroup: "TEAMID.shared")
        try store.setBearerToken(UUID().uuidString)
        let api = RecordingRegistrationAPI(delayNanoseconds: 100_000_000)
        let registrar = DeviceRegistrar(
            credentials: store,
            registrationAPI: api,
            deviceIDGenerator: FixedDeviceIDGenerator("11111111-2222-3333-4444-555555555555"),
            environment: .sandbox)

        async let first: Void = registrar.didRegisterForRemoteNotifications(token: Data([0x0a]))
        async let second: Void = registrar.didRegisterForRemoteNotifications(token: Data([0x0a]))
        _ = try await (first, second)

        XCTAssertEqual(api.requests.count, 1)
        XCTAssertEqual(try store.apnsToken(), "0a")
    }

    func testEnvironmentDerivation() {
        XCTAssertEqual(DeviceEnvironment.derived(isDebug: true, isSimulator: false), .sandbox)
        XCTAssertEqual(DeviceEnvironment.derived(isDebug: false, isSimulator: true), .sandbox)
        XCTAssertEqual(DeviceEnvironment.derived(isDebug: false, isSimulator: false), .production)
    }

    func testConcurrentChangedCallbacksAreSerialized() async throws {
        let keychain = RecordingKeychainClient()
        let store = KeychainStore(client: keychain, accessGroup: "TEAMID.shared")
        try store.setBearerToken(UUID().uuidString)
        let api = RecordingRegistrationAPI(delayNanoseconds: 100_000_000)
        let registrar = DeviceRegistrar(
            credentials: store,
            registrationAPI: api,
            deviceIDGenerator: FixedDeviceIDGenerator("11111111-2222-3333-4444-555555555555"),
            environment: .sandbox)

        async let first: Void = registrar.didRegisterForRemoteNotifications(token: Data([0x0a]))
        try await Task.sleep(nanoseconds: 10_000_000)
        try await registrar.didRegisterForRemoteNotifications(token: Data([0x0b]))
        try await first

        XCTAssertEqual(api.requests.map(\.apnsToken), ["0a", "0b"])
        XCTAssertEqual(try store.apnsToken(), "0b")
    }

    func testDevBootstrapURLValidation() {
        XCTAssertNoThrow(try DevBootstrapService.validatedServerURL(
            URL(string: "https://example.test")!, allowLocalhostHTTP: false))
        XCTAssertNoThrow(try DevBootstrapService.validatedServerURL(
            URL(string: "http://localhost:8080")!, allowLocalhostHTTP: true))
        XCTAssertThrowsError(try DevBootstrapService.validatedServerURL(
            URL(string: "http://localhost:8080")!, allowLocalhostHTTP: false))
        XCTAssertThrowsError(try DevBootstrapService.validatedServerURL(
            URL(string: "http://example.test")!, allowLocalhostHTTP: true))
    }

    func testProductionURLSessionRequiresTLS13() {
        XCTAssertEqual(
            DevBootstrapService.ephemeralSessionConfiguration().tlsMinimumSupportedProtocolVersion,
            .TLSv13)
    }
}

private final class RecordingKeychainClient: KeychainClient, @unchecked Sendable {
    struct Write: @unchecked Sendable {
        let data: Data
        let attributes: KeychainItemAttributes
    }

    private let lock = NSLock()
    private var values: [String: Data] = [:]
    private var recordedWrites: [Write] = []
    var failWrites = false

    var writes: [Write] {
        lock.lock()
        defer { lock.unlock() }
        return recordedWrites
    }

    func read(attributes: KeychainItemAttributes) throws -> Data? {
        lock.lock()
        defer { lock.unlock() }
        return values[attributes.account]
    }

    func write(_ data: Data, attributes: KeychainItemAttributes) throws {
        lock.lock()
        defer { lock.unlock() }
        if failWrites { throw KeychainError.operationFailed("write", -1) }
        values[attributes.account] = data
        recordedWrites.append(Write(data: data, attributes: attributes))
    }

    func delete(attributes: KeychainItemAttributes) throws {
        lock.lock()
        values.removeValue(forKey: attributes.account)
        lock.unlock()
    }
}

private final class RecordingRegistrationAPI: DeviceRegistrationAPI, @unchecked Sendable {
    private let lock = NSLock()
    private(set) var requests: [DeviceRegistrationRequest] = []
    private var failuresRemaining: Int
    private let delayNanoseconds: UInt64

    init(failuresRemaining: Int = 0, delayNanoseconds: UInt64 = 0) {
        self.failuresRemaining = failuresRemaining
        self.delayNanoseconds = delayNanoseconds
    }

    func register(_ request: DeviceRegistrationRequest, bearerToken: String) async throws {
        if delayNanoseconds > 0 {
            try await Task.sleep(nanoseconds: delayNanoseconds)
        }
        if consumeFailureOrRecord(request) {
            throw RegistrationError.network
        }
    }

    private func consumeFailureOrRecord(_ request: DeviceRegistrationRequest) -> Bool {
        lock.lock()
        defer { lock.unlock() }
        requests.append(request)
        if failuresRemaining > 0 {
            failuresRemaining -= 1
            return true
        }
        return false
    }
}

private struct FixedDeviceIDGenerator: DeviceIDGenerator {
    let id: UUID

    init(_ value: String) {
        id = UUID(uuidString: value)!
    }

    func makeDeviceID() -> UUID { id }
}

private extension XCTestCase {
    func XCTAssertThrowsErrorAsync(
        _ expression: @escaping () async throws -> Void,
        file: StaticString = #filePath,
        line: UInt = #line
    ) async {
        do {
            try await expression()
            XCTFail("Expected an error", file: file, line: line)
        } catch {}
    }
}
