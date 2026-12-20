#!/usr/bin/env python3
"""Runs the Go and Rust builds of a first-party plugin side by side and diffs their answers.

Used once to check the Rust port against the Go original (the `golang` branch). It needs both
binaries built under the names `polymux-<plugin>`:

    python3 -I apps/rust/plugins/differential.py GO_BIN_DIR RUST_BIN_DIR FAKE_CUA [plugin ...]

FAKE_CUA is the `fake_cua` example from `cargo test -p polymux-computer-use`. Both builds get the
same environment, the same fake driver programs on PATH and the same requests; the script compares
status codes, selected headers, bodies (as JSON where they are JSON) and the commands each ran.
"""

import json
import os
import re
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import time

TOKEN = "diff-token"
failures = []
notes = []


def free_port():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def request(port, method, path, auth="ok", body=None, headers=None):
    head = f"{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n"
    if auth == "ok":
        head += f"Authorization: Bearer {TOKEN}\r\n"
    elif auth is not None:
        head += f"Authorization: {auth}\r\n"
    for key, value in (headers or {}).items():
        head += f"{key}: {value}\r\n"
    data = b"" if body is None else (body if isinstance(body, bytes) else body.encode())
    if body is not None:
        head += f"Content-Length: {len(data)}\r\n"
    s = socket.create_connection(("127.0.0.1", port), timeout=30)
    try:
        s.sendall(head.encode() + b"\r\n" + data)
    except OSError:
        pass
    raw = b""
    try:
        while chunk := s.recv(65536):
            raw += chunk
    except OSError:
        pass
    s.close()
    if b"\r\n\r\n" not in raw:
        return {"status": 0, "headers": {}, "body": raw}
    head, body = raw.split(b"\r\n\r\n", 1)
    lines = head.decode(errors="replace").split("\r\n")
    status = int(lines[0].split()[1])
    headers = {}
    for line in lines[1:]:
        key, _, value = line.partition(": ")
        headers[key.lower()] = value
    if "chunked" in headers.get("transfer-encoding", ""):
        out = b""
        while body:
            size, _, body = body.partition(b"\r\n")
            n = int(size, 16)
            if n == 0:
                break
            out += body[:n]
            body = body[n + 2:]
        body = out
    return {"status": status, "headers": headers, "body": body}


class Plugin:
    def __init__(self, binary, env, extra=None):
        self.port = free_port()
        self.data = tempfile.mkdtemp(prefix="diff-data-")
        full = {
            "PATH": env["PATH"], "HOME": env["HOME"], "TMPDIR": env["HOME"],
            "POLYMUX_PLUGIN_PORT": str(self.port), "POLYMUX_PLUGIN_TOKEN": TOKEN,
            "POLYMUX_PLUGIN_DATA": self.data, "POLYMUX_PLUGIN_ROOT": self.data,
        }
        full.update({k: v for k, v in env.items() if k not in full})
        full.update(extra or {})
        self.proc = subprocess.Popen([binary], env=full, stdin=subprocess.DEVNULL,
                                     stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)
        for _ in range(200):
            if self.proc.poll() is not None:
                return
            try:
                socket.create_connection(("127.0.0.1", self.port), timeout=0.2).close()
                return
            except OSError:
                time.sleep(0.02)

    def stop(self):
        if self.proc.poll() is None:
            self.proc.send_signal(signal.SIGTERM)
        try:
            self.proc.wait(10)
        except subprocess.TimeoutExpired:
            self.proc.kill()
            self.proc.wait()
        err = self.proc.stderr.read().decode(errors="replace")
        shutil.rmtree(self.data, ignore_errors=True)
        return self.proc.returncode, err


def normal(res):
    body = res["body"]
    kept = {k: v for k, v in res["headers"].items() if k in ("content-type", "allow", "x-content-type-options", "location")}
    text = body.decode(errors="replace")
    text = re.sub(r"pid-of-process \d+", "pid-of-process N", text)
    text = re.sub(r"polymux-[A-Z0-9]{26}", "polymux-SESSION", text)
    parsed = None
    if "json" in kept.get("content-type", ""):
        try:
            parsed = json.loads(text)
        except ValueError:
            pass
    return {"status": res["status"], "headers": kept, "body": parsed if parsed is not None else text, "raw": text}


def diff(label, go, rust):
    a, b = normal(go), normal(rust)
    same = {k: a[k] for k in ("status", "headers", "body")} == {k: b[k] for k in ("status", "headers", "body")}
    if not same:
        failures.append((label, a, b))
    elif a["raw"] != b["raw"]:
        notes.append((label, "same JSON, different bytes", a["raw"][:140], b["raw"][:140]))
    return same


def ask(go, rust, label, method, path, **kw):
    return diff(label, request(go.port, method, path, **kw), request(rust.port, method, path, **kw))


