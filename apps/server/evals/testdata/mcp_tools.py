"""Fake MCP server for TestRustServeCodemode: stdio (default) or Streamable HTTP, with a log of what reached it.

usage: mcp_tools.py stdio LOG
       mcp_tools.py http LOG PORT_FILE
"""
import json
import os
import sys
import threading
import time

mode = sys.argv[1]
log_path = sys.argv[2]
lock = threading.Lock()
PNG = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg=="


def log(line):
    with lock:
        with open(log_path, "a") as handle:
            handle.write(line + "\n")


def schema(properties=None, required=None, **extra):
    out = {"type": "object", "properties": properties or {}}
    if required:
        out["required"] = required
    out.update(extra)
    return out


TOOLS = [
    {"name": "echo", "title": "Echo", "description": "Echoes the text back.", "inputSchema": schema({"text": {"type": "string", "description": "What to echo."}}, ["text"])},
    {"name": "sum", "description": "Adds two numbers.\nReturns a total.", "inputSchema": schema({
        "a": {"type": "number", "description": "first addend", "minimum": 0},
        "b": {"type": "integer", "default": 1, "maximum": 100},
        "mode": {"enum": ["fast", "slow"]},
        "tags": {"type": "array", "items": {"type": "string"}, "uniqueItems": True},
    }, ["a"])},
    {"name": "fail", "description": "Returns an error result.", "inputSchema": schema({"why": {"type": "string"}})},
    {"name": "rpcerror", "description": "Answers with a JSON-RPC error.", "inputSchema": schema()},
    {"name": "slow", "description": "Sleeps, then answers.", "inputSchema": schema({"ms": {"type": "number"}}, ["ms"])},
    {"name": "hang", "description": "Never answers.", "inputSchema": schema()},
    {"name": "pic", "description": "Returns an image.", "inputSchema": schema()},
    {"name": "big", "description": "Returns a lot of text.", "inputSchema": schema({"n": {"type": "integer"}})},
    {"name": "whoami", "description": "Reports the server process.", "inputSchema": schema()},
    {"name": "refs", "description": "A schema with references.", "inputSchema": {
        "type": "object", "properties": {"item": {"$ref": "#/$defs/item"}, "pick": {"oneOf": [{"type": "string"}, {"type": "null"}]}},
        "required": ["item"], "$defs": {"item": {"type": "object", "properties": {"id": {"type": "integer"}, "label": {"type": "string", "pattern": "^a"}}}}}},
    {"name": "rich", "description": "Many schema keywords.", "inputSchema": {
        "type": "object",
        "properties": {
            "when": {"type": "string", "format": "date-time"}, "day": {"type": "string", "format": "date"},
            "mail": {"type": "string", "format": "email"}, "ip": {"type": "string", "format": "ipv4"},
            "id": {"type": "string", "format": "uuid"}, "site": {"type": "string", "format": "uri"},
            "step": {"type": "number", "multipleOf": 0.5, "exclusiveMinimum": 0},
            "code": {"type": "string", "minLength": 2, "maxLength": 3},
            "pair": {"type": "array", "prefixItems": [{"type": "string"}, {"type": "integer"}], "items": False},
            "any": {"type": "array", "contains": {"type": "integer"}, "minContains": 2, "maxItems": 4},
            "shape": {"oneOf": [
                {"type": "object", "properties": {"kind": {"const": "circle"}, "r": {"type": "number"}}, "required": ["kind", "r"]},
                {"type": "object", "properties": {"kind": {"const": "square"}, "side": {"type": "number"}}, "required": ["kind", "side"]}]},
            "either": {"anyOf": [{"type": "integer", "minimum": 10}, {"type": "string", "pattern": "^x"}]},
            "plain": {"not": {"type": "null"}},
            "cond": {"if": {"properties": {"a": {"const": 1}}, "required": ["a"]}, "then": {"required": ["b"]}, "else": {"required": ["c"]}},
            "map": {"type": "object", "patternProperties": {"^n_": {"type": "integer"}}, "additionalProperties": False, "minProperties": 1, "propertyNames": {"maxLength": 5}},
            "dep": {"type": "object", "dependentRequired": {"a": ["b"]}},
            "ahead": {"type": "string", "pattern": "^(?!x)[a-z]+$"},
            "host": {"type": "string", "format": "hostname"}, "v6": {"type": "string", "format": "ipv6"},
            "link": {"type": "string", "format": "url"}, "rx": {"type": "string", "format": "regex"},
            "pick": {"enum": [1, 2, 3]}, "word": {"enum": ["a", "b"]}, "flag": {"const": True},
            "many": {"enum": list(range(25))},
        }}},
    {"name": "sibs", "description": "References with keywords beside them.", "inputSchema": {
        "type": "object", "properties": {
            "a": {"$ref": "#/$defs/n", "minimum": 5, "description": "beside"},
            "b": {"$ref": "#/$defs/s", "maxLength": 2},
            "c": {"$ref": "#/$defs/n", "type": "string"},
            "d": {"$ref": "#/$defs/missing", "title": "gone"}},
        "$defs": {"n": {"type": "integer"}, "s": {"type": "string"}}}},
    {"name": "uneval", "description": "Unevaluated properties and items.", "inputSchema": {
        "type": "object", "properties": {
            "p": {"type": "object", "properties": {"x": {"type": "integer"}}, "unevaluatedProperties": False},
            "q": {"allOf": [{"properties": {"k": {"type": "string"}}}], "unevaluatedProperties": {"type": "integer"}},
            "r": {"type": "array", "prefixItems": [{"type": "string"}], "unevaluatedItems": False},
            "s": {"anyOf": [{"properties": {"a": {}}}, {"properties": {"b": {}}}], "unevaluatedProperties": False},
            "t": {"$ref": "#/$defs/base", "properties": {"extra": {"type": "string"}}, "unevaluatedProperties": False},
            "u": {"if": {"properties": {"k": {"const": 1}}, "required": ["k"]}, "then": {"properties": {"k": {}, "z": {}}}, "unevaluatedProperties": False},
            "v": {"contains": {"type": "integer"}, "unevaluatedItems": False},
            "w": {"type": "array", "items": [{"type": "string"}], "unevaluatedItems": {"type": "integer"}}},
        "$defs": {"base": {"properties": {"id": {"type": "integer"}}}}}},
    {"name": "pat", "description": "Patterns with ECMAScript classes.", "inputSchema": {
        "type": "object", "properties": {
            "digits": {"type": "string", "pattern": "^\\d+$"}, "word": {"type": "string", "pattern": "^\\w+$"},
            "space": {"type": "string", "pattern": "^a\\sb$"}, "edge": {"type": "string", "pattern": "\\bfoo\\b"},
            "dot": {"type": "string", "pattern": "^a.b$"}, "notdigit": {"type": "string", "pattern": "^\\D+$"},
            "notword": {"type": "string", "pattern": "^\\W+$"}, "notspace": {"type": "string", "pattern": "^\\S+$"},
            "klass": {"type": "string", "pattern": "^[\\d\\s]+$"}, "fold": {"type": "string", "pattern": "^(?i:k)$"}}}},
    {"name": "cjk", "description": "東京タワーの高さを調べる 北京大学の学生 한국어 문장", "inputSchema": schema()},
    {"name": "thai", "description": "สวัสดีครับ ประเทศไทย ภาษาไทย ກາດາ ភាសាខ្មែរ မြန်မာဘာသာ", "inputSchema": schema()},
    {"name": "browser_open", "description": "A browser tool.", "inputSchema": schema()},
    {"name": "weird-name.v2", "description": "", "inputSchema": schema({"x": {"type": ["string", "null"]}})},
    {"name": "structured", "description": "Returns structured content only.", "inputSchema": schema(), "outputSchema": {"type": "object", "properties": {"n": {"type": "number"}}}},
]


