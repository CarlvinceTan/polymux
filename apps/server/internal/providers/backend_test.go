package providers

import (
	"os"
	"path/filepath"
	"testing"
)

// A test binary never reaches the login Keychain: secrets go to files, and a
// stand-in for the security tool (POLYMUX_SECURITY_BIN) is never called.
func TestTestsKeepSecretsOutOfTheKeychain(t *testing.T) {
	if !FileBackend() || UseSecurity() {
		t.Fatal("a test binary must use the file backend")
	}
	calls := filepath.Join(t.TempDir(), "calls")
	shim := filepath.Join(t.TempDir(), "security")
	if err := os.WriteFile(shim, []byte("#!/bin/sh\necho \"$*\" >> "+calls+"\nexit 99\n"), 0o755); err != nil {
		t.Fatal(err)
	}
	t.Setenv(SecurityEnv, shim)
	if SecurityBin() != shim {
		t.Fatalf("SecurityBin = %q, want the stand-in", SecurityBin())
	}
	keys := NewKeychain(t.TempDir())
	if err := keys.Set("p1", "sk-test"); err != nil {
		t.Fatal(err)
	}
	if got, err := keys.Get("p1"); err != nil || got != "sk-test" {
		t.Fatalf("Get = %q, %v", got, err)
	}
	if err := keys.Delete("p1"); err != nil {
		t.Fatal(err)
	}
	if _, err := os.Stat(calls); err == nil {
		t.Fatal("the security tool was called")
	}
}
