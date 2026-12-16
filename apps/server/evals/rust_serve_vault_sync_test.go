//go:build unix

package evals

import (
	"io"
	"log/slog"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"regexp"
	"strconv"
	"strings"
	"testing"
	"time"

	"github.com/CarlvinceTan/polymux/apps/server/internal/device"
	"github.com/CarlvinceTan/polymux/apps/server/internal/server"
	"github.com/CarlvinceTan/polymux/apps/server/internal/store"
)

// vaultSyncServer is one server under test: the in-process Go server or the Rust binary,
// each with a password folder of its own so neither touches the login Keychain.
type vaultSyncServer struct {
	t          *testing.T
	url, token string
}

// The context a test holds ends before its cleanups run, which would kill the Rust process
// instead of stopping it, so the caller stops the server in the test body.
func startVaultSyncServer(t *testing.T, rust bool) (*vaultSyncServer, func()) {
	t.Helper()
	rustBin, worker := os.Getenv("POLYMUX_RUST_SERVER"), os.Getenv("POLYMUX_OCTET_HOST")
	if rust && (rustBin == "" || worker == "") {
		t.Skip("set POLYMUX_RUST_SERVER and POLYMUX_OCTET_HOST")
	}
	home := absoluteOctetPath(t, t.TempDir())
	data, keys := filepath.Join(home, "data"), filepath.Join(home, "keys")
	seedServeAgent(t, data)
	if rust {
		bin := serveBinary{file: absoluteOctetPath(t, rustBin), runtime: "Octet",
			flags: []string{"--octet-worker", absoluteOctetPath(t, worker), "--octet-agent", agentID, "--device-listen", "127.0.0.1:0", "--public-listen", "127.0.0.1:0"},
			env:   []string{"POLYMUX_VAULT_TEST_KEYS=" + keys, "POLYMUX_MODEL_URL=http://127.0.0.1:1", "POLYMUX_MODEL=" + evalModel, "POLYMUX_MODEL_KEY=" + evalKey}}
		process := startServe(t, bin, home, data)
		return &vaultSyncServer{t: t, url: process.url, token: serveOwner(t, data)}, func() { process.stop(t) }
	}
	db, err := store.Open(t.Context(), filepath.Join(data, "polymux.db"))
	if err != nil {
		t.Fatal(err)
	}
	pairs, err := device.Open(t.Context(), data, "localhost")
	if err != nil {
		t.Fatal(err)
	}
	token, err := pairs.Local(t.Context(), data)
	if err != nil {
		t.Fatal(err)
	}
	api, err := server.New(t.Context(), db, server.Config{
		DataDir: data, Model: evalModel, Factory: newOctetFactory(data, "http://127.0.0.1:1", evalModel),
		Devices: device.New(pairs), VaultKeys: vaultFileKeys{keys}, Log: slog.New(slog.NewTextHandler(io.Discard, nil)),
	})
	if err != nil {
		t.Fatal(err)
	}
	web := httptest.NewServer(api.Handler())
	return &vaultSyncServer{t: t, url: web.URL, token: token}, func() { web.Close(); api.Close(); pairs.Close(); db.Close() }
}

func (s *vaultSyncServer) call(method, path, body string) (int, string) {
	s.t.Helper()
	request, err := http.NewRequestWithContext(s.t.Context(), method, s.url+path, strings.NewReader(body))
	if err != nil {
		s.t.Fatal(err)
	}
	request.Header.Set("Authorization", "Bearer "+s.token)
	response, err := http.DefaultClient.Do(request)
	if err != nil {
		s.t.Fatal(err)
	}
	defer response.Body.Close()
	page, err := io.ReadAll(response.Body)
	if err != nil {
		s.t.Fatal(err)
	}
	return response.StatusCode, string(page)
}

func (s *vaultSyncServer) must(want int, method, path, body string) string {
	s.t.Helper()
	status, page := s.call(method, path, body)
	if status != want {
		s.t.Fatalf("%s %s replied HTTP %d, want %d: %s", method, path, status, want, page)
	}
	return page
}

