#!/usr/bin/env python3
"""Compare scripts/perf.sh output against scripts/perf-baseline.json.

Deterministic footprint metrics (binary_bytes, db_bytes, and RSS) and the
in-process divan benches (gate dispatch, decision cache, proxy bound check,
secret lookup; medians of repeated runs, +100% plus 200 ns) fail when they
regress past a fixed threshold. Wall-clock latency, CPU, loopback p95/p99, the
gate round trip and the disk-backed event enqueue are advisory only.
"""

import argparse
import json
import os
import platform
from pathlib import Path
import sys


REPO_ROOT = Path(__file__).resolve().parent.parent
DEFAULT_BASELINE = REPO_ROOT / "scripts" / "perf-baseline.json"

GATED_METRICS = (
    "binary_bytes",
    "db_bytes",
    "rss_idle_mib",
    "rss_peak_1_mib",
    "rss_peak_10_mib",
    "rss_peak_50_mib",
    "bench_gate_dispatch_cached_ns",
    "bench_decision_cache_hit_ns",
    "bench_proxy_bound_check_credential_ns",
    "bench_proxy_bound_check_vault_ns",
    "bench_proxy_bound_check_miss_ns",
    "bench_secret_warm_lookup_durable_ns",
    "bench_secret_warm_lookup_ephemeral_ns",
)

BENCH_THRESHOLD = 1.0
BENCH_SLACK_NS = 200.0

PLATFORM_INDEPENDENT_METRICS = frozenset({"db_bytes"})

DEFAULT_THRESHOLDS = {
    "binary_bytes": 0.15,
    "db_bytes": 0.15,
    "rss_idle_mib": 0.25,
    "rss_peak_1_mib": 0.25,
    "rss_peak_10_mib": 0.25,
    "rss_peak_50_mib": 0.25,
    **dict.fromkeys(GATED_METRICS[6:], BENCH_THRESHOLD),
}


def current_platform():
    ci = "-ci" if os.environ.get("GITHUB_ACTIONS") == "true" else ""
    return f"{platform.system().lower()}-{platform.machine().lower()}{ci}"


def parse_output(text):
    mode = None
    metrics = {}
    errors = []
    for lineno, raw in enumerate(text.splitlines(), 1):
        line = raw.strip()
        if not line or line.startswith("#"):
            continue
        if "=" not in line:
            errors.append(f"line {lineno}: expected name=value, got {line!r}")
            continue
        key, value = line.split("=", 1)
        key = key.strip()
        value = value.strip()
        if key == "mode":
            mode = value
            continue
        try:
            metrics[key] = float(value)
        except ValueError:
            errors.append(f"line {lineno}: non-numeric value for {key}: {value!r}")
    if mode != "scripted-only":
        errors.append(f"expected mode=scripted-only, got {mode!r}")
    return mode, metrics, errors


def select_baseline(document, target_platform):
    """Return (baseline_metrics, platform_matched, source_label)."""
    platforms = document.get("platforms")
    if isinstance(platforms, dict) and target_platform in platforms and isinstance(platforms[target_platform], dict):
        return platforms[target_platform], True, f"platforms.{target_platform}"
    recorded_platform = document.get("platform")
    metrics = document.get("metrics") if isinstance(document.get("metrics"), dict) else {}
    if recorded_platform in (None, "", "unrecorded", target_platform):
        return metrics, True, recorded_platform or "metrics"
    return metrics, False, str(recorded_platform)


def fmt_number(value):
    if value is None:
        return "n/a"
    if float(value).is_integer():
        return str(int(value))
    return f"{value:.3f}".rstrip("0").rstrip(".")


