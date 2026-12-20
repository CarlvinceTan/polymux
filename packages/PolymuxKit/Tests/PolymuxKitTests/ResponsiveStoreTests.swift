import Foundation
import Testing
@testable import PolymuxKit
@testable import PolymuxAvatar

@MainActor struct ResponsiveStoreTests {
    @Test func delayedThreadsPreserveTheStreamingPreview() async throws {
        let rig = try await ResponsiveRig()
        defer { rig.close() }
        let old = Thread(id: "chat", agentID: "chat", lastSeq: 1, lastMessage: ResponsiveBackend.message("old", text: "Old"))
        try await rig.cache.call { try $0.save(agents: [], threads: [old]) }
        let sidebar = SidebarStore(client: rig.client, cache: rig.rawCache)
        await sidebar.load()
        let other = Thread(id: "other", agentID: "other", lastSeq: 4)
        try await rig.backend.reply("GET /threads", [old, other], hold: true)
        let refresh = Task { await sidebar.refresh() }
        try await eventually { await rig.backend.count("GET /threads") == 1 }
        let sent = Message(id: "sent", threadID: "chat", role: MessageRole.user, status: MessageStatus.done, seq: 2)
        let reply = Message(id: "reply", threadID: "chat", role: MessageRole.assistant, status: MessageStatus.streaming, seq: 3)
        sidebar.note(Event(seq: 2, conversationID: "chat", type: EventType.messageDone, message: sent))
        sidebar.note(Event(seq: 3, conversationID: "chat", type: EventType.messageStart, message: reply))
        await sidebar.settled()
        await rig.backend.release()
        await refresh.value
        #expect(sidebar.lastFinished["chat"]?.id == "sent")
        #expect(sidebar.displayed("chat")?.lastMessage == reply)
        #expect(sidebar.displayed("other") == other)
        #expect(try await rig.cache.call { try $0.threads().first { $0.id == "chat" }?.lastMessage } == reply)
    }

    @Test func aRefreshSavingToDiskCannotOverwriteANewerStreamSave() async throws {
        let rig = try await ResponsiveRig()
        defer { rig.close() }
        let sidebar = SidebarStore(client: rig.client, cache: rig.rawCache)
        let old = Thread(id: "chat", agentID: "chat", lastSeq: 1, lastMessage: ResponsiveBackend.message("old", text: "Old"))
        try await rig.backend.reply("GET /threads", [old])
        await sidebar.cacheActor.parkSave()
        let refresh = Task { await sidebar.refresh() }
        try await eventually { await sidebar.cacheActor.isParked }
        let sent = Message(id: "sent", threadID: "chat", role: MessageRole.user, status: MessageStatus.done, seq: 2)
        sidebar.note(Event(seq: 2, conversationID: "chat", type: EventType.messageDone, message: sent))
        await sidebar.settled()
        await sidebar.cacheActor.release()
        await refresh.value
        await sidebar.settled()
        #expect(sidebar.displayed("chat")?.lastMessage == sent)
        #expect(try await sidebar.cacheActor.call { try $0.threads().first?.lastMessage } == sent)
    }

    @Test func catchUpKeepsTheQuotedRowLoadedDuringReplay() async throws {
        let rig = try await ResponsiveRig()
        defer { rig.close() }
        let rows = (1...106).map { Message(id: "m\($0)", threadID: "chat", status: MessageStatus.done, seq: Int64($0)) }
        try await rig.cache.call {
            try $0.save(agents: [], threads: [Thread(id: "chat", lastSeq: 107)])
            try $0.merge(rows)
        }
        let sidebar = SidebarStore(client: rig.client, cache: rig.rawCache)
        await sidebar.load()
        let chat = ChatStore(client: rig.client, actor: sidebar.cacheActor, threadID: "chat", sidebar: sidebar, resumes: false)
        let events = "GET /threads/chat/events"
        try await rig.backend.reply(events, [Event](), hold: true)
        try await rig.backend.reply("GET /threads/chat/messages", [Message]())
        await chat.warm()
        try await eventually { await rig.backend.count(events) == 1 }
        #expect(chat.messages.first?.id == "m7")
        await chat.loadEarlier()
        #expect(chat.messages.first?.id == "m1")
        try await sidebar.cacheActor.call { try $0.merge([Message(id: "new", threadID: "chat", status: MessageStatus.done, seq: 107)]) }
        await rig.backend.release()
        try await eventually { chat.messages.last?.id == "new" }
        #expect(chat.messages.map(\.id) == rows.map(\.id) + ["new"])
        #expect(!chat.hasEarlier)
    }

