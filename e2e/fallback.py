#!/usr/bin/env python3
"""Drive a throwaway server on a scripted provider and check how a bot's fallbacks report themselves.

A fallback that answers says it replied instead; a chain where every model fails ends on the real failure without
claiming a fallback replied; each failed attempt is logged with its model, status and reason.

Usage: python3 e2e/fallback.py SERVER_BIN   (polymux-runtime beside it, as scripts/perf.sh stages them)
"""
import importlib.util
import json
from pathlib import Path
import shutil
import sqlite3
import sys
import tempfile
import time

ROOT = Path(__file__).resolve().parents[1]
spec = importlib.util.spec_from_file_location("perf", ROOT / "scripts/perf.py")
perf = importlib.util.module_from_spec(spec)
spec.loader.exec_module(perf)

REPLY = "The fallback answered."
failures = []


def check(name, good, detail=""):
    print(("ok   " if good else "FAIL ") + name + (f" ({detail})" if detail and not good else ""), flush=True)
    if not good:
        failures.append(name)


class Provider(perf.PerfProvider):
    """Answers for the model "up" and refuses every other model's key, a failure that won't clear by itself."""

    def __init__(self):
        super().__init__(0)
        self.asked = []
        self.server.RequestHandlerClass.do_POST = lambda handler: self.post(handler)

    def post(provider, self):
        body = json.loads(self._read_body() or b"{}")
        provider.asked.append(body.get("model"))
        if body.get("model") != "up":
            self._send_json(401, {"error": {"message": f"scripted refusal for {body.get('model')}"}})
            return
        chunks = [{"role": "assistant"}, {"content": REPLY}, {}]
        raw = "".join(
            "data: " + json.dumps({"id": "fb", "object": "chat.completion.chunk", "created": 0, "model": "up",
                                   "choices": [{"index": 0, "delta": delta,
                                                "finish_reason": "stop" if not delta else None}]}) + "\n\n"
            for delta in chunks
        ) + "data: [DONE]\n\n"
        data = raw.encode()
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)


def run(db, turn, seconds=90.0):
    """The run's status, data and reply text once it settles."""
    deadline = time.monotonic() + seconds
    while True:
        conn = sqlite3.connect(f"file:{db}?mode=ro", uri=True, timeout=5.0)
        try:
            row = conn.execute(
                "SELECT r.status, r.data, COALESCE(m.data, '{}') FROM runs r "
                "LEFT JOIN messages m ON m.id = json_extract(r.data, '$.messageID') WHERE r.job_id = ?",
                (turn,),
            ).fetchone()
        finally:
            conn.close()
        if row and row[0] not in ("queued", "running", "resuming", "waiting_input"):
            return row[0], json.loads(row[1]), json.loads(row[2])
        if time.monotonic() > deadline:
            return (row[0] if row else "unseen"), {}, {}
        time.sleep(0.05)


def text(message):
    return " ".join(part.get("text", "") for part in message.get("parts") or [])


def main():
    binary = sys.argv[1]
    provider = Provider()
    root = Path(tempfile.mkdtemp(prefix="pm-fallback-"))
    proc = None
    try:
        seed = perf.prepare_seed(binary, root / "seed")
        data, keys = root / "run" / "data", root / "run" / "keys"
        (data / "vault").mkdir(parents=True)
        keys.mkdir()
        shutil.copyfile(seed["db"], data / "polymux.db")
        shutil.copyfile(seed["vault"], data / "vault" / "vault.kdbx")
        shutil.copyfile(seed["password"], keys / "password")
        models = [{"id": model, "enabled": True, "tags": ["text"]} for model in ("down", "also-down", "up")]
        settings = json.loads((root / "seed" / "data" / "settings.json").read_text())
        settings["providers"] = [{"id": "scripted", "type": "custom", "name": "Scripted", "enabled": True,
                                  "baseURL": provider.url, "models": models}]
        (data / "settings.json").write_text(json.dumps(settings))
        log = root / "server.log"
        port = perf.free_port()
        with open(log, "wb") as err:
            proc = perf.subprocess.Popen(perf.serve_command(binary, data, root / "logs", port), env=perf.clean_env(keys),
                                         stdout=perf.subprocess.DEVNULL, stderr=err, start_new_session=True)
        token = perf.wait_ready(proc, data, port, log)

        def bot(agent, steps):
            fallback = {"mode": "custom", "models": [
                {"provider": "scripted", "model": model, "reasoning": ""} for model in steps]}
            status, body = perf.http_json(port, token, "PATCH", f"/agents/{agent}",
                                          {"provider": "scripted", "model": "down", "fallback": fallback})
            check(f"{agent} takes its model and fallbacks", status == 200, f"{status} {body[:300]!r}")

        # A fallback that answers keeps its reply and says why.
        bot(perf.agent_id(0), ["up"])
        perf.submit_turn(port, token, perf.agent_id(0), "perf-fb-answer")
        status, data_, reply = run(data / "polymux.db", "perf-fb-answer")
        check("the fallback's reply completes the turn", status == "completed" and REPLY in text(reply),
              f"{status} {text(reply)!r}")
        notice = data_.get("notice") or ""
        check("the notice says the fallback replied", notice.endswith("replied instead."), repr(notice))

        # A chain where every model fails shows the real failure and never claims a fallback replied.
        bot(perf.agent_id(1), ["also-down"])
        perf.submit_turn(port, token, perf.agent_id(1), "perf-fb-failed")
        status, data_, reply = run(data / "polymux.db", "perf-fb-failed")
        check("a chain with no working model fails the turn", status == "failed", status)
        check("a failed chain shows no replied-instead notice", "replied instead" not in json.dumps(data_),
              data_.get("notice"))
        conn = sqlite3.connect(f"file:{data / 'polymux.db'}?mode=ro", uri=True, timeout=5.0)
        try:
            stored = conn.execute("SELECT count(*) FROM events WHERE data LIKE '%replied instead%' "
                                  "AND thread_id = ?", (perf.agent_id(1),)).fetchone()[0]
        finally:
            conn.close()
        check("no event of the failed chat says a fallback replied", stored == 0, stored)
        error = (reply.get("error") or {}).get("message", "")
        check("the failed reply shows the chain's failure", error == "No providers are available right now.", reply)

        lines = log.read_text(errors="replace").splitlines()
        attempts = [line for line in lines if 'msg="model attempt failed"' in line]
        for model in ("down", "also-down"):
            check(f"the failed attempt on {model} is logged with its status and reason",
                  any(f"model=scripted/{model} status=401 error=" in line and not line.endswith('error=""')
                      for line in attempts), attempts)
        check("server log lines carry a timestamp", attempts and all(line.startswith("time=") for line in attempts),
              attempts[:2])
        check("the provider was asked for each model", {"down", "also-down", "up"} <= set(provider.asked),
              provider.asked)
    finally:
        if proc:
            perf.stop_server(proc)
        provider.close()
        shutil.rmtree(root, ignore_errors=True)
    print("FAILED: " + ", ".join(failures) if failures else "ALL PASSED", flush=True)
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())
