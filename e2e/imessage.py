#!/usr/bin/env python3
"""Drive the real iMessage plugin on a throwaway Polymux server against a fake Messages.

The plugin reads a synthetic chat.db built from Apple's schema (e2e/imessage-schema.json, the tables and columns
`polymux-imessage probe` reports, no rows) and filled with generated rows and typedstream blobs. A debug build of the
plugin runs a recording stand-in where it would run osascript, so every send's exact script and arguments are logged
and none reaches Messages. Nothing touches the real Messages, its database or privacy permissions. The scripted model
and the stub gate come from e2e/channel.py.

Usage: python3 e2e/imessage.py [--ui]
--ui runs plugins/imessage/verify-ui.js in a throwaway app instead, to drive the plugin's page.
"""
import json
import os
import shutil
import sqlite3
import subprocess
import sys
import tarfile
import io
import hashlib
import threading
import time
import urllib.error
import urllib.request
import uuid
from http.server import ThreadingHTTPServer
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import channel  # noqa: E402

ROOT = channel.ROOT
WORK = channel.WORK
FAKE = os.path.join(WORK, "Messages")
DB = os.path.join(FAKE, "chat.db")
SHIM = os.path.join(WORK, "osascript")
RECORD = os.path.join(WORK, "osascript.jsonl")
PLUGIN = os.path.join(WORK, "plugin-env")
PWN = os.path.join(WORK, "pwned")
OWNER, GUEST, CONTACT = "+15550001111", "friend@example.com", "+15559998888"
# A handle the allowlist accepts that is also AppleScript, to show values never become source.
INJECTED = 'x"&(beep)&"@evil.example'
SCHEMA = json.loads((ROOT / "e2e/imessage-schema.json").read_text())
COLUMNS = {table: {c["name"]: c for c in cols} for table, cols in SCHEMA["tables"].items()}
check, wait, api = channel.check, channel.wait, channel.api

# The scripts for macOS 15, written out here so any change to what reaches osascript shows.
TELL_PERSON = ('on run argv\n  tell application "Messages"\n    set imessage to 1st account whose service type = iMessage\n'
               '    send {} to participant (item 1 of argv) of imessage\n  end tell\nend run\n')
TELL_GROUP = 'on run argv\n  tell application "Messages"\n    send {} to chat id (item 1 of argv)\n  end tell\nend run\n'
SCRIPTS = {("person", "text"): TELL_PERSON.format("item 2 of argv"), ("person", "file"): TELL_PERSON.format("(POSIX file (item 2 of argv))"),
           ("group", "text"): TELL_GROUP.format("item 2 of argv"), ("group", "file"): TELL_GROUP.format("(POSIX file (item 2 of argv))")}

# Stands in for /usr/bin/osascript: logs its arguments and when, and holds a send naming HOLDSEND so a test can stop
# the plugin mid-send.
SHIM_SOURCE = f'''#!{sys.executable} -I
import json, sys, time
with open({RECORD!r}, "a") as out:
    out.write(json.dumps({{"argv": sys.argv[1:], "at": time.time()}}) + "\\n")
if any("HOLDSEND" in a for a in sys.argv[1:]):
    time.sleep(20)
'''


def archive(text):
    """A typedstream NSAttributedString holding `text`, as Messages writes `attributedBody`."""
    data = text.encode()
    blob = (b"\x04\x0bstreamtyped\x81\xe8\x03\x84\x01@\x84\x84\x84\x12NSAttributedString\x00\x84\x84\x08NSObject\x00"
            b"\x85\x92\x84\x84\x84\x08NSString\x01\x94\x84\x01+")
    if len(data) < 0x80:
        blob += bytes([len(data)])
    elif len(data) <= 0xFFFF:
        blob += b"\x81" + len(data).to_bytes(2, "little")
    else:
        blob += b"\x82" + len(data).to_bytes(4, "little")
    return blob + data + b"\x86\x84\x02iI\x01\x00\x92\x84\x84\x84\x0cNSDictionary\x00\x94\x84\x01i\x01\x92\x86\x86"


def create():
    """An empty chat.db with Apple's tables and columns."""
    os.makedirs(os.path.join(FAKE, "Attachments"), exist_ok=True)
    db = sqlite3.connect(DB)
    db.execute("PRAGMA journal_mode=WAL")
    for table, cols in SCHEMA["tables"].items():
        keys = [c["name"] for c in sorted(cols, key=lambda c: c["pk"]) if c["pk"]]
        parts = []
        for c in cols:
            part = f'"{c["name"]}" {c["type"]}'
            if keys == [c["name"]]:
                part += " PRIMARY KEY AUTOINCREMENT"
            if c["notnull"]:
                part += " NOT NULL"
            if c["default"] is not None:
                part += f" DEFAULT {c['default']}"
            parts.append(part)
        if len(keys) > 1:
            parts.append(f"PRIMARY KEY({', '.join(keys)})")
        db.execute(f'CREATE TABLE "{table}"({", ".join(parts)})')
    # Apple's UNIQUE constraints, which table_info doesn't report.
    for table, cols in (("handle", "id, service"), ("chat", "guid"), ("message", "guid"), ("attachment", "guid"),
                        ("chat_handle_join", "chat_id, handle_id"), ("message_attachment_join", "message_id, attachment_id")):
        db.execute(f"CREATE UNIQUE INDEX e2e_{table} ON {table}({cols})")
    db.commit()
    db.close()


