#!/usr/bin/env python3
"""Scripted-only performance harness for the Rust server.

Ported from the earlier Go-vs-Rust comparison harness: seeds 50 direct bots plus
a probe bot and one 200-message chat, runs held-open scripted turns at
concurrencies 1, 10 and 50 against a loopback provider, and measures footprint,
CPU, store reads, vault open and startup latency across repeated runs.
"""

import argparse
from concurrent.futures import ThreadPoolExecutor
import http.client
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import platform
import re
import shutil
import signal
import socket
import sqlite3
import statistics
import subprocess
import sys
import tempfile
import threading
import time

AGENTS = 50
PROBE = "probe"
HISTORY = 200
PHASES = (1, 10, AGENTS)
MODEL = "isolated"
KEY = "perf-test-key"
OPENING = "Working through the request. " * 100
SAMPLE_INTERVAL = 0.05
HOLD_DEFAULT = 0.7
CHUNK_GAP_DEFAULT = 0.25
READ_SAMPLES = 120
TURN_ID_RE = re.compile(r"perf-[a-z0-9]+(?:-[a-z0-9]+)*")

METRIC_ORDER = (
    "binary_bytes",
    "vault_open_ms",
    "rss_idle_mib",
    "rss_peak_1_mib",
    "rss_peak_10_mib",
    "rss_peak_50_mib",
    "idle_cpu_s",
    "cpu_per_turn_s",
    "read_p50_ms",
    "read_p95_ms",
    "cold_start_ms",
    "first_token_ms",
    "send_ms",
    "sidebar_p95_ms",
    "db_bytes",
)

DEFAULT_THRESHOLDS = {
    "binary_bytes": 0.15,
    "db_bytes": 0.15,
    "rss_idle_mib": 0.25,
    "rss_peak_1_mib": 0.25,
    "rss_peak_10_mib": 0.25,
    "rss_peak_50_mib": 0.25,
}


UNIT_NS = {"ns": 1.0, "µs": 1e3, "us": 1e3, "ms": 1e6, "s": 1e9}
BENCH_ROW = re.compile(r"^[├╰]─ (\w+)\s+\S+ \S+\s+│\s+\S+ \S+\s+│\s+([\d.]+) (ns|µs|ms|s)\b")
LOOPBACK_ROW = re.compile(r"^gate round trip over loopback: p50 ([\d.]+)(ns|µs|ms|s), p99 ([\d.]+)(ns|µs|ms|s)")


def parse_bench(text):
    """Median ns per divan bench and the loopback gate p50/p99 (us), median across the runs in `text`."""
    rows = {}
    loopback = {"p50": [], "p99": []}
    for line in text.splitlines():
        row = BENCH_ROW.match(line)
        if row:
            rows.setdefault(row.group(1), []).append(float(row.group(2)) * UNIT_NS[row.group(3)])
            continue
        loop = LOOPBACK_ROW.match(line)
        if loop:
            loopback["p50"].append(float(loop.group(1)) * UNIT_NS[loop.group(2)] / 1e3)
            loopback["p99"].append(float(loop.group(3)) * UNIT_NS[loop.group(4)] / 1e3)
    metrics = {f"bench_{name}_ns": round(statistics.median(v), 1) for name, v in sorted(rows.items())}
    if loopback["p99"]:
        metrics["loopback_gate_p50_us"] = round(statistics.median(loopback["p50"]), 2)
        metrics["loopback_gate_p99_us"] = round(statistics.median(loopback["p99"]), 2)
    return metrics


def env_float(name, fallback):
    raw = os.environ.get(name, "").strip()
    if not raw:
        return fallback
    try:
        value = float(raw)
        return value if value > 0 else fallback
    except ValueError:
        return fallback


def free_port():
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


def agent_id(index):
    return f"bot{index:02d}"


def platform_tag():
    system = platform.system().lower()
    machine = platform.machine().lower()
    ci = "-ci" if os.environ.get("GITHUB_ACTIONS") == "true" else ""
    return f"{system}-{machine}{ci}"


def percentile(samples, quantile):
    ordered = sorted(samples)
    index = int(quantile * (len(ordered) - 1))
    return ordered[index]


def parse_ps_time(raw):
    days = 0.0
    if "-" in raw:
        day_part, raw = raw.split("-", 1)
        days = float(day_part)
    parts = raw.split(":")
    seconds = float(parts[-1])
    scale = 1.0
    for part in reversed(parts[:-1]):
        scale *= 60.0
        seconds += float(part) * scale
    return days * 86400.0 + seconds


