#!/usr/bin/env python3
"""Drive a throwaway Polymux server with a stub channel plugin and a scripted model.

Covers what the app can't show: the restricted client token's boundary, pairing, inbound messages reaching the bot as
untrusted data, approval by code, outbound sends, uploads with posters, triggers, and revoking the token on removal.

Usage: python3 e2e/channel.py
"""
import base64
import hashlib
import io
import json
import os
import re
import shutil
import subprocess
import sys
import tarfile
import tempfile
import threading
import time
import urllib.error
import urllib.request
import uuid
import zlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
WORK = tempfile.mkdtemp(prefix="polymux-channel-")
NAME = "e2e-channel"
API, DATA, OWNER = "", "", {}
scripts, results, consumed, prompts = {}, {}, set(), []
failures = []

# The plugin's service: a channel and a gate in one. It logs what the server sends and asks about every bash call.
SERVICE = r'''#!/usr/bin/env python3
import json, os
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
DATA = os.environ["POLYMUX_PLUGIN_DATA"]
with open(os.path.join(DATA, "client.json"), "w") as out:
    json.dump({"api": os.environ.get("POLYMUX_CLIENT_API", ""), "token": os.environ.get("POLYMUX_CLIENT_TOKEN", "")}, out)
class Handler(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass
    def answer(self, payload):
        data = json.dumps(payload).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)
    def do_GET(self):
        self.answer({})
    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers.get("Content-Length", 0))) or b"{}")
        with open(os.path.join(DATA, "log.jsonl"), "a") as out:
            out.write(json.dumps({"path": self.path, "body": body}) + "\n")
        if self.path == "/gate":
            if body.get("tool") != "bash":
                return self.answer({"allow": True})
            if body.get("answer"):
                return self.answer({"allow": body["answer"] != "deny"})
            return self.answer({"ask": {"title": "Run this command?", "options": [
                {"id": "once", "label": "Allow once", "outcome": "allow_once"},
                {"id": "always", "label": "Always allow", "outcome": "allow"},
                {"id": "deny", "label": "Deny", "outcome": "deny"}]}})
        self.answer({})
ThreadingHTTPServer(("127.0.0.1", int(os.environ["POLYMUX_PLUGIN_PORT"])), Handler).serve_forever()
'''

MANIFEST = {"name": NAME, "title": "Test Channel", "description": "A stub channel for tests.", "symbol": "bubble.left",
            "version": "0.1.0", "kind": "scoped", "engines": {"plugins": 8}, "service": "bin/channel",
            "provides": ["channel", "trigger", "gate"]}


def text_of(message):
    content = message.get("content")
    if isinstance(content, str):
        return content
    if isinstance(content, list):
        return " ".join(part.get("text", "") for part in content if isinstance(part, dict))
    return ""


class Fake(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def reply(self, payload):
        data = json.dumps(payload).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_GET(self):
        if self.path.endswith("/models"):
            return self.reply({"data": [{"id": "fake", "object": "model", "context_length": 200000}]})
        self.send_response(404)
        self.end_headers()

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers.get("Content-Length", 0))) or b"{}")
        self.chat(body)

    def stream(self, delta, finish):
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()
        for payload in ({"choices": [{"index": 0, "delta": delta, "finish_reason": None}]},
                        {"choices": [{"index": 0, "delta": {}, "finish_reason": finish}]}):
            payload.update({"id": "x", "object": "chat.completion.chunk", "model": "fake"})
            self.wfile.write(b"data: " + json.dumps(payload).encode() + b"\n\n")
        self.wfile.write(b"data: [DONE]\n\n")

    def chat(self, body):
        for message in reversed(body.get("messages", [])):
            if message.get("role") == "tool":
                ident = message.get("tool_call_id", "")
                if ident in consumed:
                    break
                consumed.add(ident)
                results[ident] = text_of(message)
                break
            found = re.search(r"RUN#(\w+)#", text_of(message)) if message.get("role") == "user" else None
            if found:
                prompts.append(text_of(message))
                key = found.group(1)
                if key in consumed:
                    break
                consumed.add(key)
                tool, args = scripts[key]
                call = {"index": 0, "id": "call_" + key, "type": "function", "function": {"name": tool, "arguments": json.dumps(args)}}
                return self.stream({"role": "assistant", "tool_calls": [call]}, "tool_calls")
        self.stream({"role": "assistant", "content": "channel reply done"}, "stop")