def put(db, table, values):
    """Inserts a row with the columns this schema has, filling required ones the way Messages leaves them."""
    cols = COLUMNS[table]
    row = {k: v for k, v in values.items() if k in cols}
    for name, c in cols.items():
        if name not in row and c["notnull"] and c["default"] is None and not c["pk"]:
            row[name] = 0 if "INT" in c["type"].upper() else ""
    names = ", ".join(f'"{k}"' for k in row)
    db.execute(f'INSERT INTO "{table}"({names}) VALUES({", ".join("?" * len(row))})', list(row.values()))
    return db.execute("SELECT last_insert_rowid()").fetchone()[0]


def apple_now():
    return int((time.time() - 978307200) * 1e9)


def add(handle, text, from_me=False, service="iMessage", group=None, files=(), plain=False, extra=None):
    """Adds a row as macOS 15 does: the text only in attributedBody (or only in `text` with `plain`), dated in
    nanoseconds since 2001. Files are (name, mime, bytes or a size for a sparse file). Returns the row's GUID."""
    db = sqlite3.connect(DB, timeout=10)
    def handle_id(who):
        found = db.execute("SELECT ROWID FROM handle WHERE id=? AND service=?", (who, service)).fetchone()
        return found[0] if found else put(db, "handle", {"id": who, "service": service, "uncanonicalized_id": who})
    sender = handle_id(handle)
    guid, members = (group[0], [handle_id(m) for m in group[1]]) if group else (f"{service};-;{handle}", [sender])
    found = db.execute("SELECT ROWID FROM chat WHERE guid=?", (guid,)).fetchone()
    chat = found[0] if found else put(db, "chat", {"guid": guid, "style": 43 if group else 45, "chat_identifier": guid,
                                                   "service_name": service})
    for member in members:
        db.execute("INSERT OR IGNORE INTO chat_handle_join(chat_id, handle_id) VALUES(?, ?)", (chat, member))
    message_guid = str(uuid.uuid4()).upper()
    values = {"guid": message_guid, "text": text if plain else None, "attributedBody": None if plain or text is None else archive(text),
              "handle_id": sender, "service": service, "date": apple_now(), "is_from_me": int(from_me),
              "cache_has_attachments": int(bool(files))}
    values.update(extra or {})
    message = put(db, "message", values)
    db.execute("INSERT INTO chat_message_join(chat_id, message_id) VALUES(?, ?)", (chat, message))
    for name, mime, data in files:
        folder = os.path.join("Attachments", uuid.uuid4().hex[:2], "00", str(uuid.uuid4()).upper())
        os.makedirs(os.path.join(FAKE, folder), exist_ok=True)
        disk = name.replace("/", "_")
        path = os.path.join(FAKE, folder, disk)
        if isinstance(data, int):
            with open(path, "wb") as out:
                out.truncate(data)
            size = data
        else:
            Path(path).write_bytes(data)
            size = len(data)
        attachment = put(db, "attachment", {"guid": str(uuid.uuid4()).upper(), "filename": f"~/Library/Messages/{folder}/{disk}",
                                            "mime_type": mime, "transfer_name": name, "total_bytes": size, "transfer_state": 5})
        db.execute("INSERT INTO message_attachment_join(message_id, attachment_id) VALUES(?, ?)", (message, attachment))
    db.commit()
    db.close()
    return message_guid


def sent():
    """Every call the plugin made to osascript, oldest first."""
    if not os.path.exists(RECORD):
        return []
    calls = []
    for line in Path(RECORD).read_text().splitlines():
        call = json.loads(line)
        argv = call["argv"]
        script = argv[1] if len(argv) > 1 else ""
        calls.append({"argv": argv, "at": call["at"], "script": script, "recipient": argv[2] if len(argv) > 2 else "",
                      "value": argv[3] if len(argv) > 3 else "", "kind": "file" if "POSIX file" in script else "text"})
    return calls


def next_sent(start, match, seconds=60):
    """The first send after `start` that `match` accepts."""
    return wait("send", lambda: next((s for s in sent()[start:] if match(s)), None), seconds)


def pause(value, kind):
    """The plugin's pacing before a send, in seconds."""
    return min(1.5 + 0.025 * (40 if kind == "file" else len(value)), 8)


def to_plugin(path, payload):
    """Calls the plugin's own service as Polymux does."""
    port, token = Path(PLUGIN).read_text().split()
    req = urllib.request.Request(f"http://127.0.0.1:{port}{path}", data=json.dumps(payload).encode(), method="POST",
                                 headers={"Authorization": "Bearer " + token, "Content-Type": "application/json"})
    try:
        with urllib.request.urlopen(req, timeout=30) as response:
            return response.status
    except urllib.error.HTTPError as error:
        return error.code


