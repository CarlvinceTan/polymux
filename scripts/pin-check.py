#!/usr/bin/env python3
"""Verify pinned Rust and TypeScript dependency versions across lockfiles.

Fails unless:
- keepass is 0.15.0 as a path dependency on apps/rust/keepass (no registry source)
- ring is 0.17.14
- reqwest is 0.12.x
- sqlite-vec is 0.1.6
- TypeScript in apps/site/package-lock.json is 6.0.3
"""

import argparse
import json
from pathlib import Path
import re
import sys

try:
    import tomllib
except ModuleNotFoundError:  # Python < 3.11 fallback
    tomllib = None


REPO_ROOT = Path(__file__).resolve().parent.parent
SKIP_DIRS = frozenset({".git", ".build", ".worktrees", "target", "node_modules", "dist"})

PINNED_KEEPASS = "0.15.0"
PINNED_RING = "0.17.14"
PINNED_REQWEST_PREFIX = "0.12."
PINNED_SQLITE_VEC = "0.1.6"
PINNED_TYPESCRIPT = "6.0.3"


def parse_cargo_lock(path):
    """Return a list of dicts for each [[package]] entry in a Cargo.lock."""
    raw = path.read_bytes()
    if tomllib is not None:
        data = tomllib.loads(raw.decode("utf-8"))
        packages = data.get("package", [])
        return packages if isinstance(packages, list) else []

    packages = []
    current = None
    for line in raw.decode("utf-8").splitlines():
        stripped = line.strip()
        if stripped == "[[package]]":
            if current is not None:
                packages.append(current)
            current = {}
            continue
        if current is None or not stripped or stripped.startswith("#") or stripped.startswith("["):
            continue
        match = re.match(r'^([A-Za-z0-9_-]+)\s*=\s*"([^"]*)"', stripped)
        if match:
            current[match.group(1)] = match.group(2)
    if current is not None:
        packages.append(current)
    return packages


def parse_toml(path):
    raw = path.read_bytes()
    if tomllib is not None:
        return tomllib.loads(raw.decode("utf-8"))

    data = {}
    section = data
    for line in raw.decode("utf-8").splitlines():
        stripped = line.strip()
        if not stripped or stripped.startswith("#"):
            continue
        sec = re.match(r"^\[([^\]]+)\]$", stripped)
        if sec:
            section = data
            for part in sec.group(1).split("."):
                section = section.setdefault(part.strip(), {})
            continue
        inline = re.match(r'^([A-Za-z0-9_-]+)\s*=\s*\{(.+)\}$', stripped)
        if inline:
            table = {}
            for item in re.finditer(r'([A-Za-z0-9_-]+)\s*=\s*"([^"]*)"', inline.group(2)):
                table[item.group(1)] = item.group(2)
            section[inline.group(1)] = table
            continue
        scalar = re.match(r'^([A-Za-z0-9_-]+)\s*=\s*"([^"]*)"', stripped)
        if scalar:
            section[scalar.group(1)] = scalar.group(2)
    return data


def find_files(root, filename):
    found = []
    root = Path(root)

    def walk(directory):
        for entry in sorted(directory.iterdir()):
            if entry.is_symlink():
                continue
            if entry.is_dir():
                if entry.name in SKIP_DIRS:
                    continue
                walk(entry)
            elif entry.name == filename:
                found.append(entry)

    walk(root)
    return found


