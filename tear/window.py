"""Smoke test the v4 handshake in a throwaway, background macOS app."""

import json
import os
from pathlib import Path
import socket
import subprocess
import time

ROOT = Path(__file__).resolve().parents[1]


def request(channel, command):
    with socket.socket(socket.AF_UNIX) as client:
        client.settimeout(5)
        client.connect(str(channel))
        client.sendall(json.dumps({"cmd": command}).encode() + b"\n")
        reply = json.loads(client.makefile("rb").readline())
        if not reply["ok"] or reply["activated"]:
            raise RuntimeError(reply)
        return reply


def handshake(data):
    channel = data / "e2e.sock"
    path = data / "tear.sock"
    deadline = time.monotonic() + 30
    while time.monotonic() < deadline:
        if channel.is_socket() and any(
            w["document"] and w["visible"] for w in request(channel, "windows")["windows"]
        ):
            break
        time.sleep(0.1)
    else:
        raise TimeoutError("No background document window")
    modules = subprocess.check_output(["npm", "root", "-g"], text=True).strip()
    with subprocess.Popen(["tear", "test", ROOT / "tear/window.tear.ts", "--listen", str(path),
                           "--runs", "1", "--seed", "42", "--test", "window", "--no-shrink"],
                          env=dict(os.environ, NODE_PATH=modules, TEAR_OPEN_TIMEOUT_MS="5000")) as cli:
        try:
            deadline = time.monotonic() + 5
            while not path.is_socket():
                if time.monotonic() >= deadline or cli.poll() is not None:
                    raise RuntimeError("Tear listener failed")
                time.sleep(0.05)
            request(channel, "tear")
            if cli.wait(timeout=30):
                raise RuntimeError("Tear handshake failed")
            if request(channel, "active")["counts"]["active"]:
                raise RuntimeError("The test app activated")
        finally:
            if cli.poll() is None:
                cli.terminate()


def main():
    app = ROOT / ".build/xcode-test/Build/Products/Debug/Polymux.app"
    if not app.is_dir() or not (ROOT / ".build/e2e-rust/polymux").is_file():
        raise SystemExit("Run scripts/check.sh macos and tear/run.sh build first")
    env = dict(os.environ, POLYMUX_SERVER="rust", POLYMUX_E2E="1",
               POLYMUX_E2E_PREBUILT="1", POLYMUX_E2E_APP=str(app))
    with subprocess.Popen([ROOT / "scripts/run.sh", "--no-watch"], cwd=ROOT, env=env,
                          stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, text=True) as run:
        try:
            for line in run.stdout:
                if line.strip().startswith("data:"):
                    data = Path(line.split(":", 1)[1].strip())
                    handshake(data)
                    return
            raise RuntimeError("Test copy failed to start")
        finally:
            run.terminate()
            run.wait(timeout=30)


if __name__ == "__main__":
    main()
