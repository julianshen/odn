import Foundation
#if canImport(FoundationNetworking)
import FoundationNetworking
#endif

public enum APIError: Error, Equatable {
    case insecureTransport
    case invalidResponse
    case server(status: Int, code: String, detail: String)
}

public enum DeviceEnvironment: String, Codable, Sendable {
    case sandbox
    case production
}

public struct SyncEnvelope: Decodable, Sendable {
    public let messages: [SyncMessage]
}

public struct SyncMessage: Decodable, Sendable {
    public let messageID: UUID
    public let conversationID: UUID
    public let senderHandle: String
    public let body: String
    public let sentAt: Date
    public let receivedAt: Date
    public let sequence: Int64

    enum CodingKeys: String, CodingKey {
        case messageID = "message_id"
        case conversationID = "conversation_id"
        case senderHandle = "sender_handle"
        case body
        case sentAt = "sent_at"
        case receivedAt = "received_at"
        case sequence = "seq"
    }

    public var incoming: IncomingMessage {
        IncomingMessage(
            id: messageID,
            conversationID: conversationID,
            senderHandle: senderHandle,
            body: body,
            sentAt: sentAt,
            receivedAt: receivedAt,
            sequence: sequence,
            source: .sync
        )
    }
}

public struct APIConversation: Decodable, Identifiable, Sendable {
    public let id: UUID
    public let memberHandles: [String]

    enum CodingKeys: String, CodingKey {
        case id = "conversation_id"
        case memberHandles = "member_handles"
    }
}

public struct ConversationsEnvelope: Decodable, Sendable {
    public let conversations: [APIConversation]
}

public struct FullMessage: Decodable, Sendable {
    public let messageID: UUID
    public let conversationID: UUID
    public let body: String
    public let sentAt: Date
    public let receivedAt: Date

    enum CodingKeys: String, CodingKey {
        case messageID = "message_id"
        case conversationID = "conversation_id"
        case body
        case sentAt = "sent_at"
        case receivedAt = "received_at"
    }
}

public enum APIRequest {
    public static func sync(
        baseURL: URL,
        bearerToken: String,
        deviceID: UUID,
        since: Int64,
        limit: Int
    ) throws -> URLRequest {
        var components = URLComponents(
            url: baseURL.appending(path: "v1/sync"),
            resolvingAgainstBaseURL: false
        )
        components?.queryItems = [
            URLQueryItem(name: "device_id", value: deviceID.uuidString),
            URLQueryItem(name: "since", value: String(since)),
            URLQueryItem(name: "limit", value: String(limit)),
        ]
        guard let url = components?.url else { throw APIError.invalidResponse }
        return authorized(url: url, method: "GET", token: bearerToken)
    }

    static func authorized(
        url: URL,
        method: String,
        token: String,
        body: Data? = nil
    ) -> URLRequest {
        var request = URLRequest(url: url)
        request.httpMethod = method
        request.httpBody = body
        request.setValue("Bearer \(token)", forHTTPHeaderField: "Authorization")
        if body != nil {
            request.setValue("application/json", forHTTPHeaderField: "Content-Type")
        }
        return request
    }
}

public protocol MessagingAPI: Sendable {
    func sync(
        token: String,
        deviceID: UUID,
        since: Int64,
        limit: Int
    ) async throws -> [IncomingMessage]
    func acknowledge(token: String, deviceID: UUID, sequence: Int64) async throws
    func send(token: String, message: OutboxMessage) async throws
}

