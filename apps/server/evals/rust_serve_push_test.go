//go:build unix

package evals

import (
	"crypto/ecdsa"
	"crypto/elliptic"
	"crypto/rand"
	"crypto/x509"
	"encoding/json"
	"encoding/pem"
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"reflect"
	"strconv"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/CarlvinceTan/polymux/apps/server/internal/store"
)

// TestRustServePush compares how both servers register an installation with an
// APNs key configured, then drives the Rust delivery worker against a loopback
// APNs stub.
func TestRustServePush(t *testing.T) {
	goBin, rustBin := os.Getenv("POLYMUX_GO_SERVER"), os.Getenv("POLYMUX_RUST_SERVER")
	if goBin == "" || rustBin == "" {
		t.Skip("set POLYMUX_GO_SERVER and POLYMUX_RUST_SERVER to locally built binaries")
	}
	env := apnsEnv(t)
	home := t.TempDir()
	data := filepath.Join(home, "data")
	seedServeAgent(t, data)
	var reference []any
	for _, bin := range []serveBinary{
		{file: absoluteOctetPath(t, goBin), runtime: "PiG", env: env,
			flags: []string{"--device-listen", "127.0.0.1:0", "--public-listen", "127.0.0.1:0"}},
		{file: absoluteOctetPath(t, rustBin), runtime: "bootstrap", env: env,
			flags: []string{"--bootstrap-only"}},
	} {
		if !t.Run(bin.runtime, func(t *testing.T) {
			process := startServe(t, bin, home, data)
			client := &http.Client{Timeout: 8 * time.Second}
			defer client.CloseIdleConnections()
			steps := registerPush(t, client, process.url, serveOwner(t, data))
			process.stop(t)
			steps = append(steps, pushRows(t, data))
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
			t.Logf("%d push registration steps matched the Go server", len(steps))
		}) {
			return
		}
	}
	if available := reference[0].(map[string]any)["value"].(map[string]any)["available"]; available != true {
		t.Fatalf("a configured APNs key must report available, got %v", available)
	}
	t.Run("delivery", func(t *testing.T) {
		deliverPush(t, serveBinary{file: absoluteOctetPath(t, rustBin), runtime: "Rust", env: env,
			flags: []string{"--bootstrap-only"}})
	})
}

// apnsEnv writes the ES256 signing key both servers read.
func apnsEnv(t *testing.T) []string {
	t.Helper()
	key, err := ecdsa.GenerateKey(elliptic.P256(), rand.Reader)
	if err != nil {
		t.Fatal(err)
	}
	data, err := x509.MarshalPKCS8PrivateKey(key)
	if err != nil {
		t.Fatal(err)
	}
	path := filepath.Join(t.TempDir(), "fixture.p8")
	if err := os.WriteFile(path, pem.EncodeToMemory(&pem.Block{Type: "PRIVATE KEY", Bytes: data}), 0600); err != nil {
		t.Fatal(err)
	}
	return []string{
		"POLYMUX_APNS_KEY_FILE=" + path,
		"POLYMUX_APNS_KEY_ID=TESTKEY123",
		"POLYMUX_APNS_TEAM_ID=TESTTEAM12",
	}
}

func registerPush(t *testing.T, client *http.Client, url, owner string) []any {
	t.Helper()
	put := func(body string) any {
		t.Helper()
		response := serveRequest(t, client, "PUT", url+"/notifications/device", owner, body, 200)
		defer response.Body.Close()
		var value any
		if err := json.NewDecoder(response.Body).Decode(&value); err != nil {
			t.Fatal(err)
		}
		return value
	}
	steps := []any{
		map[string]any{"label": "register", "value": put(`{"id":"installation-000001","token":"0a1b2c3d4e5f60718293a4b5c6d7e8f9","environment":"sandbox","server":"https://push.example","enabled":true,"muted":["assistant"]}`)},
		map[string]any{"label": "disabled", "value": put(`{"id":"installation-000001","token":"00112233445566778899aabbccddeeff","environment":"production","server":"https://push.example","enabled":false}`)},
	}
	// A browser origin still cannot register an installation.
	request, err := http.NewRequestWithContext(t.Context(), "PUT", url+"/notifications/device", strings.NewReader(`{}`))
	if err != nil {
		t.Fatal(err)
	}
	request.Header.Set("Authorization", "Bearer "+owner)
	request.Header.Set("Origin", "https://example.test")
	response, err := client.Do(request)
	if err != nil {
		t.Fatal(err)
	}
	defer response.Body.Close()
	if response.StatusCode != 403 {
		t.Fatalf("browser registration replied HTTP %d, want 403", response.StatusCode)
	}
	return steps
}

