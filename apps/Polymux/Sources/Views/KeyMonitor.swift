#if os(macOS)
import AppKit

/// The app's local key monitors, asked newest first through one AppKit monitor: AppKit asks its own in no fixed order.
@MainActor
enum KeyMonitor {
    private final class Entry {
        let handler: (NSEvent) -> NSEvent?
        init(_ handler: @escaping (NSEvent) -> NSEvent?) { self.handler = handler }
    }

    private static var entries: [Entry] = []
    private static var installed: Any?
    #if DEBUG
    /// Gets each key no monitor took, key ups too; true when it handled the key.
    static var fallback: ((NSEvent) -> Bool)?
    #endif

    /// Adds a key-down monitor; a nil result takes the key.
    static func add(_ handler: @escaping (NSEvent) -> NSEvent?) -> Any {
        install()
        let entry = Entry(handler)
        entries.append(entry)
        return entry
    }

    /// Removes a monitor from `add`, or any other AppKit monitor.
    static func remove(_ monitor: Any) {
        if let entry = monitor as? Entry { entries.removeAll { $0 === entry } } else { NSEvent.removeMonitor(monitor) }
    }

    static func install() {
        guard installed == nil else { return }
        installed = NSEvent.addLocalMonitorForEvents(matching: [.keyDown, .keyUp]) { event in
            nonisolated(unsafe) let event = event
            return MainActor.assumeIsolated { taken(event) } ? nil : event
        }
    }

    /// Whether a monitor, or E2E's fallback, took the key.
    static func taken(_ event: NSEvent) -> Bool {
        if event.type == .keyDown {
            // A monitor that closes a panel can remove others while this runs.
            for entry in entries.reversed() where entries.contains(where: { $0 === entry }) {
                if entry.handler(event) == nil { return true }
            }
        }
        #if DEBUG
        if let fallback, fallback(event) { return true }
        #endif
        return false
    }
}
#endif
