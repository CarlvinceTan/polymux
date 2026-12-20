import AppKit

// E2E hands a key to the window only once every app key monitor has passed on it. AppKit asks its own local
// monitors in no fixed order, so the app's are asked through KeyMonitor, newest first, before the fallback.
@main private struct KeyCheck {
    @MainActor static func main() {
        let app = NSApplication.shared
        app.setActivationPolicy(.prohibited)
        var fallen: [NSEvent.EventType] = []
        KeyMonitor.fallback = { event in
            fallen.append(event.type)
            return true
        }
        KeyMonitor.install()
        for round in 0..<100 {
            // Monitors come and go as panels open and close.
            var churn = (0..<(round % 7)).map { _ in KeyMonitor.add { $0 } }.shuffled()
            var asked: [String] = []
            let older = KeyMonitor.add { event in
                asked.append("older")
                return event
            }
            let panel = KeyMonitor.add { event in
                asked.append("panel")
                return event.keyCode == 53 ? nil : event
            }
            // Other code's AppKit monitors don't change who goes first.
            let bystander = NSEvent.addLocalMonitorForEvents(matching: .keyDown) { $0 }
            for _ in 0..<min(round % 3, churn.count) { KeyMonitor.remove(churn.removeLast()) }
            fallen = []
            send(.keyDown, 53)
            check(asked == ["panel"] && fallen.isEmpty, "Escape a monitor took must not reach the window (round \(round))")
            asked = []
            send(.keyDown, 0)
            send(.keyUp, 0)
            check(asked == ["panel", "older"], "Monitors must be asked newest first (round \(round))")
            check(fallen == [.keyDown, .keyUp], "Keys every monitor passed on must reach the window once (round \(round))")
            for monitor in [older, panel] + churn { KeyMonitor.remove(monitor) }
            bystander.map(NSEvent.removeMonitor)
        }
        print("ok")
    }

    @MainActor private static func send(_ type: NSEvent.EventType, _ code: UInt16) {
        let characters = code == 53 ? "\u{1b}" : "a"
        let event = NSEvent.keyEvent(with: type, location: .zero, modifierFlags: [], timestamp: 0, windowNumber: 0,
                                     context: nil, characters: characters, charactersIgnoringModifiers: characters,
                                     isARepeat: false, keyCode: code)!
        NSApp.sendEvent(event)
    }

    @MainActor private static func check(_ condition: @autoclosure () -> Bool, _ message: String) {
        guard condition() else { print("FAIL: \(message)"); exit(1) }
    }
}
