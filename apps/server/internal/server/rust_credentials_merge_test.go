package server

import (
	"bytes"
	"database/sql"
	"encoding/json"
	"errors"
	"os"
	osexec "os/exec"
	"path/filepath"
	"strings"
	"testing"

	"github.com/CarlvinceTan/polymux/apps/server/internal/network"
	"github.com/CarlvinceTan/polymux/apps/server/internal/secrets"
	"github.com/CarlvinceTan/polymux/apps/server/internal/settings"
	"github.com/CarlvinceTan/polymux/apps/server/internal/store"
)

func TestRustCredentialImportParity(t *testing.T) {
	probe := os.Getenv("POLYMUX_RUST_DB_CREDENTIAL_IMPORT")
	if probe == "" {
		t.Skip("set POLYMUX_RUST_DB_CREDENTIAL_IMPORT to the Rust import_credentials_fixture executable")
	}
	t.Run("decrypt-and-reseal", func(t *testing.T) {
		source := seedCredentialSource(t)
		goTarget, rustTarget := seedCredentialDestination(t), seedCredentialDestination(t)
		before := credentialSnapshot(t, source)
		goServer := &Server{}
		imports, err := goServer.readImports(t.Context(), source, network.MoveNote{})
		if err != nil {
			t.Fatal(err)
		}
		applyGoCredentials(t, goServer, goTarget, imports)
		if out, err := osexec.CommandContext(t.Context(), probe, source, rustTarget).CombinedOutput(); err != nil ||
			string(out) != "credential import fixture passed\n" {
			t.Fatalf("Rust import: %v\n%s", err, out)
		}
		for _, target := range []string{goTarget, rustTarget} {
			checkCredentialDestination(t, source, target)
		}
		if !bytes.Equal(before, credentialSnapshot(t, source)) {
			t.Fatal("credential preflight changed the source rows or key")
		}
		t.Log("both imports re-sealed under the destination key, preserved live destination values, and continued after a single write failure")
	})
	t.Run("missing-source-key", func(t *testing.T) {
		source, target := seedCredentialSource(t), seedCredentialDestination(t)
		if err := os.Remove(filepath.Join(source, "credentials", "key")); err != nil {
			t.Fatal(err)
		}
		before := credentialSnapshot(t, target)
		if _, err := (&Server{}).readImports(t.Context(), source, network.MoveNote{}); err == nil ||
			!strings.Contains(err.Error(), "credential encryption key is missing") {
			t.Fatalf("Go preflight did not reject missing key: %v", err)
		}
		out, err := osexec.CommandContext(t.Context(), probe, source, target).CombinedOutput()
		if err == nil || !strings.Contains(string(out), "MissingKey") {
			t.Fatalf("Rust preflight did not reject missing key: %v", err)
		}
		if !bytes.Equal(before, credentialSnapshot(t, target)) {
			t.Fatal("failed preflight modified destination credentials")
		}
		t.Log("missing source key stopped both imports before destination writes")
	})
}

func seedCredentialSource(t *testing.T) string {
	t.Helper()
	return seedCredentialFolder(t, func(db *sql.DB, vault *secrets.Store) {
		for _, item := range []struct {
			owner string
			row   secrets.Credential
		}{
			{"a", secrets.Credential{Name: "a-first", Kind: "api", Value: "source-first", Origin: "https://example.com"}},
			{"a", secrets.Credential{Name: "b-write-fails", Value: "source-blocked"}},
			{"a", secrets.Credential{Name: "c-last", Value: "source-last"}},
			{"a", secrets.Credential{Name: "shared", Value: "source-a"}},
			{"a", secrets.Credential{Name: "expired", Value: "source-expired", ExpiresAt: 1}},
			{"b", secrets.Credential{Name: "shared", Value: "source-b"}},
		} {
			if err := vault.Save(item.owner, item.row); err != nil {
				t.Fatal(err)
			}
		}
		if _, err := db.Exec(`INSERT INTO credentials VALUES('a','unreadable',x'00')`); err != nil {
			t.Fatal(err)
		}
	})
}

