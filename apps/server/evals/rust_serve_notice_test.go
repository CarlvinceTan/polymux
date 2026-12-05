//go:build unix

package evals

import (
	"encoding/json"
	"io"
	"net/http"
	"os"
	"path/filepath"
	"reflect"
	"strings"
	"testing"
	"time"

	"github.com/CarlvinceTan/polymux/apps/server/internal/store"
)

func TestRustServeNotifications(t *testing.T) {
	goBin, rustBin, worker := os.Getenv("POLYMUX_GO_SERVER"), os.Getenv("POLYMUX_RUST_SERVER"), os.Getenv("POLYMUX_OCTET_HOST")
	if goBin == "" || rustBin == "" || worker == "" {
		t.Skip("set POLYMUX_GO_SERVER, POLYMUX_RUST_SERVER, and POLYMUX_OCTET_HOST")
	}
	var reference []any
	// Both runs seed the same rows, so the seed is fixed before either starts:
	// computing it per run made the timestamps drift across a second boundary.
	now := time.Now().UTC().Truncate(time.Second)
	for _, bin := range []serveBinary{
		{file: absoluteOctetPath(t, goBin), runtime: "PiG", flags: []string{"--device-listen", "127.0.0.1:0", "--public-listen", "127.0.0.1:0"}},
		{file: absoluteOctetPath(t, rustBin), runtime: "Octet", flags: []string{"--octet-worker", absoluteOctetPath(t, worker), "--octet-agent", agentID}},
	} {
		if !t.Run(bin.runtime, func(t *testing.T) {
			home := absoluteOctetPath(t, t.TempDir())
			data := filepath.Join(home, "data")
			seedServeAgent(t, data)
			db, err := store.Open(t.Context(), filepath.Join(data, "polymux.db"))
			if err != nil {
				t.Fatal(err)
			}
			// Seeded at second granularity from one fixed clock.
			recent := now.Add(-time.Hour).Format(time.RFC3339)
			stale := now.Add(-40 * 24 * time.Hour).Format(time.RFC3339)
			_, err = db.DB.ExecContext(t.Context(),
				`INSERT INTO threads(id,agent_id) VALUES('work',?);
				 INSERT INTO thread_members(thread_id,agent_id,position) VALUES('work',?,0);
				 INSERT INTO notices(thread_id,notice_key,data) VALUES
				 ('work','seed-1',json_set('{"body":"First","outcome":"done","seq":0,"conversationID":"work","messageID":"","agentID":"assistant","title":"Polly","createdAt":""}','$.createdAt',?)),
				 ('work','seed-2',json_set('{"body":"Second","outcome":"failed","seq":0,"conversationID":"work","messageID":"","agentID":"assistant","title":"Polly","createdAt":""}','$.createdAt',?)),
				 ('work','seed-3',json_set('{"body":"Stale","outcome":"done","seq":0,"conversationID":"work","messageID":"","agentID":"assistant","title":"Polly","createdAt":""}','$.createdAt',?));
				 UPDATE notices SET data=json_set(data,'$.seq',seq);`, agentID, agentID, recent, recent, stale)
			_ = db.Close()
			if err != nil {
				t.Fatal(err)
			}
			bin.env = append(bin.env, "POLYMUX_MODEL_URL=http://127.0.0.1:1", "POLYMUX_MODEL="+evalModel, "POLYMUX_MODEL_KEY="+evalKey)
			if bin.runtime == "PiG" {
				bin.env = append(bin.env, "POLYMUX_AGENTS="+filepath.Join(data, "agents.json"))
			}
			process := startServe(t, bin, home, data)
			client := &http.Client{Timeout: 8 * time.Second}
			defer client.CloseIdleConnections()
			script := &noticeScript{t: t, client: client, url: process.url, owner: serveOwner(t, data)}
			script.run()
			process.stop(t)
			steps := append(script.steps, map[string]any{"devices": noticeDevices(t, data)})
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
			t.Logf("%d notification steps matched the Go server", len(steps))
		}) {
			return
		}
	}
}