def check_pins(root):
    root = Path(root).resolve()
    errors = []

    lockfiles = find_files(root, "Cargo.lock")
    if not lockfiles:
        errors.append("no Cargo.lock files found")

    seen = {
        "keepass": set(),
        "ring": set(),
        "reqwest": set(),
        "sqlite-vec": set(),
    }

    for lockfile in lockfiles:
        rel = lockfile.relative_to(root).as_posix()
        try:
            packages = parse_cargo_lock(lockfile)
        except Exception as exc:
            errors.append(f"{rel}: failed to parse Cargo.lock: {exc}")
            continue
        for pkg in packages:
            name = pkg.get("name")
            version = pkg.get("version", "")
            source = pkg.get("source")
            if name == "keepass":
                seen["keepass"].add(rel)
                if version != PINNED_KEEPASS:
                    errors.append(f"{rel}: keepass is {version!r}, expected {PINNED_KEEPASS!r}")
                if source:
                    errors.append(
                        f"{rel}: keepass has source {source!r}; must be a path dependency with no registry source"
                    )
            elif name == "ring":
                seen["ring"].add(rel)
                if version != PINNED_RING:
                    errors.append(f"{rel}: ring is {version!r}, expected {PINNED_RING!r}")
            elif name == "reqwest":
                seen["reqwest"].add(rel)
                if not version.startswith(PINNED_REQWEST_PREFIX):
                    errors.append(f"{rel}: reqwest is {version!r}, expected {PINNED_REQWEST_PREFIX}x")
            elif name == "sqlite-vec":
                seen["sqlite-vec"].add(rel)
                if version != PINNED_SQLITE_VEC:
                    errors.append(f"{rel}: sqlite-vec is {version!r}, expected {PINNED_SQLITE_VEC!r}")

    for crate, files in seen.items():
        if not files:
            errors.append(f"pinned crate {crate!r} not found in any Cargo.lock")

    # Verify the vendored keepass crate and path dependency declarations.
    vendored_dir = (root / "apps" / "rust" / "keepass").resolve()
    vendored_manifest = vendored_dir / "Cargo.toml"
    if not vendored_manifest.is_file():
        errors.append("apps/rust/keepass/Cargo.toml is missing")
    else:
        try:
            vendored = parse_toml(vendored_manifest)
        except Exception as exc:
            errors.append(f"apps/rust/keepass/Cargo.toml: failed to parse: {exc}")
        else:
            pkg = vendored.get("package", {})
            if pkg.get("name") != "keepass" or pkg.get("version") != PINNED_KEEPASS:
                errors.append(
                    f"apps/rust/keepass/Cargo.toml: expected keepass {PINNED_KEEPASS}, "
                    f"got {pkg.get('name')!r} {pkg.get('version')!r}"
                )

    keepass_dependents = 0
    for manifest in find_files(root, "Cargo.toml"):
        if manifest.resolve() == vendored_manifest:
            continue
        rel = manifest.relative_to(root).as_posix()
        try:
            doc = parse_toml(manifest)
        except Exception as exc:
            errors.append(f"{rel}: failed to parse Cargo.toml: {exc}")
            continue
        for section_name in ("dependencies", "dev-dependencies", "build-dependencies"):
            deps = doc.get(section_name)
            if not isinstance(deps, dict) or "keepass" not in deps:
                continue
            keepass_dependents += 1
            spec = deps["keepass"]
            if not isinstance(spec, dict):
                errors.append(
                    f"{rel}: [{section_name}] keepass must be a path dependency on apps/rust/keepass"
                )
                continue
            dep_path = spec.get("path")
            dep_version = spec.get("version")
            if not dep_path:
                errors.append(f"{rel}: [{section_name}] keepass is missing path to apps/rust/keepass")
            else:
                resolved = (manifest.parent / dep_path).resolve()
                if resolved != vendored_dir:
                    errors.append(
                        f"{rel}: [{section_name}] keepass path {dep_path!r} resolves to {resolved}, "
                        f"expected {vendored_dir}"
                    )
            if dep_version not in (f"={PINNED_KEEPASS}", PINNED_KEEPASS):
                errors.append(
                    f"{rel}: [{section_name}] keepass version is {dep_version!r}, expected '={PINNED_KEEPASS}'"
                )

    if keepass_dependents == 0:
        errors.append("no Cargo.toml declares a path dependency on apps/rust/keepass")

    # Verify TypeScript in apps/site/package-lock.json.
    site_lock = root / "apps" / "site" / "package-lock.json"
    if not site_lock.is_file():
        errors.append("apps/site/package-lock.json is missing")
    else:
        try:
            lock_data = json.loads(site_lock.read_text(encoding="utf-8"))
        except Exception as exc:
            errors.append(f"apps/site/package-lock.json: failed to parse JSON: {exc}")
        else:
            packages = lock_data.get("packages")
            if not isinstance(packages, dict):
                errors.append("apps/site/package-lock.json: missing 'packages' map")
            else:
                ts_entry = packages.get("node_modules/typescript")
                if not isinstance(ts_entry, dict):
                    errors.append("apps/site/package-lock.json: missing node_modules/typescript")
                elif ts_entry.get("version") != PINNED_TYPESCRIPT:
                    errors.append(
                        f"apps/site/package-lock.json: typescript is {ts_entry.get('version')!r}, "
                        f"expected {PINNED_TYPESCRIPT!r}"
                    )
                for key, entry in packages.items():
                    if key.endswith("/node_modules/typescript") and isinstance(entry, dict):
                        if entry.get("version") != PINNED_TYPESCRIPT:
                            errors.append(
                                f"apps/site/package-lock.json: {key} is {entry.get('version')!r}, "
                                f"expected {PINNED_TYPESCRIPT!r}"
                            )

    return errors


def main(argv=None):
    parser = argparse.ArgumentParser(description="Verify pinned dependency versions across lockfiles.")
    parser.add_argument("--root", default=str(REPO_ROOT), help="Repository root to inspect.")
    args = parser.parse_args(argv)

    errors = check_pins(args.root)
    if errors:
        for err in errors:
            print(f"pin-check: FAIL: {err}", file=sys.stderr)
        return 1
    print(
        "pin-check: OK "
        f"(keepass={PINNED_KEEPASS} path=apps/rust/keepass, ring={PINNED_RING}, "
        f"reqwest={PINNED_REQWEST_PREFIX}x, sqlite-vec={PINNED_SQLITE_VEC}, "
        f"typescript={PINNED_TYPESCRIPT})"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
