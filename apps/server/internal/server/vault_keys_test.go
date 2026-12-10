package server

import (
	"os"
	"path/filepath"
	"testing"
)

func TestHostKeysTestFolder(t *testing.T) {
	own := filepath.Join(t.TempDir(), "own")
	test := filepath.Join(t.TempDir(), "test")
	keys := hostKeys{Dir: own}

	t.Setenv(vaultTestKeysEnv, "")
	if dir, file := keys.store(); dir != own || !file {
		t.Fatalf("unset: got %q file=%v, want the default folder as a file (tests never use the Keychain)", dir, file)
	}

	t.Setenv(vaultTestKeysEnv, test)
	if dir, file := keys.store(); dir != test || !file {
		t.Fatalf("set: got %q file=%v", dir, file)
	}
	if _, err := keys.Load(); err == nil {
		t.Fatal("load before save succeeded")
	}
	if err := keys.Save([]byte("secret")); err != nil {
		t.Fatal(err)
	}
	got, err := keys.Load()
	if err != nil || string(got) != "secret" {
		t.Fatalf("load = %q, %v", got, err)
	}
	if info, err := os.Stat(filepath.Join(test, "password")); err != nil || info.Mode().Perm() != 0o600 {
		t.Fatalf("password file: %v %v", info, err)
	}
	if _, err := os.Stat(own); err == nil {
		t.Fatal("the default folder was touched")
	}
}

// The Keychain account names the vault folder by the digest of its cleaned absolute
// path. The Rust server computes the same name (apps/rust/vault/src/keys.rs), so the
// two stay readable by each other; both tests pin this value.
func TestVaultKeychainAccountCleansTheFolder(t *testing.T) {
	const want = "61f97427d95425dfafd2e5b80dbaf785eb07c5d1f8c31ad3d1ecb613ceec46f2/password"
	if got := (hostKeys{Dir: "/a/b/../c/"}).account(); got != want {
		t.Fatalf("account = %s, want %s", got, want)
	}
}
