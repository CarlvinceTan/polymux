import SwiftUI

extension View {
    func appMenu<Menu: View>(destructive: Set<String> = [], verify: String? = nil, @ViewBuilder content: () -> Menu) -> some View {
        #if os(macOS)
        overlay { ContextMenu(content: content(), destructive: destructive).accessibilityHidden(true) }
            .accessibilityActions { content() }
            #if DEBUG
            .overlay {
                if VerifyControls.enabled, let verify {
                    VerifyMenu(label: verify, content: content()).frame(width: 1, height: 1)
                }
            }
            #endif
        #else
        contextMenu(menuItems: content)
        #endif
    }
}

#if os(macOS)
import AppKit

#if DEBUG
extension View {
    func verifyMenu<Items: View>(_ title: String, @ViewBuilder items: () -> Items) -> some View {
        overlay {
            if VerifyControls.enabled {
                VerifyMenu(label: title, content: items()).frame(width: 1, height: 1)
            }
        }
    }

    func verifyPicker(_ title: String) -> some View {
        verifyMenu(title) { self.pickerStyle(.inline) }
    }
}

// Hidden scroll indicators leave no AX scrollbar for the driver to adjust.
struct VerifyScroll: View {
    static let began = Notification.Name("VerifyScroll.began")
    static let ended = Notification.Name("VerifyScroll.ended")
    @State private var request = ""
    @State private var accepted = ""

    var body: some View {
        ZStack {
            command
            VerifyTracking()
            // Some grouped forms loop in AppKit's autofill heuristics on field focus.
            ForEach([-1, 1], id: \.self) { direction in
                Button {
                    guard let view = area(count: 1, index: 0) else { return }
                    view.documentView?.scroll(NSPoint(x: view.documentVisibleRect.minX,
                        y: view.documentVisibleRect.minY + CGFloat(direction) * view.documentVisibleRect.height * 0.6))
                } label: { Color.clear.frame(width: 2, height: 2) }
                .buttonStyle(.plain)
                .accessibilityLabel("Test scroll page \(direction)")
            }
        }
    }

    private var command: some View {
        TextField("", text: $request)
            .textFieldStyle(.plain)
            .foregroundStyle(.clear)
            .accessibilityLabel("Test scroll:" + accepted)
            .onChange(of: request) { _, request in
                let parts = request.split(separator: ":").compactMap { Int($0) }
                guard parts.count == 5, (-100...100).contains(parts[2]),
                      let view = area(count: parts[0], index: parts[1]),
                      let document = view.documentView else { return }
                let clip = view.contentView
                var next = clip.bounds
                if parts[3] == 1 {
                    next.origin.x += CGFloat(parts[2]) * 24
                } else {
                    next.origin.y += CGFloat(parts[2]) * 24 * (document.isFlipped ? 1 : -1)
                }
                NotificationCenter.default.post(name: Self.began, object: view)
                clip.scroll(to: clip.constrainBoundsRect(next).origin)
                view.reflectScrolledClipView(clip)
                DispatchQueue.main.asyncAfter(deadline: .now() + 0.12) {
                    NotificationCenter.default.post(name: Self.ended, object: view)
                }
                accepted = request
            }
    }

    private func area(count: Int, index: Int) -> NSScrollView? {
        let windows = NSApp.windows.filter { $0.isVisible && $0.title == "Polymux" }
        guard windows.count == 1 else { return nil }
        var areas: [NSScrollView] = []
        func visit(_ item: Any, _ depth: Int) {
            guard depth <= 50 else { return }
            if let ax = item as? NSAccessibilityProtocol {
                if let view = item as? NSScrollView, ax.accessibilityRole() == .scrollArea { areas.append(view) }
                for child in ax.accessibilityChildren() ?? [] { visit(child, depth + 1) }
            } else if let object = item as? NSObject {
                // SwiftUI's modal containers expose children without adopting the protocol.
                let selector = #selector(NSAccessibilityProtocol.accessibilityChildren)
                if object.responds(to: selector), let children = object.perform(selector)?.takeUnretainedValue() as? [Any] {
                    for child in children { visit(child, depth + 1) }
                }
            }
        }
        visit(windows[0], 0)
        guard areas.count == count, areas.indices.contains(index) else { return nil }
        return areas[index]
    }
}

enum VerifyControls {
    static let enabled: Bool = {
        guard CommandLine.arguments.contains("--verify-e2e"),
              let id = Bundle.main.bundleIdentifier,
              id.range(of: #"^com\.flarehq\.polymux\.app\.test\.[0-9]+(\.fixture)?$"#, options: .regularExpression) != nil,
              let data = ProcessInfo.processInfo.environment["POLYMUX_DATA_DIR"] else { return false }
        let root = Bundle.main.bundleURL.deletingLastPathComponent().standardizedFileURL
        return root.appendingPathComponent("data").path == URL(fileURLWithPath: data).standardizedFileURL.path
    }()
}

// Deep SwiftUI descendants can track a menu without exposing it as an app surface.
private struct VerifyTracking: NSViewRepresentable {
    func makeNSView(context: Context) -> Container { Container() }
    func updateNSView(_ view: Container, context: Context) {}

