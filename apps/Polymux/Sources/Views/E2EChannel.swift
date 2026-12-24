#if DEBUG && os(macOS)
import AppKit
import Quartz
import WebKit

// In-process UI automation for E2E flows: a unix socket in the instance's data dir taking newline-delimited
// JSON. Requests run on the main run loop in common modes, so they still answer while a menu tracks or a
// panel runs modally. Reads and presses use the AX client API on our own pid, which needs no permission;
// keys are NSEvents delivered in-process, never posted. Nothing here activates the app
// or orders a window front.
@MainActor
final class E2EChannel {
    static let shared = E2EChannel()

    private var refs: [String: AXUIElement] = [:]
    private var webRefs: [String: (view: WKWebView, index: Int)] = [:]
    private var snapshotID = 0
    private var menus: [NSMenu] = []
    // A test menu offered without tracking; any other action closes it, as a click elsewhere would.
    private var offered: NSMenu?
    private(set) var serving = false
    private var pending: (() -> Void)?
    private var counts: [String: Int] = ["active": 0, "key": 0, "main": 0]
    private var keyTarget: NSWindow?
    private var keyRoute = ""

    static func start() {
        guard VerifyControls.enabled, let data = ProcessInfo.processInfo.environment["POLYMUX_DATA_DIR"] else { return }
        shared.observe()
        suppressSheetActivation()
        shared.serving = true
        // Beside the data folder, which a server move renames.
        let path = URL(fileURLWithPath: data).deletingLastPathComponent().appendingPathComponent("e2e.sock").path
        Thread.detachNewThread { Self.serve(path) }
    }

    // An alert sheet beginning in an inactive app activates it, where a person's click would already have.
    // Only that caller is dropped, and counted; every other activation still reaches the tripwire.
    private static func suppressSheetActivation() {
        let selector = NSSelectorFromString("activateIgnoringOtherApps:")
        guard let method = class_getInstanceMethod(NSApplication.self, selector) else { return }
        typealias Activate = @convention(c) (NSApplication, Selector, Bool) -> Void
        let original = unsafeBitCast(method_getImplementation(method), to: Activate.self)
        let replacement: @convention(block) (NSApplication, Bool) -> Void = { app, ignoring in
            if Thread.callStackSymbols.prefix(4).contains(where: { $0.contains("_beginWindowBlockingModalSessionForSheet") }) {
                MainActor.assumeIsolated { E2EChannel.shared.counts["sheet-activation", default: 0] += 1 }
                return
            }
            original(app, selector, ignoring)
        }
        method_setImplementation(method, imp_implementationWithBlock(replacement))
    }

    private func observe() {
        // Asked after every key monitor the app adds, in order: a key none of them took goes where a key window
        // sends it, key equivalents first.
        KeyMonitor.fallback = { E2EChannel.shared.deliver($0) }
        KeyMonitor.install()
        let center = NotificationCenter.default
        let names: [(Notification.Name, String)] = [
            (NSApplication.didBecomeActiveNotification, "active"),
            (NSWindow.didBecomeKeyNotification, "key"),
            (NSWindow.didBecomeMainNotification, "main"),
        ]
        for (name, key) in names {
            center.addObserver(forName: name, object: nil, queue: nil) { _ in
                MainActor.assumeIsolated { E2EChannel.shared.counts[key, default: 0] += 1 }
            }
        }
        center.addObserver(forName: NSMenu.didBeginTrackingNotification, object: nil, queue: nil) { note in
            nonisolated(unsafe) let menu = note.object as? NSMenu
            MainActor.assumeIsolated {
                guard let menu else { return }
                E2EChannel.shared.began(menu)
            }
        }
        center.addObserver(forName: NSMenu.didEndTrackingNotification, object: nil, queue: nil) { note in
            nonisolated(unsafe) let menu = note.object as? NSMenu
            MainActor.assumeIsolated {
                guard let menu else { return }
                E2EChannel.shared.menus.removeAll { $0 === menu }
            }
        }
    }

    private func deliver(_ event: NSEvent) -> Bool {
        guard let window = keyTarget else { return false }
        if event.type == .keyDown, window.performKeyEquivalent(with: event) {
            keyRoute = "keyEquivalent"
        } else {
            window.sendEvent(event)
            if event.type == .keyDown { keyRoute = "window" }
        }
        return true
    }

    func offer(_ menu: NSMenu) {
        offered = menu
    }

    private var openMenu: NSMenu? { menus.last ?? offered }

    // A tracking menu would draw over whatever the user has in front; keep it invisible.
    private func began(_ menu: NSMenu) {
        menus.append(menu)
        hideMenus()
        CFRunLoopPerformBlock(CFRunLoopGetMain(), CFRunLoopMode.commonModes.rawValue) {
            MainActor.assumeIsolated { E2EChannel.shared.hideMenus() }
        }
        if let reply = pending { pending = nil; reply() }
    }

    private func hideMenus() {
        for window in NSApp.windows where String(describing: Swift.type(of: window)).contains("Menu") { window.alphaValue = 0 }
    }

    // MARK: Socket