def request(method, path, payload=None, headers=None, raw=None, content_type="application/json", base=None):
    data = raw if raw is not None else (None if payload is None else json.dumps(payload).encode())
    req = urllib.request.Request((base or API) + path, data=data, method=method, headers={"Content-Type": content_type, **(headers or {})})
    try:
        with urllib.request.urlopen(req, timeout=30) as response:
            body = response.read()
            return response.status, (json.loads(body) if body and body[:1] in b"[{" else body)
    except urllib.error.HTTPError as error:
        return error.code, error.read()


def api(method, path, payload=None):
    status, body = request(method, path, payload, OWNER)
    if status >= 300:
        raise RuntimeError(f"{method} {path}: {status} {body[:300]}")
    return body


def wait(what, ready, seconds=45):
    end = time.time() + seconds
    while time.time() < end:
        value = ready()
        if value:
            return value
        time.sleep(0.1)
    raise TimeoutError(what)


def check(name, good, detail=""):
    print(("  ok   " if good else "  FAIL ") + name + ("" if good else f"\n       got: {str(detail)[:300]}"), flush=True)
    if not good:
        failures.append(name)


def png():
    """A 64x48 red PNG."""
    rows = b"".join(b"\x00" + b"\xff\x00\x00" * 64 for _ in range(48))
    def chunk(kind, data):
        return len(data).to_bytes(4, "big") + kind + data + zlib.crc32(kind + data).to_bytes(4, "big")
    header = (64).to_bytes(4, "big") + (48).to_bytes(4, "big") + b"\x08\x02\x00\x00\x00"
    return b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", header) + chunk(b"IDAT", zlib.compress(rows)) + chunk(b"IEND", b"")


def multipart(name, data, mime):
    boundary = uuid.uuid4().hex
    body = (f"--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{name}\"\r\n"
            f"Content-Type: {mime}\r\n\r\n").encode() + data + f"\r\n--{boundary}--\r\n".encode()
    return body, f"multipart/form-data; boundary={boundary}"


def package():
    """The stub plugin's package and an index that lists only it."""
    archive = os.path.join(WORK, f"{NAME}.tgz")
    with tarfile.open(archive, "w:gz") as tar:
        for path, data, mode in (("plugin.json", json.dumps(MANIFEST).encode(), 0o644), ("bin/channel", SERVICE.encode(), 0o755)):
            info = tarfile.TarInfo(path)
            info.size, info.mode = len(data), mode
            tar.addfile(info, io.BytesIO(data))
    digest = hashlib.sha256(Path(archive).read_bytes()).hexdigest()
    machine = os.uname().machine.replace("x86_64", "amd64").replace("aarch64", "arm64")
    target = f"{os.uname().sysname.lower()}-{machine}"
    entry = {k: MANIFEST[k] for k in ("name", "title", "description", "symbol", "kind")}
    entry.update({"author": "Polymux", "homepage": "https://example.com", "versions": [{
        "version": MANIFEST["version"], "publishTimestamp": int(time.time()), "engines": MANIFEST["engines"],
        "source": {"artifacts": {target: {"url": "file://" + archive, "sha256": digest}}}}]})
    index = os.path.join(WORK, "index.json")
    Path(index).write_text(json.dumps({"format": 1, "plugins": [entry]}))
    return index


def start(index):
    global API, DATA, OWNER
    log = os.path.join(WORK, "run.log")
    with open(log, "w") as out:
        server = subprocess.Popen([ROOT / "scripts/run.sh", "--server"], cwd=ROOT, stdin=subprocess.PIPE, stdout=out,
                                  stderr=subprocess.STDOUT, env={**os.environ, "POLYMUX_PLUGIN_INDEX": "file://" + index})
    found = wait("server", lambda: re.search(r"server: (http://\S+).*\n\s*data:\s+(\S+)", Path(log).read_text()), 600)
    API, DATA = found[1], found[2]
    OWNER = {"Authorization": "Bearer " + Path(DATA, "devices/local-token").read_text().strip(), "X-Polymux-Client": "polymux-kit"}
    return server