// pushRows reads the installation rows both servers wrote.
func pushRows(t *testing.T, data string) []any {
	t.Helper()
	db, err := store.Open(t.Context(), filepath.Join(data, "polymux.db"))
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	rows, err := db.DB.QueryContext(t.Context(), `SELECT d.id,d.token,d.environment,d.server,d.enabled,
		CASE WHEN d.pairing<>'' THEN '<bound>' ELSE d.pairing END,d.muted,
		(SELECT count(*) FROM push_queue q WHERE q.device_id=d.id) FROM push_devices d ORDER BY d.id`)
	if err != nil {
		t.Fatal(err)
	}
	defer rows.Close()
	var found []any
	for rows.Next() {
		var id, token, environment, server, pairing, muted string
		var enabled, queued int
		if err := rows.Scan(&id, &token, &environment, &server, &enabled, &pairing, &muted, &queued); err != nil {
			t.Fatal(err)
		}
		found = append(found, map[string]any{
			"id": id, "token": token, "environment": environment, "server": server,
			"enabled": enabled, "pairing": pairing, "muted": muted, "queued": queued,
		})
	}
	if err := rows.Err(); err != nil {
		t.Fatal(err)
	}
	return found
}

// apnsStub stands in for Apple: one canned status per attempt, remembering what
// the server sent.
type apnsStub struct {
	mu      sync.Mutex
	codes   []int
	paths   []string
	headers []http.Header
	bodies  [][]byte
}

func (s *apnsStub) ServeHTTP(w http.ResponseWriter, r *http.Request) {
	body, _ := io.ReadAll(r.Body)
	s.mu.Lock()
	index := len(s.paths)
	s.paths = append(s.paths, r.URL.Path)
	s.headers = append(s.headers, r.Header.Clone())
	s.bodies = append(s.bodies, body)
	code := 500
	if index < len(s.codes) {
		code = s.codes[index]
	}
	s.mu.Unlock()
	switch code {
	case 410:
		w.WriteHeader(code)
		_, _ = w.Write([]byte(`{"reason":"Unregistered"}`))
	case 429:
		w.Header().Set("Retry-After", "5")
		w.WriteHeader(code)
		_, _ = w.Write([]byte(`{"reason":"TooManyRequests"}`))
	case 200:
		w.WriteHeader(code)
	default:
		w.WriteHeader(code)
		_, _ = w.Write([]byte(`{"reason":"InternalServerError"}`))
	}
}

func (s *apnsStub) attempts() (int, []string, []http.Header, [][]byte) {
	s.mu.Lock()
	defer s.mu.Unlock()
	return len(s.paths), append([]string(nil), s.paths...), append([]http.Header(nil), s.headers...), append([][]byte(nil), s.bodies...)
}

// deliverPush drives one Rust server against the stub with four queued notices:
// delivered, unregistered, throttled, and a provider failure.
func deliverPush(t *testing.T, bin serveBinary) {
	t.Helper()
	stub := &apnsStub{codes: []int{200, 410, 429, 500}}
	server := httptest.NewServer(stub)
	defer server.Close()
	home := t.TempDir()
	data := filepath.Join(home, "data")
	seedServeAgent(t, data)
	bin.env = append(bin.env, "POLYMUX_APNS_ENDPOINT="+server.URL)

	// Register four installations so a revoked token cannot hide the later rows.
	process := startServe(t, bin, home, data)
	client := &http.Client{Timeout: 8 * time.Second}
	defer client.CloseIdleConnections()
	owner := serveOwner(t, data)
	var devices []string
	for i := 1; i <= 4; i++ {
		id := fmt.Sprintf("installation-%06d", i)
		body := fmt.Sprintf(`{"id":%q,"token":%q,"environment":"sandbox","server":"http://server.test:7337","enabled":true}`, id, strings.Repeat("0a", 16))
		register := serveRequest(t, client, "PUT", process.url+"/notifications/device", owner, body, 200)
		_ = register.Body.Close()
		devices = append(devices, id)
	}
	process.stop(t)

	seedQueued(t, data, devices)
	process = startServe(t, bin, home, data)

	deadline := time.Now().Add(30 * time.Second)
	for {
		attempts, _, _, _ := stub.attempts()
		if attempts >= len(devices) {
			break
		}
		if time.Now().After(deadline) {
			t.Fatalf("delivery attempts %d, want %d", attempts, len(devices))
		}
		time.Sleep(50 * time.Millisecond)
	}
	// Retry offsets are read against when the pass finished, not when the test ends.
	settled := time.Now().Unix()
	// A deferred row must wait for its retry_at, not spin.
	time.Sleep(3 * time.Second)
	attempts, paths, headers, bodies := stub.attempts()
	if attempts != len(devices) {
		t.Fatalf("delivery attempts %d, want %d", attempts, len(devices))
	}

	token := strings.Repeat("0a", 16)
	if paths[0] != "/3/device/"+token {
		t.Fatalf("delivery path %q", paths[0])
	}
	if authorization := headers[0].Get("Authorization"); !strings.HasPrefix(authorization, "bearer ") || len(strings.Split(authorization, ".")) != 3 {
		t.Fatalf("authorization %q is not a provider JWT", authorization)
	}
	if headers[0].Get("apns-push-type") != "alert" || headers[0].Get("apns-topic") != "com.flarehq.polymux.app" {
		t.Fatalf("push envelope %v", headers[0])
	}
	if collapse := headers[0].Get("apns-collapse-id"); len(collapse) == 0 || len(collapse) > 64 {
		t.Fatalf("collapse id %q", collapse)
	}
	var payload map[string]any
	if err := json.Unmarshal(bodies[0], &payload); err != nil || len(bodies[0]) > 4096 {
		t.Fatalf("payload %q: %v", bodies[0], err)
	}
	if payload["server"] != "http://server.test:7337" || payload["conversationID"] != "push" {
		t.Fatalf("routing payload %v", payload)
	}
	if alert := payload["aps"].(map[string]any)["alert"].(map[string]any); alert["title"] != "Polly" || alert["body"] != "Notice 1" {
		t.Fatalf("notice body %v", alert)
	}

	process.stop(t)
	states := pushOutcomes(t, data, settled)
	want := []map[string]any{
		{"state": "sent", "attempts": 1, "enabled": 1, "retry": ""},
		{"state": "invalid", "attempts": 1, "enabled": 0, "retry": ""},
		{"state": "pending", "attempts": 1, "enabled": 1, "retry": "5"},
		{"state": "pending", "attempts": 1, "enabled": 1, "retry": "120"},
	}
	if !reflect.DeepEqual(states, want) {
		t.Fatalf("push outcomes\nRust %+v\nwant %+v", states, want)
	}
}

