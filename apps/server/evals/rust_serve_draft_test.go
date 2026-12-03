//go:build unix

package evals

import (
	"crypto/sha256"
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"os"
	"path/filepath"
	"reflect"
	"strings"
	"testing"
	"time"

	"github.com/CarlvinceTan/polymux/apps/server/internal/contract"
	"github.com/CarlvinceTan/polymux/apps/server/internal/store"
)

func TestRustServeDraft(t *testing.T) {
	goBin, rustBin, worker := os.Getenv("POLYMUX_GO_SERVER"), os.Getenv("POLYMUX_RUST_SERVER"), os.Getenv("POLYMUX_OCTET_HOST")
	if goBin == "" || rustBin == "" || worker == "" {
		t.Skip("set POLYMUX_GO_SERVER, POLYMUX_RUST_SERVER and POLYMUX_OCTET_HOST")
	}
	goServe := serveBinary{file: absoluteOctetPath(t, goBin), runtime: "PiG",
		flags: []string{"--device-listen", "127.0.0.1:0", "--public-listen", "127.0.0.1:0"}}
	rustServe := serveBinary{file: absoluteOctetPath(t, rustBin), runtime: "Octet",
		flags: []string{"--octet-worker", absoluteOctetPath(t, worker), "--octet-agent", agentID},
		env:   []string{"POLYMUX_MODEL_URL=http://127.0.0.1:1/v1", "POLYMUX_MODEL=unused-draft-probe", "POLYMUX_MODEL_KEY=unused-fixture"}}
	home := t.TempDir()
	data := filepath.Join(home, "data")
	seedServeAgent(t, data)
	seedDraftGroup(t, data)
	app, peer := providerReaders(t, data)
	client := &http.Client{Timeout: 8 * time.Second}
	defer client.CloseIdleConnections()

	const direct = "/threads/" + agentID + "/draft"
	const group = "/threads/draft-group/draft"
	const other = "/threads/draft-second/draft"
	const zero = `{"revision":0,"writeID":"","value":{"text":"","mentions":[]}}`
	const write = `{"revision":0,"writeID":"first-draft-write","value":{"text":"🌱 Café","mentions":[{"id":"ref","text":"Café","location":3,"length":4}],"reply":{"messageID":"reply-fixture","role":"assistant","text":"Held draft reply","partIndex":0}}}`
	const saved = `{"revision":1,"writeID":"first-draft-write","value":{"text":"🌱 Café","mentions":[{"id":"ref","text":"Café","location":3,"length":4}],"reply":{"messageID":"reply-fixture","role":"assistant","text":"Held draft reply","partIndex":0}}}`
	const stale = `{"revision":0,"writeID":"another-draft-id","value":{"text":"stale","mentions":[]}}`
	const cleared = `{"revision":2,"writeID":"clear-draft-write","value":{"text":"","mentions":[]}}`
	const unicode = `{"revision":0,"writeID":"unicode-draft-write","value":{"mentions":[{"id":"plant","text":"Plant"}]},"VALUE":{"TEXT":"\ud800 🌱","mentions":[{"location":2,"length":2}]}}`
	const normalized = `{"revision":1,"writeID":"unicode-draft-write","value":{"text":"� 🌱","mentions":[{"id":"plant","text":"Plant","location":2,"length":2}]}}`

	pig := startServe(t, goServe, home, data)
	owner := serveOwner(t, data)
	check := func(process serveProcess, method, route, token, body string, status int, want string) {
		t.Helper()
		result := serveRequest(t, client, method, process.url+route, token, body, status)
		defer result.Body.Close()
		raw, err := io.ReadAll(result.Body)
		if err != nil {
			t.Fatal(err)
		}
		if status != 401 && status != 403 && result.Header.Get("Cache-Control") != "no-store" {
			t.Fatalf("%s %s cache control = %q", method, route, result.Header.Get("Cache-Control"))
		}
		if method == "HEAD" && len(raw) != 0 {
			t.Fatalf("%s %s returned body %q", method, route, raw)
		}
		if want != "" {
			var got, expected any
			if err := json.Unmarshal(raw, &got); err != nil {
				t.Fatalf("%s: invalid JSON %q: %v", route, raw, err)
			}
			if err := json.Unmarshal([]byte(want), &expected); err != nil {
				t.Fatal(err)
			}
			if !reflect.DeepEqual(got, expected) {
				t.Fatalf("%s %s returned %s, want %s", method, route, raw, want)
			}
		}
	}
	for _, p := range []string{direct, group} {
		check(pig, "GET", p, app, "", 200, zero)
		check(pig, "HEAD", p, app, "", 200, "")
		check(pig, "PUT", p, app, write, 200, saved)
		check(pig, "HEAD", p, app, "", 409, "")
		check(pig, "PUT", p, owner, stale, 409, saved)
	}
	check(pig, "PUT", other, owner, unicode, 200, normalized)
	pig.stop(t)

	bootstrap := startServe(t, serveBinary{file: rustServe.file, runtime: "bootstrap", flags: []string{"--bootstrap-only"}}, home, data)
	check(bootstrap, "GET", direct, app, "", 200, saved)
	serveRequest(t, client, "PUT", bootstrap.url+direct, owner, stale, 503).Body.Close()
	bootstrap.stop(t)

	octet := startServe(t, rustServe, home, data)
	check(octet, "GET", direct, "", "", 401, "")
	check(octet, "GET", direct, peer, "", 403, "")
	check(octet, "GET", "/threads/draft-missing/draft", owner, "", 404, "")
	for _, p := range []string{direct, group} {
		check(octet, "GET", p, app, "", 200, saved)
		check(octet, "HEAD", p, app, "", 409, "")
		check(octet, "PUT", p, owner, strings.Replace(write, "Café", "Ignored", 1), 200, saved)
		check(octet, "PUT", p, owner, stale, 409, saved)
		check(octet, "PUT", p, owner, strings.Replace(write, `"length":4`, `"length":5`, 1), 400, "")
		check(octet, "PUT", p, owner, `{"revision":1,"writeID":"clear-draft-write","value":null}`, 200, cleared)
		check(octet, "PUT", p, app, stale, 409, cleared)
	}
	groupWinner := raceDraft(t, client, octet.url+group, owner, app)
	for _, action := range []string{"begin", "seal"} {
		serveRequest(t, client, "POST", octet.url+"/maintenance", owner,
			fmt.Sprintf(`{"id":"draft-test-update-id","action":%q}`, action), 200).Body.Close()
	}
	check(octet, "GET", direct, owner, "", 200, cleared)
	serveRequest(t, client, "PUT", octet.url+direct, owner,
		`{"revision":2,"writeID":"sealed-draft-write","value":{"text":"Do not store."}}`, 503).Body.Close()
	serveRequest(t, client, "POST", octet.url+"/maintenance", owner,
		`{"id":"draft-test-update-id","action":"cancel"}`, 200).Body.Close()
	check(octet, "GET", direct, owner, "", 200, cleared)
	verifyDraftLinkRefusal(t, octet, client, data, direct, owner)
	verifyDraftHeadRefusal(t, octet, client, data, other, owner)
	check(octet, "GET", other, owner, "", 200, normalized)
	updated := strings.Replace(strings.ReplaceAll(unicode, "unicode-draft-write", "updated-draft-write"), `"revision":0`, `"revision":1`, 1)
	normalizedUpdate := strings.Replace(strings.ReplaceAll(normalized, "unicode-draft-write", "updated-draft-write"), `"revision":1`, `"revision":2`, 1)
	check(octet, "PUT", other, owner, updated, 200, normalizedUpdate)
	octet.stop(t)

	handback := startServe(t, goServe, home, data)
	check(handback, "GET", direct, app, "", 200, cleared)
	check(handback, "PUT", direct, owner, stale, 409, cleared)
	check(handback, "GET", group, app, "", 200, groupWinner)
	check(handback, "PUT", group, owner, stale, 409, groupWinner)
	check(handback, "GET", other, app, "", 200, normalizedUpdate)
	handback.stop(t)
}