def _sample_proc(root_pid):
    clk_tck = float(os.sysconf("SC_CLK_TCK"))
    page_mib = float(os.sysconf("SC_PAGE_SIZE")) / (1024.0 * 1024.0)
    procs = {}
    try:
        names = os.listdir("/proc")
    except OSError:
        return {}, {}
    for name in names:
        if not name.isdigit():
            continue
        pid = int(name)
        try:
            stat = Path(f"/proc/{pid}/stat").read_text()
            rest = stat.rsplit(")", 1)[1].split()
            ppid = int(rest[1])
            pgrp = int(rest[2])
            cpu_s = (int(rest[11]) + int(rest[12])) / clk_tck
            rss_mib = int(rest[21]) * page_mib
            procs[pid] = (ppid, pgrp, rss_mib, cpu_s)
        except (OSError, IndexError, ValueError):
            continue
    return _collect_tree(root_pid, procs)


def _sample_ps(root_pid):
    try:
        out = subprocess.check_output(
            ["ps", "-A", "-o", "pid=,ppid=,pgid=,rss=,time="],
            text=True,
            stderr=subprocess.DEVNULL,
        )
    except (OSError, subprocess.SubprocessError):
        return {}, {}
    procs = {}
    for line in out.splitlines():
        fields = line.split()
        if len(fields) < 5:
            continue
        try:
            pid = int(fields[0])
            ppid = int(fields[1])
            pgid = int(fields[2])
            rss_mib = int(fields[3]) / 1024.0
            cpu_s = parse_ps_time(fields[4])
            procs[pid] = (ppid, pgid, rss_mib, cpu_s)
        except ValueError:
            continue
    return _collect_tree(root_pid, procs)


def _collect_tree(root_pid, procs):
    members = {root_pid}
    for pid, (_, pgid, _, _) in procs.items():
        if pgid == root_pid:
            members.add(pid)
    changed = True
    while changed:
        changed = False
        for pid, (ppid, _, _, _) in procs.items():
            if ppid in members and pid not in members:
                members.add(pid)
                changed = True
    rss_by_pid = {}
    cpu_by_pid = {}
    for pid in members:
        entry = procs.get(pid)
        if entry is None:
            continue
        rss_by_pid[pid] = entry[2]
        cpu_by_pid[pid] = entry[3]
    return rss_by_pid, cpu_by_pid


def _sample(root_pid):
    if os.path.isdir("/proc"):
        return _sample_proc(root_pid)
    return _sample_ps(root_pid)


def split_rss(root_pid, rss_by_pid):
    """(tree, server, workers, worker count) in MiB for one sample; workers are every other process in the tree."""
    total = sum(rss_by_pid.values())
    server = rss_by_pid.get(root_pid, 0.0)
    return {"tree": total, "server": server, "workers": total - server, "count": len(rss_by_pid) - (root_pid in rss_by_pid)}


def sample_tree(root_pid):
    rss_by_pid, cpu = _sample(root_pid)
    return sum(rss_by_pid.values()), cpu


class TreeSampler:
    def __init__(self, root_pid):
        self.root_pid = root_pid
        self.stop_event = threading.Event()
        self.lock = threading.Lock()
        initial_rss, initial_cpu = _sample(root_pid)
        self.baseline_cpu = dict(initial_cpu)
        self.last_cpu = dict(initial_cpu)
        self.peak = split_rss(root_pid, initial_rss)
        self.thread = threading.Thread(target=self._loop, daemon=True)
        self.thread.start()

    def _observe(self):
        rss, cpu = _sample(self.root_pid)
        now = split_rss(self.root_pid, rss)
        with self.lock:
            if now["tree"] > self.peak["tree"]:
                self.peak = now
            for pid, seconds in cpu.items():
                if seconds > self.last_cpu.get(pid, 0.0):
                    self.last_cpu[pid] = seconds

    def _loop(self):
        while not self.stop_event.wait(SAMPLE_INTERVAL):
            self._observe()
        self._observe()

    def stop(self):
        self.stop_event.set()
        self.thread.join(timeout=5.0)

    def cpu_delta(self):
        with self.lock:
            total = 0.0
            for pid, seconds in self.last_cpu.items():
                base = self.baseline_cpu.get(pid, 0.0)
                if seconds > base:
                    total += seconds - base
            return total


