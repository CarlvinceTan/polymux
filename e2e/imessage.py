#!/usr/bin/env python3
"""Drive the real iMessage plugin on a throwaway Polymux server against a fake Messages.

The plugin reads a synthetic chat.db (schema only, generated rows and typedstream blobs) and records each AppleScript
send instead of making it. Nothing touches the real Messages, its database or privacy permissions. The scripted
model and the stub gate come from e2e/channel.py.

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
import uuid
from http.server import ThreadingHTTPServer
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import channel  # noqa: E402

ROOT = channel.ROOT
WORK = channel.WORK
FAKE = os.path.join(WORK, "Messages")
DB = os.path.join(FAKE, "chat.db")
RECORD = os.path.join(WORK, "sent.jsonl")
OWNER, GUEST, CONTACT = "+15550001111", "friend@example.com", "+15559998888"
check, wait, api = channel.check, channel.wait, channel.api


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
    os.makedirs(os.path.join(FAKE, "Attachments"), exist_ok=True)
    db = sqlite3.connect(DB)
    db.executescript("""
        PRAGMA journal_mode=WAL;
        CREATE TABLE message(ROWID INTEGER PRIMARY KEY AUTOINCREMENT, guid TEXT UNIQUE NOT NULL, text TEXT, handle_id INTEGER,
          service TEXT, date INTEGER, is_from_me INTEGER DEFAULT 0, attributedBody BLOB, associated_message_type INTEGER DEFAULT 0,
          thread_originator_guid TEXT, date_edited INTEGER DEFAULT 0, is_stewie INTEGER DEFAULT 0);
        CREATE TABLE handle(ROWID INTEGER PRIMARY KEY AUTOINCREMENT, id TEXT NOT NULL, service TEXT NOT NULL, UNIQUE(id, service));
        CREATE TABLE chat(ROWID INTEGER PRIMARY KEY AUTOINCREMENT, guid TEXT UNIQUE NOT NULL, style INTEGER, chat_identifier TEXT);
        CREATE TABLE chat_message_join(chat_id INTEGER, message_id INTEGER, PRIMARY KEY(chat_id, message_id));
        CREATE TABLE chat_handle_join(chat_id INTEGER, handle_id INTEGER, UNIQUE(chat_id, handle_id));
        CREATE TABLE attachment(ROWID INTEGER PRIMARY KEY AUTOINCREMENT, guid TEXT UNIQUE NOT NULL, filename TEXT, mime_type TEXT,
          transfer_name TEXT, total_bytes INTEGER);
        CREATE TABLE message_attachment_join(message_id INTEGER, attachment_id INTEGER, UNIQUE(message_id, attachment_id));
    """)
    db.commit()
    db.close()


def add(handle, text, from_me=False, service="iMessage", group=None, files=()):
    """Adds a row as macOS 15 does: the text only in attributedBody, dated in nanoseconds since 2001."""
    db = sqlite3.connect(DB)
    def handle_id(who):
        db.execute("INSERT OR IGNORE INTO handle(id, service) VALUES(?, ?)", (who, service))
        return db.execute("SELECT ROWID FROM handle WHERE id=? AND service=?", (who, service)).fetchone()[0]
    sender = handle_id(handle)
    guid, members = (group[0], [handle_id(m) for m in group[1]]) if group else (f"{service};-;{handle}", [sender])
    db.execute("INSERT OR IGNORE INTO chat(guid, style, chat_identifier) VALUES(?, ?, ?)", (guid, 43 if group else 45, guid))
    chat = db.execute("SELECT ROWID FROM chat WHERE guid=?", (guid,)).fetchone()[0]
    for member in members:
        db.execute("INSERT OR IGNORE INTO chat_handle_join VALUES(?, ?)", (chat, member))
    db.execute("INSERT INTO message(guid, text, attributedBody, handle_id, service, date, is_from_me) VALUES(?, NULL, ?, ?, ?, ?, ?)",
               ("M-" + uuid.uuid4().hex, archive(text), sender, service, int((time.time() - 978307200) * 1e9), int(from_me)))
    message = db.execute("SELECT last_insert_rowid()").fetchone()[0]
    db.execute("INSERT INTO chat_message_join VALUES(?, ?)", (chat, message))
    for name, mime, data in files:
        path = os.path.join(FAKE, "Attachments", name)
        Path(path).write_bytes(data)
        db.execute("INSERT INTO attachment(guid, filename, mime_type, transfer_name, total_bytes) VALUES(?, ?, ?, ?, ?)",
                   ("A-" + uuid.uuid4().hex, "~/Library/Messages/Attachments/" + name, mime, name, len(data)))
        db.execute("INSERT INTO message_attachment_join VALUES(?, last_insert_rowid())", (message,))
    db.commit()
    db.close()


def sent():
    if not os.path.exists(RECORD):
        return []
    return [json.loads(line) for line in Path(RECORD).read_text().splitlines() if line]


def next_sent(start, match, seconds=60):
    """The first recorded send after `start` that `match` accepts."""
    return wait("send", lambda: next((s for s in sent()[start:] if match(s)), None), seconds)


def package():
    """The real plugin's package, with a service that points it at the fake Messages and the recorder."""
    stage = os.path.join(WORK, "imessage-stage")
    os.makedirs(os.path.join(stage, "bin"), exist_ok=True)
    subprocess.run([ROOT / "plugins/scripts/rust-build.sh", "imessage", os.path.join(stage, "bin", "polymux-imessage")], check=True)
    manifest = json.loads((ROOT / "plugins/imessage/plugin.json").read_text())
    manifest["service"] = "bin/run"
    runner = f'#!/bin/sh\nexec "$(dirname "$0")/polymux-imessage" --db "{DB}" --sender "record:{RECORD}" --macos 15 --poll 300\n'
    archive_path = os.path.join(WORK, "imessage.tgz")
    with tarfile.open(archive_path, "w:gz") as tar:
        files = [("plugin.json", json.dumps(manifest).encode(), 0o644), ("bin/run", runner.encode(), 0o755),
                 ("bin/polymux-imessage", Path(stage, "bin", "polymux-imessage").read_bytes(), 0o755)]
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
    (data / "allowlist.json").write_text(json.dumps({"handles": [OWNER, GUEST]}))
    # The service skips what's already there on its first start, so it must be reading before anything is sent.
    wait("reader", lambda: (data / "cursor").exists())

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
        listed = api("GET", f"/threads/{alpha}/messages")
        listed = listed.get("messages", listed) if isinstance(listed, dict) else listed
        return next((m for m in listed if m["id"].startswith("channel_link:") and not m["parts"][0].get("answerID")), None)
    pending = wait("link card", card)
    check("the card names the handle, iMessage and the bot",
          pending["parts"][0]["question"] == f"Link {OWNER} as your iMessage for Alpha?", pending)
    api("POST", f"/threads/{alpha}/messages/{pending['id']}/answer", {"optionID": "_link"})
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
    listed = api("GET", f"/threads/{alpha}/messages")
    listed = listed.get("messages", listed) if isinstance(listed, dict) else listed
    check("it's marked as from iMessage in the chat", any(m.get("source") == "imessage" for m in listed), listed[-3:])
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

    print("groups", flush=True)
    mark = len(sent())
    add(GUEST, "GUEST nobody asked the bot", group=("iMessage;+;chatG", [OWNER, GUEST, CONTACT]))
    add(GUEST, "@Alpha GUEST hi group", group=("iMessage;+;chatG", [OWNER, GUEST, CONTACT]))
    add(GUEST, "@Alpha GUEST no owner here", group=("iMessage;+;chatH", [GUEST, CONTACT]))
    reply = next_sent(mark, lambda s: s["recipient"].endswith("chatG"))
    check("a mention in a group with the owner is answered in the group", reply["recipient"] == "any;+;chatG"
          and "chat id (item 1 of argv)" in reply["script"], reply)
    time.sleep(6)
    check("unmentioned and owner-less group messages are ignored",
          channel.request_with("nobody asked") is None and channel.request_with("no owner here") is None
          and not any(s["recipient"].endswith("chatH") for s in sent()), sent()[mark:])

    print("commands", flush=True)
    mark = len(sent())
    add(GUEST, "/bots")
    refused = next_sent(mark, lambda s: s["recipient"] == GUEST and "Only the owner" in s["value"])
    check("a guest can't use commands", bool(refused), refused)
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

    print("restart mid-queue", flush=True)
    mark = len(sent())
    keys = [f"r{n}" for n in range(1, 6)]
    queue = data / "queue.json"
    def pending():
        return [entry["item"]["Text"] for entry in json.loads(queue.read_text())["pending"] if "Text" in entry["item"]]
    for key in keys:
        # One at a time, so each is its own turn rather than steering the last; sends are slower, so they queue up.
        add(OWNER, f"ECHO#{key}# please")
        wait(f"reply {key} queued", lambda: f"Alpha: echo {key}" in pending() or any(s["value"] == f"Alpha: echo {key}" for s in sent()))
    waiting = len(pending())
    # The plugin's own process, found by the fake database only this run uses, killed outright.
    ps = subprocess.run(["ps", "-ax", "-o", "pid=,command="], capture_output=True, text=True).stdout.splitlines()
    pids = [int(line.split()[0]) for line in ps if "polymux-imessage" in line and f"--db {DB}" in line]
    check("the plugin is running once", len(pids) == 1, pids)
    os.kill(pids[0], 9)
    expected = [f"Alpha: echo {key}" for key in keys]
    wait("every reply after the restart", lambda: all(any(s["value"] == e for s in sent()[mark:]) for e in expected), 120)
    time.sleep(6)
    values = [s["value"] for s in sent()[mark:]]
    check(f"killed with {waiting} replies queued, every reply is sent exactly once after the restart",
          waiting > 0 and all(values.count(e) == 1 for e in expected) and len(values) == len(set(values)), values)

    print("daily cap", flush=True)
    # Saving a setting restarts the service, which keeps its links and cursor on disk.
    api("PUT", "/plugins/imessage/settings", {"daily-cap": str(len(sent()) + 1)})
    time.sleep(3)
    mark = len(sent())
    add(OWNER, "within the cap")
    next_sent(mark, lambda s: s["value"] == "Alpha: channel reply done")
    add(OWNER, "over the cap")
    wait("over-cap reply", lambda: channel.request_with("over the cap"))
    time.sleep(8)
    check("nothing is sent past the daily cap", len(sent()) == mark + 1, sent()[mark:])

    print("unlinking", flush=True)
    listed = api("GET", host)["links"]
    check("the page lists both linked handles with their bots", sorted((l["handle"], l["role"], l["bot"]["name"]) for l in listed)
          == sorted([(OWNER, "owner", "Alpha"), (GUEST, "guest", "Alpha")]), listed)
    status, _ = channel.request("POST", host + "/unlink", {"handle": CONTACT}, channel.OWNER)
    check("a handle that isn't linked can't be unlinked", status == 404, status)
    api("POST", host + "/unlink", {"handle": GUEST})
    check("the page unlinks a handle", [l["handle"] for l in api("GET", host)["links"]] == [OWNER], "")

    print("sends", flush=True)
    check("every send went over iMessage to a linked handle or the group",
          all(s["recipient"] in (OWNER, GUEST, "any;+;chatG") and "SMS" not in s["script"] and CONTACT not in json.dumps(s)
              for s in sent()), sent())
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