def build():
    """The plugin's debug build, which honours the osascript stand-in, after checking the release build doesn't."""
    stage = os.path.join(WORK, "imessage-stage")
    release = os.path.join(stage, "release")
    subprocess.run([ROOT / "plugins/scripts/rust-build.sh", "imessage", release], check=True)
    manifest = ROOT / "apps/rust/plugins/Cargo.toml"
    subprocess.run(["cargo", "build", "--locked", "--manifest-path", manifest, "-p", "polymux-imessage"], check=True)
    target = Path(os.environ.get("CARGO_TARGET_DIR") or ROOT / "apps/rust/plugins/target")
    debug = (target / "debug/polymux-imessage").read_bytes()
    shipped = Path(release).read_bytes()
    check("the release build can't be pointed at a stand-in for osascript",
          b"POLYMUX_IMESSAGE_OSASCRIPT" not in shipped and b"/usr/bin/osascript" in shipped and b"POLYMUX_IMESSAGE_OSASCRIPT" in debug)
    return debug


def package():
    """The real plugin's package, with a service that points it at the fake Messages and the osascript stand-in."""
    Path(SHIM).write_text(SHIM_SOURCE)
    os.chmod(SHIM, 0o755)
    manifest = json.loads((ROOT / "plugins/imessage/plugin.json").read_text())
    manifest["service"] = "bin/run"
    runner = (f'#!/bin/sh\nprintf "%s %s\\n" "$POLYMUX_PLUGIN_PORT" "$POLYMUX_PLUGIN_TOKEN" > "{PLUGIN}"\n'
              f'POLYMUX_IMESSAGE_OSASCRIPT="{SHIM}" exec "$(dirname "$0")/polymux-imessage" --db "{DB}" --macos 15 --poll 300\n')
    archive_path = os.path.join(WORK, "imessage.tgz")
    with tarfile.open(archive_path, "w:gz") as tar:
        files = [("plugin.json", json.dumps(manifest).encode(), 0o644), ("bin/run", runner.encode(), 0o755),
                 ("bin/polymux-imessage", build(), 0o755)]
        files += [(f"ui/{page.name}", page.read_bytes(), 0o644) for page in sorted((ROOT / "plugins/imessage/ui").iterdir())]
        for path, data, mode in files:
            info = tarfile.TarInfo(path)
            info.size, info.mode = len(data), mode
            tar.addfile(info, io.BytesIO(data))
    digest = hashlib.sha256(Path(archive_path).read_bytes()).hexdigest()
    machine = os.uname().machine.replace("x86_64", "amd64").replace("aarch64", "arm64")
    entry = {k: manifest[k] for k in ("name", "title", "description", "symbol", "kind")}
    entry.update({"author": "Polymux", "homepage": "https://example.com", "versions": [{
        "version": manifest["version"], "publishTimestamp": int(time.time()), "engines": manifest["engines"],
        "source": {"artifacts": {f"{os.uname().sysname.lower()}-{machine}": {"url": "file://" + archive_path, "sha256": digest}}}}]})
    return entry


def index():
    """One index listing the iMessage plugin and channel.py's stub gate."""
    stub = json.loads(Path(channel.package()).read_text())["plugins"][0]
    path = os.path.join(WORK, "both.json")
    Path(path).write_text(json.dumps({"format": 1, "plugins": [package(), stub]}))
    return path


def plugin_status():
    """The service's /status, once it answers: it restarts after a settings change or a kill."""
    def ask():
        status, body = channel.request("GET", "/plugins/imessage/api/status", headers=channel.OWNER)
        return body if status == 200 else None
    return wait("plugin status", ask, 60)


def messages(thread):
    listed = api("GET", f"/threads/{thread}/messages")
    return listed.get("messages", listed) if isinstance(listed, dict) else listed


def seen(thread, marker):
    """How many messages in the chat carry `marker`."""
    return sum(marker in json.dumps(m) for m in messages(thread))


