//go:build unix

package evals

import (
	"context"
	"crypto/sha256"
	"crypto/tls"
	"crypto/x509"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net"
	"net/http"
	"net/url"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/CarlvinceTan/polymux/apps/server/internal/device"
)

func TestRustServeListeners(t *testing.T) {
	goBin, rustBin, worker := os.Getenv("POLYMUX_GO_SERVER"), os.Getenv("POLYMUX_RUST_SERVER"), os.Getenv("POLYMUX_OCTET_HOST")
	if goBin == "" || rustBin == "" || worker == "" {
		t.Skip("set POLYMUX_GO_SERVER, POLYMUX_RUST_SERVER, and POLYMUX_OCTET_HOST")
	}
	golang := serveBinary{file: absoluteOctetPath(t, goBin), runtime: "PiG"}
	rust := serveBinary{file: absoluteOctetPath(t, rustBin), runtime: "Octet", flags: []string{"--octet-worker", absoluteOctetPath(t, worker), "--octet-agent", agentID}}
	for _, order := range [][2]serveBinary{{golang, rust}, {rust, golang}} {
		t.Run(order[0].runtime+"_then_"+order[1].runtime, func(t *testing.T) {
			home := t.TempDir()
			data := filepath.Join(home, "data")
			seedServeAgent(t, data)
			seedServeStream(t, data)
			deviceAddr, publicAddr := serveListenerAddresses(t)
			public := "http://" + publicAddr
			pinned := "https://" + deviceAddr
			for i := range order {
				order[i].flags = append(order[i].flags, "--device-listen", deviceAddr, "--public-listen", publicAddr)
				order[i].env = []string{"POLYMUX_MODEL_URL=http://127.0.0.1:1/v1", "POLYMUX_MODEL=" + evalModel, "POLYMUX_MODEL_KEY=" + evalKey}
				if order[i].runtime == "PiG" {
					order[i].env = append(order[i].env, "POLYMUX_AGENTS="+filepath.Join(data, "agents.json"))
				}
			}
			plain := &http.Client{Timeout: 9 * time.Second}
			defer plain.CloseIdleConnections()
			first := startServe(t, order[0], home, data)
			owner := serveOwner(t, data)
			checkServe(t, plain, first.url, owner, order[0])
			pairs, err := device.Open(t.Context(), data, "127.0.0.1")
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
			_, port, _ := net.SplitHostPort(deviceAddr)
			link, err := pairs.IssueApp(t.Context(), []string{"https://pairing.invalid:" + port}, "local")
			if err != nil {
				t.Fatal(err)
			}
			parsed, err := url.Parse(link)
			if err != nil {
				t.Fatal(err)
			}
			ticket, pin := parsed.Query().Get("c"), parsed.Query().Get("fp")
			body, _ := json.Marshal(map[string]string{"code": ticket})
			wrong := pinnedServeClient(t, root, strings.Repeat("0", 64))
			if response, err := wrong.Post(pinned+"/redeem", "application/json", strings.NewReader(string(body))); err == nil {
				response.Body.Close()
				t.Fatal("device listener accepted the wrong issuer pin")
			}
			client := pinnedServeClient(t, root, pin)
			serveRequest(t, client, "GET", pinned+"/health", owner, "", 404).Body.Close()
			browser, _ := http.NewRequestWithContext(t.Context(), "POST", pinned+"/redeem", strings.NewReader(string(body)))
			browser.Header.Set("Origin", "https://unrelated.invalid")
			resp, err := client.Do(browser)
			if err != nil {
				t.Fatal(err)
			}
			checkRedeemDenied(t, resp)
			accepted := serveRequest(t, client, "POST", pinned+"/redeem", "", string(body), 200)
			var enrollment device.Enrollment
			err = json.NewDecoder(accepted.Body).Decode(&enrollment)
			accepted.Body.Close()
			if err != nil || len(enrollment.ID) != 43 || len(enrollment.Token) != 43 || enrollment.Name != "App" ||
				enrollment.Agent != "local" || enrollment.Paired || enrollment.Revoked || enrollment.Capabilities == nil ||
				len(enrollment.Capabilities) != 0 || accepted.Header.Get("Cache-Control") != "no-store" {
				t.Fatalf("invalid enrollment fields: name=%q agent=%q paired=%v revoked=%v (%v)", enrollment.Name, enrollment.Agent, enrollment.Paired, enrollment.Revoked, err)
			}
			checkRedeemDenied(t, serveRequest(t, client, "POST", pinned+"/redeem", "", string(body), 403))
			for _, path := range []string{"/local", "/local/proof", "/local%2Fproof", "/%6cocal/proof"} {
				serveRequest(t, plain, "POST", public+path, enrollment.Token, `{"nonce":"test"}`, 404).Body.Close()
			}
			serveRequest(t, plain, "GET", public+"/health", "", "", 401).Body.Close()
			serveRequest(t, plain, "POST", public+"/redeem", enrollment.Token, string(body), 404).Body.Close()
			serveRequest(t, plain, "GET", public+"/health", enrollment.Token, "", 200).Body.Close()
			row, err := pairs.Device(t.Context(), enrollment.ID)
			if err != nil || !row.Paired {
				t.Fatalf("first API authentication did not mark the enrolled device paired: %v", err)
			}
			// Modern pairing uses the API origin, not the TLS enrollment socket.
			claimInvite := func(query string) string {
				t.Helper()
				issued := serveRequest(t, plain, "GET", public+"/network/invite"+query, enrollment.Token, "", 200)
				var invite struct{ URL, Token, Ticket string }
				err := json.NewDecoder(issued.Body).Decode(&invite)
				issued.Body.Close()
				if err != nil || invite.URL != public || len(invite.Token) != 43 || invite.Ticket != "" ||
					issued.Header.Get("Cache-Control") != "no-store" {
					t.Fatalf("invalid invitation from paired bearer: %v", err)
				}
				token := device.NewToken()
				req, _ := http.NewRequestWithContext(t.Context(), "POST", public+"/network/pair",
					strings.NewReader(fmt.Sprintf(`{"code":%q,"token":%q}`, invite.Token, token)))
				req.Header.Set("X-Polymux-Client", "polymux-kit")
				paired, err := plain.Do(req)
				if err != nil {
					t.Fatal(err)
				}
				paired.Body.Close()
				if paired.StatusCode != 204 {
					t.Fatalf("API invitation claim returned HTTP %d", paired.StatusCode)
				}
				return token
			}
			modern := claimInvite("")
			peer := claimInvite("?role=peer")
			serveRequest(t, plain, "GET", public+"/network/invite", peer, "", 403).Body.Close()
			t.Logf("%s: TLS 1.3 pinned redemption issued one credential; wrong pin, browser, replay and crossed routes refused", order[0].runtime)
			stalled := stallServeTLS(t, deviceAddr)
			localAddr := strings.TrimPrefix(first.url, "http://")
			first.url = public
			shutdownServe(t, plain, first, enrollment.Token)
			assertServeTLSClosed(t, stalled)
			assertListenerRebind(t, localAddr, deviceAddr, publicAddr)
			client.CloseIdleConnections()

			second := startServe(t, order[1], home, data)
			if serveOwner(t, data) != owner {
				t.Fatal("handoff rotated the owner credential")
			}
			checkServe(t, plain, second.url, owner, order[1])
			// Reuse both original credentials and the issuer pin across the real process swap.
			checkRedeemDenied(t, serveRequest(t, client, "POST", pinned+"/redeem", "", string(body), 403))
			for _, token := range []string{enrollment.Token, modern} {
				serveRequest(t, plain, "GET", second.url+"/health", token, "", 200).Body.Close()
				serveRequest(t, plain, "GET", public+"/health", token, "", 200).Body.Close()
			}
			if err := pairs.Revoke(t.Context(), enrollment.ID); err != nil {
				t.Fatal(err)
			}
			serveRequest(t, plain, "GET", public+"/health", enrollment.Token, "", 401).Body.Close()
			serveRequest(t, plain, "GET", public+"/network/invite", enrollment.Token, "", 401).Body.Close()
			stalled = stallServeTLS(t, deviceAddr)
			localAddr = strings.TrimPrefix(second.url, "http://")
			second.url = public
			shutdownServe(t, plain, second, modern)
			assertServeTLSClosed(t, stalled)
			assertListenerRebind(t, localAddr, deviceAddr, publicAddr)
			t.Logf("%s: original pin and both credentials reconnected, revoked token denied, shutdown closed public SSE and stalled TLS", order[1].runtime)
		})
	}
	for _, bin := range []serveBinary{golang, rust} {
		t.Run(bin.runtime+"_occupied_device_refuses_readiness", func(t *testing.T) {
			held, err := net.Listen("tcp", "127.0.0.1:0")
			if err != nil {
				t.Fatal(err)
			}
			defer held.Close()
			home := t.TempDir()
			data := filepath.Join(home, "data")
			seedServeAgent(t, data)
			bin.flags = append(bin.flags, "--device-listen", held.Addr().String(), "--public-listen", "127.0.0.1:0")
			ctx, cancel := context.WithTimeout(t.Context(), 8*time.Second)
			defer cancel()
			out, err := bin.command(ctx, home, data).CombinedOutput()
			if err == nil || ctx.Err() != nil || strings.Contains(string(out), "Polymux is listening") ||
				!strings.Contains(strings.ToLower(string(out)), "address already in use") {
				t.Fatalf("occupied device address did not fail before readiness: %v\n%s", err, out)
			}
		})
	}
}

