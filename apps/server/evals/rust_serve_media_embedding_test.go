//go:build unix

package evals

import (
	"bytes"
	"database/sql"
	"encoding/base64"
	"encoding/json"
	"fmt"
	"image"
	"image/color"
	"image/png"
	"io"
	"net"
	"net/http"
	"net/http/httptest"
	"os"
	"os/exec"
	"path/filepath"
	"reflect"
	"regexp"
	"slices"
	"strconv"
	"strings"
	"syscall"
	"testing"
	"time"
)

// TestFakeLlama is the llama-server stand-in TestRustServeMediaEmbedding spawns
// by re-running this test binary. It does nothing in an ordinary test run.
func TestFakeLlama(t *testing.T) {
	if os.Getenv("POLYMUX_FAKE_LLAMA") != "1" {
		t.Skip("only runs as the fake embedding server")
	}
	var port string
	for i, arg := range os.Args {
		if arg == "--port" && i+1 < len(os.Args) {
			port = os.Args[i+1]
		}
	}
	logFile, blind := os.Getenv("POLYMUX_FAKE_LLAMA_LOG"), os.Getenv("POLYMUX_FAKE_LLAMA_BLIND") == "1"
	_ = os.WriteFile(logFile+".pid", []byte(strconv.Itoa(os.Getpid())), 0600)
	mux := http.NewServeMux()
	mux.HandleFunc("/health", func(w http.ResponseWriter, r *http.Request) { w.WriteHeader(200) })
	mux.HandleFunc("/props", func(w http.ResponseWriter, r *http.Request) {
		fmt.Fprintf(w, `{"media_marker":%q,"modalities":{"vision":true,"audio":true}}`, fakeMarker)
	})
	mux.HandleFunc("/v1/embeddings", func(w http.ResponseWriter, r *http.Request) {
		var body map[string]any
		if err := json.NewDecoder(io.LimitReader(r.Body, 64<<20)).Decode(&body); err != nil {
			http.Error(w, err.Error(), 400)
			return
		}
		line, _ := json.Marshal(summarize(body))
		if f, err := os.OpenFile(logFile, os.O_APPEND|os.O_CREATE|os.O_WRONLY, 0600); err == nil {
			f.Write(append(line, '\n'))
			f.Close()
		}
		text, media, bad := "", map[int]bool{}, false
		// Like llama-server's /v1/embeddings, only a string or a prompt object
		// is accepted; the content-parts list chat completions take is refused.
		switch input := body["input"].(type) {
		case string:
			text = input
		case map[string]any:
			prompt, _ := input["prompt_string"].(string)
			data, _ := input["multimodal_data"].([]any)
			if strings.Count(prompt, fakeMarker) != len(data) {
				http.Error(w, "number of media markers does not match multimodal_data", 400)
				return
			}
			text = strings.ReplaceAll(prompt, " "+fakeMarker, "")
			for _, raw := range data {
				encoded, _ := raw.(string)
				decoded, _ := base64.StdEncoding.DecodeString(encoded)
				family := fakeMediaFamily(decoded)
				if family == 0 {
					bad = true
				}
				media[family] = true
			}
		default:
			http.Error(w, `{"error":{"code":500,"message":"\"prompt\" elements must be a string, a list of tokens, a JSON object containing a prompt string, or a list of mixed strings"}}`, 500)
			return
		}
		if bad {
			http.Error(w, "cannot decode audio", 500)
			return
		}
		vector := stubVector(text)
		if !blind {
			for family := range media {
				vector[family] = 1
			}
		}
		json.NewEncoder(w).Encode(map[string]any{"embedding": vector, "model": "stub/embedding"})
	})
	listener, err := net.Listen("tcp", "127.0.0.1:"+port)
	if err != nil {
		t.Fatal(err)
	}
	t.Fatal(http.Serve(listener, mux))
}

// fakeMarker is the media marker the fake llama-server reports in /props.
const fakeMarker = "<__media_fake__>"

