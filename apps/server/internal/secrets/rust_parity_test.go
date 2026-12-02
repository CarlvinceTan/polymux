package secrets

import (
	"bytes"
	"crypto/rand"
	"database/sql"
	"encoding/json"
	"errors"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"strings"
	"testing"
)

func TestRustSealedCredentials(t *testing.T) {
	probe := os.Getenv("POLYMUX_RUST_DB_CREDENTIALS")
	if probe == "" {
		t.Skip("set POLYMUX_RUST_DB_CREDENTIALS to the Rust credentials_fixture executable")
	}
	t.Run("go-created-key", func(t *testing.T) {
		database, dir := credentialPaths(t)
		db := openCredentialDB(t, database)
		goStore, err := Open(dir, db)
		if err != nil {
			t.Fatal(err)
		}
		for _, item := range []struct {
			owner string
			value Credential
		}{
			{"a", goCredential()},
			{"a", Credential{Name: "toggle", Value: "initial-fixture"}},
			{"a", Credential{Name: "expired", Value: "expired-fixture", ExpiresAt: 1}},
			{"drop-owner", Credential{Name: "disk", Value: "deleted-fixture"}},
		} {
			if err := goStore.Save(item.owner, item.value); err != nil {
				t.Fatal(err)
			}
		}
		seedRejectedRows(t, db, goStore)
		key := readFixtureKey(t, dir)
		if err := db.Close(); err != nil {
			t.Fatal(err)
		}
		if runtime.GOOS != "windows" {
			if err := os.Chmod(filepath.Join(dir, "key"), 0644); err != nil {
				t.Fatal(err)
			}
		}
		runCredentialProbe(t, probe, database, dir, "swap", "")
		if after := readFixtureKey(t, dir); !bytes.Equal(key, after) {
			t.Fatal("Rust changed the Go key")
		}

		db = openCredentialDB(t, database)
		defer db.Close()
		reopened, err := Open(dir, db)
		if err != nil {
			t.Fatal(err)
		}
		checkRustCredential(t, reopened)
		got, err := reopened.Get("a", "toggle")
		if err != nil || got.Value != "persisted-fixture" || got.Ephemeral {
			t.Fatal("Go could not read the Rust persistent replacement")
		}
		for _, item := range []struct{ owner, name string }{{"a", "expired"}, {"a", "volatile"}, {"drop-owner", "disk"}} {
			var count int
			if err := db.QueryRow(`SELECT count(*) FROM credentials WHERE owner=? AND name=?`, item.owner, item.name).Scan(&count); err != nil || count != 0 {
				t.Fatalf("discarded %s row remains: %v", item.name, err)
			}
		}
		for _, item := range reopened.List("a") {
			if item.Value != "" {
				t.Fatal("Go list exposed a value")
			}
		}
		t.Log("Rust authenticated Go rows, rejected tamper and identity changes, and Go reopened the Rust replacements")
	})
	t.Run("rust-created-key", func(t *testing.T) {
		database, dir := credentialPaths(t)
		db := openCredentialDB(t, database)
		if err := db.Close(); err != nil {
			t.Fatal(err)
		}
		runCredentialProbe(t, probe, database, dir, "write", "")
		key := readFixtureKey(t, dir)
		db = openCredentialDB(t, database)
		goStore, err := Open(dir, db)
		if err != nil {
			t.Fatal(err)
		}
		checkRustCredential(t, goStore)
		first := readSealed(t, db, "a", "rust-key")
		if err := goStore.Save("a", goCredential()); err != nil {
			t.Fatal(err)
		}
		if err := db.Close(); err != nil {
			t.Fatal(err)
		}
		runCredentialProbe(t, probe, database, dir, "read-go", "")
		runCredentialProbe(t, probe, database, dir, "write", "")
		db = openCredentialDB(t, database)
		second := readSealed(t, db, "a", "rust-key")
		if err := db.Close(); err != nil {
			t.Fatal(err)
		}
		if bytes.Equal(first[:12], second[:12]) {
			t.Fatal("repeated seal reused the nonce")
		}
		if after := readFixtureKey(t, dir); !bytes.Equal(key, after) {
			t.Fatal("Rust reopen changed its key")
		}
		if err := os.Remove(filepath.Join(dir, "key")); err != nil {
			t.Fatal(err)
		}
		checkGoKeyRejected(t, database, dir, "credential encryption key is missing")
		runCredentialProbe(t, probe, database, dir, "open", "credential encryption key is missing")
		if _, err := os.Stat(filepath.Join(dir, "key")); !errors.Is(err, os.ErrNotExist) {
			t.Fatal("Rust replaced a missing key for existing rows")
		}
		if err := os.WriteFile(filepath.Join(dir, "key"), []byte{1}, 0600); err != nil {
			t.Fatal(err)
		}
		checkGoKeyRejected(t, database, dir, "invalid credential encryption key")
		runCredentialProbe(t, probe, database, dir, "open", "invalid credential encryption key")
		wrong := bytes.Repeat([]byte{0}, 32)
		if bytes.Equal(key, wrong) {
			wrong[0] = 1
		}
		if err := os.WriteFile(filepath.Join(dir, "key"), wrong, 0600); err != nil {
			t.Fatal(err)
		}
		runCredentialProbe(t, probe, database, dir, "wrong-key", "")
		db = openCredentialDB(t, database)
		defer db.Close()
		invalid, err := Open(dir, db)
		if err != nil {
			t.Fatal(err)
		}
		if _, err := invalid.Get("a", "go-key"); err == nil || len(invalid.List("a")) != 0 {
			t.Fatal("Go accepted rows sealed with a different key")
		}
		t.Log("Go and Rust reused the same owner-only key in both directions; reseals used new nonces; missing, malformed, and wrong keys were rejected")
	})
}

