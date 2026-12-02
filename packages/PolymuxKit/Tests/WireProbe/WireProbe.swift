import Foundation
import PolymuxKit
import Security
import Darwin
import Synchronization

private struct Start: Decodable {
    let url: URL
    let invite: String
    let issuer: URL
    let scratch: URL
    let thread: String
}

private struct Restart: Decodable { let url: URL }

private struct Snapshot: Encodable {
    let stage: String
    let cursor: Int64
    let rows: [Row]
    let runStatuses: [String]
    let liveDeltas: Int
    let caughtUp: Int64?

    struct Row: Encodable {
        let seq: Int64
        let role: String
        let status: String
        let text: String
    }
}

private struct ProbeFailure: LocalizedError {
    let errorDescription: String?
    init(_ reason: String) { errorDescription = reason }
}

private actor Endpoint {
    var url: URL
    init(_ url: URL) { self.url = url }
    func replace(_ url: URL) { self.url = url }
}

private final class FixtureTrust: NSObject, URLSessionTaskDelegate, Sendable {
    private let issuer: Data
    private let replays = Mutex<[URL]>([])

    init(issuer: Data) { self.issuer = issuer }

    func replayCursors(port: Int?) -> [String] {
        replays.withLock { urls in
            urls.filter { $0.port == port }.compactMap {
                URLComponents(url: $0, resolvingAgainstBaseURL: false)?
                    .queryItems?.first(where: { $0.name == "after" })?.value ?? "<missing>"
            }
        }
    }

    func urlSession(_ session: URLSession, task: URLSessionTask, didFinishCollecting metrics: URLSessionTaskMetrics) {
        guard let url = task.originalRequest?.url, url.lastPathComponent == "events" else { return }
        replays.withLock { $0.append(url) }
    }

    func urlSession(
        _ session: URLSession, task: URLSessionTask, didReceive challenge: URLAuthenticationChallenge,
        completionHandler: @escaping @Sendable (URLSession.AuthChallengeDisposition, URLCredential?) -> Void
    ) {
        let space = challenge.protectionSpace
        guard space.host == "127.0.0.1", space.authenticationMethod == NSURLAuthenticationMethodServerTrust,
              let trust = space.serverTrust, let root = SecCertificateCreateWithData(nil, issuer as CFData),
              SecTrustSetAnchorCertificates(trust, [root] as CFArray) == errSecSuccess,
              SecTrustSetAnchorCertificatesOnly(trust, true) == errSecSuccess,
              SecTrustEvaluateWithError(trust, nil)
        else { completionHandler(.cancelAuthenticationChallenge, nil); return }
        completionHandler(.useCredential, URLCredential(trust: trust))
    }

    func urlSession(
        _ session: URLSession, task: URLSessionTask, willPerformHTTPRedirection response: HTTPURLResponse,
        newRequest request: URLRequest, completionHandler: @escaping @Sendable (URLRequest?) -> Void
    ) {
        completionHandler(nil)
    }
}

@main
struct WireProbe {
    @MainActor static func main() async {
        do { try await run() }
        catch {
            FileHandle.standardError.write(Data("\(error.localizedDescription)\n".utf8))
            exit(EXIT_FAILURE)
        }
    }

    @MainActor private static func run() async throws {
        let start: Start = try await command()
        try verifyLoopback(start.url)
        let issuer = try Data(contentsOf: start.issuer)
        let trust = FixtureTrust(issuer: issuer)
        let session = URLSession(configuration: .ephemeral, delegate: trust, delegateQueue: nil)
        defer { session.invalidateAndCancel() }
        let invite = Invite(url: start.url.absoluteString, token: start.invite)
        let pending = start.scratch.appending(path: "claim")
        let token = try await Pairing.redeem(invite, pending: pending, session: session)
        guard token.count == 43, token != start.invite else { throw ProbeFailure("pairing returned an invalid credential") }
        let endpoint = Endpoint(start.url)
        let client = APIClient(baseURL: start.url, session: session, token: token, endpoint: { await endpoint.url })
        let cacheURL = start.scratch.appending(path: "cache.sqlite")
        let actor = try await Task.detached { LocalCacheActor(try LocalCache(url: cacheURL)) }.value
        let chat = ChatStore(client: client, actor: actor, threadID: start.thread, resumes: false)
        defer { chat.stop() }
        chat.isVisible = false // Read acknowledgements are not part of this differential.
        var observed: [Event] = []
        chat.onUpdate = { event, _ in observed.append(event) }
        await chat.start()
        try await wait("initial chat connection") { chat.isConnected }
        await chat.send(text: "First Swift message")
        let first = try await snapshot(
            "first", thread: start.thread, chat: chat, client: client, actor: actor,
            observed: { observed }, replies: ["First Swift reply"]
        )
        try write(first)

        let restart: Restart = try await command()
        try verifyLoopback(restart.url)
        try await wait("stream disconnect after server stop") { !chat.isConnected }
        // Put a turn in the journal while ChatStore still points to the old server.
        let offlineSession = URLSession(configuration: .ephemeral, delegate: FixtureTrust(issuer: issuer), delegateQueue: nil)
        defer { offlineSession.invalidateAndCancel() }
        let offline = APIClient(baseURL: restart.url, session: offlineSession, token: token)
        try await offline.send(threadID: start.thread, request: SendRequest(id: "swift-missed", text: "Missed Swift message"))
        let missed = try await committed(client: offline, thread: start.thread, after: first.cursor)
        guard missed.count == 11, missed.first?.seq == first.cursor + 1,
              missed.contains(where: { $0.message?.text == "Missed Swift reply" })
        else { throw ProbeFailure("the offline turn did not persist after the original cursor") }
        let caughtUp = missed.last!.seq
        let laterEvents = observed.count
        await endpoint.replace(restart.url)
        try await wait("automatic catch-up after restart") {
            guard chat.isConnected, chat.messages.contains(where: { $0.text == "Missed Swift reply" }) else { return false }
            return try await actor.call { try $0.cursor(threadID: start.thread) } == caughtUp
        }
        try await wait("reconnect request metrics") { !trust.replayCursors(port: restart.url.port).isEmpty }
        guard trust.replayCursors(port: restart.url.port).first == String(first.cursor) else {
            throw ProbeFailure("reconnected chat requested replay from \(trust.replayCursors(port: restart.url.port)), expected \(first.cursor)")
        }
        await chat.send(text: "Reconnected Swift message")
        try write(await snapshot(
            "restarted", thread: start.thread, chat: chat, client: client, actor: actor,
            observed: { Array(observed.dropFirst(laterEvents)) }, replies: ["First Swift reply", "Missed Swift reply", "Reconnected Swift reply"],
            after: caughtUp, caughtUp: caughtUp
        ))
    }

