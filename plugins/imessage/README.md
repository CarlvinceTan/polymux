# iMessage

Talk to your bots over iMessage. The plugin runs on the server's Mac, reads new messages from Messages' `chat.db` and sends replies through Messages. It's a `channel` plugin (see [`docs/plugins.md`](../../docs/plugins.md#channels-and-triggers)); its service is [`apps/rust/plugins/imessage`](../../apps/rust/plugins/imessage).

## Setup

1. Sign Messages on the server's Mac in to the Apple ID the bots will use.
2. Give the Polymux server Full Disk Access (to read `chat.db`) and allow it to control Messages (Automation). The plugin checks both at start without raising a prompt. Without Full Disk Access it only sends; without Automation it only reads.
3. List the handles that may talk to bots in `allowlist.json` in the plugin's data folder, turn the plugin on in each bot's chat, then open the plugin's page from the chat and use **Link a phone**: pick the bot (and Guest for someone else) and text the code it shows to the bot's iMessage address from that phone. Linking your own handle then asks for approval in the Polymux app; a guest links at once.

## Page

The plugin's page (`ui/`, opened from a chat it's on) links phones, lists linked handles with Unlink, shows `allowlist.json` as written and where to edit it, and the daily cap with today's count. It reaches the server through `api/_host/channels` and the service through `api/status`.

## Settings

**Most messages sent a day** (`daily-cap`, default 200, 1 to 5000) in the plugin's settings. Sends past it in a UTC day are dropped and logged.

## Files in the data folder

`allowlist.json`, read strictly and again whenever it changes: only these handles' messages are ever read and only they are sent to, so a handle must be listed before it can pair. Removing one stops it at once, sends already queued included. A file that doesn't parse allows no one.

```json
{ "handles": ["+15550001111", "friend@example.com"], "bots": { "Alpha": ["friend@example.com"] } }
```

`bots` is optional. A bot named there (by name or id) talks only to the handles listed under it; other bots talk to every listed handle.

The plugin also keeps `links.json`, `cursor` (the last row fully handled), `queue.json` (sends waiting, the ids already sent and the rows already handled), `routes.json` (which chat recent messages came from), `sent` (today's count) and `outbox/` (files sent to Messages, kept a day).

## Behaviour

- **Reading**: `chat.db` is opened read-only in place, never copied. FSEvents on the Messages folder wakes the reader, with polling as a fallback and a read every minute. Columns are detected per database, so any macOS version's schema works; text is read from `attributedBody` when `text` is empty. A first start skips everything already there.
- **Only allowed rows**: every query selects only rows sent by a listed handle over iMessage. Messages sent from the Mac, SMS, reactions and anyone else's messages are never read.
- **Sending**: AppleScript, always to the iMessage account, never as SMS. Replies are prefixed with the bot's name and paced like a person types. Sends wait in `queue.json`, so a restart picks up where it stopped: each has an id (the bot message's, or the row's for the plugin's own notes), so nothing is sent twice. A row counts as handled only once its sends are made; a send in flight when the plugin stopped counts as made rather than risk a repeat, and one that fails three times is logged and dropped.
- **Groups**: a linked handle's message in a group is answered only when it mentions the bot (`@Alpha` or leading with `Alpha`) and the owner is in the group. The reply goes to the group; nothing else the bot says does.
- **Commands** (the owner's handle only): `/bots` lists bots, `/bot` names the current one, `/bot <name>` switches to that bot's direct chat, `/new` starts a new task chat with the current bot (`/bot <name>` goes back), and `/stop` stops the current reply.
- **Approvals**: the owner gets each approval as text with codes, `Y-ABC123` to allow once and `N-XYZ789` to deny. "Always allow" stays in the app.

## Testing

[`e2e/imessage.py`](../../e2e/imessage.py) runs the real plugin on a throwaway server against a synthetic `chat.db` built from [`e2e/imessage-schema.json`](../../e2e/imessage-schema.json). A debug build runs the program `POLYMUX_IMESSAGE_OSASCRIPT` names in place of `osascript`, so the e2e logs each send's script and arguments instead of making it; release builds don't contain that seam. `python3 e2e/imessage.py --ui` drives the page in a throwaway app with [`verify-ui.js`](verify-ui.js). The service's tests use synthetic schemas for each macOS generation: `scripts/test.sh plugins`.

`polymux-imessage probe` checks this Mac's `chat.db` without reading a row: it opens it read-only and runs only `SELECT name FROM sqlite_master WHERE type='table'`, `PRAGMA user_version` and `PRAGMA table_info`, then reports whether every table and column the reader queries is there, and Messages' Automation state without asking. Its `tables` are the format `e2e/imessage-schema.json` keeps.
