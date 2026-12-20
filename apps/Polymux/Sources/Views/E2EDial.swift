#if DEBUG
import Foundation

// iOS transport for the Tear sweep: the app dials the test's loopback TCP listener (the simulator shares the
// Mac's loopback) and serves the same newline-delimited JSON as the macOS socket. Started only when
// POLYMUX_E2E_ADDR (127.0.0.1:PORT) and POLYMUX_E2E_TOKEN are set, which a normal launch never has.
// Frames, geometry, environment, focus and probes are answered through `E2EDriver`; "ping" answers itself.
// The first line sent is {"hello":"app","token":...}; the test drops a connection that sends another token.
enum E2EDial {
    @MainActor static func start() {
        let env = ProcessInfo.processInfo.environment
        guard let address = env["POLYMUX_E2E_ADDR"], let token = env["POLYMUX_E2E_TOKEN"],
              let colon = address.lastIndex(of: ":"), address[..<colon] == "127.0.0.1",
              let port = UInt16(address[address.index(after: colon)...]) else { return }
        Thread.detachNewThread { connect(port: port, token: token) }
    }

    nonisolated private static func connect(port: UInt16, token: String) {
        // The test may not be listening yet; retry for 30 s, as Tear's own dial-in wait does.
        for _ in 0..<300 {
            let fd = socket(AF_INET, SOCK_STREAM, 0)
            guard fd >= 0 else { return }
            var one: Int32 = 1
            setsockopt(fd, IPPROTO_TCP, TCP_NODELAY, &one, socklen_t(MemoryLayout<Int32>.size))
            var address = sockaddr_in()
            address.sin_family = sa_family_t(AF_INET)
            address.sin_port = port.bigEndian
            address.sin_addr.s_addr = inet_addr("127.0.0.1")
            let connected = withUnsafePointer(to: &address) {
                $0.withMemoryRebound(to: sockaddr.self, capacity: 1) { Darwin.connect(fd, $0, socklen_t(MemoryLayout<sockaddr_in>.size)) }
            }
            if connected == 0 {
                send(fd, ["hello": "app", "token": token])
                serve(fd)
                return
            }
            close(fd)
            usleep(100_000)
        }
        NSLog("E2EDial: no listener on 127.0.0.1:%d", Int(port))
    }

    nonisolated private static func serve(_ fd: Int32) {
        var buffer = Data()
        var chunk = [UInt8](repeating: 0, count: 65536)
        while true {
            let count = read(fd, &chunk, chunk.count)
            guard count > 0 else { close(fd); return }
            buffer.append(contentsOf: chunk[0..<count])
            while let end = buffer.firstIndex(of: 10) {
                let line = Data(buffer[buffer.startIndex..<end])
                buffer = Data(buffer[(end + 1)...])
                nonisolated(unsafe) let request = (try? JSONSerialization.jsonObject(with: line)) as? [String: Any]
                DispatchQueue.main.async {
                    MainActor.assumeIsolated { answer(request, fd: fd) }
                }
            }
        }
    }

    @MainActor private static func answer(_ request: [String: Any]?, fd: Int32) {
        guard let request, let command = request["cmd"] as? String else { return send(fd, ["ok": false, "error": "bad request"]) }
        let id = request["id"]
        let reply: ([String: Any]) -> Void = { body in
            var body = body
            body["ok"] = body["error"] == nil
            if let id { body["id"] = id }
            send(fd, body)
        }
        if command == "ping" { return reply(["pong": true]) }
        if !E2EDriver.handle(command, request, reply: reply) { reply(["error": "unknown command \(command)"]) }
    }

    nonisolated private static func send(_ fd: Int32, _ body: [String: Any]) {
        guard var data = try? JSONSerialization.data(withJSONObject: body) else { return }
        data.append(10)
        data.withUnsafeBytes { raw in
            var offset = 0
            while offset < raw.count {
                let n = write(fd, raw.baseAddress! + offset, raw.count - offset)
                if n <= 0 { break }
                offset += n
            }
        }
    }
}
#endif