    final class Container: NSView {
        override func isAccessibilityElement() -> Bool { true }
        override func accessibilityRole() -> NSAccessibility.Role? { .group }
        override func accessibilityChildren() -> [Any]? {
            guard let menu = VerifyButton.tracking else { return [] }
            return [menu]
        }
    }
}

// An AX press opens the menu after the action returns, outside its tracking loop.
final class VerifyButton: NSButton {
    static weak var tracking: NSMenu?
    var build: (() -> NSMenu)?

    init() {
        super.init(frame: .zero)
        title = ""
        isBordered = false
        target = self
        action = #selector(openMenu)
    }

    required init?(coder: NSCoder) { nil }

    @objc private func openMenu() {
        // The E2E channel reads and chooses from a plain menu itself, with no tracking loop to race; rows drawn
        // by their own views are only reachable while the menu shows.
        if E2EChannel.shared.serving, let menu = build?(), !menu.items.contains(where: { $0.view != nil }) {
            return E2EChannel.shared.offer(menu)
        }
        perform(#selector(showMenu), with: nil, afterDelay: 0, inModes: [.default])
    }

    override func accessibilityPerformPress() -> Bool {
        guard isEnabled else { return false }
        openMenu()
        return true
    }

    @objc private func showMenu() {
        guard let menu = build?() else { return }
        Self.tracking = menu
        defer { Self.tracking = nil }
        menu.popUp(positioning: nil, at: .zero, in: self)
    }
}

struct VerifyMenu<Content: View>: NSViewRepresentable {
    let label: String
    let content: Content

    func makeNSView(context: Context) -> VerifyButton { VerifyButton() }

    func updateNSView(_ view: VerifyButton, context: Context) {
        view.setAccessibilityLabel("Test menu: " + label)
        let items = content.environment(\.self, context.environment)
        view.build = {
            let menu = NSHostingMenu(rootView: items)
            menu.allowsContextMenuPlugIns = false
            menu.update()
            return menu
        }
    }
}
#endif

private struct ContextMenu<Content: View>: NSViewRepresentable {
    let content: Content
    let destructive: Set<String>

    func makeNSView(context: Context) -> ContextView {
        ContextView()
    }

    func updateNSView(_ view: ContextView, context: Context) {
        let content = AnyView(content.environment(\.self, context.environment))
        let appearance = NSAppearance(named: context.environment.colorScheme == .dark ? .darkAqua : .aqua)
        view.build = {
            let menu = NSHostingMenu(rootView: content)
            menu.appearance = appearance
            menu.allowsContextMenuPlugIns = false
            menu.update()
            for item in menu.items where item.isSeparatorItem { item.setAccessibilityElement(false) }
            for item in menu.items where destructive.contains(item.title) {
                item.attributedTitle = NSAttributedString(string: item.title, attributes: [.foregroundColor: NSColor.systemRed])
            }
            return menu
        }
        view.enabled = context.environment.isEnabled
    }
}

private final class ContextView: NSView {
    var build: (() -> NSMenu)?
    var enabled = true
    override var acceptsFirstResponder: Bool { false }

    override func hitTest(_ point: NSPoint) -> NSView? {
        guard enabled, let event = NSApp.currentEvent,
              event.type == .rightMouseDown || (event.type == .leftMouseDown && event.modifierFlags.contains(.control)) else { return nil }
        if let content = window?.contentView, containsMenu(in: content, at: convert(point, to: nil)) { return nil }
        return super.hitTest(point)
    }

    private func containsMenu(in view: NSView, at point: NSPoint) -> Bool {
        for child in view.subviews where !child.isHidden {
            let active = (child as? ContextView)?.enabled ?? (child as? MenuAnchor)?.enabled ?? false
            if child !== self, active, child.bounds.width * child.bounds.height < bounds.width * bounds.height,
               child.bounds.contains(child.convert(point, from: nil)) { return true }
            if containsMenu(in: child, at: point) { return true }
        }
        return false
    }

    override func rightMouseDown(with event: NSEvent) { showMenu(event) }
    override func mouseDown(with event: NSEvent) { showMenu(event) }

    override func menu(for event: NSEvent) -> NSMenu? { enabled ? build?() : nil }

    private func showMenu(_ event: NSEvent) {
        guard let menu = menu(for: event) else { return }
        NSMenu.popUpContextMenu(menu, with: event, for: self)
    }
}
#endif
