//go:build unix

package evals

import (
	"crypto/ed25519"
	"crypto/rand"
	"crypto/x509"
	"database/sql"
	"encoding/json"
	"encoding/pem"
	"io"
	"net/http"
	"os"
	"path/filepath"
	"reflect"
	"strings"
	"testing"
	"time"
)

// TestRustServeCredentialAndVoice compares credential card answers (durable,
// ephemeral, SSH, skipped, non-member, replay, browser gate) and voice task
// validation/deduplication between the Go and Rust servers.
func TestRustServeCredentialAndVoice(t *testing.T) {
	goBin, rustBin, worker := os.Getenv("POLYMUX_GO_SERVER"), os.Getenv("POLYMUX_RUST_SERVER"), os.Getenv("POLYMUX_OCTET_HOST")
	if goBin == "" || rustBin == "" || worker == "" {
		t.Skip("set POLYMUX_GO_SERVER, POLYMUX_RUST_SERVER, and POLYMUX_OCTET_HOST")
	}
	_, priv, err := ed25519.GenerateKey(rand.Reader)
	if err != nil {
		t.Fatal(err)
	}
	pkcs8, err := x509.MarshalPKCS8PrivateKey(priv)
	if err != nil {
		t.Fatal(err)
	}
	pemKey := string(pem.EncodeToMemory(&pem.Block{Type: "PRIVATE KEY", Bytes: pkcs8}))
	pemJSON, err := json.Marshal(pemKey)
	if err != nil {
		t.Fatal(err)
	}

	var reference []any
	var referenceDB string
	for _, bin := range []serveBinary{
		{file: absoluteOctetPath(t, goBin), runtime: "PiG", flags: []string{"--device-listen", "127.0.0.1:0", "--public-listen", "127.0.0.1:0"}},
		{file: absoluteOctetPath(t, rustBin), runtime: "Octet", flags: []string{"--octet-worker", absoluteOctetPath(t, worker), "--octet-agent", agentID, "--device-listen", "127.0.0.1:0", "--public-listen", "127.0.0.1:0"}},
	} {
		if !t.Run(bin.runtime, func(t *testing.T) {
			home := absoluteOctetPath(t, t.TempDir())
			data := filepath.Join(home, "data")
			seedServeAgent(t, data)
			db, err := sql.Open("sqlite3", filepath.Join(data, "polymux.db")+"?_busy_timeout=5000")
			if err != nil {
				t.Fatal(err)
			}
			// Seed a second agent (no definition, so neither runtime claims the
			// credential continuation asynchronously) and a group thread.
			if _, err := db.Exec(`INSERT INTO agents(id,data) VALUES('peer1','{"id":"peer1","name":"Peer","role":"","model":"` + evalModel + `","active":false}')`); err != nil {
				t.Fatal(err)
			}
			if _, err := db.Exec(`INSERT INTO threads(id,agent_id,title,last_seq,last_read_seq) VALUES('peer1','peer1','Peer',0,0)`); err != nil {
				t.Fatal(err)
			}
			if _, err := db.Exec(`INSERT INTO thread_members(thread_id,agent_id,position) VALUES('peer1','peer1',0)`); err != nil {
				t.Fatal(err)
			}
			if _, err := db.Exec(`INSERT INTO threads(id,agent_id,title,last_seq,last_read_seq) VALUES('grp1','assistant','Group',0,0)`); err != nil {
				t.Fatal(err)
			}
			if _, err := db.Exec(`INSERT INTO thread_members(thread_id,agent_id,position) VALUES('grp1','assistant',0),('grp1','peer1',1)`); err != nil {
				t.Fatal(err)
			}
			seedCard := func(id, agent, kind, name string, ephemeral bool) {
				ep := ""
				if ephemeral {
					ep = `,"ephemeral":true`
				}
				msg := `{"id":"` + id + `","threadID":"peer1","role":"assistant","agentID":"` + agent + `","parts":[{"kind":"credential","credential":{"name":"` + name + `","label":"` + name + `","kind":"` + kind + `","origin":"https://api.example","header":"Authorization","scheme":"Bearer","status":"pending"` + ep + `}}],"createdAt":"2026-01-01T00:00:00Z","status":"done","seq":0}`
				if _, err := db.Exec(`INSERT INTO messages(id,thread_id,seq,role,status,data) VALUES(?,'peer1',0,'assistant','done',?)`, id, msg); err != nil {
					t.Fatal(err)
				}
			}
			seedCard("c-api", "peer1", "api", "api_tok", false)
			seedCard("c-eph", "peer1", "api", "eph_tok", true)
			seedCard("c-ssh", "peer1", "ssh", "ssh_key", false)
			seedCard("c-skip", "peer1", "api", "skip_tok", false)
			seedCard("c-nonmember", "assistant", "api", "other_tok", false)
			db.Close()

			bin.env = append(bin.env, "POLYMUX_MODEL_URL=http://127.0.0.1:1", "POLYMUX_MODEL="+evalModel, "POLYMUX_MODEL_KEY="+evalKey)
			process := startServe(t, bin, home, data)
			defer process.stop(t)

			client := &http.Client{Timeout: 8 * time.Second}
			defer client.CloseIdleConnections()
			owner := serveOwner(t, data)
			script := &sidebarScript{t: t, client: client, url: process.url, owner: owner, ids: map[string]string{}}

			doWithHeader := func(label, method, path, body, hKey, hVal string, want int) {
				t.Helper()
				req, err := http.NewRequestWithContext(t.Context(), method, process.url+path, strings.NewReader(body))
				if err != nil {
					t.Fatal(err)
				}
				req.Header.Set("Authorization", "Bearer "+owner)
				if hKey != "" {
					req.Header.Set(hKey, hVal)
				}
				resp, err := client.Do(req)
				if err != nil {
					t.Fatal(err)
				}
				defer resp.Body.Close()
				raw, _ := io.ReadAll(resp.Body)
				if resp.StatusCode != want {
					t.Fatalf("%s: HTTP %d, want %d: %s", label, resp.StatusCode, want, raw)
				}
				var doc any
				if len(raw) > 0 {
					if err := json.Unmarshal(raw, &doc); err != nil {
						doc = strings.TrimSpace(string(raw))
					}
				}
				script.steps = append(script.steps, map[string]any{"label": label, "status": resp.StatusCode, "value": doc})
			}

			// Credential answer checks
			const cred = "/threads/peer1/messages/"
			doWithHeader("cred-origin", "POST", cred+"c-api/credential", `{"value":"s3cr3t"}`, "Origin", "https://evil.example", 403)
			script.call("cred-missing-thread", "POST", "/threads/ghost/messages/c-api/credential", `{"value":"x"}`, 404)
			script.call("cred-bad-json", "POST", cred+"c-api/credential", `{`, 400)
			script.call("cred-unknown-field", "POST", cred+"c-api/credential", `{"value":"x","extra":1}`, 400)
			script.call("cred-skip-and-val", "POST", cred+"c-api/credential", `{"skip":true,"value":"x"}`, 400)
			script.call("cred-missing-card", "POST", cred+"ghost/credential", `{"value":"x"}`, 409)
			script.call("cred-nonmember", "POST", cred+"c-nonmember/credential", `{"value":"x"}`, 409)
			script.call("cred-blank", "POST", cred+"c-api/credential", `{"value":"   "}`, 400)
			script.call("cred-newline", "POST", cred+"c-api/credential", `{"value":"a\nb"}`, 400)
			script.call("cred-api-ok", "POST", cred+"c-api/credential", `{"value":"tok-123"}`, 200)
			script.call("cred-api-replay", "POST", cred+"c-api/credential", `{"skip":true}`, 200)
			script.call("cred-eph-ok", "POST", cred+"c-eph/credential", `{"value":"eph-123"}`, 200)
			script.call("cred-ssh-bad", "POST", cred+"c-ssh/credential", `{"value":"not-a-key"}`, 400)
			script.call("cred-ssh-ok", "POST", cred+"c-ssh/credential", `{"value":`+string(pemJSON)+`}`, 200)
			script.call("cred-skip-ok", "POST", cred+"c-skip/credential", `{"skip":true}`, 200)

			// Voice task checks
			script.call("voice-missing-thread", "POST", "/threads/ghost/voice", `{"id":"v1","text":"hi"}`, 404)
			script.call("voice-group-rejected", "POST", "/threads/grp1/voice", `{"id":"v1","text":"hi"}`, 400)
			script.call("voice-bad-json", "POST", "/threads/assistant/voice", `{`, 400)
			script.call("voice-unknown-field", "POST", "/threads/assistant/voice", `{"id":"v1","text":"hi","extra":1}`, 400)
			script.call("voice-empty-id", "POST", "/threads/assistant/voice", `{"id":"","text":"hi"}`, 400)
			script.call("voice-long-id", "POST", "/threads/assistant/voice", `{"id":"`+strings.Repeat("v", 129)+`","text":"hi"}`, 400)
			script.call("voice-blank-text", "POST", "/threads/assistant/voice", `{"id":"v1","text":"   "}`, 400)
			script.call("voice-fail-first", "POST", "/threads/assistant/voice", `{"id":"v1","text":"check"}`, 502)
			script.call("voice-dup-id", "POST", "/threads/assistant/voice", `{"id":"v1","text":"check again"}`, 409)

			// Mask seq on credential card responses since Go may run the queued job asynchronously.
			checkDB, err := sql.Open("sqlite3", filepath.Join(data, "polymux.db")+"?_busy_timeout=5000")
			if err != nil {
				t.Fatal(err)
			}
			defer checkDB.Close()
			rows, err := checkDB.Query(`SELECT owner, name, length(data) > 0 FROM credentials ORDER BY owner, name`)
			if err != nil {
				t.Fatal(err)
			}
			defer rows.Close()
			var dump strings.Builder
			for rows.Next() {
				var owner, name string
				var hasData bool
				if err := rows.Scan(&owner, &name, &hasData); err != nil {
					t.Fatal(err)
				}
				dump.WriteString(owner + "|" + name + "|")
				if hasData {
					dump.WriteString("sealed\n")
				} else {
					dump.WriteString("empty\n")
				}
			}

			for i, step := range script.steps {
				script.steps[i] = maskCredStep(step)
			}
			if reference == nil {
				reference = script.steps
				referenceDB = dump.String()
				return
			}
			if !reflect.DeepEqual(script.steps, reference) {
				for i := range max(len(script.steps), len(reference)) {
					var got, want any
					if i < len(script.steps) {
						got = script.steps[i]
					}
					if i < len(reference) {
						want = reference[i]
					}
					if !reflect.DeepEqual(got, want) {
						t.Fatalf("step %d differs:\nGo   %+v\nRust %+v", i, want, got)
					}
				}
			}
			if dump.String() != referenceDB {
				t.Fatalf("credentials table differs:\nGo:\n%sRust:\n%s", referenceDB, dump.String())
			}
			t.Logf("%d credential & voice steps and credentials table matched the Go server", len(script.steps))
		}) {
			return
		}
	}
}

func maskCredStep(v any) any {
	m, ok := v.(map[string]any)
	if !ok {
		return v
	}
	out := make(map[string]any, len(m))
	for k, val := range m {
		if k == "seq" {
			out[k] = "{SEQ}"
		} else {
			out[k] = maskCredStep(val)
		}
	}
	return out
}
