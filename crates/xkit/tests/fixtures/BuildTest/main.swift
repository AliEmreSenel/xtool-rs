import AppIntents

// The intent the build's App Intents metadata registers.
struct Greet: AppIntent {
    static let title: LocalizedStringResource = "Greet"
    @Parameter(title: "Name") var name: String

    func perform() async throws -> some IntentResult {
        .result()
    }
}

print("hello from BuildTest")
