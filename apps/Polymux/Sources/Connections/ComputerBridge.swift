#if os(macOS)
import Foundation
import PolymuxKit

/// Runs Computer Use on this Mac for a server that asked for it. It starts the same plugin the server would,
/// from inside this app, so the allowlist is enforced here too and the driver runs under this app's own
/// Accessibility and Screen Recording grants.
actor ComputerBridge {
    static let shared = ComputerBridge()

    private var process: Process?
    private var port = 0
    private var token = ""

    private static var helpers: URL { Bundle.main.bundleURL.appending(path: "Contents/Helpers") }
    private static var plugin: URL { helpers.appending(path: "polymux-computer-use") }
    private static var driver: URL { helpers.appending(path: "cua-driver") }

    /// Whether this build carries the plugin and the driver.
    static var supported: Bool {
        FileManager.default.isExecutableFile(atPath: plugin.path)
            && FileManager.default.isExecutableFile(atPath: driver.path)
    }

    /// Answers one request from the server: `{device, tool, args}` becomes a Computer Use call.
    func run(_ input: String) async throws -> ClientResult {
        guard let object = try JSONSerialization.jsonObject(with: Data(input.utf8)) as? [String: Any],
              let tool = object["tool"] as? String else {
            throw ConnectionError("The request names no Computer Use tool.")
        }
        try await start()
        var request = URLRequest(url: URL(string: "http://127.0.0.1:\(port)/tools/call")!)
        request.httpMethod = "POST"
        request.timeoutInterval = 200
        request.setValue("Bearer \(token)", forHTTPHeaderField: "Authorization")
        request.httpBody = try JSONSerialization.data(withJSONObject: [
            "chat": "", "agent": "", "args": ["tool": tool, "args": object["args"] ?? [String: Any]()],
        ])
        let (data, response) = try await URLSession.shared.data(for: request)
        guard (response as? HTTPURLResponse)?.statusCode == 200 else {
            throw ConnectionError("Computer Use on this Mac refused the request.")
        }
        let answer = try JSONDecoder().decode(Answer.self, from: data)
        var result = ClientResult(images: answer.images?.map { ClientImage(data: $0.data, mimeType: $0.mimeType) })
        if answer.isError == true { result.error = answer.text } else { result.output = answer.text }
        return result
    }

    #if DEBUG
    /// `--verify-computer`: runs one request the way a server's would arrive and writes the answer to the file.
    static func verify(_ path: String) async {
        var lines: [String] = []
        do {
            for input in [#"{"device":"x","tool":"get_screen_size","args":{}}"#,
                          #"{"device":"x","tool":"set_config","args":{}}"#,
                          #"{"device":"x","tool":"click","args":{}}"#] {
                let answer = try await shared.run(input)
                lines.append("\(answer.error.map { "error: \($0)" } ?? "output: \(answer.output ?? "")")")
            }
        } catch {
            lines.append("failed: \(error.localizedDescription)")
        }
        lines.append("helper processes: \(await shared.process?.processIdentifier ?? 0)")
        try? lines.joined(separator: "\n").write(toFile: path, atomically: true, encoding: .utf8)
        await shared.stop()
    }
    #endif

    /// Stops the plugin and with it the driver, as when the user turns the connection off.
    func stop() {
        process?.terminate()
        process = nil
    }

    private struct Answer: Decodable {
        struct Image: Decodable { let data: String; let mimeType: String }
        let text: String
        let images: [Image]?
        let isError: Bool?
    }

    private func start() async throws {
        if let process, process.isRunning { return }
        guard Self.supported else { throw ConnectionError("This build of Polymux can't run Computer Use.") }
        let port = try Self.freePort()
        let token = UUID().uuidString + UUID().uuidString
        let child = Process()
        child.executableURL = Self.plugin
        child.environment = [
            "HOME": NSHomeDirectory(), "PATH": "/usr/bin:/bin:/usr/sbin:/sbin", "TMPDIR": NSTemporaryDirectory(),
            "POLYMUX_PLUGIN_PORT": "\(port)", "POLYMUX_PLUGIN_TOKEN": token,
            "POLYMUX_CUA_DRIVER": Self.driver.path,
        ]
        try child.run()
        process = child
        self.port = port
        self.token = token
        for _ in 0..<50 {
            if await healthy() { return }
            try await Task.sleep(for: .milliseconds(100))
        }
        stop()
        throw ConnectionError("Computer Use didn't start on this Mac.")
    }

    private func healthy() async -> Bool {
        var request = URLRequest(url: URL(string: "http://127.0.0.1:\(port)/health")!)
        request.setValue("Bearer \(token)", forHTTPHeaderField: "Authorization")
        request.timeoutInterval = 1
        return (try? await URLSession.shared.data(for: request)).flatMap { ($0.1 as? HTTPURLResponse)?.statusCode } == 200
    }

    private static func freePort() throws -> Int {
        let fd = socket(AF_INET, SOCK_STREAM, 0)
        guard fd >= 0 else { throw ConnectionError("No port is free for Computer Use.") }
        defer { close(fd) }
        var address = sockaddr_in()
        address.sin_len = UInt8(MemoryLayout<sockaddr_in>.size)
        address.sin_family = sa_family_t(AF_INET)
        address.sin_addr.s_addr = inet_addr("127.0.0.1")
        let bound = withUnsafePointer(to: &address) {
            $0.withMemoryRebound(to: sockaddr.self, capacity: 1) { bind(fd, $0, socklen_t(MemoryLayout<sockaddr_in>.size)) }
        }
        var length = socklen_t(MemoryLayout<sockaddr_in>.size)
        let named = withUnsafeMutablePointer(to: &address) {
            $0.withMemoryRebound(to: sockaddr.self, capacity: 1) { getsockname(fd, $0, &length) }
        }
        guard bound == 0, named == 0 else { throw ConnectionError("No port is free for Computer Use.") }
        return Int(UInt16(bigEndian: address.sin_port))
    }
}
#endif