public actor APIClient: MessagingAPI {
    private let baseURL: URL
    private let session: URLSession
    private let encoder: JSONEncoder
    private let decoder: JSONDecoder

    public init(baseURL: URL, session: URLSession? = nil) throws {
        guard baseURL.scheme?.lowercased() == "https" else {
            throw APIError.insecureTransport
        }
        self.baseURL = baseURL
        self.session = session ?? URLSession(
            configuration: Self.secureSessionConfiguration()
        )
        encoder = JSONEncoder()
        decoder = JSONDecoder()
        encoder.dateEncodingStrategy = .iso8601
        decoder.dateDecodingStrategy = .iso8601
    }

    public nonisolated static func secureSessionConfiguration() -> URLSessionConfiguration {
        let configuration = URLSessionConfiguration.default
        configuration.tlsMinimumSupportedProtocolVersion = .TLSv13
        return configuration
    }

    public func register(
        token: String,
        deviceID: UUID,
        apnsToken: String,
        environment: DeviceEnvironment
    ) async throws -> Int64 {
        struct Body: Encodable {
            let deviceID: UUID
            let apnsToken: String
            let environment: DeviceEnvironment
            enum CodingKeys: String, CodingKey {
                case deviceID = "device_id"
                case apnsToken = "apns_token"
                case environment = "env"
            }
        }
        struct Response: Decodable {
            let lastSeenSequence: Int64
            enum CodingKeys: String, CodingKey {
                case lastSeenSequence = "last_seen_seq"
            }
        }
        let response: Response = try await post(
            "v1/devices/register",
            token: token,
            body: Body(deviceID: deviceID, apnsToken: apnsToken, environment: environment)
        )
        return response.lastSeenSequence
    }

    public func sync(
        token: String,
        deviceID: UUID,
        since: Int64,
        limit: Int = 100
    ) async throws -> [IncomingMessage] {
        let request = try APIRequest.sync(
            baseURL: baseURL,
            bearerToken: token,
            deviceID: deviceID,
            since: since,
            limit: limit
        )
        let envelope: SyncEnvelope = try await perform(request)
        return envelope.messages.map(\.incoming)
    }

    public func acknowledge(token: String, deviceID: UUID, sequence: Int64) async throws {
        struct Body: Encodable {
            let deviceID: UUID
            let sequence: Int64
            enum CodingKeys: String, CodingKey {
                case deviceID = "device_id"
                case sequence = "last_seen_seq"
            }
        }
        let _: EmptyResponse = try await post(
            "v1/devices/ack",
            token: token,
            body: Body(deviceID: deviceID, sequence: sequence)
        )
    }

    public func unregister(token: String, deviceID: UUID) async throws {
        struct Body: Encodable {
            let deviceID: UUID
            enum CodingKeys: String, CodingKey { case deviceID = "device_id" }
        }
        let _: EmptyResponse = try await post(
            "v1/devices/unregister",
            token: token,
            body: Body(deviceID: deviceID)
        )
    }

    public func send(
        token: String,
        message: OutboxMessage
    ) async throws {
        struct Body: Encodable {
            let messageID: UUID
            let conversationID: UUID
            let body: String
            let sentAt: Date
            enum CodingKeys: String, CodingKey {
                case messageID = "message_id"
                case conversationID = "conversation_id"
                case body
                case sentAt = "sent_at"
            }
        }
        struct Response: Decodable { let receivedAt: Date
            enum CodingKeys: String, CodingKey { case receivedAt = "received_at" }
        }
        let _: Response = try await post(
            "v1/messages",
            token: token,
            body: Body(
                messageID: message.id,
                conversationID: message.conversationID,
                body: message.body,
                sentAt: message.createdAt
            )
        )
    }

    public func conversations(token: String) async throws -> [APIConversation] {
        let request = APIRequest.authorized(
            url: baseURL.appending(path: "v1/conversations"),
            method: "GET",
            token: token
        )
        let envelope: ConversationsEnvelope = try await perform(request)
        return envelope.conversations
    }

    public func message(token: String, id: UUID) async throws -> FullMessage {
        let request = APIRequest.authorized(
            url: baseURL.appending(path: "v1/messages/\(id.uuidString)"),
            method: "GET",
            token: token
        )
        return try await perform(request)
    }

    public func createConversation(token: String, handles: [String]) async throws -> UUID {
        struct Body: Encodable {
            let handles: [String]
            enum CodingKeys: String, CodingKey { case handles = "member_handles" }
        }
        struct Response: Decodable {
            let id: UUID
            enum CodingKeys: String, CodingKey { case id = "conversation_id" }
        }
        let response: Response = try await post(
            "v1/conversations",
            token: token,
            body: Body(handles: handles)
        )
        return response.id
    }

    private func post<Body: Encodable, Response: Decodable>(
        _ path: String,
        token: String,
        body: Body
    ) async throws -> Response {
        let data = try encoder.encode(body)
        let request = APIRequest.authorized(
            url: baseURL.appending(path: path),
            method: "POST",
            token: token,
            body: data
        )
        return try await perform(request)
    }

    private func perform<Response: Decodable>(_ request: URLRequest) async throws -> Response {
        let (data, response) = try await session.data(for: request)
        guard let http = response as? HTTPURLResponse else {
            throw APIError.invalidResponse
        }
        guard (200..<300).contains(http.statusCode) else {
            let body = try? decoder.decode(ErrorBody.self, from: data)
            throw APIError.server(
                status: http.statusCode,
                code: body?.error ?? "unknown",
                detail: body?.detail ?? "Request failed"
            )
        }
        if data.isEmpty || data == Data("{}".utf8) {
            guard let empty = EmptyResponse() as? Response else {
                throw APIError.invalidResponse
            }
            return empty
        }
        return try decoder.decode(Response.self, from: data)
    }
}

private struct EmptyResponse: Codable {}
private struct ErrorBody: Decodable {
    let error: String
    let detail: String
}
