//go:build unix

package evals

import (
	"crypto/sha256"
	"database/sql"
	"encoding/hex"
	"encoding/json"
	"io"
	"net/http"
	"os"
	"path/filepath"
	"reflect"
	"sort"
	"strconv"
	"strings"
	"testing"
	"time"
)

// TestRustServeNetworkDevices drives the network page and the device-management
// writes over seeded pairings: the fresh and seeded reads, the lenient name
// decoder, the revoked-row filters that differ between renaming and revoking,
// vault-fill grants on ordinary, null-capability and linked-server devices, and
// the self guard. The pairing table is dumped after the steps so the resulting
// rows are compared too.
func TestRustServeNetworkDevices(t *testing.T) {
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
			bin.env = append(bin.env, "POLYMUX_MODEL_URL=http://127.0.0.1:1", "POLYMUX_MODEL="+evalModel, "POLYMUX_MODEL_KEY="+evalKey)
			process := startServe(t, bin, home, data)
			defer process.stop(t)
			client := &http.Client{Timeout: 8 * time.Second}
			defer client.CloseIdleConnections()
			script := &sidebarScript{t: t, client: client, url: process.url, owner: serveOwner(t, data), ids: map[string]string{}}

			pairing := filepath.Join(data, "devices", "pairing.db")
			db, err := sql.Open("sqlite3", pairing+"?_busy_timeout=5000")
			if err != nil {
				t.Fatal(err)
			}
			defer db.Close()

			// network reads the network page. Each server's device ID and
			// link identity are random, and Go's online list walks a map,
			// so the host identity is masked and the two lists sorted.
			script.ids["HOST"] = hostDeviceID(t, data, db)
			network := func(label string) {
				t.Helper()
				request, err := http.NewRequestWithContext(t.Context(), "GET", process.url+"/network", nil)
				if err != nil {
					t.Fatal(err)
				}
				request.Header.Set("Authorization", "Bearer "+script.owner)
				resp, err := client.Do(request)
				if err != nil {
					t.Fatal(err)
				}
				defer resp.Body.Close()
				page, err := io.ReadAll(resp.Body)
				if err != nil {
					t.Fatal(err)
				}
				if resp.StatusCode != 200 {
					t.Fatalf("%s replied HTTP %d: %s", label, resp.StatusCode, page)
				}
				var doc map[string]any
				if err := json.Unmarshal(page, &doc); err != nil {
					t.Fatal(err)
				}
				server, _ := doc["server"].(map[string]any)
				server["id"], server["build"] = "{ID}", "{BUILD}"
				doc["current"], doc["host"] = "{HOST}", "{HOST}"
				host := script.ids["HOST"]
				online, _ := doc["online"].([]any)
				for i, id := range online {
					if id == host {
						online[i] = "{HOST}"
					}
				}
				sort.Slice(online, func(i, j int) bool { return online[i].(string) < online[j].(string) })
				devices, _ := doc["devices"].([]any)
				for _, entry := range devices {
					if row, ok := entry.(map[string]any); ok && row["id"] == host {
						row["id"] = "{HOST}"
					}
				}
				sort.Slice(devices, func(i, j int) bool {
					return devices[i].(map[string]any)["id"].(string) < devices[j].(map[string]any)["id"].(string)
				})
				script.steps = append(script.steps, map[string]any{"label": label, "method": "GET", "path": "/network", "value": doc})
			}
			network("network-fresh")

			seed := func(id, name, caps string, revoked int) {
				_, err := db.Exec(`INSERT INTO devices(id,name,agent,capabilities,token_hash,revoked,label,paired)
					VALUES(?,?,'local',?,'token-'||?,?,'',1)`, id, name, caps, id, revoked)
				if err != nil {
					t.Fatal(err)
				}
			}
			seed("dev1", "Dev one", "[]", 0)
			seed("dev2", "Dev two", "[]", 0)
			seed("dev3", "Dev three", "[]", 0)
			if _, err := db.Exec(`UPDATE devices SET fill_locked=1 WHERE id='dev3'`); err != nil {
				t.Fatal(err)
			}
			seed("dev4", "Gone", "[]", 1)
			seed("dev5", "Null caps", "null", 0)
			seed("dev6", "Linked server", `["peer"]`, 0)
			// A retired device that once reported a stable ID waits in the
			// restricted list; the network itself gets a name, an icon, a
			// linked peer and one absorbed server.
			if _, err := db.Exec(`INSERT INTO devices(id,name,agent,capabilities,token_hash,revoked,label,paired,client)
				VALUES('dev7','Retired phone','local','[]','token-dev7',1,'',1,'old-phone')`); err != nil {
				t.Fatal(err)
			}
			for _, statement := range []string{
				`INSERT INTO peers(id,name,url,ticket,token) VALUES('peer1','Other Box','https://peer.example','t-1','secret')`,
				`INSERT INTO merged(id) VALUES('former')`,
				`INSERT INTO network_name(id,name) VALUES(1,'Home Lab')`,
				`INSERT INTO network_icon(id,icon) VALUES(1,'🏠')`,
			} {
				if _, err := db.Exec(statement); err != nil {
					t.Fatal(err)
				}
			}
			network("network-seeded")

			const self = "/network/devices/self"
			script.call("self-broken", "PATCH", self, `{`, 400)
			script.call("self-array", "PATCH", self, `[]`, 400)
			script.call("self-wrong-type", "PATCH", self, `{"name":1}`, 400)
			script.call("self-number", "PATCH", self, `5`, 400)
			// A null document is no data: renaming to the empty name refuses.
			script.call("self-null", "PATCH", self, `null`, 400)
			script.call("self-blank", "PATCH", self, `{"name":"   "}`, 400)
			script.call("self-huge", "PATCH", self, `{"name":"`+strings.Repeat("a", 129)+`"}`, 400)
			script.call("self-over-limit", "PATCH", self, `{"name":"`+strings.Repeat("a", 5000)+`"}`, 400)
			script.call("self-put", "PUT", self, `{}`, 405)
			script.call("self-options", "OPTIONS", self, `{}`, 405)
			script.call("health-head", "HEAD", "/health", "", 200)
			// The name decoder is the lenient one: trailing bytes, unknown
			// fields and wrong-case keys all pass.
			script.call("self-trailing", "PATCH", self, `{"name":"Two words"} trailing`, 204)
			script.call("self-unknown", "PATCH", self, `{"name":"Two words","nope":1}`, 204)
			script.call("self-case", "PATCH", self, `{"NAME":"Case Name"}`, 204)
			script.call("self-full", "PATCH", self, `{"name":"Final Name","system":" macOS 26.1 ","client":" stable-1 "}`, 204)
			// A rejected system report is dropped without a trace, and a
			// device that already reported an ID keeps it.
			script.call("self-system-bad", "PATCH", self, `{"name":"Final Name","system":"line\nbreaks"}`, 204)
			script.call("self-claim-again", "PATCH", self, `{"name":"Final Name","client":"second"}`, 204)

			const label1 = "/network/devices/dev1"
			script.call("label-ghost", "PATCH", "/network/devices/ghost", `{"label":"X"}`, 400)
			script.call("label-revoked", "PATCH", "/network/devices/dev4", `{"label":"X"}`, 400)
			script.call("label-bad-body", "PATCH", label1, `{"label":1}`, 400)
			script.call("label-huge", "PATCH", label1, `{"label":"`+strings.Repeat("b", 129)+`"}`, 400)
			script.call("label-dev1", "PATCH", label1, `{"label":" Study "}`, 204)
			script.call("label-dev2", "PATCH", "/network/devices/dev2", `{"label":"Doomed","nope":2}`, 204)

			script.call("remove-ghost", "DELETE", "/network/devices/ghost", "", 404)
			script.call("remove-self-literal", "DELETE", self, "", 404)
			script.call("remove-dev2", "DELETE", "/network/devices/dev2", "", 204)
			script.call("remove-dev2-again", "DELETE", "/network/devices/dev2", "", 204)
			// Renaming filters revoked rows while revoking does not.
			script.call("label-after-revoke", "PATCH", "/network/devices/dev2", `{"label":"Back"}`, 400)

			// The owner credential's own device row answers as "self".
			script.call("remove-host", "DELETE", "/network/devices/{HOST}", "", 409)

			const fill = "/network/devices/dev3/vault-fill"
			blocked := func(label, header, value string) {
				t.Helper()
				request, err := http.NewRequestWithContext(t.Context(), "PUT", process.url+fill, strings.NewReader(`{"enabled":true}`))
				if err != nil {
					t.Fatal(err)
				}
				request.Header.Set("Authorization", "Bearer "+script.owner)
				request.Header.Set(header, value)
				resp, err := client.Do(request)
				if err != nil {
					t.Fatal(err)
				}
				defer resp.Body.Close()
				page, err := io.ReadAll(resp.Body)
				if err != nil {
					t.Fatal(err)
				}
				if resp.StatusCode != 403 {
					t.Fatalf("%s replied HTTP %d, want 403: %s", label, resp.StatusCode, page)
				}
				var doc any
				if len(page) > 0 {
					if err := json.Unmarshal(page, &doc); err != nil {
						doc = strings.TrimSpace(string(page))
					}
				}
				script.steps = append(script.steps, map[string]any{"label": label, "method": "PUT", "path": fill, "value": doc})
			}
			blocked("fill-origin", "Origin", "https://evil.example")
			blocked("fill-site", "Sec-Fetch-Site", "cross-site")
			script.call("fill-broken", "PUT", fill, `{`, 400)
			script.call("fill-unknown", "PUT", fill, `{"enabled":true,"x":1}`, 400)
			script.call("fill-two", "PUT", fill, `{"enabled":true} {"enabled":true}`, 400)
			script.call("fill-wrong-type", "PUT", fill, `{"enabled":"yes"}`, 400)
			script.call("fill-patch", "PATCH", fill, `{"enabled":true}`, 405)
			script.call("fill-null", "PUT", fill, `null`, 204)
			script.call("fill-dev3-on", "PUT", fill, `{"enabled":true}`, 204)
			script.call("fill-dev3-off", "PUT", fill, `{"enabled":false}`, 204)
			// A null capability list stays null when the grant goes off.
			script.call("fill-dev5-off", "PUT", "/network/devices/dev5/vault-fill", `{"enabled":false}`, 204)
			script.call("fill-dev5-on", "PUT", "/network/devices/dev5/vault-fill", `{"enabled":true}`, 204)
			script.call("fill-peer", "PUT", "/network/devices/dev6/vault-fill", `{"enabled":true}`, 404)
			script.call("fill-revoked", "PUT", "/network/devices/dev4/vault-fill", `{"enabled":true}`, 404)
			script.call("fill-ghost", "PUT", "/network/devices/ghost/vault-fill", `{"enabled":true}`, 404)

			// The final page reflects every write: revoked dev2 gone from the
			// devices list, dev5's new fill lock, dev1's label, the host row
			// still answering as the machine rather than its stored report.
			network("network-final")
			script.call("network-options", "OPTIONS", "/network", `{}`, 405)

			dump := dumpPairings(t, db, script.ids["HOST"])
			if reference == nil {
				reference = script.steps
				referenceDump = dump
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
			if dump != referenceDump {
				t.Fatalf("pairing rows differ:\nGo   %s\nRust %s", referenceDump, dump)
			}
			t.Logf("%d network steps and the pairing table matched the Go server", len(script.steps))
		}) {
			return
		}
	}
}