def evaluate(metrics, document, target_platform=None, require_baseline=False):
    target = target_platform or current_platform()
    thresholds = dict(DEFAULT_THRESHOLDS)
    if isinstance(document.get("thresholds"), dict):
        for key, value in document["thresholds"].items():
            if isinstance(value, (int, float)):
                thresholds[key] = float(value)

    baseline_metrics, platform_matched, source = select_baseline(document, target)
    failures = []
    lines = [
        f"perf-gate: mode=scripted-only platform={target} baseline={source}",
    ]
    if not platform_matched:
        lines.append(
            f"perf-gate: note: baseline recorded on {source}; gating platform-independent metrics only"
        )

    for name in GATED_METRICS:
        if name not in metrics:
            failures.append(f"{name}: missing from perf output")
            lines.append(f"  FAIL     {name:<18} actual=missing")
            continue
        actual = metrics[name]
        base = baseline_metrics.get(name)
        if not platform_matched and name not in PLATFORM_INDEPENDENT_METRICS:
            lines.append(
                f"  SKIP     {name:<18} actual={fmt_number(actual)} (cross-platform baseline)"
            )
            continue
        if base is None:
            if require_baseline:
                failures.append(f"{name}: baseline not recorded")
                lines.append(f"  FAIL     {name:<18} actual={fmt_number(actual)} baseline=null")
            else:
                lines.append(
                    f"  SKIP     {name:<18} actual={fmt_number(actual)} (baseline unrecorded)"
                )
            continue
        base = float(base)
        threshold = thresholds.get(name, 0.25)
        limit = base * (1.0 + threshold) + (BENCH_SLACK_NS if name.startswith("bench_") else 0.0)
        delta_pct = ((actual - base) / base * 100.0) if base > 0 else (0.0 if actual == 0 else float("inf"))
        if actual > limit:
            failures.append(
                f"{name}: {fmt_number(actual)} exceeds limit {fmt_number(limit)} "
                f"(baseline {fmt_number(base)}, +{threshold * 100:.0f}%)"
            )
            lines.append(
                f"  FAIL     {name:<18} actual={fmt_number(actual):<12} "
                f"baseline={fmt_number(base):<12} delta={delta_pct:+.1f}% limit={fmt_number(limit)}"
            )
        else:
            lines.append(
                f"  PASS     {name:<18} actual={fmt_number(actual):<12} "
                f"baseline={fmt_number(base):<12} delta={delta_pct:+.1f}% limit={fmt_number(limit)}"
            )

    advisory_keys = [key for key in metrics if key not in GATED_METRICS]
    for name in advisory_keys:
        actual = metrics[name]
        base = baseline_metrics.get(name) if platform_matched else None
        if base is not None and float(base) > 0:
            delta_pct = (actual - float(base)) / float(base) * 100.0
            lines.append(
                f"  ADVISORY {name:<18} actual={fmt_number(actual):<12} "
                f"baseline={fmt_number(float(base)):<12} delta={delta_pct:+.1f}%"
            )
        else:
            lines.append(f"  ADVISORY {name:<18} actual={fmt_number(actual)}")

    return len(failures) == 0, lines, failures


def main(argv=None):
    parser = argparse.ArgumentParser(description="Gate deterministic perf.sh metrics against scripts/perf-baseline.json.")
    parser.add_argument("--baseline", default=str(DEFAULT_BASELINE), help="Path to perf-baseline.json.")
    parser.add_argument("--input", help="File with perf.sh output (defaults to stdin).")
    parser.add_argument("--platform", help="Override platform tag (e.g. linux-x86_64).")
    parser.add_argument(
        "--require-baseline",
        action="store_true",
        help="Fail if any gated metric has a null baseline value.",
    )
    parser.add_argument(
        "--report-only",
        action="store_true",
        help="Print the comparison and what would fail, but always exit 0.",
    )
    args = parser.parse_args(argv)

    raw_text = Path(args.input).read_text() if args.input else sys.stdin.read()
    _, metrics, parse_errors = parse_output(raw_text)
    if parse_errors:
        for err in parse_errors:
            print(f"perf-gate: {err}", file=sys.stderr)
        return 1

    baseline_path = Path(args.baseline)
    try:
        document = json.loads(baseline_path.read_text())
    except (OSError, ValueError) as exc:
        print(f"perf-gate: cannot read baseline {baseline_path}: {exc}", file=sys.stderr)
        return 1

    ok, lines, failures = evaluate(
        metrics,
        document,
        target_platform=args.platform,
        require_baseline=args.require_baseline,
    )
    for line in lines:
        print(line)
    if not ok:
        label = "WOULD FAIL (report-only)" if args.report_only else "FAIL"
        for failure in failures:
            print(f"perf-gate: {label}: {failure}", file=sys.stderr)
        return 0 if args.report_only else 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
