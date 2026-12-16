import importlib.machinery, importlib.util, os, unittest

here = os.path.dirname(os.path.abspath(__file__))
loader = importlib.machinery.SourceFileLoader("accounts", os.path.join(here, "..", "accounts"))
spec = importlib.util.spec_from_loader("accounts", loader)
accounts = importlib.util.module_from_spec(spec)
loader.exec_module(accounts)

RULES = [{"match": "^me@live\\.com$", "label": "Live"}, {"match": "@work\\.com$", "label": "Work"}]
SITES = {"wise.com": {"name": "Wise"}, "github.com": {"name": "GitHub"}}


def entry(title, username, url=None, **kw):
    return {"title": title, "username": username, "url": url, "hasPassword": True, **kw}


class Names(unittest.TestCase):
    def plan(self, entries):
        return accounts.propose_names(entries, SITES, RULES, {})

    def test_single_account_has_no_label(self):
        p = self.plan([entry("wise.com (me@live.com)", "me@live.com", "https://wise.com/")])
        self.assertEqual(p["renames"][0]["new"], "Wise")

    def test_two_accounts_get_labels(self):
        p = self.plan([entry("wise.com (me@live.com)", "me@live.com", "https://wise.com/"),
                       entry("wise.com (a@work.com)", "a@work.com", "https://wise.com/")])
        self.assertEqual({r["new"] for r in p["renames"]}, {"Wise - Live", "Wise - Work"})

    def test_duplicates_merge_into_one_account(self):
        p = self.plan([entry("GitHub", "u", "https://github.com/"), entry("GitHub (2)", "u", "https://github.com/")])
        self.assertEqual(p["merges"][0]["new_title"], "GitHub")
        self.assertEqual(p["renames"], [])

    def test_stored_secret_is_left_alone(self):
        p = self.plan([{"title": "Wallet", "username": None, "url": None, "hasPassword": False}])
        self.assertEqual(p["unclear"][0]["title"], "Wallet")


class Audit(unittest.TestCase):
    def rows(self, entries, shared=("^team@",)):
        for e in entries:
            e.setdefault("notes", "")
        old = accounts.subprocess.run
        accounts.subprocess.run = lambda cmd, **k: type("R", (), {"returncode": 0, "stdout": '{"password": "x1Y!long-unique-%s"}' % cmd[-1]})()
        try:
            return {r["title"]: r for r in accounts.analyse(entries, {}, {}, set(), shared)[0]}
        finally:
            accounts.subprocess.run = old

    def test_shared_account_on_a_phone_is_a_top_fix_and_totp_is_not_pushed(self):
        r = self.rows([entry("Shared", "team@x.com", "https://x.com/", notes="sms to +61400000000"),
                       entry("Mine", "me@x.com", "https://y.com/")])
        self.assertTrue(any("SHARED" in t for t in r["Shared"]["todo"]))
        self.assertGreater(r["Shared"]["score"], 60)
        self.assertEqual(r["Mine"]["todo"], [])

    def test_reuse_is_not_a_finding(self):
        accounts.subprocess  # same password for both
        old = accounts.subprocess.run
        accounts.subprocess.run = lambda cmd, **k: type("R", (), {"returncode": 0, "stdout": '{"password": "abc"}'})()
        try:
            es = [entry("A", "me@x.com", "https://a.com/", notes=""), entry("B", "me@x.com", "https://b.com/", notes="")]
            rows, by_hash = accounts.analyse(es, {}, {}, set(), ())
        finally:
            accounts.subprocess.run = old
        self.assertTrue(all(r["score"] == 0 and r["todo"] == [] for r in rows))
        self.assertEqual(len(by_hash), 1)


class TwoFA(unittest.TestCase):
    def todo(self, notes):
        old = accounts.subprocess.run
        accounts.subprocess.run = lambda cmd, **k: type("R", (), {"returncode": 0, "stdout": '{"password": "x"}'})()
        try:
            e = entry("A", "me@x.com", "https://a.com/", notes=notes, hasTotp=True)
            return accounts.analyse([e], {}, {}, set(), ())[0][0]["todo"]
        finally:
            accounts.subprocess.run = old

    def test_recovery_codes_only_where_2fa_is_enforced(self):
        self.assertEqual(self.todo("x\n2fa: off"), [])
        self.assertTrue(any("recovery" in t for t in self.todo("2fa: on")))
        self.assertTrue(any("recovery" in t for t in self.todo("2fa: forced")))
        self.assertTrue(any("check" in t for t in self.todo("")))


class Merge(unittest.TestCase):
    def src(self, title, **kw):
        base = {"title": title, "username": "u", "password": "p1", "url": None, "notes": "", "totp_seed": None, "recovery": [], "fields": {}}
        return {**base, **kw}

    def test_secrets_are_never_dropped(self):
        a = self.src("A", totp_seed="SEED1", recovery=["r1"], notes="n1")
        b = self.src("A (2)", password="p2", totp_seed="SEED2", recovery=["r2"], notes="n2")
        m = accounts.merged_content([a, b])
        self.assertEqual(m["password"], "p1")
        self.assertEqual(m["totp_seed"], "SEED1")
        self.assertEqual(set(m["recovery"]), {"r1", "r2"})
        self.assertIn("n1", m["notes"]); self.assertIn("n2", m["notes"])
        self.assertEqual(m["secret_fields"], {"old-password-1": "p2", "old-totp-seed-1": "SEED2"})
        self.assertEqual(len(m["conflicts"]), 2)