    private static func command<T: Decodable & Sendable>() async throws -> T {
        guard let line = await Task.detached(operation: { readLine() }).value
        else { throw ProbeFailure("probe control input closed") }
        return try JSONDecoder().decode(T.self, from: Data(line.utf8))
    }

    private static func verifyLoopback(_ url: URL) throws {
        guard url.scheme == "https", url.host() == "127.0.0.1", url.port != nil, url.user() == nil
        else { throw ProbeFailure("fixture requires loopback TLS") }
    }

    private static func write(_ snapshot: Snapshot) throws {
        var line = try JSONEncoder().encode(snapshot)
        line.append(0x0a)
        try FileHandle.standardOutput.write(contentsOf: line)
    }

    @MainActor private static func wait(
        _ stage: String, _ ready: () async throws -> Bool
    ) async throws {
        let deadline = ContinuousClock.now + .seconds(12)
        repeat {
            if try await ready() { return }
            try await Task.sleep(for: .milliseconds(30))
        } while ContinuousClock.now < deadline
        throw ProbeFailure("timed out waiting for \(stage)")
    }

    @MainActor private static func snapshot(
        _ stage: String, thread: String, chat: ChatStore, client: APIClient, actor: LocalCacheActor,
        observed: () -> [Event], replies: [String], after: Int64 = 0, caughtUp: Int64? = nil
    ) async throws -> Snapshot {
        try await wait("\(stage) live reply and idle cursor") {
            guard let last = observed().last(where: { $0.type == EventType.agentPresence && $0.active == false && $0.seq > after }),
                  chat.messages.filter({ $0.role == MessageRole.assistant }).map(\.text) == replies
            else { return false }
            return try await actor.call { try $0.cursor(threadID: thread) } == last.seq
        }
        let cursor = try await actor.call { try $0.cursor(threadID: thread) }
        let deltas = observed().filter { $0.type == EventType.messageDelta && $0.seq > after }
        guard !deltas.isEmpty, chat.messages.count == replies.count * 2,
              Set(chat.messages.map(\.id)).count == chat.messages.count,
              chat.messages.allSatisfy({ $0.status == MessageStatus.done }),
              try await actor.call({ try $0.pending(threadID: thread).isEmpty })
        else { throw ProbeFailure("live stream or durable outbox state did not converge") }
        let runs: [Run], earlier: [Run]
        do {
            runs = try await client.toolRuns(threadID: thread)
            guard let last = chat.messages.last else { throw ProbeFailure("missing transcript") }
            earlier = try await client.toolRuns(threadID: thread, before: last.seq)
        }
        catch { throw ProbeFailure("GET tool-runs failed through PolymuxKit: \(error)") }
        do {
            _ = try await client.toolRuns(threadID: thread, before: -1)
            throw ProbeFailure("GET tool-runs accepted a negative cursor")
        } catch ClientError.response(400, "Invalid cursor.") {
            // The SDK decoded the cursor error rather than a route or transport error.
        }
        guard runs.count == replies.count, runs.allSatisfy({ $0.status == RunStatus.completed }),
              chat.runs.max(by: { $0.seq < $1.seq }) == runs.last,
              earlier.map(\.id) == Array(runs.dropLast()).map(\.id)
        else {
            throw ProbeFailure("\(stage): server runs \(runs.map { "\($0.status):\($0.seq):\($0.id)" }), "
                + "cached \(chat.runs.map { "\($0.status):\($0.seq):\($0.id)" }), "
                + "earlier \(earlier.map(\.id)), transcript \(chat.messages.map(\.seq))")
        }
        let rows = chat.messages.map { Snapshot.Row(seq: $0.seq, role: $0.role, status: $0.status, text: $0.text) }
        return Snapshot(stage: stage, cursor: cursor, rows: rows, runStatuses: runs.map(\.status), liveDeltas: deltas.count, caughtUp: caughtUp)
    }

    @MainActor private static func committed(client: APIClient, thread: String, after: Int64) async throws -> [Event] {
        var page: [Event] = []
        try await wait("offline message persisted on the restarted server") {
            page = try await client.events(threadID: thread, after: after)
            return page.last?.type == EventType.agentPresence && page.last?.active == false
        }
        return page
    }
}