def idle_cpu(root_pid, window=2.0):
    """CPU seconds the untouched process tree spends in `window` seconds."""
    _, before = sample_tree(root_pid)
    time.sleep(window)
    _, after = sample_tree(root_pid)
    return sum(max(0.0, seconds - before.get(pid, 0.0)) for pid, seconds in after.items())


def idle_rss(root_pid):
    """The median-by-tree of five idle samples, split into server and workers."""
    samples = []
    for _ in range(5):
        rss, _ = _sample(root_pid)
        samples.append(split_rss(root_pid, rss))
        time.sleep(0.12)
    return sorted(samples, key=lambda sample: sample["tree"])[len(samples) // 2]


class _QuietServer(ThreadingHTTPServer):
    daemon_threads = True
    allow_reuse_address = True
    request_queue_size = 128

    def handle_error(self, request, client_address):
        pass


class PerfProvider:
    """Loopback OpenAI-compatible SSE server holding each turn until released."""

    def __init__(self, chunk_gap):
        self.chunk_gap = chunk_gap
        self.lock = threading.Lock()
        self.holds = {}
        self.seen = set()
        self.fails = []
        provider = self

        class Handler(BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def log_message(self, *args):
                pass

            def _read_body(self):
                if self.headers.get("Transfer-Encoding", "").lower() == "chunked":
                    chunks = []
                    while True:
                        line = self.rfile.readline()
                        if not line:
                            break
                        size = int(line.split(b";", 1)[0].strip(), 16)
                        if size == 0:
                            self.rfile.readline()
                            break
                        chunks.append(self.rfile.read(size))
                        self.rfile.readline()
                    return b"".join(chunks)
                length = int(self.headers.get("Content-Length", "0") or "0")
                return self.rfile.read(length) if length > 0 else b""

            def _send_json(self, status, payload):
                raw = json.dumps(payload).encode("utf-8")
                self.send_response(status)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(raw)))
                self.end_headers()
                self.wfile.write(raw)

            def do_GET(self):
                self._send_json(200, {"data": [{"id": MODEL, "object": "model"}]})

            def do_POST(self):
                if self.path != "/v1/chat/completions":
                    provider.record_fail(f"unexpected path {self.path}")
                    self._send_json(400, {"error": {"message": "perf fixture mismatch"}})
                    return
                if self.headers.get("Authorization") != f"Bearer {KEY}":
                    provider.record_fail("unexpected authorization header")
                    self._send_json(400, {"error": {"message": "perf fixture mismatch"}})
                    return
                raw = self._read_body()
                matches = TURN_ID_RE.findall(raw.decode("utf-8", errors="replace"))
                turn_id = matches[-1] if matches else ""
                with provider.lock:
                    if turn_id:
                        provider.seen.add(turn_id)
                    release = provider.holds.get(turn_id)
                if not turn_id or release is None:
                    provider.record_fail(f"unarmed turn {turn_id!r}")
                    self._send_json(400, {"error": {"message": "perf fixture mismatch"}})
                    return

                self.send_response(200)
                self.send_header("Content-Type", "text/event-stream")
                self.send_header("Cache-Control", "no-cache")
                self.send_header("Transfer-Encoding", "chunked")
                self.end_headers()

                def write_chunk(text):
                    data = text.encode("utf-8")
                    self.wfile.write(b"%x\r\n" % len(data) + data + b"\r\n")
                    self.wfile.flush()

                def emit(delta, finish=None, usage=None):
                    payload = {
                        "id": "perf",
                        "object": "chat.completion.chunk",
                        "created": 0,
                        "model": MODEL,
                        "choices": [{"index": 0, "delta": delta, "finish_reason": finish}],
                    }
                    if usage is not None:
                        payload["usage"] = usage
                    write_chunk("data: " + json.dumps(payload) + "\n\n")

                try:
                    emit({"role": "assistant"})
                    time.sleep(provider.chunk_gap)
                    emit({"content": OPENING})
                    time.sleep(provider.chunk_gap)
                    emit({"content": "Working on it."})
                    release.wait(timeout=120.0)
                    emit(
                        {},
                        finish="stop",
                        usage={"prompt_tokens": 100, "completion_tokens": 50, "total_tokens": 150},
                    )
                    write_chunk("data: [DONE]\n\n")
                    self.wfile.write(b"0\r\n\r\n")
                    self.wfile.flush()
                except OSError:
                    pass

        self.server = _QuietServer(("127.0.0.1", 0), Handler)
        self.port = self.server.server_port
        self.url = f"http://127.0.0.1:{self.port}/v1"
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        self.thread.start()

    def arm(self, turn_id, release):
        with self.lock:
            self.holds[turn_id] = release

    def record_fail(self, message):
        with self.lock:
            if len(self.fails) < 20:
                self.fails.append(message)

    def await_turns(self, turn_ids, timeout=60.0):
        deadline = time.monotonic() + timeout
        while True:
            with self.lock:
                missing = sum(1 for tid in turn_ids if tid not in self.seen)
                fails = list(self.fails)
            if missing == 0:
                return
            if time.monotonic() > deadline:
                raise RuntimeError(f"{missing} of {len(turn_ids)} turns never reached provider (fails={fails})")
            time.sleep(0.01)

    def close(self):
        self.server.shutdown()
        self.server.server_close()


