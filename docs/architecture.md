# Architecture

Requirements that every design and dependency choice must satisfy.

## Server

- A server is the single source of truth for its own agents, conversations, memory, schedules and tool connections.
- The server is a standalone Rust binary with a CLI. It runs as its own process, independently of any GUI.
- All state lives on the server (SQLite). Clients hold no authoritative data and may cache only.
- Pairing and administration happen through the API, from any client or the CLI.

## Network

A network is one server and its devices. A device can be on several networks, each with its own entry in the switcher, and each server decides who it lets in.

- A network's name lives on its server, so every device shows the same one and it survives a move. The first device to reach an unnamed server gives it that device's next free number, as Network 1, Network 2 and so on. Anyone on the network can rename it.
- Joining a network from a Mac with its own server retires that server while it's empty. One with data stays, and the app asks whether to keep the two separate or merge them. A merge is never automatic, because the invite may be someone else's.
- Removing a device from a server is reversible and stays in force until it's allowed back.
- Moving or merging links the two servers first. A linked server is a device limited to `/network/peer/*`, so it can't read this server's chats.
- Moving a server hands its whole data folder to an empty server. The source seals itself and exits, so a worker copies data at rest. The copy is sealed to the target, along with the Keychain keys the folder doesn't hold, and stays aside until a commit; the target takes over when it next starts. Identity, tokens and the tunnel secret move with the data, so devices keep working. Two servers never share an identity: any failure before a commit restarts the source, and a commit whose answer is lost leaves the source down until someone checks.
- Merging brings one server's data into another, using the same sealed stream. The receiver seals, imports in one transaction, and restarts; the source retires, keeping its copy until someone deletes it. Every table and data folder has a rule, and a test fails on one without, so a new table forces a decision (`apps/rust/store/src/merge.rs`, `apps/rust/server/src/serve/mover.rs`).
- A merge skips `durable.db`, whose IDs come from one server's counter and sit inside its records, so bots keep their chats and memory but start a new working context. Schedules arrive paused, same-named bots both stay, tagged with their server, and the receiver's device list stands.

Code: `apps/rust/server/src/serve/network_api.rs`, `apps/rust/server/src/serve/mover.rs`, `apps/rust/store/src/merge.rs`, `apps/rust/server/src/cli/move_cmd.rs`, and `SessionPool.swift` in the app.

## Bot prompts

A bot's prompt is built in layers. The layer decides where a rule belongs, not who wrote it. A layer only adds to the ones before it.

| Layer | Scope | Holds | Where | Editable |
| --- | --- | --- | --- | --- |
| Core | Package | Identity, handling of quoted and external data, the tool contract, and verification. No Polymux product features. Reusable by any host. | Start of `build` in `apps/rust/server/src/octet/chat_prompt.rs` | No |
| System | App | Polymux policy and features: autonomy, tasks, HTML cards, credentials, workspace, routing, tool rules, and the default voice and decision behaviour. | `build` in `apps/rust/server/src/octet/chat_prompt.rs` | No |
| Global | Network | Additions or overrides for every bot on a network. Different networks may differ. | Network/settings prompt (target; not yet separate) | By the network owner |
| Instructions | Bot | The bot's role and its own behaviour. Not the default voice and not app or network policy. | Instructions field | Yes, by the user or a bot |
| Skills | Bot, on demand | Extra procedures, listed by name and loaded only when a task needs them. | `skillPrompt` | By adding skills |
| Turn context | One turn | Group, peer, task, review and voice notes for the current turn. | Turn assembly | Situational |

Order: Core → System → Global → Instructions → Skills → turn context. The voice is applied last, after instructions, so a bot's role cannot accidentally replace how Polymux speaks.

- **Core stays host-neutral.** Do not put Polymux names, cards, tasks, credentials or product policy there. It is the part another host can reuse.
- **System is the app-wide Polymux layer.** A rule that applies to every Polymux bot belongs here, not in a bot's instructions.
- **Global is for network-wide differences.** Use it when every bot on a network should follow the same addition; do not use it for per-bot roles.
- **Instructions are per bot.** Do not put the default voice, app policy or network policy there.
- **Skills are extra procedures**, not a policy layer. They load on demand: the prompt lists each by name and description, and a bot reads one from its file, or with `read_skill` when it has no file access, only when a task needs it. The card reference is the exception for bots without file access: cards are frequent, and a cached prompt costs less than a load per card.
- **Turn context is one turn only.** Group, peer, task, review and voice notes must not become a second system prompt.

- **Delegated tasks take working rules, not the chat voice.** A task, a child and the turns of a task thread use `worker_prompt` in place of the default Instructions, followed by the bot's own instructions when it has set any. The brief the bot writes for an external agent is all that agent is told; it carries no Polymux prompt.