// seedQueued writes one recent notice and one queue row per installation.
func seedQueued(t *testing.T, data string, devices []string) {
	t.Helper()
	db, err := store.Open(t.Context(), filepath.Join(data, "polymux.db"))
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	recent := time.Now().UTC().Truncate(time.Second).Format(time.RFC3339)
	if _, err := db.DB.ExecContext(t.Context(), `INSERT OR IGNORE INTO threads(id,agent_id) VALUES('push',?)`, agentID); err != nil {
		t.Fatal(err)
	}
	for i, device := range devices {
		key := fmt.Sprintf("queued-%d", i+1)
		notice := fmt.Sprintf(`{"body":"Notice %d","outcome":"done","seq":0,"conversationID":"push","messageID":"message-%d","agentID":%q,"title":"Polly","createdAt":""}`, i+1, i+1, agentID)
		if _, err := db.DB.ExecContext(t.Context(),
			`INSERT INTO notices(thread_id,notice_key,data) VALUES('push',?,json_set(?,'$.createdAt',?))`,
			key, notice, recent); err != nil {
			t.Fatal(err)
		}
		if _, err := db.DB.ExecContext(t.Context(),
			`UPDATE notices SET data=json_set(data,'$.seq',seq) WHERE notice_key=?`, key); err != nil {
			t.Fatal(err)
		}
		if _, err := db.DB.ExecContext(t.Context(),
			`INSERT INTO push_queue(notice_seq,device_id) SELECT seq,? FROM notices WHERE notice_key=?`,
			device, key); err != nil {
			t.Fatal(err)
		}
	}
}

// pushOutcomes reports each queue row with its device, and how far off its retry
// is from the pass that queued it, rounded to five seconds.
func pushOutcomes(t *testing.T, data string, settled int64) []map[string]any {
	t.Helper()
	db, err := store.Open(t.Context(), filepath.Join(data, "polymux.db"))
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	rows, err := db.DB.QueryContext(t.Context(), `SELECT q.state,q.attempts,d.id,d.enabled,q.retry_at
		FROM push_queue q JOIN push_devices d ON d.id=q.device_id ORDER BY q.notice_seq,d.id`)
	if err != nil {
		t.Fatal(err)
	}
	defer rows.Close()
	var found []map[string]any
	for rows.Next() {
		var state, id string
		var attempts, enabled int
		var retryAt *int64
		if err := rows.Scan(&state, &attempts, &id, &enabled, &retryAt); err != nil {
			t.Fatal(err)
		}
		retry := ""
		if retryAt != nil {
			seconds := (*retryAt - settled + 2) / 5 * 5
			retry = strconv.FormatInt(seconds, 10)
		}
		found = append(found, map[string]any{
			"state": state, "attempts": attempts, "enabled": enabled, "retry": retry,
		})
	}
	if err := rows.Err(); err != nil {
		t.Fatal(err)
	}
	return found
}