def serve_command(server_bin, data_dir, log_dir, port):
    """Start the server as scripts/run.sh does: production mode, worker beside the binary."""
    return [
        server_bin,
        "serve",
        "--data",
        str(data_dir),
        "--log-dir",
        str(log_dir),
        "--no-mdns",
        "--no-tunnel",
        "--listen",
        f"127.0.0.1:{port}",
        "--device-listen",
        "127.0.0.1:0",
    ]


def clean_env(vault_keys_dir, provider_url=None):
    env = {k: v for k, v in os.environ.items() if not k.startswith("POLYMUX_")}
    env["POLYMUX_KEYCHAIN_BACKEND"] = "file"
    env["POLYMUX_VAULT_TEST_KEYS"] = str(vault_keys_dir)
    if provider_url is not None:
        env["POLYMUX_MODEL_URL"] = provider_url
        env["POLYMUX_MODEL"] = MODEL
        env["POLYMUX_MODEL_KEY"] = KEY
    return env


def stop_server(proc):
    if proc.poll() is not None:
        return
    try:
        os.killpg(proc.pid, signal.SIGTERM)
    except OSError:
        proc.terminate()
    try:
        proc.wait(timeout=15.0)
    except subprocess.TimeoutExpired:
        try:
            os.killpg(proc.pid, signal.SIGKILL)
        except OSError:
            proc.kill()
        proc.wait(timeout=5.0)


def wait_ready(proc, data_dir, port, stderr_path, timeout=30.0):
    token_path = Path(data_dir) / "devices" / "local-token"
    deadline = time.monotonic() + timeout
    token = None
    while time.monotonic() < deadline:
        if proc.poll() is not None:
            detail = Path(stderr_path).read_text(errors="replace")[-2000:] if Path(stderr_path).exists() else ""
            raise RuntimeError(f"server exited early ({proc.returncode}): {detail}")
        if token is None and token_path.exists() and token_path.stat().st_size > 0:
            token = token_path.read_text().strip()
        if token:
            try:
                conn = http.client.HTTPConnection("127.0.0.1", port, timeout=5)
                conn.request("GET", "/health", headers={"Authorization": f"Bearer {token}"})
                resp = conn.getresponse()
                resp.read()
                conn.close()
                if resp.status == 200:
                    return token
            except OSError:
                pass
        time.sleep(0.01)
    detail = Path(stderr_path).read_text(errors="replace")[-2000:] if Path(stderr_path).exists() else ""
    raise RuntimeError(f"server did not become ready within {timeout}s: {detail}")


def http_json(port, token, method, path, body=None, timeout=30.0):
    conn = http.client.HTTPConnection("127.0.0.1", port, timeout=timeout)
    try:
        headers = {"Authorization": f"Bearer {token}"}
        payload = None
        if body is not None:
            headers["Content-Type"] = "application/json"
            payload = json.dumps(body)
        conn.request(method, path, body=payload, headers=headers)
        resp = conn.getresponse()
        data = resp.read()
        return resp.status, data
    finally:
        conn.close()


