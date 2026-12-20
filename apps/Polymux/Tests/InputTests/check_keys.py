#!/usr/bin/env python3
"""Check that E2E keys reach the window only after every app key monitor passed them on, in a fixed order."""

from pathlib import Path
import subprocess
import tempfile


ROOT = Path(__file__).resolve().parents[4]
sources = [
    ROOT / "apps/Polymux/Sources/Views/KeyMonitor.swift",
    Path(__file__).with_name("KeyCheck.swift"),
]

with tempfile.TemporaryDirectory(prefix="polymux-keys-") as directory:
    executable = Path(directory) / "key-check"
    subprocess.run(["swiftc", "-swift-version", "6", "-parse-as-library", "-D", "DEBUG", *map(str, sources),
                    "-o", str(executable)], check=True, timeout=60)
    subprocess.run([str(executable)], check=True, timeout=15)
