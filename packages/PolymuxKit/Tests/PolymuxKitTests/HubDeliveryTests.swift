import Foundation
import Testing
@testable import PolymuxKit

@Suite @MainActor struct HubDeliveryTests {
    @Test(arguments: [true, false])
    func reconnectKeepsUnreadUntilTheServiceClearsIt(restored: Bool) async throws {
        try await withHub(restored: restored) { hub, cache, service in
            hub.open("south")
            try await wait { service.reads == 1 }
            await hub.loadHistory("south")
            #expect(hub.unread(on: "slack", account: "South") == 4)
            let offline: [HubChat]? = await cache.snapshot("hub-chats")
            #expect(offline == service.chats)

            async let _: Void = hub.run()
            try await wait { service.following }
            #expect(hub.unread(on: "slack", account: "South") == 4)
            hub.open("south")
            try await wait { hub.unread(on: "slack", account: "South") == 0 }
            #expect(service.reads == 2)
            #expect(hub.unread(on: "slack", account: "North") == 2)
            let online: [HubChat]? = await cache.snapshot("hub-chats")
            #expect(online == service.chats)
        }
    }

    @Test(arguments: [nil, "north"] as [String?])
    func sendingToAnInactiveRoomDoesNotMarkItRead(selected: String?) async throws {
        try await withHub { hub, _, service in
            hub.chat = selected
            #expect(await hub.send("Hello", chat: "south"))
            #expect(service.reads == 0)
            #expect(hub.unread(on: "slack", account: "South") == 4)
        }
    }

    @Test func aLateReceiptCannotClearNewUnreadMessages() async throws {
        try await withHub { hub, cache, service in
            async let _: Void = hub.run()
            try await wait { service.following }
            hub.chat = "south"
            service.holdRead = true
            async let sent = hub.send("Hello", chat: "south")
            try await wait { service.reads == 1 }
            #expect(hub.unread(on: "slack", account: "South") == 4)
            service.chats[1].unread = 1
            service.updates.continuation.yield()
            try await wait { hub.unread(on: "slack", account: "South") == 1 }
            service.release.continuation.yield()
            let succeeded = await sent
            #expect(succeeded)
            #expect(hub.unread(on: "slack", account: "South") == 1)
            let saved: [HubChat]? = await cache.snapshot("hub-chats")
            #expect(saved == service.chats)
        }
    }

    @Test func removedAccountCannotSendBeforeOrAfterLateMemberLookup() async throws {
        try await withHub { hub, _, service in
            hub.source = .platform("slack")
            hub.account = "North"
            hub.chat = "north"
            service.holdMembers = true
            async let lookup: Void = hub.loadMembers("north")
            try await wait { service.lookupStarted }
            service.accounts.removeFirst()
            service.chats.removeFirst()
            let text = "Hello @rae_north"
            let pending = HubMentionText.mentions(in: text, members: hub.members["north"] ?? [], group: true)
            #expect(pending == nil)
            #expect(await !hub.send(text, chat: "north", mentions: pending))
            service.release.continuation.yield()
            await lookup
            let late = try #require(HubMentionText.mentions(in: text, members: hub.members["north"] ?? [], group: true))
            #expect(await !hub.send(text, chat: "north", mentions: late))
            #expect(service.posts.isEmpty)
            #expect(hub.issue != nil)
        }
    }

    @Test func onlyCompleteCurrentMentionsReachTheOriginalRoom() async throws {
        try await withHub { hub, _, service in
            await hub.loadMembers("north")
            let members = try #require(hub.members["north"])
            let text = "Hello @rae_north"
            let known = try #require(HubMentionText.mentions(in: text, members: members, group: true))
            let mixed = text + " and @unknown"
            let partial = HubMentionText.mentions(in: mixed, members: members, group: true)
            #expect(await !hub.send(mixed, chat: "north", mentions: partial))
            service.members[0].id = "@different:test"
            #expect(await !hub.send(text, chat: "north", mentions: known))
            service.members = members
            let north = service.accounts.removeFirst()
            #expect(await !hub.send(text, chat: "north", mentions: known))
            service.accounts.append(north)
            service.chats[0].accounts = ["South"]
            #expect(await !hub.send(text, chat: "north", mentions: known))
            service.chats[0].accounts = ["North"]
            #expect(await hub.send(text, chat: "north", mentions: known))
            #expect(hub.issue == nil)
            #expect(await hub.send("mail rae@example.test", chat: "north"))
            #expect(service.posts.map(\.chat) == ["north", "north"])
            #expect(service.posts.map(\.body.text) == [text, "mail rae@example.test"])
            #expect(service.posts.first?.body.mentions == HubMentions(users: [HubMention(id: "@north:test", label: "@rae_north")]))
            #expect(service.posts.last?.body.mentions == nil)
        }
    }

