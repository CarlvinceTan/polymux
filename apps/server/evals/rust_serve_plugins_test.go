//go:build unix

package evals

import (
	"archive/tar"
	"bytes"
	"compress/gzip"
	"crypto/sha256"
	"database/sql"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"io"
	"io/fs"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"reflect"
	"regexp"
	"runtime"
	"sort"
	"strings"
	"testing"
	"time"

	"github.com/CarlvinceTan/polymux/apps/server/internal/plugins"
)

// TestRustServePlugins drives the plugin family against a local index: the
// install ladder (accepted, finished, checksum-failed, mismatched), the list
// and market bodies, pages, settings, the layout, chats, the activity read,
// the forwarding ladder and the method refusals. A record left installing
// before startup covers the reconcile. Every step compares status, content
// type, cache and Allow headers and the body; the dump compares the stored
// plugin rows, chats, layout and the plugins folder, modes included.
func TestRustServePlugins(t *testing.T) {
	goBin, rustBin, worker := os.Getenv("POLYMUX_GO_SERVER"), os.Getenv("POLYMUX_RUST_SERVER"), os.Getenv("POLYMUX_OCTET_HOST")
	if goBin == "" || rustBin == "" || worker == "" {
		t.Skip("set POLYMUX_GO_SERVER, POLYMUX_RUST_SERVER, and POLYMUX_OCTET_HOST")
	}
	var reference []any
	var referenceDump string
	for _, bin := range []serveBinary{
		{file: absoluteOctetPath(t, goBin), runtime: "PiG", flags: []string{"--device-listen", "127.0.0.1:0", "--public-listen", "127.0.0.1:0"}},
		{file: absoluteOctetPath(t, rustBin), runtime: "Octet", flags: []string{"--octet-worker", absoluteOctetPath(t, worker), "--octet-agent", agentID, "--device-listen", "127.0.0.1:0", "--public-listen", "127.0.0.1:0"}},
	} {
		if !t.Run(bin.runtime, func(t *testing.T) {
			home := absoluteOctetPath(t, t.TempDir())
			data := filepath.Join(home, "data")
			seedServeAgent(t, data)

			// The packages the index will list, one tarball each.
			packages := map[string][]byte{
				"eu-bad": tarGz(t, map[string]string{
					"plugin.json": `{"name":"eu-bad","title":"Eu Bad","description":"Bad","symbol":"b","version":"1.0.0","kind":"scoped","engines":{"plugins":7}}`,
				}),
				"euvcp": tarGz(t, map[string]string{
					"plugin.json": `{"name":"euvcp","title":"Euvcp","description":"Installed & <text>","symbol":"star","selectedSymbol":"star-fill","version":"1.2.0","kind":"scoped","surface":"web","page":"index.html","engines":{"plugins":7},"settings":[{"key":"loud","title":"Loud","type":"bool","default":true},{"key":"note","title":"Note","type":"text"}]}`,
					"index.html":  "<h1>Euvcp &amp; friends</h1>\n",
					"style.css":   "body { color: rebeccapurple; }\n",
					"blob.dat":    "\x00\x01\x02binary" + strings.Repeat("\x00", 90),
				}),
				"globby": tarGz(t, map[string]string{
					"plugin.json": `{"name":"globby","title":"Globby","description":"Global one","symbol":"g","selectedSymbol":"g","version":"0.3.0","kind":"global","engines":{"plugins":1}}`,
				}),
				"mismatch": tarGz(t, map[string]string{
					"plugin.json": `{"name":"other-guy","title":"Other","description":"Wrong name","symbol":"o","version":"1.0.0","kind":"scoped","engines":{"plugins":7}}`,
				}),
				"worker": tarGz(t, map[string]string{
					"plugin.json":  `{"name":"worker","title":"Worker","description":"Workspace one","symbol":"w","selectedSymbol":"w-2","version":"1.0.0","kind":"both","surface":"web-workspace","page":"ui/home.html","activity":true,"engines":{"plugins":7}}`,
					"ui/home.html": "<h1>Home &amp; done</h1>\n",
				}),
			}
			sums := map[string]string{}
			for name, page := range packages {
				sum := sha256.Sum256(page)
				sums[name] = hex.EncodeToString(sum[:])
			}
			target := runtime.GOOS + "-" + runtime.GOARCH

			// One loopback index serves every package; the port is masked
			// in the recorded bodies so both runs compare.
			var srv *httptest.Server
			srv = httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				if r.URL.Path == "/index.json" {
					listed := func(name string) map[string]plugins.Artifact {
						return map[string]plugins.Artifact{
							target: {URL: srv.URL + "/pkg-" + name, SHA256: sums[name]},
						}
					}
					doc := plugins.Index{Format: 1, Title: "Eval index & test", Plugins: []plugins.Entry{
						{Name: "eu-bad", Title: "Eu Bad", Description: "Checksum never matches", Symbol: "b", Author: "Eval", Homepage: "https://eval.test", Kind: "scoped",
							Versions: []plugins.Release{{Version: "1.0.0", PublishTimestamp: 1740000000, Engines: plugins.Engines{Plugins: 7},
								Source: plugins.Source{Artifacts: map[string]plugins.Artifact{
									target: {URL: srv.URL + "/pkg-eu-bad", SHA256: strings.Repeat("0", 64)},
								}}}}},
						{Name: "euvcp", Title: "Euvcp", Description: "Listing & <text>", Symbol: "star", Author: "Eval", Kind: "scoped", Surface: "web",
							Versions: []plugins.Release{
								{Version: "2.0.0-beta.1", PublishTimestamp: 1750000000, Engines: plugins.Engines{Plugins: 7},
									Source: plugins.Source{Artifacts: listed("euvcp")}},
								{Version: "1.1.0", PublishTimestamp: 1730000000, Engines: plugins.Engines{Plugins: 7},
									Source: plugins.Source{Artifacts: listed("euvcp")}},
								{Version: "1.2.0", PublishTimestamp: 1740000000, Engines: plugins.Engines{Plugins: 7},
									Source: plugins.Source{Artifacts: listed("euvcp")}},
							}},
						{Name: "globby", Title: "Globby", Description: "Global one", Symbol: "g", Author: "Eval", Kind: "global",
							Versions: []plugins.Release{{Version: "0.3.0", PublishTimestamp: 1740000000, Engines: plugins.Engines{Plugins: 1},
								Source: plugins.Source{Repository: "https://source.test/eval/globby", Commit: strings.Repeat("a", 40),
									Artifacts: listed("globby")}}}},
						{Name: "mismatch", Title: "Mismatch", Description: "Package disagrees with its row", Symbol: "m", Author: "Eval", Kind: "scoped",
							Versions: []plugins.Release{{Version: "1.0.0", PublishTimestamp: 1740000000, Engines: plugins.Engines{Plugins: 7},
								Source: plugins.Source{Artifacts: listed("mismatch")}}}},
						{Name: "worker", Title: "Worker", Description: "Workspace one", Symbol: "w", Author: "Eval", Kind: "both", Surface: "web-workspace",
							Versions: []plugins.Release{{Version: "1.0.0", PublishTimestamp: 1740000000, Engines: plugins.Engines{Plugins: 7},
								Source: plugins.Source{Artifacts: listed("worker")}}}},
					}}
					page, err := json.Marshal(doc)
					if err != nil {
						t.Error(err)
						return
					}
					w.Header().Set("Content-Type", "application/json")
					_, _ = w.Write(page)
					return
				}
				body, ok := packages[strings.TrimPrefix(r.URL.Path, "/pkg-")]
				if !ok {
					http.NotFound(w, r)
					return
				}
				_, _ = w.Write(body)
			}))
			defer srv.Close()

			if err := os.MkdirAll(filepath.Join(data, "plugins"), 0o700); err != nil {
				t.Fatal(err)
			}
			if err := os.WriteFile(filepath.Join(data, "plugins", "index-url"), []byte(srv.URL+"/index.json"), 0o600); err != nil {
				t.Fatal(err)
			}

			db, err := sql.Open("sqlite3", filepath.Join(data, "polymux.db")+"?_busy_timeout=5000")
			if err != nil {
				t.Fatal(err)
			}
			seeds := []string{
				`INSERT INTO agents(id,data) VALUES('buddy','{"id":"buddy","name":"Buddy & Co","role":"","model":"m","active":false}')`,
				`INSERT INTO threads(id,agent_id,last_seq) VALUES('buddy','buddy',0)`,
				`INSERT INTO thread_members(thread_id,agent_id,position) VALUES('buddy','buddy',0)`,
				`INSERT INTO agent_definitions(agent_id,data) VALUES('buddy','{"agent":{"id":"buddy","name":"Buddy & Co","role":"","model":"m","active":false},"prompt":"assist","tools":[],"skills":[]}')`,
				`INSERT INTO agent_definitions(agent_id,data) VALUES('assistant','{"agent":{"id":"assistant","name":"Serve probe","role":"","model":"` + evalModel + `","active":false},"prompt":"assist","tools":[]}')`,
				// A record left installing by a dead install: startup fails it.
				`INSERT INTO plugins(name,data) VALUES('half','{"manifest":{"name":"half","title":"Half","description":"Still half","symbol":"h","version":"0.1.0","kind":"scoped","engines":{"plugins":1}},"state":"installing","source":"bench","title":"Half","symbol":"h","kind":"scoped"}')`,
			}
			for _, statement := range seeds {
				if _, err := db.Exec(statement); err != nil {
					t.Fatal(err)
				}
			}
			db.Close()
			bin.env = append(bin.env, "POLYMUX_MODEL_URL=http://127.0.0.1:1", "POLYMUX_MODEL="+evalModel, "POLYMUX_MODEL_KEY="+evalKey)
			process := startServe(t, bin, home, data)
			defer process.stop(t)
			client := &http.Client{Timeout: 8 * time.Second}
			defer client.CloseIdleConnections()
			owner := serveOwner(t, data)

			var step []any
			hostPort := regexp.MustCompile(`127\.0\.0\.1:\d+`)
			hideHost := func(text string) string { return hostPort.ReplaceAllString(text, "HOST") }

			// call compares a request's status, content type, cache and Allow
			// headers and its body, and returns the raw page.
			call := func(label, method, path, body string, want int, origin bool, edits ...func(string) string) string {
				t.Helper()
				request, err := http.NewRequestWithContext(t.Context(), method, process.url+path, strings.NewReader(body))
				if err != nil {
					t.Fatal(err)
				}
				request.Header.Set("Authorization", "Bearer "+owner)
				if origin {
					request.Header.Set("Origin", "https://app.polymux.test")
				}
				resp, err := client.Do(request)
				if err != nil {
					t.Fatal(err)
				}
				defer resp.Body.Close()
				page, err := io.ReadAll(resp.Body)
				if err != nil {
					t.Fatal(err)
				}
				if resp.StatusCode != want {
					t.Fatalf("%s replied HTTP %d, want %d: %s", label, resp.StatusCode, want, page)
				}
				recorded := string(page)
				for _, edit := range edits {
					recorded = edit(recorded)
				}
				step = append(step, map[string]any{
					"label": label, "method": method, "path": path,
					"status": resp.StatusCode, "type": resp.Header.Get("Content-Type"),
					"cache": resp.Header.Get("Cache-Control"), "allow": resp.Header.Get("Allow"),
					"body": recorded,
				})
				return string(page)
			}

			// waitSettled polls the list (off the record) until no plugin is
			// installing, so the next recorded read holds the settled state.
			waitSettled := func() {
				t.Helper()
				deadline := time.Now().Add(20 * time.Second)
				for {
					request, err := http.NewRequestWithContext(t.Context(), "GET", process.url+"/plugins", nil)
					if err != nil {
						t.Fatal(err)
					}
					request.Header.Set("Authorization", "Bearer "+owner)
					resp, err := client.Do(request)
					if err != nil {
						t.Fatal(err)
					}
					page, err := io.ReadAll(resp.Body)
					resp.Body.Close()
					if err != nil {
						t.Fatal(err)
					}
					var list struct {
						Installed []struct {
							Name  string `json:"name"`
							State string `json:"state"`
						} `json:"installed"`
					}
					if err := json.Unmarshal(page, &list); err != nil {
						t.Fatalf("list is unreadable: %s", page)
					}
					busy := false
					for _, plugin := range list.Installed {
						if plugin.State == "installing" {
							busy = true
						}
					}
					if !busy {
						return
					}
					if time.Now().After(deadline) {
						t.Fatalf("installs never settled: %s", page)
					}
					time.Sleep(150 * time.Millisecond)
				}
			}
			install := func(label, body string) {
				t.Helper()
				call(label, "POST", "/plugins", body, 202, false, hideHost)
				waitSettled()
			}

			// The starting state: the reconciled record and the market.
			call("list-initial", "GET", "/plugins", "", 200, false, hideHost)
			call("market-initial", "GET", "/plugins/market", "", 200, false, hideHost)
			call("market-head", "HEAD", "/plugins/market", "", 200, false)

			// The install gates.
			call("install-browser", "POST", "/plugins", `{"name":"euvcp"}`, 403, true)
			call("install-ghost", "POST", "/plugins", `{"name":"ghost"}`, 409, false)
			call("install-bad-field", "POST", "/plugins", `{"name":"euvcp","nope":1}`, 400, false)
			call("install-version-ghost", "POST", "/plugins", `{"name":"euvcp","version":"9.9.9"}`, 409, false)

			// The accepted install and the pages it serves.
			install("install-euvcp", `{"name":"euvcp"}`)
			call("list-euvcp", "GET", "/plugins", "", 200, false, hideHost)
			call("page-html", "GET", "/plugins/euvcp/ui/index.html", "", 200, false)
			call("page-css", "GET", "/plugins/euvcp/ui/style.css", "", 200, false)
			call("page-bin", "GET", "/plugins/euvcp/ui/blob.dat", "", 200, false)
			call("page-missing", "GET", "/plugins/euvcp/ui/missing.html", "", 404, false)
			call("page-escape", "GET", "/plugins/euvcp/ui/%2e%2e/index.html", "", 404, false)
			call("page-half", "GET", "/plugins/half/ui/index.html", "", 404, false)

			// The settings ladder.
			call("settings-initial", "GET", "/plugins/euvcp/settings", "", 200, false)
			call("settings-put", "PUT", "/plugins/euvcp/settings", `{"loud":false,"note":"hello"}`, 200, false)
			call("settings-after", "GET", "/plugins/euvcp/settings", "", 200, false)
			call("settings-bad-type", "PUT", "/plugins/euvcp/settings", `{"loud":"nope"}`, 400, false)
			call("settings-bad-key", "PUT", "/plugins/euvcp/settings", `{"nope":1}`, 400, false)
			call("settings-put-ghost", "PUT", "/plugins/ghost/settings", `{}`, 404, false)
			call("settings-get-ghost", "GET", "/plugins/ghost/settings", "", 404, false)
			call("settings-half", "GET", "/plugins/half/settings", "", 200, false)
			call("settings-browser", "PUT", "/plugins/euvcp/settings", `{"loud":true}`, 403, true)

			// The layout keeps what fits and drops the rest.
			call("layout-put", "PUT", "/plugins/layout", `{"switcher":["ghost","chats"],"buttons":[["euvcp","gone"],["euvcp"],["worker"]]}`, 200, false)
			call("list-layout", "GET", "/plugins", "", 200, false, hideHost)

			// The global plugin cannot bind chats; the scoped one can.
			install("install-globby", `{"name":"globby"}`)
			call("list-globby", "GET", "/plugins", "", 200, false, hideHost)
			call("chats-global", "PATCH", "/plugins/globby", `{"chats":["buddy"]}`, 400, false, hideHost)
			call("chats-set", "PATCH", "/plugins/euvcp", `{"chats":["buddy"]}`, 200, false, hideHost)
			call("chats-missing", "PATCH", "/plugins/euvcp", `{}`, 200, false, hideHost)
			call("chats-null", "PATCH", "/plugins/euvcp", `{"chats":null}`, 200, false, hideHost)
			call("chats-restore", "PATCH", "/plugins/euvcp", `{"chats":["buddy"]}`, 200, false, hideHost)
			call("chats-ghost", "PATCH", "/plugins/ghost", `{"chats":["buddy"]}`, 404, false, hideHost)
			call("chats-browser", "PATCH", "/plugins/euvcp", `{"chats":[]}`, 403, true, hideHost)

			// The workspace plugin reads activity; nobody else can.
			install("install-worker", `{"name":"worker"}`)
			call("activity-denied", "GET", "/plugins/euvcp/api/_host/activity", "", 404, false)
			call("activity-post", "POST", "/plugins/worker/api/_host/activity", "", 404, false)
			call("activity", "GET", "/plugins/worker/api/_host/activity", "", 200, false)
			call("worker-page", "GET", "/plugins/worker/ui/home.html", "", 200, false)
			call("api-tools", "GET", "/plugins/euvcp/api/tools", "", 404, false)
			call("api-tools-list", "GET", "/plugins/euvcp/api/tools/list", "", 404, false)
			call("api-gate", "GET", "/plugins/euvcp/api/gate", "", 404, false)
			call("api-anything", "GET", "/plugins/euvcp/api/anything", "", 503, false)
			call("api-options", "OPTIONS", "/plugins/euvcp/api/anything", "", 503, false)

			// The failed installs keep the words a person can act on.
			install("install-bad", `{"name":"eu-bad"}`)
			call("list-bad", "GET", "/plugins", "", 200, false, hideHost)
			install("install-mismatch", `{"name":"mismatch"}`)
			call("list-mismatch", "GET", "/plugins", "", 200, false, hideHost)

			// The market against the ready plugins, live and from its copy.
			call("market-installed", "GET", "/plugins/market", "", 200, false, hideHost)
			srv.Close()
			call("market-offline", "GET", "/plugins/market", "", 200, false, hideHost)
			call("transports", "GET", "/transports", "", 200, false)

			// The method matrix: the mux answers beside the plugin routes.
			call("plugins-options", "OPTIONS", "/plugins", "", 405, false)
			call("market-options", "OPTIONS", "/plugins/market", "", 405, false)
			call("layout-get", "GET", "/plugins/layout", "", 405, false)
			call("market-put", "PUT", "/plugins/market", "", 405, false)
			call("euvcp-put", "PUT", "/plugins/euvcp", "", 405, false)
			call("euvcp-get", "GET", "/plugins/euvcp", "", 405, false)
			call("layout-delete", "DELETE", "/plugins/layout", "", 404, false)
			call("market-patch", "PATCH", "/plugins/market", `{"chats":["buddy"]}`, 404, false)

			// Removal: the row, its chats and its folder go together.
			call("remove-euvcp", "DELETE", "/plugins/euvcp", "", 204, false)
			call("remove-bad", "DELETE", "/plugins/eu-bad", "", 204, false)
			call("remove-again", "DELETE", "/plugins/euvcp", "", 404, false)
			call("page-gone", "GET", "/plugins/euvcp/ui/index.html", "", 404, false)
			call("list-final", "GET", "/plugins", "", 200, false, hideHost)

			db, err = sql.Open("sqlite3", filepath.Join(data, "polymux.db")+"?_busy_timeout=5000")
			if err != nil {
				t.Fatal(err)
			}
			defer db.Close()
			var dump strings.Builder
			rows, err := db.Query(`SELECT 'plugin:'||name||'|'||data FROM plugins
				UNION ALL SELECT 'chat:'||name||'|'||thread_id FROM plugin_chats
				UNION ALL SELECT 'layout|'||data FROM plugin_layout WHERE id=1 ORDER BY 1`)
			if err != nil {
				t.Fatal(err)
			}
			for rows.Next() {
				var line string
				if err := rows.Scan(&line); err != nil {
					t.Fatal(err)
				}
				dump.WriteString(hideHost(line) + "\n")
			}
			if err := rows.Err(); err != nil {
				t.Fatal(err)
			}
			rows.Close()

			// The plugins folder: every name and mode the servers left.
			root := filepath.Join(data, "plugins")
			var files []string
			err = filepath.WalkDir(root, func(path string, entry fs.DirEntry, err error) error {
				if err != nil {
					return err
				}
				relative, err := filepath.Rel(root, path)
				if err != nil || relative == "." {
					return err
				}
				info, err := entry.Info()
				if err != nil {
					return err
				}
				kind := "f"
				if entry.IsDir() {
					kind = "d"
				}
				files = append(files, fmt.Sprintf("%s|%s|%04o", filepath.ToSlash(relative), kind, info.Mode().Perm()))
				return nil
			})
			if err != nil {
				t.Fatal(err)
			}
			sort.Strings(files)
			for _, line := range files {
				dump.WriteString(line + "\n")
			}

			if reference == nil {
				reference = step
				referenceDump = dump.String()
				return
			}
			if !reflect.DeepEqual(step, reference) {
				for i := range max(len(step), len(reference)) {
					var got, want any
					if i < len(step) {
						got = step[i]
					}
					if i < len(reference) {
						want = reference[i]
					}
					if !reflect.DeepEqual(got, want) {
						t.Fatalf("step %d differs:\nGo   %+v\nRust %+v", i, want, got)
					}
				}
			}
			if dump.String() != referenceDump {
				t.Fatalf("plugin dumps differ:\nGo   %s\nRust %s", referenceDump, dump.String())
			}
			t.Logf("%d plugin steps and the stored rows matched the Go server", len(step))
		}) {
			return
		}
	}
}