def both(factory, go_bin, rust_bin, env, extra=None):
    return Plugin(go_bin, env, extra), Plugin(rust_bin, env, extra)


COMMON = [
    ("health", "GET", "/health", {}),
    ("health head", "HEAD", "/health", {}),
    ("health post", "POST", "/health", {"body": "{}"}),
    ("health options", "OPTIONS", "/health", {}),
    ("health slash", "GET", "/health/", {}),
    ("unknown", "GET", "/nope", {}),
    ("root", "GET", "/", {}),
    ("no auth", "GET", "/health", {"auth": None}),
    ("wrong auth", "GET", "/health", {"auth": "Bearer wrong"}),
    ("empty bearer", "GET", "/health", {"auth": "Bearer "}),
    ("bare token", "GET", "/health", {"auth": TOKEN}),
    ("lowercase bearer", "GET", "/health", {"auth": f"bearer {TOKEN}"}),
    ("unauthorised unknown path", "GET", "/nope", {"auth": None}),
    ("unauthorised post", "POST", "/tools/x", {"auth": None, "body": "{}"}),
    ("unclean path", "GET", "//health", {}),
    ("dot path", "GET", "/a/../health", {}),
    ("dot to unknown", "GET", "/a/../nope", {}),
    ("trailing slashes", "GET", "/health//", {}),
    ("redirect head", "HEAD", "//health", {}),
    ("redirect post", "POST", "//tools/summary", {"body": "{}"}),
    ("redirect query", "GET", "/./health?x=1&y=%3C%22", {}),
    ("encoded literal", "GET", "/he%61lth", {}),
    ("encoded slash", "GET", "/health%2F", {}),
    ("encoded tool", "POST", "/tools/summ%61ry", {"body": "{}"}),
    ("tool slash", "POST", "/tools/summary/", {"body": "{}"}),
    ("tool nested", "POST", "/tools/a/b", {"body": "{}"}),
    ("tools root", "POST", "/tools/", {"body": "{}"}),
    ("transport post", "POST", "/transport", {"body": "{}"}),
]

BODIES = ["", "nope", "[]", "null", "{}", '{"chat":5}', '{"chat":"c","agent":"a"}', '{} trailing', '{"args":', "\"x\"", "1", "true"]


def tool_cases(prefix, names):
    out = []
    for name in names:
        for i, body in enumerate(BODIES):
            out.append((f"{prefix} {name} body{i}", "POST", f"/tools/{name}", {"body": body}))
        out.append((f"{prefix} {name} get", "GET", f"/tools/{name}", {}))
    return out


def run_cases(go, rust, cases):
    for label, method, path, kw in cases:
        ask(go, rust, label, method, path, **kw)


def script(path, text):
    with open(path, "w") as f:
        f.write(text)
    os.chmod(path, 0o755)


def base_env(work):
    home = os.path.join(work, "home")
    os.makedirs(home, exist_ok=True)
    return {"PATH": os.path.join(work, "bin") + ":/usr/bin:/bin", "HOME": home}


def startup_cases(binary_go, binary_rust, env, label):
    """Both builds refuse the same bad starts with the same exit code and error text."""
    cases = {
        "no env": {"POLYMUX_PLUGIN_PORT": "", "POLYMUX_PLUGIN_TOKEN": ""},
        "no token": {"POLYMUX_PLUGIN_TOKEN": ""},
        "bad port": {"POLYMUX_PLUGIN_PORT": "abc"},
        "big port": {"POLYMUX_PLUGIN_PORT": "99999"},
        "colon port": {"POLYMUX_PLUGIN_PORT": "1:2"},
        "negative port": {"POLYMUX_PLUGIN_PORT": "-1"},
    }
    for name, override in cases.items():
        results = []
        for binary in (binary_go, binary_rust):
            full = dict(env, POLYMUX_PLUGIN_PORT=str(free_port()), POLYMUX_PLUGIN_TOKEN=TOKEN, POLYMUX_PLUGIN_DATA=env["HOME"])
            full.update(override)
            try:
                p = subprocess.run([binary], env=full, capture_output=True, timeout=10, stdin=subprocess.DEVNULL)
                err = re.sub(r"time=\S+ ", "", p.stderr.decode())
                results.append((p.returncode, err))
            except subprocess.TimeoutExpired:
                results.append(("timeout", ""))
        if results[0] != results[1]:
            failures.append((f"{label} start: {name}", results[0], results[1]))
    # A port that is already taken.
    with socket.socket() as taken:
        taken.bind(("127.0.0.1", 0))
        taken.listen()
        port = str(taken.getsockname()[1])
        results = []
        for binary in (binary_go, binary_rust):
            full = dict(env, POLYMUX_PLUGIN_PORT=port, POLYMUX_PLUGIN_TOKEN=TOKEN)
            p = subprocess.run([binary], env=full, capture_output=True, timeout=10, stdin=subprocess.DEVNULL)
            results.append((p.returncode, re.sub(r"time=\S+ ", "", p.stderr.decode())))
        if results[0] != results[1]:
            failures.append((f"{label} start: port in use", results[0], results[1]))


