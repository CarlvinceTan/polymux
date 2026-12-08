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
