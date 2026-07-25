import Foundation
import Testing
@testable import MessageClientCore

struct PushPayloadTests {
    @Test("Decodes APNs message payload timestamps and truncation")
    func decodesPayload() throws {
        let messageID = UUID()
        let conversationID = UUID()
        let payload: [AnyHashable: Any] = [
            "m": [
                "message_id": messageID.uuidString,
                "conversation_id": conversationID.uuidString,
                "sender_handle": "alice",
                "sent_at": 1_737_700_000,
                "seq": 42,
                "sound_name": "alice.caf",
                "truncated": true,
            ],
        ]

        let decoded = try PushMessagePayload(userInfo: payload)

        #expect(decoded.messageID == messageID)
        #expect(decoded.conversationID == conversationID)
        #expect(decoded.sequence == 42)
        #expect(decoded.body == nil)
        #expect(decoded.isTruncated)
        #expect(decoded.soundName == "alice.caf")
    }

    @Test("Decodes the visible body from a server-shaped APNs alert")
    func decodesServerAlertBody() throws {
        let payload: [AnyHashable: Any] = [
            "aps": [
                "alert": [
                    "title": "alice",
                    "body": "hello from APNs",
                ],
                "sound": "default",
                "mutable-content": 1,
            ],
            "m": [
                "message_id": UUID().uuidString,
                "conversation_id": UUID().uuidString,
                "sender_handle": "alice",
                "sent_at": 1_737_700_000,
                "seq": 1,
                "truncated": false,
            ],
        ]

        let decoded = try PushMessagePayload(userInfo: payload)

        #expect(decoded.body == "hello from APNs")
        #expect(decoded.incoming().body == "hello from APNs")
        #expect(decoded.soundName == "default")
    }

    @Test("Malformed identifiers are rejected")
    func rejectsMalformedPayload() {
        #expect(throws: PushPayloadError.self) {
            try PushMessagePayload(userInfo: ["m": ["message_id": "not-a-uuid"]])
        }
    }
}