class Apply(unittest.TestCase):
    def setUp(self):
        import json, shutil, tempfile
        self.tmp = tempfile.mkdtemp()
        shutil.copy(os.path.join(here, "fake_vault"), os.path.join(self.tmp, "vault"))
        self.db = os.path.join(self.tmp, "db.json")
        self.kdbx = os.path.join(self.tmp, "vault.kdbx")
        open(self.kdbx, "wb").write(accounts.KDBX_MAGIC + b"encrypted")
        json.dump({"GitHub": {"username": "u", "password": "p1", "totp_seed": "S1", "recovery": ["r1"], "fields": {}},
                   "GitHub (2)": {"username": "u", "password": "p2", "notes": "copy", "recovery": ["r2"], "fields": {}},
                   "wise.com (me@live.com)": {"username": "me@live.com", "password": "pw", "url": "https://wise.com/", "recovery": [], "fields": {}}},
                  open(self.db, "w"))
        os.environ.update({"PATH": self.tmp + os.pathsep + os.environ["PATH"], "FAKE_VAULT": self.db, "FAKE_VAULT_FILE": self.kdbx})
        accounts.BACKUPS = os.path.join(self.tmp, "backups")
        self.plan = {"renames": [{"old": "wise.com (me@live.com)", "new": "Wise"}],
                     "merges": [{"new_title": "GitHub", "from": ["GitHub", "GitHub (2)"]}], "delete_entries": []}

    def state(self):
        import json
        return json.load(open(self.db))

    def test_dry_run_changes_nothing(self):
        with self.assertRaises(SystemExit):
            accounts.apply_plan(self.plan, yes=False)
        self.assertIn("GitHub (2)", self.state())
        self.assertFalse(os.path.exists(accounts.BACKUPS))

    def test_apply_backs_up_merges_and_renames(self):
        accounts.apply_plan(self.plan, yes=True)
        db = self.state()
        self.assertEqual(set(db), {"GitHub", "Wise"})
        self.assertEqual(db["GitHub"]["password"], "p1")
        self.assertEqual(set(db["GitHub"]["recovery"]), {"r1", "r2"})
        self.assertEqual(db["GitHub"]["fields"]["old-password-1"], "p2")
        self.assertEqual(db["Wise"]["password"], "pw")
        self.assertEqual(len(os.listdir(accounts.BACKUPS)), 4)  # one verified backup per write

    def test_every_write_is_backed_up_and_verified(self):
        accounts.put_entry("GitHub", append_notes="2fa: off")
        self.assertEqual(len(os.listdir(accounts.BACKUPS)), 1)
        b = os.path.join(accounts.BACKUPS, os.listdir(accounts.BACKUPS)[0])
        self.assertEqual(open(b, "rb").read(), open(self.kdbx, "rb").read())
        accounts.vault_write("delete", "GitHub (2)")
        self.assertEqual(len(os.listdir(accounts.BACKUPS)), 2)

    def test_failing_backup_blocks_the_write(self):
        for breakage in ("missing", "bad_header", "empty"):
            with self.subTest(breakage):
                if breakage == "missing":
                    os.remove(self.kdbx)
                else:
                    open(self.kdbx, "wb").write(b"" if breakage == "empty" else b"not keepass at all")
                before = self.state()
                with self.assertRaises(SystemExit) as cm:
                    accounts.put_entry("GitHub", username="changed")
                self.assertIn("refusing to write", str(cm.exception))
                with self.assertRaises(SystemExit):
                    accounts.vault_write("delete", "GitHub")
                self.assertEqual(self.state(), before)

    def test_backup_follows_a_symlinked_vault(self):
        real = os.path.join(self.tmp, "icloud.kdbx")
        os.replace(self.kdbx, real)
        os.symlink(real, self.kdbx)
        b = accounts.backup_vault()
        self.assertEqual(open(b, "rb").read(), open(real, "rb").read())

    def test_notes_are_never_json_wrapped(self):
        db = self.state(); db["GitHub"]["notes"] = "first"
        import json; json.dump(db, open(self.db, "w"))
        self.assertEqual(accounts.read_notes("GitHub"), "first")
        accounts.put_entry("GitHub", append_notes='{"notes": "second", "title": "GitHub"}')
        self.assertEqual(self.state()["GitHub"]["notes"], "first\nsecond")
        accounts.put_entry("GitHub", notes='{\n  "notes": "plain",\n  "title": "GitHub"\n}')
        self.assertEqual(self.state()["GitHub"]["notes"], "plain")

    def test_refuses_missing_entry(self):
        self.plan["renames"][0]["old"] = "nope"
        with self.assertRaises(SystemExit):
            accounts.apply_plan(self.plan, yes=True)
        self.assertIn("wise.com (me@live.com)", self.state())


class Help(unittest.TestCase):
    """--help prints usage and reads nothing: no Keychain, no Messages database."""

    def run_script(self, name, *args):
        import subprocess, sys, tempfile
        with tempfile.TemporaryDirectory() as tmp:
            log = os.path.join(tmp, "security.log")
            with open(os.path.join(tmp, "security"), "w") as f:
                f.write(f"#!/bin/sh\necho called >> {log}\nexit 1\n")
            os.chmod(os.path.join(tmp, "security"), 0o755)
            env = dict(os.environ, HOME=tmp, PATH=f"{tmp}:/usr/bin:/bin")
            out = subprocess.run([sys.executable, "-I", os.path.join(here, "..", name), *args], env=env,
                                 capture_output=True, text=True, timeout=30)
            return out, os.path.exists(log)

    def test_recent_codes_help(self):
        out, _ = self.run_script("recent-codes", "--help")
        self.assertEqual(out.returncode, 0, out.stderr)
        self.assertIn("Usage: recent-codes", out.stdout)


if __name__ == "__main__":
    unittest.main()
