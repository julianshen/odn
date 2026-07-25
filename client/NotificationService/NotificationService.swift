import MessageClientCore
import UserNotifications

final class NotificationService: UNNotificationServiceExtension {
    private var context: NotificationContext?

    override func didReceive(
        _ request: UNNotificationRequest,
        withContentHandler contentHandler: @escaping (UNNotificationContent) -> Void
    ) {
        guard let content = request.content.mutableCopy() as? UNMutableNotificationContent else {
            contentHandler(request.content)
            return
        }
        let context = NotificationContext(content: content, handler: contentHandler)
        self.context = context

        guard let payload = try? PushMessagePayload(userInfo: request.content.userInfo) else {
            context.finish()
            return
        }

        Task {
            let result = await NotificationProcessor.process(payload)
            let soundName = result.soundName
            if let soundName {
                let name = UNNotificationSoundName(rawValue: soundName)
                context.content.sound = result.isCritical
                    ? .criticalSoundNamed(name, withAudioVolume: 1)
                    : UNNotificationSound(named: name)
            } else {
                context.content.sound = .default
            }
            context.finish()
        }
    }

    override func serviceExtensionTimeWillExpire() {
        context?.finish()
        context = nil
    }
}

private final class NotificationContext: @unchecked Sendable {
    let content: UNMutableNotificationContent
    private let handler: (UNNotificationContent) -> Void
    private let lock = NSLock()
    private var finished = false

    init(
        content: UNMutableNotificationContent,
        handler: @escaping (UNNotificationContent) -> Void
    ) {
        self.content = content
        self.handler = handler
    }

    func finish() {
        lock.lock()
        guard !finished else {
            lock.unlock()
            return
        }
        finished = true
        lock.unlock()
        handler(content)
    }
}

private struct NotificationResult: Sendable {
    let soundName: String?
    let isCritical: Bool
}

private enum NotificationProcessor {
    static func process(_ payload: PushMessagePayload) async -> NotificationResult {
        do {
            var body = payload.body
            if payload.isTruncated,
               let token = try CredentialStore(
                   accessGroup: ClientEnvironment.keychainAccessGroup
               ).value(for: .bearerToken),
               let value = Bundle.main.object(
                   forInfoDictionaryKey: "MessageServerURL"
               ) as? String,
               let url = URL(string: value) {
                let configuration = URLSessionConfiguration.ephemeral
                configuration.timeoutIntervalForRequest = 5
                configuration.timeoutIntervalForResource = 7
                let api = try APIClient(
                    baseURL: url,
                    session: URLSession(configuration: configuration)
                )
                body = try await api.message(token: token, id: payload.messageID).body
            }
            let store = try MessageStore(location: .file(ClientEnvironment.databaseURL()))
            try store.ingest(payload.incoming(body: body))
            let localTone = try store.tone(for: payload.conversationID)
            let credentials = CredentialStore(
                accessGroup: ClientEnvironment.keychainAccessGroup
            )
            let critical = (try? credentials.value(for: .criticalSoundEnabled)) == "true"
            return NotificationResult(
                soundName: localTone ?? payload.soundName,
                isCritical: critical
            )
        } catch {
            // BFU and fetch failures degrade to a placeholder/default tone.
            if let store = try? MessageStore(
                location: .file(ClientEnvironment.databaseURL())
            ) {
                try? store.ingest(payload.incoming())
            }
            return NotificationResult(soundName: nil, isCritical: false)
        }
    }
}
