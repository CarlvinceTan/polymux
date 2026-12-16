//go:build unix

package evals

import (
	"archive/tar"
	"bytes"
	"compress/gzip"
	"crypto/aes"
	"crypto/cipher"
	"crypto/ecdh"
	"crypto/hkdf"
	"crypto/rand"
	"crypto/sha256"
	"database/sql"
	"encoding/base64"
	"encoding/binary"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"io"
	"net"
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

// TestRustServeNetworkPeersAndMove compares network naming, icons, device
// re-admission, own-device credentials, two-server peer linking, move/merge
// previews, move blockers, peer route isolation, peer address relocation, and
// sealed move transfer between the Go and Rust servers.
func TestRustServeNetworkPeersAndMove(t *testing.T) {
	goBin, rustBin, worker := os.Getenv("POLYMUX_GO_SERVER"), os.Getenv("POLYMUX_RUST_SERVER"), os.Getenv("POLYMUX_OCTET_HOST")
	if goBin == "" || rustBin == "" || worker == "" {
		t.Skip("set POLYMUX_GO_SERVER, POLYMUX_RUST_SERVER, and POLYMUX_OCTET_HOST")
	}
	var reference []any
	for _, bin := range []serveBinary{
		{file: absoluteOctetPath(t, goBin), runtime: "PiG", flags: []string{"--device-listen", "127.0.0.1:0", "--public-listen", "127.0.0.1:0"}},
		{file: absoluteOctetPath(t, rustBin), runtime: "Octet", flags: []string{"--octet-worker", absoluteOctetPath(t, worker), "--octet-agent", agentID, "--device-listen", "127.0.0.1:0", "--public-listen", "127.0.0.1:0"}},
	} {
		if !t.Run(bin.runtime, func(t *testing.T) {
			freeAddr := func() string {
				l, err := net.Listen("tcp", "127.0.0.1:0")
				if err != nil {
					t.Fatal(err)
				}
				addr := l.Addr().String()
				l.Close()
				return addr
			}
			bin.env = append(bin.env, "POLYMUX_MODEL_URL=http://127.0.0.1:1", "POLYMUX_MODEL="+evalModel, "POLYMUX_MODEL_KEY="+evalKey)
			binA := bin
			binA.flags = append(append([]string(nil), bin.flags...), "--listen", freeAddr())
			homeA := absoluteOctetPath(t, t.TempDir())
			dataA := filepath.Join(homeA, "data")
			seedServeAgent(t, dataA)
			procA := startServe(t, binA, homeA, dataA)
			defer procA.stop(t)

			binB := bin
			binB.flags = append(append([]string(nil), bin.flags...), "--listen", freeAddr())
			homeB := absoluteOctetPath(t, t.TempDir())
			dataB := filepath.Join(homeB, "data")
			seedServeAgent(t, dataB)
			procB := startServe(t, binB, homeB, dataB)
			defer procB.stop(t)

			client := &http.Client{Timeout: 8 * time.Second}
			defer client.CloseIdleConnections()
			ownerA := serveOwner(t, dataA)
			ownerB := serveOwner(t, dataB)
			script := &sidebarScript{t: t, client: client, url: procA.url, owner: ownerA, ids: map[string]string{}}

			dbA, err := sql.Open("sqlite3", filepath.Join(dataA, "devices", "pairing.db")+"?_busy_timeout=5000")
			if err != nil {
				t.Fatal(err)
			}
			defer dbA.Close()
			if _, err := dbA.Exec(`INSERT INTO devices(id,name,agent,capabilities,token_hash,revoked,label,paired,client)
				VALUES('rdev1','Phone','local','[]','token-rdev1',1,'',1,'phone-1')`); err != nil {
				t.Fatal(err)
			}
			if _, err := dbA.Exec(`INSERT INTO devices(id,name,agent,capabilities,token_hash,revoked,label,paired,client)
				VALUES('rdev2','NoClient','local','[]','token-rdev2',1,'',1,'')`); err != nil {
				t.Fatal(err)
			}

			// 1. PATCH /network and PUT /network/icon
			doHeaders := func(label, method, path, body, token string, headers map[string]string, want int) map[string]any {
				t.Helper()
				req, err := http.NewRequestWithContext(t.Context(), method, procA.url+path, strings.NewReader(body))
				if err != nil {
					t.Fatal(err)
				}
				req.Header.Set("Authorization", "Bearer "+token)
				for k, v := range headers {
					req.Header.Set(k, v)
				}
				resp, err := client.Do(req)
				if err != nil {
					t.Fatal(err)
				}
				defer resp.Body.Close()
				raw, err := io.ReadAll(resp.Body)
				if err != nil {
					t.Fatal(err)
				}
				if resp.StatusCode != want {
					t.Fatalf("%s: HTTP %d, want %d: %s", label, resp.StatusCode, want, raw)
				}
				var doc any
				if len(raw) > 0 {
					if err := json.Unmarshal(raw, &doc); err != nil {
						doc = strings.TrimSpace(string(raw))
					}
				}
				entry := map[string]any{"label": label, "status": resp.StatusCode, "value": doc}
				script.steps = append(script.steps, entry)
				if m, ok := doc.(map[string]any); ok {
					return m
				}
				return nil
			}
			doHeaders("name-origin", "PATCH", "/network", `{"name":"Home"}`, ownerA, map[string]string{"Origin": "https://evil.example"}, 403)
			script.call("name-bad", "PATCH", "/network", `{`, 400)
			script.call("name-unknown", "PATCH", "/network", `{"name":"Home","extra":1}`, 400)
			script.call("name-blank", "PATCH", "/network", `{"name":"   "}`, 400)
			script.call("name-long", "PATCH", "/network", `{"name":"`+strings.Repeat("n", 65)+`"}`, 400)
			script.call("name-first-ok", "PATCH", "/network", `{"name":" First Net ","first":true}`, 204)
			script.call("name-first-keep", "PATCH", "/network", `{"name":"Second Net","first":true}`, 204)
			var netName string
			if err := dbA.QueryRow(`SELECT name FROM network_name WHERE id=1`).Scan(&netName); err != nil || netName != "First Net" {
				t.Fatalf("first=true overwrote or failed: name=%q err=%v", netName, err)
			}
			script.call("name-overwrite", "PATCH", "/network", `{"name":"Studio"}`, 204)

			doHeaders("icon-origin", "PUT", "/network/icon", `{"icon":"home"}`, ownerA, map[string]string{"Sec-Fetch-Site": "cross-site"}, 403)
			script.call("icon-bad-json", "PUT", "/network/icon", `{`, 400)
			script.call("icon-bad-scheme", "PUT", "/network/icon", `{"icon":"javascript:alert(1)"}`, 400)
			script.call("icon-huge", "PUT", "/network/icon", `{"icon":"`+strings.Repeat("x", 200001)+`"}`, 400)
			script.call("icon-preset", "PUT", "/network/icon", `{"icon":"house"}`, 204)
			script.call("icon-data-url", "PUT", "/network/icon", `{"icon":"data:image/png;base64,AA=="}`, 204)
			script.call("icon-clear", "PUT", "/network/icon", `{"icon":""}`, 204)

			// 2. POST /network/devices/{id}/allow
			script.call("allow-ghost", "POST", "/network/devices/ghost/allow", "", 404)
			script.call("allow-no-client", "POST", "/network/devices/rdev2/allow", "", 404)
			script.call("allow-rdev1", "POST", "/network/devices/rdev1/allow", "", 204)
			script.call("allow-rdev1-again", "POST", "/network/devices/rdev1/allow", "", 404)

			// 3. POST /network/move/own
			ownReq, _ := http.NewRequestWithContext(t.Context(), "POST", procA.url+"/network/move/own", nil)
			ownReq.Header.Set("Authorization", "Bearer "+ownerA)
			ownResp, err := client.Do(ownReq)
			if err != nil {
				t.Fatal(err)
			}
			ownRaw, _ := io.ReadAll(ownResp.Body)
			ownResp.Body.Close()
			if ownResp.StatusCode != 200 || ownResp.Header.Get("Cache-Control") != "no-store" {
				t.Fatalf("own: status=%d cache=%q body=%s", ownResp.StatusCode, ownResp.Header.Get("Cache-Control"), ownRaw)
			}
			var ownDoc struct {
				Token string `json:"token"`
			}
			if err := json.Unmarshal(ownRaw, &ownDoc); err != nil || len(ownDoc.Token) != 43 {
				t.Fatalf("own token invalid: %s", ownRaw)
			}
			// Own-device token is a non-host device: cannot call /network/move/own again.
			doHeaders("own-non-host", "POST", "/network/move/own", "", ownDoc.Token, nil, 403)
			// Owner token cannot call /network/peer/* routes.
			doHeaders("owner-peer-denied", "GET", "/network/peer/state", "", ownerA, nil, 403)

			// 4. Two-server peer link: B issues peer invite -> A links B.
			invReq, _ := http.NewRequestWithContext(t.Context(), "GET", procB.url+"/network/invite?role=peer", nil)
			invReq.Header.Set("Authorization", "Bearer "+ownerB)
			invResp, err := client.Do(invReq)
			if err != nil {
				t.Fatal(err)
			}
			invRaw, _ := io.ReadAll(invResp.Body)
			invResp.Body.Close()
			if invResp.StatusCode != 200 {
				t.Fatalf("peer invite: HTTP %d: %s", invResp.StatusCode, invRaw)
			}
			script.call("peers-bad-json", "POST", "/network/peers", `{`, 400)
			script.call("peers-bad-url", "POST", "/network/peers", `{"url":"http://example.com","token":"bad"}`, 502)

			linkReq, _ := http.NewRequestWithContext(t.Context(), "POST", procA.url+"/network/peers", bytes.NewReader(invRaw))
			linkReq.Header.Set("Authorization", "Bearer "+ownerA)
			linkResp, err := client.Do(linkReq)
			if err != nil {
				t.Fatal(err)
			}
			linkRaw, _ := io.ReadAll(linkResp.Body)
			linkResp.Body.Close()
			if linkResp.StatusCode != 200 {
				t.Fatalf("link peer: HTTP %d: %s", linkResp.StatusCode, linkRaw)
			}
			var linkedPeer struct {
				ID   string `json:"id"`
				Name string `json:"name"`
				URL  string `json:"url"`
			}
			if err := json.Unmarshal(linkRaw, &linkedPeer); err != nil || linkedPeer.ID == "" || linkedPeer.URL != procB.url {
				t.Fatalf("linked peer mismatch: %s", linkRaw)
			}

			// 5. Move preview & merge preview & startMove blockers
			script.call("move-preview-ghost", "GET", "/network/move?target=ghost", "", 404)
			script.call("move-start-ghost", "POST", "/network/move", `{"target":"ghost"}`, 404)

			preview := func(label, query string) {
				req, _ := http.NewRequestWithContext(t.Context(), "GET", procA.url+"/network/move?"+query, nil)
				req.Header.Set("Authorization", "Bearer "+ownerA)
				resp, err := client.Do(req)
				if err != nil {
					t.Fatal(err)
				}
				defer resp.Body.Close()
				raw, _ := io.ReadAll(resp.Body)
				if resp.StatusCode != 200 {
					t.Fatalf("%s: HTTP %d: %s", label, resp.StatusCode, raw)
				}
				var doc map[string]any
				if err := json.Unmarshal(raw, &doc); err != nil {
					t.Fatal(err)
				}
				if _, ok := doc["size"].(float64); !ok {
					t.Fatalf("%s: missing numeric size: %s", label, raw)
				}
				doc["size"] = "{SIZE}"
				// gains and loses follow device rows by a random per-run ID, so the
				// two servers can legitimately order the same set differently.
				for _, field := range []string{"gains", "loses"} {
					if list, ok := doc[field].([]any); ok {
						sort.Slice(list, func(i, j int) bool { return fmt.Sprint(list[i]) < fmt.Sprint(list[j]) })
						doc[field] = list
					}
				}
				script.steps = append(script.steps, map[string]any{"label": label, "status": 200, "value": doc})
			}
			preview("move-preview", "target="+linkedPeer.ID)
			preview("move-preview-merge", "target="+linkedPeer.ID+"&merge=1")
			script.call("move-start-blocked", "POST", "/network/move", `{"target":"`+linkedPeer.ID+`"}`, 409)

			// 6. Direct peer route checks using A's stored outbound token for B.
			var peerToken string
			if err := dbA.QueryRow(`SELECT token FROM peers WHERE id=?`, linkedPeer.ID).Scan(&peerToken); err != nil || peerToken == "" {
				t.Fatalf("read peer token: %v", err)
			}
			callB := func(label, method, path, body string, headers map[string]string, want int) []byte {
				t.Helper()
				req, err := http.NewRequestWithContext(t.Context(), method, procB.url+path, strings.NewReader(body))
				if err != nil {
					t.Fatal(err)
				}
				req.Header.Set("Authorization", "Bearer "+peerToken)
				for k, v := range headers {
					req.Header.Set(k, v)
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
				if label != "peer-check" {
					script.steps = append(script.steps, map[string]any{"label": label, "status": resp.StatusCode, "value": doc})
				}
				return raw
			}
			// Peer token cannot call normal routes.
			callB("peer-agents-denied", "GET", "/agents", "", nil, 403)
			// Peer address relocation succeeds.
			callB("peer-address-bad", "POST", "/network/peer/address", `{`, nil, 400)
			callB("peer-address-ok", "POST", "/network/peer/address", `{"url":"http://127.0.0.1:7337","ticket":"t2"}`, nil, 204)
			// Commit before receive refuses with 409 not_ready.
			callB("peer-commit-empty", "POST", "/network/peer/move/commit", "", nil, 409)
			// Sealed transfer: call check, seal a valid archive containing polymux.db + devices/pairing.db, receive with merge=1, then abort.
			checkRaw := callB("peer-check", "POST", "/network/peer/move/check", "", nil, 200)
			var checkDoc struct {
				Key string `json:"key"`
			}
			if err := json.Unmarshal(checkRaw, &checkDoc); err != nil || checkDoc.Key == "" {
				t.Fatalf("peer check key missing: %s", checkRaw)
			}
			callB("peer-receive-bad-seal", "POST", "/network/peer/move/receive", "bad", map[string]string{
				"X-Polymux-Merge": "1",
				"X-Polymux-Seal":  "not-a-key",
			}, 400)
			senderPub, sealed := sealTestArchive(t, checkDoc.Key, dataA)
			callB("peer-receive-ok", "POST", "/network/peer/move/receive", string(sealed), map[string]string{
				"X-Polymux-Merge": "1",
				"X-Polymux-Seal":  senderPub,
			}, 204)
			callB("peer-abort-ok", "POST", "/network/peer/move/abort", "", nil, 204)

			if reference == nil {
				reference = script.steps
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
			t.Logf("%d peer/move/network steps matched the Go server", len(script.steps))
		}) {
			return
		}
	}
}

func sealTestArchive(t *testing.T, targetKey string, dataDir string) (string, []byte) {
	t.Helper()
	var archiveBuf bytes.Buffer
	gz := gzip.NewWriter(&archiveBuf)
	tw := tar.NewWriter(gz)
	for _, rel := range []string{"polymux.db", filepath.Join("devices", "pairing.db")} {
		raw, err := os.ReadFile(filepath.Join(dataDir, rel))
		if err != nil {
			t.Fatal(err)
		}
		if err := tw.WriteHeader(&tar.Header{Name: filepath.ToSlash(rel), Mode: 0o600, Size: int64(len(raw))}); err != nil {
			t.Fatal(err)
		}
		if _, err := tw.Write(raw); err != nil {
			t.Fatal(err)
		}
	}
	if err := tw.Close(); err != nil {
		t.Fatal(err)
	}
	if err := gz.Close(); err != nil {
		t.Fatal(err)
	}
	priv, err := ecdh.X25519().GenerateKey(rand.Reader)
	if err != nil {
		t.Fatal(err)
	}
	peerRaw, err := base64.RawURLEncoding.DecodeString(targetKey)
	if err != nil {
		t.Fatal(err)
	}
	peerPub, err := ecdh.X25519().NewPublicKey(peerRaw)
	if err != nil {
		t.Fatal(err)
	}
	shared, err := priv.ECDH(peerPub)
	if err != nil {
		t.Fatal(err)
	}
	key, err := hkdf.Key(sha256.New, shared, nil, "polymux move", 32)
	if err != nil {
		t.Fatal(err)
	}
	block, err := aes.NewCipher(key)
	if err != nil {
		t.Fatal(err)
	}
	aead, err := cipher.NewGCM(block)
	if err != nil {
		t.Fatal(err)
	}
	nonce := make([]byte, aead.NonceSize())
	sealed := aead.Seal(nil, nonce, archiveBuf.Bytes(), []byte{1})
	var out bytes.Buffer
	var lenBuf [4]byte
	binary.BigEndian.PutUint32(lenBuf[:], uint32(len(sealed)))
	out.Write(lenBuf[:])
	out.Write(sealed)
	return base64.RawURLEncoding.EncodeToString(priv.PublicKey().Bytes()), out.Bytes()
}
