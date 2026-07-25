import Foundation
import Shared

public struct DevTokenResponse: Decodable, Sendable {
    public let token: String
}

public struct DevBootstrapService: Sendable {
    private let credentials: KeychainStore
    private let session: URLSession
    private let allowLocalhostHTTP: Bool

    public init(
        credentials: KeychainStore,
        session: URLSession? = nil,
        allowLocalhostHTTP: Bool = false) {
        self.credentials = credentials
        self.allowLocalhostHTTP = allowLocalhostHTTP
        if let session {
            self.session = session
        } else {
            self.session = URLSession(configuration: Self.ephemeralSessionConfiguration())
        }
    }

    static func ephemeralSessionConfiguration() -> URLSessionConfiguration {
        let configuration = URLSessionConfiguration.ephemeral
        configuration.waitsForConnectivity = false
        configuration.tlsMinimumSupportedProtocolVersion = .TLSv13
        return configuration
    }

    static func makeEphemeralSession() -> URLSession {
        URLSession(configuration: ephemeralSessionConfiguration())
    }

    /// Dev-only bootstrap for the minimal settings integration. The URL and
    /// handle remain transient; only the returned bearer token is persisted.
    public func bootstrap(handle: String, serverURL: URL) async throws {
        let baseURL = try Self.validatedServerURL(serverURL, allowLocalhostHTTP: allowLocalhostHTTP)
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
            throw RegistrationError.network
        }
        guard !token.token.isEmpty else {
            throw RegistrationError.network
        }
        try credentials.setBearerToken(token.token)
    }

    public static func validatedServerURL(_ url: URL, allowLocalhostHTTP: Bool) throws -> URL {
        guard let scheme = url.scheme?.lowercased(), let host = url.host else {
            throw RegistrationError.invalidURL
        }
        if scheme == "https" {
            return url
        }
        let localhostHosts = ["localhost", "127.0.0.1", "::1"]
        guard scheme == "http", allowLocalhostHTTP,
              localhostHosts.contains(host.lowercased()) else {
            throw RegistrationError.insecureURL
        }
        return url
    }
}