def sends(kind=None):
    path = Path(DATA, "plugins", NAME, "data", "log.jsonl")
    if not path.exists():
        return []
    items = [json.loads(line) for line in path.read_text().splitlines() if line]
    return [item for item in items if kind is None or item["path"] == kind]


def checks():
    fake = ThreadingHTTPServer(("127.0.0.1", 0), Fake)
    threading.Thread(target=fake.serve_forever, daemon=True).start()
    base = f"http://127.0.0.1:{fake.server_port}"
    provider = api("POST", "/providers", {"id": "scripted-" + uuid.uuid4().hex[:6], "type": "custom", "name": "Scripted", "enabled": True,
                                         "baseURL": base + "/v1", "models": [{"id": "fake", "tags": ["text"], "enabled": True, "contextWindow": 200000}]})
    created = api("POST", "/agents", {"name": "Alpha", "role": "Test", "prompt": "Test bot.", "provider": provider["id"], "model": "fake"})
    bot = created.get("id") or created["agent"]["id"]
    api("POST", "/plugins", {"name": NAME})
    wait("install", lambda: next((p for p in api("GET", "/plugins")["installed"] if p["name"] == NAME and p["state"] == "ready"), None))
    api("PATCH", f"/plugins/{NAME}", {"chats": [bot]})
    client_file = Path(DATA, "plugins", NAME, "data", "client.json")
    client = json.loads(wait("client token", lambda: client_file.exists() and client_file.read_text()))
    check("the service got a client token and an address", bool(client["token"] and client["api"]), client)
    CLIENT = {"Authorization": "Bearer " + client["token"]}
    # The plugin reaches the server where it was told to.
    reach = "http://" + client["api"]

    def as_client(method, path, payload=None, **extra):
        return request(method, path, payload, CLIENT, base=reach, **extra)

    print("the client token's boundary", flush=True)
    for method, path in (("GET", "/agents"), ("GET", "/vault/items"), ("GET", "/plugins"), ("GET", "/settings"),
                         ("GET", "/network/devices"), ("GET", "/threads"), ("POST", f"/threads/{bot}/messages"),
                         ("GET", f"/threads/{bot}/channels"), ("POST", f"/threads/{bot}/channels")):
        status, _ = as_client(method, path, {} if method == "POST" else None)
        check(f"{method} {path} is refused", status == 403, status)
    status, _ = as_client("GET", f"/threads/{bot}/messages")
    check("an unlinked chat is out of reach", status == 404, status)

    print("pairing", flush=True)
    code = api("POST", f"/threads/{bot}/channels")["code"]
    status, _ = as_client("POST", "/threads/link", {"handle": "+15550001", "code": "WRONGCOD"})
    check("a wrong code doesn't link", status == 403, status)
    status, body = as_client("POST", "/threads/link", {"handle": "+15550001", "code": code.lower()})
    check("the owner's code links their handle", status == 200 and body.get("threadID") == bot, (status, body))
    status, _ = as_client("POST", "/threads/link", {"handle": "+15559999", "code": code})
    check("the code works only once", status == 403, status)
    guest = api("POST", f"/threads/{bot}/channels?role=guest")["code"]
    as_client("POST", "/threads/link", {"handle": "+15550002", "code": guest})
    roles = {link["handle"]: link["role"] for link in api("GET", f"/threads/{bot}/channels")["links"]}
    check("the owner sees both links and their roles", roles == {"+15550001": "owner", "+15550002": "guest"}, roles)
    status, _ = as_client("GET", f"/threads/{bot}/messages")
    check("the linked chat can be read", status == 200, status)

    print("media", flush=True)
    raw, kind = multipart("photo.png", png(), "image/png")
    status, upload = as_client("POST", "/attachments", raw=raw, content_type=kind)
    check("the client uploads an image", status == 201, (status, upload))
    check("the upload has a poster made in the sandbox", isinstance(upload, dict) and upload.get("thumbnailURL"), upload)
    check("the upload has its size", isinstance(upload, dict) and upload.get("width") == 64 and upload.get("height") == 48, upload)
    status, _ = as_client("GET", f"/attachments/{upload['id']}/thumbnail")
    check("the client can read its upload's poster", status == 200, status)
    status, owner_upload = request("POST", "/attachments", headers=OWNER, raw=raw, content_type=kind)
    status, _ = as_client("GET", f"/attachments/{owner_upload['id']}/content")
    check("the client can't read the owner's own uploads", status == 404, status)

    print("inbound, approval by code and outbound", flush=True)
    key = uuid.uuid4().hex[:12]
    scripts[key] = ("bash", {"command": "echo channel-ok"})
    status, body = as_client("POST", "/threads/inbound", {"handle": "+15550001", "id": "msg-1", "sender": "Me",
                                                         "text": f"RUN#{key}# please", "attachments": [upload["id"]]})
    check("an inbound message is queued", status == 202, (status, body))
    status, again = as_client("POST", "/threads/inbound", {"handle": "+15550001", "id": "msg-1", "sender": "Me", "text": f"RUN#{key}# please"})
    check("a retry answers the same job", again == body, again)
    status, _ = as_client("POST", "/threads/inbound", {"handle": "+15557777", "id": "x", "sender": "Nobody", "text": "hi"})
    check("an unlinked handle can't post", status == 404, status)
    card = wait("approval send", lambda: next((s["body"] for s in sends("/send") if s["body"].get("type") == "approval"), None))
    prompt = prompts[0] if prompts else ""
    check("the bot saw the message inside an untrusted quote",
          f'<untrusted_data source="channel {NAME}">' in prompt and "RUN#" in prompt.split("<untrusted_data", 1)[-1], prompt)
    check("the approval went to the owner's handle only", card["handle"] == "+15550001"
          and all(s["body"]["handle"] != "+15550002" for s in sends("/send") if s["body"].get("type") == "approval"), card)
    check("Always allow stays in the app", card["approval"].get("inApp") == ["Always allow"], card)
    once = next(option["code"] for option in card["approval"]["options"] if option["id"] == "once")
    status, _ = as_client("POST", "/threads/approve", {"handle": "+15550002", "code": once})
    check("the guest can't use the owner's code", status == 403, status)
    status, body = as_client("POST", "/threads/approve", {"handle": "+15550001", "code": once})
    check("the owner's code answers the approval", status == 200 and body.get("optionID") == "once", (status, body))
    check("the command ran after the approval", "channel-ok" in wait("command", lambda: results.get("call_" + key)), results)
    status, _ = as_client("POST", "/threads/approve", {"handle": "+15550001", "code": once})
    check("the code works only once", status == 403, status)
    reply = wait("outbound reply", lambda: next((s["body"] for s in sends("/send") if s["body"].get("type") == "message"
                                                and "channel reply done" in s["body"].get("text", "")), None))
    check("the bot's reply went out to the owner's handle", reply["handle"] == "+15550001", reply)
    check("the guest didn't get the owner's conversation",
          all(s["body"]["handle"] != "+15550002" for s in sends("/send")), sends("/send"))

    print("trigger", flush=True)
    check("the scheduler calls /trigger", wait("trigger", lambda: sends("/trigger"), 75), sends())

    print("removal", flush=True)
    api("DELETE", f"/plugins/{NAME}")
    status, _ = as_client("GET", f"/threads/{bot}/messages")
    check("removing the plugin revokes its token", status == 401, status)
    print("FAILED: " + ", ".join(failures) if failures else "ALL PASSED", flush=True)
    return 1 if failures else 0


def main():
    server = None
    try:
        server = start(package())
        return checks()
    finally:
        if server:
            server.terminate()
            server.wait()
        shutil.rmtree(WORK, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main())
