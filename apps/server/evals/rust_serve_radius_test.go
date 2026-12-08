//go:build unix

package evals

import (
	"database/sql"
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"os"
	"path/filepath"
	"regexp"
	"strings"
	"testing"
	"time"

	"github.com/CarlvinceTan/polymux/apps/server/internal/agentruntime"
	"github.com/CarlvinceTan/polymux/apps/server/internal/contract"
	"github.com/CarlvinceTan/polymux/apps/server/internal/store"
)

// TestRustServeRadius runs what a Radius provider can do through both servers: its entry among
// the provider options, creating it, saving a key, the listing afterwards, and a chat turn for a
// bot pinned to it. Radius advertises OAuth in PiG but carries no login, so the two servers must
// agree on every answer. Every outbound request is pointed at a dead proxy, so nothing reaches the
// real gateway; TestRustServeRadiusGateway runs the turn against a loopback gateway instead.
func TestRustServeRadius(t *testing.T) {
	goBin, rustBin, worker := os.Getenv("POLYMUX_GO_SERVER"), os.Getenv("POLYMUX_RUST_SERVER"), os.Getenv("POLYMUX_OCTET_HOST")
	if goBin == "" || rustBin == "" || worker == "" {
		t.Skip("set POLYMUX_GO_SERVER, POLYMUX_RUST_SERVER and POLYMUX_OCTET_HOST")
	}
	dead := []string{"HTTP_PROXY=http://127.0.0.1:1", "HTTPS_PROXY=http://127.0.0.1:1", "ALL_PROXY=http://127.0.0.1:1",
		"http_proxy=http://127.0.0.1:1", "https_proxy=http://127.0.0.1:1", "all_proxy=http://127.0.0.1:1"}
	var want []string
	for _, bin := range []serveBinary{
		{file: absoluteOctetPath(t, goBin), runtime: "PiG", flags: []string{"--device-listen", "127.0.0.1:0", "--public-listen", "127.0.0.1:0"}, env: dead},
		{file: absoluteOctetPath(t, rustBin), runtime: "Octet", flags: []string{"--octet-worker", absoluteOctetPath(t, worker), "--octet-agent", agentID, "--device-listen", "127.0.0.1:0", "--public-listen", "127.0.0.1:0"}, env: dead},
	} {
		if !t.Run(bin.runtime, func(t *testing.T) {
			home := absoluteOctetPath(t, t.TempDir())
			data := filepath.Join(home, "data")
			seedRadiusAgent(t, data)
			bin.env = append(bin.env, "POLYMUX_MODEL_URL=http://127.0.0.1:1", "POLYMUX_MODEL="+evalModel, "POLYMUX_MODEL_KEY="+evalKey)
			process := startServe(t, bin, home, data)
			defer process.stop(t)
			client := &http.Client{Timeout: 20 * time.Second}
			defer client.CloseIdleConnections()
			owner := serveOwner(t, data)
			var got []string
			record := func(name, method, path, body string) string {
				t.Helper()
				req, err := http.NewRequestWithContext(t.Context(), method, process.url+path, strings.NewReader(body))
				if err != nil {
					t.Fatal(err)
				}
				req.Header.Set("Authorization", "Bearer "+owner)
				resp, err := client.Do(req)
				if err != nil {
					t.Fatal(err)
				}
				raw, _ := io.ReadAll(resp.Body)
				_ = resp.Body.Close()
				got = append(got, fmt.Sprintf("%s: %d %s", name, resp.StatusCode, raw))
				return string(raw)
			}
			// The radius entry of the options the app offers.
			var options []map[string]any
			raw := record("options status", "GET", "/providers/options", "")
			_ = raw
			got = got[:0]
			if err := json.Unmarshal([]byte(strings.TrimPrefix(raw, "")), &options); err == nil {
				for _, option := range options {
					if option["type"] == "radius" || option["id"] == "radius" {
						entry, _ := json.Marshal(option)
						got = append(got, "options radius: "+string(entry))
					}
				}
			} else {
				var wrapped struct {
					Providers []map[string]any `json:"providers"`
				}
				if err := json.Unmarshal([]byte(raw), &wrapped); err != nil {
					got = append(got, "options: "+raw)
				}
				for _, option := range wrapped.Providers {
					if option["type"] == "radius" || option["id"] == "radius" {
						entry, _ := json.Marshal(option)
						got = append(got, "options radius: "+string(entry))
					}
				}
			}
			record("create", "POST", "/providers", `{"id":"radius-probe","type":"radius","name":"Radius","enabled":true,"models":[{"id":"balanced","enabled":true,"tags":["text"]}]}`)
			record("key", "PUT", "/providers/radius-probe/connections/radius-probe/key", `{"key":"radius-disposable-key-1234"}`)
			record("list", "GET", "/providers", "")
			record("sign-in", "POST", "/providers/logins", `{"type":"radius","auth":"oauth"}`)
			record("message", "POST", "/threads/"+agentID+"/messages", `{"id":"radius-1","text":"Hello there."}`)
			db, err := sql.Open("sqlite3", filepath.Join(data, "polymux.db")+"?mode=ro&_busy_timeout=500")
			if err != nil {
				t.Fatal(err)
			}
			defer db.Close()
			var run, code, detail string
			for end := time.Now().Add(10 * time.Second); ; time.Sleep(50 * time.Millisecond) {
				err := db.QueryRowContext(t.Context(), `SELECT r.status,COALESCE(json_extract(r.data,'$.error.code'),''),COALESCE(json_extract(r.data,'$.error.detail'),'')
					FROM jobs j JOIN runs r ON r.job_id=j.id WHERE j.id=?`, "radius-1").Scan(&run, &code, &detail)
				if err == nil && run != "" && run != "running" && run != "queued" {
					break
				}
				if time.Now().After(end) {
					break
				}
			}
			// PiG holds a turn through a provider outage and retries until it clears; the Rust server ends it as
			// "model unavailable". That is the known difference, so the turn is logged here, and what both servers
			// send and how they settle a refusal is compared in TestRustServeRadiusGateway.
			t.Logf("turn after 10s: run=%q code=%q detail=%q", run, code, detail)
			text := strings.Join(got, "\n")
			// A user-visible detail may name the proxy or a path; keep what is stable.
			want = append(want, text)
			t.Log(text)
		}) {
			return
		}
	}
	if len(want) == 2 && normalizeRadius(want[0]) != normalizeRadius(want[1]) {
		t.Fatalf("PiG and Octet disagree on radius:\n--- PiG\n%s\n--- Octet\n%s", want[0], want[1])
	}
}

var radiusVolatile = regexp.MustCompile(`"createdAt":"[^"]*"|\{"id":"[0-9a-f]{32}"`)

// normalizeRadius drops what differs between any two runs: timestamps, the sign-in's random ID and trailing blanks.
func normalizeRadius(text string) string {
	return strings.TrimSpace(radiusVolatile.ReplaceAllString(text, "?"))
}

func seedRadiusAgent(t *testing.T, data string) {
	t.Helper()
	db, err := store.Open(t.Context(), filepath.Join(data, "polymux.db"))
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	agent := contract.Agent{ID: agentID, Name: "Radius probe", Model: "balanced", Provider: "radius-probe", Reasoning: "off",
		Fallback: &contract.AgentFallback{Mode: "off"}}
	body, err := json.Marshal(agentruntime.Definition{Agent: agent, Tools: []string{}})
	if err != nil {
		t.Fatal(err)
	}
	if err := db.SaveDefinition(t.Context(), agent, body); err != nil {
		t.Fatal(err)
	}
}
