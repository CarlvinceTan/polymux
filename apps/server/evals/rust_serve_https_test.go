//go:build unix

package evals

import (
	"context"
	"crypto/ed25519"
	"crypto/rand"
	"crypto/tls"
	"crypto/x509"
	"crypto/x509/pkix"
	"database/sql"
	"encoding/json"
	"encoding/pem"
	"io"
	"log"
	"math/big"
	"net"
	"net/http"
	"net/http/httptest"
	"net/url"
	"os"
	"path/filepath"
	"strings"
	"sync/atomic"
	"testing"
	"time"

	"github.com/CarlvinceTan/polymux/apps/server/internal/contract"
)

func TestRustServeHTTPS(t *testing.T) {
	bin, worker := reactionBinaries(t)
	binary := serveBinary{
		file: absoluteOctetPath(t, bin), runtime: "Octet",
		flags: []string{"--octet-worker", absoluteOctetPath(t, worker), "--octet-agent", agentID},
	}
	root, rootKey := newProviderCA(t)
	const reply = "This reply arrived over verified TLS."
	for _, tc := range []struct {
		name      string
		installCA bool
		wrongRoot bool
		wrongName bool
		redirect  bool
		reject    bool
		wantCalls int32
	}{
		{name: "Trusted", installCA: true, wantCalls: 1},
		{name: "UnknownRoot"},
		{name: "WrongRoot", installCA: true, wrongRoot: true},
		{name: "WrongName", installCA: true, wrongName: true},
		{name: "Redirect", installCA: true, redirect: true, wantCalls: 1},
		{name: "PrivateError", installCA: true, reject: true, wantCalls: 1},
	} {
		t.Run(tc.name, func(t *testing.T) {
			response := TextReply(reply)
			if tc.reject {
				response = ErrorReply(400, "private HTTPS rejection "+evalKey)
			}
			emulator := &Emulator{
				model: evalModel, key: evalKey,
				steps: []Step{Fixed(nil, response)},
			}
			var calls, redirected atomic.Int32
			var destination string
			if tc.redirect {
				target, connections := startProviderTLS(t, root, rootKey, false, http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
					redirected.Add(1)
					w.WriteHeader(http.StatusOK)
				}))
				destination = target + "/routed/v1/chat/completions"
				defer func() {
					if connections.Load() != 0 {
						t.Errorf("redirect target accepted %d TCP connections", connections.Load())
					}
				}()
			}
			provider, connections := startProviderTLS(t, root, rootKey, tc.wrongName, http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				calls.Add(1)
				if r.URL.Path != "/routed/v1/chat/completions" ||
					r.Header.Get("Authorization") != "Bearer "+evalKey ||
					r.Header.Get("X-Provider-Probe") != "verified" {
					t.Errorf("wrong TLS request: path=%q auth=%t probe=%q", r.URL.Path,
						r.Header.Get("Authorization") == "Bearer "+evalKey, r.Header.Get("X-Provider-Probe"))
					w.WriteHeader(http.StatusBadRequest)
					return
				}
				if tc.redirect {
					http.Redirect(w, r, destination, http.StatusTemporaryRedirect)
					return
				}
				request := r.Clone(r.Context())
				request.URL.Path = "/v1/chat/completions"
				emulator.serve(w, request)
			}))

			home := t.TempDir()
			data := filepath.Join(home, "data")
			seedServeAgent(t, data)
			config := map[string]any{
				"url": provider + "/routed/v1", "model": evalModel,
				"keyFile": filepath.Join(home, "key"), "providerDiagnostics": true,
				"headers": map[string]string{"X-Provider-Probe": "verified"},
			}
			if err := os.WriteFile(filepath.Join(home, "key"), []byte(evalKey), 0600); err != nil {
				t.Fatal(err)
			}
			if tc.installCA {
				trusted := root
				if tc.wrongRoot {
					trusted, _ = newProviderCA(t)
				}
				file := filepath.Join(home, "root.pem")
				if err := os.WriteFile(file, pem.EncodeToMemory(&pem.Block{Type: "CERTIFICATE", Bytes: trusted.Raw}), 0600); err != nil {
					t.Fatal(err)
				}
				config["providerCAFile"] = file
			}
			writeProviderModel(t, data, config)
			process := startServe(t, binary, home, data)
			owner := serveOwner(t, data)
			client := &http.Client{Timeout: 8 * time.Second}
			defer client.CloseIdleConnections()
			const turn = "https-probe"
			const text = "Test the configured HTTPS provider."
			body, err := json.Marshal(contract.SendRequest{ID: turn, Text: text, AttachmentIDs: []string{}})
			if err != nil {
				t.Fatal(err)
			}
			serveRequest(t, client, "POST", process.url+"/threads/"+agentID+"/messages", owner, string(body), 202).Body.Close()
			file := (&url.URL{Scheme: "file", Path: filepath.Join(data, "polymux.db"), RawQuery: "mode=ro&_busy_timeout=500"}).String()
			db, err := sql.Open("sqlite3", file)
			if err != nil {
				t.Fatal(err)
			}
			defer db.Close()
			if tc.name == "Trusted" {
				got := awaitServeTurn(t, db, turn, "completed", "done")
				requests := emulator.Requests()
				if got.text != reply || emulator.Done() != nil || len(requests) != 1 ||
					!strings.Contains(requestText(requests[0]), text) {
					t.Fatalf("HTTPS stream did not complete: %+v, provider=%v", got, emulator.Done())
				}
				t.Log("authenticated TLS stream completed on the configured base path")
			} else {
				got := awaitServeTurn(t, db, turn, "failed", "done")
				if got.code != "provider" || got.detail != "Octet worker failed" {
					t.Fatalf("HTTPS failure leaked provider diagnostics or reported the wrong error: %+v", got)
				}
			}
			if connections.Load() == 0 || calls.Load() != tc.wantCalls || redirected.Load() != 0 {
				t.Fatalf("TLS connections=%d, HTTP requests=%d (want %d), redirected=%d",
					connections.Load(), calls.Load(), tc.wantCalls, redirected.Load())
			}
			t.Logf("TLS connections=%d; HTTPS HTTP requests=%d; redirected requests=%d",
				connections.Load(), calls.Load(), redirected.Load())
			process.stop(t)
		})
	}
}

