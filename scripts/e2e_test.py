"""Exercise the E2E runner's lifecycle with fake OS and driver calls, without a desktop."""

import contextlib
import io
import json
import os
from pathlib import Path
import plistlib
import runpy
import shutil
import signal
import subprocess
import socket
import tempfile
import threading
import unittest
from unittest.mock import patch

SCRIPT = Path(__file__).with_name("run-e2e.sh").read_text().split("python3 - <<'PY'\n", 1)[1].split("\nPY\n", 1)[0]


class AdapterTests(unittest.TestCase):
    def test_model_only_issues_requested_fixture_tools_once(self):
        root = Path(__file__).resolve().parents[1] / "e2e"
        reply = runpy.run_path(str(root / "vault-model.py"))["reply"]
        path = str(root / "fixtures/vault-kdbx.kdbx")
        user = lambda text: {"role": "user", "content": text}
        tools = {"vault_import", "vault_manage", "tool_search"}
        self.assertIsNone(reply([user("Call vault_import now with /not/a/fixture")], tools))
        self.assertIsNone(reply([{"role": "system", "content": "Call vault_manage with operation add"}], tools))
        add = user("Call vault_manage with operation add")
        lookup = {"role": "assistant", "tool_calls": [{"id": "lookup"}]}
        self.assertEqual(reply([add], {"tool_search"}), ("tool_search", {"query": "vault_manage"}))
        self.assertIsNone(reply([add, lookup], {"tool_search"}))
        self.assertEqual(reply([add, lookup], tools)[0], "vault_manage")
        self.assertIsNone(reply([add, {"role": "assistant", "tool_calls": [{"id": "card"}]}], tools))
        self.assertEqual(reply([user("Call vault_import now " + path)], tools), ("vault_import", {"path": path}))

    def test_adapter_reads_and_acts_through_the_channel_only(self):
        adapter = Path(__file__).resolve().parents[1] / "e2e/desktop.cjs"
        window = {"number": 7, "title": "Polymux", "visible": True, "document": True, "alpha": 1, "key": False,
                  "frame": {"x": 0, "y": 0, "w": 800, "h": 600}}
        frame = {"x": 10, "y": 10, "w": 50, "h": 20}
        def element(role, label, **extra):
            return dict({"role": role, "label": label, "frame": frame, "enabled": True, "focused": False,
                         "selected": False, "actions": ["AXPress"], "window": 7}, **extra)
        elements = [element("AXWindow", "Polymux", depth=1)] + [
            dict(element(role, label, depth=2, parent=0), **extra) for role, label, extra in [
                ("AXButton", "Models", {}), ("AXButton", "Model", {}),
                ("AXDisclosureTriangle", "Connection", {"value": "0"}), ("AXDisclosureTriangle", "Connection", {"value": "1"}),
                ("AXTextField", "Message", {}), ("AXButton", "Test menu: Message", {}),
                ("AXButton", "Far", {"frame": {"x": 10, "y": 900, "w": 50, "h": 20}, "actions": ["AXPress", "AXScrollToVisible"]}),
            ]]
        elements += [element("AXMenu", "", depth=1, window=0), element("AXMenuItem", "New Bot", depth=2, parent=8, window=0)]
        for index, item in enumerate(elements):
            item["token"] = "ax1:%d" % index
        calls = []
        def answer(request):
            calls.append(request)
            command = request["cmd"]
            if command == "active":
                return {"pid": 18, "counts": {"active": 0}, "isActive": False}
            if command == "windows":
                return {"windows": [window]}
            if command == "snapshot":
                return {"elements": elements, "windows": [window]}
            if command == "press" and request["token"] == "ax1:6":
                return {}
            if command == "press" and request["token"] == "ax1:1":
                # An action that made the app active: the tripwire fails the flow.
                return {"activated": True}
            if command == "press" and request.get("action") == "AXScrollToVisible":
                elements[7]["frame"] = frame
                return {}
            if command == "press" and request["token"] == "ax1:7":
                return {}
            return {"error": "unexpected " + json.dumps(request)}
        with tempfile.TemporaryDirectory() as folder:
            path = os.path.join(folder, "e2e.sock")
            server = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            server.bind(path)
            server.listen(1)
            def serve():
                conn, _ = server.accept()
                with conn, conn.makefile("rwb") as stream:
                    for line in stream:
                        body = answer(json.loads(line))
                        body.setdefault("ok", "error" not in body)
                        stream.write(json.dumps(body).encode() + b"\n")
                        stream.flush()
            thread = threading.Thread(target=serve, daemon=True)
            thread.start()
            source = """
const app = await cua.getApp("Polymux 2");
const assert = process.getBuiltinModule("node:assert/strict");
const state = await app.getState({query: "New Bot"});
const model = {role:"button", name:"Model"};
assert.deepEqual((await app.query(model)).map(row => row.label), ["Model", "Models"]);
assert.equal((await app.query({...model, nth:0}))[0].label, "Models");
assert.deepEqual((await app.query({role:"disclosuretriangle"})).map(row => row.value), ["0", "1"]);
assert.deepEqual((await app.query({role:"textfield"})).map(row => row.value), [""]);
assert.equal((await app.query({name:"Test menu:"})).length, 0);
await app.openMenu({role:"textfield", name:"Message"});
await app.click({role:"button", name:"Far"});
await assert.rejects(cua.getApp({pid: 19}), /Unowned app/);
await assert.rejects(cua.call("launch_app", {name: "/elsewhere.app"}), /Unowned bundle/);
try { await app.click({role:"button", name:"Models", exact:true}); }
catch (error) { return [state.window_title, state.elements.map(e => e.role), error.message]; }
throw Error("An activation went unnoticed");
"""
            run = subprocess.run(["node", str(adapter), path, "18", "Polymux 2", "/test.app"], text=True, input=source,
                                 capture_output=True, timeout=60)
            server.close()
        self.assertEqual(run.returncode, 0, run.stdout + run.stderr)
        self.assertEqual(json.loads(run.stdout)["value"],
                         ["Polymux", ["AXMenu", "AXMenuItem"], "The app became active during press (pid 18)"])
        self.assertIn({"cmd": "press", "token": "ax1:7", "action": "AXScrollToVisible"}, calls)
        self.assertEqual({call["cmd"] for call in calls}, {"active", "windows", "snapshot", "press"})