def computer_use(go_dir, rust_dir, fake_cua, work):
    env = base_env(work)
    driver = os.path.join(work, "bin", "cua-driver-wrap")
    script(driver, f'#!/bin/sh\nexec "{fake_cua}" "$@"\n')
    desktop = os.path.join(work, "bin", "agent-desktop")
    script(desktop, """#!/bin/sh
printf '%s\\n' "$*" >> "$FAKE_LOG"
cat >> "$FAKE_LOG.stdin"
case "$*" in
  screenshot*) printf '%s' '{"ok":true,"data":{"data":"aGk="}}' ;;
  click*) printf '%s' '{"ok":false,"error":{"code":"STALE_REF","message":"take a new snapshot"}}' ;;
  list-apps*) printf '%s' '{"ok":true,"data":[{"name":"Finder","pid":1}, {"name":"Notes","pid":2}]}' ;;
  launch*) printf '%s' '{"ok":true,"data":null}' ;;
  find*) printf 'not json' ;;
  *) printf '%s' '{"ok":true,"data":{"done":true}}' ;;
esac
""")
    go_bin, rust_bin = f"{go_dir}/polymux-computer-use", f"{rust_dir}/polymux-computer-use"
    startup_cases(go_bin, rust_bin, env, "computer-use")
    unknown = []
    for binary in (go_bin, rust_bin):
        p = subprocess.run([binary], env=dict(env, POLYMUX_COMPUTER_DRIVER="nope", POLYMUX_PLUGIN_PORT="1", POLYMUX_PLUGIN_TOKEN="t"),
                           capture_output=True, timeout=10)
        unknown.append((p.returncode, re.sub(r"time=\S+ ", "", p.stderr.decode())))
    if unknown[0] != unknown[1]:
        failures.append(("computer-use unknown driver", unknown[0], unknown[1]))

    cua_env = dict(env, POLYMUX_CUA_DRIVER=driver, POLYMUX_CUA_EMBEDDED="0")
    go, rust = Plugin(go_bin, cua_env), Plugin(rust_bin, cua_env)
    cases = COMMON + tool_cases("cu", ["describe", "call", "other"])
    cases += [("gate " + label, "POST", "/gate", {"body": body}) for label, body in [
        ("empty", ""), ("bad", "nope"), ("tool type", '{"tool":5}'), ("answer type", '{"answer":5}'), ("null", "null"),
        ("other tool", '{"tool":"x"}'),
        ("call no args", '{"tool":"computer_use__call"}'),
        ("call null args", '{"tool":"computer_use__call","args":null}'),
        ("call string args", '{"tool":"computer_use__call","args":"x"}'),
        ("call array args", '{"tool":"computer_use__call","args":[1]}'),
        ("call args wrong type", '{"tool":"computer_use__call","args":{"tool":"click","args":"x"}}'),
        ("call tool number", '{"tool":"computer_use__call","args":{"tool":5,"args":{}}}'),
        ("click ask", '{"tool":"computer_use__call","args":{"tool":"click","args":{"pid":7,"window_id":1}}}'),
        ("click float", '{"tool":"computer_use__call","args":{"tool":"click","args":{"pid":7.0,"window_id":1}}}'),
        ("click once", '{"tool":"computer_use__call","answer":"computer_use_once","args":{"tool":"click","args":{"pid":7,"window_id":1}}}'),
        ("click deny", '{"tool":"computer_use__call","answer":"deny","args":{"tool":"click","args":{"pid":7,"window_id":1}}}'),
        ("click other answer", '{"tool":"computer_use__call","answer":"x","args":{"tool":"click","args":{"pid":7,"window_id":1}}}'),
        ("click no pid", '{"tool":"computer_use__call","args":{"tool":"click","args":{}}}'),
        ("click html", '{"tool":"computer_use__call","args":{"tool":"type_text","args":{"pid":7,"window_id":1,"text":"<b>&amp; \\u2028 é"}}}'),
        ("click big", '{"tool":"computer_use__call","args":{"tool":"type_text","args":{"pid":7,"window_id":1,"text":"' + "x" * 4000 + '"}}}'),
        ("click extra arg", '{"tool":"computer_use__call","args":{"tool":"click","args":{"pid":7,"window_id":1,"zzz":1}}}'),
        ("read", '{"tool":"computer_use__call","args":{"tool":"get_window_state","args":{"pid":7,"window_id":1}}}'),
        ("unknown driver tool", '{"tool":"computer_use__call","args":{"tool":"set_config","args":{}}}'),
        ("case-insens keys", '{"Tool":"computer_use__call","Args":{"TOOL":"click","ARGS":{"pid":7,"window_id":1}}}'),
        ("browser launch", '{"tool":"computer_use__call","args":{"tool":"browser_prepare","args":{"allow_launch":true}}}'),
        ("browser nav bad", '{"tool":"computer_use__call","args":{"tool":"browser_navigate","args":{"tab_id":"t","target_id":"g","url":"file:///x"}}}'),
        ("browser nav ok", '{"tool":"computer_use__call","args":{"tool":"browser_navigate","args":{"tab_id":"t","target_id":"g","url":"https://example.com/a?b=c#d"}}}'),
        ("browser nav creds", '{"tool":"computer_use__call","args":{"tool":"browser_navigate","args":{"tab_id":"t","target_id":"g","url":"https://u:p@example.com"}}}'),
    ]]
    run_cases(go, rust, cases)
    tool_calls = [
        ("describe all", "describe", "{}"), ("describe none", "describe", "null"), ("describe string", "describe", '"x"'),
        ("describe one", "describe", '{"tool":"get_window_state"}'), ("describe hidden", "describe", '{"tool":"set_config"}'),
        ("describe list_apps", "describe", '{"tool":"list_apps"}'), ("describe type", "describe", '{"tool":5}'),
        ("describe case", "describe", '{"TOOL":"get_window_state"}'),
        ("call picture", "call", '{"tool":"get_window_state","args":{"pid":7,"window_id":1}}'),
        ("call float pid", "call", '{"tool":"get_window_state","args":{"pid":7.0,"window_id":1}}'),
        ("call missing", "call", "{}"), ("call null", "call", "null"), ("call args null", "call", '{"tool":"get_window_state","args":null}'),
        ("call args string", "call", '{"tool":"get_window_state","args":"x"}'), ("call tool number", "call", '{"tool":5}'),
        ("call refused", "call", '{"tool":"set_config","args":{}}'),
        ("call extra arg", "call", '{"tool":"get_window_state","args":{"pid":7,"window_id":1,"zzz":1}}'),
        ("call no pid", "call", '{"tool":"get_window_state","args":{"pid":7}}'),
        ("call bad pid", "call", '{"tool":"get_window_state","args":{"pid":-1,"window_id":1}}'),
        ("call big pid", "call", '{"tool":"get_window_state","args":{"pid":4294967296,"window_id":1}}'),
        ("call list_apps", "call", '{"tool":"list_apps"}'),
        ("call unknown on driver", "call", '{"tool":"click","args":{"pid":7,"window_id":1}}'),
        ("call long action", "call", '{"tool":"type_text","args":{"pid":7,"window_id":1,"text":"' + "x" * 4000 + '"}}'),
        ("call browser prepare", "call", '{"tool":"browser_prepare","args":{"allow_launch":true}}'),
        ("call browser bad", "call", '{"tool":"browser_prepare","args":{"allow_launch":true,"pid":7}}'),
        ("call crash", "call", '{"tool":"get_window_state","args":{"pid":99,"window_id":1}}'),
        ("call after crash", "call", '{"tool":"get_window_state","args":{"pid":8,"window_id":1}}'),
        ("describe after crash", "describe", "{}"),
    ]
    for label, name, args in tool_calls:
        body = '{"chat":"c","agent":"a","args":' + args + "}"
        ask(go, rust, f"cu tool {label}", "POST", f"/tools/{name}", body=body)
    ask(go, rust, "cu tool no args key", "POST", "/tools/call", body='{"chat":"c"}')
    ask(go, rust, "cu tool no args describe", "POST", "/tools/describe", body='{"chat":"c"}')
    big = '{"args":{"tool":"list_apps","pad":"' + "x" * (1 << 20) + '"}}'
    ask(go, rust, "cu big body", "POST", "/tools/call", body=big)
    small_first = '{"args":{"tool":"list_apps"}}' + " " * (1 << 20)
    ask(go, rust, "cu big trailing body", "POST", "/tools/call", body=small_first)
    codes = (go.stop(), rust.stop())
    if codes[0][0] != codes[1][0]:
        failures.append(("computer-use exit on SIGTERM", codes[0], codes[1]))

    # agent-desktop driver
    logs = {}
    for kind, binary in (("go", go_bin), ("rust", rust_bin)):
        log = os.path.join(work, f"desktop-{kind}.log")
        for suffix in ("", ".stdin"):
            open(log + suffix, "w").close()
        logs[kind] = log
    go = Plugin(go_bin, dict(env, POLYMUX_COMPUTER_DRIVER="agent-desktop", FAKE_LOG=logs["go"]))
    rust = Plugin(rust_bin, dict(env, POLYMUX_COMPUTER_DRIVER="agent-desktop", FAKE_LOG=logs["rust"]))
    desktop_calls = [
        ("describe", "describe", "{}"), ("describe one", "describe", '{"tool":"snapshot"}'), ("describe scroll", "describe", '{"tool":"scroll"}'),
        ("list", "call", '{"tool":"list_apps"}'), ("list app", "call", '{"tool":"list_apps","args":{"app":"Finder"}}'),
        ("shot", "call", '{"tool":"screenshot","args":{"app":"Finder"}}'),
        ("click stale", "call", '{"tool":"click","args":{"ref":"@s1:e2"}}'), ("click bad ref", "call", '{"tool":"click","args":{"ref":"e2"}}'),
        ("launch", "call", '{"tool":"launch","args":{"app":"Notes"}}'), ("launch dash", "call", '{"tool":"launch","args":{"app":"--help"}}'),
        ("find garbage", "call", '{"tool":"find","args":{"app":"Notes","role":"button"}}'),
        ("type", "call", '{"tool":"type","args":{"ref":"@s1:e2","text":"--headed secret"}}'),
        ("set value", "call", '{"tool":"set_value","args":{"ref":"@s1:e2","value":"v"}}'),
        ("press", "call", '{"tool":"press","args":{"combo":"cmd+c","app":"Notes","window_id":"w-12"}}'),
        ("scroll", "call", '{"tool":"scroll","args":{"ref":"@s1:e2","direction":"down","amount":3}}'),
        ("scroll float", "call", '{"tool":"scroll","args":{"ref":"@s1:e2","amount":3.0}}'),
        ("scroll bad", "call", '{"tool":"scroll","args":{"ref":"@s1:e2","amount":3.5}}'),
        ("snapshot", "call", '{"tool":"snapshot","args":{"app":"Finder","skeleton":true,"root":"@s1:e2"}}'),
        ("select", "call", '{"tool":"select","args":{"ref":"@s1:e2","value":"opt"}}'),
        ("get", "call", '{"tool":"get","args":{"ref":"@s1:e2","property":"text"}}'),
        ("toggle", "call", '{"tool":"toggle","args":{"ref":"@s1:e2"}}'),
        ("long value", "call", '{"tool":"set_value","args":{"ref":"@s1:e2","value":"' + "x" * 10001 + '"}}'),
        ("window bad", "call", '{"tool":"snapshot","args":{"window_id":"x"}}'),
    ]
    for label, name, args in desktop_calls:
        ask(go, rust, f"desktop {label}", "POST", f"/tools/{name}", body='{"args":' + args + "}")
    ask(go, rust, "desktop gate click", "POST", "/gate", body='{"tool":"computer_use__call","args":{"tool":"click","args":{"ref":"@s1:e2"}}}')
    ask(go, rust, "desktop gate read", "POST", "/gate", body='{"tool":"computer_use__call","args":{"tool":"snapshot","args":{"app":"x"}}}')
    go.stop(), rust.stop()
    def tidy(path):
        text = open(path).read()
        return re.sub(r"polymux-[A-Z0-9]{26}", "polymux-SESSION", text)
    for suffix in ("", ".stdin"):
        if tidy(logs["go"] + suffix) != tidy(logs["rust"] + suffix):
            failures.append((f"agent-desktop command log{suffix or ''}", tidy(logs["go"] + suffix), tidy(logs["rust"] + suffix)))

    # A driver that isn't there.
    missing = dict(env, POLYMUX_CUA_DRIVER="/nonexistent/cua-driver", POLYMUX_CUA_EMBEDDED="0")
    go, rust = Plugin(go_bin, missing), Plugin(rust_bin, missing)
    for label, name, args in [("describe", "describe", "{}"), ("call", "call", '{"tool":"list_apps"}')]:
        ask(go, rust, f"missing driver {label}", "POST", f"/tools/{name}", body='{"args":' + args + "}")
    go.stop(), rust.stop()

    # Embedded mode against the fake daemon.
    embedded = dict(env, POLYMUX_CUA_DRIVER=driver)
    go, rust = Plugin(go_bin, embedded), Plugin(rust_bin, embedded)
    ask(go, rust, "embedded describe", "POST", "/tools/describe", body='{"args":{}}')
    ask(go, rust, "embedded call", "POST", "/tools/call", body='{"args":{"tool":"get_window_state","args":{"pid":7,"window_id":1}}}')
    leftovers = []
    for p in (go, rust):
        p.stop()
    tmp = env["HOME"]
    leftovers = [name for name in os.listdir(tmp) if name.startswith("polymux-cua-")]
    if leftovers:
        failures.append(("embedded leaves socket folders", leftovers, []))