    @Test func delayedTimelineCannotUndoAConfirmedReaction() async throws {
        let rig = try await ResponsiveRig()
        defer { rig.close() }
        let store = HubStore(client: rig.client, cache: rig.cache)
        let source = HubMessage(id: "source", chat: "room", reactions: [HubReaction(key: "🎉", count: 1)])
        await rig.cache.saveSnapshot("hub-chats", [HubChat(id: "room")])
        await rig.cache.saveSnapshot("hub-messages-room", [source])
        await store.restore()
        let path = "GET /plugins/hub/api/chats/room/messages"
        try await rig.backend.reply(path, HubPage(messages: [source]), hold: true)
        let refresh = Task { await store.preload() }
        try await eventually { await rig.backend.count(path) == 1 }
        var confirmed = source
        confirmed.reactions = [HubReaction(key: "🎉", count: 2, mine: true)]
        try await rig.backend.reply(path, HubPage(messages: [confirmed]))
        await store.react("🎉", message: "source", chat: "room")
        #expect(await rig.backend.count("POST /plugins/hub/api/chats/room/messages/source/reactions") == 1)
        #expect(store.messages["room"] == [confirmed])
        await rig.backend.release()
        _ = await refresh.value
        #expect(store.messages["room"] == [confirmed])
        let saved: [HubMessage]? = await rig.cache.snapshot("hub-messages-room")
        #expect(saved == [confirmed])
    }