    nonisolated private static func serve(_ path: String) {
        unlink(path)
        let fd = socket(AF_UNIX, SOCK_STREAM, 0)
        var address = sockaddr_un()
        address.sun_family = sa_family_t(AF_UNIX)
        let bytes = Array(path.utf8)
        guard fd >= 0, bytes.count < MemoryLayout.size(ofValue: address.sun_path) else {
            NSLog("E2EChannel: cannot open %@", path)
            return
        }
        withUnsafeMutableBytes(of: &address.sun_path) { raw in
            raw.copyBytes(from: bytes)
            raw[bytes.count] = 0
        }
        let bound = withUnsafePointer(to: &address) {
            $0.withMemoryRebound(to: sockaddr.self, capacity: 1) { bind(fd, $0, socklen_t(MemoryLayout<sockaddr_un>.size)) }
        }
        guard bound == 0, listen(fd, 8) == 0 else { NSLog("E2EChannel: bind failed"); return }
        chmod(path, 0o600)
        while true {
            let client = accept(fd, nil, nil)
            guard client >= 0 else { continue }
            Thread.detachNewThread { Self.read(client) }
        }
    }

    nonisolated private static func read(_ fd: Int32) {
        var buffer = Data()
        var chunk = [UInt8](repeating: 0, count: 65536)
        while true {
            let count = Darwin.read(fd, &chunk, chunk.count)
            guard count > 0 else { close(fd); return }
            buffer.append(contentsOf: chunk[0..<count])
            while let end = buffer.firstIndex(of: 10) {
                let request = Data(buffer[buffer.startIndex..<end])
                buffer = Data(buffer[(end + 1)...])
                CFRunLoopPerformBlock(CFRunLoopGetMain(), CFRunLoopMode.commonModes.rawValue) {
                    MainActor.assumeIsolated { E2EChannel.shared.handle(request, fd: fd) }
                }
                CFRunLoopWakeUp(CFRunLoopGetMain())
            }
        }
    }

