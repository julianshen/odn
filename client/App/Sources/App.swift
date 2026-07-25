import Foundation
import SwiftUI
import UIKit
import UserNotifications
import Shared

@MainActor
final class AppDelegate: NSObject, UIApplicationDelegate {
    private let registrar: any APNsTokenRegistrar

    override init() {
        self.registrar = AppDelegate.makeDefaultRegistrar()
        super.init()
    }

    init(registrar: any APNsTokenRegistrar) {
        self.registrar = registrar
        super.init()
    }

    func application(
        _ application: UIApplication,
        didFinishLaunchingWithOptions launchOptions: [UIApplication.LaunchOptionsKey: Any]? = nil
    ) -> Bool {
        UNUserNotificationCenter.current().requestAuthorization(options: [.alert, .badge, .sound]) { _, _ in
            Task { @MainActor in
                application.registerForRemoteNotifications()
            }
        }
        return true
    }

    func application(
        _ application: UIApplication,
        didRegisterForRemoteNotificationsWithDeviceToken deviceToken: Data
    ) {
        let token = deviceToken.map { String(format: "%02x", $0) }.joined()
        Task {
            try? await registrar.registerAPNsToken(token)
        }
    }

    private static func makeDefaultRegistrar() -> any APNsTokenRegistrar {
        guard let value = Bundle.main.object(forInfoDictionaryKey: "ServerBaseURL") as? String,
              !value.isEmpty,
              let baseURL = URL(string: value),
              let api = try? URLSessionDeviceRegistrationAPI(baseURL: baseURL) else {
            return UnconfiguredAPNsTokenRegistrar()
        }
        return DeviceRegistrar(credentials: KeychainStore(), registrationAPI: api)
    }
}

private struct UnconfiguredAPNsTokenRegistrar: APNsTokenRegistrar {
    func registerAPNsToken(_ token: String) async throws {
        throw RegistrationError.invalidURL
    }
}

@main
struct IMessageReplicaApp: App {
    @UIApplicationDelegateAdaptor(AppDelegate.self) private var appDelegate

    var body: some Scene {
        WindowGroup {
            Text("iMessage Replica")
        }
    }
}