func syncLogin(id, title, password string, revision int) string {
	return `{"id":"` + id + `","kind":"login","title":"` + title + `","url":"https://example.com","fields":{"username":"owner","password":"` + password + `"},"codes":[],"revision":` + strconv.Itoa(revision) + `}`
}

// TestRustServeVaultSync compares PUT and GET /vault/sync, then has a Go server and a Rust
// server share one folder: each joins the other's vault, sees its entries, edits and deletes.
func TestRustServeVaultSync(t *testing.T) {
	if os.Getenv("POLYMUX_RUST_SERVER") == "" || os.Getenv("POLYMUX_OCTET_HOST") == "" {
		t.Skip("set POLYMUX_RUST_SERVER and POLYMUX_OCTET_HOST")
	}
	const password = "shared-password"
	t.Run("routes", func(t *testing.T) {
		var logs [2][]string
		for n, name := range []string{"Go", "Rust"} {
			t.Run(name, func(t *testing.T) {
				s, stop := startVaultSyncServer(t, n == 1)
				defer stop()
				base := t.TempDir()
				shared := filepath.Join(base, "folder")
				if err := os.Mkdir(shared, 0o700); err != nil {
					t.Fatal(err)
				}
				scrub := func(text string) string {
					text = strings.ReplaceAll(text, base, "BASE")
					return regexp.MustCompile(`"syncedAt":[1-9][0-9]*`).ReplaceAllString(text, `"syncedAt":NOW`)
				}
				step := func(label, method, path, body string, want int) {
					t.Helper()
					status, page := s.call(method, path, strings.ReplaceAll(body, "BASE", base))
					if status != want {
						t.Fatalf("%s replied HTTP %d, want %d: %s", label, status, want, page)
					}
					logs[n] = append(logs[n], label+" "+strconv.Itoa(status)+" "+scrub(page))
				}
				step("off", "GET", "/vault/sync", "", 200)
				step("off-again", "PUT", "/vault/sync", `{"location":""}`, 200)
				step("relative", "PUT", "/vault/sync", `{"location":"folder"}`, 400)
				step("missing", "PUT", "/vault/sync", `{"location":"BASE/none/folder"}`, 409)
				step("weak", "PUT", "/vault/sync", `{"location":"BASE/folder","password":"short"}`, 400)
				step("no-password", "PUT", "/vault/sync", `{"location":"BASE/folder"}`, 400)
				step("unknown-field", "PUT", "/vault/sync", `{"location":"BASE/folder","extra":1}`, 400)
				step("bad-json", "PUT", "/vault/sync", `{`, 400)
				step("method", "POST", "/vault/sync", `{}`, 405)
				step("not-a-vault", "PUT", "/vault/sync", `{"location":"BASE/junk.kdbx","password":"`+password+`"}`, 200)
				step("junk-folder", "PUT", "/vault/sync", `{"location":""}`, 200)
				step("set", "PUT", "/vault/sync", `{"location":"BASE/folder","password":"`+password+`"}`, 200)
				step("read", "GET", "/vault/sync", "", 200)
				step("save", "PUT", "/vault/items/0123456789abcdef0123456789abcdef", syncLogin("0123456789abcdef0123456789abcdef", "Synced", "first", 0), 200)
				step("read-after-save", "GET", "/vault/sync", "", 200)
				if _, err := os.Stat(filepath.Join(shared, "vault.kdbx")); err != nil {
					t.Fatal("the folder has no vault file", err)
				}
				// A file there that this password does not open is refused, and sync stays on.
				if err := os.WriteFile(filepath.Join(base, "junk2.kdbx"), []byte("not a vault"), 0o600); err != nil {
					t.Fatal(err)
				}
				step("locked-file", "PUT", "/vault/sync", `{"location":"BASE/junk2.kdbx","password":"`+password+`"}`, 400)
				step("off-last", "PUT", "/vault/sync", `{"location":""}`, 200)
				step("kept", "GET", "/vault/items/0123456789abcdef0123456789abcdef", "", 200)
			})
		}
		if len(logs[0]) != len(logs[1]) {
			t.Fatalf("Go ran %d steps and Rust %d", len(logs[0]), len(logs[1]))
		}
		for i := range logs[0] {
			if logs[0][i] != logs[1][i] {
				t.Errorf("step %d differs:\nGo:   %s\nRust: %s", i, logs[0][i], logs[1][i])
			}
		}
	})

	t.Run("shared-folder", func(t *testing.T) {
		goServer, stopGo := startVaultSyncServer(t, false)
		defer stopGo()
		rustServer, stopRust := startVaultSyncServer(t, true)
		defer stopRust()
		shared := filepath.Join(t.TempDir(), "iCloud")
		if err := os.Mkdir(shared, 0o700); err != nil {
			t.Fatal(err)
		}
		const (
			goItem   = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
			rustItem = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
		)
		join := `{"location":"` + shared + `","password":"` + password + `"}`
		goServer.must(200, "PUT", "/vault/items/"+goItem, syncLogin(goItem, "From Go", "go-one", 0))
		if got := goServer.must(200, "PUT", "/vault/sync", join); !strings.Contains(got, `"state":"synced"`) {
			t.Fatal(got)
		}
		rustServer.must(200, "PUT", "/vault/items/"+rustItem, syncLogin(rustItem, "From Rust", "rust-one", 0))
		if got := rustServer.must(200, "PUT", "/vault/sync", join); !strings.Contains(got, `"state":"synced"`) {
			t.Fatal(got)
		}
		// A third server with the wrong password is refused.
		other, stopOther := startVaultSyncServer(t, true)
		defer stopOther()
		other.must(400, "PUT", "/vault/sync", `{"location":"`+shared+`","password":"wrong-password"}`)

		for name, s := range map[string]*vaultSyncServer{"Go": goServer, "Rust": rustServer} {
			list := s.must(200, "GET", "/vault/items", "")
			if !strings.Contains(list, "From Go") || !strings.Contains(list, "From Rust") {
				t.Fatalf("%s does not see both entries: %s", name, list)
			}
		}

		// An edit on one side reaches the other, and a stale edit is refused. Times have one
		// second of precision, so the edit waits for the next one.
		time.Sleep(1100 * time.Millisecond)
		rustServer.must(200, "PUT", "/vault/items/"+goItem, `{"id":"`+goItem+`","kind":"login","title":"From Go","url":"https://example.com","fields":{"password":"edited-on-rust"},"revision":1}`)
		if got := goServer.must(200, "GET", "/vault/items/"+goItem, ""); !strings.Contains(got, `"revision":2`) {
			t.Fatalf("the edit did not reach Go: %s", got)
		}
		goServer.must(409, "PUT", "/vault/items/"+goItem, syncLogin(goItem, "Stale", "x", 1))
		time.Sleep(1100 * time.Millisecond)
		goServer.must(200, "PUT", "/vault/items/"+rustItem, `{"id":"`+rustItem+`","kind":"login","title":"From Rust","url":"https://example.com","fields":{"password":"edited-on-go"},"revision":1}`)
		if got := rustServer.must(200, "GET", "/vault/items/"+rustItem, ""); !strings.Contains(got, `"revision":2`) {
			t.Fatalf("the edit did not reach Rust: %s", got)
		}

		// A delete carries over instead of coming back.
		revision := "2"
		goServer.must(204, "DELETE", "/vault/items/"+rustItem+"?revision="+revision, "")
		rustServer.must(404, "GET", "/vault/items/"+rustItem, "")
		goServer.must(404, "GET", "/vault/items/"+rustItem, "")
		rustServer.must(204, "DELETE", "/vault/items/"+goItem+"?revision=2", "")
		goServer.must(404, "GET", "/vault/items/"+goItem, "")

		// Each state report agrees.
		for name, s := range map[string]*vaultSyncServer{"Go": goServer, "Rust": rustServer} {
			if got := s.must(200, "GET", "/vault/sync", ""); !strings.Contains(got, `"state":"synced"`) {
				t.Fatalf("%s: %s", name, got)
			}
		}
	})
}
