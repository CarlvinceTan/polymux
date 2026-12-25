import importlib.util
import json
from pathlib import Path
import tempfile
import unittest


def load_module(name, filename):
    path = Path(__file__).resolve().parent / filename
    spec = importlib.util.spec_from_file_location(name, path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


pin_check = load_module("pin_check", "pin-check.py")


def write_fixture(
    root,
    *,
    keepass_version="0.15.0",
    keepass_source=None,
    vault_keepass_dep='keepass = { version = "=0.15.0", path = "../keepass" }',
    ring_version="0.17.14",
    reqwest_version="0.12.28",
    sqlite_vec_version="0.1.6",
    ts_version="6.0.3",
):
    (root / "apps/rust/keepass").mkdir(parents=True, exist_ok=True)
    (root / "apps/rust/vault").mkdir(parents=True, exist_ok=True)
    (root / "apps/site").mkdir(parents=True, exist_ok=True)

    (root / "apps/rust/keepass/Cargo.toml").write_text(
        f'[package]\nname = "keepass"\nversion = "{keepass_version}"\n'
    )
    (root / "apps/rust/vault/Cargo.toml").write_text(
        f'[package]\nname = "polymux-vault"\nversion = "0.1.0"\n\n[dependencies]\n{vault_keepass_dep}\n'
    )
    source_line = f'source = "{keepass_source}"\n' if keepass_source else ""
    (root / "apps/rust/vault/Cargo.lock").write_text(
        "version = 4\n\n"
        f'[[package]]\nname = "keepass"\nversion = "{keepass_version}"\n{source_line}\n'
        f'[[package]]\nname = "ring"\nversion = "{ring_version}"\n'
        'source = "registry+https://github.com/rust-lang/crates.io-index"\n\n'
        f'[[package]]\nname = "reqwest"\nversion = "{reqwest_version}"\n'
        'source = "registry+https://github.com/rust-lang/crates.io-index"\n\n'
        f'[[package]]\nname = "sqlite-vec"\nversion = "{sqlite_vec_version}"\n'
        'source = "registry+https://github.com/rust-lang/crates.io-index"\n'
    )
    (root / "apps/site/package-lock.json").write_text(
        json.dumps(
            {
                "name": "@polymux/site",
                "lockfileVersion": 3,
                "packages": {
                    "": {"name": "@polymux/site"},
                    "node_modules/typescript": {"version": ts_version},
                },
            }
        )
    )


class PinCheckTests(unittest.TestCase):
    def test_real_repository_passes(self):
        repo_root = Path(__file__).resolve().parent.parent
        errors = pin_check.check_pins(repo_root)
        self.assertEqual(errors, [])

    def test_valid_fixture_passes(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            write_fixture(root)
            self.assertEqual(pin_check.check_pins(root), [])

    def test_rejects_registry_keepass_or_bump(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            write_fixture(
                root,
                keepass_version="0.18.0",
                keepass_source="registry+https://github.com/rust-lang/crates.io-index",
            )
            errors = pin_check.check_pins(root)
            self.assertTrue(any("keepass" in e and "0.18.0" in e for e in errors))
            self.assertTrue(any("no registry source" in e for e in errors))

    def test_rejects_ring_reqwest_sqlite_vec_and_typescript_drift(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            write_fixture(
                root,
                ring_version="0.17.15",
                reqwest_version="0.13.0",
                sqlite_vec_version="0.1.7",
                ts_version="6.0.4",
            )
            errors = pin_check.check_pins(root)
            self.assertTrue(any("ring" in e for e in errors))
            self.assertTrue(any("reqwest" in e for e in errors))
            self.assertTrue(any("sqlite-vec" in e for e in errors))
            self.assertTrue(any("typescript" in e for e in errors))


if __name__ == "__main__":
    unittest.main()