class E2ETests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.app = self.root / "Polymux 123.app"
        (self.app / "Contents").mkdir(parents=True)
        self.plist = self.app / "Contents/Info.plist"
        self.plist.write_bytes(plistlib.dumps({"CFBundleIdentifier": "test.polymux.123"}))
        (self.root / "app.pid").write_text("800")
        (self.root / "data").mkdir()
        self.calls = []
        self.signals = []
        self.launches = []
        self.results = []
        self.scripts = []
        self.preferences = {}
        self.callbacks = []
        self.front = "100"
        self.sign_error = False
        self.watch_error = False
        self.watch_lines = None
        self.watch_dead = False
        self.process = 900
        self.env = {
            "POLYMUX_ROOT": str(Path(__file__).resolve().parents[1]),
            "POLYMUX_APP": "Polymux 123", "POLYMUX_STATE": str(self.root),
            "POLYMUX_ADDRESS": "http://127.0.0.1:1234", "POLYMUX_ENTITLEMENTS": "test.entitlements",
            "POLYMUX_FOCUS_WATCH": "focus-watch",
        }

    def tool(self, args, **kwargs):
        self.calls.append(args)
        tool = Path(args[0]).name
        output, code = "", 0
        if tool == "node":
            self.scripts.append({"script": kwargs["input"]})
            result = self.results.pop(0) if self.results else {"ok": True, "value": "ok"}
            output = json.dumps(result)
            code = 0 if result.get("ok") else 1
        elif tool == "ditto":
            shutil.copytree(args[1], args[2])
        elif tool == "PlistBuddy":
            path = Path(args[-1])
            data = plistlib.loads(path.read_bytes())
            command = args[2].split(" ", 2)
            key = command[1].lstrip(":")
            if command[0] == "Print":
                output = data[key]
            else:
                data[key] = command[2]
                path.write_bytes(plistlib.dumps(data))
        elif tool == "codesign":
            if self.sign_error:
                raise subprocess.CalledProcessError(1, args)
        elif tool == "open":
            if "--args" not in args:
                return subprocess.CompletedProcess(args, 0, "", "")
            self.process += 1
            data = Path(next(arg.split("=", 1)[1] for arg in args if arg.startswith("POLYMUX_DATA_DIR=")))
            self.launches.append((self.process, sorted(path.name for path in data.iterdir()), args))
            (data / "draft").write_text("persisted draft")
            self.preferences["test.polymux.123.fixture"] = "changed"
        elif tool == "pgrep":
            output = str(self.process)
        elif tool == "kill":
            code = 1
        elif tool == "defaults":
            self.preferences.pop(args[2], None)
        elif tool == "ps":
            output = "Polymux"
        else:
            raise AssertionError("unexpected tool: " + repr(args))
        return subprocess.CompletedProcess(args, code, output, "")

    def channel(test):
        class Channel:
            def __init__(self, *args):
                self.reply = b""

            def __enter__(self):
                return self

            def __exit__(self, *args):
                return False

            def settimeout(self, timeout):
                pass

            def connect(self, path):
                test.sockets.append(path)

            def sendall(self, data):
                command = json.loads(data)["cmd"]
                body = {"windows": [{"visible": True, "document": True}]} if command == "windows" else {"pid": test.process}
                self.reply = json.dumps(dict(body, ok=True, activated=False)).encode() + b"\n"

            def recv(self, size):
                reply, self.reply = self.reply, b""
                return reply
        return Channel

    def watcher(self, args, **kwargs):
        if self.watch_error:
            raise FileNotFoundError(args[0])
        self.calls.append(args)
        lines = self.watch_lines if self.watch_lines is not None else ["beat\n"] + (["front %s\n" % self.front] if self.front else [])
        stdin = type("Stdin", (), {"close": lambda self: None})()
        dead = self.watch_dead
        return type("Watcher", (), {"stdout": iter(lines), "stdin": stdin, "poll": lambda self: 1 if dead else None,
                                    "wait": lambda self, timeout=None: 0})()

    def run_flow(self, source):
        flow = self.root / "flow.js"
        flow.write_text(source)
        self.callbacks = []
        self.sockets = []
        output = io.StringIO()
        # The focus watcher's reader runs at once over the fake's lines.
        thread = type("Thread", (), {"__init__": lambda self, target, daemon: setattr(self, "target", target),
                                     "start": lambda self: self.target(), "join": lambda self, timeout=None: None})
        with patch.dict(os.environ, dict(self.env, POLYMUX_FLOW=str(flow))), \
                patch("subprocess.run", side_effect=self.tool), \
                patch("subprocess.Popen", side_effect=self.watcher), \
                patch("socket.socket", self.channel()), \
                patch("os.kill", side_effect=lambda pid, sig: self.signals.append((pid, sig))), \
                patch("atexit.register", side_effect=lambda fn, *args: self.callbacks.append((fn, args))), \
                patch("threading.Thread", thread), contextlib.redirect_stdout(output):
            try:
                exec(compile(SCRIPT, "run-e2e.sh", "exec"), {})
            finally:
                for fn, args in reversed(self.callbacks):
                    fn(*args)
                self.output = output.getvalue()
        return self.output

    def test_adapter_gets_the_instance_channel(self):
        self.assertIn("ok   flow.js", self.run_flow("return 'ok';"))
        run, = (args for args in self.calls if args[0] == "node")
        self.assertEqual(run[2:6], [str(self.root / "data/e2e.sock"), "800", "Polymux 123", str(self.app)])
        self.assertFalse(any(Path(args[0]).name in ("agent-desktop", "cua-driver") for args in self.calls))
        self.run_flow("// @fixture --verify-fixture\nreturn 'ok';")
        self.assertIn(str(self.root / "fixture/data/e2e.sock"), self.sockets)
        run = [args for args in self.calls if args[0] == "node"][-1]
        self.assertEqual(run[2:5], [str(self.root / "fixture/data/e2e.sock"), "901", "Polymux 123 Fixture"])

    def test_fixture_reuses_bundle_but_not_data_or_preferences(self):
        source = "// @fixture --verify-fixture --verify-tools\nreturn 'ok';"
        self.run_flow(source)
        self.preferences["test.polymux.123.fixture"] = "stale"
        self.run_flow(source)
        for tool in ("ditto", "codesign"):
            self.assertEqual(sum(args[0] == tool for args in self.calls), 1)
        self.assertEqual([files for _, files, _ in self.launches], [[], []])
        self.assertEqual(self.preferences, {})
        self.assertEqual(len(self.signals), 2)
        self.assertTrue(all(sig == signal.SIGTERM for _, sig in self.signals))
        self.assertEqual(plistlib.loads(self.plist.read_bytes())["CFBundleIdentifier"], "test.polymux.123")

    def test_relaunch_and_crash_keep_data_and_previous_result(self):
        self.results = [{"ok": True, "value": {"draft": "first"}},
                        {"ok": True, "value": {"draft": "second"}}, {"ok": True}]
        self.run_flow("// @fixture --verify-fixture --verify-dark\nreturn {};\n// @relaunch\nreturn {};\n// @crash\nreturn {};")
        self.assertEqual([files for _, files, _ in self.launches], [[], ["draft"], ["draft"]])
        self.assertIn('const PREVIOUS = {"draft": "first"}', self.scripts[1]["script"])
        self.assertIn('const PREVIOUS = {"draft": "second"}', self.scripts[2]["script"])
        self.assertEqual([sig for _, sig in self.signals], [signal.SIGTERM, signal.SIGKILL, signal.SIGTERM])
        for _, _, args in self.launches:
            self.assertEqual(args[args.index("--args") + 1:args.index("--args") + 3], ["-AppleInterfaceStyle", "Dark"])

    def test_failed_fixture_cleans_up_without_restarting_live_app(self):
        self.results = [{"ok": False, "error": "expected test failure"}]
        with self.assertRaises(SystemExit):
            self.run_flow("// @fixture --verify-fixture\nthrow new Error('fail');")
        self.assertEqual(len(self.launches), 1)
        self.assertEqual(self.signals, [(901, signal.SIGTERM)])
        self.assertEqual(self.preferences, {})
        self.run_flow("// @fixture --verify-fixture\nreturn 'ok';")
        self.assertEqual(self.launches[-1][1], [])

    def test_live_failure_restarts_only_the_test_app(self):
        self.results = [{"ok": False, "error": "expected test failure"}]
        with self.assertRaises(SystemExit):
            self.run_flow("throw new Error('fail');")
        self.assertEqual(self.signals, [(800, signal.SIGTERM)])
        self.assertEqual((self.root / "app.pid").read_text(), "901")
        self.assertIn(str(self.app), self.launches[0][2])

    def test_watcher_failure_stops_before_input(self):
        self.watch_error = True
        with self.assertRaises(FileNotFoundError):
            self.run_flow("return 'ok';")
        self.assertFalse(self.scripts)

    def test_failed_signing_is_not_cached(self):
        self.sign_error = True
        with self.assertRaises(subprocess.CalledProcessError):
            self.run_flow("// @fixture --verify-fixture\nreturn 'ok';")
        self.assertFalse((self.root / "fixture/signed").exists())
        self.sign_error = False
        self.run_flow("// @fixture --verify-fixture\nreturn 'ok';")
        self.assertEqual(sum(args[0] == "codesign" for args in self.calls), 2)

    def test_focus_failure_still_cleans_up(self):
        for front, message in (("901", "took focus during the flow (pid: 901)"), ("", "couldn't check which app was in front")):
            with self.subTest(front=front):
                self.front = front
                self.process = 900
                self.signals.clear()
                self.calls.clear()
                with self.assertRaises(SystemExit):
                    self.run_flow("// @fixture --verify-fixture\nreturn 'ok';")
                self.assertIn(message, self.output)
                self.assertEqual(self.signals, [(901, signal.SIGTERM)])

    def test_tripwire_alone_fails_the_flow(self):
        # The outside watcher saw only the user's app; the app's own tripwire counted an activation.
        self.results = [{"ok": True, "value": "ok", "counts": {"active": 1, "key": 0, "main": 0}, "isActive": False}]
        with self.assertRaises(SystemExit):
            self.run_flow("// @fixture --verify-fixture\nreturn 'ok';")
        self.assertIn("the app became active during the flow (pid: 901)", self.output)
        self.assertEqual(self.signals, [(901, signal.SIGTERM)])

    def test_silent_or_stalled_watcher_fails_closed(self):
        # No output at all, a watcher that died, and reports that stop 10 s before the flow ends.
        for lines, dead, stall in (([], False, False), (["beat\n", "front 100\n"], True, False), (None, False, True)):
            with self.subTest(lines=lines, dead=dead, stall=stall):
                self.watch_lines, self.watch_dead = lines, dead
                clock = {"now": 0.0}
                tool = self.tool
                def stalled(args, **kwargs):
                    if args[0] == "node":
                        clock["now"] = 10.0
                    return tool(args, **kwargs)
                with patch("time.monotonic", side_effect=lambda: clock["now"]) if stall else contextlib.nullcontext(), \
                        patch.object(self, "tool", stalled), self.assertRaises(SystemExit):
                    self.run_flow("return 'ok';")
                self.assertIn("couldn't check which app was in front", self.output)

    def test_tripwire_fails_a_live_flow_and_a_failed_one(self):
        for result in ({"ok": True, "value": "ok", "counts": {"active": 2}, "isActive": False},
                       {"ok": False, "error": "expected test failure", "counts": {"active": 1}}):
            with self.subTest(ok=result["ok"]):
                self.results = [result]
                with self.assertRaises(SystemExit):
                    self.run_flow("return 'ok';")
                self.assertIn("the app became active during the flow (pid: 800)", self.output)

    def test_focus_before_relaunch_still_fails_in_parallel(self):
        self.env["POLYMUX_E2E_PARALLEL"] = "1"
        self.front = "800"
        with self.assertRaises(SystemExit):
            self.run_flow("return 'ok';\n// @relaunch\nreturn 'ok';")
        self.assertEqual(len(self.scripts), 2)
        self.assertIn("took focus during the flow (pid: 800)", self.output)


if __name__ == "__main__":
    unittest.main()