def prepare_seed(server_bin, seed_root):
    """Initialize a clean schema, vault file, 50 direct bots + probe, and 200 seeded messages."""
    seed_data = Path(seed_root) / "data"
    seed_logs = Path(seed_root) / "logs"
    seed_keys = Path(seed_root) / "vault-keys"
    stderr_path = Path(seed_root) / "bootstrap.stderr"
    seed_data.mkdir(mode=0o700, parents=True, exist_ok=True)
    seed_logs.mkdir(mode=0o700, parents=True, exist_ok=True)
    seed_keys.mkdir(mode=0o700, parents=True, exist_ok=True)

    port = free_port()
    with open(stderr_path, "wb") as err:
        proc = subprocess.Popen(
            serve_command(server_bin, seed_data, seed_logs, port),
            env=clean_env(seed_keys),
            stdout=subprocess.DEVNULL,
            stderr=err,
            start_new_session=True,
        )
    try:
        token = wait_ready(proc, seed_data, port, stderr_path)
        status, body = http_json(port, token, "GET", "/vault/items")
        if status != 200:
            raise RuntimeError(f"bootstrap GET /vault/items failed: {status} {body!r}")
    finally:
        stop_server(proc)

    db_path = seed_data / "polymux.db"
    conn = sqlite3.connect(str(db_path), timeout=10.0)
    try:
        conn.execute("PRAGMA foreign_keys = ON")
        ids = [agent_id(k) for k in range(AGENTS)] + [PROBE]
        for aid in ids:
            agent = {"id": aid, "name": f"Bot {aid}"}
            defn = {"agent": agent, "tools": []}
            conn.execute(
                "INSERT OR REPLACE INTO agents(id, data) VALUES(?, ?)",
                (aid, json.dumps(agent)),
            )
            conn.execute(
                "INSERT OR REPLACE INTO agent_definitions(agent_id, data) VALUES(?, ?)",
                (aid, json.dumps(defn)),
            )
            conn.execute("INSERT OR IGNORE INTO threads(id, agent_id) VALUES(?, ?)", (aid, aid))
            conn.execute(
                "INSERT OR IGNORE INTO thread_members(thread_id, agent_id, position) VALUES(?, ?, 0)",
                (aid, aid),
            )
        target = agent_id(0)
        for seq in range(1, HISTORY + 1):
            role = "user" if seq % 2 == 1 else "assistant"
            msg = {
                "id": f"seed:{target}:{seq}",
                "threadID": target,
                "seq": seq,
                "role": role,
                "status": "done",
                "parts": [{"kind": "text", "text": f"Seeded history line {seq} for the measured chat."}],
                "createdAt": "2026-01-01T00:00:00Z",
            }
            conn.execute(
                "INSERT INTO messages(id, thread_id, seq, role, status, data) VALUES(?, ?, ?, ?, ?, ?)",
                (msg["id"], target, seq, role, "done", json.dumps(msg)),
            )
        conn.execute("UPDATE threads SET last_seq = ? WHERE id = ?", (HISTORY, target))
        conn.commit()
        conn.execute("PRAGMA wal_checkpoint(TRUNCATE)")
    finally:
        conn.close()

    return {
        "db": db_path,
        "vault": seed_data / "vault" / "vault.kdbx",
        "password": seed_keys / "password",
    }


def thread_cursor(db_path, thread_id):
    conn = sqlite3.connect(f"file:{db_path}?mode=ro", uri=True, timeout=5.0)
    try:
        row = conn.execute(
            "SELECT COALESCE(MAX(seq), 0) FROM events WHERE thread_id = ?",
            (thread_id,),
        ).fetchone()
        return int(row[0]) if row else 0
    finally:
        conn.close()


def wait_turn(db_path, turn_id, timeout=90.0):
    conn = sqlite3.connect(f"file:{db_path}?mode=ro", uri=True, timeout=5.0)
    deadline = time.monotonic() + timeout
    last = "unseen"
    try:
        while True:
            row = conn.execute(
                """
                SELECT r.status, j.state, COALESCE(m.status, '')
                FROM jobs j
                JOIN runs r ON r.job_id = j.id
                LEFT JOIN messages m ON m.id = json_extract(r.data, '$.messageID')
                WHERE j.id = ?
                """,
                (turn_id,),
            ).fetchone()
            if row is not None:
                run_status, job_state, reply_status = row
                if run_status == "completed" and job_state == "done" and reply_status == "done":
                    return
                last = f"{run_status}/{job_state}/{reply_status}"
                if "fail" in run_status or "cancel" in run_status:
                    raise RuntimeError(f"turn {turn_id} settled as {last}")
            if time.monotonic() > deadline:
                raise RuntimeError(f"turn {turn_id} did not settle ({last})")
            time.sleep(0.04)
    finally:
        conn.close()


