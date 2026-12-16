# Waiting for a reply

Use the room and event IDs returned by `hub send`:

```sh
hub reply start '!room:matrix' --after '$sent'
hub reply next 1 --wait 60
hub reply ack 1 '$reply'
```

Each command returns JSON. `start` registers a one-shot wait and returns its
`id`; repeating the same start returns the existing wait. If your bridge
posts as a separate Matrix user, pass its own sender ID with `--self @me:matrix`
(repeat for more than one). Hub checks that the anchor is one of your
messages. The first new message from someone else in the room qualifies;
edits, reactions, notices and redacted messages do not. Hub doesn't send
anything or mark messages read.

`next` catches up from the saved position, even if it was not running when
the reply arrived. `--wait` polls in the foreground without expiring the
saved wait. A pending reply carries its `event` ID, `reply.sender` and
`reply.body`. It stays pending across processes and is returned with the same
`(id, event)` until acknowledged. A consumer should deduplicate on that pair
and acknowledge only after handling it. The same acknowledgement is safe to
repeat. `hub reply list` shows waits for the current authenticated Matrix
account without bodies; `hub reply cancel ID` stops a wait. Closed waits keep
their IDs so repeating `start` cannot re-deliver an old reply.

State lives in `$XDG_DATA_HOME/hub/reply/waits.db` (default
`~/.local/share/hub/reply/waits.db`). Pending text is private to that file
and is removed from the stored record when the reply is acknowledged or
cancelled. Commands require a connection to verify the Matrix account.
There is no background worker or Rex adapter in this slice. The existing
`await-reply` tool remains in place for automatic pane delivery; don't arm
both implementations for the same message.

Exercise independent CLI processes against an isolated Matrix fixture:

```sh
cargo build --locked
python3 tests/reply_wait.py target/debug/hub
```