func verifyDraftHeadRefusal(t *testing.T, process serveProcess, client *http.Client, data, route, token string) {
	t.Helper()
	file := filepath.Join(data, "drafts", fmt.Sprintf("%x.json", sha256.Sum256([]byte("draft-second"))))
	before, err := os.ReadFile(file)
	if err != nil {
		t.Fatal(err)
	}
	invalid := strings.Replace(string(before), `"revision":1`, `"revision":0`, 1)
	if invalid == string(before) {
		t.Fatalf("could not inject revision-zero draft: %s", before)
	}
	if err := os.WriteFile(file, []byte(invalid), 0600); err != nil {
		t.Fatal(err)
	}
	serveRequest(t, client, "HEAD", process.url+route, token, "", 500).Body.Close()
	after, err := os.ReadFile(file)
	if err != nil || string(after) != invalid {
		t.Fatalf("HEAD changed malformed draft: %q (%v)", after, err)
	}
	if err := os.WriteFile(file, before, 0600); err != nil {
		t.Fatal(err)
	}
}

func verifyDraftLinkRefusal(t *testing.T, process serveProcess, client *http.Client, data, route, token string) {
	t.Helper()
	name := fmt.Sprintf("%x.json", sha256.Sum256([]byte(agentID)))
	file := filepath.Join(data, "drafts", name)
	target := filepath.Join(data, "draft-link-target")
	if err := os.Rename(file, target); err != nil {
		t.Fatal(err)
	}
	before, err := os.ReadFile(target)
	if err != nil {
		t.Fatal(err)
	}
	if err := os.Symlink(target, file); err != nil {
		t.Fatal(err)
	}
	serveRequest(t, client, "GET", process.url+route, token, "", 500).Body.Close()
	serveRequest(t, client, "PUT", process.url+route, token,
		`{"revision":2,"writeID":"linked-draft-write","value":{"text":"Do not store."}}`, 500).Body.Close()
	after, err := os.ReadFile(target)
	if err != nil || string(after) != string(before) {
		t.Fatalf("linked target changed: %v", err)
	}
	if err := os.Rename(target, file); err != nil {
		t.Fatal(err)
	}
}

