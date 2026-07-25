import Foundation
import Shared

public enum DeviceEnvironment: String, Sendable, Codable, Equatable {
    case sandbox
    case production

    public static var current: DeviceEnvironment {
        #if DEBUG
        return .sandbox
        #else
        #if targetEnvironment(simulator)
        return .sandbox
        #else
        return .production
        #endif
        #endif
    }

    public static func derived(isDebug: Bool, isSimulator: Bool) -> DeviceEnvironment {
        isDebug || isSimulator ? .sandbox : .production
    }
}

public struct DeviceRegistrationRequest: Codable, Sendable, Equatable {
    public let deviceID: String
    public let apnsToken: String
    public let environment: DeviceEnvironment

    public init(deviceID: String, apnsToken: String, environment: DeviceEnvironment) {
        self.deviceID = deviceID
        self.apnsToken = apnsToken
        self.environment = environment
    }

    enum CodingKeys: String, CodingKey {
        case deviceID = "device_id"
        case apnsToken = "apns_token"
        case environment = "env"
    }
}

public struct DeviceRegistrationResult: Codable, Sendable, Equatable {
    public let lastSeenSeq: Int64

    public init(lastSeenSeq: Int64) {
        self.lastSeenSeq = lastSeenSeq
    }

    enum CodingKeys: String, CodingKey {
        case lastSeenSeq = "last_seen_seq"
    }
}

public protocol DeviceIDGenerator: Sendable {
    func makeDeviceID() -> UUID
}

public struct RandomDeviceIDGenerator: DeviceIDGenerator {
    public init() {}
    public func makeDeviceID() -> UUID { UUID() }
}

public protocol DeviceRegistrationAPI: Sendable {
    func register(
        _ request: DeviceRegistrationRequest,
        bearerToken: String
    ) async throws -> DeviceRegistrationResult
}

public protocol APNsTokenRegistrar: Sendable {
    func registerAPNsToken(_ token: String) async throws
}

public enum RegistrationError: Error, LocalizedError, Sendable, Equatable {
    case missingBearerToken
    case network
    case invalidURL
    case invalidResponse(Int)
    case malformedResponse
    case insecureURL

    public var errorDescription: String? {
        switch self {
        case .missingBearerToken:
            return "Bearer credential is not configured"
        case .network:
            return "Registration network request failed"
        case let .invalidResponse(status):
            return "Registration returned HTTP status \(status)"
        case .malformedResponse:
            return "Registration returned a malformed response"
        case .invalidURL:
            return "Registration URL is invalid"
        case .insecureURL:
            return "Registration URL must use HTTPS"
        }
    }
}

