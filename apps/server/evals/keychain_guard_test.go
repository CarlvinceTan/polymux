package evals

import (
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"

	"github.com/CarlvinceTan/polymux/apps/server/internal/providers"
)

// No eval may touch the login Keychain: every server and CLI it spawns runs with
// POLYMUX_KEYCHAIN_BACKEND=file (secrets in owner-only files), and every call to
// `security` they still make, by path or by name, lands on a stand-in that records
// the call and fails. TestMain fails the run if the stand-in was ever called.
var guard struct {
	dir string // holds the stand-in `security`
	log string // one line per call

	inherited bool // the stand-in belongs to a parent test binary
}

const guardScript = `#!/bin/sh
echo "$*" >> "$POLYMUX_SECURITY_GUARD_LOG"
echo "security: blocked by the eval keychain guard" >&2
exit 99
`

func startKeychainGuard() error {
	// An eval that re-runs this binary as a child shares its parent's stand-in.
	if log := os.Getenv("POLYMUX_SECURITY_GUARD_LOG"); log != "" && os.Getenv(providers.BackendEnv) == "file" {
		guard.dir, guard.log, guard.inherited = filepath.Dir(log), log, true
		return nil
	}
	dir, err := os.MkdirTemp("", "polymux-eval-security-")
	if err != nil {
		return err
	}
	guard.dir, guard.log = dir, filepath.Join(dir, "calls.log")
	if err := os.WriteFile(filepath.Join(dir, "security"), []byte(guardScript), 0o755); err != nil {
		return err
	}
	if err := os.WriteFile(guard.log, nil, 0o600); err != nil {
		return err
	}
	for key, value := range map[string]string{
		providers.BackendEnv:         "file",
		providers.SecurityEnv:        filepath.Join(dir, "security"),
		"POLYMUX_SECURITY_GUARD_LOG": guard.log,
		"PATH":                       guardPath(os.Getenv("PATH")),
	} {
		if err := os.Setenv(key, value); err != nil {
			return err
		}
	}
	return nil
}

func stopKeychainGuard() {
	if !guard.inherited {
		os.RemoveAll(guard.dir)
	}
}

// guardPath puts the stand-in ahead of a PATH.
func guardPath(path string) string { return guard.dir + ":" + path }

// guardEnv is what a spawned process needs so it cannot reach the Keychain. Add it
// to any environment built by hand, since the server launcher drops POLYMUX_ variables.
func guardEnv() []string {
	return []string{
		providers.BackendEnv + "=file",
		providers.SecurityEnv + "=" + filepath.Join(guard.dir, "security"),
		"POLYMUX_SECURITY_GUARD_LOG=" + guard.log,
	}
}

// guardCalls reads what the stand-in recorded.
func guardCalls() string {
	data, _ := os.ReadFile(guard.log)
	return strings.TrimSpace(string(data))
}

// TestRustKeychainGuardCatchesSecurity proves the stand-in works: a spawned process that
// runs `security` by name, or by the path the server is told to use, is recorded and fails.
func TestRustKeychainGuardCatchesSecurity(t *testing.T) {
	t.Cleanup(func() { os.WriteFile(guard.log, nil, 0o600) })
	for _, command := range []*exec.Cmd{
		exec.Command("security", "find-generic-password", "-s", "com.polymux.provider"),
		exec.Command(os.Getenv(providers.SecurityEnv), "list-keychains"),
	} {
		command.Env = append(os.Environ(), guardEnv()...)
		if err := command.Run(); err == nil {
			t.Fatalf("%v succeeded; the guard must fail", command.Args)
		}
	}
	calls := guardCalls()
	if !strings.Contains(calls, "find-generic-password") || !strings.Contains(calls, "list-keychains") {
		t.Fatalf("guard recorded %q", calls)
	}
}

// TestRustNoEvalReachedKeychain fails when any earlier eval called `security`.
// TestMain checks again after the last eval.
func TestRustNoEvalReachedKeychain(t *testing.T) {
	if os.Getenv(providers.BackendEnv) != "file" {
		t.Fatalf("%s is not set for the eval run", providers.BackendEnv)
	}
	if calls := guardCalls(); calls != "" {
		t.Fatal(fmt.Sprintf("an eval called security:\n%s", calls))
	}
}
