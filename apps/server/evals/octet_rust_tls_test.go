//go:build darwin

package evals

import (
	"crypto/tls"
	"crypto/x509"
	"database/sql"
	"encoding/json"
	"encoding/pem"
	"fmt"
	"io"
	"log/slog"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"slices"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/CarlvinceTan/polymux/apps/server/internal/agentruntime"
	"github.com/CarlvinceTan/polymux/apps/server/internal/contract"
	"github.com/CarlvinceTan/polymux/apps/server/internal/device"
	"github.com/CarlvinceTan/polymux/apps/server/internal/server"
	"github.com/CarlvinceTan/polymux/apps/server/internal/store"
)

func TestRustServerOctetTLS(t *testing.T) {
	binary, worker := os.Getenv("POLYMUX_RUST_SERVER"), os.Getenv("POLYMUX_OCTET_HOST")
	if binary == "" || worker == "" {
		t.Skip("set POLYMUX_RUST_SERVER and POLYMUX_OCTET_HOST to the experimental binaries")
	}
	var profile []byte
	var traces [2][]string
	for i, runtime := range []string{"go", "rust"} {
		if !t.Run(runtime, func(t *testing.T) {
			ctx, dir := t.Context(), absoluteOctetPath(t, t.TempDir())
			pairs, err := device.Open(ctx, dir, "localhost")
			if err != nil {
				t.Fatal(err)
			}
			defer pairs.Close()
			cert, err := pairs.TLSConfig().GetCertificate(nil)
			if err != nil {
				t.Fatal(err)
			}
			root, err := x509.ParseCertificate(cert.Certificate[len(cert.Certificate)-1])
			if err != nil {
				t.Fatal(err)
			}
			roots := x509.NewCertPool()
			roots.AddCert(root)
			transport := &http.Transport{TLSClientConfig: &tls.Config{
				RootCAs: roots, ServerName: "localhost", MinVersion: tls.VersionTLS13,
			}}
			defer transport.CloseIdleConnections()
			client := &http.Client{Transport: transport, Timeout: 8 * time.Second}
			db, err := store.Open(ctx, filepath.Join(dir, "db"))
			if err != nil {
				t.Fatal(err)
			}
			defer db.Close()
			def := agentruntime.Definition{Agent: contract.Agent{ID: agentID, Name: "Polly", Model: evalModel}, Tools: []string{}}
			if err := db.Register(ctx, []contract.Agent{def.Agent}); err != nil {
				t.Fatal(err)
			}
			release := make(chan struct{})
			provider := StartEmulator([]Step{{Response: func(*ChatRequest) Response {
				<-release
				return TextReply(firstReply)
			}}})
			defer provider.Close()
			allow := sync.OnceFunc(func() { close(release) })
			var base string
			var stop func()
			defer func() {
				allow()
				if stop != nil {
					stop()
				}
			}()
			if i == 0 {
				api, err := server.New(ctx, db, server.Config{
					DataDir: dir, Model: evalModel, Definitions: []agentruntime.Definition{def},
					Factory: newOctetFactory(dir, provider.URL, evalModel), Devices: device.New(pairs),
					Log: slog.New(slog.NewTextHandler(io.Discard, nil)),
				})
				if err != nil {
					t.Fatal(err)
				}
				web := httptest.NewUnstartedServer(api.Handler())
				web.TLS = pairs.TLSConfig()
				web.TLS.Certificates = []tls.Certificate{*cert}
				web.StartTLS()
				base, stop = web.URL, func() { web.Close(); api.Close() }
			} else {
				writeFixtureTLS(t, filepath.Join(dir, "devices"), cert)
				base, stop = startRustHTTP(t, binary, worker, dir, provider.URL, profile, "--octet-https-auth")
			}
			cursor, start := octetCursor(t, db), time.Now()
			code, err := pairs.IssueGrant(ctx, device.Grant{Name: "TLS Fixture", Client: "fixture-client"})
			if err != nil {
				t.Fatal(err)
			}
			token, other := device.NewToken(), device.NewToken()
			claim := func(token string) string {
				raw, err := json.Marshal(map[string]string{"code": code, "token": token})
				if err != nil {
					t.Fatal(err)
				}
				return string(raw)
			}
			refused := strings.Repeat("\x00", 64)
			checkPair(t, client, base, claim(token), "", "", 403, "application/octet-stream", refused)
			checkPair(t, client, base, claim(token), "https://unrelated.invalid", "polymux-kit", 403, "application/octet-stream", refused)
			checkPair(t, client, base, claim(token)+`{}`, "", "polymux-kit", 403, "application/octet-stream", refused)
			checkPair(t, client, base, claim(token)+strings.Repeat(" ", 4096), "", "polymux-kit", 403, "application/octet-stream", refused)
			checkPair(t, client, base, claim(token), "", "polymux-kit", 204, "", "")
			alternate := fmt.Sprintf(`{"cOdE":%q,"TOKEN":%q,"token":null}`, code, token)
			checkPair(t, client, base, alternate, "", "polymux-kit", 204, "", "")
			used := "{\"code\":\"pair_used\",\"message\":\"Create a new pairing link in Connections.\"}\n"
			checkPair(t, client, base, claim(other), "", "polymux-kit", 409, "application/json", used)
			rows, err := pairs.List(ctx)
			if err != nil || len(rows) != 1 {
				t.Fatalf("claim and retries did not leave exactly one device: %d (%v)", len(rows), err)
			}
			pair := rows[0]
			if !pair.Paired || pair.Name != "TLS Fixture" || pair.Client != "fixture-client" || pair.Agent != "local" || len(pair.Capabilities) != 0 {
				t.Fatalf("Go could not read the enrolled device and grant: %+v", pair)
			}
			postOctetTextWith(t, client, base, contract.SendRequest{ID: firstJob, Text: freshInput}, 202, token)
			traces[i] = readOctetTurnWith(t, client, base, cursor, start, "completed", &turnTiming{}, allow, token)
			work, err := db.Work(ctx, firstJob)
			if err != nil || work.DeviceID != pair.ID {
				t.Fatalf("TLS job did not retain the enrolled device ID (%v)", err)
			}
			checkHTTPJob(t, db, firstJob, freshInput, firstReply, 1, 1, true)
			if err := provider.Done(); err != nil {
				t.Fatal(err)
			}
			if i == 0 {
				profile = requestProfile(t, provider.Requests()[0])
			}
			replays := 14 // Leave attempt 20 for an expired replay.
			if i == 1 {
				checkPairRace(t, client, base, pairs, cert)
				replays--
			}
			for range replays {
				checkPair(t, client, base, claim(token), "", "polymux-kit", 204, "", "")
			}
			pairDB, err := sql.Open("sqlite3", filepath.Join(dir, "devices", "pairing.db"))
			if err != nil {
				t.Fatal(err)
			}
			defer pairDB.Close()
			if _, err := pairDB.ExecContext(ctx, "UPDATE invitations SET expires=0 WHERE device=?", pair.ID); err != nil {
				t.Fatal(err)
			}
			expired := strings.Replace(used, "pair_used", "pair_expired", 1)
			checkPair(t, client, base, claim(token), "", "polymux-kit", 410, "application/json", expired)
			checkPair(t, client, base, claim(token), "", "polymux-kit", 403, "application/octet-stream", refused)
			t.Logf("Verified TLS 1.3: enrollment and retry 204, competing claim 409, expired retry 410, rate limit 403; enrolled chat produced %d SSE events", len(traces[i]))
		}) {
			return
		}
	}
	if len(traces[0]) != 11 || !slices.Equal(traces[0], traces[1]) {
		t.Fatalf("TLS chat traces differ or incomplete:\nGo %q\nRust %q", traces[0], traces[1])
	}
}

