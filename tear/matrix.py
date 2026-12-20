"""Check the sweep roster against the flows and expand it into coverage cells.

    python3 tear/matrix.py                    counts per slice
    python3 tear/matrix.py --slice 04 --csv   every cell of one slice
    python3 tear/matrix.py --csv              every cell
"""

import argparse
import csv
import itertools
import re
import sys
from collections import Counter
from pathlib import Path

HERE = Path(__file__).resolve().parent

# Environment axes. Each platform lists its own sizes; everything else is shared per platform.
SIZES = {
    "Mac": ["min 780x720", "default 1060x760", "wide 1440x900", "tall 820x1200", "threshold-1", "threshold+1"],
    "iPhone": ["compact"],
    "iPad": ["full", "2/3", "1/2", "1/3 compact"],
}
ORIENT = {"Mac": ["n/a"], "iPhone": ["portrait", "landscape"], "iPad": ["portrait", "landscape"]}
ACCESS = {
    "Mac": ["default", "reduce-motion", "increase-contrast"],
    "iPhone": ["default", "reduce-motion", "increase-contrast", "type-xxxl"],
    "iPad": ["default", "reduce-motion", "increase-contrast", "type-xxxl"],
}
APPEARANCE = ["light", "dark"]
GEOMETRY_SLICES = {"15": "Mac", "16": "touch"}
BLOCKED = {"iPhone": "CoreSimulator mismatch: simctl hangs (see channel.md)", "iPad": "CoreSimulator mismatch: simctl hangs (see channel.md)"}


def roster():
    slices, parked = {}, []
    for block in (HERE / "slices.md").read_text().split("\n## ")[1:]:
        heading, flows, *body = block.splitlines()
        names = [] if flows.strip() == "-" else flows.split()
        if heading.startswith("Parked"):
            parked = names
            continue
        owner, title = heading.split(" ", 1)
        rules = [line for line in body if re.match(r"\d+\. ", line)]
        if owner in slices or not re.fullmatch(r"\d\d", owner):
            raise ValueError(f"invalid or duplicate slice: {owner}")
        if len(rules) < 5 or any(not r.startswith(f"{i}. ") for i, r in enumerate(rules, 1)):
            raise ValueError(f"{owner}: expected at least five numbered races")
        slices[owner] = (title, names, rules)
    seen = Counter(f for _, flows, _ in slices.values() for f in flows) + Counter(parked)
    expected = Counter(p.stem for p in (HERE.parent / "e2e/flows").glob("*.js"))
    if seen != expected:
        raise ValueError(f"missing {expected - seen}; unknown or repeated {seen - expected}")
    if not 12 <= len(slices) <= 16:
        raise ValueError("expected 12-16 slices")
    return slices, parked


def cells(owner, flows, rules):
    for flow in flows:
        yield (owner, flow + ".js", "E2E only", "Mac", "script", "-", "-", "-", "")
    for platform in SIZES:
        if owner == "15" and platform != "Mac" or owner == "16" and platform == "Mac":
            continue
        for size, orient, look, access in itertools.product(SIZES[platform], ORIENT[platform], APPEARANCE, ACCESS[platform]):
            for i, rule in enumerate(rules, 1):
                reason = BLOCKED.get(platform, "")
                if platform != "Mac" and owner == "11" and i in (4, 5):
                    reason = "Mac-only global shortcut recorder" if i == 4 else "Mac-only Sparkle updater"
                yield (owner, rule, "Blocked" if reason else "Assigned", platform, size, orient, look, access, reason)


def main():
    slices, parked = roster()
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--slice", choices=slices)
    parser.add_argument("--csv", action="store_true")
    args = parser.parse_args()
    writer = csv.writer(sys.stdout)
    if args.csv:
        writer.writerow(["slice", "case", "status", "platform", "size", "orientation", "appearance", "access", "reason"])
    counts = Counter()
    for owner, (_, flows, rules) in slices.items():
        if args.slice and args.slice != owner:
            continue
        for row in cells(owner, flows, rules):
            counts[row[2]] += 1
            if args.csv:
                writer.writerow(row)
    if not args.csv:
        print(", ".join(f"{k}: {v}" for k, v in counts.items()), f"| parked flows: {len(parked)}")


if __name__ == "__main__":
    main()