// hostDeviceID finds the server's own device row through its owner credential.
func hostDeviceID(t *testing.T, data string, db *sql.DB) string {
	t.Helper()
	token, err := os.ReadFile(filepath.Join(data, "devices", "local-token"))
	if err != nil {
		t.Fatal(err)
	}
	sum := sha256.Sum256(token)
	var id string
	if err := db.QueryRow(`SELECT id FROM devices WHERE token_hash=?`, hex.EncodeToString(sum[:])).Scan(&id); err != nil {
		t.Fatal(err)
	}
	return id
}

// dumpPairings renders the seeded rows and the server's own name, client ID
// and system report, the only host columns the routes write.
func dumpPairings(t *testing.T, db *sql.DB, host string) string {
	t.Helper()
	rows, err := db.Query(`SELECT id,name,label,capabilities,revoked,paired,client,system,fill_since,fill_locked
		FROM devices WHERE id GLOB 'dev?' ORDER BY id`)
	if err != nil {
		t.Fatal(err)
	}
	defer rows.Close()
	var out strings.Builder
	for rows.Next() {
		var id, name, label, caps, client, system string
		var revoked, paired, fillSince, fillLocked int
		if err := rows.Scan(&id, &name, &label, &caps, &revoked, &paired, &client, &system, &fillSince, &fillLocked); err != nil {
			t.Fatal(err)
		}
		out.WriteString(id + "|" + name + "|" + label + "|" + caps + "|" + strconv.Itoa(revoked) + "|" + strconv.Itoa(paired) + "|" + client + "|" + system + "|" + strconv.Itoa(fillSince) + "|" + strconv.Itoa(fillLocked) + "\n")
	}
	if err := rows.Err(); err != nil {
		t.Fatal(err)
	}
	var name, client, system string
	if err := db.QueryRow(`SELECT name,client,system FROM devices WHERE id=?`, host).Scan(&name, &client, &system); err != nil {
		t.Fatal(err)
	}
	out.WriteString("host|" + name + "|" + client + "|" + system)
	return out.String()
}
