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

public protocol DeviceIDGenerator: Sendable {
    func makeDeviceID() -> UUID
}

public struct RandomDeviceIDGenerator: DeviceIDGenerator {
    public init() {}
    public func makeDeviceID() -> UUID { UUID() }
}

public protocol DeviceRegistrationAPI: Sendable {
    func register(_ request: DeviceRegistrationRequest, bearerToken: String) async throws
}

public enum RegistrationError: Error, LocalizedError, Sendable, Equatable {
    case missingBearerToken
    case network
    case invalidURL
    case invalidResponse(Int)
    case insecureURL

    public var errorDescription: String? {
        switch self {
        case .missingBearerToken:
            return "Bearer credential is not configured"
        case .network:
            return "Registration network request failed"
        case let .invalidResponse(status):
            return "Registration returned HTTP status \(status)"
        case .invalidURL:
            return "Registration URL is invalid"
        case .insecureURL:
            return "Registration URL must use HTTPS"
        }
    }
}

/// Serializes token callbacks and coalesces duplicate callbacks while keeping
/// the keychain update behind the successful server response.
public actor DeviceRegistrar {
    private struct InFlight {
        let token: String
        let task: Task<Void, Error>
    }

    private let credentials: KeychainStore
    private let registrationAPI: any DeviceRegistrationAPI
    private let deviceIDGenerator: any DeviceIDGenerator
    private let environment: DeviceEnvironment
    private var inFlight: InFlight?

    public init(
        credentials: KeychainStore,
        registrationAPI: any DeviceRegistrationAPI,
        deviceIDGenerator: any DeviceIDGenerator = RandomDeviceIDGenerator(),
        environment: DeviceEnvironment = .current) {
        self.credentials = credentials
        self.registrationAPI = registrationAPI
        self.deviceIDGenerator = deviceIDGenerator
        self.environment = environment
    }

    public func didRegisterForRemoteNotifications(token: Data) async throws {
        let tokenString = token.map { String(format: "%02x", $0) }.joined()

        while true {
            if let current = inFlight {
                if current.token == tokenString {
                    try await current.task.value
                    return
                }
                _ = try? await current.task.value
                if inFlight?.token == current.token {
                    inFlight = nil
                }
                continue
            }

            if try credentials.apnsToken() == tokenString {
                return
            }

            let credentials = self.credentials
            let registrationAPI = self.registrationAPI
            let deviceIDGenerator = self.deviceIDGenerator
            let environment = self.environment
            let task = Task { () throws -> Void in
                let deviceID: UUID
                if let storedID = try credentials.deviceID() {
                    deviceID = storedID
                } else {
                    let generatedID = deviceIDGenerator.makeDeviceID()
                    try credentials.setDeviceID(generatedID)
                    deviceID = generatedID
                }

                guard let bearerToken = try credentials.bearerToken(), !bearerToken.isEmpty else {
                    throw RegistrationError.missingBearerToken
                }

                let request = DeviceRegistrationRequest(
                    deviceID: deviceID.uuidString,
                    apnsToken: tokenString,
                    environment: environment)
                try await registrationAPI.register(request, bearerToken: bearerToken)
                try credentials.setAPNsToken(tokenString)
            }
            inFlight = InFlight(token: tokenString, task: task)

            do {
                try await task.value
                if inFlight?.token == tokenString {
                    inFlight = nil
                }
                return
            } catch {
                if inFlight?.token == tokenString {
                    inFlight = nil
                }
                throw error
            }
        }
    }
}

public final class URLSessionDeviceRegistrationAPI: DeviceRegistrationAPI, @unchecked Sendable {
    private let endpoint: URL
    private let session: URLSession

    public init(
        baseURL: URL,
        session: URLSession? = nil,
        allowLocalhostHTTP: Bool = false) throws {
        let validatedURL = try DevBootstrapService.validatedServerURL(
            baseURL,
            allowLocalhostHTTP: allowLocalhostHTTP)
        self.endpoint = validatedURL.appendingPathComponent("v1/devices/register")
        if let session {
            self.session = session
        } else {
            self.session = DevBootstrapService.makeEphemeralSession()
        }
    }

    public func register(_ request: DeviceRegistrationRequest, bearerToken: String) async throws {
        var urlRequest = URLRequest(url: endpoint)
        urlRequest.httpMethod = "POST"
        urlRequest.setValue("application/json", forHTTPHeaderField: "Content-Type")
        urlRequest.setValue("Bearer \(bearerToken)", forHTTPHeaderField: "Authorization")
        urlRequest.httpBody = try JSONEncoder().encode(request)

        let response: URLResponse
        do {
            (_, response) = try await session.data(for: urlRequest)
        } catch {
            throw RegistrationError.network
        }
        guard let httpResponse = response as? HTTPURLResponse else {
            throw RegistrationError.network
        }
        guard (200..<300).contains(httpResponse.statusCode) else {
            throw RegistrationError.invalidResponse(httpResponse.statusCode)
        }
    }
}
