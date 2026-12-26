#!/usr/bin/env python3
"""Store-lock stress for the Rust server: readers, SSE subscribers and streaming writers at once.

usage: scripts/stress.py SERVER_BIN WORKER_BIN [seconds]
Starts a throwaway server on a mock streaming provider and fails on any error or
any send that a read right after it cannot see (read-your-own).
"""
import http.client, json, os, random, subprocess, sys, tempfile, threading, time, uuid
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer


class Quiet(ThreadingHTTPServer):
    daemon_threads = True
    allow_reuse_address = True
    request_queue_size = 128

    def handle_error(self, request, client_address): pass


class Mock(BaseHTTPRequestHandler):
    """OpenAI-compatible SSE: about 40 chunks per reply, 5 ms apart."""
    protocol_version = "HTTP/1.1"

    def log_message(self, *args): pass

    def reply(self, body, kind="application/json"):
        self.send_response(200); self.send_header("Content-Type", kind)
        self.send_header("Content-Length", str(len(body))); self.end_headers(); self.wfile.write(body)

    def do_GET(self):
        self.reply(json.dumps({"data": [{"id": "isolated", "object": "model"}]}).encode())

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers.get("Content-Length", 0))) or b"{}")
        if not body.get("stream"):
            return self.reply(json.dumps({"id": "x", "object": "chat.completion", "choices": [{"index": 0, "message": {"role": "assistant", "content": "ok"}, "finish_reason": "stop"}], "usage": {"prompt_tokens": 10, "completion_tokens": 1, "total_tokens": 11}}).encode())
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream"); self.send_header("Transfer-Encoding", "chunked")
        self.end_headers()
        def write(text):
            data = text.encode(); self.wfile.write(b"%x\r\n" % len(data) + data + b"\r\n"); self.wfile.flush()
        base = {"id": "c", "object": "chat.completion.chunk", "model": "isolated"}
        def event(delta, **rest): write("data: " + json.dumps({**base, "choices": [{"index": 0, "delta": delta, **rest}], **({"usage": rest.pop("usage")} if "usage" in rest else {})}) + "\n\n")
        event({"role": "assistant", "content": ""})
        for i in range(40):
            event({"content": f"word{i} lorem ipsum dolor sit amet. "}); time.sleep(0.005)
        write("data: " + json.dumps({**base, "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}], "usage": {"prompt_tokens": 500, "completion_tokens": 40, "total_tokens": 540}}) + "\n\n")
        write("data: [DONE]\n\n"); self.wfile.write(b"0\r\n\r\n"); self.wfile.flush()


def main():
    server_bin, worker, seconds = sys.argv[1], sys.argv[2], float(sys.argv[3]) if len(sys.argv) > 3 else 20
    mock = Quiet(("127.0.0.1", 0), Mock)
    threading.Thread(target=mock.serve_forever, daemon=True).start()
    with tempfile.TemporaryDirectory() as root:
        with socket_port() as port:
            pass
        env = {k: v for k, v in os.environ.items() if not k.startswith("POLYMUX_")}
        env.update({
            "POLYMUX_KEYCHAIN_BACKEND": "file",
            "POLYMUX_PROVIDER_TEST_FILES": "1",
            "POLYMUX_VAULT_TEST_KEYS": root + "/keys",
            "POLYMUX_MODEL_URL": f"http://127.0.0.1:{mock.server_port}/v1",
            "POLYMUX_MODEL_KEY": "unused",
            "POLYMUX_MODEL": "isolated",
        })
        server = subprocess.Popen([server_bin, "serve", "--dev", "--octet-worker", worker, "--data", root + "/data", "--no-mdns",
                                   "--no-tunnel", "--listen", f"127.0.0.1:{port}", "--device-listen", "127.0.0.1:0"],
                                  env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        try:
            run(root + "/data", port, seconds)
        finally:
            server.terminate(); server.wait(10); mock.shutdown()


class socket_port:
    def __enter__(self):
        import socket
        self.s = socket.socket(); self.s.bind(("127.0.0.1", 0)); return self.s.getsockname()[1]
    def __exit__(self, *args): self.s.close()


def run(data, port, seconds):
    token_file = data + "/devices/local-token"
    for _ in range(300):
        if os.path.exists(token_file) and os.path.getsize(token_file): break
        time.sleep(0.1)
    headers = {"Authorization": "Bearer " + open(token_file).read().strip(), "Content-Type": "application/json"}
    local = threading.local()
    failures, counts, lock = [], {"sent": 0, "reads": 0, "events": 0}, threading.Lock()

    def request(method, path, body=None):
        for attempt in (0, 1):
            conn = getattr(local, "conn", None) or http.client.HTTPConnection("127.0.0.1", port, timeout=30)
            local.conn = conn
            try:
                conn.request(method, path, json.dumps(body) if body is not None else None, headers)
                reply = conn.getresponse()
                return reply.status, reply.read()
            except Exception:
                conn.close(); local.conn = None
                if attempt: raise

    def fail(message):
        with lock: failures.append(message)

    for _ in range(20):
        status, _body = request("POST", "/agents", {"name": "Bot", "role": "tester", "prompt": "You are a test bot."})
        if status >= 300: fail(f"create agent {status}")
    agents = [a["id"] for a in json.loads(request("GET", "/agents")[1])]
    if len(agents) < 20: fail("an agent just created is not listed")
    stop = time.time() + seconds

    def writer():
        while time.time() < stop:
            thread = random.choice(agents)
            sent = uuid.uuid4().hex
            try:
                status, _body = request("POST", f"/threads/{thread}/messages", {"id": sent, "text": "hello " + "x" * random.randint(10, 300), "attachmentIDs": []})
                if status != 202: fail(f"send {status}"); continue
                # Read-your-own: the message is listed as soon as the send returns.
                status, body = request("GET", f"/threads/{thread}/messages")
                if status != 200 or sent.encode() not in body: fail("a send is not visible to the read after it")
                with lock: counts["sent"] += 1
                time.sleep(0.2)
            except Exception as error:
                fail(f"writer {error!r}")

    def reader():
        while time.time() < stop:
            thread = random.choice(agents)
            for path in ("/sidebar", "/threads", f"/threads/{thread}/messages", f"/threads/{thread}/events"):
                try:
                    status, _body = request("GET", path)
                    if status != 200: fail(f"GET {path} {status}")
                    with lock: counts["reads"] += 1
                except Exception as error:
                    fail(f"reader {error!r}")

    def subscriber(path):
        while time.time() < stop:
            try:
                conn = http.client.HTTPConnection("127.0.0.1", port, timeout=3)
                conn.request("GET", path, headers=headers)
                reply = conn.getresponse()
                if reply.status != 200: fail(f"stream {path} {reply.status}"); return
                while time.time() < stop:
                    line = reply.fp.readline()
                    if not line: break
                    if line.startswith(b"data:"):
                        with lock: counts["events"] += 1
                conn.close()
            except TimeoutError:
                continue  # quiet between events: reconnect
            except Exception as error:
                if time.time() < stop: fail(f"stream {path} {error!r}")

    pool = [threading.Thread(target=writer) for _ in range(12)] + [threading.Thread(target=reader) for _ in range(6)]
    pool += [threading.Thread(target=subscriber, args=("/sidebar/stream",)) for _ in range(2)]
    pool += [threading.Thread(target=subscriber, args=(f"/threads/{agents[i]}/stream",)) for i in range(4)]
    for thread in pool: thread.daemon = True; thread.start()
    for thread in pool: thread.join()
    print(counts, f"failures={len(failures)}")
    for message in failures[:10]: print(" ", message)
    sys.exit(1 if failures or not counts["sent"] or not counts["events"] else 0)


if __name__ == "__main__":
    main()