func serveListenerAddresses(t *testing.T) (string, string) {
	t.Helper()
	a, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	defer a.Close()
	b, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	defer b.Close()
	return a.Addr().String(), b.Addr().String()
}

func pinnedServeClient(t *testing.T, root *x509.Certificate, pin string) *http.Client {
	t.Helper()
	roots := x509.NewCertPool()
	roots.AddCert(root)
	transport := &http.Transport{TLSClientConfig: &tls.Config{
		RootCAs: roots, ServerName: "127.0.0.1", MinVersion: tls.VersionTLS13,
		VerifyConnection: func(state tls.ConnectionState) error {
			for _, chain := range state.VerifiedChains {
				sum := sha256.Sum256(chain[len(chain)-1].Raw)
				if state.Version == tls.VersionTLS13 && hex.EncodeToString(sum[:]) == pin {
					return nil
				}
			}
			return errors.New("unexpected issuer pin")
		},
	}}
	t.Cleanup(transport.CloseIdleConnections)
	return &http.Client{Transport: transport, Timeout: 5 * time.Second}
}

func checkRedeemDenied(t *testing.T, response *http.Response) {
	t.Helper()
	defer response.Body.Close()
	body, err := io.ReadAll(response.Body)
	if err != nil || response.StatusCode != 403 || string(body) != strings.Repeat("\x00", 64) ||
		response.Header.Get("Cache-Control") != "no-store" || response.Header.Get("Content-Type") != "application/octet-stream" {
		t.Fatalf("device refusal leaked detail: HTTP %d body length=%d (%v)", response.StatusCode, len(body), err)
	}
}

func stallServeTLS(t *testing.T, address string) net.Conn {
	t.Helper()
	conn, err := net.DialTimeout("tcp", address, time.Second)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { conn.Close() })
	return conn
}

func assertServeTLSClosed(t *testing.T, conn net.Conn) {
	t.Helper()
	defer conn.Close()
	_ = conn.SetReadDeadline(time.Now().Add(time.Second))
	if n, err := conn.Read(make([]byte, 1)); n != 0 || err == nil || errors.Is(err, os.ErrDeadlineExceeded) {
		t.Fatalf("stalled TLS handshake survived shutdown: n=%d, err=%v", n, err)
	}
}

func assertListenerRebind(t *testing.T, addresses ...string) {
	t.Helper()
	for _, address := range addresses {
		listener, err := net.Listen("tcp", address)
		if err != nil {
			t.Fatalf("listener %s could not rebind after shutdown: %v", address, err)
		}
		listener.Close()
	}
}
