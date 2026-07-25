import MessageClientCore
import UserNotifications

final class NotificationService: UNNotificationServiceExtension {
    private var contentHandler: ((UNNotificationContent) -> Void)?
    private var bestAttemptContent: UNMutableNotificationContent?

    override func didReceive(
        _ request: UNNotificationRequest,
        withContentHandler contentHandler: @escaping (UNNotificationContent) -> Void
    ) {
        self.contentHandler = contentHandler
        bestAttemptContent = request.content.mutableCopy() as? UNMutableNotificationContent
        guard let content = bestAttemptContent else {
            contentHandler(request.content)
            return
        }

        do {
            let payload = try PushMessagePayload(userInfo: request.content.userInfo)
            let store = try MessageStore(location: .file(ClientEnvironment.databaseURL()))
            try store.ingest(payload.incoming())
            if let soundName = payload.soundName {
                content.sound = UNNotificationSound(
                    named: UNNotificationSoundName(rawValue: soundName)
                )
            }
        } catch {
            // BFU makes the AfterFirstUnlock database unavailable. The same
            // catch path also handles malformed payloads; catch-up sync is the
            // correctness backstop, and display is never suppressed.
            content.sound = .default
        }
        contentHandler(content)
        self.contentHandler = nil
    }

    override func serviceExtensionTimeWillExpire() {
        guard let contentHandler, let bestAttemptContent else { return }
        contentHandler(bestAttemptContent)
        self.contentHandler = nil
    }
}
