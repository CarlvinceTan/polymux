import importlib.util
import json
from pathlib import Path
import tempfile
import unittest
from unittest import mock


def load_module(name, filename):
    path = Path(__file__).resolve().parent / filename
    spec = importlib.util.spec_from_file_location(name, path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


perf_gate = load_module("perf_gate", "perf-gate.py")


SAMPLE_OUTPUT = """mode=scripted-only
binary_bytes=10000000
vault_open_ms=42.5
rss_idle_mib=20.0
rss_peak_1_mib=40.0
rss_peak_10_mib=80.0
rss_peak_50_mib=200.0
cpu_per_turn_s=0.1234
read_p50_ms=1.2
read_p95_ms=3.4
cold_start_ms=120.0
first_token_ms=15.0
send_ms=2.5
sidebar_p95_ms=4.1
db_bytes=500000
""" + "".join(f"{name}=1000.0\n" for name in perf_gate.GATED_METRICS if name.startswith("bench_"))


def sample_baseline(platform_tag="linux-x86_64"):
    metrics = {
        "binary_bytes": 10000000,
        "vault_open_ms": 40.0,
        "rss_idle_mib": 20.0,
        "rss_peak_1_mib": 40.0,
        "rss_peak_10_mib": 80.0,
        "rss_peak_50_mib": 200.0,
        "cpu_per_turn_s": 0.1,
        "read_p50_ms": 1.0,
        "read_p95_ms": 3.0,
        "cold_start_ms": 100.0,
        "first_token_ms": 10.0,
        "send_ms": 2.0,
        "sidebar_p95_ms": 4.0,
        "db_bytes": 500000,
        **{name: 1000.0 for name in perf_gate.GATED_METRICS if name.startswith("bench_")},
    }
    return {
        "mode": "scripted-only",
        "platform": platform_tag,
        "reps": 5,
        "thresholds": dict(perf_gate.DEFAULT_THRESHOLDS),
        "metrics": dict(metrics),
        "platforms": {platform_tag: dict(metrics)},
    }


class PerfGateTests(unittest.TestCase):
    def test_fails_when_a_microbench_more_than_doubles(self):
        slow = SAMPLE_OUTPUT.replace("bench_gate_dispatch_cached_ns=1000.0", "bench_gate_dispatch_cached_ns=2500.0")
        _, metrics, _ = perf_gate.parse_output(slow)
        ok, _, failures = perf_gate.evaluate(metrics, sample_baseline(), target_platform="linux-x86_64")
        self.assertFalse(ok)
        self.assertEqual(len(failures), 1)
        self.assertIn("bench_gate_dispatch_cached_ns", failures[0])

    def test_passes_within_threshold(self):
        _, metrics, errors = perf_gate.parse_output(SAMPLE_OUTPUT)
        self.assertEqual(errors, [])
        ok, lines, failures = perf_gate.evaluate(
            metrics, sample_baseline(), target_platform="linux-x86_64"
        )
        self.assertTrue(ok, failures)
        self.assertEqual(failures, [])
        self.assertTrue(any("ADVISORY" in line and "read_p95_ms" in line for line in lines))

    def test_fails_when_deterministic_metric_exceeds_threshold(self):
        _, metrics, errors = perf_gate.parse_output(SAMPLE_OUTPUT)
        self.assertEqual(errors, [])
        metrics["binary_bytes"] = 12000000  # +20% > +15%
        metrics["rss_peak_50_mib"] = 260.0  # +30% > +25%
        ok, _, failures = perf_gate.evaluate(
            metrics, sample_baseline(), target_platform="linux-x86_64"
        )
        self.assertFalse(ok)
        self.assertEqual(len(failures), 2)
        self.assertTrue(any("binary_bytes" in item for item in failures))
        self.assertTrue(any("rss_peak_50_mib" in item for item in failures))

    def test_advisory_latency_and_loopback_p99_never_fail(self):
        text = SAMPLE_OUTPUT + "loopback_p99_ms=9999.0\n"
        _, metrics, errors = perf_gate.parse_output(text)
        self.assertEqual(errors, [])
        metrics["vault_open_ms"] = 5000.0
        metrics["read_p95_ms"] = 5000.0
        metrics["sidebar_p95_ms"] = 5000.0
        metrics["cold_start_ms"] = 5000.0
        metrics["first_token_ms"] = 5000.0
        metrics["send_ms"] = 5000.0
        metrics["cpu_per_turn_s"] = 99.0
        ok, lines, failures = perf_gate.evaluate(
            metrics, sample_baseline(), target_platform="linux-x86_64"
        )
        self.assertTrue(ok, failures)
        self.assertTrue(any("loopback_p99_ms" in line and "ADVISORY" in line for line in lines))

    def test_rejects_missing_mode_header(self):
        body = "\n".join(SAMPLE_OUTPUT.splitlines()[1:])
        _, _, errors = perf_gate.parse_output(body)
        self.assertTrue(any("mode=scripted-only" in err for err in errors))

    def test_unrecorded_baseline_skips_unless_required(self):
        baseline = sample_baseline()
        baseline["platform"] = "unrecorded"
        baseline["platforms"] = {}
        baseline["metrics"] = dict.fromkeys(baseline["metrics"], None)
        _, metrics, _ = perf_gate.parse_output(SAMPLE_OUTPUT)
        ok, _, failures = perf_gate.evaluate(metrics, baseline, target_platform="linux-x86_64")
        self.assertTrue(ok, failures)
        ok_req, _, failures_req = perf_gate.evaluate(
            metrics, baseline, target_platform="linux-x86_64", require_baseline=True
        )
        self.assertFalse(ok_req)
        self.assertEqual(len(failures_req), len(perf_gate.GATED_METRICS))

    def test_cli_reads_input_and_baseline_files(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            out = root / "perf.out"
            base = root / "baseline.json"
            out.write_text(SAMPLE_OUTPUT)
            base.write_text(json.dumps(sample_baseline("linux-x86_64")))
            code = perf_gate.main(
                ["--input", str(out), "--baseline", str(base), "--platform", "linux-x86_64"]
            )
            self.assertEqual(code, 0)

    def test_report_only_never_fails_but_enforcing_does(self):
        regressed = SAMPLE_OUTPUT.replace("rss_peak_50_mib=200.0", "rss_peak_50_mib=900.0")
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            out = root / "perf.out"
            base = root / "baseline.json"
            out.write_text(regressed)
            base.write_text(json.dumps(sample_baseline("linux-x86_64")))
            args = ["--input", str(out), "--baseline", str(base), "--platform", "linux-x86_64"]
            self.assertEqual(perf_gate.main(args), 1)
            self.assertEqual(perf_gate.main([*args, "--report-only"]), 0)

    def test_ci_runner_has_its_own_platform_tag(self):
        with mock.patch.dict(perf_gate.os.environ, {"GITHUB_ACTIONS": "true"}):
            self.assertTrue(perf_gate.current_platform().endswith("-ci"))
        with mock.patch.dict(perf_gate.os.environ, {}, clear=True):
            self.assertFalse(perf_gate.current_platform().endswith("-ci"))


if __name__ == "__main__":
    unittest.main()