func raceDraft(t *testing.T, client *http.Client, endpoint string, tokens ...string) string {
	t.Helper()
	type outcome struct {
		status int
		body   string
		err    error
	}
	result := make(chan outcome, len(tokens))
	start := make(chan struct{})
	for slot, token := range tokens {
		go func() {
			body := fmt.Sprintf(`{"revision":2,"writeID":"concurrent-draft-%d","value":{"text":"revision-%d"}}`, slot, slot)
			req, err := http.NewRequestWithContext(t.Context(), "PUT", endpoint, strings.NewReader(body))
			if err != nil {
				result <- outcome{err: err}
				return
			}
			req.Header.Set("Authorization", "Bearer "+token)
			<-start
			res, err := client.Do(req)
			if err != nil {
				result <- outcome{err: err}
				return
			}
			defer res.Body.Close()
			raw, err := io.ReadAll(res.Body)
			result <- outcome{res.StatusCode, string(raw), err}
		}()
	}
	close(start)
	a, b := <-result, <-result
	if a.status == 409 {
		a, b = b, a
	}
	if a.err != nil || b.err != nil || a.status != 200 || b.status != 409 || a.body != b.body ||
		!strings.Contains(a.body, `"revision":3`) {
		t.Fatalf("concurrent draft writes: %+v and %+v", a, b)
	}
	return a.body
}

func seedDraftGroup(t *testing.T, data string) {
	t.Helper()
	s, err := store.Open(t.Context(), filepath.Join(data, "polymux.db"))
	if err != nil {
		t.Fatal(err)
	}
	defer s.Close()
	if err := s.Register(t.Context(), []contract.Agent{{ID: "draft-second", Name: "Second"}}); err != nil {
		t.Fatal(err)
	}
	if _, err := s.CreateThread(t.Context(), "draft-group", contract.CreateThreadRequest{AgentIDs: []string{agentID, "draft-second"}}); err != nil {
		t.Fatal(err)
	}
}
