import Foundation
import Security
import UIKit
import Shared
import XCTest
@testable import App

final class RegistrationTests: XCTestCase {
    func testAC_10_1_credentialsProtectionClass() throws {
        let keychain = RecordingSecItemAdapter()
        let store = KeychainStore(
            adapter: keychain,
            service: "com.example.imessage-replica.tests",
            accessGroup: "TEAMID.com.example.imessage-replica.shared-keychain")

        try store.setBearerToken("bearer")
        try store.setDeviceID(UUID(uuidString: "AAAAAAAA-BBBB-CCCC-DDDD-EEEEEEEEEEEE")!)
        try store.setAPNsToken("aabbcc")

        XCTAssertEqual(keychain.addItems.count, 3)
        XCTAssertTrue(keychain.addItems.allSatisfy { item in
            item[kSecAttrAccessible as String] as? String == kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly as String
        })
        XCTAssertTrue(keychain.addItems.allSatisfy { item in
            item[kSecAttrAccessGroup as String] as? String == "TEAMID.com.example.imessage-replica.shared-keychain"
        })
        XCTAssertTrue(keychain.addItems.allSatisfy { item in
            (item[kSecAttrSynchronizable as String] as? Bool) == false
        })
        XCTAssertTrue(keychain.addItems.allSatisfy { item in
            item[kSecClass as String] as? String == kSecClassGenericPassword as String
        })
        XCTAssertEqual(
            keychain.addItems.map { $0[kSecAttrService as String] as? String },
            Array(repeating: "com.example.imessage-replica.tests", count: 3))

        keychain.addStatus = errSecDuplicateItem
        try store.setBearerToken("rotated")
        XCTAssertEqual(keychain.updateQueries.count, 1)
        XCTAssertEqual(keychain.updateItems.count, 1)
        let updateQuery = keychain.updateQueries[0]
        XCTAssertEqual(updateQuery[kSecClass as String] as? String, kSecClassGenericPassword as String)
        XCTAssertEqual(updateQuery[kSecAttrService as String] as? String, "com.example.imessage-replica.tests")
        XCTAssertEqual(updateQuery[kSecAttrAccount as String] as? String, "bearer_token")
        XCTAssertEqual(updateQuery[kSecAttrAccessGroup as String] as? String, "TEAMID.com.example.imessage-replica.shared-keychain")
        XCTAssertEqual(updateQuery[kSecAttrSynchronizable as String] as? Bool, false)
        XCTAssertEqual(
            keychain.updateItems[0][kSecAttrAccessible as String] as? String,
            kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly as String)
        XCTAssertEqual(keychain.updateItems[0][kSecValueData as String] as? Data, Data("rotated".utf8))

        try store.deleteAPNsToken()
        XCTAssertNil(try store.apnsToken())
        XCTAssertNoThrow(try store.deleteAPNsToken())
        XCTAssertFalse(keychain.copyQueries.isEmpty)
        XCTAssertFalse(keychain.deleteQueries.isEmpty)
        XCTAssertTrue(keychain.copyQueries.allSatisfy { query in
            query[kSecClass as String] as? String == kSecClassGenericPassword as String
                && query[kSecAttrService as String] as? String == "com.example.imessage-replica.tests"
                && query[kSecAttrAccount as String] != nil
                && query[kSecAttrAccessGroup as String] as? String == "TEAMID.com.example.imessage-replica.shared-keychain"
                && (query[kSecAttrSynchronizable as String] as? Bool) == false
                && (query[kSecReturnData as String] as? Bool) == true
                && query[kSecMatchLimit as String] as? String == kSecMatchLimitOne as String
        })
        XCTAssertTrue(keychain.deleteQueries.allSatisfy { query in
            query[kSecClass as String] as? String == kSecClassGenericPassword as String
                && query[kSecAttrService as String] as? String == "com.example.imessage-replica.tests"
                && query[kSecAttrAccount as String] as? String == "apns_token"
                && query[kSecAttrAccessGroup as String] as? String == "TEAMID.com.example.imessage-replica.shared-keychain"
                && (query[kSecAttrSynchronizable as String] as? Bool) == false
        })

        // Signed-device entitlement verification is deferred: this checkout
        // has no Apple team, so entitlement failures are not evidence about
        // production Keychain configuration. The adapter assertions above
        // verify the complete Security.framework dictionaries deterministically.
        XCTAssertNil(UserDefaults.standard.string(forKey: "bearerToken"))
        XCTAssertNil(UserDefaults.standard.string(forKey: "device_id"))
        XCTAssertNil(UserDefaults.standard.string(forKey: "apns_token"))
    }

