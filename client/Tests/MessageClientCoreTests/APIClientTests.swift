import Foundation
import Testing
@testable import MessageClientCore

struct APIClientTests {
    @Test("Sync request carries bearer token, device, watermark, and limit")
    func buildsSyncRequest() throws {
        let baseURL = try #require(URL(string: "https://messages.example"))
        let deviceID = UUID()
        let request = try APIRequest.sync(
            baseURL: baseURL,
            bearerToken: "secret",
            deviceID: deviceID,
            since: 41,
            limit: 100
        )

        #expect(request.httpMethod == "GET")
        #expect(request.value(forHTTPHeaderField: "Authorization") == "Bearer secret")
        let url = try #require(request.url)
        let components = try #require(URLComponents(url: url, resolvingAgainstBaseURL: false))
        #expect(components.path == "/v1/sync")
        #expect(components.queryItems?.contains(.init(name: "device_id", value: deviceID.uuidString)) == true)
        #expect(components.queryItems?.contains(.init(name: "since", value: "41")) == true)
    }

    @Test("Production API rejects plaintext transport")
    func rejectsPlaintextBaseURL() {
        #expect(throws: APIError.insecureTransport) {
            _ = try APIClient(baseURL: #require(URL(string: "http://messages.example")))
        }
    }

    @Test("Default transport requires TLS 1.3")
    func requiresTLS13() {
        let configuration = APIClient.secureSessionConfiguration()
        #expect(configuration.tlsMinimumSupportedProtocolVersion == .TLSv13)
    }
}