The current tree has Core and System in place. `DEFAULT_BEHAVIOR` (how the bot decides, delegates and finishes) and `DEFAULT_VOICE` (how it talks to the user) still live in `DEFAULT_PROMPT`, which is the Instructions default, and there is no separate Global prompt yet. Moving those into System/Global is the next prompt refactor; until then, a custom Instructions value replaces the default voice and decision rule.
- In a direct chat `send_to_user` is the bot's voice, and each message is one bubble. A reply is usually one bubble: a blank line starts a second for a genuinely separate idea, a caveat stays with its result, and the runtime bounces walls of text (over 45 words), caps a reply at two bubbles until real work intervenes, and flags parroted openers. Group chats keep their own output budget instead.
- Every message to the user, in direct and group chats, question cards, voice consultations and plain-text replies, goes through [`chatstyle`](../apps/rust/chatstyle/src/lib.rs); [Chat style](chat-style.md) covers what the style is modelled on. `tidy` straightens curly quotes and `tell` finds what marks text as an assistant's: em dashes, stock phrases such as "Happy to help", assistant words such as "delve", and "not just X, but Y". `send_to_user` and `ask_user` bounce a message with a tell once per turn; plain-text replies are only tidied, since the turn is over. How a bot should sound lives in `DEFAULT_VOICE`, which covers only what the user reads: task prompts, messages to other bots and tool input stay complete. A reminder goes with every model request. Text written after the last message stays private, so a bot ends with `NO_RESPONSE`. A bot that skips the tool, or does more work and ends in plain text, still reaches the user: its text is delivered with one bubble per paragraph, including what it wrote beside its tool calls, such as a quick answer given mid-run.
- A message sent while a bot is working steers its run: it joins the bot's next model request with a note to answer and carry on, and the run keeps its place. A message from another bot stays its own queued turn, because its answer returns as a receipt. Queued turns keep their arrival order, and steered messages are answered at the current run's next step rather than waiting behind the queue.
- In a group chat, a message addressed to nobody first goes to a router: one short model call that picks the member whose role fits it, so the others skip a turn. When the router can't tell, every member takes a turn and speaks only if its role fits best. Either way one bot answers each request, not every bot that could.
- A bot takes one turn at a time in each conversation. Its task threads, delegated tasks and voice consultations have sessions of their own, so they run alongside its main chat. A delegated task starts as soon as it's queued, even while the turn that started it is still waiting for it, and each bot runs up to four at once. When a model provider says it's busy or rate-limited, calls to it wait as long as it asks, back off and run fewer at a time, then speed up again as calls succeed, so work slows down rather than fails. When every model a bot can use is out of allowance or down, its turn waits and carries on as soon as one is back: at the provider's reset time, on a retry at most two minutes apart, or straight away when the user sends something, in case they've just topped up. Models are tracked one at a time, since a limit can apply to one model and not another on the same account. Switching costs the next model an uncached request, so a bot only switches when it must: it waits out a blip of up to 5 seconds on its own model, and a turn that switched stays on that model, going back to the bot's own model on its next turn.
- A long command or codemode script steps aside when a message is waiting: it keeps running in the background and its result arrives as a new message. A script that has run a few seconds also stops at its next tool call, handing back what finished, so a change of mind lands before more tools run.
- Until the prompt refactor above, a blank Instructions field follows `DEFAULT_PROMPT`, and clients are shown that text. Saving it unchanged keeps the field blank, so a bot only stops following the default once its instructions are edited.

## External agents