    func testAC_10_2_rotationTriggersReregister() async throws {
        let keychain = RecordingSecItemAdapter()
        let store = KeychainStore(adapter: keychain, accessGroup: "TEAMID.shared")
        try store.setBearerToken(UUID().uuidString)
        let api = RecordingRegistrationAPI()
        let catchUp = RecordingCatchUpTrigger()
        let registrar = DeviceRegistrar(
            credentials: store,
            registrationAPI: api,
            deviceIDGenerator: FixedDeviceIDGenerator("11111111-2222-3333-4444-555555555555"),
            environment: .sandbox,
            catchUpTrigger: { result in await catchUp.record(result) })

        try await registrar.didRegisterForRemoteNotifications(token: Data([0x01, 0x02]))
        try await registrar.didRegisterForRemoteNotifications(token: Data([0x01, 0x02]))
        try await registrar.didRegisterForRemoteNotifications(token: Data([0x03, 0x04]))

        XCTAssertEqual(api.requests.map(\.apnsToken), ["0102", "0304"])
        XCTAssertEqual(Set(api.requests.map(\.deviceID)).count, 1)
        XCTAssertEqual(try store.apnsToken(), "0304")
        let catchUpResults = await catchUp.results.map(\.lastSeenSeq)
        XCTAssertEqual(catchUpResults, [1, 2])
    }

