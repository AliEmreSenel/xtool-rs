import AppIntents

// The intent the build's App Intents metadata registers.
struct Greet: AppIntent {
    static let title: LocalizedStringResource = "Greet"
    @Parameter(title: "Name") var name: String

    func perform() async throws -> some IntentResult {
        .result()
    }
}

// The shortcut the build's phrase model recognises.
struct Shortcuts: AppShortcutsProvider {
    static var appShortcuts: [AppShortcut] {
        AppShortcut(
            intent: Greet(),
            phrases: ["Greet in \(.applicationName)"],
            shortTitle: "Greet",
            systemImageName: "hand.wave"
        )
    }
}

print("hello from BuildTest")
