#if DEBUG
import Foundation
import Shared

public struct DevTokenResponse: Decodable, Sendable {
    public let token: String
}

/// Debug-only bootstrap for local development. This entire service is absent
/// from Release builds, including the /v1/dev/token endpoint string.
public struct DevBootstrapService: Sendable {
    private let credentials: KeychainStore
    private let session: URLSession

    public init(
        credentials: KeychainStore,
        session: URLSession? = nil) {
        self.credentials = credentials
        if let session {
            self.session = session
        } else {
            self.session = Self.makeEphemeralSession()
        }
    }

    static func ephemeralSessionConfiguration() -> URLSessionConfiguration {
        let configuration = URLSessionConfiguration.ephemeral
        configuration.waitsForConnectivity = false
        configuration.tlsMinimumSupportedProtocolVersion = .TLSv13
        return configuration
    }

    private static func makeEphemeralSession() -> URLSession {
        URLSession(configuration: ephemeralSessionConfiguration())
    }

    /// The URL and handle remain transient; only the returned bearer token is
    /// persisted.
    public func bootstrap(handle: String, serverURL: URL) async throws {
        let baseURL = try Self.validatedServerURL(serverURL)
        let endpoint = baseURL.appendingPathComponent("v1/dev/token")
        var request = URLRequest(url: endpoint)
        request.httpMethod = "POST"
        request.setValue("application/json", forHTTPHeaderField: "Content-Type")
        request.httpBody = try JSONEncoder().encode(["handle": handle])

        let data: Data
        let response: URLResponse
        do {
            (data, response) = try await session.data(for: request)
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
        let token: DevTokenResponse
        do {
            token = try JSONDecoder().decode(DevTokenResponse.self, from: data)
        } catch {
            throw RegistrationError.malformedResponse
        }
        guard !token.token.isEmpty else {
            throw RegistrationError.malformedResponse
        }
        try credentials.setBearerToken(token.token)
    }

    public static func validatedServerURL(_ url: URL) throws -> URL {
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
        let localhostHosts = ["localhost", "127.0.0.1", "::1"]
        guard scheme == "http", localhostHosts.contains(host.lowercased()) else {
            throw RegistrationError.insecureURL
        }
        return url
    }
}
#endif