func TestRustHTTPSRequiresConfiguredURL(t *testing.T) {
	bin, worker := reactionBinaries(t)
	for _, tc := range []struct{ name, configured, override, want string }{
		{"EnvOnly", "", "https://127.0.0.1:1/v1", "requires a model.json HTTPS URL"},
		{"DifferentURL", "https://127.0.0.1:1/v1", "https://127.0.0.1:2/v1", "cannot override a configured HTTPS provider"},
		{"Downgrade", "https://127.0.0.1:1/v1", "http://127.0.0.1:2/v1", "cannot override a configured HTTPS provider"},
		{"MalformedProfile", "https://[broken", "http://127.0.0.1:2/v1", "invalid model.json provider URL"},
		{"InvalidPort", "https://127.0.0.1:65536/v1", "", "invalid provider URL"},
		{"Userinfo", "https://user@127.0.0.1:1/v1", "", "requires a model.json HTTPS URL"},
		{"Query", "https://127.0.0.1:1/v1?token=fixture", "", "requires a model.json HTTPS URL"},
		{"Fragment", "https://127.0.0.1:1/v1#fragment", "", "requires a model.json HTTPS URL"},
		{"RemoteHTTP", "http://192.0.2.1/v1", "", "requires a model.json HTTPS URL"},
		{"DefaultHTTPPort", "http://127.0.0.1:80/v1", "", "requires a model.json HTTPS URL"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			home := t.TempDir()
			data := filepath.Join(home, "data")
			seedServeAgent(t, data)
			writeProviderModel(t, data, map[string]any{
				"url": tc.configured, "model": evalModel,
				"keyFile": filepath.Join(home, "not-created"),
			})
			binary := serveBinary{
				file: absoluteOctetPath(t, bin), runtime: "Octet",
				flags: []string{"--octet-worker", absoluteOctetPath(t, worker), "--octet-agent", agentID},
				env:   []string{"POLYMUX_MODEL_URL=" + tc.override},
			}
			ctx, cancel := context.WithTimeout(t.Context(), 6*time.Second)
			defer cancel()
			if out, err := binary.command(ctx, home, data).CombinedOutput(); err == nil ||
				!strings.Contains(string(out), tc.want) {
				t.Fatalf("did not reject the unsafe provider before reading its missing key: %v\n%s", err, out)
			}
		})
	}
}

func writeProviderModel(t *testing.T, data string, config map[string]any) {
	t.Helper()
	body, err := json.Marshal(config)
	if err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(data, "model.json"), body, 0600); err != nil {
		t.Fatal(err)
	}
}

func newProviderCA(t *testing.T) (*x509.Certificate, ed25519.PrivateKey) {
	t.Helper()
	pub, key, err := ed25519.GenerateKey(rand.Reader)
	if err != nil {
		t.Fatal(err)
	}
	root := &x509.Certificate{
		SerialNumber: big.NewInt(1), NotBefore: time.Now().Add(-time.Hour), NotAfter: time.Now().Add(time.Hour),
		Subject:               pkix.Name{CommonName: "Disposable provider CA"},
		BasicConstraintsValid: true, IsCA: true, KeyUsage: x509.KeyUsageCertSign,
	}
	der, err := x509.CreateCertificate(rand.Reader, root, root, pub, key)
	if err != nil {
		t.Fatal(err)
	}
	root, err = x509.ParseCertificate(der)
	if err != nil {
		t.Fatal(err)
	}
	return root, key
}

func startProviderTLS(t *testing.T, root *x509.Certificate, rootKey ed25519.PrivateKey, wrongName bool, handler http.Handler) (string, *atomic.Int32) {
	t.Helper()
	pub, key, err := ed25519.GenerateKey(rand.Reader)
	if err != nil {
		t.Fatal(err)
	}
	leaf := &x509.Certificate{
		SerialNumber: big.NewInt(2), NotBefore: root.NotBefore, NotAfter: root.NotAfter,
		Subject:               pkix.Name{CommonName: "Disposable provider"},
		BasicConstraintsValid: true,
		KeyUsage:              x509.KeyUsageDigitalSignature, ExtKeyUsage: []x509.ExtKeyUsage{x509.ExtKeyUsageServerAuth},
	}
	if wrongName {
		leaf.DNSNames = []string{"wrong.invalid"}
	} else {
		leaf.IPAddresses = []net.IP{net.IPv4(127, 0, 0, 1)}
	}
	der, err := x509.CreateCertificate(rand.Reader, leaf, root, pub, rootKey)
	if err != nil {
		t.Fatal(err)
	}
	server := httptest.NewUnstartedServer(handler)
	connections := new(atomic.Int32)
	server.Config.ErrorLog = log.New(io.Discard, "", 0)
	server.Config.ConnState = func(_ net.Conn, state http.ConnState) {
		if state == http.StateNew {
			connections.Add(1)
		}
	}
	server.TLS = &tls.Config{Certificates: []tls.Certificate{{Certificate: [][]byte{der}, PrivateKey: key}}}
	server.StartTLS()
	t.Cleanup(server.Close)
	return server.URL, connections
}