func checkPair(t *testing.T, client *http.Client, base, input, origin, app string, status int, contentType, body string) {
	t.Helper()
	req := newPairRequest(t, base, input, app)
	if origin != "" {
		req.Header.Set("Origin", origin)
	}
	reply, err := client.Do(req)
	if err != nil {
		t.Fatal(err)
	}
	defer reply.Body.Close()
	data, err := io.ReadAll(reply.Body)
	if err != nil || reply.StatusCode != status || string(data) != body || reply.Header.Get("Content-Type") != contentType ||
		reply.Header.Get("Cache-Control") != "no-store" || reply.TLS == nil || reply.TLS.Version != tls.VersionTLS13 ||
		len(reply.TLS.VerifiedChains) == 0 {
		t.Fatalf("pair status %s, want %d, body %q, headers %v (%v)", reply.Status, status, data, reply.Header, err)
	}
}

func newPairRequest(t *testing.T, base, input, app string) *http.Request {
	t.Helper()
	req, err := http.NewRequestWithContext(t.Context(), http.MethodPost, base+"/network/pair", strings.NewReader(input))
	if err != nil {
		t.Fatal(err)
	}
	if app != "" {
		req.Header.Set("X-Polymux-Client", app)
	}
	return req
}

func checkPairRace(t *testing.T, client *http.Client, rust string, pairs *device.Store, cert *tls.Certificate) {
	t.Helper()
	web := httptest.NewUnstartedServer(device.New(pairs).Require(http.NotFoundHandler()))
	web.TLS = pairs.TLSConfig()
	web.TLS.Certificates = []tls.Certificate{*cert}
	web.StartTLS()
	defer web.Close()
	ctx := t.Context()
	code, err := pairs.IssueGrant(ctx, device.Grant{Name: "Concurrent claim"})
	if err != nil {
		t.Fatal(err)
	}
	type claim struct {
		token string
		reply int
		err   error
	}
	start, done := make(chan struct{}), make(chan claim, 2)
	for _, base := range []string{web.URL, rust} {
		token := device.NewToken()
		req := newPairRequest(t, base, fmt.Sprintf(`{"code":%q,"token":%q}`, code, token), "polymux-kit")
		go func() {
			<-start
			resp, err := client.Do(req)
			result := claim{token: token, err: err}
			if err == nil {
				result.reply = resp.StatusCode
				_, result.err = io.Copy(io.Discard, resp.Body)
				_ = resp.Body.Close()
			}
			done <- result
		}()
	}
	close(start)
	results := [2]claim{<-done, <-done}
	var statuses []int
	for _, result := range results {
		pair, authErr := pairs.Authenticate(ctx, result.token)
		if result.err != nil || (authErr == nil) != (result.reply == http.StatusNoContent) ||
			(authErr == nil && pair.Name != "Concurrent claim") {
			t.Fatalf("concurrent claim HTTP %d, usable=%v, request error=%v", result.reply, authErr == nil, result.err)
		}
		statuses = append(statuses, result.reply)
	}
	slices.Sort(statuses)
	rows, err := pairs.List(ctx)
	if !slices.Equal(statuses, []int{204, 409}) || err != nil || len(rows) != 2 {
		t.Fatalf("concurrent Go/Rust redemption: responses %v, total device rows %d (%v)", statuses, len(rows), err)
	}
	t.Log("Concurrent Go/Rust redemption of one invite: one 204, one 409, one new usable device")
}

func writeFixtureTLS(t *testing.T, dir string, cert *tls.Certificate) {
	t.Helper()
	var chain []byte
	for _, der := range cert.Certificate {
		chain = append(chain, pem.EncodeToMemory(&pem.Block{Type: "CERTIFICATE", Bytes: der})...)
	}
	key, err := x509.MarshalPKCS8PrivateKey(cert.PrivateKey)
	if err != nil {
		t.Fatal(err)
	}
	for file, data := range map[string][]byte{"fixture-chain.pem": chain, "fixture-key.pem": pem.EncodeToMemory(&pem.Block{Type: "PRIVATE KEY", Bytes: key})} {
		if err := os.WriteFile(filepath.Join(dir, file), data, 0600); err != nil {
			t.Fatal(fmt.Errorf("write fixture TLS material: %w", err))
		}
	}
}
