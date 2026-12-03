//go:build unix

package evals

import (
	"encoding/json"
	"io"
	"net/http"
	"os"
	"path/filepath"
	"reflect"
	"strings"
	"testing"
	"time"
)

func TestRustServePrivacy(t *testing.T) {
	goBin, rustBin, worker := os.Getenv("POLYMUX_GO_SERVER"), os.Getenv("POLYMUX_RUST_SERVER"), os.Getenv("POLYMUX_OCTET_HOST")
	if goBin == "" || rustBin == "" || worker == "" {
		t.Skip("set POLYMUX_GO_SERVER, POLYMUX_RUST_SERVER, and POLYMUX_OCTET_HOST")
	}
	var reference []any
	for _, bin := range []serveBinary{
		{file: absoluteOctetPath(t, goBin), runtime: "PiG", flags: []string{"--device-listen", "127.0.0.1:0", "--public-listen", "127.0.0.1:0"}},
		{file: absoluteOctetPath(t, rustBin), runtime: "Octet", flags: []string{"--octet-worker", absoluteOctetPath(t, worker), "--octet-agent", agentID}},
	} {
		if !t.Run(bin.runtime, func(t *testing.T) {
			home := absoluteOctetPath(t, t.TempDir())
			data := filepath.Join(home, "data")
			seedServeAgent(t, data)
			bin.env = append(bin.env, "POLYMUX_MODEL_URL=http://127.0.0.1:1", "POLYMUX_MODEL="+evalModel, "POLYMUX_MODEL_KEY="+evalKey)
			if bin.runtime == "PiG" {
				bin.env = append(bin.env, "POLYMUX_AGENTS="+filepath.Join(data, "agents.json"))
			}
			process := startServe(t, bin, home, data)
			client := &http.Client{Timeout: 12 * time.Second}
			defer client.CloseIdleConnections()
			owner := serveOwner(t, data)
			var steps []any
			request, err := http.NewRequestWithContext(t.Context(), "GET", process.url+"/privacy", nil)
			if err != nil {
				t.Fatal(err)
			}
			request.Header.Set("Authorization", "Bearer "+owner)
			resp, err := client.Do(request)
			if err != nil {
				t.Fatal(err)
			}
			page, err := io.ReadAll(resp.Body)
			resp.Body.Close()
			if err != nil {
				t.Fatal(err)
			}
			if resp.StatusCode != 200 {
				t.Fatalf("privacy replied HTTP %d: %s", resp.StatusCode, page)
			}
			var status map[string]any
			if err := json.Unmarshal(page, &status); err != nil {
				t.Fatalf("privacy replied %q: %v", page, err)
			}
			if len(status) != 3 {
				t.Fatalf("privacy reported %v", status)
			}
			steps = append(steps, status)
			request, err = http.NewRequestWithContext(t.Context(), "PUT", process.url+"/privacy", strings.NewReader(`{}`))
			if err != nil {
				t.Fatal(err)
			}
			request.Header.Set("Authorization", "Bearer "+owner)
			resp, err = client.Do(request)
			if err != nil {
				t.Fatal(err)
			}
			resp.Body.Close()
			if resp.StatusCode != 405 || resp.Header.Get("Allow") != "GET, HEAD" {
				t.Fatalf("privacy PUT replied HTTP %d (Allow %q)", resp.StatusCode, resp.Header.Get("Allow"))
			}
			steps = append(steps, resp.Header.Get("Allow"))
			process.stop(t)
			if reference == nil {
				reference = steps
				return
			}
			if !reflect.DeepEqual(steps, reference) {
				t.Fatalf("privacy differs:\nGo   %+v\nRust %+v", reference, steps)
			}
			t.Logf("privacy status matched the Go server: %v", steps[0])
		}) {
			return
		}
	}
}