func tarGz(t *testing.T, files map[string]string) []byte {
	t.Helper()
	var out bytes.Buffer
	zip := gzip.NewWriter(&out)
	writer := tar.NewWriter(zip)
	names := make([]string, 0, len(files))
	for name := range files {
		names = append(names, name)
	}
	sort.Strings(names)
	for _, name := range names {
		body := files[name]
		if err := writer.WriteHeader(&tar.Header{Name: name, Mode: 0o644, Size: int64(len(body)), Typeflag: tar.TypeReg}); err != nil {
			t.Fatal(err)
		}
		if _, err := writer.Write([]byte(body)); err != nil {
			t.Fatal(err)
		}
	}
	if err := writer.Close(); err != nil {
		t.Fatal(err)
	}
	if err := zip.Close(); err != nil {
		t.Fatal(err)
	}
	return out.Bytes()
}

func tarGzExec(t *testing.T, files map[string]struct {
	body string
	mode int64
}) []byte {
	t.Helper()
	var out bytes.Buffer
	zip := gzip.NewWriter(&out)
	writer := tar.NewWriter(zip)
	names := make([]string, 0, len(files))
	for name := range files {
		names = append(names, name)
	}
	sort.Strings(names)
	for _, name := range names {
		item := files[name]
		if err := writer.WriteHeader(&tar.Header{Name: name, Mode: item.mode, Size: int64(len(item.body)), Typeflag: tar.TypeReg}); err != nil {
			t.Fatal(err)
		}
		if _, err := writer.Write([]byte(item.body)); err != nil {
			t.Fatal(err)
		}
	}
	if err := writer.Close(); err != nil {
		t.Fatal(err)
	}
	if err := zip.Close(); err != nil {
		t.Fatal(err)
	}
	return out.Bytes()
}

