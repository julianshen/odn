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
            let soundName = await NotificationProcessor.process(payload)
            if let soundName {
                context.content.sound = UNNotificationSound(
                    named: UNNotificationSoundName(rawValue: soundName)
                )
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

private enum NotificationProcessor {
    static func process(_ payload: PushMessagePayload) async -> String? {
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
            return payload.soundName
        } catch {
            // BFU and fetch failures degrade to a placeholder/default tone.
            if let store = try? MessageStore(
                location: .file(ClientEnvironment.databaseURL())
            ) {
                try? store.ingest(payload.incoming())
            }
            return nil
        }
    }
}