def respond(request):
    """Returns the result of a request, an ("error", object) pair, or None for no answer."""
    method = request["method"]
    params = request.get("params") or {}
    if method == "initialize":
        log("initialize")
        return {"protocolVersion": "2025-06-18", "capabilities": {"tools": {}}, "serverInfo": {"name": "fake", "version": "1"}}
    if method == "tools/list":
        log("list")
        return {"tools": TOOLS}
    if method == "ping":
        return {}
    if method != "tools/call":
        return ("error", {"code": -32601, "message": "no such method " + method})
    name, args = params["name"], params.get("arguments")
    log("call " + name + " " + json.dumps(args, sort_keys=True))
    if name == "echo":
        return {"content": [{"type": "text", "text": "echo:" + str(args.get("text"))}]}
    if name == "sum":
        total = args["a"] + args.get("b", 1)
        return {"content": [{"type": "text", "text": "total " + str(total)}], "structuredContent": {"total": total}}
    if name == "fail":
        return {"content": [{"type": "text", "text": "it failed: " + str((args or {}).get("why"))}], "isError": True}
    if name == "rpcerror":
        return ("error", {"code": -32000, "message": "server blew up"})
    if name == "slow":
        time.sleep(args["ms"] / 1000)
        return {"content": [{"type": "text", "text": "slept " + str(args["ms"])}]}
    if name == "hang":
        threading.Event().wait()
    if name == "pic":
        return {"content": [{"type": "text", "text": "a picture"}, {"type": "image", "data": PNG, "mimeType": "image/png"}]}
    if name == "big":
        return {"content": [{"type": "text", "text": "x" * int((args or {}).get("n", 100))}]}
    if name == "whoami":
        return {"content": [{"type": "text", "text": "pid-stable " + str(os.getpid() > 0) + " home=" + os.environ.get("HOME", "")}]}
    if name == "structured":
        return {"structuredContent": {"n": 7}}
    return {"content": [{"type": "text", "text": "ok " + name}]}