def submit_turn(port, token, thread_id, turn_id):
    t0 = time.monotonic()
    status, body = http_json(
        port,
        token,
        "POST",
        f"/threads/{thread_id}/messages",
        {"id": turn_id, "text": f"PERF {turn_id}."},
    )
    elapsed_ms = (time.monotonic() - t0) * 1000.0
    if status not in (200, 202):
        raise RuntimeError(f"POST /threads/{thread_id}/messages {turn_id} -> {status}: {body!r}")
    return elapsed_ms


def measure_first_token(port, token, db_path, provider, turn_id):
    release = threading.Event()
    release.set()
    provider.arm(turn_id, release)
    cursor = thread_cursor(db_path, PROBE)

    subscribed = threading.Event()
    first_delta = threading.Event()
    state = {"start": 0.0, "first_ms": None, "error": None}
    conn = http.client.HTTPConnection("127.0.0.1", port, timeout=60)

    def reader():
        try:
            conn.request(
                "GET",
                f"/threads/{PROBE}/stream?after={cursor}",
                headers={"Authorization": f"Bearer {token}"},
            )
            resp = conn.getresponse()
            if resp.status != 200:
                state["error"] = f"stream returned {resp.status}"
                subscribed.set()
                return
            subscribed.set()
            while True:
                line = resp.fp.readline()
                if not line:
                    break
                if line.startswith(b"event: message.delta"):
                    start = state["start"]
                    if start > 0.0:
                        state["first_ms"] = (time.monotonic() - start) * 1000.0
                        first_delta.set()
                        return
        except OSError as exc:
            if not first_delta.is_set():
                state["error"] = repr(exc)
            subscribed.set()

    thread = threading.Thread(target=reader, daemon=True)
    thread.start()
    if not subscribed.wait(timeout=15.0):
        conn.close()
        raise RuntimeError("timed out subscribing to probe stream")
    if state["error"] is not None:
        conn.close()
        raise RuntimeError(f"probe stream failed: {state['error']}")
    time.sleep(0.2)
    state["start"] = time.monotonic()
    send_ms = submit_turn(port, token, PROBE, turn_id)
    got = first_delta.wait(timeout=60.0)
    conn.close()
    thread.join(timeout=2.0)
    if not got or state["first_ms"] is None:
        raise RuntimeError(f"no message.delta reached client (error={state['error']})")
    wait_turn(db_path, turn_id)
    return state["first_ms"], send_ms


def measure_phase(server_pid, port, token, db_path, provider, n, rep, hold_seconds):
    turns = []
    for k in range(n):
        tid = f"perf-{rep}-{n}-{k}"
        rel = threading.Event()
        provider.arm(tid, rel)
        turns.append((agent_id(k), tid, rel))

    sampler = TreeSampler(server_pid)
    send_latencies = []
    try:
        with ThreadPoolExecutor(max_workers=min(n, 50)) as pool:
            futures = [pool.submit(submit_turn, port, token, aid, tid) for aid, tid, _ in turns]
            for fut in futures:
                send_latencies.append(fut.result())
        provider.await_turns([tid for _, tid, _ in turns], timeout=60.0)
        time.sleep(hold_seconds)
    finally:
        sampler.stop()
        for _, _, rel in turns:
            rel.set()

    for _, tid, _ in turns:
        wait_turn(db_path, tid)

    return {
        "peak": sampler.peak,
        "cpu_per_turn_s": sampler.cpu_delta() / float(n),
        "send_ms": statistics.median(send_latencies),
    }


def measure_reads(port, token):
    headers = {"Authorization": f"Bearer {token}"}

    def sample_path(path):
        samples = []
        conn = http.client.HTTPConnection("127.0.0.1", port, timeout=30)
        try:
            for _ in range(READ_SAMPLES):
                t0 = time.monotonic()
                for attempt in (0, 1):
                    try:
                        conn.request("GET", path, headers=headers)
                        resp = conn.getresponse()
                        resp.read()
                        if resp.status != 200:
                            raise RuntimeError(f"GET {path} returned {resp.status}")
                        break
                    except http.client.HTTPException:
                        conn.close()
                        if attempt:
                            raise
                        conn = http.client.HTTPConnection("127.0.0.1", port, timeout=30)
                samples.append((time.monotonic() - t0) * 1000.0)
        finally:
            conn.close()
        return percentile(samples, 0.50), percentile(samples, 0.95)

    threads_p50, threads_p95 = sample_path("/threads")
    history_p50, history_p95 = sample_path(f"/threads/{agent_id(0)}/messages?limit=50")
    _, sidebar_p95 = sample_path("/sidebar")
    return {
        "p50s": [threads_p50, history_p50],
        "p95s": [threads_p95, history_p95],
        "sidebar_p95_ms": sidebar_p95,
    }