/// Serializes token callbacks and coalesces duplicate callbacks while keeping
/// the keychain update behind the successfully decoded server response.
public actor DeviceRegistrar: APNsTokenRegistrar {
    private struct InFlight {
        let token: String
        let task: Task<DeviceRegistrationResult, Error>
    }

    private let credentials: KeychainStore
    private let registrationAPI: any DeviceRegistrationAPI
    private let deviceIDGenerator: any DeviceIDGenerator
    private let environment: DeviceEnvironment
    private let catchUpTrigger: @Sendable (DeviceRegistrationResult) async -> Void
    private var inFlight: InFlight?

    public init(
        credentials: KeychainStore,
        registrationAPI: any DeviceRegistrationAPI,
        deviceIDGenerator: any DeviceIDGenerator = RandomDeviceIDGenerator(),
        environment: DeviceEnvironment = .current,
        catchUpTrigger: @escaping @Sendable (DeviceRegistrationResult) async -> Void = { _ in }) {
        self.credentials = credentials
        self.registrationAPI = registrationAPI
        self.deviceIDGenerator = deviceIDGenerator
        self.environment = environment
        self.catchUpTrigger = catchUpTrigger
    }

    public func registerAPNsToken(_ token: String) async throws {
        try Task.checkCancellation()

        while true {
            if let current = inFlight {
                if current.token == token {
                    _ = try await waitForCancellationAwareResult(current.task)
                    try Task.checkCancellation()
                    return
                }
                _ = try? await waitForCancellationAwareResult(current.task)
                try Task.checkCancellation()
                if inFlight?.token == current.token {
                    inFlight = nil
                }
                continue
            }

            if try credentials.apnsToken() == token {
                return
            }

            let credentials = self.credentials
            let registrationAPI = self.registrationAPI
            let deviceIDGenerator = self.deviceIDGenerator
            let environment = self.environment
            let catchUpTrigger = self.catchUpTrigger
            let task = Task { () throws -> DeviceRegistrationResult in
                try Task.checkCancellation()
                let deviceID: UUID
                if let storedID = try credentials.deviceID() {
                    deviceID = storedID
                } else {
                    try Task.checkCancellation()
                    let generatedID = deviceIDGenerator.makeDeviceID()
                    try credentials.setDeviceID(generatedID)
                    deviceID = generatedID
                }

                guard let bearerToken = try credentials.bearerToken(), !bearerToken.isEmpty else {
                    throw RegistrationError.missingBearerToken
                }

                let request = DeviceRegistrationRequest(
                    deviceID: deviceID.uuidString,
                    apnsToken: token,
                    environment: environment)
                let result = try await registrationAPI.register(request, bearerToken: bearerToken)
                try Task.checkCancellation()
                try credentials.setAPNsToken(token)
                try Task.checkCancellation()
                await catchUpTrigger(result)
                return result
            }
            inFlight = InFlight(token: token, task: task)

            do {
                _ = try await waitForCancellationAwareResult(task)
                try Task.checkCancellation()
                if inFlight?.token == token {
                    inFlight = nil
                }
                return
            } catch {
                if inFlight?.token == token {
                    inFlight = nil
                }
                throw error
            }
        }
    }

    public func didRegisterForRemoteNotifications(token: Data) async throws {
        try await registerAPNsToken(Self.hexString(for: token))
    }

    private func waitForCancellationAwareResult(
        _ task: Task<DeviceRegistrationResult, Error>
    ) async throws -> DeviceRegistrationResult {
        try await withTaskCancellationHandler {
            try await task.value
        } onCancel: {
            task.cancel()
        }
    }

    private static func hexString(for token: Data) -> String {
        token.map { String(format: "%02x", $0) }.joined()
    }
}

public final class URLSessionDeviceRegistrationAPI: DeviceRegistrationAPI, @unchecked Sendable {
    private let endpoint: URL
    private let session: URLSession

    public init(baseURL: URL, session: URLSession? = nil) throws {
        let validatedURL = try Self.validatedServerURL(baseURL)
        self.endpoint = validatedURL.appendingPathComponent("v1/devices/register")
        self.session = session ?? Self.makeEphemeralSession()
    }

    public func register(
        _ request: DeviceRegistrationRequest,
        bearerToken: String
    ) async throws -> DeviceRegistrationResult {
        var urlRequest = URLRequest(url: endpoint)
        urlRequest.httpMethod = "POST"
        urlRequest.setValue("application/json", forHTTPHeaderField: "Content-Type")
        urlRequest.setValue("Bearer \(bearerToken)", forHTTPHeaderField: "Authorization")
        urlRequest.httpBody = try JSONEncoder().encode(request)

        let data: Data
        let response: URLResponse
        do {
            (data, response) = try await session.data(for: urlRequest)
        } catch {
            if error is CancellationError || Task.isCancelled {
                throw CancellationError()
            }
            throw RegistrationError.network
        }
        guard let httpResponse = response as? HTTPURLResponse else {
            throw RegistrationError.network
        }
        guard (200..<300).contains(httpResponse.statusCode) else {
            throw RegistrationError.invalidResponse(httpResponse.statusCode)
        }
        do {
            return try JSONDecoder().decode(DeviceRegistrationResult.self, from: data)
        } catch {
            throw RegistrationError.malformedResponse
        }
    }

    fileprivate static func makeEphemeralSession() -> URLSession {
        let configuration = URLSessionConfiguration.ephemeral
        configuration.waitsForConnectivity = false
        configuration.tlsMinimumSupportedProtocolVersion = .TLSv13
        return URLSession(configuration: configuration)
    }

    private static func validatedServerURL(_ url: URL) throws -> URL {
        guard let components = URLComponents(url: url, resolvingAgainstBaseURL: false),
              components.user == nil,
              components.password == nil,
              let scheme = components.scheme?.lowercased(),
              let host = components.host,
              !host.isEmpty else {
            throw RegistrationError.invalidURL
        }
        if scheme == "https" {
            return url
        }
#if DEBUG
        let localhostHosts = ["localhost", "127.0.0.1", "::1"]
        if scheme == "http", localhostHosts.contains(host.lowercased()) {
            return url
        }
#endif
        throw RegistrationError.insecureURL
    }
}