def context(go_dir, rust_dir, work):
    env = base_env(work)
    bin_dir = os.path.join(work, "bin")
    state = '{"active":{"app_id":"net.imput.helium","pid":10,"window_id":"200"},"default_browser":"net.imput.helium","apps":{"a":{"name":"Helium","app_id":"net.imput.helium","pid":10},"b":{"name":"Notes","app_id":"com.apple.Notes","pid":20},"c":{"name":"safari","app_id":"com.apple.Safari","pid":30}},"surfaces":[{"window_id":"200","title":"Docs\\u200b \\u00a0é\\ue000","onscreen":true,"app_id":"net.imput.helium","pid":10},{"window_id":"300","title":"Shopping","onscreen":false,"app_id":"com.apple.Notes","pid":20}],"_warnings":["front window frame matched several windows","second"]}'
    tabs = '{"warnings":["w1"],"windows":[{"window_id":"1","tabs":[{"title":"Polymux docs","url":"https://polymux.com/docs","tab_id":"5","selected":true},{"title":"' + "L" * 120 + '","url":"https://mail.example.com/' + "p" * 200 + '","tab_id":"6","selected":false},{"title":"No id","url":"https://x"}]}]}'
    script(os.path.join(bin_dir, "osascript"), f"#!/bin/sh\nif [ $# -eq 4 ]; then cat <<'EOF'\n{state}\nEOF\nelif [ \"$5\" = com.apple.Safari ]; then echo garbage; else cat <<'EOF'\n{tabs}\nEOF\nfi\n")
    script(os.path.join(bin_dir, "ioreg"), '#!/bin/sh\necho \'    | |   "HIDIdleTime" = 42999999999\'\n')
    script(os.path.join(bin_dir, "route"), "#!/bin/sh\nprintf '   route to: default\\n  interface: en1\\n'\n")
    script(os.path.join(bin_dir, "ipconfig"), "#!/bin/sh\necho 172.20.10.4\n")
    script(os.path.join(bin_dir, "tailscale"), """#!/bin/sh
cat <<'EOF'
{"Self":{"HostName":"mini","OS":"macOS","TailscaleIPs":["100.1.1.1"]},"Peer":{"zk":{"HostName":"phone","OS":"iOS","Online":true,"TailscaleIPs":["100.2.2.2"]},"ak":{"HostName":"old","OS":"linux","Online":false,"TailscaleIPs":[]}}}
EOF
""")
    script(os.path.join(bin_dir, "system_profiler"), """#!/bin/sh
case "$*" in
*SPAirPort*) cat <<'EOF'
{"SPAirPortDataType":[{"spairport_airport_interfaces":[{"_name":"awdl0"},{"spairport_current_network_information":{"_name":"Home WiFi"}}]}]}
EOF
;;
*) cat <<'EOF'
{"SPBluetoothDataType":[{"device_connected":[{"AirPods":{"device_minorType":"Headphones","device_rssi":"-50","device_batteryLevelMain":"80%"}}],"device_not_connected":[{"Keyboard":{"device_minorType":"Keyboard","device_rssi":-60}},{"Mouse":{"device_minorType":"Mouse"}}]}],"SPDisplaysDataType":[{"spdisplays_ndrvs":[{"_name":"Studio Display","_spdisplays_resolution":"5120 x 2880"}]},{"spdisplays_ndrvs":[{"_name":"Second","_spdisplays_resolution":"1920 x 1080"}]}]}
EOF
;;
esac
""")
    script(os.path.join(bin_dir, "cua-driver"), """#!/bin/sh
case "$2" in
list_windows) cat <<'EOF'
{"windows":[{"app_name":"Helium","pid":10,"window_id":200,"is_on_screen":true,"layer":0,"z_index":5},{"app_name":"SecurityAgent","pid":30,"window_id":400,"is_on_screen":true,"layer":0,"z_index":9},{"app_name":"Notes","pid":20,"window_id":300,"is_on_screen":true,"layer":0,"z_index":2},{"app_name":"Menu","pid":1,"window_id":5,"is_on_screen":true,"layer":25,"z_index":99}]}
EOF
;;
verify_state) case "$3" in
*'"pid":10'*) echo '{"predicates":[{"index":0,"status":"satisfied"},{"index":1,"status":"unsatisfied","observed_json":"[]"}]}' ;;
*'"pid":20'*) echo '{"predicates":[{"index":0,"status":"unsatisfied","observed_json":""}]}' ;;
*) echo '{"predicates":[{"index":0,"status":"unsatisfied","observed_json":"[]"}]}' ;;
esac ;;
esac
""")
    go_bin, rust_bin = f"{go_dir}/polymux-context", f"{rust_dir}/polymux-context"
    startup_cases(go_bin, rust_bin, env, "context")
    go, rust = Plugin(go_bin, env), Plugin(rust_bin, env)
    cases = COMMON
    names = ["summary", "apps", "windows", "tabs", "dialogs", "devices", "network", "nope"]
    for name in names:
        for label, args in [("none", None), ("empty", "{}"), ("app", '{"app":"notes"}'), ("app helium", '{"app":"HELIUM"}'),
                            ("query", '{"query":"mail"}'), ("query none", '{"query":"zzz"}'), ("installed", '{"installed":true}'),
                            ("wrong types", '{"app":5,"query":6,"installed":"yes"}'), ("array args", "[1]"), ("null args", "null")]:
            body = '{"chat":"c","agent":"a"}' if args is None else '{"chat":"c","args":' + args + "}"
            cases.append((f"ctx {name} {label}", "POST", f"/tools/{name}", {"body": body}))
        cases.append((f"ctx {name} get", "GET", f"/tools/{name}", {}))
    cases += tool_cases("ctx", ["summary"])
    run_cases(go, rust, cases)
    go.stop(), rust.stop()
    # Without cua-driver the dialog check is unavailable.
    bare = dict(env, PATH=os.path.join(work, "bin2") + ":/usr/bin:/bin")
    os.makedirs(os.path.join(work, "bin2"), exist_ok=True)
    for name in os.listdir(bin_dir):
        if name != "cua-driver":
            shutil.copy(os.path.join(bin_dir, name), os.path.join(work, "bin2", name))
    go, rust = Plugin(go_bin, bare), Plugin(rust_bin, bare)
    for name in ("summary", "dialogs"):
        ask(go, rust, f"ctx no driver {name}", "POST", f"/tools/{name}", body='{"args":{}}')
    go.stop(), rust.stop()