def answer(request, send):
    result = respond(request)
    if result is None:
        return
    reply = {"jsonrpc": "2.0", "id": request["id"]}
    if isinstance(result, tuple):
        reply["error"] = result[1]
    else:
        reply["result"] = result
    send(reply)


if mode == "stdio":
    out_lock = threading.Lock()

    def send(reply):
        with out_lock:
            sys.stdout.write(json.dumps(reply) + "\n")
            sys.stdout.flush()

    for line in sys.stdin:
        request = json.loads(line)
        if "method" not in request:
            continue
        if "id" not in request:
            log("note " + request["method"] + " " + json.dumps(request.get("params"), sort_keys=True))
            continue
        threading.Thread(target=answer, args=(request, send), daemon=True).start()
else:
    from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

    class Handler(BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def log_message(self, *args):
            pass

        def do_POST(self):
            body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            log("http " + body["method"] + " session=" + str(self.headers.get("Mcp-Session-Id")) + " auth=" + str(self.headers.get("Authorization")))
            if "id" not in body:
                log("note " + body["method"] + " " + json.dumps(body.get("params"), sort_keys=True))
                self.send_response(202)
                self.send_header("Content-Length", "0")
                self.end_headers()
                return
            replies = []
            answer(body, replies.append)
            data = json.dumps(replies[0]).encode() if replies else b""
            sse = "sse" in self.path
            self.send_response(200)
            if body["method"] == "initialize":
                self.send_header("Mcp-Session-Id", "s-1")
            if sse:
                data = b"event: message\ndata: " + data + b"\n\n"
                self.send_header("Content-Type", "text/event-stream")
            else:
                self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)

        def do_DELETE(self):
            log("http delete session=" + str(self.headers.get("Mcp-Session-Id")))
            self.send_response(200)
            self.send_header("Content-Length", "0")
            self.end_headers()

        def do_GET(self):
            self.send_response(405)
            self.send_header("Content-Length", "0")
            self.end_headers()

    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    server.daemon_threads = True
    with open(sys.argv[3], "w") as handle:
        handle.write(str(server.server_address[1]))
    server.serve_forever()
