"""Deploy decisions use isolated HOME, fake CI and fake launchd; never the installed server."""

from contextlib import closing
import os
from pathlib import Path
import shutil
import sqlite3
import subprocess
import tempfile
import unittest

SCRIPT = Path(__file__).with_name("deploy.sh").resolve()


class DeployTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.home = Path(self.temp.name)
        self.state = self.home / ".polymux/deploy"
        self.state.mkdir(parents=True)
        (self.state / "sha").write_text("old\n")
        self.bin = self.home / ".local/bin"
        self.bin.mkdir(parents=True)
        self.executable(self.bin / "polymux", "echo original")
        self.src = self.home / ".polymux/src/scripts"
        (self.src / "lib").mkdir(parents=True)
        (self.src / "lib/drain.sh").write_text(SCRIPT.with_name("lib").joinpath("drain.sh").read_text())
        self.tools = self.home / "tools"
        self.tools.mkdir()
        self.env = dict(os.environ, HOME=str(self.home), PATH=f"{self.tools}:/usr/bin:/bin",
                        POLYMUX_BIN_DIR=str(self.bin), TEST_LOG=str(self.home / "calls"), RESULT="success")
        self.tool("git", '''case "$*" in
          *"remote get-url origin"*) echo https://github.com/example/repo.git ;;
          *"rev-parse FETCH_HEAD"*) echo "${SHA:-new-sha}" ;;
          *"rev-list -n 1"*) echo "$*" >> "$TEST_LOG"; echo "${TAG_SHA:-release-sha}" ;;
          *"merge-base --is-ancestor"*) [ "${BEHIND:-0}" = 1 ] ;;
          *"diff --quiet"*) echo "$*" >> "$TEST_LOG"; [ "${UI_ONLY:-0}" = 1 ] ;;
        esac''')
        self.tool("gh", '''case "$*" in
          *"release view"*) echo "$*" >> "$TEST_LOG"; echo v9.9.9 ;;
          *) echo "$RESULT" ;;
        esac''')
        if not shutil.which("plutil"):
            # Stand in for the macOS plutil field reads, including JSON on stdin.
            self.tool("plutil", '''exec python3 -c 'import json, sys
args = sys.argv[1:]
if len(args) < 4 or args[0] != "-extract":
    sys.exit(1)
try:
    stream = sys.stdin if args[-2:] == ["-o", "-"] and args[-1] == "-" else open(args[-1])
except OSError:
    sys.exit(1)
try:
    value = json.load(stream)
    for part in args[1].split("."):
        value = value[part]
except (ValueError, KeyError, TypeError):
    sys.exit(1)
print(value if isinstance(value, str) else json.dumps(value))' "$@"''')
        self.tool("shlock", 'touch "$2"')
        # The old server is reachable unless a test sets CURL_EXIT.
        self.tool("curl", 'exit "${CURL_EXIT:-0}"')
        self.tool("launchctl", 'echo "launchctl $*" >> "$TEST_LOG"; exit 99')
        self.tool("install", '[ "$1" != -S ] || shift; exec /usr/bin/install "$@"')
        self.executable(self.src / "install.sh", '''echo install >> "$TEST_LOG"
        [ "${DEFER:-0}" = 0 ] || exit 75
        printf 'candidate\n' > "$HOME/.local/bin/polymux"
        exit "${INSTALL_RESULT:-0}"''')

    def executable(self, path, body):
        path.write_text("#!/bin/sh\nset -eu\n" + body + "\n")
        path.chmod(0o755)

    def tool(self, name, body):
        self.executable(self.tools / name, body)

    def deploy(self, **env):
        return subprocess.run(["/bin/sh", str(SCRIPT)], env=dict(self.env, **env),
                              capture_output=True, text=True)

    def test_success_records_verified_installed_commit(self):
        original = (self.bin / "polymux").read_bytes()
        self.executable(self.state / "polymux.prev", "echo stale")
        result = self.deploy()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual((self.state / "sha").read_text().strip(), "new-sha")
        self.assertEqual((self.bin / "polymux").read_text().strip(), "candidate")
        self.assertEqual((self.state / "polymux.prev").read_bytes(), original)
        self.assertTrue(os.access(self.state / "polymux.prev", os.X_OK))
        self.assertFalse((self.state / "lock").exists())

    def stable(self):
        data = self.home / ".polymux/data"
        data.mkdir(parents=True, exist_ok=True)
        (data / "settings.json").write_text('{"settings":{"updateChannel":"stable"}}')

    def test_stable_deploys_the_latest_release_without_dev_ci(self):
        self.stable()
        result = self.deploy(RESULT="failure")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual((self.state / "sha").read_text().strip(), "release-sha")
        self.assertIn("rev-list -n 1 v9.9.9", (self.home / "calls").read_text())

    def test_stable_never_moves_the_server_backwards(self):
        self.stable()
        result = self.deploy(BEHIND="1")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual((self.state / "sha").read_text().strip(), "old")
        self.assertNotIn("install", (self.home / "calls").read_text())

    def test_manual_mode_waits_until_asked(self):
        data = self.home / ".polymux/data"
        data.mkdir(parents=True, exist_ok=True)
        (data / "settings.json").write_text('{"settings":{"updateMode":"manual"}}')
        self.assertEqual(self.deploy().returncode, 0)
        self.assertEqual((self.state / "sha").read_text().strip(), "old")
        result = subprocess.run(["/bin/sh", str(SCRIPT), "now"], env=self.env, capture_output=True, text=True)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual((self.state / "sha").read_text().strip(), "new-sha")

    def test_unset_channel_follows_dev(self):
        result = self.deploy()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual((self.state / "sha").read_text().strip(), "new-sha")
        self.assertNotIn("release view", (self.home / "calls").read_text())

    def test_failed_ci_does_not_advance_deployed_commit(self):
        self.assertEqual(self.deploy(RESULT="failure").returncode, 0)
        self.assertEqual((self.state / "sha").read_text().strip(), "old")
        result = self.deploy(SHA="next-sha", UI_ONLY="1")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("diff --quiet old next-sha -- apps/server packages/runtime packages/memory packages/search packages/vault scripts go.work go.work.sum",
                      (self.home / "calls").read_text())
        self.assertNotIn("install", (self.home / "calls").read_text())

    def test_unsupported_or_cancelled_drain_defers_without_quarantine(self):
        result = self.deploy(DEFER="1")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual((self.bin / "polymux").read_text(), "#!/bin/sh\nset -eu\necho original\n")
        self.assertEqual((self.state / "sha").read_text().strip(), "old")
        self.assertFalse((self.state / "failed-sha").exists())
        self.assertNotIn("launchctl", (self.home / "calls").read_text())

    def rollback_fixture(self):
        self.executable(self.bin / "polymux", '''echo "previous $*" >> "$TEST_LOG"
        if [ "$1" = version ]; then echo original; fi''')
        data = self.home / ".polymux/data"
        (data / "devices").mkdir(parents=True)
        (data / "maintenance").write_text("test-update-identity")
        (data / "devices/local-token").write_text("a" * 43)
        with closing(sqlite3.connect(data / "polymux.db")) as conn:
            conn.executescript("CREATE TABLE sessions(path TEXT); CREATE TABLE group_sessions(path TEXT);")
        self.tool("curl", '''case "$*" in
          */health) exit "${CURL_EXIT:-0}" ;;
        esac
        grep -q '^Authorization: Bearer a\\{43\\}$' || exit 1
        case "$*" in *'"action":"confirm"'*) echo "confirm $*" >> "$TEST_LOG" ;; esac
        printf '{"instance":"live","state":"ready","active":0,"blocked":0}\\n200' ''')
        self.tool("launchctl", '''echo "launchctl $*" >> "$TEST_LOG"
        case "$1" in
          bootout)
            touch "$HOME/unloaded"
            case "${LATE_CHANGE:-}" in
              seal) rm "$HOME/.polymux/data/maintenance" ;;
              transcript) python3 -c 'import sqlite3, sys; c = sqlite3.connect(sys.argv[1]); c.execute("INSERT INTO sessions VALUES (?)", ("octet:late",)); c.commit()' "$HOME/.polymux/data/polymux.db" ;;
            esac ;;
          bootstrap) touch "$HOME/restored" ;;
          print)
            if [ ! -f "$HOME/restored" ] && { [ "${ABSENT:-0}" = 1 ] || [ -f "$HOME/unloaded" ]; }; then
              echo 'Could not find service' >&2; exit 1
            fi
            echo 'pid = 42' ;;
        esac''')
        self.tool("sleep", ":")
        self.tool("ifconfig", ":")

    def test_rollback_resumes_only_after_verifying_previous_build(self):
        self.rollback_fixture()
        previous = (self.bin / "polymux").read_text()
        result = self.deploy(INSTALL_RESULT="1")
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertEqual((self.bin / "polymux").read_text(), previous)
        calls = (self.home / "calls").read_text()
        self.assertLess(calls.index('confirm '), calls.index("launchctl bootout"))
        self.assertLess(calls.index("--build original --ready"), calls.index("--cancel"))
        self.assertIn("rolled back; commit quarantined", result.stdout)

    def test_rollback_restarts_previous_build_when_the_server_already_stopped(self):
        self.rollback_fixture()
        result = self.deploy(INSTALL_RESULT="1", ABSENT="1", CURL_EXIT="7")
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        calls = (self.home / "calls").read_text()
        self.assertNotIn("launchctl bootout", calls)
        self.assertNotIn("confirm ", calls)
        self.assertIn("launchctl bootstrap", calls)
        self.assertIn("rolled back; commit quarantined", result.stdout)

    def test_failed_restore_never_starts_or_resumes_candidate(self):
        self.rollback_fixture()
        self.tool("install", '''[ "$1" != -S ] || shift
        echo "install $*" >> "$TEST_LOG"
        case "$*" in *polymux.prev*) exit 1 ;; esac
        exec /usr/bin/install "$@"''')
        result = self.deploy(INSTALL_RESULT="1")
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        calls = (self.home / "calls").read_text()
        self.assertIn("launchctl bootout", calls)
        self.assertNotIn("launchctl bootstrap", calls)
        self.assertNotIn("--cancel", calls)
        self.assertIn("manual recovery required", result.stdout)

    def check_late_change(self, change, diagnostic):
        self.rollback_fixture()
        result = self.deploy(INSTALL_RESULT="1", LATE_CHANGE=change)
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn(diagnostic, result.stderr)
        self.assertEqual((self.bin / "polymux").read_text(), "candidate\n")
        calls = (self.home / "calls").read_text()
        self.assertIn("launchctl bootout", calls)
        self.assertNotIn("launchctl bootstrap", calls)
        self.assertNotIn("--cancel", calls)

    def test_rollback_refuses_when_the_seal_disappears_during_stop(self):
        self.check_late_change("seal", "Rollback seal changed")

    def test_rollback_refuses_an_octet_pointer_published_during_stop(self):
        self.check_late_change("transcript", "Octet transcripts")

    def test_failure_never_forces_rollback_without_a_drain(self):
        result = self.deploy(INSTALL_RESULT="1")
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertEqual((self.bin / "polymux").read_text().strip(), "candidate")
        self.assertEqual((self.state / "sha").read_text().strip(), "old")
        self.assertEqual((self.state / "failed-sha").read_text().strip(), "new-sha")
        calls = (self.home / "calls").read_text()
        self.assertNotIn("launchctl", calls)
        self.assertEqual(self.deploy().returncode, 0)
        self.assertEqual((self.home / "calls").read_text(), calls)

    def test_failed_or_corrupt_save_never_installs_over_a_stale_backup(self):
        previous = self.state / "polymux.prev"
        current = self.bin / "polymux"
        original = current.read_bytes()
        for copy in ("exit 1", 'printf "corrupt\\n" > "$3"; chmod +x "$3"', 'cat "$2" > "$3"'):
            with self.subTest(copy=copy):
                self.executable(previous, "echo stale")
                stale = previous.read_bytes()
                current.write_bytes(original)
                (self.state / "sha").write_text("old\n")
                calls = self.home / "calls"
                calls.write_text("")
                self.tool("cp", 'echo "save attempted" >> "$TEST_LOG"\n' + copy)
                result = self.deploy()
                self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
                self.assertIn("save attempted", calls.read_text())
                self.assertNotIn("install\n", calls.read_text())
                self.assertNotIn("launchctl", calls.read_text())
                self.assertEqual(current.read_bytes(), original)
                self.assertEqual(previous.read_bytes(), stale)
                self.assertEqual((self.state / "sha").read_text(), "old\n")
                self.assertFalse((self.state / "failed-sha").exists())
                self.assertEqual(list(self.state.glob(".polymux.prev.*")), [])

    def test_first_install_failure_does_not_use_stale_backup(self):
        self.rollback_fixture()
        (self.bin / "polymux").unlink()
        (self.state / "sha").unlink()
        self.executable(self.state / "polymux.prev", "echo stale")
        result = self.deploy(INSTALL_RESULT="1")
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertEqual((self.bin / "polymux").read_text().strip(), "candidate")
        calls = (self.home / "calls").read_text()
        self.assertIn("install\n", calls)
        self.assertNotIn("launchctl", calls)

    def test_missing_binary_for_recorded_deploy_does_not_start_install(self):
        (self.bin / "polymux").unlink()
        result = self.deploy()
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertNotIn("install\n", (self.home / "calls").read_text())
        self.assertEqual((self.state / "sha").read_text(), "old\n")


if __name__ == "__main__":
    unittest.main()
