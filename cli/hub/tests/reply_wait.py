#!/usr/bin/env python3
"""Exercise real Hub CLI processes against a loopback, read-only Matrix fixture."""

import concurrent.futures
import http.server
import json
import os
from pathlib import Path
import sqlite3
import subprocess
import sys
import tempfile
import threading
import unittest
import urllib.parse


HUB = Path(sys.argv.pop(1)).resolve()
ROOM = "!fixture:matrix.test"
ME = "@fixture-owner:matrix.test"
GHOST = "@fixture-bridge-self:matrix.test"
OTHER = "@fixture-other:matrix.test"
ANCHOR = "$sent"
REPLY = "$first-reply"


def event(id, sender, *, room=ROOM, kind="m.room.message", body="synthetic", **content):
    return {"event_id": id, "room_id": room, "type": kind, "sender": sender,
            "content": {"msgtype": "m.text", "body": body, **content}, "origin_server_ts": 1}


class Matrix(http.server.BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_GET(self):
        server = self.server
        url = urllib.parse.urlsplit(self.path)
        path, query = urllib.parse.unquote(url.path), urllib.parse.parse_qs(url.query)
        token = self.headers.get("Authorization")
        if token not in ("Bearer fixture-account-a", "Bearer fixture-account-b"):
            return self.answer(401, {})
        if path == "/_matrix/client/v3/account/whoami":
            owner = ME if token.endswith("-a") else "@second-owner:matrix.test"
            return self.answer(200, {"user_id": owner})
        if token.endswith("-b"):
            server.unexpected.append(path)
            return self.answer(403, {})
        root = "/_matrix/client/v3/rooms/" + ROOM
        server.timeline.append((path, query))
        if path in (root + "/context/" + ANCHOR, root + "/context/$cancel"):
            anchor = path.rsplit("/", 1)[1]
            if query == {"limit": ["0"]}:
                return self.answer(200, {"event": event(anchor, GHOST), "events_after": []})
            if query == {"limit": ["2"]} and anchor == ANCHOR:
                after = [event("$self", ME)] if server.catchup else []
                # Tuwunel can return a token past the anchor even when this is empty.
                return self.answer(200, {"event": event(ANCHOR, GHOST), "events_after": after,
                                         "end": "self+1/opaque=" if after else "unsafe-empty"})
        if path == root + "/messages" and query.get("dir") == ["f"] and query.get("limit") == ["50"]:
            cursor = query.get("from")
            if cursor == ["self+1/opaque="]:
                items = [event(f"$echo-{i}", GHOST) for i in range(44)]
                items += [
                    event(ANCHOR, GHOST),
                    event("$edit", OTHER, **{"m.relates_to": {"rel_type": "m.replace"}}),
                    event("$notification", OTHER, msgtype="m.notice"),
                    event("$reaction", OTHER, kind="m.reaction"),
                    dict(event("$redacted", OTHER), unsigned={"redacted_because": {}}),
                    event("$blank", OTHER, body=" "),
                ]
                return self.answer(200, {"chunk": items, "end": "page-2"})
            if cursor == ["page-2"]:
                if server.fail_page:
                    return self.answer(503, {})
                if server.wrong_room:
                    wrong = event("$private", OTHER, room="!different:matrix.test")
                    return self.answer(200, {"chunk": [wrong], "end": "invalid-page"})
                # No messages on this page does not mean there's no later page.
                return self.answer(200, {"chunk": [], "end": "page-3"})
            if cursor == ["page-3"]:
                return self.answer(200, {"chunk": [
                    event(REPLY, OTHER, body="the isolated reply"),
                    event("$later", OTHER, body="not the first reply"),
                ]})
        server.unexpected.append((path, query))
        return self.answer(404, {})

    def do_POST(self):
        self.server.unexpected.append(self.path)
        self.answer(405, {})

    do_PUT = do_POST

    def answer(self, status, data):
        payload = json.dumps(data).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(payload)))
        self.end_headers()
        self.wfile.write(payload)