// TestRustServePluginService installs and launches a live plugin service
// executable on both Go and Rust, comparing API forwarding (method, query,
// body, auth token replacement, cookie stripping, blocked /tools and /gate),
// live GET /transports reporting, settings-change restart, and clean removal.
func TestRustServePluginService(t *testing.T) {
	goBin, rustBin, worker := os.Getenv("POLYMUX_GO_SERVER"), os.Getenv("POLYMUX_RUST_SERVER"), os.Getenv("POLYMUX_OCTET_HOST")
	if goBin == "" || rustBin == "" || worker == "" {
		t.Skip("set POLYMUX_GO_SERVER, POLYMUX_RUST_SERVER, and POLYMUX_OCTET_HOST")
	}
	script := `#!/usr/bin/env python3
import http.server, json, os, signal, sys

PORT = int(os.environ["POLYMUX_PLUGIN_PORT"])
TOKEN = os.environ["POLYMUX_PLUGIN_TOKEN"]
SETTINGS_PATH = os.environ.get("POLYMUX_PLUGIN_SETTINGS", "")
BOOT_LABEL = "default"
try:
    with open(SETTINGS_PATH) as f:
        BOOT_LABEL = json.load(f).get("label", "default")
except Exception:
    pass

class Handler(http.server.BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass
    def check_auth(self):
        if self.headers.get("Authorization") != "Bearer " + TOKEN:
            self.send_response(401)
            self.end_headers()
            return False
        return True
    def handle_req(self):
        if not self.check_auth():
            return
        if self.path == "/health":
            self.send_response(200)
            self.end_headers()
            self.wfile.write(b"ok")
            return
        if self.path == "/transport":
            payload = json.dumps({
                "state": "ready",
                "message": "connected",
                "api": "https://relay.example",
                "device": "relay.example:443",
            }).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.end_headers()
            self.wfile.write(payload)
            return
        length = int(self.headers.get("Content-Length") or "0")
        body = self.rfile.read(length).decode("utf-8", "replace") if length else ""
        payload = json.dumps({
            "method": self.command,
            "path": self.path,
            "cookie": self.headers.get("Cookie", ""),
            "label": BOOT_LABEL,
            "hasPublishAPI": bool(os.environ.get("POLYMUX_PUBLISH_API")),
            "hasPublishDevice": bool(os.environ.get("POLYMUX_PUBLISH_DEVICE")),
            "body": body,
        }, sort_keys=True).encode()
        self.send_response(201 if self.command == "POST" else 200)
        self.send_header("Content-Type", "application/json")
        self.send_header("X-Plugin-Echo", "yes")
        self.end_headers()
        self.wfile.write(payload)
    def do_GET(self):
        self.handle_req()
    def do_POST(self):
        self.handle_req()

server = http.server.HTTPServer(("127.0.0.1", PORT), Handler)
signal.signal(signal.SIGTERM, lambda *_: sys.exit(0))
server.serve_forever()
`
	manifest := `{
  "name": "relay",
  "title": "Relay",
  "description": "Test service plugin",
  "symbol": "bolt",
  "version": "1.0.0",
  "kind": "global",
  "service": "service.py",
  "provides": ["transport"],
  "engines": {"plugins": 7},
  "settings": [{"key": "label", "title": "Label", "type": "text", "default": "default"}]
}`
	pkg := tarGzExec(t, map[string]struct {
		body string
		mode int64
	}{
		"plugin.json": {body: manifest, mode: 0o644},
		"service.py":  {body: script, mode: 0o755},
	})
	sum := sha256.Sum256(pkg)
	digest := hex.EncodeToString(sum[:])
	target := runtime.GOOS + "-" + runtime.GOARCH

	var marketURL string
	market := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		switch r.URL.Path {
		case "/index.json":
			doc := plugins.Index{
				Format: 1,
				Title:  "Service Eval Index",
				Plugins: []plugins.Entry{{
					Name: "relay", Title: "Relay", Description: "Test service plugin", Symbol: "bolt",
					Author: "Eval", Homepage: "https://eval.test", Kind: "global",
					Versions: []plugins.Release{{
						Version: "1.0.0", PublishTimestamp: 1740000000, Engines: plugins.Engines{Plugins: 7},
						Source: plugins.Source{Artifacts: map[string]plugins.Artifact{
							target: {URL: marketURL + "/relay.tar.gz", SHA256: digest},
						}},
					}},
				}},
			}
			page, err := json.Marshal(doc)
			if err != nil {
				t.Error(err)
				return
			}
			w.Header().Set("Content-Type", "application/json")
			_, _ = w.Write(page)
		case "/relay.tar.gz":
			w.Header().Set("Content-Type", "application/gzip")
			_, _ = w.Write(pkg)
		default:
			http.NotFound(w, r)
		}
	}))
	defer market.Close()
	marketURL = market.URL

	var reference []any
	for _, bin := range []serveBinary{
		{file: absoluteOctetPath(t, goBin), runtime: "PiG", flags: []string{"--device-listen", "127.0.0.1:0", "--public-listen", "127.0.0.1:0"}},
		{file: absoluteOctetPath(t, rustBin), runtime: "Octet", flags: []string{"--octet-worker", absoluteOctetPath(t, worker), "--octet-agent", agentID, "--device-listen", "127.0.0.1:0", "--public-listen", "127.0.0.1:0"}},
	} {
		if !t.Run(bin.runtime, func(t *testing.T) {
			home := absoluteOctetPath(t, t.TempDir())
			data := filepath.Join(home, "data")
			seedServeAgent(t, data)
			bin.env = append(bin.env,
				"POLYMUX_MODEL_URL=http://127.0.0.1:1",
				"POLYMUX_MODEL="+evalModel,
				"POLYMUX_MODEL_KEY="+evalKey,
				"POLYMUX_PLUGIN_INDEX="+marketURL+"/index.json",
			)
			process := startServe(t, bin, home, data)
			defer process.stop(t)
			client := &http.Client{Timeout: 8 * time.Second}
			defer client.CloseIdleConnections()
			owner := serveOwner(t, data)

			call := func(method, path, body string, extra map[string]string) (int, http.Header, []byte) {
				t.Helper()
				req, err := http.NewRequestWithContext(t.Context(), method, process.url+path, strings.NewReader(body))
				if err != nil {
					t.Fatal(err)
				}
				req.Header.Set("Authorization", "Bearer "+owner)
				for k, v := range extra {
					req.Header.Set(k, v)
				}
				resp, err := client.Do(req)
				if err != nil {
					t.Fatal(err)
				}
				defer resp.Body.Close()
				raw, _ := io.ReadAll(resp.Body)
				return resp.StatusCode, resp.Header, raw
			}

			// 1. Install the service plugin
			status, _, raw := call("POST", "/plugins", `{"name":"relay"}`, nil)
			if status != 202 {
				t.Fatalf("install relay: HTTP %d: %s", status, raw)
			}

			// 2. Wait for the plugin service to become healthy and answer /api/echo
			waitEcho := func(wantLabel string) (int, http.Header, []byte) {
				deadline := time.Now().Add(10 * time.Second)
				for time.Now().Before(deadline) {
					st, hdr, body := call("GET", "/plugins/relay/api/echo?x=1", "", map[string]string{"Cookie": "secret=should-strip"})
					if st == 200 {
						var doc map[string]any
						if json.Unmarshal(body, &doc) == nil && doc["label"] == wantLabel {
							return st, hdr, body
						}
					}
					time.Sleep(50 * time.Millisecond)
				}
				t.Fatalf("plugin service never answered with label=%q", wantLabel)
				return 0, nil, nil
			}
			var steps []any
			record := func(label string, status int, hdr http.Header, raw []byte) {
				var doc any
				if len(raw) > 0 {
					if err := json.Unmarshal(raw, &doc); err != nil {
						doc = strings.TrimSpace(string(raw))
					}
				}
				steps = append(steps, map[string]any{
					"label":  label,
					"status": status,
					"echo":   hdr.Get("X-Plugin-Echo"),
					"cache":  hdr.Get("Cache-Control"),
					"value":  doc,
				})
			}

			st, hdr, body := waitEcho("default")
			record("echo-get", st, hdr, body)

			st, hdr, body = call("POST", "/plugins/relay/api/submit", `{"ok":true}`, nil)
			record("echo-post", st, hdr, body)

			// Internal host-only paths stay blocked even while service runs.
			st, hdr, body = call("GET", "/plugins/relay/api/tools", "", nil)
			record("blocked-tools", st, hdr, body)
			st, hdr, body = call("GET", "/plugins/relay/api/gate", "", nil)
			record("blocked-gate", st, hdr, body)

			// Live transport listing
			st, hdr, body = call("GET", "/transports", "", nil)
			record("transports-live", st, hdr, body)

			// A ready transport plugin takes the invite; an explicit `+"`iroh`"+` preference restores the direct address.
			invite := func(label string) {
				st, hdr, body := call("GET", "/network/invite", "", nil)
				text := regexp.MustCompile(`"token":"[^"]*"`).ReplaceAllString(string(body), `"token":"TOKEN"`)
				text = regexp.MustCompile(`http://127\.0\.0\.1:\d+`).ReplaceAllString(text, "http://DIRECT")
				record(label, st, hdr, []byte(text))
			}
			invite("invite-plugin")
			for _, transport := range []string{"iroh", "relay", "missing", "public"} {
				st, hdr, body = call("PATCH", "/settings", `{"transport":"`+transport+`"}`, nil)
				record("transport-"+transport, st, hdr, []byte(regexp.MustCompile(`"(revision|updatedAt)":[^,}]*`).ReplaceAllString(string(body), "")))
				invite("invite-" + transport)
			}
			call("PATCH", "/settings", `{"transport":""}`, nil)

			// Settings update restarts the service with the new settings.json
			st, hdr, body = call("PUT", "/plugins/relay/settings", `{"label":"restarted"}`, nil)
			record("settings-update", st, hdr, body)
			st, hdr, body = waitEcho("restarted")
			record("echo-after-restart", st, hdr, body)

			// Removing stops the service cleanly
			st, hdr, body = call("DELETE", "/plugins/relay", "", nil)
			record("remove", st, hdr, body)
			st, hdr, body = call("GET", "/plugins/relay/api/echo", "", nil)
			record("echo-after-remove", st, hdr, body)
			st, hdr, body = call("GET", "/transports", "", nil)
			record("transports-after-remove", st, hdr, body)

			if reference == nil {
				reference = steps
				return
			}
			if !reflect.DeepEqual(steps, reference) {
				for i := range max(len(steps), len(reference)) {
					var got, want any
					if i < len(steps) {
						got = steps[i]
					}
					if i < len(reference) {
						want = reference[i]
					}
					if !reflect.DeepEqual(got, want) {
						t.Fatalf("step %d differs:\nGo   %+v\nRust %+v", i, want, got)
					}
				}
			}
			t.Logf("%d live plugin service & transport steps matched the Go server", len(steps))
		}) {
			return
		}
	}
}