def db_footprint_bytes(data_dir):
    total = 0
    for suffix in ("", "-wal", "-shm"):
        path = Path(data_dir) / f"polymux.db{suffix}"
        if path.exists():
            total += path.stat().st_size
    return total


def run_rep(server_bin, seed, provider, rep, hold_seconds):
    with tempfile.TemporaryDirectory(prefix=f"polymux-perf-{rep}-") as rep_root:
        rep_data = Path(rep_root) / "data"
        rep_logs = Path(rep_root) / "logs"
        rep_keys = Path(rep_root) / "vault-keys"
        rep_vault = rep_data / "vault"
        stderr_path = Path(rep_root) / "server.stderr"
        for directory in (rep_data, rep_logs, rep_keys, rep_vault):
            directory.mkdir(mode=0o700, parents=True, exist_ok=True)
        shutil.copyfile(seed["db"], rep_data / "polymux.db")
        os.chmod(rep_data / "polymux.db", 0o600)
        shutil.copyfile(seed["vault"], rep_vault / "vault.kdbx")
        os.chmod(rep_vault / "vault.kdbx", 0o600)
        shutil.copyfile(seed["password"], rep_keys / "password")
        os.chmod(rep_keys / "password", 0o600)

        port = free_port()
        cmd = serve_command(server_bin, rep_data, rep_logs, port)
        t0 = time.monotonic()
        with open(stderr_path, "wb") as err:
            proc = subprocess.Popen(
                cmd,
                env=clean_env(rep_keys, provider.url),
                stdout=subprocess.DEVNULL,
                stderr=err,
                start_new_session=True,
            )
        try:
            token = wait_ready(proc, rep_data, port, stderr_path)
            cold_start_ms = (time.monotonic() - t0) * 1000.0

            time.sleep(1.5)
            rss_idle = idle_rss(proc.pid)
            idle_cpu_s = idle_cpu(proc.pid)

            db_path = rep_data / "polymux.db"
            first_token_ms, probe_send_ms = measure_first_token(
                port, token, db_path, provider, f"perf-{rep}-probe"
            )

            phases = {}
            for n in PHASES:
                phases[n] = measure_phase(
                    proc.pid, port, token, db_path, provider, n, rep, hold_seconds
                )

            reads = measure_reads(port, token)

            # Vault has not been opened in this server process yet: time cold KDBX open.
            vault_t0 = time.monotonic()
            status, body = http_json(port, token, "GET", "/vault/items")
            vault_open_ms = (time.monotonic() - vault_t0) * 1000.0
            if status != 200:
                raise RuntimeError(f"GET /vault/items failed: {status} {body!r}")
        finally:
            stop_server(proc)

        db_bytes = db_footprint_bytes(rep_data)
        return {
            "cold_start_ms": cold_start_ms,
            "rss": {
                "rss_idle": rss_idle,
                "rss_peak_1": phases[1]["peak"],
                "rss_peak_10": phases[10]["peak"],
                "rss_peak_50": phases[50]["peak"],
            },
            "idle_cpu_s": idle_cpu_s,
            "first_token_ms": first_token_ms,
            "cpu_per_turn_s": phases[50]["cpu_per_turn_s"],
            "send_ms": statistics.median([probe_send_ms, phases[1]["send_ms"]]),
            "read_p50s": reads["p50s"],
            "read_p95s": reads["p95s"],
            "sidebar_p95_ms": reads["sidebar_p95_ms"],
            "vault_open_ms": vault_open_ms,
            "db_bytes": db_bytes,
        }


def summarize_rss(runs):
    """Tree total, server only, workers total, worker count and per-worker average, by phase."""
    out = {}
    for base in ("rss_idle", "rss_peak_1", "rss_peak_10", "rss_peak_50"):
        pick = lambda field: statistics.median(r["rss"][base][field] for r in runs)
        out[f"{base}_mib"] = round(pick("tree"), 2)
        out[f"{base}_server_mib"] = round(pick("server"), 2)
        out[f"{base}_workers_mib"] = round(pick("workers"), 2)
        count = pick("count")
        out[f"{base}_workers_n"] = int(round(count))
        out[f"{base}_worker_avg_mib"] = round(pick("workers") / count, 2) if count else 0.0
    return out