func noticeDevices(t *testing.T, data string) []any {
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

type noticeScript struct {
	t      *testing.T
	client *http.Client
	url    string
	owner  string
	steps  []any
}

func (s *noticeScript) raw(method, path, body string, headers map[string]string, want int) any {
	s.t.Helper()
	request, err := http.NewRequestWithContext(s.t.Context(), method, s.url+path, strings.NewReader(body))
	if err != nil {
		s.t.Fatal(err)
	}
	request.Header.Set("Authorization", "Bearer "+s.owner)
	for name, value := range headers {
		request.Header.Set(name, value)
	}
	resp, err := s.client.Do(request)
	if err != nil {
		s.t.Fatal(err)
	}
	defer resp.Body.Close()
	page, err := io.ReadAll(resp.Body)
	if err != nil {
		s.t.Fatal(err)
	}
	if resp.StatusCode != want {
		s.t.Fatalf("%s %s replied HTTP %d, want %d: %s", method, path, resp.StatusCode, want, page)
	}
	var value any
	if len(page) > 0 {
		if err := json.Unmarshal(page, &value); err != nil {
			value = strings.TrimSpace(string(page))
		}
	}
	if allow := resp.Header.Get("Allow"); allow != "" {
		s.steps = append(s.steps, map[string]any{"allow": allow})
	}
	return value
}

func (s *noticeScript) call(label, method, path, body string, want int) any {
	s.t.Helper()
	value := s.raw(method, path, body, nil, want)
	s.steps = append(s.steps, map[string]any{"label": label, "value": value})
	return value
}

// waitPruned records the cursor-mode page once both servers have dropped the stale seed.
func (s *noticeScript) waitPruned() {
	s.t.Helper()
	deadline := time.Now().Add(15 * time.Second)
	for {
		page, ok := s.raw("GET", "/notifications", "", nil, 200).(map[string]any)
		if !ok {
			s.t.Fatal("notifications cursor page is not an object")
		}
		if page["cursor"] == float64(2) && len(page["notices"].([]any)) == 0 {
			s.steps = append(s.steps, map[string]any{"label": "cursor", "value": page})
			return
		}
		if time.Now().After(deadline) {
			s.t.Fatalf("stale notice was never pruned: %v", page)
		}
		time.Sleep(200 * time.Millisecond)
	}
}

func (s *noticeScript) run() {
	s.waitPruned()
	s.call("all", "GET", "/notifications?after=0", "", 200)
	s.call("second", "GET", "/notifications?after=1", "", 200)
	s.call("done", "GET", "/notifications?after=999", "", 200)
	s.call("empty-cursor", "GET", "/notifications?after=", "", 200)
	s.call("negative", "GET", "/notifications?after=-1", "", 400)
	s.call("text", "GET", "/notifications?after=abc", "", 400)
	s.raw("PUT", "/notifications/device", `{}`, map[string]string{"Origin": "https://example.test"}, 403)
	s.raw("PUT", "/notifications/device", `{}`, map[string]string{"Sec-Fetch-Site": "cross-site"}, 403)
	device := `{"id":"installation-000001","token":"0a1b2c3d4e5f60718293a4b5c6d7e8f9","environment":"sandbox","server":"https://push.example","enabled":true,"muted":["assistant"]}`
	s.call("register", "PUT", "/notifications/device", device, 200)
	s.call("replace", "PUT", "/notifications/device",
		`{"id":"installation-000001","token":"00112233445566778899aabbccddeeff","environment":"production","server":"https://push.example","enabled":false}`, 200)
	s.call("short-id", "PUT", "/notifications/device", strings.Replace(device, `"installation-000001"`, `"short"`, 1), 400)
	s.call("bad-env", "PUT", "/notifications/device", strings.Replace(device, `"sandbox"`, `"development"`, 1), 400)
	s.call("bad-token", "PUT", "/notifications/device", strings.Replace(device, `"0a1b2c3d4e5f60718293a4b5c6d7e8f9"`, `"not-hex"`, 1), 400)
	s.call("empty-muted", "PUT", "/notifications/device", strings.Replace(device, `["assistant"]`, `[""]`, 1), 400)
	s.call("unknown", "PUT", "/notifications/device", `{"id":"installation-000002","bogus":1}`, 400)
	s.call("two", "PUT", "/notifications/device", `{}`+`{}`, 400)

	s.raw("PUT", "/notifications", `{}`, nil, 405)
	s.raw("GET", "/notifications/device", "", nil, 405)
}