def checks():
    fake = ThreadingHTTPServer(("127.0.0.1", 0), channel.Fake)
    threading.Thread(target=fake.serve_forever, daemon=True).start()
    provider = api("POST", "/providers", {"id": "scripted-" + uuid.uuid4().hex[:6], "type": "custom", "name": "Scripted", "enabled": True,
                                         "baseURL": f"http://127.0.0.1:{fake.server_port}/v1",
                                         "models": [{"id": "fake", "tags": ["text"], "enabled": True, "contextWindow": 200000}]})
    def bot(name):
        made = api("POST", "/agents", {"name": name, "role": "Test", "prompt": "Test bot.", "provider": provider["id"], "model": "fake"})
        return made.get("id") or made["agent"]["id"]
    alpha, beta, gamma = bot("Alpha"), bot("Beta"), bot("Gamma")
    # History already in Messages before the plugin starts is never read.
    add(OWNER, "old history before the plugin")
    for name in ("imessage", channel.NAME):
        api("POST", "/plugins", {"name": name})
        wait(name, lambda: next((p for p in api("GET", "/plugins")["installed"] if p["name"] == name and p["state"] == "ready"), None))
        api("PATCH", f"/plugins/{name}", {"chats": [alpha, beta]})
    data = Path(channel.DATA, "plugins", "imessage", "data")
    allow_file = data / "allowlist.json"
    queue = data / "queue.json"
    def pending():
        if not queue.exists():
            return []
        return [entry["item"].get("Text", "file") for entry in json.loads(queue.read_text())["pending"]]
    def drain():
        wait("queue drained", lambda: not pending(), 120)
    # The service skips what's already there on its first start, so it must be reading before anything is sent.
    wait("reader", lambda: (data / "cursor").exists())

    print("no allowlist", flush=True)
    status = plugin_status()
    check("the plugin reads, sends, and caps a day at 200 by default", status["reading"] and status["sending"]
          and status["dailyCap"] == 200 and status["handles"] == 0, status)
    made = api("POST", "/plugins/imessage/api/_host/channels/code", {"bot": alpha})
    add(OWNER, made["code"])
    time.sleep(4)
    check("with no allowlist.json nobody is read and nothing is sent", sent() == [] and api("GET", f"/threads/{alpha}/channels")["links"] == [],
          sent())
    allow_file.write_text(json.dumps({"handles": [OWNER, GUEST]}))

    print("pairing", flush=True)
    host = "/plugins/imessage/api/_host/channels"
    status, page = channel.request("GET", "/plugins/imessage/ui/index.html", headers=channel.OWNER)
    check("the plugin serves its page", status == 200 and b"Link a phone" in page, status)
    listed = api("GET", host)
    check("the page lists the bots the plugin is on, and no links yet",
          sorted(b["name"] for b in listed["bots"]) == ["Alpha", "Beta"] and listed["links"] == [], listed)
    status, _ = channel.request("POST", host + "/code", {"bot": gamma}, channel.OWNER)
    check("no code for a bot the plugin isn't on", status == 404, status)
    made = api("POST", host + "/code", {"bot": alpha})
    check("the page makes a one-time code with its expiry", len(made["code"]) == 8 and made["expiresIn"] > 0, made)
    code = made["code"]
    add(CONTACT, code)
    add(OWNER, code)
    asked = next_sent(0, lambda s: "in the Polymux app" in s["value"])
    check("the owner's code waits for approval in the app", asked["recipient"] == OWNER
          and asked["value"] == "Polymux: Approve linking this handle to Alpha in the Polymux app.", asked)
    check("nothing is linked yet", api("GET", host)["links"] == [], "")

    def card():
        return next((m for m in messages(alpha) if m["id"].startswith("channel_link:") and not m["parts"][0].get("answerID")), None)
    link_card = wait("link card", card)
    check("the card names the handle, iMessage and the bot",
          link_card["parts"][0]["question"] == f"Link {OWNER} as your iMessage for Alpha?", link_card)
    api("POST", f"/threads/{alpha}/messages/{link_card['id']}/answer", {"optionID": "_link"})
    linked = next_sent(0, lambda s: s["value"] == "Polymux: Linked to Alpha.")
    check("the owner's code links their handle", linked["recipient"] == OWNER, linked)
    guest_code = api("POST", f"/threads/{alpha}/channels?role=guest")["code"]
    add(GUEST, guest_code)
    linked = next_sent(0, lambda s: s["recipient"] == GUEST and "Linked to Alpha" in s["value"])
    check("a guest pairs with a guest code", bool(linked), linked)
    roles = {link["handle"]: link["role"] for link in api("GET", f"/threads/{alpha}/channels")["links"]}
    check("the contact's code was never read, so only the owner and guest are linked", roles == {OWNER: "owner", GUEST: "guest"}, roles)

    print("messages", flush=True)
    mark = len(sent())
    photo = channel.png()
    add(OWNER, "hello from my phone", files=[("photo.png", "image/png", photo)])
    reply = next_sent(mark, lambda s: s["value"] == "Alpha: channel reply done")
    check("the owner's message gets the bot's reply, named", reply["recipient"] == OWNER and reply["kind"] == "text", reply)
    asked = channel.request_with("hello from my phone") or {}
    check("the bot saw the owner's words and photo as theirs", "Attachment: photo.png (image/png)" in channel.history(asked)
          and '<untrusted_data source="channel' not in channel.history(asked), channel.history(asked)[:300])
    check("it's marked as from iMessage in the chat", any(m.get("source") == "imessage" for m in messages(alpha)), messages(alpha)[-3:])
    mark = len(sent())
    add(CONTACT, "contact text never read")
    add(OWNER, "sent as SMS, never read", service="SMS")
    add(OWNER, "sent from this Mac, never read", from_me=True)
    add(GUEST, "GUEST hi there")
    reply = next_sent(mark, lambda s: s["recipient"] == GUEST)
    check("a guest gets its own reply", reply["value"] == "Alpha: guest reply done", reply)
    everything = json.dumps(channel.requests)
    check("no contact, SMS, own or old message reached the bot",
          all(t not in everything for t in ("contact text never read", "never read", "old history before the plugin")), "")

    print("guests get no tools", flush=True)
    key = uuid.uuid4().hex[:12]
    channel.scripts[key] = ("bash", {"command": f"touch {PWN}"})
    add(GUEST, f"GUEST RUN#{key}# run this")
    refusal = wait("guest tool refusal", lambda: channel.results.get("call_" + key))
    asked = channel.request_with(f"RUN#{key}#") or {}
    check("a guest's turn is offered no tools and a call it makes runs nothing", not asked.get("tools")
          and ("is not available" in refusal or "No tools are available" in refusal) and not os.path.exists(PWN), refusal)
    check("the guest's words reach the bot quoted", '<untrusted_data source="channel imessage">' in channel.history(asked),
          channel.history(asked)[:300])

    print("rows as Messages writes them", flush=True)
    tag = uuid.uuid4().hex[:6]
    original = add(OWNER, f"PLAIN-{tag} text column only", plain=True)
    wait("plain text row", lambda: seen(alpha, f"PLAIN-{tag}"))
    add(OWNER, f"Loved “PLAIN-{tag}” TAPBACK-{tag}", extra={"associated_message_type": 2000, "associated_message_guid": f"p:0/{original}"})
    add(OWNER, f"Removed a like TAPBACK2-{tag}", extra={"associated_message_type": 3001, "associated_message_guid": f"p:0/{original}"})
    add(OWNER, None, extra={"date_retracted": apple_now(), "date_edited": apple_now()})
    add(OWNER, f"REPLY-{tag} answering inline", extra={"thread_originator_guid": original, "thread_originator_part": "0:0:24"})
    wait("inline reply", lambda: seen(alpha, f"REPLY-{tag}"))
    db = sqlite3.connect(DB, timeout=10)
    db.execute("UPDATE message SET text=?, attributedBody=?, date_edited=? WHERE guid=?",
               (f"EDITED-{tag}", archive(f"EDITED-{tag}"), apple_now(), original))
    db.commit()
    db.close()
    add(OWNER, f"AFTER-{tag} a later message")
    wait("later message", lambda: seen(alpha, f"AFTER-{tag}"))
    time.sleep(2)
    check("plain text and inline replies are read once each; tapbacks, unsent rows and edits of read rows are not",
          seen(alpha, f"PLAIN-{tag}") == 1 and seen(alpha, f"REPLY-{tag}") == 1 and seen(alpha, f"TAPBACK") == 0
          and seen(alpha, f"EDITED-{tag}") == 0 and f"TAPBACK" not in json.dumps(channel.requests), "")

    print("rows landing during WAL checkpoints", flush=True)
    stop = threading.Event()
    checkpoints = []
    def checkpoint():
        while not stop.is_set():
            db = sqlite3.connect(DB, timeout=10)
            checkpoints.append(db.execute("PRAGMA wal_checkpoint(TRUNCATE)").fetchone())
            db.close()
            time.sleep(0.03)
    worker = threading.Thread(target=checkpoint)
    worker.start()
    markers = [f"WAL{n}-{tag}" for n in range(12)]
    try:
        for n, marker in enumerate(markers):
            add(OWNER, marker, plain=n % 2 == 0)
            time.sleep(0.12)
    finally:
        stop.set()
        worker.join()
    wait("every row written during checkpoints", lambda: all(seen(alpha, m) for m in markers), 90)
    time.sleep(2)
    counts = [seen(alpha, m) for m in markers]
    check(f"rows inserted across {len(checkpoints)} checkpoints are each read exactly once", counts == [1] * len(markers)
          and any(c[0] == 0 for c in checkpoints), counts)

    print("allowlist", flush=True)
    drain()
    good = allow_file.read_text()
    for label, broken in (("broken", '{"handles": ['), ("empty", '{"handles": []}')):
        allow_file.write_text(broken)
        mark = len(sent())
        phone, app = f"PHONE-{label}-{tag}", f"APP-{label}-{tag}"
        add(OWNER, phone)
        api("POST", f"/threads/{alpha}/messages", {"id": "app-" + uuid.uuid4().hex[:8], "text": app})
        wait("app reply", lambda: channel.request_with(app))
        time.sleep(7)
        status = plugin_status()
        check(f"a {label} allowlist.json reads no one and sends nothing, the app's own reply included",
              channel.request_with(phone) is None and sent()[mark:] == [] and status["handles"] == 0
              and (status["allowlist"]["error"] is not None) == (label == "broken"), (sent()[mark:], status))
    allow_file.write_text(good)
    time.sleep(1)
    mark = len(sent())
    add(OWNER, f"ECHO#q{tag}# please")
    wait("reply queued", lambda: f"Alpha: echo q{tag}" in pending())
    allow_file.write_text('{"handles": []}')
    time.sleep(10)
    check("a reply queued before the allowlist emptied isn't sent", all(f"echo q{tag}" not in s["value"] for s in sent()[mark:])
          and f"Alpha: echo q{tag}" not in pending(), sent()[mark:])
    allow_file.write_text(json.dumps({"handles": [OWNER, GUEST, INJECTED]}))
    time.sleep(1)

    print("approval by code", flush=True)
    key = uuid.uuid4().hex[:12]
    channel.scripts[key] = ("bash", {"command": "echo imessage-ok"})
    mark = len(sent())
    add(OWNER, f"RUN#{key}# please")
    card = next_sent(mark, lambda s: s["value"].startswith("Alpha asks:"))
    check("the approval goes to the owner as text with codes", card["recipient"] == OWNER and "Reply Y-" in card["value"]
          and "Only in the app: Always allow." in card["value"], card)
    words = card["value"].split()
    yes = next(w for w in words if w.startswith("Y-"))
    no = next(w for w in words if w.startswith("N-"))
    add(OWNER, "Y-" + no[2:])
    wrong = next_sent(mark, lambda s: "wrong, used or expired" in s["value"])
    check("a deny code can't be used to allow", wrong["recipient"] == OWNER, wrong)
    add(GUEST, yes)
    add(OWNER, yes)
    done = next_sent(mark, lambda s: s["value"] == "Polymux: Allowed once.")
    check("the owner's Y code allows it once", done["recipient"] == OWNER, done)
    check("the command ran", "imessage-ok" in wait("command", lambda: channel.results.get("call_" + key)), channel.results)

    print("media", flush=True)
    drain()
    mark = len(sent())
    add(OWNER, f"BIG-{tag} two files", files=[("big.bin", "application/octet-stream", (100 << 20) + 1),
                                               ("notes.txt", "text/plain", b"small enough")])
    asked = wait("big file turn", lambda: channel.request_with(f"BIG-{tag}"))
    check("a file over 100 MB stays behind and the rest of the message arrives", "notes.txt" in channel.history(asked)
          and "big.bin" not in channel.history(asked), channel.history(asked)[-400:])
    outgoing = os.path.join(WORK, "report.pdf")
    body = b"%PDF-1.4 generated " + uuid.uuid4().hex.encode()
    Path(outgoing).write_bytes(body)
    evil = 'report"&(do shell script "touch ' + PWN + '")&"/../../x:y.pdf'
    key = uuid.uuid4().hex[:12]
    channel.scripts[key] = ("attach_file", {"path": outgoing, "name": evil})
    add(OWNER, f"RUN#{key}# send me the file")
    file_send = next_sent(mark, lambda s: s["kind"] == "file", 90)
    path = Path(file_send["value"])
    check("a file the bot attaches goes out as a file over iMessage, from the plugin's outbox",
          file_send["recipient"] == OWNER and file_send["script"] == SCRIPTS[("person", "file")]
          and path.resolve().is_relative_to((data / "outbox").resolve()) and path.read_bytes() == body, file_send)

    print("groups", flush=True)
    mark = len(sent())
    add(GUEST, "GUEST nobody asked the bot", group=("iMessage;+;chatG", [OWNER, GUEST, CONTACT]))
    add(GUEST, "@Alpha GUEST hi group", group=("iMessage;+;chatG", [OWNER, GUEST, CONTACT]))
    add(GUEST, "@Alpha GUEST no owner here", group=("iMessage;+;chatH", [GUEST, CONTACT]))
    reply = next_sent(mark, lambda s: s["recipient"].endswith("chatG"))
    check("a mention in a group with the owner is answered in the group", reply["recipient"] == "any;+;chatG"
          and reply["script"] == SCRIPTS[("group", "text")] and reply["value"] == "Alpha: guest reply done", reply)
    time.sleep(6)
    check("unmentioned and owner-less group messages are ignored",
          channel.request_with("nobody asked") is None and channel.request_with("no owner here") is None
          and not any(s["recipient"].endswith("chatH") for s in sent()), sent()[mark:])

    print("untrusted text, handles, chats and file names", flush=True)
    payloads = [f'"; do shell script "touch {PWN}"; "', f'" & (do shell script "touch {PWN}") & "',
                f'end tell\ndo shell script "touch {PWN}"\ntell application "Messages"', f'$(touch {PWN}) `touch {PWN}` \\" \\\\ ¬',
                "‮ RTL, emoji \U0001f389, «quotes» 'single'"]
    mark = len(sent())
    for n, text in enumerate(payloads):
        check(f"Polymux's /send takes untrusted text {n}", to_plugin("/send", {"type": "message", "handle": OWNER, "messageID": f"inj-{tag}-{n}",
                                                                                "text": text}) == 200)
    got = [next_sent(mark, lambda s, t=text: s["value"] == f"Alpha: {t}") for text in payloads]
    check("untrusted text reaches osascript only as an argument, byte for byte",
          all(s["argv"] == ["-e", SCRIPTS[("person", "text")], OWNER, f"Alpha: {t}"] for s, t in zip(got, payloads)), got)
    echoed = [subprocess.run(["/usr/bin/osascript", "-e", "on run argv", "-e", "return item 1 of argv", "-e", "end run", text],
                             capture_output=True, text=True).stdout.removesuffix("\n") for text in payloads]
    check("osascript hands such arguments back as plain text, running none of it", echoed == payloads and not os.path.exists(PWN), echoed)
    guest_code = api("POST", f"/threads/{alpha}/channels?role=guest")["code"]
    add(INJECTED, guest_code)
    linked = next_sent(mark, lambda s: "Linked to Alpha" in s["value"] and s["recipient"] == INJECTED)
    check("a handle that is also AppleScript is passed as an argument, never in the script",
          linked["argv"] == ["-e", SCRIPTS[("person", "text")], INJECTED, "Polymux: Linked to Alpha."], linked)
    chat = f'iMessage;+;chat"&(do shell script "touch {PWN}")&"'
    add(GUEST, "@Alpha GUEST odd group", group=(chat, [OWNER, GUEST]))
    reply = next_sent(mark, lambda s: "do shell script" in s["recipient"])
    check("a group id that is also AppleScript is passed as an argument, never in the script",
          reply["argv"] == ["-e", SCRIPTS[("group", "text")], "any;+;" + chat.split(";+;", 1)[1], "Alpha: guest reply done"], reply)
    add(OWNER, f"FILENAME-{tag}", files=[(f'../../evil"; rm -rf ~; "{tag}.txt', "text/plain", b"named badly")])
    asked = wait("odd file name turn", lambda: channel.request_with(f"FILENAME-{tag}"))
    check("an odd inbound file name arrives as a name only", f"{tag}.txt" in channel.history(asked) and not os.path.exists(PWN),
          channel.history(asked)[-300:])

    print("commands", flush=True)
    for text in ("/bots", "/bot Beta", "/new", "/stop", "/bot"):
        mark = len(sent())
        add(GUEST, text)
        refused = next_sent(mark, lambda s: s["recipient"] == GUEST and s["value"].startswith("Polymux:"))
        check(f"a guest can't use {text}", refused["value"] == "Polymux: Only the owner can use commands.", refused)
    mark = len(sent())
    add(OWNER, "/bots")
    got = next_sent(mark, lambda s: s["recipient"] == OWNER and s["value"].startswith("Polymux:"))
    listed = got["value"].removeprefix("Polymux: Bots: ").rstrip(".").split(", ")
    check("/bots lists the bots by name, the current one marked", "Alpha (current)" in listed and "Beta" in listed
          and listed == sorted(listed, key=str.lower), got)
    for text, expected in (("/bot Beta", "Polymux: Now talking to Beta."),
                           ("/new", "Polymux: New conversation with Beta. Send /bot Beta to go back."),
                           ("/bot Alpha", "Polymux: Now talking to Alpha."), ("/bot", "Polymux: You're talking to Alpha."),
                           ("/stop", "Polymux: Stopped.")):
        mark = len(sent())
        add(OWNER, text)
        got = next_sent(mark, lambda s: s["recipient"] == OWNER and s["value"].startswith("Polymux:"))
        check(f"{text} answers", got["value"] == expected, got)

    print("one send per message and recipient", flush=True)
    drain()
    mark = len(sent())
    for handle in (OWNER, OWNER, GUEST, GUEST):
        to_plugin("/send", {"type": "message", "handle": handle, "messageID": f"dup-{tag}", "text": f"DUP-{tag}"})
    wait("both copies", lambda: len([s for s in sent()[mark:] if f"DUP-{tag}" in s["value"]]) >= 2)
    time.sleep(6)
    copies = sorted(s["recipient"] for s in sent()[mark:] if f"DUP-{tag}" in s["value"])
    check("a message sent again to the same handle goes once; to another handle it goes again", copies == sorted([OWNER, GUEST]), copies)

    def plugin_pid():
        ps = subprocess.run(["ps", "-ax", "-o", "pid=,command="], capture_output=True, text=True).stdout.splitlines()
        pids = [int(line.split()[0]) for line in ps if "polymux-imessage" in line and f"--db {DB}" in line]
        check("the plugin is running once", len(pids) == 1, pids)
        return pids[0]

    print("restart mid-send", flush=True)
    drain()
    mark = len(sent())
    add(OWNER, f"ECHO#HOLDSEND{tag}# please")
    held = next_sent(mark, lambda s: f"HOLDSEND{tag}" in s["value"])
    os.kill(plugin_pid(), 9)
    log = data / "service.log"
    wait("restarted", lambda: log.exists() and "a send was interrupted and isn't repeated" in log.read_text(), 60)
    add(OWNER, f"AFTER-HOLD-{tag}")
    next_sent(mark, lambda s: s["value"] == "Alpha: channel reply done")
    time.sleep(4)
    check("a send cut off by a restart counts as sent and isn't made again",
          len([s for s in sent()[mark:] if f"HOLDSEND{tag}" in s["value"]]) == 1, held)

    print("restart mid-queue", flush=True)
    drain()
    mark = len(sent())
    keys = [f"r{n}{tag}" for n in range(1, 6)]
    for key in keys:
        # One at a time, so each is its own turn rather than steering the last; sends are slower, so they queue up.
        add(OWNER, f"ECHO#{key}# please")
        wait(f"reply {key} queued", lambda: f"Alpha: echo {key}" in pending() or any(s["value"] == f"Alpha: echo {key}" for s in sent()))
    waiting = len(pending())
    os.kill(plugin_pid(), 9)
    expected = [f"Alpha: echo {key}" for key in keys]
    wait("every reply after the restart", lambda: all(any(s["value"] == e for s in sent()[mark:]) for e in expected), 120)
    time.sleep(6)
    burst = sent()[mark:]
    values = [s["value"] for s in burst]
    check(f"killed with {waiting} replies queued, every reply is sent exactly once after the restart",
          waiting > 0 and all(values.count(e) == 1 for e in expected) and len(values) == len(set(values)), values)
    gaps = [(b["at"] - a["at"], pause(b["value"], b["kind"])) for a, b in zip(burst, burst[1:])]
    check("queued sends go at a person's pace, one at a time", all(gap >= wanted - 0.05 for gap, wanted in gaps), gaps)

    print("daily cap", flush=True)
    drain()
    # Saving a setting restarts the service, which keeps its links and cursor on disk.
    api("PUT", "/plugins/imessage/settings", {"daily-cap": "3"})
    wait("cap applied", lambda: plugin_status()["dailyCap"] == 3)
    today = time.strftime("%Y-%m-%d", time.gmtime())
    drain()
    (data / "sent").write_text(f"{today} 2\n")
    mark = len(sent())
    add(OWNER, f"within the cap {tag}")
    next_sent(mark, lambda s: s["value"] == "Alpha: channel reply done")
    add(OWNER, f"over the cap {tag}")
    wait("over-cap reply", lambda: channel.request_with(f"over the cap {tag}"))
    time.sleep(8)
    check("the daily-cap setting holds", len(sent()) == mark + 1, sent()[mark:])
    api("PUT", "/plugins/imessage/settings", {"daily-cap": "200"})
    wait("default cap", lambda: plugin_status()["dailyCap"] == 200)
    drain()
    (data / "sent").write_text(f"{today} 199\n")
    mark = len(sent())
    add(OWNER, f"send 200 {tag}")
    next_sent(mark, lambda s: s["value"] == "Alpha: channel reply done")
    add(OWNER, f"send 201 {tag}")
    wait("201st reply", lambda: channel.request_with(f"send 201 {tag}"))
    time.sleep(8)
    status = plugin_status()
    check("the 200th send of the day goes and the 201st doesn't", len(sent()) == mark + 1 and status["sentToday"] == 200,
          (sent()[mark:], status))

    print("unlinking", flush=True)
    listed = api("GET", host)["links"]
    check("the page lists the linked handles with their bots", sorted((l["handle"], l["role"], l["bot"]["name"]) for l in listed)
          == sorted([(OWNER, "owner", "Alpha"), (GUEST, "guest", "Alpha"), (INJECTED, "guest", "Alpha")]), listed)
    status, _ = channel.request("POST", host + "/unlink", {"handle": CONTACT}, channel.OWNER)
    check("a handle that isn't linked can't be unlinked", status == 404, status)
    api("POST", host + "/unlink", {"handle": GUEST})
    check("the page unlinks a handle", sorted(l["handle"] for l in api("GET", host)["links"]) == sorted([OWNER, INJECTED]), "")

    print("sends", flush=True)
    calls = sent()
    check("osascript only ever got one of the four iMessage scripts, then the recipient and the value",
          all(len(s["argv"]) == 4 and s["argv"][0] == "-e" and s["script"] in SCRIPTS.values() for s in calls), calls[:3])
    check("every send to a person names the iMessage account, never SMS, and goes to a linked handle or a group",
          all(("1st account whose service type = iMessage" in s["script"]) == (s["recipient"] in (OWNER, GUEST, INJECTED))
              and "SMS" not in s["script"] and CONTACT not in json.dumps(s) for s in calls), calls)
    check("nothing anyone sent was ever run", not os.path.exists(PWN), "")
    print("FAILED: " + ", ".join(channel.failures) if channel.failures else "ALL PASSED", flush=True)
    return 1 if channel.failures else 0


def main():
    server = None
    try:
        create()
        if sys.argv[1:] == ["--ui"]:
            env = {**os.environ, "POLYMUX_PLUGIN_INDEX": "file://" + index()}
            return subprocess.run([ROOT / "scripts/run-e2e.sh", ROOT / "plugins/imessage/verify-ui.js"], cwd=ROOT, env=env).returncode
        server = channel.start(index())
        return checks()
    except Exception:
        if channel.DATA:
            log = Path(channel.DATA, "plugins", "imessage", "data", "service.log")
            print(log.read_text()[-6000:] if log.exists() else "no service.log", flush=True)
        raise
    finally:
        if server:
            server.terminate()
            server.wait()
        shutil.rmtree(WORK, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main())
