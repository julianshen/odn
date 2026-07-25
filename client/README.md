# MessageReplica iOS client

The client is an XcodeGen project containing the SwiftUI app, a notification
service extension, and the shared `MessageClientCore` package.

## Configure

1. Install XcodeGen and run `xcodegen generate` in this directory.
2. Replace the example bundle identifiers in `project.yml`.
3. Replace the App Group in `ClientEnvironment.swift` and both entitlement
   files. Replace the Keychain group in both `Info.plist` and entitlement
   files.
4. Set `DEVELOPMENT_TEAM` in `project.yml`.
5. Replace `MessageServerURL` in both `Info.plist` files with the HTTPS URL of
   the deployed server.
6. Enable Push Notifications for the containing app. Enable the shared App
   Group and Keychain group for both the app and extension. Add the Critical
   Alerts entitlement only after Apple approves it for the app.

The bearer token is entered in Settings and stored in the shared Keychain. The
server URL and token must be configured before device registration or sync can
succeed.

## Verify

```sh
swift test
xcodebuild \
  -project MessageReplica.xcodeproj \
  -scheme MessageReplica \
  -sdk iphonesimulator \
  -destination 'generic/platform=iOS Simulator' \
  CODE_SIGNING_ALLOWED=NO \
  build
```
