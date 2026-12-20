"""Loopback-only model for the two private-card flows. The server executes the real tools."""

from http.server import BaseHTTPRequestHandler, HTTPServer
import json
from pathlib import Path
import sys


def reply(messages, tools):
    calls = [call["id"] for message in messages for call in message.get("tool_calls") or []]
    if "card" in calls:
        return None
    prompt = " ".join(str(message["content"]) for message in messages if message["role"] == "user")
    fixture = str(Path(__file__).resolve().parent / "fixtures/vault-kdbx.kdbx")
    if "Call vault_manage with operation add" in prompt:
        name = "vault_manage"
        args = {"operation": "add", "kind": "login", "title": "Private check", "url": "https://example.com"}
    elif "Call vault_import now" in prompt and fixture in prompt:
        name, args = "vault_import", {"path": fixture}
    else:
        return None
    if name in tools:
        return name, args
    if "tool_search" in tools and "lookup" not in calls:
        return "tool_search", {"query": name}
    return None


class Model(BaseHTTPRequestHandler):
    def do_POST(self):
        length = int(self.headers.get("Content-Length", 0))
        if self.path != "/v1/chat/completions" or not 0 < length <= 2 << 20:
            return self.send_error(400)
        body = json.loads(self.rfile.read(length))
        if body.get("model") != "isolated" or not body.get("stream"):
            return self.send_error(400)
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()

        def emit(delta, finish=None):
            chunk = {"id": "fixture", "object": "chat.completion.chunk", "created": 0, "model": "isolated",
                     "choices": [{"index": 0, "delta": delta, "finish_reason": finish}]}
            self.wfile.write(("data: " + json.dumps(chunk) + "\n\n").encode())

        emit({"role": "assistant"})
        tools = {tool["function"]["name"] for tool in body.get("tools", [])}
        call = reply(body["messages"], tools)
        if call:
            name, args = call
            identifier = "lookup" if name == "tool_search" else "card"
            self.log_message("tool %s", name)
            emit({"tool_calls": [{"index": 0, "id": identifier, "type": "function",
                                  "function": {"name": name, "arguments": ""}}]})
            emit({"tool_calls": [{"index": 0, "function": {"arguments": json.dumps(args)}}]})
            emit({}, "tool_calls")
        else:
            emit({"content": "Done."})
            emit({}, "stop")
        self.wfile.write(b"data: [DONE]\n\n")


if __name__ == "__main__":
    with HTTPServer(("127.0.0.1", 0), Model) as server:
        Path(sys.argv[1]).write_text(str(server.server_port))
        server.serve_forever()
