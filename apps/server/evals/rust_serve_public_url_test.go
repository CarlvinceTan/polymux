//go:build unix

package evals

import (
	"encoding/json"
	"io"
	"net/http"
	"os"
	"os/exec"
	"path/filepath"
	"reflect"
	"regexp"
	"strings"
	"testing"
	"time"
)

var (
	inviteToken  = regexp.MustCompile(`"token":"[^"]*"`)
	inviteDirect = regexp.MustCompile(`http://127\.0\.0\.1:\d+`)
)

// TestRustServePublicURL compares what `serve --public-url` does on both servers:
// the validated origin (printed back as Go prints it) is what a new invite
// carries, until the stored `transport` preference says otherwise.
func TestRustServePublicURL(t *testing.T) {
	goBin, rustBin, worker := os.Getenv("POLYMUX_GO_SERVER"), os.Getenv("POLYMUX_RUST_SERVER"), os.Getenv("POLYMUX_OCTET_HOST")
	if goBin == "" || rustBin == "" || worker == "" {
		t.Skip("set POLYMUX_GO_SERVER, POLYMUX_RUST_SERVER, and POLYMUX_OCTET_HOST")
	}
	origins := []string{
		"https://relay.example",
		"https://relay.example/",
		"https://Relay.Example:8443",
		"https://relay.example:443/",
		"HTTPS://relay.example",
		"https://[::1]:9",
		"https://relay.example:99999",
		"https://relay.example:",
		"https://relay.example#",
		"https://münchen.example",
	}
	var reference map[string][]string
	for _, bin := range []serveBinary{
		{file: absoluteOctetPath(t, goBin), runtime: "PiG", flags: []string{"--device-listen", "127.0.0.1:0", "--public-listen", "127.0.0.1:0"}},
		{file: absoluteOctetPath(t, rustBin), runtime: "Octet", flags: []string{"--octet-worker", absoluteOctetPath(t, worker), "--octet-agent", agentID, "--device-listen", "127.0.0.1:0", "--public-listen", "127.0.0.1:0"}},
	} {
		if !t.Run(bin.runtime, func(t *testing.T) {
			seen := map[string][]string{}
			for _, origin := range origins {
				home := absoluteOctetPath(t, t.TempDir())
				data := filepath.Join(home, "data")
				seedServeAgent(t, data)
				run := bin
				run.env = append(append([]string(nil), bin.env...), "POLYMUX_MODEL_URL=http://127.0.0.1:1", "POLYMUX_MODEL="+evalModel, "POLYMUX_MODEL_KEY="+evalKey)
				run.flags = append(append([]string(nil), bin.flags...), "--public-url", origin)
				process := startServe(t, run, home, data)
				client := &http.Client{Timeout: 8 * time.Second}
				owner := serveOwner(t, data)
				invite := func(transport string) string {
					if transport != "-" {
						serveRequest(t, client, "PATCH", process.url+"/settings", owner, `{"transport":"`+transport+`"}`, 200).Body.Close()
					}
					resp := serveRequest(t, client, "GET", process.url+"/network/invite", owner, "", 200)
					defer resp.Body.Close()
					raw, _ := io.ReadAll(resp.Body)
					var doc map[string]string
					if err := json.Unmarshal(raw, &doc); err != nil {
						t.Fatalf("invite %s: %v", raw, err)
					}
					return inviteDirect.ReplaceAllString(doc["url"], "http://DIRECT") + " ticket=" + doc["ticket"]
				}
				seen[origin] = []string{invite("-"), invite("iroh"), invite("public"), invite("")}
				client.CloseIdleConnections()
				process.stop(t)
			}
			if reference == nil {
				reference = seen
				// Go's own behaviour is the reference: the origin wins unless iroh is chosen.
				for origin, steps := range seen {
					if steps[1] != "http://DIRECT ticket=" || steps[0] != steps[2] || steps[0] != steps[3] || !strings.HasPrefix(steps[0], "https://") {
						t.Errorf("Go invite for %q: %v", origin, steps)
					}
				}
				return
			}
			if !reflect.DeepEqual(seen, reference) {
				t.Fatalf("Rust = %v\nGo = %v", seen, reference)
			}
		}) {
			return
		}
	}

	// A bad origin stops either server before it listens, with the same words.
	var words []string
	for _, bin := range []serveBinary{{file: absoluteOctetPath(t, goBin), runtime: "PiG"}, {file: absoluteOctetPath(t, rustBin), runtime: "Octet"}} {
		var got []string
		for _, bad := range []string{"http://relay.example", "https://relay.example/path", "https://user@relay.example", "relay.example", "https://relay.example?x=1", "https://", "https://relay.example#f", "https://relay.example:8o", "https://[::1", "https://re lay.example", "https:relay.example", "https://:8080"} {
			home := absoluteOctetPath(t, t.TempDir())
			cmd := exec.Command(bin.file, "serve", "--listen", "127.0.0.1:0", "--no-mdns", "--no-tunnel", "--public-url", bad)
			cmd.Env = append([]string{"HOME=" + home, "POLYMUX_DATA_DIR=" + filepath.Join(home, "data"), "POLYMUX_LOG_DIR=" + filepath.Join(home, "logs")}, guardEnv()...)
			out, err := cmd.CombinedOutput()
			if err == nil {
				t.Fatalf("%s accepted %q", bin.runtime, bad)
			}
			got = append(got, bad+" => "+strings.TrimSpace(regexp.MustCompile(`^[^\n]*`).FindString(string(out))))
		}
		if words == nil {
			words = got
		} else if !reflect.DeepEqual(got, words) {
			t.Fatalf("Rust = %q\nGo = %q", got, words)
		}
	}
}
