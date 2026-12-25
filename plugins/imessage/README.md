# iMessage

Talk to your bots over iMessage. The plugin runs on the server's Mac, reads new messages from Messages' `chat.db` and sends replies through Messages. It's a `channel` plugin (see [`docs/plugins.md`](../../docs/plugins.md#channels-and-triggers)); its service is [`apps/rust/plugins/imessage`](../../apps/rust/plugins/imessage).

## Setup

1. Sign Messages on the server's Mac in to the Apple ID the bots will use.
2. Give the Polymux server Full Disk Access (to read `chat.db`) and allow it to control Messages (Automation). The plugin checks both at start without raising a prompt. Without Full Disk Access it only sends; without Automation it only reads.
3. List the handles that may talk to bots in the plugin's data folder, then pair each by texting the bot account a code made with `POST /threads/{id}/channels` (`?role=guest` for someone else). The app has no control for this yet.

## Settings

**Most messages sent a day** (`daily-cap`, default 200, 1 to 5000) in the plugin's settings. Sends past it in a UTC day are dropped and logged.

## Files in the data folder

`allowlist.json`, read strictly and again whenever it changes: only these handles' messages are ever read, so a handle must be listed before it can pair. Removing one stops it at once. A file that doesn't parse allows no one.

```json
{ "handles": ["+15550001111", "friend@example.com"], "bots": { "Alpha": ["friend@example.com"] } }
```

`bots` is optional. A bot named there (by name or id) talks only to the handles listed under it; other bots talk to every listed handle.

The plugin also keeps `links.json`, `cursor` (the last row read), `sent` (today's count) and `outbox/` (files sent to Messages, kept a day).

## Behaviour

- **Reading**: `chat.db` is opened read-only in place, never copied. FSEvents on the Messages folder wakes the reader, with polling as a fallback and a read every minute. Columns are detected per database, so any macOS version's schema works; text is read from `attributedBody` when `text` is empty. A first start skips everything already there.
- **Only allowed rows**: every query selects only rows sent by a listed handle over iMessage. Messages sent from the Mac, SMS, reactions and anyone else's messages are never read.
- **Sending**: AppleScript, always to the iMessage account, never as SMS. Replies are prefixed with the bot's name and paced like a person types.
- **Groups**: a linked handle's message in a group is answered only when it mentions the bot (`@Alpha` or leading with `Alpha`) and the owner is in the group. The reply goes to the group; nothing else the bot says does.
- **Commands** (the owner's handle only): `/bots` lists bots, `/bot` names the current one, `/bot <name>` switches to that bot's direct chat, `/new` starts a new task chat with the current bot (`/bot <name>` goes back), and `/stop` stops the current reply.
- **Approvals**: the owner gets each approval as text with codes, `Y-ABC123` to allow once and `N-XYZ789` to deny. "Always allow" stays in the app.

## Testing

[`e2e/imessage.py`](../../e2e/imessage.py) runs the real plugin on a throwaway server against a synthetic `chat.db`, with sends recorded instead of made. The service's tests use synthetic schemas for each macOS generation: `scripts/test.sh plugins`.