// fakeMediaFamily gives red, blue and JPEG images and wave audio each their own
// vector slot, and 0 to bytes the server cannot decode.
func fakeMediaFamily(data []byte) int {
	switch {
	case bytes.HasPrefix(data, []byte("\xff\xd8")):
		return 8
	case bytes.HasPrefix(data, []byte("RIFF")):
		return 9
	case !bytes.HasPrefix(data, []byte("\x89PNG")):
		return 0
	}
	img, err := png.Decode(bytes.NewReader(data))
	if err != nil {
		return 7
	}
	r, _, b, _ := img.At(0, 0).RGBA()
	switch {
	case r > b:
		return 5
	case b > r:
		return 6
	}
	return 7
}

// summarize replaces the PNG payloads of a request with their size and pixel,
// since two PNG encoders never agree on bytes; every other payload is compared
// exactly.
func summarize(value any) any {
	switch v := value.(type) {
	case map[string]any:
		out := map[string]any{}
		for key, item := range v {
			if list, ok := item.([]any); ok && key == "multimodal_data" {
				out[key] = summarizeMedia(list)
				continue
			}
			out[key] = summarize(item)
		}
		return out
	case []any:
		out := make([]any, len(v))
		for i, item := range v {
			out[i] = summarize(item)
		}
		return out
	}
	return value
}

// summarizeMedia names the kind of each base64 media payload in a prompt
// object: PNGs by pixel, the rest by kind and exact content.
func summarizeMedia(list []any) []any {
	out := make([]any, len(list))
	for i, item := range list {
		encoded, _ := item.(string)
		data, _ := base64.StdEncoding.DecodeString(encoded)
		switch fakeMediaFamily(data) {
		case 8:
			out[i] = "image/jpeg:" + encoded
		case 9:
			out[i] = "audio/wav:" + encoded
		case 0:
			out[i] = "undecodable:" + encoded
		default:
			img, err := png.Decode(bytes.NewReader(data))
			if err != nil {
				out[i] = "png:undecodable"
				continue
			}
			r, g, b, a := img.At(0, 0).RGBA()
			out[i] = fmt.Sprintf("png:%v:%d,%d,%d,%d", img.Bounds(), r>>8, g>>8, b>>8, a>>8)
		}
	}
	return out
}

// generated hides the run and bot identifiers, which differ on every start.
var generated = regexp.MustCompile(`(reply:run:|"agentID":")[0-9a-f]+`)

func solidImage(t *testing.T, path string, fill color.RGBA) {
	t.Helper()
	img := image.NewRGBA(image.Rect(0, 0, 8, 8))
	for x := range 8 {
		for y := range 8 {
			img.SetRGBA(x, y, fill)
		}
	}
	var buf bytes.Buffer
	if err := png.Encode(&buf, img); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(path, buf.Bytes(), 0600); err != nil {
		t.Fatal(err)
	}
}

