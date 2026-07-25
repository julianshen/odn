import SwiftUI
import UIKit

@main
struct MessageReplicaApp: App {
    @State private var model = AppModel()
    @UIApplicationDelegateAdaptor(AppDelegate.self) private var delegate
    @Environment(\.scenePhase) private var scenePhase

    var body: some Scene {
        WindowGroup {
            ConversationListView()
                .environment(model)
                .task {
                    delegate.model = model
                    await model.activate()
                }
                .onChange(of: scenePhase) { _, phase in
                    guard phase == .active else { return }
                    Task { await model.synchronize() }
                }
        }
    }
}

final class AppDelegate: NSObject, UIApplicationDelegate {
    weak var model: AppModel?

    func application(
        _ application: UIApplication,
        didRegisterForRemoteNotificationsWithDeviceToken deviceToken: Data
    ) {
        Task { @MainActor in await model?.registerAPNsToken(deviceToken) }
    }
}