func goCredential() Credential {
	return Credential{Name: "go-key", Kind: KindAPI, Origin: "https://api.example", Origins: []string{"https://git.example"},
		Header: "Authorization", Scheme: "Bearer", Value: "go-fixture-value<&>"}
}

func credentialPaths(t *testing.T) (string, string) {
	root := t.TempDir()
	return filepath.Join(root, "credentials.db"), filepath.Join(root, "key directory")
}

func openCredentialDB(t *testing.T, file string) *sql.DB {
	t.Helper()
	db, err := sql.Open("sqlite3", file)
	if err != nil {
		t.Fatal(err)
	}
	if err := db.Ping(); err != nil {
		db.Close()
		t.Fatal(err)
	}
	return db
}

func readFixtureKey(t *testing.T, dir string) []byte {
	t.Helper()
	file := filepath.Join(dir, "key")
	info, err := os.Stat(file)
	if err != nil || runtime.GOOS != "windows" && info.Mode().Perm() != 0600 {
		t.Fatal("credential key mode", err)
	}
	key, err := os.ReadFile(file)
	if err != nil || len(key) != 32 {
		t.Fatal("credential key length", err)
	}
	return key
}

func checkRustCredential(t *testing.T, store *Store) {
	t.Helper()
	value, err := store.Get("a", "rust-key")
	if err != nil || !value.IsSSH() || value.Value != "rust-fixture-value" || !value.Allows("ssh://fixture.example") {
		t.Fatal("Go could not authenticate the Rust-written credential")
	}
	row := readSealed(t, store.db, "a", "rust-key")
	if bytes.Contains(row, []byte(value.Value)) {
		t.Fatal("Rust wrote plaintext to SQLite")
	}
	want, err := json.Marshal(Credential{Name: "rust-key", Kind: KindSSH, Origin: "ssh://fixture.example", Value: "rust-fixture-value"})
	if err != nil {
		t.Fatal(err)
	}
	plain, err := store.aead.Open(nil, row[:12], row[12:], []byte("a\x00rust-key"))
	if err != nil || !bytes.Equal(plain, want) {
		t.Fatal("Rust sealed a different credential JSON record")
	}
}

func checkGoKeyRejected(t *testing.T, database, dir, want string) {
	t.Helper()
	db := openCredentialDB(t, database)
	defer db.Close()
	if _, err := Open(dir, db); err == nil || err.Error() != want {
		t.Fatalf("Go did not reject key with %q: %v", want, err)
	}
}

func readSealed(t *testing.T, db *sql.DB, owner, name string) []byte {
	t.Helper()
	var data []byte
	if err := db.QueryRow(`SELECT data FROM credentials WHERE owner=? AND name=?`, owner, name).Scan(&data); err != nil || len(data) < 28 {
		t.Fatal("expected nonce and authenticated row", err)
	}
	return data
}

func seedRejectedRows(t *testing.T, db *sql.DB, store *Store) {
	t.Helper()
	raw := readSealed(t, db, "a", "go-key")
	tampered, err := store.Seal("a", Credential{Name: "tampered", Value: "tamper-fixture"})
	if err != nil {
		t.Fatal(err)
	}
	tampered[len(tampered)-1] ^= 1
	wrong, err := json.Marshal(goCredential())
	if err != nil {
		t.Fatal(err)
	}
	nonce := make([]byte, store.aead.NonceSize())
	if _, err := rand.Read(nonce); err != nil {
		t.Fatal(err)
	}
	identity := store.aead.Seal(nonce, nonce, wrong, []byte("a\x00wrong-identity"))
	nonce = make([]byte, store.aead.NonceSize())
	if _, err := rand.Read(nonce); err != nil {
		t.Fatal(err)
	}
	badJSON := store.aead.Seal(nonce, nonce, []byte("<"), []byte("a\x00bad-json"))
	for _, item := range []struct {
		owner, name string
		data        []byte
	}{
		{"moved-owner", "go-key", raw}, {"a", "moved-name", raw},
		{"a", "tampered", tampered}, {"a", "truncated", []byte{1}}, {"a", "wrong-identity", identity}, {"a", "bad-json", badJSON},
	} {
		if _, err := db.Exec(`INSERT INTO credentials VALUES(?,?,?)`, item.owner, item.name, item.data); err != nil {
			t.Fatal(err)
		}
		if _, err := store.Get(item.owner, item.name); err == nil {
			t.Fatal("Go accepted an invalid synthetic credential")
		}
	}
}

func runCredentialProbe(t *testing.T, probe, database, dir, mode, failure string) {
	t.Helper()
	out, err := exec.CommandContext(t.Context(), probe, database, dir, mode).CombinedOutput()
	if failure != "" {
		// Rust's main renders its enum variant on error.
		variant := map[string]string{"credential encryption key is missing": "MissingKey", "invalid credential encryption key": "InvalidKey"}[failure]
		if err == nil || !strings.Contains(string(out), variant) {
			t.Fatalf("Rust did not reject %s: %v", failure, err)
		}
		return
	}
	if err != nil || string(out) != "credential fixture passed\n" {
		t.Fatalf("Rust credential fixture %s failed: %v\n%s", mode, err, out)
	}
}
