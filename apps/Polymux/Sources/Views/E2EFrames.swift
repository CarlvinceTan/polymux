#if DEBUG
import SwiftUI
import QuartzCore
#if os(macOS)
import AppKit
#else
import UIKit
#endif

// DEBUG frame sampler for the Tear sweep. One tick per display frame it records the frame, opacity and
// transform of the requested accessibility identifiers plus scroll offsets, and the window and safe area.
// Read only: it never posts events, activates the app or orders a window. The channel calls start/stop/dump
// (`E2EFrames.handle`); the series shape is tear/frames/series.ts's `Frame`.
//
// macOS reads elements through the AX client API on our own pid (SwiftUI views are not NSViews), resolving each
// identifier once and re-reading only its position and size per tick. iOS walks the UIView and accessibility
// element tree and reads presentation layers for opacity and transform.
@MainActor
final class E2EFrames {
    static let shared = E2EFrames()

    private var ids: [String] = []
    private var scrollIDs: [String] = []
    private var limit = 1800
    private var frames: [[String: Any]] = []
    private var dropped = 0
    private var gaps = 0
    private var origin: CFTimeInterval = 0
    private var last: CFTimeInterval = 0
    private(set) var running = false
    private var link: AnyObject?
    private var source = Source()

    /// Handles `frames` with op start, stop or dump; the reply body goes back to the client.
    static func handle(_ request: [String: Any]) -> [String: Any] {
        switch request["op"] as? String {
        case "start":
            shared.start(ids: request["ids"] as? [String] ?? [], scroll: request["scroll"] as? [String] ?? [],
                         max: request["max"] as? Int ?? 1800)
            return ["running": true]
        case "stop": shared.stop(); return ["running": false, "frames": shared.frames.count]
        case "dump": return shared.dump(from: request["from"] as? Int ?? 0, count: request["count"] as? Int ?? 200)
        default: return ["error": "frames: op must be start, stop or dump"]
        }
    }

    func start(ids: [String], scroll: [String], max: Int) {
        stop()
        self.ids = ids
        scrollIDs = scroll
        limit = Swift.max(60, max)
        frames = []
        dropped = 0
        gaps = 0
        source = Source()
        origin = CACurrentMediaTime()
        last = origin
        running = true
        link = makeLink()
        sample()
    }

    func stop() {
        running = false
        (link as? CADisplayLink)?.invalidate()
        link = nil
    }

    /// A slice of the series, small enough for one reply line; `more` says whether to ask again.
    func dump(from: Int, count: Int) -> [String: Any] {
        let end = Swift.min(frames.count, from + count)
        let slice = from < end ? Array(frames[from..<end]) : []
        return ["frames": slice, "total": frames.count, "more": end < frames.count, "dropped": dropped, "gaps": gaps]
    }

    @objc private func tick(_ link: CADisplayLink) { sample() }

