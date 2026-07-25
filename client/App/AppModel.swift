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
    let pendingRevocation: CredentialStore
    let api: APIClient
    let syncEngine: SyncEngine
    let toneManager: ToneManager

    init() {
        do {
            let store = try MessageStore(location: .file(ClientEnvironment.databaseURL()))
            let credentials = CredentialStore(
                accessGroup: ClientEnvironment.keychainAccessGroup
            )
            let pendingRevocation = CredentialStore(
                service: "com.example.MessageReplica.pending-revocation",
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
            self.pendingRevocation = pendingRevocation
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
        await retryPendingRevocation()
        let settings = await UNUserNotificationCenter.current().notificationSettings()
        if criticalSoundEnabled && settings.criticalAlertSetting != .enabled {
            criticalSoundEnabled = false
            try? credentials.set("false", for: .criticalSoundEnabled)
        }
        do {
            _ = try await registerStoredDeviceIfPossible()
            await synchronize()
        } catch {
            lastError = error.localizedDescription
        }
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
            _ = try await registerStoredDeviceIfPossible()
            await synchronize()
        } catch {
            lastError = error.localizedDescription
        }
    }

    func registerAPNsToken(_ data: Data) async {
        let tokenHex = data.map { String(format: "%02x", $0) }.joined()
        do {
            // APNs can deliver the token before the user has configured a
            // bearer token. Preserve it so saving credentials can complete
            // registration without waiting for another delegate callback.
            try credentials.set(tokenHex, for: .apnsToken)
        } catch {
            lastError = error.localizedDescription
            return
        }
        guard (try? credentials.value(for: .bearerToken)) != nil else {
            return
        }
        do {
            _ = try await registerStoredDeviceIfPossible()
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
        var remoteWarning: String?
        if let token = try? credentials.value(for: .bearerToken),
           let deviceID = try? credentials.deviceID() {
            do {
                try await api.unregister(
                    token: token,
                    deviceID: deviceID
                )
                try? pendingRevocation.removeAll()
            } catch {
                try? pendingRevocation.set(token, for: .bearerToken)
                try? pendingRevocation.set(deviceID.uuidString, for: .deviceID)
                remoteWarning =
                    "Signed out locally, but this device could not be revoked on the server."
            }
        }

        var localError: Error?
        do {
            try store.resetAccountData()
        } catch {
            localError = error
        }
        do {
            try credentials.removeAll()
        } catch {
            localError = localError ?? error
        }
        UIApplication.shared.unregisterForRemoteNotifications()
        criticalSoundEnabled = false
        refreshLocal()
        lastError = localError?.localizedDescription ?? remoteWarning
    }

    private func refreshLocal() {
        conversations = (try? store.conversations()) ?? []
        dataRevision &+= 1
    }

    private func registerStoredDeviceIfPossible() async throws -> Bool {
        guard let bearer = try credentials.value(for: .bearerToken),
              let apnsToken = try credentials.value(for: .apnsToken) else {
            return false
        }
        _ = try await api.register(
            token: bearer,
            deviceID: credentials.deviceID(),
            apnsToken: apnsToken,
            environment: {
                #if DEBUG
                .sandbox
                #else
                .production
                #endif
            }()
        )
        return true
    }

    private func retryPendingRevocation() async {
        guard
            let token = try? pendingRevocation.value(for: .bearerToken),
            let idValue = try? pendingRevocation.value(for: .deviceID),
            let deviceID = UUID(uuidString: idValue)
        else { return }
        do {
            try await api.unregister(token: token, deviceID: deviceID)
            try pendingRevocation.removeAll()
        } catch {
            // Keep the isolated revocation credentials for a later activation.
        }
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
