#!/usr/bin/env python3
"""Drive a throwaway server on the scripted perf provider and check the shared Octet worker.

Covers what one turn at a time can't show: concurrent turns share one worker process, a Stop ends only its
own turn, a killed worker settles every turn it was running and the next turn starts a fresh one, and a
server killed mid-turn recovers the turn when it starts again.

Usage: python3 e2e/worker.py SERVER_BIN   (polymux-runtime beside it, as scripts/perf.sh stages them)
"""
import importlib.util
import os
from pathlib import Path
import shutil
import signal
import sqlite3
import subprocess
import sys
import tempfile
import threading
import time

ROOT = Path(__file__).resolve().parents[1]
spec = importlib.util.spec_from_file_location("perf", ROOT / "scripts/perf.py")
perf = importlib.util.module_from_spec(spec)
spec.loader.exec_module(perf)

failures = []


def check(name, good, detail=""):
    print(("ok   " if good else "FAIL ") + name + (f" ({detail})" if detail and not good else ""), flush=True)
    if not good:
        failures.append(name)


def workers(pid):
    out = subprocess.run(["pgrep", "-P", str(pid)], capture_output=True, text=True).stdout.split()
    return sorted(int(child) for child in out)


def state(db, turn):
    conn = sqlite3.connect(f"file:{db}?mode=ro", uri=True, timeout=5.0)
    try:
        row = conn.execute(
            "SELECT r.status, j.state FROM jobs j JOIN runs r ON r.job_id = j.id WHERE j.id = ?", (turn,)
        ).fetchone()
        return row or ("unseen", "unseen")
    finally:
        conn.close()


def settled(db, turn, seconds=30.0):
    """The run and job once neither is still in progress."""
    deadline = time.monotonic() + seconds
    while True:
        run, job = state(db, turn)
        if run not in ("unseen", "queued", "running", "resuming", "waiting_input") and job not in ("unseen", "queued", "running"):
            return run, job
        if time.monotonic() > deadline:
            return run, job
        time.sleep(0.05)


class Server:
    def __init__(self, binary, data, keys, provider):
        self.binary, self.data, self.keys, self.provider = binary, data, keys, provider
        self.db = data / "polymux.db"

    def start(self):
        self.port = perf.free_port()
        self.log = open(self.data.parent / "server.log", "ab")
        self.proc = subprocess.Popen(perf.serve_command(self.binary, self.data, self.data.parent / "logs", self.port),
                                     env=perf.clean_env(self.keys, self.provider.url), stdout=subprocess.DEVNULL,
                                     stderr=self.log, start_new_session=True)
        self.token = perf.wait_ready(self.proc, self.data, self.port, self.data.parent / "server.log")

    def hold(self, turns):
        """Starts one held turn per (bot, turn) and returns their release events once all reach the provider."""
        releases = {}
        for bot, turn in turns:
            releases[turn] = threading.Event()
            self.provider.arm(turn, releases[turn])
            perf.submit_turn(self.port, self.token, bot, turn)
        self.provider.await_turns([turn for _, turn in turns], timeout=60)
        return releases

    def stop_thread(self, bot):
        return perf.http_json(self.port, self.token, "POST", f"/threads/{bot}/stop")[0]


def main():
    binary = sys.argv[1]
    provider = perf.PerfProvider(0.05)
    root = Path(tempfile.mkdtemp(prefix="pm-worker-"))
    server = None
    try:
        seed = perf.prepare_seed(binary, root / "seed")
        data, keys = root / "run" / "data", root / "run" / "keys"
        (data / "vault").mkdir(parents=True)
        keys.mkdir()
        shutil.copyfile(seed["db"], data / "polymux.db")
        shutil.copyfile(seed["vault"], data / "vault" / "vault.kdbx")
        shutil.copyfile(seed["password"], keys / "password")
        server = Server(binary, data, keys, provider)
        server.start()
        bot = perf.agent_id

        # Three turns at once run in one worker; stopping one leaves the others to finish.
        held = server.hold([(bot(k), f"perf-w-a{k}") for k in range(3)])
        before = workers(server.proc.pid)
        check("three concurrent turns share one worker", len(before) == 1, before)
        check("stop answers", server.stop_thread(bot(1)) in (200, 202, 204))
        stopped = settled(server.db, "perf-w-a1")
        check("the stopped turn settles", stopped[0] != "completed" and stopped[1] != "running", stopped)
        for turn in ("perf-w-a0", "perf-w-a2"):
            held[turn].set()
        for turn in ("perf-w-a0", "perf-w-a2"):
            check(f"{turn} completes beside the stopped turn", settled(server.db, turn) == ("completed", "done"),
                  state(server.db, turn))
        check("the stop left the worker running", workers(server.proc.pid) in ([], before), workers(server.proc.pid))

        # A killed worker settles every turn it ran, and the next turn starts a fresh process.
        held = server.hold([(bot(k), f"perf-w-b{k}") for k in range(2)])
        victims = workers(server.proc.pid)
        for pid in victims:
            os.kill(pid, signal.SIGKILL)
        for turn in held:
            result = settled(server.db, turn)
            check(f"{turn} settles when its worker dies", result[0] != "completed" and result[1] not in ("queued", "running"),
                  result)
            held[turn].set()
        release = threading.Event()
        release.set()
        provider.arm("perf-w-c0", release)
        perf.submit_turn(server.port, server.token, bot(3), "perf-w-c0")
        check("the next turn completes on a fresh worker", settled(server.db, "perf-w-c0") == ("completed", "done"),
              state(server.db, "perf-w-c0"))

        # A server killed mid-turn recovers that turn on its next start.
        held = server.hold([(bot(4), "perf-w-d0")])
        orphans = workers(server.proc.pid)
        os.kill(server.proc.pid, signal.SIGKILL)
        server.proc.wait()
        held["perf-w-d0"].set()

        def alive(pid):
            try:
                os.kill(pid, 0)
                return True
            except ProcessLookupError:
                return False

        deadline = time.monotonic() + 10
        while any(alive(pid) for pid in orphans) and time.monotonic() < deadline:
            time.sleep(0.1)
        check("the worker exits with its server", orphans and not any(alive(pid) for pid in orphans), orphans)
        server.start()
        result = settled(server.db, "perf-w-d0")
        check("a turn cut off by a server crash is recovered", result[1] not in ("queued", "running"), result)
        release = threading.Event()
        release.set()
        provider.arm("perf-w-e0", release)
        perf.submit_turn(server.port, server.token, bot(4), "perf-w-e0")
        check("the bot answers again after the crash", settled(server.db, "perf-w-e0") == ("completed", "done"),
              state(server.db, "perf-w-e0"))
    finally:
        if server:
            perf.stop_server(server.proc)
        provider.close()
        shutil.rmtree(root, ignore_errors=True)
    print("FAILED: " + ", ".join(failures) if failures else "ALL PASSED", flush=True)
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())