    func testSuccessfulRegistrationDecodesLastSeenSequence() async throws {
        StubURLProtocol.configure(statusCode: 200, data: Data(#"{"last_seen_seq":42}"#.utf8))
        let api = try makeStubRegistrationAPI()
        let result = try await api.register(
            DeviceRegistrationRequest(deviceID: "id", apnsToken: "token", environment: .sandbox),
            bearerToken: "bearer")
        XCTAssertEqual(result, DeviceRegistrationResult(lastSeenSeq: 42))
    }

    func testMalformedSuccessfulRegistrationResponseDoesNotCacheAPNsToken() async throws {
        StubURLProtocol.configure(statusCode: 200, data: Data(#"{"last_seen_seq":"bad"}"#.utf8))
        let api = try makeStubRegistrationAPI()
        let keychain = RecordingSecItemAdapter()
        let store = KeychainStore(adapter: keychain, accessGroup: "TEAMID.shared")
        try store.setBearerToken("bearer")
        let registrar = DeviceRegistrar(
            credentials: store,
            registrationAPI: api,
            deviceIDGenerator: FixedDeviceIDGenerator("11111111-2222-3333-4444-555555555555"),
            environment: .sandbox)

        await XCTAssertThrowsErrorAsync {
            try await registrar.didRegisterForRemoteNotifications(token: Data([0xaa]))
        } assert: { error in
            XCTAssertEqual(error as? RegistrationError, .malformedResponse)
        }
        XCTAssertNil(try store.apnsToken())
    }

    func testEmptySuccessfulRegistrationResponseIsRejected() async throws {
        StubURLProtocol.configure(statusCode: 204, data: Data())
        let api = try makeStubRegistrationAPI()
        await XCTAssertThrowsErrorAsync {
            _ = try await api.register(
                DeviceRegistrationRequest(deviceID: "id", apnsToken: "token", environment: .sandbox),
                bearerToken: "bearer")
        } assert: { error in
            XCTAssertEqual(error as? RegistrationError, .malformedResponse)
        }
    }

    func testCancellationBeforeResponseDoesNotCacheAPNsToken() async throws {
        let keychain = RecordingSecItemAdapter()
        let store = KeychainStore(adapter: keychain, accessGroup: "TEAMID.shared")
        try store.setBearerToken("bearer")
        let api = RecordingRegistrationAPI(delayNanoseconds: 5_000_000_000)
        let registrar = DeviceRegistrar(
            credentials: store,
            registrationAPI: api,
            deviceIDGenerator: FixedDeviceIDGenerator("11111111-2222-3333-4444-555555555555"),
            environment: .sandbox)

        let operation = Task {
            try await registrar.didRegisterForRemoteNotifications(token: Data([0xab]))
        }
        try await Task.sleep(nanoseconds: 50_000_000)
        operation.cancel()
        await XCTAssertThrowsErrorAsync {
            try await operation.value
        }
        XCTAssertGreaterThan(api.cancellationCount, 0)
        XCTAssertNil(try store.apnsToken())
    }

    func testApplicationDelegateForwardsHexToken() async throws {
        let recorder = RecordingTokenRegistrar()
        let delegate = await AppDelegate(registrar: recorder)
        await delegate.application(
            UIApplication.shared,
            didRegisterForRemoteNotificationsWithDeviceToken: Data([0x00, 0xab, 0xcd]))

        for _ in 0..<20 {
            if !(await recorder.tokens.isEmpty) { break }
            try await Task.sleep(nanoseconds: 10_000_000)
        }
        let forwardedTokens = await recorder.tokens
        XCTAssertEqual(forwardedTokens, ["00abcd"])
    }

    func testURLValidationRejectsCredentials() {
        for url in [
            URL(string: "https://user@example.test")!,
            URL(string: "https://:password@example.test")!,
            URL(string: "https://user:password@example.test")!
        ] {
            XCTAssertThrowsError(try URLSessionDeviceRegistrationAPI(baseURL: url)) { error in
                XCTAssertEqual(error as? RegistrationError, .invalidURL)
            }
#if DEBUG
            XCTAssertThrowsError(try DevBootstrapService.validatedServerURL(url)) { error in
                XCTAssertEqual(error as? RegistrationError, .invalidURL)
            }
#endif
        }
    }

    func testDuplicateUpdateNotFoundIsReported() throws {
        let keychain = RecordingSecItemAdapter()
        keychain.addStatus = errSecDuplicateItem
        let store = KeychainStore(adapter: keychain, accessGroup: "TEAMID.shared")
        XCTAssertThrowsError(try store.setBearerToken("bearer")) { error in
            XCTAssertEqual(error as? KeychainError, .operationFailed("update", errSecItemNotFound))
        }
    }

    func testFailedRegistrationRemainsRetryable() async throws {
        let keychain = RecordingSecItemAdapter()
        let store = KeychainStore(adapter: keychain, accessGroup: "TEAMID.shared")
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
        let keychain = RecordingSecItemAdapter()
        let store = KeychainStore(adapter: keychain, accessGroup: "TEAMID.shared")
        try store.setBearerToken(UUID().uuidString)
        let api = RecordingRegistrationAPI()
        let registrar = DeviceRegistrar(
            credentials: store,
            registrationAPI: api,
            deviceIDGenerator: FixedDeviceIDGenerator("11111111-2222-3333-4444-555555555555"),
            environment: .sandbox)

        try await registrar.didRegisterForRemoteNotifications(token: Data([0x01]))
        try await registrar.didRegisterForRemoteNotifications(token: Data([0x02]))

        XCTAssertEqual(try store.deviceID(), UUID(uuidString: "11111111-2222-3333-4444-555555555555"))
        XCTAssertEqual(api.requests.map(\.deviceID), [
            "11111111-2222-3333-4444-555555555555",
            "11111111-2222-3333-4444-555555555555"
        ])
    }

    func testConcurrentDuplicateCallbackCoalescing() async throws {
        let keychain = RecordingSecItemAdapter()
        let store = KeychainStore(adapter: keychain, accessGroup: "TEAMID.shared")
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
        let keychain = RecordingSecItemAdapter()
        let store = KeychainStore(adapter: keychain, accessGroup: "TEAMID.shared")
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

#if DEBUG
    func testDevBootstrapURLValidation() {
        XCTAssertNoThrow(try DevBootstrapService.validatedServerURL(
            URL(string: "https://example.test")!))
        XCTAssertNoThrow(try DevBootstrapService.validatedServerURL(
            URL(string: "http://localhost:8080")!))
        XCTAssertThrowsError(try DevBootstrapService.validatedServerURL(
            URL(string: "http://example.test")!))
    }

    func testProductionURLSessionRequiresTLS13() {
        XCTAssertEqual(
            DevBootstrapService.ephemeralSessionConfiguration().tlsMinimumSupportedProtocolVersion,
            .TLSv13)
    }
#endif
}

private final class RecordingSecItemAdapter: SecItemAdapter, @unchecked Sendable {
    private let lock = NSLock()
    private var values: [String: Data] = [:]
    private(set) var addItems: [[String: Any]] = []
    private(set) var updateQueries: [[String: Any]] = []
    private(set) var updateItems: [[String: Any]] = []
    private(set) var copyQueries: [[String: Any]] = []
    private(set) var deleteQueries: [[String: Any]] = []
    var addStatus: Int32 = errSecSuccess

    func copyMatching(_ query: [String: Any]) -> (status: Int32, data: Data?) {
        lock.lock()
        defer { lock.unlock() }
        copyQueries.append(query)
        let account = query[kSecAttrAccount as String] as? String ?? ""
        guard let value = values[account] else { return (errSecItemNotFound, nil) }
        return (errSecSuccess, value)
    }

    func add(_ attributes: [String: Any]) -> Int32 {
        lock.lock()
        defer { lock.unlock() }
        addItems.append(attributes)
        guard addStatus == errSecSuccess else { return addStatus }
        let account = attributes[kSecAttrAccount as String] as? String ?? ""
        values[account] = attributes[kSecValueData as String] as? Data
        return errSecSuccess
    }

    func update(_ query: [String: Any], attributes: [String: Any]) -> Int32 {
        lock.lock()
        defer { lock.unlock() }
        updateQueries.append(query)
        updateItems.append(attributes)
        let account = query[kSecAttrAccount as String] as? String ?? ""
        guard values[account] != nil else { return errSecItemNotFound }
        values[account] = attributes[kSecValueData as String] as? Data
        return errSecSuccess
    }

    func delete(_ query: [String: Any]) -> Int32 {
        lock.lock()
        defer { lock.unlock() }
        deleteQueries.append(query)
        let account = query[kSecAttrAccount as String] as? String ?? ""
        guard values.removeValue(forKey: account) != nil else { return errSecItemNotFound }
        return errSecSuccess
    }
}

private actor RecordingCatchUpTrigger {
    private(set) var results: [DeviceRegistrationResult] = []

    func record(_ result: DeviceRegistrationResult) {
        results.append(result)
    }
}

private actor RecordingTokenRegistrar: APNsTokenRegistrar {
    private(set) var tokens: [String] = []

    func registerAPNsToken(_ token: String) async throws {
        tokens.append(token)
    }
}

private final class RecordingRegistrationAPI: DeviceRegistrationAPI, @unchecked Sendable {
    private let lock = NSLock()
    private(set) var requests: [DeviceRegistrationRequest] = []
    private var failuresRemaining: Int
    private let delayNanoseconds: UInt64
    private(set) var cancellationCount = 0

    init(failuresRemaining: Int = 0, delayNanoseconds: UInt64 = 0) {
        self.failuresRemaining = failuresRemaining
        self.delayNanoseconds = delayNanoseconds
    }

    func register(_ request: DeviceRegistrationRequest, bearerToken: String) async throws -> DeviceRegistrationResult {
        if delayNanoseconds > 0 {
            do {
                try await Task.sleep(nanoseconds: delayNanoseconds)
            } catch {
                recordCancellation()
                throw error
            }
        }
        if consumeFailureOrRecord(request) {
            throw RegistrationError.network
        }
        return DeviceRegistrationResult(lastSeenSeq: Int64(requestCount))
    }

    private func recordCancellation() {
        lock.lock()
        cancellationCount += 1
        lock.unlock()
    }

    private var requestCount: Int {
        lock.lock()
        defer { lock.unlock() }
        return requests.count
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

private func makeStubRegistrationAPI() throws -> URLSessionDeviceRegistrationAPI {
    let configuration = URLSessionConfiguration.ephemeral
    configuration.protocolClasses = [StubURLProtocol.self]
    return try URLSessionDeviceRegistrationAPI(
        baseURL: URL(string: "https://example.test")!,
        session: URLSession(configuration: configuration))
}

private final class StubURLProtocol: URLProtocol {
    private static let lock = NSLock()
    nonisolated(unsafe) private static var configuredStatusCode = 200
    nonisolated(unsafe) private static var configuredData = Data()

    static func configure(statusCode: Int, data: Data) {
        lock.lock()
        configuredStatusCode = statusCode
        configuredData = data
        lock.unlock()
    }

    override class func canInit(with request: URLRequest) -> Bool { true }
    override class func canonicalRequest(for request: URLRequest) -> URLRequest { request }

    override func startLoading() {
        Self.lock.lock()
        let statusCode = Self.configuredStatusCode
        let data = Self.configuredData
        Self.lock.unlock()
        let response = HTTPURLResponse(
            url: request.url!,
            statusCode: statusCode,
            httpVersion: nil,
            headerFields: ["Content-Type": "application/json"]
        )!
        client?.urlProtocol(self, didReceive: response, cacheStoragePolicy: .notAllowed)
        client?.urlProtocol(self, didLoad: data)
        client?.urlProtocolDidFinishLoading(self)
    }

    override func stopLoading() {}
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
        assert: (Error) -> Void = { _ in },
        file: StaticString = #filePath,
        line: UInt = #line
    ) async {
        do {
            try await expression()
            XCTFail("Expected an error", file: file, line: line)
        } catch {
            assert(error)
        }
    }
}