    private func makeLink() -> AnyObject? {
        #if os(macOS)
        guard let window = NSApp.windows.first(where: { $0.isVisible && $0.contentView != nil }) else { return nil }
        let link = window.displayLink(target: self, selector: #selector(tick(_:)))
        link.add(to: .main, forMode: .common)
        return link
        #else
        let link = CADisplayLink(target: self, selector: #selector(tick(_:)))
        link.add(to: .main, forMode: .common)
        return link
        #endif
    }

    private func sample() {
        guard running else { return }
        let now = CACurrentMediaTime()
        // A gap above two frame intervals means the main thread stalled; the series records it.
        if now - last > 0.036, frames.count > 0 { gaps += 1 }
        last = now
        var frame = source.read(ids: ids, scrollIDs: scrollIDs)
        frame["t"] = (now - origin) * 1000
        frames.append(frame)
        if frames.count > limit { frames.removeFirst(frames.count - limit); dropped += 1 }
    }
}

// MARK: Reading the app

@MainActor
private struct Source {
    #if os(macOS)
    private var refs: [String: AXUIElement] = [:]
    private var ticks = 0
    #else
    private var found: [String: NSObject] = [:]
    private var ticks = 0
    #endif

    mutating func read(ids: [String], scrollIDs: [String]) -> [String: Any] {
        #if os(macOS)
        return readMac(ids: ids, scrollIDs: scrollIDs)
        #else
        return readTouch(ids: ids, scrollIDs: scrollIDs)
        #endif
    }

    private static func view(x: Double, y: Double, w: Double, h: Double, a: Double = 1, hidden: Bool = false,
                             t: (Double, Double, Double, Double, Double) = (0, 0, 1, 1, 0)) -> [String: Any] {
        ["x": x, "y": y, "w": w, "h": h, "a": a, "tx": t.0, "ty": t.1, "sx": t.2, "sy": t.3, "r": t.4, "hidden": hidden]
    }

    #if os(macOS)
    private var window: NSWindow? {
        NSApp.windows.first { $0.isVisible && $0.windowNumber > 0 && $0.styleMask.contains(.titled) && !($0 is NSPanel) }
    }

    private mutating func readMac(ids: [String], scrollIDs: [String]) -> [String: Any] {
        guard let window, let content = window.contentView else { return ["views": [:], "scroll": [:], "focus": NSNull()] }
        // Top-left of the content area in AX's screen space (origin at the first screen's top-left).
        let screenHeight = NSScreen.screens.first?.frame.height ?? 0
        let area = window.convertToScreen(content.convert(content.bounds, to: nil))
        let originX = area.minX, originY = screenHeight - area.maxY
        // Re-walk the tree for missing elements at most twice a second, so an absent id costs little.
        ticks += 1
        if ticks % 30 == 1, ids.contains(where: { refs[$0] == nil }) { resolve(ids) }
        var views: [String: Any] = [:]
        for id in ids {
            guard let element = refs[id] else { continue }
            var raw: CFArray?
            let names = ["AXPosition", "AXSize"] as CFArray
            guard AXUIElementCopyMultipleAttributeValues(element, names, [], &raw) == .success,
                  let values = raw as? [AnyObject], values.count == 2,
                  CFGetTypeID(values[0]) == AXValueGetTypeID(), CFGetTypeID(values[1]) == AXValueGetTypeID() else {
                refs[id] = nil
                continue
            }
            var p = CGPoint.zero, s = CGSize.zero
            AXValueGetValue(values[0] as! AXValue, .cgPoint, &p)
            AXValueGetValue(values[1] as! AXValue, .cgSize, &s)
            guard p.x.isFinite, p.y.isFinite else { continue }
            views[id] = Self.view(x: p.x - originX, y: p.y - originY, w: s.width, h: s.height)
        }
        var scroll: [String: Any] = [:]
        var index = 0
        func visit(_ view: NSView) {
            if let scrolling = view as? NSScrollView {
                let name = scrolling.accessibilityIdentifier()
                let key = name.isEmpty ? "scroll\(index)" : name
                index += 1
                if scrollIDs.isEmpty || scrollIDs.contains(key) {
                    let o = scrolling.contentView.bounds.origin
                    scroll[key] = ["x": o.x, "y": o.y]
                }
            }
            view.subviews.forEach(visit)
        }
        visit(content)
        let safe = content.safeAreaInsets
        return [
            "views": views, "scroll": scroll, "focus": focused() ?? NSNull(),
            "window": ["w": content.bounds.width, "h": content.bounds.height,
                       "safe": ["t": safe.top, "l": safe.left, "b": safe.bottom, "r": safe.right]],
        ]
    }

    private func focused() -> String? {
        let app = AXUIElementCreateApplication(getpid())
        var element: CFTypeRef?
        guard AXUIElementCopyAttributeValue(app, "AXFocusedUIElement" as CFString, &element) == .success, let element,
              CFGetTypeID(element) == AXUIElementGetTypeID() else { return nil }
        var id: CFTypeRef?
        AXUIElementCopyAttributeValue(element as! AXUIElement, "AXIdentifier" as CFString, &id)
        return id as? String
    }

    private mutating func resolve(_ ids: [String]) {
        let app = AXUIElementCreateApplication(getpid())
        AXUIElementSetMessagingTimeout(app, 2)
        // A selector is an accessibility identifier, or `@AXRole`, `@AXRole#2` (third in tree order),
        // `@AXRole=Label` (title or description).
        let specs = ids.map { id -> (String, String?, String?, Int?) in
            guard id.hasPrefix("@") else { return (id, nil, nil, nil) }
            var role = String(id.dropFirst()), label: String?, nth: Int?
            if let eq = role.firstIndex(of: "=") { label = String(role[role.index(after: eq)...]); role = String(role[..<eq]) }
            if let hash = role.firstIndex(of: "#") { nth = Int(role[role.index(after: hash)...]); role = String(role[..<hash]) }
            return (id, role, label, nth)
        }
        var counts: [String: Int] = [:]
        var seen = 0
        func text(_ element: AXUIElement, _ name: String) -> String? {
            var value: CFTypeRef?
            return AXUIElementCopyAttributeValue(element, name as CFString, &value) == .success ? value as? String : nil
        }
        func visit(_ element: AXUIElement, _ depth: Int) {
            guard depth < 60, seen < 20000 else { return }
            seen += 1
            let identifier = text(element, "AXIdentifier"), role = text(element, "AXRole")
            for (id, wantRole, label, nth) in specs where refs[id] == nil {
                if wantRole == nil { if identifier == id { refs[id] = element }; continue }
                guard role == wantRole else { continue }
                if let label, label != text(element, "AXTitle"), label != text(element, "AXDescription") { continue }
                let n = counts[id, default: 0]
                counts[id] = n + 1
                if n == (nth ?? 0) { refs[id] = element }
            }
            var children: CFTypeRef?
            guard AXUIElementCopyAttributeValue(element, "AXChildren" as CFString, &children) == .success else { return }
            for child in children as? [AXUIElement] ?? [] { visit(child, depth + 1) }
        }
        visit(app, 0)
    }
    #else
    private var windows: [UIWindow] {
        UIApplication.shared.connectedScenes.compactMap { $0 as? UIWindowScene }.flatMap(\.windows)
    }

    private mutating func readTouch(ids: [String], scrollIDs: [String]) -> [String: Any] {
        guard let window = windows.first(where: \.isKeyWindow) ?? windows.first else {
            return ["views": [:], "scroll": [:], "focus": NSNull()]
        }
        ticks += 1
        if ticks % 30 == 1, ids.contains(where: { found[$0] == nil }) { resolve(ids, in: window) }
        var views: [String: Any] = [:]
        for id in ids {
            guard let object = found[id] else { continue }
            if let view = object as? UIView, view.window != nil {
                let layer = view.layer.presentation() ?? view.layer
                // Window coordinates of the presentation frame, and opacity times every ancestor's.
                let rect = view.superview?.convert(layer.frame, to: window) ?? layer.frame
                var alpha = Double(layer.opacity), up = view.superview
                while let parent = up { alpha *= Double((parent.layer.presentation() ?? parent.layer).opacity); up = parent.superview }
                let t = layer.affineTransform()
                let rotation = atan2(Double(t.b), Double(t.a))
                views[id] = Self.view(x: rect.minX, y: rect.minY, w: rect.width, h: rect.height, a: alpha,
                                      hidden: view.isHidden, t: (Double(t.tx), Double(t.ty), Double(hypot(t.a, t.b)),
                                                                 Double(hypot(t.c, t.d)), rotation))
            } else {
                // A SwiftUI accessibility element: its frame is in screen space.
                let rect = window.convert(object.accessibilityFrame, from: window.screen.coordinateSpace)
                views[id] = Self.view(x: rect.minX, y: rect.minY, w: rect.width, h: rect.height)
            }
        }
        var scroll: [String: Any] = [:]
        var index = 0
        func visit(_ view: UIView) {
            if let scrolling = view as? UIScrollView {
                let key = scrolling.accessibilityIdentifier ?? ""
                let name = key.isEmpty ? "scroll\(index)" : key
                index += 1
                if scrollIDs.isEmpty || scrollIDs.contains(name) {
                    scroll[name] = ["x": scrolling.contentOffset.x, "y": scrolling.contentOffset.y]
                }
            }
            view.subviews.forEach(visit)
        }
        visit(window)
        let safe = window.safeAreaInsets
        return [
            "views": views, "scroll": scroll, "focus": (window.firstResponder() as? UIAccessibilityIdentification)?.accessibilityIdentifier as Any? ?? NSNull(),
            "window": ["w": window.bounds.width, "h": window.bounds.height,
                       "safe": ["t": safe.top, "l": safe.left, "b": safe.bottom, "r": safe.right]],
        ]
    }

    private mutating func resolve(_ ids: [String], in window: UIWindow) {
        // A selector is an accessibility identifier, or `@=Label` for the first element with that label.
        let wanted = Set(ids)
        var seen = 0
        func visit(_ object: NSObject, _ depth: Int) {
            guard depth < 80, seen < 20000 else { return }
            seen += 1
            if let id = (object as? UIAccessibilityIdentification)?.accessibilityIdentifier, wanted.contains(id) { found[id] = object }
            if let label = object.accessibilityLabel, wanted.contains("@=" + label), found["@=" + label] == nil { found["@=" + label] = object }
            if let view = object as? UIView {
                view.subviews.forEach { visit($0, depth + 1) }
                for case let element as NSObject in view.accessibilityElements ?? [] { visit(element, depth + 1) }
                // A SwiftUI host builds its elements on demand.
                if view.accessibilityElements == nil, view.isAccessibilityElement == false {
                    for index in 0..<children(view) {
                        if let element = view.accessibilityElement(at: index) as? NSObject { visit(element, depth + 1) }
                    }
                }
            } else {
                for index in 0..<children(object) {
                    if let element = object.accessibilityElement(at: index) as? NSObject { visit(element, depth + 1) }
                }
            }
        }
        visit(window, 0)
    }
    #endif
}

#if os(iOS)
/// An element's child count; a non-container answers NSNotFound, which counts as none.
@MainActor func children(_ object: NSObject) -> Int {
    let count = object.accessibilityElementCount()
    return count == NSNotFound ? 0 : min(max(0, count), 1000)
}

private extension UIView {
    func firstResponder() -> UIResponder? {
        if isFirstResponder { return self }
        for view in subviews { if let found = view.firstResponder() { return found } }
        return nil
    }
}
#endif
#endif
