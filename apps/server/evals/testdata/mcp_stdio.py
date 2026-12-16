"""Line-framed stdio MCP server for TestRustServeMCP; argv[1] picks the behaviour."""
import json
import sys

mode = sys.argv[1] if len(sys.argv) > 1 else "ok"


def tool(name):
    return {"name": name, "inputSchema": {"type": "object"}}


for line in sys.stdin:
    request = json.loads(line)
    if "id" not in request or "method" not in request:
        continue
    reply = {"jsonrpc": "2.0", "id": request["id"]}
    method = request["method"]
    if method == "initialize" and mode != "init-error":
        reply["result"] = {
            "protocolVersion": "1999-01-01" if mode == "bad-version" else "2025-06-18",
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "fixture", "version": "1"},
        }
    elif method == "tools/list" and mode != "tools-error":
        cursor = request.get("params", {}).get("cursor")
        if mode in ("page", "paged") and not cursor:
            reply["result"] = {"tools": [tool("first"), tool("browser_open")], "nextCursor": "two"}
        else:
            reply["result"] = {"tools": [tool("second")]}
    else:
        reply["error"] = {"code": -32603, "message": "fixture refusal"}
    print(json.dumps(reply), flush=True)