    private func handle(_ data: Data, fd: Int32) {
        let before = counts["active"] ?? 0
        var sent = false
        let reply: ([String: Any]) -> Void = { [weak self] body in
            guard !sent, let self else { return }
            sent = true
            var body = body
            body["ok"] = body["error"] == nil
            body["activated"] = (self.counts["active"] ?? 0) > before || NSApp.isActive
            var out = (try? JSONSerialization.data(withJSONObject: body)) ?? Data(#"{"ok":false,"error":"unencodable reply"}"#.utf8)
            out.append(10)
            out.withUnsafeBytes { raw in
                var offset = 0
                while offset < raw.count {
                    let n = write(fd, raw.baseAddress! + offset, raw.count - offset)
                    if n <= 0 { break }
                    offset += n
                }
            }
        }
        guard let request = (try? JSONSerialization.jsonObject(with: data)) as? [String: Any],
              let command = request["cmd"] as? String else { return reply(["error": "bad request"]) }
        switch command {
        case "snapshot": snapshot(request, reply: reply)
        case "active": reply(active())
        case "windows": reply(["windows": windowList()])
        case "press": press(request, reply: reply)
        case "set": reply(set(request))
        case "type": reply(insert(request))
        case "key": reply(key(request))
        case "scroll": reply(scroll(request))
        case "menu": reply(menu(request))
        case "reopen": reply(reopen())
        case "panel": reply(panel(request))
        case "capture": reply(capture(request))
        case "web": web(request, reply: reply)
        case "trip":
            // Only for the focus guard's negative check: the tripwire's own notification, without activating the app.
            NotificationCenter.default.post(name: NSApplication.didBecomeActiveNotification, object: NSApp)
            reply([:])
        default:
            // Frames, geometry and environment control live in E2EDriver.
            if !E2EDriver.handle(command, request, reply: reply) { reply(["error": "unknown command \(command)"]) }
        }
    }

    // MARK: Snapshot

    private var screenHeight: CGFloat { NSScreen.screens.first?.frame.height ?? 0 }

    private func topLeft(_ frame: NSRect) -> [String: Double] {
        ["x": frame.minX, "y": screenHeight - frame.maxY, "w": frame.width, "h": frame.height]
    }

    // Windows a person would see as the app's own, as opposed to its popovers, menus and panels.
    private func isDocument(_ window: NSWindow) -> Bool {
        window.styleMask.contains(.titled) && !(window is NSPanel) && window.level == .normal && !window.isSheet
    }

    // Front to back; orderedWindows leaves out panels such as Quick Look's.
    private var windows: [NSWindow] {
        NSApp.windows.sorted { ($0.isVisible ? $0.orderedIndex : .max) < ($1.isVisible ? $1.orderedIndex : .max) }
    }

    private func windowList() -> [[String: Any]] {
        windows.enumerated().map { order, window in
            [
                "number": window.windowNumber, "title": window.title, "class": String(describing: Swift.type(of: window)),
                "visible": window.isVisible && window.windowNumber > 0, "onscreen": window.isVisible,
                "document": isDocument(window), "titled": window.styleMask.contains(.titled) || window is QLPreviewPanel, "order": order, "key": window.isKeyWindow, "main": window.isMainWindow,
                "level": window.level.rawValue, "alpha": window.alphaValue, "sheet": window.isSheet,
                "parent": window.sheetParent?.windowNumber ?? window.parent?.windowNumber ?? 0, "frame": topLeft(window.frame),
            ]
        }
    }

    private func snapshot(_ request: [String: Any], reply: @escaping ([String: Any]) -> Void) {
        snapshotID += 1
        let id = snapshotID
        // Top-level AX elements map to NSWindows by frame, which AX and AppKit agree on.
        let windows = NSApp.windows.filter { $0.isVisible && $0.windowNumber > 0 }
        let frames = windows.map { (number: $0.windowNumber, frame: topLeft($0.frame)) }
        let (elements, found) = AXWalk.run(id: id, max: request["max"] as? Int ?? 8000) { x, y, w, h in
            frames.first { abs($0.frame["x"]! - x) < 2 && abs($0.frame["y"]! - y) < 2 &&
                abs($0.frame["w"]! - w) < 2 && abs($0.frame["h"]! - h) < 2 }?.number ?? 0
        }
        refs.merge(found) { _, new in new }
        // Tokens from recent snapshots stay valid, so a flow can act on an element it read a few reads ago.
        let stale = "ax\(id - 40):"
        refs = refs.filter { !$0.key.hasPrefix(stale) }
        var body: [String: Any] = ["snapshot": id, "elements": elements, "windows": windowList(),
                                   "screen": ["w": NSScreen.screens.first?.frame.width ?? 0, "h": screenHeight]]
        if let menu = openMenu { body["menu"] = items(menu) }
        if let panel = NSApp.windows.compactMap({ $0 as? NSSavePanel }).first(where: \.isVisible) {
            body["panel"] = ["class": String(describing: Swift.type(of: panel)), "prompt": panel.prompt,
                             "window": panel.windowNumber, "frame": topLeft(panel.frame)]
        }
        guard request["web"] as? Bool ?? true else { return reply(body) }
        webElements(id: id) { web in
            body["web"] = web
            reply(body)
        }
    }

    private func active() -> [String: Any] {
        [
            "isActive": NSApp.isActive, "keyWindow": NSApp.keyWindow?.windowNumber ?? 0,
            "mainWindow": NSApp.mainWindow?.windowNumber ?? 0, "counts": counts,
            "pid": ProcessInfo.processInfo.processIdentifier, "tracking": menus.count, "offered": offered != nil,
        ]
    }

    // MARK: Actions

    // Replies once the action returns or, when it starts a menu's nested tracking loop, as the menu opens.
    private func press(_ request: [String: Any], reply: @escaping ([String: Any]) -> Void) {
        let token = request["token"] as? String ?? ""
        if token.hasPrefix("web") { return webPress(token, reply: reply) }
        guard let element = refs[token] else { return reply(["error": "unknown token"]) }
        offered = nil
        let tracking = menus.count
        pending = { [weak self] in reply(["menu": self?.menus.last.map { self?.items($0) ?? [] } ?? []]) }
        let error = AXUIElementPerformAction(element, (request["action"] as? String ?? "AXPress") as CFString)
        pending = nil
        if menus.count > tracking, let menu = menus.last { return reply(["menu": items(menu)]) }
        reply(error == .success ? [:] : ["error": "AX action failed (\(error.rawValue))"])
    }

    private func set(_ request: [String: Any]) -> [String: Any] {
        let token = request["token"] as? String ?? ""
        if token.hasPrefix("web") { return ["error": "web fields take type"] }
        guard let element = refs[token] else { return ["error": "unknown token"] }
        let attribute = (request["attribute"] as? String ?? "AXValue") as CFString
        var value: AnyObject = (request["value"] as AnyObject?) ?? kCFNull
        // Sliders and steppers hold numbers; flows pass text, as a person would type it.
        var current: CFTypeRef?
        if let text = value as? String, AXUIElementCopyAttributeValue(element, attribute, &current) == .success,
           current is NSNumber, let number = Double(text) { value = NSNumber(value: number) }
        let error = AXUIElementSetAttributeValue(element, attribute, value)
        return error == .success ? [:] : ["error": "AX set failed (\(error.rawValue))"]
    }

    // Focuses the element the way an AX client does, then inserts into its field editor as typing would.
    private func insert(_ request: [String: Any]) -> [String: Any] {
        let token = request["token"] as? String ?? ""
        let text = request["text"] as? String ?? ""
        if token.hasPrefix("web") { return webType(token, text) }
        guard let element = refs[token] else { return ["error": "unknown token"] }
        let before = Dictionary(NSApp.windows.map { ($0.windowNumber, $0.firstResponder.map(ObjectIdentifier.init)) }) { a, _ in a }
        AXUIElementSetAttributeValue(element, kAXFocusedAttribute as CFString, kCFBooleanTrue)
        // The editor that took focus: in the element's window, else the one window whose responder just changed.
        let editors = NSApp.windows.filter { $0.isVisible && $0.firstResponder is NSTextView }
        let changed = editors.filter { before[$0.windowNumber] != $0.firstResponder.map(ObjectIdentifier.init) }
        guard let window = window(of: element).flatMap({ editors.contains($0) ? $0 : nil }) ?? changed.first ??
                (editors.count == 1 ? editors.first : nil), let editor = window.firstResponder as? NSTextView else {
            return ["error": "no field editor"]
        }
        editor.insertText(text, replacementRange: editor.selectedRange())
        return [:]
    }

    private func window(of element: AXUIElement) -> NSWindow? {
        var value: CFTypeRef?
        guard AXUIElementCopyAttributeValue(element, kAXWindowAttribute as CFString, &value) == .success,
              let window = value, CFGetTypeID(window) == AXUIElementGetTypeID() else { return nil }
        var position = CGPoint.zero, size = CGSize.zero
        var raw: CFTypeRef?
        if AXUIElementCopyAttributeValue(window as! AXUIElement, kAXPositionAttribute as CFString, &raw) == .success {
            AXValueGetValue(raw as! AXValue, .cgPoint, &position)
        }
        if AXUIElementCopyAttributeValue(window as! AXUIElement, kAXSizeAttribute as CFString, &raw) == .success {
            AXValueGetValue(raw as! AXValue, .cgSize, &size)
        }
        return NSApp.windows.first { window in
            let frame = topLeft(window.frame)
            return window.isVisible && abs(frame["x"]! - position.x) < 2 && abs(frame["y"]! - position.y) < 2 &&
                abs(frame["w"]! - size.width) < 2 && abs(frame["h"]! - size.height) < 2
        }
    }

    private static let keys: [String: (UInt16, String)] = [
        "return": (36, "\r"), "enter": (76, "\u{3}"), "escape": (53, "\u{1b}"), "tab": (48, "\t"), "space": (49, " "),
        "delete": (51, "\u{7f}"), "up": (126, "\u{F700}"), "down": (125, "\u{F701}"), "left": (123, "\u{F702}"),
        "right": (124, "\u{F703}"), "home": (115, "\u{F729}"), "end": (119, "\u{F72B}"),
        "a": (0, "a"), "s": (1, "s"), "d": (2, "d"), "f": (3, "f"), "h": (4, "h"), "g": (5, "g"), "z": (6, "z"),
        "x": (7, "x"), "c": (8, "c"), "v": (9, "v"), "b": (11, "b"), "q": (12, "q"), "w": (13, "w"), "e": (14, "e"),
        "r": (15, "r"), "y": (16, "y"), "t": (17, "t"), "o": (31, "o"), "u": (32, "u"), "i": (34, "i"), "p": (35, "p"),
        "l": (37, "l"), "j": (38, "j"), "k": (40, "k"), "n": (45, "n"), "m": (46, "m"), ",": (43, ","),
        "1": (18, "1"), "2": (19, "2"), "3": (20, "3"), "4": (21, "4"), "5": (23, "5"),
    ]

    // A key goes where AppKit would send it in a key window: the tracking menu, else the frontmost sheet or
    // panel, else the element's window. Key equivalents are offered first, as NSApplication does.
    private func key(_ request: [String: Any]) -> [String: Any] {
        let parts = (request["key"] as? String ?? "").lowercased().split(separator: "+").map(String.init)
        guard let name = parts.last, let (code, characters) = Self.keys[name] else { return ["error": "unknown key"] }
        var flags: NSEvent.ModifierFlags = []
        for part in parts.dropLast() {
            switch part {
            case "cmd": flags.insert(.command)
            case "ctrl": flags.insert(.control)
            case "alt", "opt": flags.insert(.option)
            case "shift": flags.insert(.shift)
            default: return ["error": "unknown modifier \(part)"]
            }
        }
        if !flags.intersection([.command, .control]).isEmpty { return ["error": "chords need a key window, which E2E never takes"] }
        if let menu = openMenu {
            guard name == "escape" else { return ["error": "only escape is supported in an open menu"] }
            if offered === menu { offered = nil } else { menu.cancelTracking() }
            return ["route": "menu"]
        }
        if flags.isEmpty, request["token"] == nil, let dropdown = VerifyKeys.dropdown, dropdown(name) { return ["route": "dropdown"] }
        if ["up", "down", "left", "right", "home", "end"].contains(name) { flags.insert([.numericPad, .function]) }
        var window: NSWindow?
        if let token = request["token"] as? String {
            guard let element = refs[token] else { return ["error": "unknown token"] }
            AXUIElementSetAttributeValue(element, kAXFocusedAttribute as CFString, kCFBooleanTrue)
            window = self.window(of: element)
        }
        window = window ?? windows.first { $0.isVisible && ($0.isSheet || !isDocument($0)) && $0.alphaValue > 0 &&
            $0.canBecomeKey } ?? windows.first { $0.isVisible && isDocument($0) }
        guard let window else { return ["error": "no window"] }
        let typed = flags.contains(.shift) ? characters.uppercased() : characters
        func event(_ type: NSEvent.EventType) -> NSEvent? {
            NSEvent.keyEvent(with: type, location: .zero, modifierFlags: flags, timestamp: ProcessInfo.processInfo.systemUptime,
                             windowNumber: window.windowNumber, context: nil, characters: typed,
                             charactersIgnoringModifiers: characters, isARepeat: false, keyCode: code)
        }
        guard let down = event(.keyDown), let up = event(.keyUp) else { return ["error": "no event"] }
        let responder = window.firstResponder.map { String(describing: Swift.type(of: $0)) } ?? ""
        // Through NSApp, so the app's own key monitors see it first, as with a real key; KeyMonitor hands what
        // they leave to the window.
        keyTarget = window
        keyRoute = "monitor"
        NSApp.sendEvent(down)
        NSApp.sendEvent(up)
        keyTarget = nil
        return ["route": keyRoute, "responder": responder, "window": window.windowNumber]
    }

    // VerifyScroll's route, aimed at the scroll view under a point: moves its clip view and posts the began and
    // ended notifications views use to tell a person's scroll from their own. No event is built or posted.
    private func scroll(_ request: [String: Any]) -> [String: Any] {
        guard let view = scrollView(request), let document = view.documentView else { return ["error": "no scroll view"] }
        let delta = -CGFloat(request["points"] as? Double ?? 0)
        let clip = view.contentView
        var next = clip.bounds
        if request["horizontal"] as? Bool ?? false { next.origin.x += delta } else { next.origin.y += delta * (document.isFlipped ? 1 : -1) }
        NotificationCenter.default.post(name: VerifyScroll.began, object: view)
        clip.scroll(to: clip.constrainBoundsRect(next).origin)
        view.reflectScrolledClipView(clip)
        DispatchQueue.main.asyncAfter(deadline: .now() + 0.12) {
            NotificationCenter.default.post(name: VerifyScroll.ended, object: view)
        }
        return [:]
    }

    // The scroll view an AX scroll area stands for, matched by frame, else the one under a point.
    private func scrollView(_ request: [String: Any]) -> NSScrollView? {
        if let token = request["token"] as? String, let element = refs[token], let window = window(of: element) {
            var raw: CFTypeRef?
            var origin = CGPoint.zero, size = CGSize.zero
            if AXUIElementCopyAttributeValue(element, kAXPositionAttribute as CFString, &raw) == .success { AXValueGetValue(raw as! AXValue, .cgPoint, &origin) }
            if AXUIElementCopyAttributeValue(element, kAXSizeAttribute as CFString, &raw) == .success { AXValueGetValue(raw as! AXValue, .cgSize, &size) }
            var found: NSScrollView?
            func visit(_ view: NSView) {
                if found == nil, let scroll = view as? NSScrollView, !scroll.isHiddenOrHasHiddenAncestor {
                    let frame = topLeft(window.convertToScreen(scroll.convert(scroll.bounds, to: nil)))
                    if abs(frame["x"]! - origin.x) < 2, abs(frame["y"]! - origin.y) < 2, abs(frame["w"]! - size.width) < 2,
                       abs(frame["h"]! - size.height) < 2 { found = scroll; return }
                }
                view.subviews.forEach(visit)
            }
            (window.contentView?.superview ?? window.contentView).map(visit)
            if let found { return found }
        }
        guard let x = (request["x"] as? NSNumber)?.doubleValue, let y = (request["y"] as? NSNumber)?.doubleValue else { return nil }
        let point = NSPoint(x: x, y: screenHeight - y)
        guard let window = windows.first(where: { $0.isVisible && $0.frame.contains(point) && $0.alphaValue > 0 }) else { return nil }
        let local = window.convertPoint(fromScreen: point)
        let hit = window.contentView?.superview?.hitTest(local) ?? window.contentView?.hitTest(local)
        return hit as? NSScrollView ?? hit?.enclosingScrollView
    }

    // MARK: Menus

    // A palette submenu shows its items inline, so they're listed in place with their index in it.
    private func items(_ menu: NSMenu) -> [[String: Any]] {
        func entry(_ item: NSMenuItem, _ index: Int, _ sub: Int?) -> [String: Any] {
            let selector = NSSelectorFromString("accessibilityLabel")
            let label = item.responds(to: selector) ? item.perform(selector)?.takeUnretainedValue() as? String : nil
            var entry: [String: Any] = [
                "index": index, "title": label.flatMap { $0.isEmpty ? nil : $0 } ?? item.title, "enabled": item.isEnabled,
                "hidden": item.isHidden, "separator": item.isSeparatorItem, "state": item.state.rawValue, "submenu": item.hasSubmenu,
            ]
            if let sub { entry["sub"] = sub }
            return entry
        }
        return menu.items.enumerated().flatMap { index, item -> [[String: Any]] in
            guard offered === menu, let submenu = item.submenu, submenu.presentationStyle == .palette else { return [entry(item, index, nil)] }
            submenu.update()
            return submenu.items.enumerated().map { sub, inner in entry(inner, index, sub) }
        }
    }

    private func menu(_ request: [String: Any]) -> [String: Any] {
        guard let menu = openMenu else { return ["error": "no menu open"] }
        let tracked = offered !== menu
        switch request["op"] as? String ?? "list" {
        case "list":
            return ["menu": items(menu), "depth": menus.count]
        case "choose":
            let index = request["index"] as? Int ?? -1
            guard menu.items.indices.contains(index), !menu.items[index].isHidden else { return ["error": "no item \(index)"] }
            if let sub = request["sub"] as? Int, !tracked, let palette = menu.items[index].submenu {
                guard palette.items.indices.contains(sub), palette.items[sub].isEnabled else { return ["error": "no item \(index).\(sub)"] }
                offered = nil
                palette.performActionForItem(at: sub)
                return ["chose": palette.items[sub].title]
            }
            let item = menu.items[index]
            guard item.isEnabled else { return ["error": "disabled \(item.title)"] }
            if let submenu = item.submenu, !tracked {
                submenu.update()
                offered = submenu
                return ["menu": items(submenu)]
            }
            if tracked { menu.performActionForItem(at: index); menu.cancelTracking() } else {
                offered = nil
                menu.performActionForItem(at: index)
            }
            return ["chose": item.title]
        case "cancel":
            if tracked { menu.cancelTracking() } else { offered = nil }
            return [:]
        default:
            return ["error": "unknown op"]
        }
    }

    // MARK: Windows

    // Opening the running app again, as `open` or the Dock does: the reopen Apple Event, dispatched
    // in-process rather than through LaunchServices, which would bring the app forward.
    // A relaunch of the running app, through File > New Window: AppKit's reopen event would also activate the app.
    private func reopen() -> [String: Any] {
        if NSApp.windows.contains(where: { $0.isVisible && isDocument($0) }) { return ["pid": getpid()] }
        for menu in NSApp.mainMenu?.items.compactMap(\.submenu) ?? [] {
            guard let index = menu.items.firstIndex(where: { $0.keyEquivalent == "n" && $0.keyEquivalentModifierMask == .command }) else { continue }
            menu.performActionForItem(at: index)
            return ["pid": getpid()]
        }
        return ["error": "no New Window command"]
    }

    // Open and save panels draw out of process, out of the AX walk's reach; a flow dismisses them here.
    private func panel(_ request: [String: Any]) -> [String: Any] {
        guard let panel = NSApp.windows.compactMap({ $0 as? NSSavePanel }).first(where: \.isVisible) else { return ["error": "no panel"] }
        switch request["op"] as? String ?? "cancel" {
        case "cancel":
            panel.cancel(nil)
        default:
            return ["error": "unknown op"]
        }
        return ["class": String(describing: Swift.type(of: panel))]
    }

    private func capture(_ request: [String: Any]) -> [String: Any] {
        let number = request["window"] as? Int
        guard let window = NSApp.windows.first(where: { number == nil ? $0.isVisible && isDocument($0) : $0.windowNumber == number }),
              let view = window.contentView?.superview ?? window.contentView,
              let rep = view.bitmapImageRepForCachingDisplay(in: view.bounds) else { return ["error": "no window"] }
        view.cacheDisplay(in: view.bounds, to: rep)
        let path = request["path"] as? String ?? ""
        do { try rep.representation(using: .png, properties: [:])?.write(to: URL(fileURLWithPath: path)) }
        catch { return ["error": "\(error)"] }
        return ["path": path]
    }

    // MARK: Web content

    // Web content lives in WebKit's own process, out of reach of an in-process AX walk; a script in an isolated
    // world reads the page's controls and text instead, and acts on them through the DOM.
    private static let readPage = """
    (() => {
      const nodes = window.__e2eNodes = [];
      const out = [];
      const visible = el => { const r = el.getBoundingClientRect(); const s = getComputedStyle(el);
        return r.width > 0 && r.height > 0 && s.visibility !== "hidden" && s.display !== "none" ? r : null; };
      const add = (el, role, label, value) => { const r = visible(el); if (!r) return;
        nodes.push(el); out.push({ index: nodes.length - 1, role, label: (label || "").trim().replace(/\\s+/g, " "),
          value, enabled: !el.disabled, focused: document.activeElement === el,
          frame: { x: r.left, y: r.top, w: r.width, h: r.height } }); };
      const editable = el => el.isContentEditable && (el === document.body || !el.parentElement?.isContentEditable) ||
        el.getAttribute("role") === "textbox";
      const box = el => add(el, el.getAttribute("aria-multiline") === "false" ? "AXTextField" : "AXTextArea",
        el.getAttribute("aria-label") || "", el.innerText);
      // Named as outside AX clients name a field: by its <label>, then aria-label, then placeholder.
      const titled = el => (el.labels?.[0]?.innerText ?? "").trim() || el.getAttribute("aria-label") || el.placeholder || "";
      const walk = el => {
        for (const child of el.children) {
          if (editable(child)) { box(child); walk(child); continue; }
          const tag = child.tagName;
          if (tag === "SCRIPT" || tag === "STYLE") continue;
          const role = child.getAttribute("role");
          const label = child.getAttribute("aria-label");
          // WebKit reads toggle buttons, switches and checkboxes as AXCheckBox.
          if ((tag === "BUTTON" && child.hasAttribute("aria-pressed")) || role === "switch" || role === "checkbox")
            { add(child, "AXCheckBox", label || child.innerText, (child.getAttribute("aria-pressed") ?? child.getAttribute("aria-checked")) === "true" ? "1" : "0"); continue; }
          if (tag === "BUTTON" || role === "button" || (tag === "INPUT" && /^(button|submit)$/.test(child.type)))
            { add(child, "AXButton", child.getAttribute("aria-label") || child.innerText || child.value); continue; }
          if (tag === "A" && child.href) { add(child, "AXLink", child.getAttribute("aria-label") || child.innerText); continue; }
          if (tag === "INPUT" && /^(checkbox|radio)$/.test(child.type))
            { add(child, child.type === "checkbox" ? "AXCheckBox" : "AXRadioButton", titled(child), child.checked ? "1" : "0"); continue; }
          if (tag === "INPUT" || tag === "TEXTAREA")
            { add(child, tag === "TEXTAREA" ? "AXTextArea" : "AXTextField", titled(child), child.value); continue; }
          if (tag === "SELECT") { add(child, "AXPopUpButton", titled(child), child.selectedOptions?.[0]?.text ?? child.value); continue; }
          if (/^H[1-6]$/.test(tag)) { add(child, "AXHeading", child.innerText); continue; }
          const text = [...child.childNodes].filter(n => n.nodeType === 3).map(n => n.textContent).join(" ").trim();
          if (text) add(child, "AXStaticText", text);
          walk(child);
        }
      };
      if (document.body && editable(document.body)) box(document.body);
      if (document.body) walk(document.body);
      return out;
    })()
    """

    private func webViews() -> [WKWebView] {
        var found: [WKWebView] = []
        func visit(_ view: NSView) {
            if let web = view as? WKWebView { found.append(web); return }
            view.subviews.forEach(visit)
        }
        for window in NSApp.windows where window.isVisible { window.contentView.map(visit) }
        return found.filter { !$0.isHiddenOrHasHiddenAncestor && $0.window != nil }
    }

    private func webElements(id: Int, done: @escaping ([[String: Any]]) -> Void) {
        let views = webViews()
        guard !views.isEmpty else { return done([]) }
        webRefs = webRefs.filter { !$0.key.hasPrefix("web\(id - 40):") }
        var results = [[[String: Any]]](repeating: [], count: views.count)
        var remaining = views.count
        for (n, view) in views.enumerated() {
            let origin = topLeft(view.window!.convertToScreen(view.convert(view.bounds, to: nil)))
            view.evaluateJavaScript(Self.readPage, in: nil, in: .defaultClient) { [weak self] result in
                MainActor.assumeIsolated {
                    if case .success(let value) = result, let rows = value as? [[String: Any]], let self {
                        results[n] = rows.compactMap { row in
                            guard let index = row["index"] as? Int, let frame = row["frame"] as? [String: Double] else { return nil }
                            let token = "web\(id):\(n):\(index)"
                            self.webRefs[token] = (view, index)
                            var entry = row
                            entry["token"] = token
                            entry["window"] = view.window?.windowNumber ?? 0
                            entry["frame"] = ["x": origin["x"]! + frame["x"]!, "y": origin["y"]! + frame["y"]!,
                                              "w": frame["w"]!, "h": frame["h"]!]
                            entry["clip"] = origin
                            return entry
                        }
                    }
                    remaining -= 1
                    if remaining == 0 { done(results.flatMap { $0 }) }
                }
            }
        }
    }

    // A click at the element's centre, as mouse events handed straight to the web view: WebKit treats it as a
    // person's gesture, which cards require before they send. Nothing is posted to the system.
    private func webPress(_ token: String, reply: @escaping ([String: Any]) -> Void) {
        guard let (view, index) = webRefs[token], let window = view.window else { return reply(["error": "unknown token"]) }
        view.evaluateJavaScript("""
        (() => { const el = window.__e2eNodes?.[\(index)]; if (!el) return null; el.scrollIntoView({ block: "nearest" });
          window.__e2eClicked = new Promise(done => addEventListener("click", () => setTimeout(done, 0), { capture: true, once: true }));
          const r = el.getBoundingClientRect(); return [r.left + r.width / 2, r.top + r.height / 2]; })()
        """, in: nil, in: .defaultClient) { result in
            MainActor.assumeIsolated {
                guard case .success(let value) = result, let point = value as? [Double], point.count == 2 else {
                    return reply(["error": "stale web element"])
                }
                // Page coordinates run from the view's top left.
                let local = NSPoint(x: point[0], y: view.isFlipped ? point[1] : view.bounds.height - point[1])
                let location = view.convert(local, to: nil)
                for type in [NSEvent.EventType.leftMouseDown, .leftMouseUp] {
                    guard let event = NSEvent.mouseEvent(with: type, location: location, modifierFlags: [],
                                                         timestamp: ProcessInfo.processInfo.systemUptime,
                                                         windowNumber: window.windowNumber, context: nil, eventNumber: 0,
                                                         clickCount: 1, pressure: type == .leftMouseDown ? 1 : 0)
                    else { return reply(["error": "no event"]) }
                    if type == .leftMouseDown { view.mouseDown(with: event) } else { view.mouseUp(with: event) }
                }
                // Replies once the page has handled the click, so no read lands between the click and its handlers.
                view.callAsyncJavaScript("await Promise.race([window.__e2eClicked, new Promise(done => setTimeout(done, 1000))])",
                                         arguments: [:], in: nil, in: .defaultClient) { _ in
                    MainActor.assumeIsolated { reply([:]) }
                }
            }
        }
    }

    private func webType(_ token: String, _ text: String) -> [String: Any] {
        guard let (view, index) = webRefs[token],
              let json = try? JSONSerialization.data(withJSONObject: [text]), let literal = String(data: json, encoding: .utf8)
        else { return ["error": "unknown token"] }
        view.evaluateJavaScript("""
        (() => { const el = window.__e2eNodes?.[\(index)]; if (!el) return; el.focus();
          if (el.isContentEditable) getSelection().selectAllChildren(el), getSelection().collapseToEnd();
          else el.setSelectionRange?.(el.value.length, el.value.length);
          document.execCommand("insertText", false, \(literal)[0]); })()
        """, in: nil, in: .defaultClient, completionHandler: nil)
        return [:]
    }

    private func web(_ request: [String: Any], reply: @escaping ([String: Any]) -> Void) {
        guard let script = request["js"] as? String else { return reply(["error": "no script"]) }
        let views = webViews()
        let index = request["view"] as? Int ?? 0
        guard views.indices.contains(index) else { return reply(["error": "no web view"]) }
        views[index].evaluateJavaScript(script, in: nil, in: .defaultClient) { result in
            MainActor.assumeIsolated {
                switch result {
                case .success(let value): reply(["value": JSONSerialization.isValidJSONObject([value]) ? value : String(describing: value)])
                case .failure(let error): reply(["error": error.localizedDescription])
                }
            }
        }
    }
}

// Views whose keys go through SwiftUI focus, which needs a key window, register their handler here.
enum VerifyKeys {
    @MainActor static var dropdown: ((String) -> Bool)?
}

// The AX client API pointed at our own pid: what outside drivers see, with no permission needed. AX calls on
// our own pid are answered on the calling thread, so this runs on the main thread.
enum AXWalk {
    static let names: [String] = ["AXRole", "AXSubrole", "AXTitle", "AXDescription", "AXValue", "AXPosition", "AXSize",
                                  "AXEnabled", "AXFocused", "AXSelected", "AXIdentifier", "AXChildren", "AXHelp",
                                  "AXPlaceholderValue", "AXTitleUIElement"]

