#if DEBUG
import Foundation
import PolymuxKit

/// The plugin routes for UI checks: --verify-plugins, empty with --verify-plugins-empty.
final class PluginFixture: @unchecked Sendable {
    private let lock = NSLock()
    private var layout = PluginLayout(switcher: ["chats", "board"],
                                      buttons: PluginFixture.webOn ? [["canvas"]] : PluginFixture.permissions ? [["permissions"]] : [["notes", "tasks"], ["drive"]])
    private var installing: String?
    private var rules = PermissionRules()
    private static let permissions = CommandLine.arguments.contains("--verify-permissions")
    static let webOn = CommandLine.arguments.contains("--verify-plugin-web")
    private static let page = """
    <!doctype html><html><head><title>Canvas</title><meta name="viewport" content="width=device-width,initial-scale=1"><style>
    html, body { margin: 0; height: 100%; background: #2f6f5e; color: #fff; font: 15px system-ui; }
    body { padding: 64px 16px 16px; box-sizing: border-box; }
    </style></head><body><h1>Fixture page</h1>
    <button onclick="fetch('api/ping').then(r => r.json()).then(j => document.querySelector('p').textContent = j.answer + ' in ' + polymux.chat)">Ping</button>
    <button onclick="polymux.close()">Finish</button><p></p></body></html>
    """
    private var installed: [Plugin] = PluginFixture.webOn ? [
        Plugin(name: "canvas", title: "Canvas", description: "A page of its own.", symbol: "paintbrush", selectedSymbol: "paintbrush.fill",
               version: "0.1.0", kind: PluginKind.scoped, surface: "web", page: "index.html",
               hideClose: CommandLine.arguments.contains("--verify-plugin-noclose"), state: PluginState.ready, source: "Made by Aria", chats: ["t-chief"]),
    ] : PluginFixture.permissions ? [
        Plugin(name: "permissions", title: "Permissions", description: "Set rules a chat's bots can't break.",
               symbol: "lock.shield", selectedSymbol: "lock.shield.fill", version: "0.1.0", kind: PluginKind.scoped,
               surface: "permissions", state: PluginState.ready, source: "example/permissions", chats: ["t-chief"]),
    ] : CommandLine.arguments.contains("--verify-plugin-brands") ? [
        // Installed before their manifests named a symbol, as on existing servers.
        Plugin(name: "tailscale", title: "Tailscale", description: "Reach this server from your other devices over your tailnet.",
               symbol: "", version: "0.1.0", kind: PluginKind.global, state: PluginState.ready, source: "CarlvinceTan/polymux-official-plugins"),
        Plugin(name: "opentunnel", title: "OpenTunnel", description: "Reach this server through an OpenTunnel route.",
               symbol: "", version: "0.1.0", kind: PluginKind.global, state: PluginState.ready, source: "CarlvinceTan/polymux-official-plugins"),
    ] : CommandLine.arguments.contains("--verify-plugins-empty") ? [] : [
        PluginFixture.board(state: PluginState.ready),
        PluginFixture.scoped("notes", "Notes", "doc.text", chats: ["t-chief", "grp-trip"]),
        PluginFixture.scoped("tasks", "Tasks", "checkmark.circle", chats: ["t-chief"]),
        PluginFixture.scoped("drive", "Drive", "externaldrive", chats: ["t-chief", "t-aria"]),
        Plugin(name: "quiet", title: "Quiet", description: "Adds a skill.", symbol: "sparkles", version: "1.0.0",
               kind: PluginKind.scoped, state: PluginState.ready, source: "example/quiet"),
    ]

    private static func board(state: String) -> Plugin {
        Plugin(name: "board", title: "Board", description: "A Global plugin of its own.",
               symbol: "square.grid.2x2", selectedSymbol: "square.grid.2x2.fill", version: "1.0.0", kind: PluginKind.global,
               surface: SampleSurface.name, state: state, source: "CarlvinceTan/polymux@1234567")
    }

    private static func scoped(_ name: String, _ title: String, _ symbol: String, chats: [String]) -> Plugin {
        Plugin(name: name, title: title, description: "\(title) for a chat.", symbol: symbol, selectedSymbol: symbol + ".fill", version: "1.0.0",
               kind: PluginKind.scoped, surface: SampleSurface.name, state: PluginState.ready,
               source: "example/\(name)", chats: chats)
    }

    private var market: [MarketPlugin] {
        [MarketPlugin(name: "board", title: "Board", description: "A Global plugin of its own.", symbol: "square.grid.2x2",
                      author: "Polymux", kind: PluginKind.global, surface: SampleSurface.name, version: "1.0.0",
                      source: "CarlvinceTan/polymux@1234567", compatible: true,
                      installed: installed.contains { $0.name == "board" } ? "1.0.0" : nil)]
    }

    func response(_ request: URLRequest) throws -> Data {
        try lock.withLock {
            let path = request.url!.path
            let name = request.url!.lastPathComponent
            let encoder = JSONEncoder()
            if path == "/plugins/canvas/ui/index.html" { return Data(Self.page.utf8) }
            if path == "/plugins/canvas/api/ping" { return Data(#"{"answer":"Service answered"}"#.utf8) }
            if path.hasPrefix("/plugins/permissions/api/") {
                if request.httpMethod == "PUT" {
                    rules = try JSONDecoder().decode(PermissionRules.self, from: body(request))
                    rules.exposed = rules.rules.contains { $0.kind == "read" || $0.kind == "write" }
                        && !rules.rules.contains { $0.kind == "command" }
                }
                return try encoder.encode(rules)
            }
            switch (request.httpMethod, path) {
            case ("GET", "/plugins/market"):
                return try encoder.encode(market)
            case ("GET", "/plugins"):
                defer {
                    if let installing, let index = installed.firstIndex(where: { $0.name == installing }) {
                        installed[index].state = PluginState.ready
                        self.installing = nil
                    }
                }
                return try encoder.encode(PluginList(installed: installed, layout: layout))
            case ("POST", "/plugins"):
                let board = Self.board(state: PluginState.installing)
                installed.removeAll { $0.name == board.name }
                installed.append(board)
                installing = board.name
                if !layout.switcher.contains(board.name) { layout.switcher.append(board.name) }
                return try encoder.encode(board)
            case ("PUT", "/plugins/layout"):
                layout = try JSONDecoder().decode(PluginLayout.self, from: body(request))
                return try encoder.encode(layout)
            case ("PATCH", _):
                let patch = try JSONDecoder().decode(UpdatePlugin.self, from: body(request))
                guard let index = installed.firstIndex(where: { $0.name == name }) else { return Data() }
                installed[index].chats = patch.chats
                return try encoder.encode(installed[index])
            case ("DELETE", _):
                installed.removeAll { $0.name == name }
                layout.switcher.removeAll { $0 == name }
                return Data()
            default:
                return Data()
            }
        }
    }

    private func body(_ request: URLRequest) -> Data {
        if let data = request.httpBody { return data }
        guard let stream = request.httpBodyStream else { return Data() }
        stream.open()
        defer { stream.close() }
        var data = Data()
        var buffer = [UInt8](repeating: 0, count: 4096)
        while stream.hasBytesAvailable {
            let read = stream.read(&buffer, maxLength: buffer.count)
            if read <= 0 { break }
            data.append(buffer, count: read)
        }
        return data
    }
}
#endif
