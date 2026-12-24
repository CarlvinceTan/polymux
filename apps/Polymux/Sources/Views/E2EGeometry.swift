#if DEBUG
import SwiftUI
#if os(macOS)
import AppKit
#else
import UIKit
#endif

// DEBUG geometry and environment control for the Tear sweep: window and scene size, continuous resize,
// orientation, simulated iPad widths, appearance, Reduce Motion, contrast, Dynamic Type and focus moves.
// Everything is in-process; nothing posts an event, activates the app or touches system settings.
//
// `E2EDriver` (E2EDriver.swift) routes the channel's commands here.

/// Values the sweep overrides. Unset means "use the system's".
@MainActor @Observable
final class E2EEnvironment {
    static let shared = E2EEnvironment()
    var appearance: String?          // "light" | "dark"
    var increaseContrast: Bool? {
        get { Self.contrast }
        set { Self.contrast = newValue }
    }
    nonisolated(unsafe) static var contrast: Bool?
    var typeSize: DynamicTypeSize?
    var container: CGFloat?          // simulated iPad width; compact below 507 pt
    var reduceMotion: Bool? {
        get { Self.reduce }
        set { Self.reduce = newValue }
    }
    /// Read from non-isolated environment code, so it is a plain unchecked global.
    nonisolated(unsafe) static var reduce: Bool?

    static let compactBelow: CGFloat = 507

    func reset() {
        appearance = nil
        increaseContrast = nil
        typeSize = nil
        container = nil
        reduceMotion = nil
    }
}

// The app's views read `\.accessibilityReduceMotion`, which SwiftUI exposes read only. In DEBUG this module's
// own declaration answers for it: the override when set, else the system's value. It takes effect the next time
// a view reads it, so set it before the action under test.
extension EnvironmentValues {
    var accessibilityReduceMotion: Bool {
        if let forced = E2EEnvironment.reduce { return forced }
        #if os(macOS)
        return NSWorkspace.shared.accessibilityDisplayShouldReduceMotion
        #else
        return MainActor.assumeIsolated { UIAccessibility.isReduceMotionEnabled }
        #endif
    }
}

// Same for contrast. The app reads no contrast value today, so this changes only code that starts to.
extension EnvironmentValues {
    var colorSchemeContrast: ColorSchemeContrast {
        if let forced = E2EEnvironment.contrast { return forced ? .increased : .standard }
        #if os(macOS)
        return NSWorkspace.shared.accessibilityDisplayShouldIncreaseContrast ? .increased : .standard
        #else
        return MainActor.assumeIsolated { UIAccessibility.isDarkerSystemColorsEnabled } ? .increased : .standard
        #endif
    }
}

/// Applied once at the app's root: appearance, contrast, Dynamic Type and, on iOS, the simulated width.
struct E2EEnvironmentModifier: ViewModifier {
    @State private var env = E2EEnvironment.shared

    func body(content: Content) -> some View {
        content
            .preferredColorScheme(env.appearance.map { $0 == "dark" ? .dark : .light })
            .dynamicTypeSize(env.typeSize ?? systemTypeSize)
            #if os(iOS)
            .frame(maxWidth: env.container ?? .infinity)
            .environment(\.horizontalSizeClass, env.container.map { $0 < E2EEnvironment.compactBelow ? .compact : .regular } ?? systemSizeClass)
            #endif
    }

    @Environment(\.dynamicTypeSize) private var systemTypeSize
    #if os(iOS)
    @Environment(\.horizontalSizeClass) private var systemSizeClass
    #endif
}

extension View {
    /// The root's single DEBUG hook.
    func e2eEnvironment() -> some View { modifier(E2EEnvironmentModifier()) }
}

// MARK: Commands

@MainActor
enum E2EGeometry {
    static func size() -> [String: Any] {
        #if os(macOS)
        guard let window = main, let content = window.contentView else { return ["window": NSNull()] }
        return ["window": ["w": content.bounds.width, "h": content.bounds.height,
                           "minW": window.contentMinSize.width, "minH": window.contentMinSize.height,
                           "fullscreen": window.styleMask.contains(.fullScreen)]]
        #else
        guard let window = key else { return ["window": NSNull()] }
        return ["window": ["w": window.bounds.width, "h": window.bounds.height,
                           "container": E2EEnvironment.shared.container.map { Double($0) } as Any]]
        #endif
    }

