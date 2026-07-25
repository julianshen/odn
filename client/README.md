# MessageReplica iOS client

The client is an XcodeGen project containing the SwiftUI app, a notification
service extension, and the shared `MessageClientCore` package.

## Configure

1. Install XcodeGen and run `xcodegen generate` in this directory.
2. Replace the example bundle identifiers, App Group, and Keychain group in
   `project.yml`, both entitlement files, and `ClientEnvironment.swift`.
3. Set `DEVELOPMENT_TEAM` in `project.yml`.
4. Replace `MessageServerURL` in both `Info.plist` files with the HTTPS URL of
   the deployed server.
5. Enable the App Group and Push Notifications capabilities for both App IDs
   in the Apple Developer portal. Add the Critical Alerts entitlement only
   after Apple approves it for the app.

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