func seedCredentialDestination(t *testing.T) string {
	t.Helper()
	return seedCredentialFolder(t, func(db *sql.DB, vault *secrets.Store) {
		if err := vault.Save("a", secrets.Credential{Name: "shared", Value: "destination-a"}); err != nil {
			t.Fatal(err)
		}
		if _, err := db.Exec(`
INSERT INTO credentials VALUES('a','c-last',x'00');
CREATE TRIGGER fixture_failed_import BEFORE INSERT ON credentials
 WHEN NEW.name='b-write-fails' BEGIN SELECT RAISE(ABORT,'fixture write unavailable'); END;`); err != nil {
			t.Fatal(err)
		}
	})
}

func seedCredentialFolder(t *testing.T, seed func(*sql.DB, *secrets.Store)) string {
	t.Helper()
	dir := t.TempDir()
	db, err := store.Open(t.Context(), filepath.Join(dir, "polymux.db"))
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	vault, err := secrets.Open(filepath.Join(dir, "credentials"), db.DB)
	if err != nil {
		t.Fatal(err)
	}
	if _, err := settings.Open(filepath.Join(dir, "settings.json")); err != nil {
		t.Fatal(err)
	}
	seed(db.DB, vault)
	return dir
}

func applyGoCredentials(t *testing.T, server *Server, folder string, imports imports) {
	t.Helper()
	db, err := openRead(filepath.Join(folder, "polymux.db"))
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	server.secrets, err = secrets.Open(filepath.Join(folder, "credentials"), db)
	if err != nil {
		t.Fatal(err)
	}
	server.settings, err = settings.Open(filepath.Join(folder, "settings.json"))
	if err != nil {
		t.Fatal(err)
	}
	if err := server.secrets.Save("b", secrets.Credential{Name: "shared", Value: "destination-memory", Ephemeral: true}); err != nil {
		t.Fatal(err)
	}
	if err := server.apply(t.Context(), imports); err == nil || !strings.Contains(err.Error(), "fixture write unavailable") {
		t.Fatalf("Go apply did not report the isolated write failure: %v", err)
	}
	if row, err := server.secrets.Get("b", "shared"); err != nil || row.Value != "destination-memory" {
		t.Fatal("Go replaced the live destination credential")
	}
}

func checkCredentialDestination(t *testing.T, source, target string) {
	t.Helper()
	sourceKey := credentialKey(t, source)
	if bytes.Equal(sourceKey, credentialKey(t, target)) {
		t.Fatal("source and destination used the same key")
	}
	db, err := openRead(filepath.Join(target, "polymux.db"))
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	vault, err := secrets.Open(filepath.Join(target, "credentials"), db)
	if err != nil {
		t.Fatal(err)
	}
	want := []secrets.Credential{
		{Name: "a-first", Kind: "api", Value: "source-first", Origin: "https://example.com"},
		{Name: "c-last", Value: "source-last"},
		{Name: "shared", Value: "destination-a"},
	}
	got := vault.All("a")
	if len(got) != len(want) {
		t.Fatalf("destination credential count %d, want %d", len(got), len(want))
	}
	var rows int
	if err := db.QueryRow(`SELECT count(*) FROM credentials`).Scan(&rows); err != nil || rows != len(want) {
		t.Fatalf("unexpected encrypted destination row count %d: %v", rows, err)
	}
	for i := range want {
		actual, err := json.Marshal(got[i])
		expected, marshalErr := json.Marshal(want[i])
		if err != nil || marshalErr != nil || !bytes.Equal(actual, expected) {
			t.Fatalf("destination credential %d differs", i)
		}
	}
	if _, err := vault.Get("b", "shared"); !errors.Is(err, secrets.ErrMissing) {
		t.Fatal("ephemeral destination credential became persistent")
	}
}

func credentialSnapshot(t *testing.T, folder string) []byte {
	t.Helper()
	db, err := openRead(filepath.Join(folder, "polymux.db"))
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	var rows string
	if err := db.QueryRow(`SELECT json_group_array(json_array(owner,name,hex(data))) FROM (SELECT * FROM credentials ORDER BY owner,name)`).Scan(&rows); err != nil {
		t.Fatal(err)
	}
	return append(credentialKey(t, folder), rows...)
}

func credentialKey(t *testing.T, folder string) []byte {
	t.Helper()
	key, err := os.ReadFile(filepath.Join(folder, "credentials", "key"))
	if err != nil || len(key) != 32 {
		t.Fatal("expected an initialized credential key")
	}
	return key
}