def summarize(binary_bytes, runs):
    read_p50s = [v for run in runs for v in run["read_p50s"]]
    read_p95s = [v for run in runs for v in run["read_p95s"]]
    return {
        "binary_bytes": int(binary_bytes),
        **summarize_rss(runs),
        "vault_open_ms": round(statistics.median(r["vault_open_ms"] for r in runs), 3),
        "idle_cpu_s": round(statistics.median(r["idle_cpu_s"] for r in runs), 4),
        "cpu_per_turn_s": round(statistics.median(r["cpu_per_turn_s"] for r in runs), 4),
        "read_p50_ms": round(statistics.median(read_p50s), 3),
        "read_p95_ms": round(statistics.median(read_p95s), 3),
        "cold_start_ms": round(statistics.median(r["cold_start_ms"] for r in runs), 3),
        "first_token_ms": round(statistics.median(r["first_token_ms"] for r in runs), 3),
        "send_ms": round(statistics.median(r["send_ms"] for r in runs), 3),
        "sidebar_p95_ms": round(statistics.median(r["sidebar_p95_ms"] for r in runs), 3),
        "db_bytes": int(round(statistics.median(r["db_bytes"] for r in runs))),
    }


def write_baseline(path, metrics, reps):
    target = Path(path)
    existing = {}
    if target.exists():
        try:
            existing = json.loads(target.read_text())
        except (OSError, ValueError):
            existing = {}
    thresholds = dict(DEFAULT_THRESHOLDS)
    if isinstance(existing.get("thresholds"), dict):
        thresholds.update(existing["thresholds"])
    platforms = dict(existing.get("platforms")) if isinstance(existing.get("platforms"), dict) else {}
    tag = platform_tag()
    platforms[tag] = dict(metrics)
    document = {
        "mode": "scripted-only",
        "platform": tag,
        "reps": reps,
        "thresholds": thresholds,
        "metrics": dict(metrics),
        "platforms": platforms,
    }
    target.write_text(json.dumps(document, indent=2) + "\n")


def main():
    # first_token_ms includes the provider's fixed chunk gap before its first content chunk.
    parser = argparse.ArgumentParser(description="Run the scripted-only Rust server performance harness.")
    parser.add_argument("server_bin")
    parser.add_argument("--smoke", action="store_true", help="Run 1 repetition instead of 5.")
    parser.add_argument("--bench-output", metavar="PATH", help="Divan output of repeated cargo bench runs to fold in.")
    parser.add_argument("--write-baseline", metavar="PATH", help="Write median metrics to a baseline JSON file.")
    args = parser.parse_args()

    reps = 1 if args.smoke else int(env_float("POLYMUX_PERF_REPS", 5))
    hold_seconds = env_float("POLYMUX_PERF_HOLD", HOLD_DEFAULT)
    chunk_gap = env_float("POLYMUX_PERF_CHUNK_GAP", CHUNK_GAP_DEFAULT)

    server_bin = str(Path(args.server_bin).resolve())
    if not (Path(server_bin).parent / "polymux-runtime").is_file():
        raise SystemExit("polymux-runtime must sit beside the server binary")
    binary_bytes = os.path.getsize(server_bin)

    provider = PerfProvider(chunk_gap)
    try:
        with tempfile.TemporaryDirectory(prefix="polymux-perf-seed-") as seed_root:
            seed = prepare_seed(server_bin, seed_root)
            runs = []
            for rep in range(reps):
                runs.append(run_rep(server_bin, seed, provider, rep, hold_seconds))
    finally:
        provider.close()

    metrics = summarize(binary_bytes, runs)
    if args.bench_output:
        bench = parse_bench(Path(args.bench_output).read_text())
        if not bench:
            raise SystemExit(f"no divan results in {args.bench_output}")
        metrics.update(bench)
    if args.write_baseline:
        write_baseline(args.write_baseline, metrics, reps)

    print("mode=scripted-only")
    for name in [*METRIC_ORDER, *(k for k in metrics if k not in METRIC_ORDER)]:
        print(f"{name}={metrics[name]}")


if __name__ == "__main__":
    main()
