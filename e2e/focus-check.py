#!/usr/bin/env python3
"""Proves the app's activation tripwire fails an E2E run, without bringing anything forward.

Usage: e2e/focus-check.py

Runs an idle fixture flow and, partway through, asks the app's DEBUG E2E channel to post its own
"became active" notification, the one the tripwire counts, without activating the app. The run must fail
naming the app's pid, and the app in front must not change. scripts/e2e_test.py covers the outside watcher's
side (the test app reported in front, a silent or stalled watcher) with fakes.
"""
import glob
import json
import os
import re
import socket
import subprocess
import sys
import tempfile
import time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
FLOW = """// @fixture --verify-fixture
const app = await cua.getApp(APP);
for (let i = 0; i < 24; i++) {
  await app.query({ role: "button", name: "Settings" });
  await cua.sleep(500);
}
return "ok";
"""


def front():
    asn = subprocess.run(["lsappinfo", "front"], capture_output=True, text=True).stdout.strip()
    found = re.search(r"pid = (\d+)", subprocess.run(["lsappinfo", "info", "-only", "pid", asn], capture_output=True,
                                                     text=True).stdout)
    return found.group(1) if found else None


def trip(path):
    with socket.socket(socket.AF_UNIX) as conn:
        conn.settimeout(5)
        conn.connect(path)
        conn.sendall(b'{"cmd":"trip"}\n')
        return json.loads(conn.recv(4096))


def main():
    if len(sys.argv) > 1:
        sys.exit(__doc__)
    base = subprocess.run(["getconf", "DARWIN_USER_TEMP_DIR"], capture_output=True, text=True).stdout.strip().rstrip("/")
    with tempfile.TemporaryDirectory() as folder:
        flow = os.path.join(folder, "idle.js")
        with open(flow, "w") as file:
            file.write(FLOW)
        before, started = front(), time.time()
        run = subprocess.Popen([os.path.join(ROOT, "scripts/run-e2e.sh"), flow], cwd=ROOT, stdout=subprocess.PIPE,
                               stderr=subprocess.STDOUT, text=True)
        record = None
        while not record and time.time() - started < 300 and run.poll() is None:
            record = next((p for p in glob.glob(base + "/polymux-test/*/fixture.pid") if os.path.getmtime(p) >= started), None)
            time.sleep(0.2)
        if not record:
            print(run.communicate()[0][-1200:])
            sys.exit("The fixture app didn't start")
        pid = open(record).read().strip()
        time.sleep(4)
        reply = trip(os.path.join(os.path.dirname(record), "fixture/data/e2e.sock"))
        output = run.communicate()[0]
    named = run.returncode != 0 and re.search(r"became active during the flow \(pid: %s\)" % pid, output) is not None
    print(json.dumps({"test_pid": pid, "trip_reply": reply, "front_before": before, "front_after": front(),
                      "run_exit": run.returncode}))
    print(output[-1200:])
    if not named or front() != before:
        sys.exit("The tripwire did not fail the run naming the pid, or the app in front changed")
    print("The tripwire failed the run as it should, and nothing came forward")


if __name__ == "__main__":
    main()
