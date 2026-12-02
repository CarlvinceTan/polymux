//go:build darwin

package evals

import (
	"crypto/ecdsa"
	"crypto/elliptic"
	"crypto/rand"
	"crypto/tls"
	"crypto/x509"
	"crypto/x509/pkix"
	"database/sql"
	"encoding/json"
	"encoding/pem"
	"fmt"
	"io"
	"log/slog"
	"math/big"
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
			if i == 1 {
				goTLS := goPairTLS(pairs, cert)
				defer goTLS.Close()
				invite, err := pairs.IssueInvite(ctx)
				if err != nil {
					t.Fatal(err)
				}
				pinned := device.NewToken()
				checkPair(t, client, goTLS.URL, fmt.Sprintf(`{"code":%q,"token":%q}`, invite, pinned), "", "polymux-kit", 204, "", "")
				goLeaf := pinnedLeaf(t, client, goTLS.URL, pinned, root)
				first := pinnedLeaf(t, client, base, pinned, root)
				cached := pinnedLeaf(t, client, base, pinned, root)
				if slices.Equal(first.RawSubjectPublicKeyInfo, goLeaf.RawSubjectPublicKeyInfo) || !slices.Equal(first.Raw, cached.Raw) {
					t.Fatal("Rust did not issue and cache its own leaf")
				}
				stop()
				stop = nil
				base, stop = startRustHTTP(t, binary, worker, dir, provider.URL, profile, "--octet-https-auth")
				restarted := pinnedLeaf(t, client, base, pinned, root)
				if slices.Equal(first.RawSubjectPublicKeyInfo, restarted.RawSubjectPublicKeyInfo) {
					t.Fatal("Rust restart did not rotate the leaf key")
				}
				t.Log("One Go issuer pin and Go-enrolled credential worked on Go, Rust, and restarted Rust with a new leaf key")
			}
		}) {
			return
		}
	}
	if len(traces[0]) != 11 || !slices.Equal(traces[0], traces[1]) {
		t.Fatalf("TLS chat traces differ or incomplete:\nGo %q\nRust %q", traces[0], traces[1])
	}
	t.Run("rotation", func(t *testing.T) { checkShortIssuer(t, binary, worker, profile) })
}

func checkShortIssuer(t *testing.T, binary, worker string, profile []byte) {
	t.Helper()
	ctx, dir := t.Context(), absoluteOctetPath(t, t.TempDir())
	pairs, err := device.Open(ctx, dir, "localhost")
	if err != nil {
		t.Fatal(err)
	}
	defer pairs.Close()
	token, err := pairs.IssueAppToken(ctx, "Short issuer fixture")
	if err != nil {
		t.Fatal(err)
	}
	db, err := store.Open(ctx, filepath.Join(dir, "db"))
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	if err := db.Register(ctx, []contract.Agent{{ID: agentID, Name: "Polly", Model: evalModel}}); err != nil {
		t.Fatal(err)
	}
	root := seedShortIssuer(t, dir)
	roots := x509.NewCertPool()
	roots.AddCert(root)
	transport := &http.Transport{TLSClientConfig: &tls.Config{
		RootCAs: roots, ServerName: "localhost", MinVersion: tls.VersionTLS13,
	}}
	defer transport.CloseIdleConnections()
	client := &http.Client{Transport: transport, Timeout: 5 * time.Second}
	base, stop := startRustHTTP(t, binary, worker, dir, "http://127.0.0.1:1/v1", profile, "--octet-https-auth")
	defer stop()
	first := pinnedLeaf(t, client, base, token, root)
	next := pinnedLeaf(t, client, base, token, root)
	if slices.Equal(first.RawSubjectPublicKeyInfo, next.RawSubjectPublicKeyInfo) ||
		!first.NotAfter.Equal(root.NotAfter) || !next.NotAfter.Equal(root.NotAfter) {
		t.Fatal("near-expiry issuer did not rotate within one Rust process or cap leaf expiry")
	}
	t.Log("Issuer with less than 24 hours remaining: consecutive handshakes used distinct leaf keys capped at issuer expiry")
}

func seedShortIssuer(t *testing.T, dir string) *x509.Certificate {
	t.Helper()
	key, err := ecdsa.GenerateKey(elliptic.P256(), rand.Reader)
	if err != nil {
		t.Fatal(err)
	}
	now := time.Now()
	ca := &x509.Certificate{
		SerialNumber: big.NewInt(1), Subject: pkix.Name{CommonName: "Polymux device identity"},
		NotBefore: now.Add(-time.Minute), NotAfter: now.Add(time.Hour), DNSNames: []string{"localhost"},
		KeyUsage: x509.KeyUsageCertSign | x509.KeyUsageDigitalSignature, BasicConstraintsValid: true,
		IsCA: true, MaxPathLenZero: true,
	}
	der, err := x509.CreateCertificate(rand.Reader, ca, ca, &key.PublicKey, key)
	if err != nil {
		t.Fatal(err)
	}
	pk, err := x509.MarshalPKCS8PrivateKey(key)
	if err != nil {
		t.Fatal(err)
	}
	db, err := sql.Open("sqlite3", filepath.Join(dir, "devices", "pairing.db"))
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	if _, err := db.ExecContext(t.Context(), "UPDATE identity SET certificate=?,key=? WHERE id=1",
		pem.EncodeToMemory(&pem.Block{Type: "CERTIFICATE", Bytes: der}),
		pem.EncodeToMemory(&pem.Block{Type: "PRIVATE KEY", Bytes: pk})); err != nil {
		t.Fatal(err)
	}
	root, err := x509.ParseCertificate(der)
	if err != nil {
		t.Fatal(err)
	}
	return root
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
	web := goPairTLS(pairs, cert)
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

func goPairTLS(pairs *device.Store, cert *tls.Certificate) *httptest.Server {
	web := httptest.NewUnstartedServer(device.New(pairs).Require(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		w.WriteHeader(http.StatusOK)
	})))
	web.TLS = pairs.TLSConfig()
	web.TLS.Certificates = []tls.Certificate{*cert}
	web.StartTLS()
	return web
}

func pinnedLeaf(t *testing.T, client *http.Client, base, token string, root *x509.Certificate) *x509.Certificate {
	t.Helper()
	req, err := http.NewRequestWithContext(t.Context(), http.MethodGet, base+"/threads/"+agentID+"/events", nil)
	if err != nil {
		t.Fatal(err)
	}
	req.Close = true // Fresh TLS handshake; the transport has no client session cache.
	req.Header.Set("Authorization", "Bearer "+token)
	resp, err := client.Do(req)
	if err != nil {
		t.Fatal(err)
	}
	defer resp.Body.Close()
	state := resp.TLS
	if resp.StatusCode != http.StatusOK || state == nil || state.DidResume || len(state.VerifiedChains) == 0 ||
		len(state.PeerCertificates) != 2 || !slices.Equal(state.PeerCertificates[1].Raw, root.Raw) {
		t.Fatalf("pinned request: %s, expected a fresh handshake with the original issuer", resp.Status)
	}
	return state.PeerCertificates[0]
}