- A delegated task can run on an external Agent Client Protocol (ACP) process, such as Claude Code, Codex or opencode, instead of a Polymux bot. Nothing is set up in the app: the `task` tool's `external` names a registry agent (`agent`) or any ACP command (`command`, `args`).
- Polymux is for operational automation, so bots keep that work and hand specialised work, above all coding, to an installed external agent unless the user or the bot's instructions say otherwise. The `task` tool tells the bot which agents are installed.
- `apps/rust/server/src/acp/registry.rs` reads the [ACP registry](https://agentclientprotocol.com/get-started/registry) once a day into `external-agents/` in the data folder. An agent is installed when one of its commands is on `PATH`. It launches from that command, then through `npx` or `uvx`, then from a download whose checksum the registry publishes.
- The server launches the process over stdio in the bot's worktree, or a folder of its own, and relays its text and tool activity. The external agent brings its own model, tools and sandbox; Polymux passes no tools into it and adds no filesystem or terminal capability to the protocol. Polymux answers `session/request_permission` with the least-privilege allow option (allow once before allow always) and declines reject-only prompts.
- The task's run carries `external`, so the app shows "Handled by" and the agent's name under the task, with its logo. `scripts/acp-icons.py` puts each logo in `Assets.xcassets/agent-<id>`: the brand's coloured logo from Lobe Icons where it has one that renders in an asset catalog, otherwise the registry's monochrome icon as a template. An agent without either shows a generic symbol.
- A model conversation never loads an external agent's session: a saved `acp:` path is dropped rather than handed to the durable runtime.

Code: `apps/rust/server/src/acp`, `apps/rust/server/src/octet/external.rs`, and `ExternalAgent` in `contracts/polymux.schema.json`.

## Memory

- Saved facts live in one `memory.sqlite` per owner, kept apart by conversation scope. Each save returns a revision; an update or forget needs that revision and fails on a stale write.
- Bots use `recall_memory` for saved facts and `recall_history` for original messages from the current conversation. History browses newest first without a query, or ranks matches by BM25 with a query. Only browsing returns a page cursor; `before` limits a ranked query to older messages.
- When the server starts a local embedding process, `recall_history` also offers `semantic: true` for paraphrases. It combines keyword and semantic rankings over the same eligible messages. If embeddings are unavailable or exceed their 250 ms budget, it returns keyword matches. Bot recall queries never go to the app's configured remote embedding endpoint.

Code: `apps/rust/store/src/memory.rs` and `apps/rust/server/src/octet/core/history.rs`.

## Bot quality

How a bot's handling of work is judged. A change to how bots run, delegate or schedule work must hold or improve each of these.

- Time to completion: the time from when a task is given to when its result reaches the user, averaged over tasks. It matters more than overall throughput, but never at the expense of the quality of the reply or the work.
- Responsiveness: the user never waits long for a first reply, even while the bot is busy; a quick "ok, on it" beats silence.
- Conversational quality: the bot talks like a person, including when it reports results: as long as the content needs, without filler.
- Throughput: when requests keep arriving before earlier ones finish, every one still gets done, none dropped or duplicated.
- Accuracy and recall over long contexts: facts and preferences given earlier still shape later work, however much has happened since.
- Long horizons: long, many-step work stays on track and finishes.
- Changing minds: a changed or cancelled request is followed promptly, and effects already made are undone or adjusted.
- Active guidance: constraints the user adds while work runs are applied to the result.
- Proactivity: a bot raises what the user would want to know, such as a conflict or a due reminder, and stays quiet about what they wouldn't.

## Clients

- Every GUI (macOS, iOS, web, or any future one) is a client only.
- No GUI embeds the server. The Mac app carries a copy and has launchd run it, so it outlives the app. A new install starts it; an update never does. Joining a network retires it while it's empty; a server with data stays until someone merges it or turns it off.
- That copy is `Contents/Helpers/Polymux Server.app`, so System Settings lists it by name and icon, and bots inherit what it's granted. A new install opens with setup: choose whether this Mac runs the server or connects to another, grant the server's permissions, and install the official plugins it can use. The permissions step, like Settings › General, opens the Grant window (`apps/Polymux/Sources/Permissions/`). It docks inside System Settings, where Polymux Server's icon is dragged into the Full Disk Access or Screen Recording list, and reads the server's own answer from `GET /privacy`. Settings › General can run setup again and open the same list.
- Clients talk to the server through one documented API (`contracts`). No client gets a private or privileged path.
- Any client can be removed or replaced without affecting the server or other clients.
- Clients are interchangeable: the same server works with any number of them at once.

## Policy and extensions

- Permission rules, interactive approval, usage limits and cost reporting are plugin responsibilities, not server policy. The server records what happened and carries a gate's question and answer; it has no rules or defaults of its own.
- A plugin may use a generic server capability — asking a person before a call, reading token use — while the rules, wording and presentation stay in the plugin. See [Plugins](plugins.md#policy-lives-in-plugins).
- A new capability may require a plugin API addition. A new rule must not require a server change.

## Cost and accounts

- Free to run. Nothing in the core path requires a paid service, subscription or licence.
- No required third-party accounts. Core features must not depend on signing up for any service (cloud, auth, analytics, push relay, hosting, etc.).
- No Polymux-operated account or cloud service is required. The user's own server is the only backend.
- Optional integrations (e.g. a model provider the user chooses to connect) must be opt-in, replaceable, and never block core use.

## Ownership and privacy

- The user owns their data. It stays on their machine unless they explicitly send it elsewhere.
- No telemetry or analytics without explicit opt-in.
- Data is stored in open, documented formats and can be exported.

## Dependencies

- Prefer the standard library and platform frameworks. Add a dependency only when it clearly earns its place.
- Dependencies must be open source and usable without an account or key.
- The server must run with no network access to Polymux-controlled services.

## Platforms

- The server runs on macOS and Linux.
- Clients are native to their platform.
