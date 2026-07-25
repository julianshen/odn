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
    var lastError: String?

    let store: MessageStore
    let credentials: CredentialStore
    let api: APIClient
    let syncEngine: SyncEngine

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
            refreshLocal()
        } catch {
            fatalError("Client configuration failed: \(error)")
        }
    }

    func activate() async {
        await requestNotifications()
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
                environment: .sandbox
            )
            try credentials.set(tokenHex, for: .apnsToken)
            await synchronize()
        } catch {
            lastError = error.localizedDescription
        }
    }

    func messages(in conversationID: UUID) -> [StoredMessage] {
        (try? store.messages(in: conversationID)) ?? []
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
            if let token = try credentials.value(for: .bearerToken) {
                await syncEngine.flushOutbox(token: token)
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

    private func refreshLocal() {
        conversations = (try? store.conversations()) ?? []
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