    static func finite(_ value: CGFloat) -> Double { value.isFinite ? value : -1 }

    static func run(id: Int, max: Int, window: (Double, Double, Double, Double) -> Int)
        -> ([[String: Any]], [String: AXUIElement]) {
        let app = AXUIElementCreateApplication(getpid())
        AXUIElementSetMessagingTimeout(app, 5)
        var elements: [[String: Any]] = []
        var refs: [String: AXUIElement] = [:]
        func visit(_ element: AXUIElement, _ depth: Int, _ parent: Int?, _ number: Int) {
            guard depth <= 90, elements.count < max else { return }
            var raw: CFArray?
            guard AXUIElementCopyMultipleAttributeValues(element, names as CFArray, [], &raw) == .success,
                  let values = raw as? [AnyObject], values.count == names.count else { return }
            func value(_ i: Int) -> AnyObject? {
                let item = values[i]
                if CFGetTypeID(item) == AXValueGetTypeID(), AXValueGetType(item as! AXValue) == .axError { return nil }
                return item
            }
            let role = value(0) as? String ?? ""
            if role == "AXMenuBar" { return }
            var index = parent
            var number = number
            if depth > 0 {
                let token = "ax\(id):\(elements.count)"
                refs[token] = element
                var origin = CGPoint.zero, size = CGSize.zero
                if let position = value(5), CFGetTypeID(position) == AXValueGetTypeID() { AXValueGetValue(position as! AXValue, .cgPoint, &origin) }
                if let extent = value(6), CFGetTypeID(extent) == AXValueGetTypeID() { AXValueGetValue(extent as! AXValue, .cgSize, &size) }
                if depth == 1 { number = window(finite(origin.x), finite(origin.y), finite(size.width), finite(size.height)) }
                let description = value(3) as? String ?? ""
                var actions: CFArray?
                AXUIElementCopyActionNames(element, &actions)
                var entry: [String: Any] = [
                    "token": token, "role": role, "label": description.isEmpty ? value(2) as? String ?? "" : description,
                    "frame": ["x": finite(origin.x), "y": finite(origin.y), "w": finite(size.width), "h": finite(size.height)],
                    "enabled": value(7) as? Bool ?? true, "focused": value(8) as? Bool ?? false,
                    "selected": value(9) as? Bool ?? false, "depth": depth, "actions": actions as? [String] ?? [],
                    "window": number,
                ]
                if let subrole = value(1) as? String { entry["subrole"] = subrole }
                if let title = value(2) as? String, !title.isEmpty { entry["title"] = title }
                if let help = value(12) as? String, !help.isEmpty { entry["help"] = help }
                if let placeholder = value(13) as? String, !placeholder.isEmpty { entry["placeholder"] = placeholder }
                // The visible label a row gives its control, which outside AX clients name it by.
                if let title = value(14), CFGetTypeID(title) == AXUIElementGetTypeID() {
                    for name in ["AXValue", "AXTitle", "AXDescription"] {
                        var text: CFTypeRef?
                        if AXUIElementCopyAttributeValue(title as! AXUIElement, name as CFString, &text) == .success,
                           let text = text as? String, !text.isEmpty { entry["titled"] = text; break }
                    }
                }
                if let raw = value(4) {
                    if let string = raw as? String { entry["value"] = string }
                    else if let string = raw as? NSAttributedString { entry["value"] = string.string }
                    else if let number = raw as? NSNumber { entry["value"] = number.doubleValue.isFinite ? number.stringValue : "nan" }
                }
                if let identifier = value(10) as? String, !identifier.isEmpty { entry["id"] = identifier }
                if let parent { entry["parent"] = parent }
                index = elements.count
                elements.append(entry)
            }
            for child in value(11) as? [AXUIElement] ?? [] { visit(child, depth + 1, index, number) }
        }
        visit(app, 0, nil, 0)
        return (elements, refs)
    }
}
#endif
