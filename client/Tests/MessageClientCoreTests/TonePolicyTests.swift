import Testing
@testable import MessageClientCore

struct TonePolicyTests {
    @Test(arguments: ["caf", "aif", "wav", "CAF"])
    func acceptsSupportedContainers(extension fileExtension: String) {
        #expect(TonePolicy.isSupported(fileExtension: fileExtension))
    }

    @Test(arguments: ["mp3", "m4a", "aac", ""])
    func rejectsUnsupportedContainers(extension fileExtension: String) {
        #expect(!TonePolicy.isSupported(fileExtension: fileExtension))
    }

    @Test("Notification sounds may not exceed thirty seconds")
    func validatesDuration() {
        #expect(TonePolicy.isValid(duration: 30))
        #expect(!TonePolicy.isValid(duration: 30.01))
        #expect(!TonePolicy.isValid(duration: 0))
    }
}