    @Test func changingAccountsDuringVerificationDoesNotRedirectTheMention() async throws {
        try await withHub { hub, _, service in
            hub.account = "North"
            service.holdMembers = true
            let text = "Hello @rae_north"
            let known = try #require(HubMentionText.mentions(in: text, members: service.members, group: true))
            async let sent = hub.send(text, chat: "north", mentions: known)
            try await wait { service.lookupStarted }
            hub.account = "South"
            service.release.continuation.yield()
            let succeeded = await sent
            #expect(!succeeded)
            #expect(service.posts.isEmpty)
        }
    }

    @Test func aPickedHandleCannotChangeIdentityBeforeSubmit() {
        let first = HubMember(id: "@one:test", name: "Rae")
        let second = HubMember(id: "@two:test", name: "Rae")
        let picked = ["@rae": first.id]
        let text = "Hello @rae, @rae!"
        #expect(HubMentionText.mentions(in: text, members: [second, first], group: true, picked: picked) == nil)
        #expect(HubMentionText.mentions(in: text, members: [first, second], group: true, picked: picked)?.users.map(\.id) == [first.id])
        #expect(HubMentionText.mentions(in: text, members: [HubMember(name: "Rae")], group: true) == nil)
        let namedEveryone = HubMember(id: "@one:test", name: "Everyone")
        #expect(HubMentionText.mentions(in: "@everyone", members: [namedEveryone], group: true) == HubMentions(everyone: true))
    }

    private func withHub(restored: Bool = true, _ test: (HubStore, LocalCacheActor, HubService) async throws -> Void) async throws {
        let service = HubService()
        let host = ProbeProtocol.routes.add { try await service.handle($0) }
        defer { ProbeProtocol.routes.remove(host) }
        let folder = FileManager.default.temporaryDirectory.appending(path: "hub-\(UUID())")
        defer { try? FileManager.default.removeItem(at: folder) }
        let cache = LocalCacheActor(try await CacheWork.open(folder.appending(path: "cache.sqlite")))
        let config = URLSessionConfiguration.ephemeral
        config.protocolClasses = [ProbeProtocol.self]
        let client = APIClient(baseURL: URL(string: "http://\(host)")!, session: URLSession(configuration: config), token: "isolated")
        let hub = HubStore(client: client, cache: cache)
        if restored {
            await cache.saveSnapshot("hub-chats", service.chats)
            await hub.restore()
        } else {
            _ = await hub.preload(0)
        }
        try await test(hub, cache, service)
    }

    private func wait(_ ready: () -> Bool) async throws {
        let deadline = ContinuousClock.now + .seconds(3)
        while !ready(), ContinuousClock.now < deadline { try await Task.sleep(for: .milliseconds(10)) }
        try #require(ready())
    }
}

@MainActor private final class HubService {
    var accounts = [HubAccount(id: "North"), HubAccount(id: "South")]
    var chats = [HubChat(id: "north", platform: "slack", group: true, unread: 2, accounts: ["North"]),
                 HubChat(id: "south", platform: "slack", group: true, unread: 4, accounts: ["South"])]
    var reads = 0
    var holdRead = false
    var following = false
    let updates = AsyncStream<Void>.makeStream()
    var members = [HubMember(id: "@north:test", name: "Rae North")]
    var holdMembers = false
    var lookupStarted = false
    let release = AsyncStream<Void>.makeStream()
    var posts: [(chat: String, body: HubSend)] = []

    func handle(_ request: URLRequest) async throws -> (Int, Data) {
        let url = request.url!
        let encoder = JSONEncoder()
        switch (request.httpMethod, url.path) {
        case ("GET", "/plugins/hub/api/chats"):
            if url.query != nil {
                following = true
                for await _ in updates.stream { break }
            }
            return (200, try encoder.encode(HubChanges(revision: 1, chats: chats)))
        case ("GET", "/plugins/hub/api/chats/south/messages"):
            let page = url.query == nil ? HubPage(messages: [HubMessage(id: "last", chat: "south")], before: "older") : HubPage()
            return (200, try encoder.encode(page))
        case ("GET", "/plugins/hub/api/chats/north/members"):
            let snapshot = members
            if holdMembers {
                holdMembers = false
                lookupStarted = true
                for await _ in release.stream { break }
            }
            return (200, try encoder.encode(snapshot))
        case ("GET", "/plugins/hub/api/chats/north/messages"):
            return (200, try encoder.encode(HubPage()))
        case ("POST", _) where url.lastPathComponent == "messages":
            posts.append((url.deletingLastPathComponent().lastPathComponent, try JSONDecoder().decode(HubSend.self, from: requestBody(request))))
            return (204, Data())
        case ("POST", "/plugins/hub/api/chats/south/messages/last/read"):
            reads += 1
            if holdRead {
                for await _ in release.stream { break }
                return (204, Data())
            }
            if reads == 1 { throw URLError(.notConnectedToInternet) }
            chats[1].unread = 0
            return (204, Data())
        case ("GET", "/plugins/hub/api/status"):
            return (200, try encoder.encode(HubStatus(platforms: [HubPlatform(id: "slack", accounts: accounts)])))
        case ("GET", "/plugins/hub/api/links"), ("GET", "/plugins/hub/api/broadcasts"):
            return (200, Data("[]".utf8))
        default:
            return (404, Data())
        }
    }
}
