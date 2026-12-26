# Plugins

The app and server ship no plugin code. A plugin is a versioned package listed in an index file, and it's installed only when someone asks for that version. The model follows [DeepSeek Harness](https://github.com/deepseek-ai/deepseek-harness/blob/master/docs/user/guide/plugin-market.md): one JSON index, an explicit confirmation showing the source, and pinned versions.

## Three kinds

| | Global | Scoped | Both |
| --- | --- | --- | --- |
| Applies to | Everything | The chats it's active in, direct or group | Everything, with a button in the chats it's active in |
| UI | A switcher entry that replaces the sidebar and content | A button left of the call button, opening the side panel; optional | A row above the chats that fills the content beside them, plus the Scoped button |
| Example | Tailscale | A chat's notes | Canvas |

The switcher only appears once a Global plugin can be shown or a second server is known, and always keeps Chats. With more than one server it lists each server's Chats, named after the server, and its Global plugins, and picking one moves the app to that server. iPhone's icons show the server's initial instead, or a number when initials clash. It's the native tab bar on iPhone and sits at the foot of the sidebar elsewhere. The sidebar's Search and + buttons stay in place and act on the plugin on show. Unread badges on the switcher can be turned off in Settings. Scoped buttons share one layout, and each chat shows only those active in it. On iPhone they collapse into a menu. The call button, the sidebar button and the side panel's close button belong to the app.

## Policy lives in plugins

The server has no permission policy, no approval prompts, no usage limits and no cost rules of its own. Those are plugin decisions, so a network can change them without changing Polymux, and a bot's rules can be as simple or as complex as the person wants.

- **Permissions and approval** belong to a gate plugin. A gate answers `allow`, `deny` or `ask`. An `ask` carries the question, its options and what each answer means; Polymux writes the card, waits, and hands the chosen option back. Whether to ask, what to show and what "always" remembers stay in the plugin. [`permissions`](../plugins/permissions) is the first gate and the reference for this.
- **Usage and cost** belong to a usage plugin. The server records token use on every final message and knows the model's price; it does not decide what to show. A usage plugin can read subscription windows, credits, tokens per second or anything else a provider exposes, keep its own settings, and render its own surface. No usage plugin ships yet; the data is there for one to read.
- **Anything else that judges a call** — rate limits, spend caps, content policy — is a gate or tools plugin, not a core setting. A new capability means a plugin API addition, not a rule in the server.

## How it fits together

