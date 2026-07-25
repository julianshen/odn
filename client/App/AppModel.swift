import Foundation
import MessageClientCore
import Observation
import UIKit
import UserNotifications

@MainActor
@Observable
final class AppModel {
    private(set) var conversations: [ConversationSummary] = []
    private(set) var isSynchronizing = false
    private(set) var criticalSoundEnabled = false
    private(set) var dataRevision = 0
    var lastError: String?

    let store: MessageStore
    let credentials: CredentialStore
    let api: APIClient
    let syncEngine: SyncEngine
    let toneManager: ToneManager

    init() {
        do {
            let store = try MessageStore(location: .file(ClientEnvironment.databaseURL()))
            let credentials = CredentialStore(
                accessGroup: ClientEnvironment.keychainAccessGroup
            )
            guard
                let value = Bundle.main.object(
                    forInfoDictionaryKey: "MessageServerURL"
                ) as? String,
                let baseURL = URL(string: value)
            else { throw APIError.invalidResponse }
            let api = try APIClient(baseURL: baseURL)
            self.store = store
            self.credentials = credentials
            self.api = api
            syncEngine = SyncEngine(store: store, api: api)
            toneManager = try ToneManager(containerURL: ClientEnvironment.containerURL())
            criticalSoundEnabled =
                (try? credentials.value(for: .criticalSoundEnabled)) == "true"
            refreshLocal()
        } catch {
            fatalError("Client configuration failed: \(error)")
        }
    }

    func activate() async {
        await requestNotifications()
        let settings = await UNUserNotificationCenter.current().notificationSettings()
        if criticalSoundEnabled && settings.criticalAlertSetting != .enabled {
            criticalSoundEnabled = false
            try? credentials.set("false", for: .criticalSoundEnabled)
        }
        await synchronize()
    }

    func synchronize() async {
        guard let token = try? credentials.value(for: .bearerToken) else {
            refreshLocal()
            return
        }
        isSynchronizing = true
        defer { isSynchronizing = false }
        do {
            let deviceID = try credentials.deviceID()
            let remoteConversations = try await api.conversations(token: token)
            for conversation in remoteConversations {
                try store.upsertConversation(
                    id: conversation.id,
                    memberHandles: conversation.memberHandles
                )
            }
            try await syncEngine.synchronize(token: token, deviceID: deviceID)
            await syncEngine.flushOutbox(token: token)
            refreshLocal()
        } catch {
            lastError = error.localizedDescription
        }
    }

    func saveBearerToken(_ token: String) async {
        do {
            try credentials.set(token, for: .bearerToken)
            await synchronize()
        } catch {
            lastError = error.localizedDescription
        }
    }

    func registerAPNsToken(_ data: Data) async {
        let tokenHex = data.map { String(format: "%02x", $0) }.joined()
        guard let bearer = try? credentials.value(for: .bearerToken) else {
            return
        }
        do {
            _ = try await api.register(
                token: bearer,
                deviceID: credentials.deviceID(),
                apnsToken: tokenHex,
                environment: {
                    #if DEBUG
                    .sandbox
                    #else
                    .production
                    #endif
                }()
            )
            try credentials.set(tokenHex, for: .apnsToken)
            await synchronize()
        } catch {
            lastError = error.localizedDescription
        }
    }

    func messages(in conversationID: UUID) -> [StoredMessage] {
        _ = dataRevision
        return (try? store.messages(in: conversationID)) ?? []
    }

    func markRead(_ conversationID: UUID) {
        do {
            try store.markRead(conversationID: conversationID)
            refreshLocal()
        } catch {
            lastError = error.localizedDescription
        }
    }

    func send(_ body: String, in conversationID: UUID) async {
        let id = UUID()
        do {
            try store.enqueue(
                id: id,
                conversationID: conversationID,
                body: body,
                createdAt: Date()
            )
            refreshLocal()
            if let token = try credentials.value(for: .bearerToken) {
                await syncEngine.flushOutbox(token: token)
                refreshLocal()
            }
        } catch {
            lastError = error.localizedDescription
        }
    }

    func createConversation(handles: [String]) async {
        guard let token = try? credentials.value(for: .bearerToken) else { return }
        do {
            let id = try await api.createConversation(token: token, handles: handles)
            try store.upsertConversation(id: id, memberHandles: handles)
            refreshLocal()
        } catch {
            lastError = error.localizedDescription
        }
    }

    func importTone(from url: URL, for conversationID: UUID) async {
        let scoped = url.startAccessingSecurityScopedResource()
        defer { if scoped { url.stopAccessingSecurityScopedResource() } }
        do {
            let filename = try await toneManager.importTone(from: url)
            try store.setTone(filename, for: conversationID)
        } catch {
            lastError = error.localizedDescription
        }
    }

    func setCriticalSounds(_ enabled: Bool) async {
        do {
            if enabled {
                _ = try await UNUserNotificationCenter.current()
                    .requestAuthorization(options: [.alert, .sound, .criticalAlert])
                let settings = await UNUserNotificationCenter.current().notificationSettings()
                criticalSoundEnabled = settings.criticalAlertSetting == .enabled
            } else {
                criticalSoundEnabled = false
            }
            try credentials.set(
                criticalSoundEnabled ? "true" : "false",
                for: .criticalSoundEnabled
            )
        } catch {
            criticalSoundEnabled = false
            try? credentials.set("false", for: .criticalSoundEnabled)
            lastError = "Critical Alerts are unavailable. Standard notification sounds remain enabled."
        }
    }

    func signOut() async {
        do {
            if let token = try credentials.value(for: .bearerToken) {
                try await api.unregister(
                    token: token,
                    deviceID: credentials.deviceID()
                )
            }
            try credentials.removeAll()
            try store.resetAccountData()
            criticalSoundEnabled = false
            refreshLocal()
        } catch {
            lastError = error.localizedDescription
        }
    }

    private func refreshLocal() {
        conversations = (try? store.conversations()) ?? []
        dataRevision &+= 1
    }

    private func requestNotifications() async {
        do {
            let center = UNUserNotificationCenter.current()
            _ = try await center.requestAuthorization(options: [.alert, .badge, .sound])
            UIApplication.shared.registerForRemoteNotifications()
        } catch {
            lastError = error.localizedDescription
        }
    }
}