// TestRustServeMediaEmbedding drives image, audio and video embedding and the
// semantic form of recall_history. Both servers spawn the same fake
// llama-server with a projector. The fake answers HTTP 500 to one audio format
// (the fallback to text), and in the blind variant embeds images as text only,
// so the media probe must switch media off. The embedding requests each server
// sent, the stored vectors and the recall_history results must match.
func TestRustServeMediaEmbedding(t *testing.T) {
	goBin, rustBin, worker := os.Getenv("POLYMUX_GO_SERVER"), os.Getenv("POLYMUX_RUST_SERVER"), os.Getenv("POLYMUX_OCTET_HOST")
	if goBin == "" || rustBin == "" || worker == "" {
		t.Skip("set POLYMUX_GO_SERVER, POLYMUX_RUST_SERVER, and POLYMUX_OCTET_HOST")
	}
	if _, err := exec.LookPath("ffmpeg"); err != nil {
		t.Skip("ffmpeg is not installed")
	}
	if _, err := exec.LookPath("ffprobe"); err != nil {
		t.Skip("ffprobe is not installed")
	}
	self, err := os.Executable()
	if err != nil {
		t.Fatal(err)
	}
	for _, blind := range []bool{false, true} {
		name := "media"
		if blind {
			name = "blind"
		}
		var reference struct {
			requests []string
			dump     string
			seen     []string
		}
		for _, bin := range []serveBinary{
			{file: absoluteOctetPath(t, goBin), runtime: "PiG"},
			{file: absoluteOctetPath(t, rustBin), runtime: "Octet", flags: []string{"--octet-worker", absoluteOctetPath(t, worker)}},
		} {
			if !t.Run(name+"/"+bin.runtime, func(t *testing.T) {
				home := absoluteOctetPath(t, t.TempDir())
				data := filepath.Join(home, "data")
				logFile := filepath.Join(home, "llama.log")
				t.Cleanup(func() { awaitLlamaStopped(t, logFile+".pid") })
				llama := filepath.Join(home, "llama-server")
				script := fmt.Sprintf("#!/bin/sh\nexec %q -test.run '^TestFakeLlama$' -test.timeout 0 -- \"$@\"\n", self)
				if err := os.WriteFile(llama, []byte(script), 0700); err != nil {
					t.Fatal(err)
				}
				files := filepath.Join(home, "media")
				if err := os.MkdirAll(files, 0700); err != nil {
					t.Fatal(err)
				}
				solidImage(t, filepath.Join(files, "red.png"), color.RGBA{R: 200, A: 255})
				for file, data := range map[string]string{"voice.wav": "RIFFfake-wave-bytes", "bad.mp3": "not really sound", "corrupt.mp4": "not a video at all"} {
					if err := os.WriteFile(filepath.Join(files, file), []byte(data), 0600); err != nil {
						t.Fatal(err)
					}
				}
				for file, args := range map[string][]string{
					"clip.mp4":   {"-f", "lavfi", "-i", "testsrc=duration=9:size=160x120:rate=10", "-f", "lavfi", "-i", "sine=duration=9", "-shortest"},
					"silent.mp4": {"-f", "lavfi", "-i", "testsrc=duration=5:size=160x120:rate=10"},
				} {
					args = append([]string{"-v", "error", "-y"}, args...)
					args = append(args, filepath.Join(files, file))
					if out, err := exec.Command("ffmpeg", args...).CombinedOutput(); err != nil {
						t.Skipf("ffmpeg cannot make a test clip: %v: %s", err, out)
					}
				}
				blindEnv := "0"
				if blind {
					blindEnv = "1"
				}
				bin.env = append(bin.env, "POLYMUX_NO_MDNS=1",
					"POLYMUX_LLAMA="+llama, "POLYMUX_EMBED_MMPROJ="+filepath.Join(files, "projector.gguf"),
					"POLYMUX_FAKE_LLAMA=1", "POLYMUX_FAKE_LLAMA_LOG="+logFile, "POLYMUX_FAKE_LLAMA_BLIND="+blindEnv)

				var seen []string
				semantic := make([]string, 2)
				steps := []Step{
					Fixed(nil, TextReply("Orchard here.")),
					Fixed(func(req *ChatRequest) error {
						if !strings.Contains(string(req.Tools), "semantic") {
							return fmt.Errorf("recall_history was offered without semantic although a local embedder runs")
						}
						return nil
					}, ToolReply("h1", "recall_history", map[string]any{"query": "zzavocado", "semantic": true})),
					Fixed(func(req *ChatRequest) error {
						semantic[0] = generated.ReplaceAllString(toolText(toolContent(req, "h1")), "$1ID")
						return nil
					}, ToolReply("h2", "recall_history", map[string]any{"query": "zzavocado"})),
					Fixed(func(req *ChatRequest) error {
						semantic[1] = generated.ReplaceAllString(toolText(toolContent(req, "h2")), "$1ID")
						return nil
					}, TextReply("Done.")),
				}
				emulator := &Emulator{model: evalModel, key: evalKey, steps: steps}
				provider := httptest.NewServer(http.HandlerFunc(emulator.serve))
				t.Cleanup(provider.Close)
				bin.env = append(bin.env, "POLYMUX_MODEL_URL="+provider.URL+"/v1", "POLYMUX_MODEL="+evalModel, "POLYMUX_MODEL_KEY="+evalKey)
				process := startServe(t, bin, home, data)
				defer process.stop(t)
				client := &http.Client{Timeout: 8 * time.Second}
				defer client.CloseIdleConnections()
				owner := serveOwner(t, data)
				db, err := sql.Open("sqlite3", filepath.Join(data, "polymux.db")+"?_busy_timeout=5000")
				if err != nil {
					t.Fatal(err)
				}
				defer db.Close()
				resp := serveRequest(t, client, "POST", process.url+"/agents", owner, `{"name":"Orchard","role":"Keeper"}`, 201)
				var bot struct{ ID string }
				if err := json.NewDecoder(resp.Body).Decode(&bot); err != nil || bot.ID == "" {
					t.Fatalf("create bot: %v", err)
				}
				resp.Body.Close()
				awaitServeTurn(t, db, "created:"+bot.ID, "completed", "done")

				type seed struct{ id, text, file, mime string }
				seeds := []seed{
					{"zz1", "zzred picture", "red.png", "image/png"},
					{"zz2", "zzvoice note", "voice.wav", "audio/wav"},
					{"zz3", "zzbroken sound", "bad.mp3", "audio/x-bad"},
					{"zz4", "zzclip with sound", "clip.mp4", "video/mp4"},
					{"zz5", "zzsilent clip", "silent.mp4", "video/mp4"},
					{"zz6", "zzcorrupt clip", "corrupt.mp4", "video/mp4"},
					{"zz7", "zzavocado toast plain", "", ""},
					{"zz8", "zzguacamole on bread", "", ""},
				}
				for n, s := range seeds {
					part := fmt.Sprintf(`{"kind":"text","text":%q}`, s.text)
					if s.file != "" {
						att := fmt.Sprintf(`{"id":"a%d","kind":"file","name":%q,"mimeType":%q,"size":10,"url":"/media/a%d","indexingState":"ready"}`, n, s.file, s.mime, n)
						if _, err := db.Exec(`INSERT INTO attachments(id,data,path) VALUES(?,?,?)`, fmt.Sprintf("a%d", n), att, filepath.Join(files, s.file)); err != nil {
							t.Fatal(err)
						}
						part = fmt.Sprintf(`{"kind":"text","text":%q,"attachment":%s}`, s.text, att)
					}
					message := fmt.Sprintf(`{"id":%q,"threadID":%q,"role":"user","parts":[%s],"createdAt":"2026-12-01T00:00:%02dZ","status":"done","seq":%d}`, s.id, bot.ID, part, n, 10+n)
					if _, err := db.Exec(`INSERT INTO messages(id,thread_id,seq,role,status,data) VALUES(?,?,?,'user','done',?)`, s.id, bot.ID, 10+n, message); err != nil {
						t.Fatal(err)
					}
				}
				if _, err := db.Exec(`UPDATE threads SET last_seq=100 WHERE id=?`, bot.ID); err != nil {
					t.Fatal(err)
				}
				waitIndexed(t, db, `SELECT count(*) FROM media_vectors WHERE message_id LIKE 'zz%'`, len(seeds))

				resp = serveRequest(t, client, "POST", process.url+"/threads/"+bot.ID+"/messages", owner, `{"id":"recall","text":"Find the avocado note."}`, 202)
				resp.Body.Close()
				awaitJob(t, db, "recall")
				if fails := emulator.Failures(); len(fails) > 0 {
					t.Fatalf("recall turn: %s", strings.Join(fails, " | "))
				}
				seen = append(seen, "semantic: "+semantic[0], "keyword: "+semantic[1])
				if !blind && !strings.Contains(semantic[0], "zz8") {
					t.Fatalf("semantic recall_history missed the vector-only message: %s", semantic[0])
				}
				if strings.Contains(semantic[1], "zz8") {
					t.Fatalf("keyword recall_history found the vector-only message: %s", semantic[1])
				}

				rows, err := db.Query(`SELECT message_id||'|'||model||'|'||length(embedding)||'|'||hex(substr(embedding,1,48)) FROM media_vectors WHERE message_id LIKE 'zz%' ORDER BY message_id`)
				if err != nil {
					t.Fatal(err)
				}
				var dump strings.Builder
				for rows.Next() {
					var line string
					if err := rows.Scan(&line); err != nil {
						t.Fatal(err)
					}
					dump.WriteString(line + "\n")
				}
				rows.Close()

				raw, _ := os.ReadFile(logFile)
				var requests []string
				for _, line := range strings.Split(strings.TrimSpace(string(raw)), "\n") {
					if strings.Contains(line, "zz") || strings.Contains(line, `"multimodal_data"`) {
						requests = append(requests, line)
					}
				}
				slices.Sort(requests)
				joined := strings.Join(requests, "\n")
				if blind {
					if strings.Contains(joined, `"multimodal_data"`) && !strings.Contains(joined, "png:") {
						t.Fatalf("blind projector still produced media input beyond the probe")
					}
					// The probe's two images are the only media a blind endpoint sees.
					for _, line := range requests {
						if strings.Contains(line, "zz") && strings.Contains(line, `"multimodal_data"`) {
							t.Fatalf("media was sent after the probe failed: %s", line)
						}
					}
				} else {
					for _, want := range []string{"png:(0,0)-(16,16):220,0,0,255", "png:(0,0)-(16,16):0,0,220,255", "image/jpeg:", "audio/wav:", "png:(0,0)-(8,8)"} {
						if !strings.Contains(joined, want) {
							t.Fatalf("no embedding request carried %q:\n%s", want, preview(joined, 3000))
						}
					}
				}
				seen = append(seen, fmt.Sprintf("%d requests", len(requests)))
				if reference.seen == nil {
					reference.requests, reference.dump, reference.seen = requests, dump.String(), seen
					return
				}
				if !slices.Equal(requests, reference.requests) {
					t.Fatalf("embedding requests differ:\nGo   %s\nRust %s", preview(strings.Join(reference.requests, "\n"), 4000), preview(joined, 4000))
				}
				if dump.String() != reference.dump {
					t.Fatalf("stored vectors differ:\nGo   %s\nRust %s", reference.dump, dump.String())
				}
				if !reflect.DeepEqual(seen, reference.seen) {
					t.Fatalf("recall_history differs:\nGo   %q\nRust %q", reference.seen, seen)
				}
			}) {
				return
			}
		}
	}
}

// awaitLlamaStopped fails when the llama-server a stopped server spawned is
// still running: Go terminates it on shutdown, so the port must as well. It
// runs as a cleanup, after the test has stopped the server.
func awaitLlamaStopped(t *testing.T, pidFile string) {
	t.Helper()
	raw, err := os.ReadFile(pidFile)
	if err != nil {
		return
	}
	pid, err := strconv.Atoi(strings.TrimSpace(string(raw)))
	if err != nil || pid <= 1 {
		return
	}
	for end := time.Now().Add(8 * time.Second); time.Now().Before(end); time.Sleep(50 * time.Millisecond) {
		if syscall.Kill(pid, 0) == syscall.ESRCH {
			return
		}
	}
	_ = syscall.Kill(pid, syscall.SIGKILL)
	t.Errorf("the spawned llama-server (pid %d) outlived its server", pid)
}

func preview(text string, limit int) string {
	if len(text) <= limit {
		return text
	}
	return text[:limit] + "..."
}
