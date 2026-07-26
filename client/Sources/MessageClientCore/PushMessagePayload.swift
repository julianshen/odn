import Foundation

public enum PushPayloadError: Error, Equatable {
    case missingMessage
    case invalidField(String)
}

public struct PushMessagePayload: Equatable, Sendable {
    public let messageID: UUID
    public let conversationID: UUID
    public let senderHandle: String
    public let body: String?
    public let sentAt: Date
    public let sequence: Int64
    public let soundName: String?
    public let isTruncated: Bool

    public init(userInfo: [AnyHashable: Any]) throws {
        guard let message = userInfo["m"] as? [String: Any] else {
            throw PushPayloadError.missingMessage
        }
        guard
            let messageIDString = message["message_id"] as? String,
            let messageID = UUID(uuidString: messageIDString)
        else {
            throw PushPayloadError.invalidField("message_id")
        }
        guard
            let conversationIDString = message["conversation_id"] as? String,
            let conversationID = UUID(uuidString: conversationIDString)
        else {
            throw PushPayloadError.invalidField("conversation_id")
        }
        guard let senderHandle = message["sender_handle"] as? String else {
            throw PushPayloadError.invalidField("sender_handle")
        }
        guard let sequence = Self.int64(message["seq"]) else {
            throw PushPayloadError.invalidField("seq")
        }
        guard let timestamp = Self.timeInterval(message["sent_at"]) else {
            throw PushPayloadError.invalidField("sent_at")
        }

        self.messageID = messageID
        self.conversationID = conversationID
        self.senderHandle = senderHandle
        let aps = userInfo["aps"] as? [String: Any]
        let alert = aps?["alert"] as? [String: Any]
        body = (message["body"] as? String) ?? (alert?["body"] as? String)
        sentAt = Date(timeIntervalSince1970: timestamp)
        self.sequence = sequence
        soundName = (message["sound_name"] as? String) ?? (aps?["sound"] as? String)
        isTruncated = message["truncated"] as? Bool ?? false
    }

    public func incoming(body replacementBody: String? = nil) -> IncomingMessage {
        IncomingMessage(
            id: messageID,
            conversationID: conversationID,
            senderHandle: senderHandle,
            body: replacementBody ?? body,
            sentAt: sentAt,
            receivedAt: Date(),
            sequence: sequence,
            source: .push
        )
    }

    private static func int64(_ value: Any?) -> Int64? {
        if let value = value as? Int64 { return value }
        if let value = value as? Int { return Int64(value) }
        if let value = value as? NSNumber { return value.int64Value }
        return nil
    }

    private static func timeInterval(_ value: Any?) -> TimeInterval? {
        if let value = value as? TimeInterval { return value }
        if let value = value as? Int { return TimeInterval(value) }
        if let value = value as? NSNumber { return value.doubleValue }
        return nil
    }
}