    @Test func delayedInboxCannotRestoreAnArchivedRow() async throws {
        let rig = try await ResponsiveRig()
        defer { rig.close() }
        let store = HubMailStore(client: rig.client, cache: rig.cache)
        let row = HubMailEnvelope(id: 1, account: "north", folder: "INBOX")
        let other = HubMailEnvelope(id: 2, account: "north", folder: "INBOX")
        let path = "GET /plugins/hub/api/mail/north/messages"
        try await rig.backend.reply("GET /plugins/hub/api/mail/north/folders", [HubMailFolder(name: "INBOX", role: "inbox", unread: 2)])
        try await rig.backend.reply(path + "/1", HubMailMessage(envelope: row))
        try await rig.backend.reply(path, [row, other])
        await store.select("north")
        try await rig.backend.reply(path, [row, other], hold: true)
        let refresh = Task { await store.select("north") }
        try await eventually { await rig.backend.count(path) == 2 }
        await store.read(try #require(store.visible.first))
        await store.move(row, to: "Archive")
        #expect(await rig.backend.count("PATCH /plugins/hub/api/mail/north/messages") == 2)
        #expect(store.visible == [other])
        await rig.backend.release()
        await refresh.value
        #expect(store.visible == [other])
        #expect(store.recent == [other])
        #expect(store.currentFolder?.unread == 1)
        let saved: [HubMailEnvelope]? = await rig.cache.snapshot("hub-mail-page-north|INBOX")
        #expect(saved == [other])
        try await rig.backend.reply(path, [HubMailEnvelope(id: 3, account: "north", folder: "INBOX"), other])
        await store.load()
        #expect(store.visible.map(\.id) == [3, 2])
    }

    @Test func delayedBodyCannotReplaceMailWithTheSameIDInAnotherAccount() async throws {
        let rig = try await ResponsiveRig()
        defer { rig.close() }
        let store = HubMailStore(client: rig.client, cache: rig.cache)
        let north = HubMailEnvelope(id: 1, account: "north", folder: "INBOX", seen: true)
        let south = HubMailEnvelope(id: 1, account: "south", folder: "INBOX", seen: true)
        let path = "GET /plugins/hub/api/mail/north/messages/1"
        try await rig.backend.reply(path, HubMailMessage(envelope: north, text: "North"), hold: true)
        try await rig.backend.reply("GET /plugins/hub/api/mail/south/messages/1", HubMailMessage(envelope: south, text: "South"))
        await store.select("north")
        let read = Task { await store.read(north) }
        try await eventually { await rig.backend.count(path) == 1 }
        await store.select("south")
        await store.read(south)
        #expect(store.letter?.text == "South")
        await rig.backend.release()
        await read.value
        #expect(store.open == south)
        #expect(store.letter?.text == "South")
    }

    @Test func switchingAccountsDismissesThePreviousRoomSearch() async throws {
        let rig = try await ResponsiveRig()
        defer { rig.close() }
        let store = HubStore(client: rig.client, cache: rig.cache)
        let room = HubChat(id: "room", platform: "bridge", accounts: ["north"])
        await rig.cache.saveSnapshot("hub-chats", [room])
        await store.restore()
        store.source = .platform("bridge")
        store.account = "north"
        let path = "GET /plugins/hub/api/chats/room/messages"
        try await rig.backend.reply(path, HubPage(messages: [HubMessage(id: "marker", chat: "room", text: "Marker north")], before: "older"))
        store.open("room")
        try await eventually { store.messages["room"]?.first?.id == "marker" }
        try await rig.backend.reply(path, HubPage(messages: [HubMessage(id: "old", chat: "room", text: "Marker old")]), hold: true)
        let history = Task { await store.loadHistory("room") }
        try await eventually { await rig.backend.count(path) == 2 }
        #expect(store.searching)
        store.account = "south"
        #expect(store.chat == nil)
        #expect(!store.searching)
        await rig.backend.release()
        await history.value
        #expect(store.chat == nil)
        #expect(store.messages["room"]?.map(\.id) == ["marker"])
        #expect(!store.searching)
    }

    @Test func providerSectionsShareWorkAndPublishIndependently() async throws {
        let rig = try await ResponsiveRig(holding: ["GET /providers"])
        defer { rig.close() }
        await rig.cache.saveSnapshot("providers", [Provider(id: "cached", name: "Cached")])
        let store = ProviderStore(client: rig.client, cache: rig.cache)
        await store.restore()
        let first = Task { await store.refresh() }
        let second = Task { await store.refreshProviders() }
        try await eventually { store.options?.first?.name == "Catalogue" }
        #expect(store.providers?.first?.name == "Cached")
        #expect(await rig.backend.count("GET /providers") == 1)
        await rig.backend.release()
        await first.value
        await second.value
        #expect(store.providers?.first?.name == "Server")
        try await eventually {
            let saved: [Provider]? = await rig.cache.snapshot("providers")
            return saved?.first?.name == "Server"
        }
        let saved: [Provider]? = await rig.cache.snapshot("providers")
        #expect(saved?.first?.headers == nil)
        let reopened = ProviderStore(client: rig.client, cache: rig.cache)
        await reopened.restore()
        #expect(reopened.providers == saved)
        #expect(reopened.options == store.options)
    }

    @Test func providerMutationRejectsStaleRefresh() async throws {
        let rig = try await ResponsiveRig(holding: ["GET /providers"])
        defer { rig.close() }
        let store = ProviderStore(client: rig.client, cache: rig.cache)
        let refresh = Task { await store.refreshProviders() }
        try await eventually { await rig.backend.count("GET /providers") == 1 }
        store.begin()
        store.accept([Provider(id: "provider", name: "Edited")])
        store.end()
        await rig.backend.release()
        await refresh.value
        #expect(store.providers?.first?.name == "Edited")
        await rig.backend.setOffline(true)
        await store.refreshProviders(force: true)
        #expect(store.providers?.first?.name == "Edited")
        #expect(store.issue == nil)
    }

    @Test func delayedAddKeepsOnlySurvivingConnections() async throws {
        let rig = try await ResponsiveRig()
        defer { rig.close() }
        let store = ProviderStore(client: rig.client, cache: rig.cache)
        let original = ProviderConnection(id: "original", enabled: true)
        let old = ProviderConnection(id: "old", name: "Old09", enabled: true)
        let new = ProviderConnection(id: "new", name: "New09", enabled: true)
        let provider = Provider(id: "north", connections: [original, old])
        try await rig.backend.reply("GET /providers", [provider])
        await store.refreshProviders()
        let add = "POST /providers/north/connections"
        try await rig.backend.reply(add, Provider(id: "north", connections: [original, old, new]), hold: true)
        let save = Task {
            _ = try await rig.client.addConnection(provider: "north", key: "test", name: new.name)
            await store.connectionsChanged()
        }
        try await eventually { await rig.backend.count(add) == 1 }
        // Another client removed Old09 after the server admitted the add.
        let current = Provider(id: "north", connections: [original, new])
        try await rig.backend.reply("GET /providers", [current])
        await rig.backend.release()
        try await save.value
        #expect(store.providers == [current])
        try await eventually { await rig.cache.snapshot("providers") == [current] }
    }

    @Test func connectionReadWaitsForEditsAndSupersedesAnOlderRead() async throws {
        let rig = try await ResponsiveRig(holding: ["GET /providers"])
        defer { rig.close() }
        let store = ProviderStore(client: rig.client, cache: rig.cache)
        let stale = Task { await store.refreshProviders() }
        try await eventually { await rig.backend.count("GET /providers") == 1 }
        let edited = Provider(id: "north", enabled: true)
        store.begin()
        store.accept([edited])
        let current = Provider(id: "north", enabled: true, connections: [ProviderConnection(id: "new")])
        try await rig.backend.reply("GET /providers", [current])
        let release = Task { await rig.backend.release() }
        await store.connectionsChanged()
        await release.value
        await stale.value
        #expect(store.providers == [edited])
        store.end()
        try await eventually { store.providers == [current] }
    }

    @Test func delayedDiscoveryCannotUndoBulkDisable() async throws {
        let rig = try await ResponsiveRig()
        defer { rig.close() }
        let store = ProviderStore(client: rig.client, cache: rig.cache)
        let provider = Provider(id: "north", models: ["alpha", "beta"].map { ProviderModel(id: $0, enabled: true) })
        store.accept([provider])
        let discover = "POST /providers/north/test"
        try await rig.backend.reply(discover, provider, hold: true)
        let refresh = Task { try await store.discoverModels(for: provider) }
        try await eventually { await rig.backend.count(discover) == 1 }
        var disabled = provider
        for index in disabled.models.indices { disabled.models[index].enabled = false }
        try await rig.backend.reply("PATCH /providers/north", disabled)
        store.begin()
        store.merge([disabled])
        store.merge([try await rig.client.saveProvider(disabled, isNew: false)])
        store.end()
        await rig.backend.release()
        try await refresh.value
        #expect(store.providers == [disabled])
        try await eventually { await rig.cache.snapshot("providers") == [disabled] }

        // A fresh discovery for the same provider still works.
        try await store.discoverModels(for: disabled)
        #expect(store.providers == [provider])
    }

    @Test func deviceEditsPersistAndRejectOldRefresh() async throws {
        let rig = try await ResponsiveRig(holding: ["GET /network"])
        defer { rig.close() }
        await rig.cache.saveSnapshot("network", ResponsiveBackend.network)
        let store = NetworkStore(client: rig.client, cache: rig.cache)
        await store.restore()
        let device = try #require(store.value?.devices.first)
        let refresh = Task { await store.refresh() }
        try await eventually { await rig.backend.count("GET /network") == 1 }
        await store.rename(device, label: "Edited Mac")
        #expect(store.value?.devices.first?.title == "Edited Mac")
        await rig.backend.release()
        await refresh.value
        #expect(store.value?.devices.first?.title == "Edited Mac")
        let reopened = NetworkStore(client: rig.client, cache: rig.cache)
        await reopened.restore()
        #expect(reopened.value?.devices.first?.title == "Edited Mac")
        await rig.backend.setOffline(true)
        await store.remove(try #require(store.value?.devices.first))
        #expect(store.value?.devices.first?.title == "Edited Mac")
        #expect(store.actionIssue == "Couldn’t remove Edited Mac.")
        await store.refresh()
        #expect(store.value?.devices.first?.title == "Edited Mac")
        #expect(store.issue == nil)
    }

    @Test func claimedNetworkNameShowsAtOnce() async throws {
        let rig = try await ResponsiveRig()
        defer { rig.close() }
        let store = NetworkStore(client: rig.client, cache: rig.cache)
        await store.refresh()
        #expect(store.value?.server.network == nil)
        // Read again right after a refresh, so a recent read can't hide the new name.
        try await store.claim("Network 1")
        #expect(store.value?.server.network == "Network 1")
        try await store.claim("Network 2")
        #expect(store.value?.server.network == "Network 1")
    }

    @Test func chatSearchShowsDownloadedAndSemanticResultsBeforeNetwork() async throws {
        let rig = try await ResponsiveRig(holding: ["GET /threads/chat/search"])
        defer { rig.close() }
        let local = ResponsiveBackend.message("local", text: "calendar locally downloaded")
        let semantic = ResponsiveBackend.message("semantic", text: "Planning the week")
        try await rig.cache.call { try $0.merge([local]) }
        await rig.cache.saveSnapshot("chat-search/chat/calendar", [SearchHit(message: semantic)])
        let store = SearchStore(client: rig.client, actor: rig.cache, threadID: "chat")
        store.query = "calendar"
        let search = Task { await store.search() }
        try await eventually { store.results.count == 2 }
        #expect(Set(store.results.map(\.message.id)) == ["local", "semantic"])
        #expect(store.isSearching)
        try await eventually { await rig.backend.count("GET /threads/chat/search") == 1 }
        await rig.backend.release()
        await search.value
        #expect(store.results.first?.message.id == "remote-calendar")
        await rig.backend.setOffline(true)
        let reopened = SearchStore(client: rig.client, actor: rig.cache, threadID: "chat")
        reopened.query = "calendar"
        let offline = Task { await reopened.search() }
        try await eventually { reopened.results.contains { $0.message.id == "remote-calendar" } }
        await offline.value
        #expect(reopened.isOffline)
        #expect(reopened.error == nil)
    }

    @Test func editedQueryRejectsLateResults() async throws {
        let rig = try await ResponsiveRig(holding: ["GET /threads/chat/search"])
        defer { rig.close() }
        let store = SearchStore(client: rig.client, actor: rig.cache, threadID: "chat")
        store.query = "old"
        let old = Task { await store.search() }
        try await eventually { await rig.backend.count("GET /threads/chat/search") == 1 }
        store.query = "new"
        let new = Task { await store.search() }
        try await eventually { await rig.backend.count("GET /threads/chat/search") == 2 }
        await rig.backend.release()
        await old.value
        await new.value
        #expect(store.results.map(\.message.id) == ["remote-new"])
    }

    @Test func onlySafeReadsRetryAndResolveTheNewRoute() async throws {
        let rig = try await ResponsiveRig()
        defer { rig.close() }
        let route = TestRoute(url: rig.url)
        let client = APIClient(baseURL: rig.url, session: rig.session, token: "", endpoint: { await route.url },
                               recover: { await route.recover() })
        await rig.backend.fail("GET /providers", times: 1)
        #expect(try await client.providers().count == 1)
        #expect(await rig.backend.count("GET /providers") == 2)
        #expect(await rig.backend.count("GET /recovered/providers") == 1)
        #expect(await route.recoveries == 1)
        await rig.backend.fail("POST /agents", times: 1)
        await #expect(throws: URLError.self) { try await client.createAgent(CreateAgentRequest(name: "Bot")) }
        #expect(await rig.backend.count("POST /agents") == 1)
        await rig.backend.fail("GET /network/invite", times: 1)
        await #expect(throws: URLError.self) { try await client.invite() }
        #expect(await rig.backend.count("GET /network/invite") == 1)
    }

    @Test func liveMessagesDoNotWaitForHistoryOrReadReceipts() async throws {
        let rig = try await ResponsiveRig(holding: ["GET /threads/chat/tool-runs", "POST /threads/chat/read"])
        defer { rig.close() }
        let chat = ChatStore(client: rig.client, actor: rig.cache, threadID: "chat")
        defer { chat.stop() }
        await chat.start()
        try await eventually { chat.messages.contains { $0.id == "live" } }
        #expect(await rig.backend.count("GET /threads/chat/tool-runs") == 1)
        #expect(await rig.backend.count("GET /threads/chat/stream") >= 1)
        #expect(chat.runs.isEmpty)
        await rig.backend.release()
        try await eventually { !chat.runs.isEmpty }
    }

    @Test func creationStagesImmediatelyAndQueuedSendsUseTheReconciledChat() async throws {
        let rig = try await ResponsiveRig(holding: ["POST /agents"])
        defer { rig.close() }
        let sidebar = SidebarStore(client: rig.client, cache: rig.rawCache)
        await sidebar.load()
        let local = sidebar.createAgent(CreateAgentRequest(name: "Pending Bot"))
        #expect(local.id.hasPrefix("local-"))
        #expect(sidebar.threads.contains { $0.id == local.id })
        let chat = ChatStore(client: rig.client, actor: rig.cache, threadID: local.id, sidebar: sidebar)
        await chat.ready()
        let send = Task { await chat.send(text: "Keep this queued") }
        try await eventually { chat.messages.first?.text == "Keep this queued" }
        #expect(await rig.backend.count("POST /threads/created/messages") == 0)
        await rig.backend.release()
        await send.value
        #expect(sidebar.displayed(local.id)?.id == "created")
        #expect(sidebar.threads.contains { $0.id == "created" })
        #expect(!sidebar.threads.contains { $0.id == local.id })
        #expect(await rig.backend.count("POST /threads/created/messages") == 1)
        #expect(chat.messages.first?.threadID == "created")
    }

    @Test func createdBotKeepsItsAvatarWhenTheServerIdReplacesTheStagedOne() async throws {
        let rig = try await ResponsiveRig()
        defer { rig.close() }
        let sidebar = SidebarStore(client: rig.client, cache: rig.rawCache)
        let avatars = AvatarStore(sidebar: sidebar)
        await sidebar.load()
        var done = false
        let local = sidebar.createAgent(CreateAgentRequest(name: "Pending Bot", avatar: ResponsiveBackend.createdAvatar)) { done = true }
        avatars.sync(agents: sidebar.agents)
        #expect(avatars.options(for: local.id).design == ResponsiveBackend.createdAvatar)
        try await eventually { done }
        // No other sync runs: the real id must already carry the avatar, not the default.
        #expect(avatars.options(for: "created").design == ResponsiveBackend.createdAvatar)
    }

    @Test func attachmentsWaitForCreationAndUseTheResolvedThread() async throws {
        let rig = try await ResponsiveRig(holding: ["POST /threads"])
        defer { rig.close() }
        let sidebar = SidebarStore(client: rig.client, cache: rig.rawCache)
        await sidebar.load()
        let local = sidebar.createThread(agentIDs: ["a", "b"], title: "Pending group")
        let uploader = ResponsiveUpload()
        let chat = ChatStore(client: rig.client, actor: sidebar.cacheActor, threadID: local.id, sidebar: sidebar, uploadClient: uploader)
        await chat.ready()
        let url = rig.folder.appending(path: "note.txt")
        try Data("A queued attachment".utf8).write(to: url)
        let file = LocalFile(id: "file", url: url, name: "note.txt", kind: "file", mimeType: "text/plain", size: 19)
        let send = Task { await chat.send(text: "With a file", files: [file]) }
        try await eventually { chat.messages.first?.attachments.count == 1 }
        #expect(await uploader.calls == 0)
        await rig.backend.release()
        await send.value
        try await eventually { await rig.backend.count("POST /threads/created/messages") == 1 }
        #expect(chat.messages.first?.threadID == "created")
        #expect(await uploader.calls == 1)
        #expect(await rig.backend.count("POST /threads/\(local.id)/messages") == 0)
    }

    @Test func failedCreationRollsBackWithoutRetrying() async throws {
        let rig = try await ResponsiveRig()
        defer { rig.close() }
        let sidebar = SidebarStore(client: rig.client, cache: rig.rawCache)
        await sidebar.load()
        await rig.backend.fail("POST /threads", times: 1)
        let local = sidebar.createThread(agentIDs: ["a", "b"], title: "Pending group")
        #expect(sidebar.threads.contains { $0.id == local.id })
        try await eventually { sidebar.notice != nil }
        #expect(!sidebar.threads.contains { $0.id == local.id })
        #expect(await sidebar.resolved(local.id) == nil)
        #expect(await rig.backend.count("POST /threads") == 1)
    }

    private func eventually(_ condition: () async throws -> Bool) async throws {
        let deadline = ContinuousClock.now.advanced(by: .seconds(3))
        while try await !condition(), ContinuousClock.now < deadline { try await Task.sleep(for: .milliseconds(5)) }
        try #require(try await condition())
    }
}

private actor ResponsiveUpload: UploadClient {
    private(set) var calls = 0
    func upload(file: LocalFile, progress: @escaping @Sendable (Double) -> Void) async throws -> PolymuxKit.Attachment {
        calls += 1
        return Attachment(id: file.id, kind: file.kind, name: file.name, mimeType: file.mimeType, size: file.size, url: "/attachments/" + file.id)
    }
}

private actor TestRoute {
    private(set) var url: URL
    private(set) var recoveries = 0
    init(url: URL) { self.url = url }
    func recover() {
        recoveries += 1
        url = url.appending(path: "recovered")
    }
}

@MainActor private struct ResponsiveRig {
    let folder: URL
    let backend: ResponsiveBackend
    let url: URL
    let session: URLSession
    let client: APIClient
    let rawCache: LocalCache
    let cache: LocalCacheActor

    init(holding: Set<String> = []) async throws {
        folder = FileManager.default.temporaryDirectory.appending(path: UUID().uuidString)
        rawCache = try await CacheWork.open(folder.appending(path: "cache.db"))
        cache = LocalCacheActor(rawCache)
        backend = ResponsiveBackend(holding: holding)
        let host = UUID().uuidString.lowercased() + ".responsive.test"
        ResponsiveProtocol.lock.withLock { [backend] in ResponsiveProtocol.backends[host] = backend }
        url = URL(string: "http://" + host)!
        let configuration = URLSessionConfiguration.ephemeral
        configuration.protocolClasses = [ResponsiveProtocol.self]
        session = URLSession(configuration: configuration)
        client = APIClient(baseURL: url, session: session, token: "")
    }

    func close() {
        Task { await backend.release() }
        session.invalidateAndCancel()
        _ = ResponsiveProtocol.lock.withLock { ResponsiveProtocol.backends.removeValue(forKey: url.host!) }
        try? FileManager.default.removeItem(at: folder)
    }
}

private actor ResponsiveBackend {
    private var holding: Set<String>
    private var replies: [String: Data] = [:]
    private var waiters: [CheckedContinuation<Void, Never>] = []
    private var calls: [String: Int] = [:]
    private var failures: [String: Int] = [:]
    private var offline = false
    private var networkName: String?

    static let createdAvatar: AvatarDesign = {
        var options = AvatarOptions.default
        options.shape = .star
        return options.design
    }()
    static let network = NetworkInfo(server: .init(name: "Server", build: "", platform: "macOS", role: "server"),
                                    devices: [.init(id: "mac", name: "Mac")], current: "mac", host: nil, online: [])
    static func message(_ id: String, text: String) -> Message {
        Message(id: id, threadID: "chat", role: "assistant", parts: [Part(kind: "text", text: text)],
                createdAt: "2026-10-29T00:00:00Z", status: "done", seq: 1)
    }

    init(holding: Set<String>) { self.holding = holding }
    func count(_ key: String) -> Int { calls[key, default: 0] }
    func reply(_ key: String, _ value: some Encodable & Sendable, hold: Bool = false) throws {
        replies[key] = try JSONEncoder().encode(value)
        if hold { holding.insert(key) } else { holding.remove(key) }
    }
    func fail(_ key: String, times: Int) { failures[key] = times }
    func setOffline(_ value: Bool) { offline = value }
    func release() {
        holding.removeAll()
        let waiting = waiters
        waiters.removeAll()
        for waiter in waiting { waiter.resume() }
    }

    func response(_ request: URLRequest) async throws -> Data {
        let path = request.url!.path.replacingOccurrences(of: "/recovered", with: "")
        let key = request.httpMethod! + " " + path
        calls[key, default: 0] += 1
        if path != request.url!.path { calls[request.httpMethod! + " " + request.url!.path, default: 0] += 1 }
        if offline { throw URLError(.notConnectedToInternet) }
        if failures[key, default: 0] > 0 {
            failures[key, default: 0] -= 1
            throw URLError(.networkConnectionLost)
        }
        let data: Data
        switch key {
        case "GET /providers":
            data = try JSONEncoder().encode([Provider(id: "provider", name: "Server", headers: ["Authorization": "secret"])])
        case "GET /providers/options": data = try JSONEncoder().encode([ProviderOption(type: "provider", name: "Catalogue")])
        case "GET /network":
            var network = Self.network
            network.server.network = networkName
            data = try JSONEncoder().encode(network)
        case "PATCH /network":
            // Only the first name sticks, as with `first`.
            if networkName == nil { networkName = "Network \(calls[key, default: 0])" }
            data = Data()
        case "GET /threads/chat/search":
            let query = URLComponents(url: request.url!, resolvingAgainstBaseURL: false)?.queryItems?.first { $0.name == "q" }?.value ?? ""
            data = try JSONEncoder().encode([SearchHit(message: Self.message("remote-" + query, text: "Semantic result"))])
        case "GET /threads/chat/stream":
            let event = Event(seq: 1, conversationID: "chat", type: "message.start", message: Self.message("live", text: "Live reply"))
            data = Data("data: \(String(decoding: try JSONEncoder().encode(event), as: UTF8.self))\n\n".utf8)
        case "GET /threads/chat/tool-runs": data = try JSONEncoder().encode([Run(id: "history", conversationID: "chat", seq: 1, status: "done")])
        case "POST /agents": data = try JSONEncoder().encode(Agent(id: "created", name: "Pending Bot", avatar: Self.createdAvatar))
        case "POST /threads": data = try JSONEncoder().encode(Thread(id: "created", agentID: "a", title: "Created group", agentIDs: ["a", "b"]))
        case "GET /agents", "GET /threads", "GET /threads/chat/events": data = Data("[]".utf8)
        default: data = Data("{}".utf8)
        }
        let result = replies[key] ?? data
        if holding.contains(key) { await withCheckedContinuation { waiters.append($0) } }
        return result
    }
}

private final class ResponsiveProtocol: URLProtocol, @unchecked Sendable {
    static let lock = NSLock()
    nonisolated(unsafe) static var backends: [String: ResponsiveBackend] = [:]
    private let taskLock = NSLock()
    private var worker: Task<Void, Never>?

    override class func canInit(with request: URLRequest) -> Bool { true }
    override class func canonicalRequest(for request: URLRequest) -> URLRequest { request }
    override func startLoading() {
        let task = Task { @Sendable [self] in
            do {
                guard let backend = Self.lock.withLock({ Self.backends[request.url!.host!] }) else { throw URLError(.cancelled) }
                let data = try await backend.response(request)
                try Task.checkCancellation()
                let response = HTTPURLResponse(url: request.url!, statusCode: 200, httpVersion: nil, headerFields: nil)!
                client?.urlProtocol(self, didReceive: response, cacheStoragePolicy: .notAllowed)
                client?.urlProtocol(self, didLoad: data)
                client?.urlProtocolDidFinishLoading(self)
            } catch { client?.urlProtocol(self, didFailWithError: error) }
        }
        taskLock.withLock { worker = task }
    }
    override func stopLoading() { taskLock.withLock { worker?.cancel() } }
}
