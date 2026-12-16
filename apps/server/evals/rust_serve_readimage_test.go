//go:build unix

package evals

import (
	"bytes"
	"database/sql"
	"encoding/base64"
	"encoding/json"
	"image"
	"image/color"
	"image/png"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"
)

// TestRustServeReadImage checks the one read behaviour Go's eval model cannot
// show: with a vision model (model.json imageInput), reading a PNG sends the
// model the image itself, where a model without vision sees only a note.
//
//	go test -count=1 -v -tags sqlite_fts5 -run '^TestRustServeReadImage$' .
func TestRustServeReadImage(t *testing.T) {
	rustBin, worker := os.Getenv("POLYMUX_RUST_SERVER"), os.Getenv("POLYMUX_OCTET_HOST")
	if rustBin == "" || worker == "" {
		t.Skip("set POLYMUX_RUST_SERVER and POLYMUX_OCTET_HOST")
	}
	picture := tinyPNG(t)
	dataURL := "data:image/png;base64," + base64.StdEncoding.EncodeToString(picture)
	var carried bool
	var note string
	emulator := &Emulator{model: evalModel, key: evalKey, steps: []Step{
		Fixed(func(req *ChatRequest) error { return nil }, TextReply("Here.")),
		Fixed(func(req *ChatRequest) error { return nil }, ToolReply("r1", "read", map[string]any{"path": "pic.png"})),
		Fixed(func(req *ChatRequest) error {
			carried = strings.Contains(string(req.raw), dataURL)
			note = toolContent(req, "r1")
			return nil
		}, TextReply("Seen.")),
	}}
	provider := httptest.NewServer(http.HandlerFunc(emulator.serve))
	t.Cleanup(provider.Close)
	bin := serveBinary{file: absoluteOctetPath(t, rustBin), runtime: "Octet", flags: []string{"--octet-worker", absoluteOctetPath(t, worker)}}
	endpoint := provider.URL + "/v1"
	bin.env = append(bin.env, "POLYMUX_MODEL_URL="+endpoint, "POLYMUX_MODEL="+evalModel, "POLYMUX_MODEL_KEY="+evalKey,
		"POLYMUX_VAULT_TEST_KEYS="+filepath.Join(t.TempDir(), "keys"))
	home := absoluteOctetPath(t, t.TempDir())
	data := filepath.Join(home, "data")
	config, _ := json.Marshal(map[string]any{"url": endpoint, "model": evalModel, "imageInput": true})
	if err := os.MkdirAll(data, 0o700); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(data, "model.json"), config, 0o600); err != nil {
		t.Fatal(err)
	}
	process := startServe(t, bin, home, data)
	client := &http.Client{Timeout: 20 * time.Second}
	defer client.CloseIdleConnections()
	owner := serveOwner(t, data)
	db, err := sql.Open("sqlite3", filepath.Join(data, "polymux.db")+"?mode=ro&_busy_timeout=5000")
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	send := func(method, path, body string, want int) []byte {
		t.Helper()
		resp := serveRequest(t, client, method, process.url+path, owner, body, want)
		defer resp.Body.Close()
		var page strings.Builder
		buf := make([]byte, 4096)
		for {
			n, err := resp.Body.Read(buf)
			page.Write(buf[:n])
			if err != nil {
				break
			}
		}
		return []byte(page.String())
	}
	var bot struct{ ID string }
	if err := json.Unmarshal(send("POST", "/agents", `{"name":"Orchard","role":"Keeper"}`, 201), &bot); err != nil || bot.ID == "" {
		t.Fatalf("create: %v", err)
	}
	awaitServeTurn(t, db, "created:"+bot.ID, "completed", "done")
	send("PATCH", "/agents/"+bot.ID+"/configuration", `{"tools":["read"]}`, 200)
	folder := filepath.Join(data, "agents", bot.ID)
	if err := os.MkdirAll(folder, 0o700); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(folder, "pic.png"), picture, 0o600); err != nil {
		t.Fatal(err)
	}
	send("POST", "/threads/"+bot.ID+"/messages", `{"id":"look","text":"Look at pic.png."}`, 202)
	awaitServeTurn(t, db, "look", "completed", "done")
	if fails := emulator.Failures(); len(fails) > 0 {
		t.Fatalf("emulator: %s", strings.Join(fails, " | "))
	}
	process.stop(t)
	if !carried {
		t.Fatalf("the model was not sent the image; the tool said %q", note)
	}
	if want := "Read image file [image/png]"; !strings.Contains(note, want) {
		t.Fatalf("tool text %q lacks %q", note, want)
	}
}

// tinyPNG is a two-pixel image, enough for the model to be sent as a picture.
func tinyPNG(t *testing.T) []byte {
	t.Helper()
	pixels := image.NewNRGBA(image.Rect(0, 0, 2, 1))
	pixels.SetNRGBA(0, 0, color.NRGBA{R: 31, G: 103, B: 197, A: 255})
	pixels.SetNRGBA(1, 0, color.NRGBA{R: 244, G: 117, B: 11, A: 99})
	var data bytes.Buffer
	if err := png.Encode(&data, pixels); err != nil {
		t.Fatal(err)
	}
	return data.Bytes()
}