    static func environment(_ request: [String: Any]) -> [String: Any] {
        let env = E2EEnvironment.shared
        if let value = request["appearance"] as? String { env.appearance = value == "system" ? nil : value }
        if let value = request["reduceMotion"] { env.reduceMotion = value as? Bool }
        if let value = request["contrast"] { env.increaseContrast = value as? Bool }
        if let value = request["typeSize"] as? String { env.typeSize = DynamicTypeSize.named(value) }
        return ["appearance": env.appearance ?? "system", "reduceMotion": env.reduceMotion as Any,
                "contrast": env.increaseContrast as Any, "typeSize": env.typeSize.map { "\($0)" } ?? "system"]
    }

    static func reset() -> [String: Any] {
        E2EEnvironment.shared.reset()
        #if os(macOS)
        NSApp.keyWindow?.makeFirstResponder(nil)
        #else
        UIApplication.shared.sendAction(#selector(UIResponder.resignFirstResponder), to: nil, from: nil, for: nil)
        #endif
        return size()
    }

    // MARK: Focus

    static func focus(_ request: [String: Any]) -> [String: Any] {
        #if os(macOS)
        if request["next"] as? Bool == true { main?.selectNextKeyView(nil); return ["moved": true] }
        guard let id = request["id"] as? String, let element = element(id: id) else { return ["error": "no element with that id"] }
        let done = AXUIElementSetAttributeValue(element, "AXFocused" as CFString, kCFBooleanTrue) == .success
        return done ? ["moved": true] : ["error": "the element cannot take focus"]
        #else
        guard let id = request["id"] as? String, let window = key, let view = find(id, in: window) else {
            return ["error": "no view with that id"]
        }
        return ["moved": view.becomeFirstResponder()]
        #endif
    }

    // MARK: Probe

    /// A settled snapshot of text elements, for the text-layout assertions. `truncated` is null where the
    /// platform can't tell (macOS accessibility exposes no clipping).
    static func probe(_ request: [String: Any]) -> [String: Any] {
        let ids = request["ids"] as? [String] ?? []
        var out: [[String: Any]] = []
        #if os(macOS)
        guard let window = main, let content = window.contentView else { return ["probes": []] }
        let screenHeight = NSScreen.screens.first?.frame.height ?? 0
        let area = window.convertToScreen(content.convert(content.bounds, to: nil))
        for id in ids {
            guard let element = element(id: id) else { continue }
            var p = CGPoint.zero, s = CGSize.zero
            var position: CFTypeRef?, extent: CFTypeRef?
            AXUIElementCopyAttributeValue(element, "AXPosition" as CFString, &position)
            AXUIElementCopyAttributeValue(element, "AXSize" as CFString, &extent)
            if let position { AXValueGetValue(position as! AXValue, .cgPoint, &p) }
            if let extent { AXValueGetValue(extent as! AXValue, .cgSize, &s) }
            var value: CFTypeRef?
            AXUIElementCopyAttributeValue(element, "AXValue" as CFString, &value)
            out.append(["id": id, "frame": ["x": p.x - area.minX, "y": p.y - (screenHeight - area.maxY), "w": s.width, "h": s.height],
                        "truncated": NSNull(), "text": value as? String ?? ""])
        }
        #else
        guard let window = key else { return ["probes": []] }
        for id in ids {
            guard let view = find(id, in: window) else { continue }
            let rect = view.convert(view.bounds, to: window)
            var truncated: Any = NSNull()
            if let label = view as? UILabel {
                let fits = label.sizeThatFits(CGSize(width: label.bounds.width, height: .greatestFiniteMagnitude))
                truncated = fits.height > label.bounds.height + 0.5 || (label.numberOfLines == 1 && fits.width > label.bounds.width + 0.5)
            }
            out.append(["id": id, "frame": ["x": rect.minX, "y": rect.minY, "w": rect.width, "h": rect.height],
                        "truncated": truncated, "text": (view as? UILabel)?.text ?? ""])
        }
        #endif
        return ["probes": out]
    }

    // MARK: macOS

    #if os(macOS)
    private static var main: NSWindow? {
        NSApp.windows.first { $0.isVisible && $0.windowNumber > 0 && $0.styleMask.contains(.titled) && !($0 is NSPanel) }
    }

    private static func element(id: String) -> AXUIElement? {
        let app = AXUIElementCreateApplication(getpid())
        AXUIElementSetMessagingTimeout(app, 2)
        var seen = 0
        func visit(_ element: AXUIElement, _ depth: Int) -> AXUIElement? {
            guard depth < 60, seen < 20000 else { return nil }
            seen += 1
            var value: CFTypeRef?
            if AXUIElementCopyAttributeValue(element, "AXIdentifier" as CFString, &value) == .success, value as? String == id { return element }
            var children: CFTypeRef?
            guard AXUIElementCopyAttributeValue(element, "AXChildren" as CFString, &children) == .success else { return nil }
            for child in children as? [AXUIElement] ?? [] { if let hit = visit(child, depth + 1) { return hit } }
            return nil
        }
        return visit(app, 0)
    }

    /// Sets the content size now, within the window's minimum; the reply says what it became.
    static func setSize(_ request: [String: Any]) -> [String: Any] {
        guard let window = main, let w = number(request["w"]), let h = number(request["h"]) else { return ["error": "window needs w and h"] }
        window.setContentSize(NSSize(width: w, height: h))
        return size()
    }

    /// Steps the width (or height) by `step` per display frame from `from` to `to`, replying when it arrives.
    /// The app clamps at its own minimum, so the reply's `reached` can differ from `to`.
    static func resize(_ request: [String: Any], reply: @escaping ([String: Any]) -> Void) {
        guard let window = main, let to = number(request["to"]), let content = window.contentView else {
            return reply(["error": "resize needs to"])
        }
        let height = request["axis"] as? String == "h"
        let step = max(0.5, number(request["step"]) ?? 1)
        var current = number(request["from"]) ?? (height ? content.bounds.height : content.bounds.width)
        let fixed = height ? content.bounds.width : content.bounds.height
        var frames = 0
        // A planted bug for the sweep's own proof: the window snaps 48 pt wider for one frame as it crosses 790 pt.
        var snap = request["bug"] as? String == "layout-jump" && to <= 790
        let link = window.displayLink(target: ResizeTicker.shared, selector: #selector(ResizeTicker.tick(_:)))
        ResizeTicker.shared.step = {
            let delta = to - current
            current += abs(delta) <= step ? delta : step * (delta < 0 ? -1 : 1)
            var shown = current
            if snap, current <= 790 { snap = false; shown += 48 }
            window.setContentSize(height ? NSSize(width: fixed, height: shown) : NSSize(width: shown, height: fixed))
            frames += 1
            guard current == to else { return }
            link.invalidate()
            var body = size()
            body["frames"] = frames
            reply(body)
        }
        link.add(to: .main, forMode: .common)
    }

    /// Entering fullscreen moves the user to a new Space, so it needs `allow: true`.
    static func fullscreen(_ request: [String: Any], reply: @escaping ([String: Any]) -> Void) {
        guard request["allow"] as? Bool == true else {
            return reply(["error": "fullscreen switches Spaces; pass allow:true only on a machine nobody is using"])
        }
        guard let window = main else { return reply(["error": "no window"]) }
        let want = request["on"] as? Bool ?? true
        guard window.styleMask.contains(.fullScreen) != want else { return reply(size()) }
        let name = want ? NSWindow.didEnterFullScreenNotification : NSWindow.didExitFullScreenNotification
        nonisolated(unsafe) let done = reply
        nonisolated(unsafe) var token: NSObjectProtocol?
        token = NotificationCenter.default.addObserver(forName: name, object: window, queue: .main) { _ in
            if let token { NotificationCenter.default.removeObserver(token) }
            MainActor.assumeIsolated { done(size()) }
        }
        window.toggleFullScreen(nil)
    }

    static func orient(_ request: [String: Any]) -> [String: Any] { ["error": "orient is iOS only"] }
    static func container(_ request: [String: Any]) -> [String: Any] { ["error": "container is iOS only"] }

    private final class ResizeTicker: NSObject {
        @MainActor static let shared = ResizeTicker()
        @MainActor var step: () -> Void = {}
        @MainActor @objc func tick(_ link: CADisplayLink) { step() }
    }
    #else

    // MARK: iOS

    private static var key: UIWindow? {
        let windows = UIApplication.shared.connectedScenes.compactMap { $0 as? UIWindowScene }.flatMap(\.windows)
        return windows.first(where: \.isKeyWindow) ?? windows.first
    }

    private static func find(_ id: String, in view: UIView) -> UIView? {
        if view.accessibilityIdentifier == id { return view }
        for sub in view.subviews { if let hit = find(id, in: sub) { return hit } }
        return nil
    }

    static func setSize(_ request: [String: Any]) -> [String: Any] {
        guard let w = number(request["w"]) else { return ["error": "window needs w (the simulated container width)"] }
        E2EEnvironment.shared.container = w
        return size()
    }

    static func container(_ request: [String: Any]) -> [String: Any] {
        E2EEnvironment.shared.container = number(request["w"])
        return size()
    }

    /// Frame-by-frame container width, one `step` per display frame, for the iPad multitasking sweep.
    static func resize(_ request: [String: Any], reply: @escaping ([String: Any]) -> Void) {
        guard let to = number(request["to"]) else { return reply(["error": "resize needs to"]) }
        let step = max(0.5, number(request["step"]) ?? 1)
        var current = number(request["from"]) ?? key?.bounds.width ?? to
        var frames = 0
        let ticker = Ticker()
        ticker.run = { link in
            let delta = to - current
            current += abs(delta) <= step ? delta : step * (delta < 0 ? -1 : 1)
            E2EEnvironment.shared.container = current
            frames += 1
            guard current == to else { return }
            link.invalidate()
            var body = size()
            body["frames"] = frames
            reply(body)
        }
        ticker.start()
    }

    static func fullscreen(_ request: [String: Any], reply: @escaping ([String: Any]) -> Void) {
        reply(["error": "fullscreen is macOS only"])
    }

    /// Asks the scene for an interface orientation: portrait, landscapeLeft, landscapeRight or upsideDown.
    static func orient(_ request: [String: Any]) -> [String: Any] {
        let names: [String: UIInterfaceOrientationMask] = [
            "portrait": .portrait, "upsideDown": .portraitUpsideDown, "landscapeLeft": .landscapeLeft, "landscapeRight": .landscapeRight,
        ]
        guard let name = request["o"] as? String, let mask = names[name],
              let scene = UIApplication.shared.connectedScenes.compactMap({ $0 as? UIWindowScene }).first else {
            return ["error": "orient needs o: portrait, upsideDown, landscapeLeft or landscapeRight"]
        }
        scene.requestGeometryUpdate(.iOS(interfaceOrientations: mask)) { _ in }
        return size()
    }

    private final class Ticker: NSObject {
        var run: (CADisplayLink) -> Void = { _ in }
        @MainActor func start() {
            let link = CADisplayLink(target: self, selector: #selector(fire(_:)))
            link.add(to: .main, forMode: .common)
        }
        @MainActor @objc func fire(_ link: CADisplayLink) { run(link) }
    }
    #endif

    private static func number(_ value: Any?) -> CGFloat? {
        (value as? NSNumber).map { CGFloat(truncating: $0) }
    }
}

extension DynamicTypeSize {
    static func named(_ name: String) -> DynamicTypeSize? {
        ["xSmall": .xSmall, "small": .small, "medium": .medium, "large": .large, "xLarge": .xLarge, "xxLarge": .xxLarge,
         "xxxLarge": .xxxLarge, "accessibility1": .accessibility1, "accessibility2": .accessibility2,
         "accessibility3": .accessibility3, "accessibility4": .accessibility4, "accessibility5": .accessibility5][name]
    }
}
#endif