- **Index**: [`plugins/index.json`](../plugins/index.json) on `dev`, served at `https://polymux.com/plugins/index.json`. The server reads it from `POLYMUX_PLUGIN_INDEX`, an `index-url` file in its plugins folder, or that default address. The last good copy is kept for offline use.
- **Website**: `apps/site` fetches the same index when it builds and lists it at `/plugins/`, so a new release shows there at the next site build. A failed fetch stops the build. `POLYMUX_SITE_REGISTRY` points a build at a local index instead.
- **Package**: a `.tgz` with a `plugin.json` at its root. The package decides what a plugin is, not its index row. Downloads are checked against the index's SHA-256 before unpacking.
- **Install state and layout**: on the server (`apps/rust/server/src/serve/plugins_api.rs`, `plugins` tables), shared by every client.
- **Service**: a package may run one process. The server supervises it, gives it a port and token, and forwards `/plugins/{name}/api/*` to it through the normal device authentication. It gets its own folder for data, and uninstalling removes that folder.
- **Screens**: a plugin can name a native `surface` the app already ships or package a web page. An app without the requested surface shows Needs update. See [Web pages](#web-pages).
- **Skills**: `skills` in `plugin.json` lists Markdown skill files, and `plugins/scripts/package.sh` ships them. A Global or both plugin's apply to every chat, and a Scoped plugin's to its active chats. They reach an agent when its session next opens.

## Capabilities and settings

Everything beyond `kind` is opt-in. A plugin may have a `surface`, a `service`, `skills`, `settings`, and `provides`, which names what the service offers Polymux. The capabilities are `transport`, `gate`, `tools`, [`channel` and `trigger`](#channels-and-triggers); each needs a `service`, as do [`hooks` and `events`](#hooks-and-events).

`settings` lists options as `key`, `title`, `type` (`bool` or `text`) and `default`. The server keeps the values in the plugin's data folder (`GET`/`PUT /plugins/{name}/settings`), points the service at that file with `POLYMUX_PLUGIN_SETTINGS`, and restarts the service on a change.

## Transports

A transport plugin makes this server reachable from other networks, so a phone needs nothing beyond the plugin. The server gives its service two loopback addresses and asks where they ended up:

- `POLYMUX_PUBLISH_API`: the plain-HTTP API listener. The transport terminates TLS for it.
- `POLYMUX_PUBLISH_DEVICE`: the pinned-TLS device listener. The transport must pass it through untouched, or the pinned fingerprint no longer matches.
- `GET /transport` on the service answers `{state, message, api, device}`, with `state` one of `starting`, `ready` or `error`. A ready `api` goes in invite links; a ready `device` goes in device pairing links.

`GET /transports` on the server lists every transport's report. [`tailscale`](../plugins/tailscale) runs `tailscale serve` for both listeners and reports the MagicDNS addresses; its HTTPS needs certificates enabled once in the Tailscale admin console. [`opentunnel`](../plugins/opentunnel) points an OpenTunnel route at the API listener and requires the `opentunnel` CLI and a dedicated profile. It terminates TLS on this machine and has no raw pass-through, so it publishes only the API listener.

New pairing links follow **Settings → Network**: the chosen transport when it is ready, otherwise the configured public URL, then the first ready plugin (by name), then Iroh.

## Tools

A `tools` plugin gives agents tools its service answers. `tools` in `plugin.json` lists each one's `name`, `description` and JSON Schema `parameters`.

- **Asking**: `POST /tools/{name}` on the service receives `{chat, agent, args}` and answers `{text}`, which goes back to the model marked as untrusted. With plugin API 7 it may add `images: [{data, mimeType}]`, base64 pictures such as screenshots (at most four are kept), and `structured`, JSON a codemode script reads as `structuredContent`.
- **Which chats**: tools follow the same rule as skills, and reach an agent when its session next opens.
- **Codemode**: like MCP tools, plugin tools aren't offered to the model one by one. They sit inside the one `codemode` tool beside every MCP server's tools, and a script calls them as `tools.plugin_name__tool_name(args)` (`apps/rust/server/src/octet/codemode`). A script hands a picture to the model with `image()`.
- **Names**: an agent sees `plugin_name__tool_name`, with the plugin's hyphens as underscores. Gates decide these calls like any other.

## Gates

A gate is a Scoped plugin that decides agent tool calls in its active chats. Polymux asks it from `before_tool` (`apps/rust/server/src/octet/gate.rs`), which every tool call passes, MCP calls inside codemode and voice turns included.

- **Asking**: `POST /gate` on the service receives `{chat, agent, dir, tool, args}` and answers `{allow, reason}` or `{ask}`. A refused call never runs, and `reason` goes back to the model as its result.
- **Approving**: an `ask` is `{title, detail, options: [{id, label, outcome}]}`, where `outcome` is `allow`, `allow_once` or `deny`. Polymux posts it as a card in the chat and waits; an answer comes back to the same gate as `answer`, so the plugin can allow the call, deny it, or remember it. A gate asks once per call — a second ask declines, so a plugin can't hold a turn forever. Plugin API version 5 adds this to the gate protocol.
- **Which chats**: a run answers to its own chat and to the chats of whatever started it, so a child task, a peer request or a task thread stays under the rules of the chat it came from (`boundChats`).
- **Reusing answers**: a gate may add `"cache": true` to an allow or deny that depends only on the call and its own rules. When every gate that answered did, Polymux reuses the decision for the same call (bot, folder, tool and arguments) in the same chats until a plugin row changes, a request reaches a plugin's API, its settings change, an approval is answered or its service restarts. Questions are never reused, and a gate whose answers depend on anything else, such as files on disk, leaves `cache` off. Plugin API version 8 adds this.
- **Failing closed**: every gate has to allow a call. A gate that's stopped, failed or being reinstalled blocks calls in its chats. Only turning it off for a chat or uninstalling it lifts its rules, and agents have no tool for either.
- **This machine**: `http_request` can't reach this machine from a bound chat, since an agent could read the local token and change its rules through the API.
- **New bots**: a bound agent can't hire a bot with a first task, which would start with no parent run. It can hire one and message it, which keeps the rules.

### Permissions

[`permissions`](../plugins/permissions) is the first gate. Each chat gets a list of rules, edited in its side panel and kept in the plugin's data folder. A rule reads as one sentence: when a bot **runs a command**, **reads a file**, **writes a file** or **uses a tool** matching a pattern, **allow**, **ask** or **deny** it.

| Kind | Covers | Pattern |
| --- | --- | --- |
| `read` | `read`, `find`, `ls`, `grep`, `attach_file` | A path. `*` stays within a folder, `**` crosses them |
| `write` | `write`, `edit` | A path |
| `command` | `bash`, `run_device` | A command. `*` matches anything |
| `tool` | Every tool, by name | A name, such as `github__*` |

`deny` wins, then `ask`, then a wildcard `allow`. An exact `allow` (the one "Always allow" adds) settles the call without asking again. A kind with any wildcard allow rule becomes an allow list, so whatever they don't cover is blocked. An empty pattern covers everything of that kind.

- **Paths** resolve as the file tools do, then again with links followed, so `..` and symlinks don't get around a rule. No rule can open the plugin's own folder.
- **Commands** are parsed, and each command in a line has to pass on its own, nested ones included. With allow rules, anything that can't be judged without running it is blocked: a command name built from variables, a redirect to a file, or an assignment.
- **Answering away from the app**: "Allow once" carries the `allow_once` outcome only for low-risk calls: `read`, `find`, `ls` or `grep` inside the workspace with no secret-looking path, or an `http_request` GET or HEAD with no body, credential, headers or secret reference. Everything else, and "Always allow", stays a plain `allow` that only the app can answer. The package needs plugin API 8, so older servers keep the earlier version.

Bash runs unsandboxed as the server's user, so path rules only bind the file tools. While commands are unrestricted, a bot can still reach those files and even edit the rules, and the panel says so. Deny rules on commands are best effort, since `sh -c` can hide a name. An allow list is the firm option, but it's only as tight as its commands: allowing `python *` allows anything.

## Hooks and events

With plugin API 8 a service can declare `hooks` and `events` in `plugin.json`. Both need a `service`.

| Hook | Who | Asked | Answers | When it fails |
| --- | --- | --- | --- | --- |
| `tool.before` | Scoped plugins, in the chats they're active in (`boundChats`, as gates) | `POST /hooks/tool.before` with `{chat, agent, dir, tool, args}` before the gates | `{args}` to run the call on other arguments, or `{}` | The call is blocked |
| `message.outgoing` | Ready plugins that apply to the chat | `POST /hooks/message.outgoing` with `{chat, agent, text}` before a `send_to_user` or `ask_user` message is posted | `{text}` to reword it | The message goes out unchanged |

- **Rewrites**: each `tool.before` hook sees what the one before it left, in plugin order. Every gate and approval then decides the rewritten call, which is checked against the tool's schema and runs in place of the model's. A rewrite can't add secret references (`{{…}}`) or exceed 1 MiB.
- **Events**: `events` lists `turn.finished` and `message.created`. The server posts `{event, chat, run|message, agent, role, status}` to `POST /events` on the service: ids only, never text, arguments, tool output or secrets. A plugin that needs a message reads it through the API. Delivery is at most once, in no promised order, and never waits: a stopped or slow service misses events. A Scoped plugin only hears about the chats it's active in.

```json
{ "engines": { "plugins": 8 }, "service": "bin/tidy", "hooks": ["message.outgoing"], "events": ["message.created"] }
```

## Channels and triggers

A plugin that provides `channel` carries chats to another network, such as a messaging app. The code is in `apps/rust/server/src/serve/channel_api.rs` and `apps/rust/store/src/channels.rs`.

- **Restricted client**: on launch the service gets `POLYMUX_CLIENT_API` (the server's `host:port`) and `POLYMUX_CLIENT_TOKEN`, a device token with the role `client:<plugin name>`. It reaches only its own routes, `POST /attachments`, and reads of the chats its handles link to and the attachments it uploaded or was sent (`auth::client_route`). Agents, the vault, credentials, the network, plugins, settings and direct approval answers all refuse it. Each launch replaces the token; removing the plugin revokes it.
- **Linking**: the owner makes a code for a bot's direct chat with `POST /threads/{id}/channels` (8 letters, 10 minutes, single use). The plugin sends `POST /threads/link {handle, code}` when that handle texts it. A `?role=guest` code links another sender the owner allows at once. A plain code, for the owner's own handle, only asks: `/threads/link` answers 202 `{pending: true}` and the server posts an app-only card in the bot's chat ("Link <handle> as your <plugin> for <bot>?"). The link activates only when the owner picks Link in the app before the code would have expired; denying, dismissing or letting it expire links nothing. No page origin, approval code or client token can answer it. Once approved, the plugin gets `{"type": "linked", handle, threadID, role, bot}` on `/send`. `GET` lists links; `DELETE /threads/{id}/channels/{plugin}/{handle}` unlinks one. Five wrong codes lock pairing (per plugin) or approving (per handle) for 10 minutes.
- **Inbound**: `POST /threads/inbound {handle, id, sender, text, extracts, attachments}` takes what a linked handle sent. A retry with the same `id` answers the same message or job.
  - **The owner's handle** sends an ordinary message into the bot's direct chat, the same as typing in the app, so it continues the chat's session and can steer a running reply. The message carries `source` (the plugin's name), which the app shows under the bubble ("via imessage"). Its media are real attachments, and `extracts` (such as a voice note's transcript) follow its text.
  - **A guest** gets a turn in a session of its own, one per linked handle, that never sees the owner's chat, memory or other guests. Everything it sent, including the sender's name, transcripts and the text pulled from its media, reaches the bot inside one `<untrusted_data>` quote; that text stays out of the attachment's record. The turn runs with no tools: the model is offered none, and a call it makes anyway is refused before any gate or approval. Linking the handle again starts a new session.
- **Media**: uploads from a channel are capped at 100 MB. Posters and the media-text extractor run under `sandbox-exec` with no network, writes only to their output, a time limit, and CPU and file-size limits (`sandbox.rs`); the search indexer reads channel media the same way. Channel media is deleted after `channelMediaDays` (setting, default 30).
- **Who sees what**: a reply goes back only to the handle whose message began its run (a group message's reply to that group); a reply to a message typed in the app goes to the owner's handles. Approvals go to the owner's handles only. A guest never gets approvals or tools.
- **One sender per run**: a message steers a running turn only if the same sender began it (the app, or that one handle). Otherwise it waits as the next turn, and a guest's message is always its own turn in its own session.
- **Owner commands**: the owner's handle alone can `POST /threads/bots {handle}` (bots by id and name), `/threads/switch {handle, bot}` (move to that bot's direct chat), `/threads/new {handle, title?}` (a new task chat with the same bot, with no opening turn, since a direct chat has no session boundary to reset) and `/threads/stop {handle}` (stop the reply in its chat). A guest's handle gets 403. None of them creates, edits or deletes a bot. `POST /threads/link` and these answer `{threadID, role, bot: {id, name}}`.
- **Outbound**: a finished bot message goes to `POST /send` on the service for each handle that may see it: `{type: "message", handle, threadID, messageID, text, attachments}`. The plugin fetches attachments with its client token. Sends are retried twice.
- **Approval by code**: a pending approval goes out to the owner's handles as `{type: "approval", …, approval: {title, detail, options: [{id, label, code}], inApp}}`. Only options whose `outcome` is `deny` or `allow_once` get a 6-letter code. A gate marks an allow as `allow_once` only when it's safe to answer away from the app; plain `allow` (always, secrets, destructive) is listed under `inApp`. The plugin sends `POST /threads/approve {handle, code}`. A code works once, only from its handle, for 10 minutes, and answering retires the card's other codes.

A plugin that provides `trigger` gets `POST /trigger {at}` once a minute while it's running, so it can poll the network it bridges.

[`e2e/channel.py`](../e2e/channel.py) drives all of this against a throwaway server with a stub channel and a scripted model. The first real channel is [`imessage`](../plugins/imessage/README.md); [`e2e/imessage.py`](../e2e/imessage.py) runs it against a fake Messages.

### Attachments in turns

A message's attachments reach the model as Go's server sent them (`apps/rust/server/src/octet/attachments.rs`): a text block for each with its name, type, local path and extracted text, and for a model tagged `vision` the image itself, as uploaded when providers take its type and it fits, else its poster. A turn carries at most four images within about 400 KB, and none when the worker's 1 MiB frame would overflow. A steer carries the descriptions only. A model without vision gets the text alone.

## Web pages

A Scoped plugin can set `"surface": "web"` and `"page": "ui/index.html"` instead of using a built-in screen. A Both plugin can use `"surface": "web-workspace"` with plugin API 6 to open the same page above the chats and in a chat's side panel. In the workspace, `polymux.chat` is empty. Only Marketplace plugins can use this surface.

- **What the app keeps**: the panel's edge, which resizes it and collapses it past half its minimum width, and the close button. `"hideClose": true` removes the button, and the page closes the panel with `polymux.close()`. On iPhone the panel is a page, so the system's Back stays.
- **Reaching the server**: the page loads from `polymux-plugin://<name>/`, a scheme the app answers itself (`PluginWeb.swift`). Files come from `GET /plugins/{name}/ui/*`, only out of the folder holding the page, and `api/*` goes to the plugin's service. The page never holds the device's credential and can't reach other plugins or the rest of the API. Responses arrive whole, so streaming doesn't work.
- **In the page**: `polymux.chat`, `?chat=`, and `document.documentElement.dataset.theme` with a `polymux:theme` event. Storage is thrown away with the view. Other sites can be loaded inside the page; following a link to one opens the browser.
- **Activity**: a web workspace can declare `"activity": true` to read bot names, run states and handoffs at `api/_host/activity`. It does not receive messages, tool input or output, run summaries, or credentials.
- **Channels**: a `channel` plugin's page links phones for the owner through `api/_host/channels`, which the server answers itself: `GET` lists the bots whose direct chats the plugin is on and the plugin's linked handles, `POST /code {bot, guest}` makes a pairing code for one of those bots, and `POST /unlink {handle}` unlinks one of its handles. The plugin's service can't reach these with its client token.

## Plugins made by bots

A bot can build a plugin in a folder and install it without an index, so it never reaches the Marketplace. The bundled [`plugin-creator`](../apps/rust/server/skills/plugin-creator/SKILL.md) skill teaches the format.

- **Installing**: `install_plugin` checks the folder and copies it to `.pending/`, then posts a card. Only a person answering that card installs it (`apps/rust/server/src/serve/plugins_api.rs`), and it turns on in that chat. The card's install answer is out of reach of `ask_user`.
- **Limits**: direct chats only, never a chat under a gate. A local plugin is Scoped or tools-only, can't be a transport or a gate, can't use a built-in surface, and can't replace a plugin from an index.
- **Source**: shows as `Made by <bot>` under Installed. A plugin's service runs as the server's user, so the card says so. A bot with a shell can already do what a plugin can; the card is consent, not a sandbox.

## plugin.json

```json
{
  "name": "canvas",
  "title": "Canvas",
  "description": "See how your bots, people, devices and repositories work together.",
  "symbol": "map",
  "selectedSymbol": "map.fill",
  "version": "0.1.0",
  "kind": "both",
  "surface": "web-workspace",
  "page": "ui/index.html",
  "engines": { "plugins": 6 },
  "service": "bin/polymux-canvas",
  "skills": ["skills/report-work.md"],
  "provides": ["tools"],
  "tools": [{ "name": "read_work", "description": "List the IDs Canvas holds, so a report can link to them, such as a repository you're working in.", "parameters": { "type": "object", "additionalProperties": false, "properties": {} } }]
}
```

A transport adds `"provides": ["transport"]` and, if it has options, `"settings": [{ "key": "https-port", "title": "HTTPS port", "type": "text", "default": "8443" }]`; see the Tailscale plugin's [`plugin.json`](../plugins/tailscale/plugin.json).

`symbol` and `selectedSymbol` are the SF Symbol's unfilled and filled forms, for unselected and selected, and they're the only UI a plugin sets. A plugin with a `surface` must set both, or the install is refused. `engines.plugins` is the plugin API version it needs (`plugins.APIVersion`).

## Activity

The [Canvas plugin](../plugins/canvas) owns its editor, repository scans, and agent reports. It combines read-only activity summaries with editable cards, wires, and positions. The workspace and each chat save their own board. Opening it in a chat filters the live activity shown, not who can read a report.

## Computer Use and Context

Both are Scoped tools plugins for the computer the server runs on, so they're turned on per chat under Settings → Plugins.

- [`computer-use`](../plugins/computer-use) drives apps and the browser through a `Driver` ([`main.rs`](../apps/rust/plugins/computer-use/src/main.rs)), which holds the allowlist of tools a driver may be asked for. The default is `cua-driver`, with one `mcp` session open. It runs in cua-driver's embedded mode (`serve --embedded`, started as the plugin's own child on a private socket), so it uses Polymux Server's Accessibility and Screen Recording grants and CuaDriver.app needs none; `POLYMUX_CUA_EMBEDDED=0` goes back to CuaDriver.app's own grants. The Mac app ships a pinned, checksummed cua-driver (`scripts/lib/cua-driver.sh`) inside `Polymux Server.app`, signed with it, and the server hands its path to plugins as `POLYMUX_CUA_DRIVER`; elsewhere the plugin finds one on the machine. A Mac that doesn't run its own server also carries the plugin and the driver inside `Polymux.app` (`computer_helpers` in `scripts/lib/server-app.sh`), so a server on another device can drive it once this Mac has granted Polymux Accessibility and Screen Recording (it is on by default then, and Settings › Device Access › Computer turns it off): the app runs the plugin itself, which enforces the same allowlist, under the app's own Accessibility and Screen Recording grants. `POLYMUX_COMPUTER_HELPERS=1 scripts/run.sh --fixture --verify-network --verify-computer FILE` runs one request through that path. `POLYMUX_COMPUTER_DRIVER=agent-desktop` runs apps through [agent-desktop](https://github.com/vercel-labs/agent-desktop) instead, which reads accessibility trees and never takes focus; it has no browser tools. A new driver is one module and one `Driver` variant. It exposes a restricted list of tools and asks for approval before each action. It does not expose driver scripts, nested steps or file transfer.
- [`context`](../plugins/context) is cstack's `context` tool: the front app and window, input idle time, prompts on screen, apps, windows, every browser tab, devices and the network. It only reads. Tabs need the Polymux app's Automation consent for each browser, and the prompt check needs cua-driver. On Linux it reads only Tailscale peers.

## Official plugins

[`plugins/`](../plugins/) holds each official plugin's manifest, page and skills, and the scripts that package them. Its [README](../plugins/README.md) covers packaging and releasing.

`computer-use`, `context`, `imessage`, `opentunnel` and `tailscale` are crates in the [`apps/rust/plugins`](../apps/rust/plugins/) workspace, beside the shared `polymux-plugin-kit` crate (bearer auth, routing, JSON and process helpers). [`permissions`](../apps/rust/permissions/) and [`canvas`](../apps/rust/canvas/) are separate Rust projects. `plugins/scripts/package.sh` picks the build for each, and `scripts/test.sh plugins` runs the workspace, Permissions and Canvas tests.