TS_RUNNING = '{"BackendState":"Running","Self":{"DNSName":"mini.tail1234.ts.net."}}'


def transport(go_dir, rust_dir, work, which):
    env = base_env(work)
    go_bin, rust_bin = f"{go_dir}/polymux-{which}", f"{rust_dir}/polymux-{which}"
    startup_cases(go_bin, rust_bin, dict(env, POLYMUX_PUBLISH_API="127.0.0.1:7341", POLYMUX_PUBLISH_DEVICE="127.0.0.1:7339"), which)
    scenarios = []
    if which == "tailscale":
        for name, status in [("running", TS_RUNNING), ("signed out", '{"BackendState":"NeedsLogin"}'), ("stopped", '{"BackendState":"Stopped"}'),
                             ("garbage", "not json"), ("no name", '{"BackendState":"Running","Self":{"DNSName":""}}'),
                             ("no self", '{"BackendState":"Running"}'), ("empty", ""), ("array", "[]"), ("null", "null")]:
            scenarios.append((name, {"status": status}, {}))
        scenarios.append(("serve fails", {"status": TS_RUNNING, "fail": "1"}, {}))
        scenarios.append(("port 443", {"status": TS_RUNNING}, {"settings": '{"https-port":"443","device-port":"9000"}'}))
        scenarios.append(("bad ports", {"status": TS_RUNNING}, {"settings": '{"https-port":"0","device-port":"70000"}'}))
        scenarios.append(("plus port", {"status": TS_RUNNING}, {"settings": '{"https-port":"+8444","device-port":" 7000"}'}))
        scenarios.append(("typed port", {"status": TS_RUNNING}, {"settings": '{"https-port":9443}'}))
        scenarios.append(("broken settings", {"status": TS_RUNNING}, {"settings": "not json"}))
        scenarios.append(("missing cli", {"status": TS_RUNNING}, {"cli": "/nonexistent/tailscale"}))
        scenarios.append(("cli not on path", {"status": TS_RUNNING}, {"cli": "nonexistent-tailscale"}))
        scenarios.append(("cli not executable", {"status": TS_RUNNING}, {"cli": "/etc/hosts"}))
    else:
        url = "https://polymux.abcdefghijkl.opentunnel.xyz"
        for name, out in [("url", f"Added route\n{url}\n"), ("url dot", f"see ({url}).\n"), ("no url", "Creating tunnel...\n"), ("empty", ""),
                          ("two urls", f"https://a.example, https://b.example.\n"), ("bare https", "https://\n")]:
            scenarios.append((name, {"out": out}, {}))
        scenarios.append(("fails", {"out": "", "fail": "1"}, {}))
        scenarios.append(("fails long", {"out": "", "fail": "1", "errtext": "Error: " + "e" * 300}, {}))
        scenarios.append(("fails silent", {"out": "", "fail": "1", "errtext": ""}, {}))
        scenarios.append(("settings", {"out": url}, {"settings": '{"profile":"work","route":"api","server":" https://tunnel.example ","ca-cert":"/tmp/ca.pem"}'}))
        scenarios.append(("bad names", {"out": url}, {"settings": '{"profile":"Work","route":"../x","server":"s"}'}))
        scenarios.append(("at route", {"out": url}, {"settings": '{"route":"@"}'}))
        scenarios.append(("long name", {"out": url}, {"settings": '{"profile":"' + "a" * 63 + '","route":"' + "a" * 64 + '"}'}))
        scenarios.append(("typed", {"out": url}, {"settings": '{"profile":5}'}))
        scenarios.append(("missing cli", {"out": url}, {"cli": "/nonexistent/opentunnel"}))
        scenarios.append(("no cli", {"out": url}, {"cli": "", "nocli": "1"}))
    for name, fake, extra in scenarios:
        results = []
        for kind, binary in (("go", go_bin), ("rust", rust_bin)):
            d = tempfile.mkdtemp(prefix=f"diff-{which}-{kind}-")
            log = os.path.join(d, "log")
            cli = os.path.join(d, which)
            if which == "tailscale":
                script(cli, f"""#!/bin/sh
echo "$@" >> {log}
case "$1" in
status) cat {d}/status ;;
serve) if [ -f {d}/fail ]; then echo 'Serve is not enabled on your tailnet.' >&2; echo 'Visit https://login.tailscale.com' >&2; exit 1; fi ;;
esac
""")
                open(os.path.join(d, "status"), "w").write(fake["status"])
            else:
                errtext = fake.get("errtext", "Error: no such host")
                script(cli, f"""#!/bin/sh
echo "$@" >> {log}
if [ -f {d}/fail ]; then printf '%s\\n' '{errtext}' >&2; exit 1; fi
cat {d}/out
""")
                open(os.path.join(d, "out"), "w").write(fake.get("out", ""))
            if "fail" in fake:
                open(os.path.join(d, "fail"), "w").close()
            settings = os.path.join(d, "settings.json")
            if "settings" in extra:
                open(settings, "w").write(extra["settings"])
            e = dict(env, POLYMUX_PUBLISH_API="127.0.0.1:7341", POLYMUX_PUBLISH_DEVICE="127.0.0.1:7339",
                     POLYMUX_PLUGIN_SETTINGS=settings)
            cli_value = extra.get("cli", cli)
            if which == "tailscale":
                e["POLYMUX_TAILSCALE_CLI"] = cli_value
            elif "nocli" not in fake:
                e["POLYMUX_OPENTUNNEL_CLI"] = cli_value
            else:
                e["POLYMUX_OPENTUNNEL_CLI"] = ""
            plugin = Plugin(binary, e)
            seen = None
            for _ in range(150):
                res = request(plugin.port, "GET", "/transport")
                body = res["body"].decode()
                if '"starting"' not in body or "Waiting" in body:
                    seen = (res["status"], res["headers"].get("content-type"), body)
                    if '"starting"' not in body or "Waiting" in body:
                        break
                time.sleep(0.04)
            time.sleep(0.2)
            seen = (seen, request(plugin.port, "GET", "/transport")["body"].decode())
            code, err = plugin.stop()
            calls = open(log).read() if os.path.exists(log) else ""
            err = re.sub(r"time=\S+ ", "", err)
            results.append((seen, code, calls.replace(d, "D"), err.replace(d, "D")))
            shutil.rmtree(d, ignore_errors=True)
        if results[0] != results[1]:
            failures.append((f"{which} scenario {name}", results[0], results[1]))
    # Plugin stays up and keeps /health working while the CLI is slow to answer, and stops on SIGTERM.


def main():
    go_dir, rust_dir, fake_cua = sys.argv[1:4]
    only = sys.argv[4:] or ["computer-use", "context", "opentunnel", "tailscale"]
    work = tempfile.mkdtemp(prefix="plugin-diff-")
    os.makedirs(os.path.join(work, "bin"))
    try:
        if "computer-use" in only:
            computer_use(go_dir, rust_dir, fake_cua, work)
        if "context" in only:
            context(go_dir, rust_dir, work)
        for which in ("opentunnel", "tailscale"):
            if which in only:
                transport(go_dir, rust_dir, work, which)
    finally:
        shutil.rmtree(work, ignore_errors=True)
    print(f"{len(failures)} differences, {len(notes)} byte-level notes")
    for label, a, b in failures:
        print(f"\nDIFF {label}\n  go:   {a!r:.600}\n  rust: {b!r:.600}")
    for label, kind, a, b in notes[:15]:
        print(f"\nNOTE {label}: {kind}\n  go:   {a!r}\n  rust: {b!r}")
    sys.exit(1 if failures else 0)


main()