class ReplyWait(unittest.TestCase):
    def test_catchup_restart_and_ack(self):
        with tempfile.TemporaryDirectory(prefix="hub-reply-test-") as directory:
            home = Path(directory)
            token = home / ".config/hub/matrix-token"
            token.parent.mkdir(parents=True)
            token.write_text("fixture-account-a")
            token.chmod(0o600)
            with http.server.ThreadingHTTPServer(("127.0.0.1", 0), Matrix) as server:
                server.unexpected = []
                server.timeline = []
                server.catchup = server.fail_page = server.wrong_room = False
                thread = threading.Thread(target=server.serve_forever, daemon=True)
                thread.start()
                env = {"HOME": directory, "PATH": os.defpath, "MATRIX_USER_ID": "@isolated-hub-keychain-test:invalid",
                       "MATRIX_HOMESERVER": f"http://127.0.0.1:{server.server_port}",
                       "XDG_DATA_HOME": str(home / "data")}

                def cli(*args, error=None):
                    out = subprocess.run([HUB, "reply", *map(str, args)], env=env, capture_output=True,
                                         text=True, timeout=15)
                    if error:
                        self.assertNotEqual(out.returncode, 0, out.stdout)
                        self.assertIn(error, out.stderr)
                        return
                    self.assertEqual(out.returncode, 0, out.stderr)
                    return json.loads(out.stdout)

                try:
                    cli("start", ROOM, "--after", ANCHOR, error="anchor must be a message you sent")
                    opened = cli("start", ROOM, "--after", ANCHOR, "--self", GHOST)
                    id = opened["id"]
                    self.assertEqual(opened, cli("start", ROOM, "--after", ANCHOR, "--self", GHOST))
                    self.assertEqual(cli("next", id)["state"], "watching")
                    server.catchup = server.fail_page = True
                    cli("next", id, error="503")
                    server.fail_page = False
                    server.wrong_room = True
                    before = len(server.timeline)
                    cli("next", id, error="outside the requested timeline")
                    self.assertEqual(server.timeline[before][1]["from"], ["page-2"])
                    server.wrong_room = False
                    with concurrent.futures.ThreadPoolExecutor(2) as pool:
                        pending, replay = pool.map(lambda _: cli("next", id), range(2))
                    self.assertEqual(pending, replay)
                    self.assertEqual(pending["event"], REPLY)
                    self.assertEqual(pending["reply"], {"sender": OTHER, "body": "the isolated reply"})
                    self.assertEqual(pending["state"], "pending")
                    before = len(server.timeline)
                    self.assertEqual(cli("next", id), pending)
                    self.assertEqual(len(server.timeline), before)
                    self.assertNotIn("reply", cli("list")[0])
                    token.write_text("fixture-account-b")
                    self.assertEqual(cli("list"), [])
                    cli("next", id, error="no such reply wait")
                    cli("ack", id, REPLY, error="no such reply wait")
                    token.write_text("fixture-account-a")
                    cli("ack", id, "$later", error="not this wait")
                    ack = cli("ack", id, REPLY)
                    self.assertEqual(ack["state"], "acknowledged")
                    self.assertNotIn("reply", ack)
                    self.assertEqual(cli("ack", id, REPLY), ack)
                    self.assertEqual(cli("next", id), ack)
                    self.assertEqual(cli("start", ROOM, "--after", ANCHOR, "--self", GHOST), ack)
                    with sqlite3.connect(home / "data/hub/reply/waits.db") as db:
                        rows = db.execute("SELECT state FROM waits").fetchall()
                        self.assertEqual(len(rows), 1)
                        self.assertNotIn("the isolated reply", rows[0][0])
                    cancelled = cli("start", ROOM, "--after", "$cancel", "--self", GHOST)["id"]
                    self.assertEqual(cli("cancel", cancelled)["state"], "cancelled")
                    before = len(server.timeline)
                    self.assertEqual(cli("next", cancelled)["state"], "cancelled")
                    self.assertEqual(len(server.timeline), before)
                    self.assertEqual(server.unexpected, [])
                finally:
                    server.shutdown()
                    thread.join()


if __name__ == "__main__":
    unittest.main()
