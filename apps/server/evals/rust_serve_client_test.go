//go:build unix

package evals

import (
	"io"
	"net/http"
	"os"
	"path/filepath"
	"reflect"
	"testing"
	"time"
)

// TestRustServeClientAnswer drives the device-call answer route with no call
// in flight: browser fingerprints are refused before the body is read, the
// decoder answers malformed documents, and everything else finds no waiting
// call, which is what Go answers until a device tool queues one.
func TestRustServeClientAnswer(t *testing.T) {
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
			home := absoluteOctetPath(t, t.TempDir())
			data := filepath.Join(home, "data")
			seedServeAgent(t, data)
			bin.env = append(bin.env, "POLYMUX_MODEL_URL=http://127.0.0.1:1", "POLYMUX_MODEL="+evalModel, "POLYMUX_MODEL_KEY="+evalKey)
			process := startServe(t, bin, home, data)
			defer process.stop(t)
			client := &http.Client{Timeout: 8 * time.Second}
			defer client.CloseIdleConnections()
			script := &sidebarScript{t: t, client: client, url: process.url, owner: serveOwner(t, data), ids: map[string]string{}}
			const path = "/client/requests/r1"

			// The call stream needs a reported device; the report itself
			// echoes the normalized state, and the open stream greets with
			// Go's ready comment before keepalives.
			script.call("stream-early", "GET", "/client/requests", "", 409)
			script.call("report", "PUT", "/client", `{"platform":"macos","timezone":"America/New_York","capabilities":["location","location"],"permissions":["accessibility"]}`, 200)
			opened := func(label string) {
				request, err := http.NewRequestWithContext(t.Context(), "GET", process.url+"/client/requests", nil)
				if err != nil {
					t.Fatal(err)
				}
				request.Header.Set("Authorization", "Bearer "+script.owner)
				resp, err := client.Do(request)
				if err != nil {
					t.Fatal(err)
				}
				defer resp.Body.Close()
				if resp.StatusCode != 200 {
					t.Fatalf("%s replied HTTP %d, want 200", label, resp.StatusCode)
				}
				if got := resp.Header.Get("Content-Type"); got != "text/event-stream" {
					t.Fatalf("%s replied content type %q", label, got)
				}
				if got := resp.Header.Get("Cache-Control"); got != "no-cache" {
					t.Fatalf("%s replied cache control %q", label, got)
				}
				greeting := make([]byte, 9)
				if _, err := io.ReadFull(resp.Body, greeting); err != nil {
					t.Fatalf("%s: %v", label, err)
				}
				if got := string(greeting); got != ": ready\n\n" {
					t.Fatalf("%s opened with %q, want the ready comment", label, got)
				}
				script.steps = append(script.steps, map[string]any{"label": label, "method": "GET", "path": "/client/requests", "value": ": ready"})
			}
			opened("stream-open")
			opened("stream-second")

			script.fingerprint("origin", path, `{}`, "Origin", "https://evil.example", 403)
			script.fingerprint("site", path, `{}`, "Sec-Fetch-Site", "cross-site", 403)

			script.call("broken", "POST", path, `{`, 400)
			script.call("array", "POST", path, `[]`, 400)
			script.call("unknown-field", "POST", path, `{"nope":1}`, 400)
			script.call("wrong-type", "POST", path, `{"output":1}`, 400)
			script.call("images-wrong", "POST", path, `{"images":"shot"}`, 400)

			// Well-formed answers still find no call waiting.
			script.call("null", "POST", path, `null`, 404)
			script.call("output", "POST", path, `{"output":"done"}`, 404)
			script.call("nulls", "POST", path, `{"output":null,"error":null,"images":null}`, 404)
			script.call("image", "POST", path, `{"images":[{"data":"AAA","mimeType":"image/png"}]}`, 404)
			script.call("null-image", "POST", path, `{"images":[null]}`, 404)
			script.call("error", "POST", path, `{"error":"camera busy"}`, 404)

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
						want = script.steps[i]
					}
					if !reflect.DeepEqual(got, want) {
						t.Fatalf("step %d differs:\nGo   %+v\nRust %+v", i, want, got)
					}
				}
			}
			t.Logf("%d client steps matched the Go server", len(script.steps))
		}) {
			return
		}
	}
}
