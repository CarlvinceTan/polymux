//go:build unix

package evals

import (
	"bytes"
	"crypto/sha256"
	"database/sql"
	"encoding/binary"
	"encoding/json"
	"fmt"
	"image/color"
	"io"
	"math"
	"net"
	"net/http"
	"net/http/httptest"
	"os"
	"os/exec"
	"path/filepath"
	"slices"
	"strconv"
	"strings"
	"sync"
	"testing"
	"time"
)

// realLlamaProxy fronts a real llama-server for TestRustServeMediaEmbeddingReal.
// Both servers are told it is their local llama-server, so they take the same
// code path as with a spawned one: /health, /props, then /v1/embeddings with the
// media probe. It writes every arriving request (PNG payloads by pixel, other long
// strings by hash) to POLYMUX_REAL_LLAMA_LOG and every upstream answer, with
// its whole vector, to the same file with a .vectors suffix. Answers are cached
// per request so a client retry costs nothing, and POLYMUX_REAL_LLAMA_PREWARM
// (a JSON list of request bodies) is fetched up front, in order, so a CPU-only
// upstream can meet the servers' startup and recall deadlines.
func TestRealLlamaProxy(t *testing.T) {
	if os.Getenv("POLYMUX_REAL_LLAMA_PROXY") != "1" {
		t.Skip("only runs as the real llama-server proxy")
	}
	var port string
	for i, arg := range os.Args {
		if arg == "--port" && i+1 < len(os.Args) {
			port = os.Args[i+1]
		}
	}
	upstream := strings.TrimRight(os.Getenv("POLYMUX_REAL_LLAMA_URL"), "/")
	logFile := os.Getenv("POLYMUX_REAL_LLAMA_LOG")
	_ = os.WriteFile(logFile+".pid", []byte(strconv.Itoa(os.Getpid())), 0600)
	var logMu sync.Mutex
	appendLine := func(file string, line []byte) {
		logMu.Lock()
		defer logMu.Unlock()
		if f, err := os.OpenFile(file, os.O_APPEND|os.O_CREATE|os.O_WRONLY, 0600); err == nil {
			f.Write(append(line, '\n'))
			f.Close()
		}
	}
	type answer struct {
		done   chan struct{}
		status int
		body   []byte
	}
	var cacheMu sync.Mutex
	cache := map[string]*answer{}
	client := &http.Client{Timeout: 15 * time.Minute}
	fetch := func(key, summary string, body []byte) *answer {
		cacheMu.Lock()
		defer cacheMu.Unlock()
		if a, ok := cache[key]; ok {
			return a
		}
		a := &answer{done: make(chan struct{})}
		cache[key] = a
		go func() {
			defer close(a.done)
			res, err := client.Post(upstream+"/v1/embeddings", "application/json", bytes.NewReader(body))
			if err != nil {
				a.status, a.body = 502, []byte(err.Error())
			} else {
				a.status = res.StatusCode
				a.body, _ = io.ReadAll(io.LimitReader(res.Body, 64<<20))
				res.Body.Close()
			}
			var parsed struct {
				Embedding []float32 `json:"embedding"`
				Data      []struct {
					Embedding []float32 `json:"embedding"`
				} `json:"data"`
			}
			_ = json.Unmarshal(a.body, &parsed)
			v := parsed.Embedding
			if len(v) == 0 && len(parsed.Data) > 0 {
				v = parsed.Data[0].Embedding
			}
			line, _ := json.Marshal(map[string]any{"request": summary, "status": a.status, "dims": len(v), "vector": v, "error": errorText(a.status, a.body)})
			appendLine(logFile+".vectors", line)
		}()
		return a
	}
	keyOf := func(raw []byte) (string, string, bool) {
		var body any
		if err := json.Unmarshal(raw, &body); err != nil {
			return "", "", false
		}
		line, _ := json.Marshal(compactStrings(summarize(body)))
		sum := sha256.Sum256(line)
		return fmt.Sprintf("%x", sum), string(line), true
	}
	go func() {
		var bodies []string
		_ = json.Unmarshal([]byte(os.Getenv("POLYMUX_REAL_LLAMA_PREWARM")), &bodies)
		for _, body := range bodies {
			if key, summary, ok := keyOf([]byte(body)); ok {
				<-fetch(key, summary, []byte(body)).done
			}
		}
	}()
	mux := http.NewServeMux()
	mux.HandleFunc("/health", func(w http.ResponseWriter, r *http.Request) {
		res, err := http.Get(upstream + "/health")
		if err != nil {
			http.Error(w, err.Error(), 502)
			return
		}
		defer res.Body.Close()
		w.WriteHeader(res.StatusCode)
	})
	// The servers read the media marker and audio support from /props.
	mux.HandleFunc("/props", func(w http.ResponseWriter, r *http.Request) {
		res, err := http.Get(upstream + "/props")
		if err != nil {
			http.Error(w, err.Error(), 502)
			return
		}
		defer res.Body.Close()
		w.Header().Set("Content-Type", "application/json")
		w.WriteHeader(res.StatusCode)
		io.Copy(w, io.LimitReader(res.Body, 4<<20))
	})
	mux.HandleFunc("/v1/embeddings", func(w http.ResponseWriter, r *http.Request) {
		raw, err := io.ReadAll(io.LimitReader(r.Body, 64<<20))
		if err != nil {
			http.Error(w, err.Error(), 400)
			return
		}
		key, summary, ok := keyOf(raw)
		if !ok {
			http.Error(w, "bad json", 400)
			return
		}
		appendLine(logFile, []byte(summary))
		a := fetch(key, summary, raw)
		select {
		case <-a.done:
		case <-r.Context().Done():
			return
		}
		w.Header().Set("Content-Type", "application/json")
		w.WriteHeader(a.status)
		w.Write(a.body)
	})
	listener, err := net.Listen("tcp", "127.0.0.1:"+port)
	if err != nil {
		t.Fatal(err)
	}
	t.Fatal(http.Serve(listener, mux))
}

func errorText(status int, body []byte) string {
	if status == 200 {
		return ""
	}
	return preview(string(body), 300)
}

// compactStrings keeps long payloads (audio, JPEG frames) comparable without
// putting megabytes in the request log.
func compactStrings(value any) any {
	switch v := value.(type) {
	case map[string]any:
		out := map[string]any{}
		for key, item := range v {
			out[key] = compactStrings(item)
		}
		return out
	case []any:
		out := make([]any, len(v))
		for i, item := range v {
			out[i] = compactStrings(item)
		}
		return out
	case string:
		if len(v) > 300 {
			return fmt.Sprintf("sha256:%x:%d", sha256.Sum256([]byte(v)), len(v))
		}
	}
	return value
}

func waitRows(t *testing.T, db *sql.DB, query string, want int, limit time.Duration) {
	t.Helper()
	deadline := time.Now().Add(limit)
	for {
		var count int
		if err := db.QueryRow(query).Scan(&count); err != nil {
			t.Fatal(err)
		}
		if count == want {
			return
		}
		if time.Now().After(deadline) {
			t.Fatalf("the index worker never reached %d rows: %d (%s)", want, count, query)
		}
		time.Sleep(500 * time.Millisecond)
	}
}

// modelOf finds the model key a message's vector was stored under.
func modelOf(vectors map[string][]float32, id string) string {
	for key := range vectors {
		if model, ok := strings.CutPrefix(key, id+"|"); ok {
			return model
		}
	}
	return ""
}

func floatsOf(blob []byte) []float32 {
	out := make([]float32, len(blob)/4)
	for i := range out {
		out[i] = math.Float32frombits(binary.LittleEndian.Uint32(blob[4*i:]))
	}
	return out
}

func cosineOf(a, b []float32) (float64, float64) {
	if len(a) != len(b) || len(a) == 0 {
		return -1, math.Inf(1)
	}
	var dot, x, y, worst float64
	for i := range a {
		dot += float64(a[i]) * float64(b[i])
		x += float64(a[i]) * float64(a[i])
		y += float64(b[i]) * float64(b[i])
		worst = math.Max(worst, math.Abs(float64(a[i])-float64(b[i])))
	}
	return dot / math.Sqrt(x*y), worst
}

// TestRustServeMediaEmbeddingReal is the opt-in counterpart of
// TestRustServeMediaEmbedding for a real llama-server and projector. Set
// POLYMUX_REAL_LLAMA_URL to its base URL (for example an ssh tunnel,
// http://127.0.0.1:18777). Both servers get the same real media, reach the
// endpoint through a recording proxy and must agree on the requests they send,
// the media probe verdict, the stored vectors (to a numeric tolerance, because
// a CPU server need not be bit-exact) and the recall_history results. It
// also requires media embedding to be ENABLED: the red and blue probe images
// must embed apart, the endpoint must answer media requests with HTTP 200, and
// both servers must store distinct vectors for the red and the blue picture.
func TestRustServeMediaEmbeddingReal(t *testing.T) {
	goBin, rustBin, worker := os.Getenv("POLYMUX_GO_SERVER"), os.Getenv("POLYMUX_RUST_SERVER"), os.Getenv("POLYMUX_OCTET_HOST")
	upstream := os.Getenv("POLYMUX_REAL_LLAMA_URL")
	if upstream == "" {
		t.Skip("set POLYMUX_REAL_LLAMA_URL to a real llama-server (with a projector) base URL")
	}
	if goBin == "" || rustBin == "" || worker == "" {
		t.Skip("set POLYMUX_GO_SERVER, POLYMUX_RUST_SERVER, and POLYMUX_OCTET_HOST")
	}
	for _, tool := range []string{"ffmpeg", "ffprobe"} {
		if _, err := exec.LookPath(tool); err != nil {
			t.Skip(tool + " is not installed")
		}
	}
	self, err := os.Executable()
	if err != nil {
		t.Fatal(err)
	}
	prewarm, _ := json.Marshal([]string{
		// The recall query.
		`{"input":"task: search result | query: zzavocado","model":"google/embeddinggemma-2","dimensions":768}`,
	})
	type outcome struct {
		requests []string
		statuses map[string]int
		vectors  map[string][]float32
		recall   []string
		media    bool
	}
	var reference *outcome
	for _, bin := range []serveBinary{
		{file: absoluteOctetPath(t, goBin), runtime: "PiG"},
		{file: absoluteOctetPath(t, rustBin), runtime: "Octet", flags: []string{"--octet-worker", absoluteOctetPath(t, worker)}},
	} {
		if !t.Run(bin.runtime, func(t *testing.T) {
			home := absoluteOctetPath(t, t.TempDir())
			data := filepath.Join(home, "data")
			logFile := filepath.Join(home, "llama.log")
			t.Cleanup(func() { awaitLlamaStopped(t, logFile+".pid") })
			llama := filepath.Join(home, "llama-server")
			script := fmt.Sprintf("#!/bin/sh\nexec %q -test.run '^TestRealLlamaProxy$' -test.timeout 0 -- \"$@\"\n", self)
			if err := os.WriteFile(llama, []byte(script), 0700); err != nil {
				t.Fatal(err)
			}
			files := filepath.Join(home, "media")
			if err := os.MkdirAll(files, 0700); err != nil {
				t.Fatal(err)
			}
			solidImage(t, filepath.Join(files, "red.png"), color.RGBA{R: 200, A: 255})
			solidImage(t, filepath.Join(files, "blue.png"), color.RGBA{B: 200, A: 255})
			for file, data := range map[string]string{"corrupt.mp4": "not a video at all"} {
				if err := os.WriteFile(filepath.Join(files, file), []byte(data), 0600); err != nil {
					t.Fatal(err)
				}
			}
			for file, args := range map[string][]string{
				"voice.wav":  {"-f", "lavfi", "-i", "sine=frequency=300:duration=2", "-ar", "16000", "-ac", "1"},
				"clip.mp4":   {"-f", "lavfi", "-i", "testsrc=duration=9:size=160x120:rate=10", "-f", "lavfi", "-i", "sine=duration=9", "-shortest"},
				"silent.mp4": {"-f", "lavfi", "-i", "testsrc=duration=5:size=160x120:rate=10"},
			} {
				args = append([]string{"-v", "error", "-y"}, args...)
				args = append(args, filepath.Join(files, file))
				if out, err := exec.Command("ffmpeg", args...).CombinedOutput(); err != nil {
					t.Skipf("ffmpeg cannot make a test clip: %v: %s", err, out)
				}
			}
			bin.env = append(bin.env, "POLYMUX_NO_MDNS=1",
				"POLYMUX_LLAMA="+llama, "POLYMUX_EMBED_MMPROJ="+filepath.Join(files, "projector.gguf"),
				"POLYMUX_REAL_LLAMA_PROXY=1", "POLYMUX_REAL_LLAMA_URL="+upstream, "POLYMUX_REAL_LLAMA_LOG="+logFile,
				"POLYMUX_REAL_LLAMA_PREWARM="+string(prewarm))

			recall := make([]string, 2)
			steps := []Step{
				Fixed(nil, TextReply("Orchard here.")),
				Fixed(func(req *ChatRequest) error {
					if !strings.Contains(string(req.Tools), "semantic") {
						return fmt.Errorf("recall_history was offered without semantic although a local embedder runs")
					}
					return nil
				}, ToolReply("h1", "recall_history", map[string]any{"query": "zzavocado", "semantic": true})),
				Fixed(func(req *ChatRequest) error {
					recall[0] = generated.ReplaceAllString(toolText(toolContent(req, "h1")), "$1ID")
					return nil
				}, ToolReply("h2", "recall_history", map[string]any{"query": "zzavocado"})),
				Fixed(func(req *ChatRequest) error {
					recall[1] = generated.ReplaceAllString(toolText(toolContent(req, "h2")), "$1ID")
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
				{"zz2", "zzblue picture", "blue.png", "image/png"},
				{"zz3", "zzvoice note", "voice.wav", "audio/wav"},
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
			waitRows(t, db, `SELECT count(*) FROM media_vectors WHERE message_id LIKE 'zz%'`, len(seeds), 15*time.Minute)

			resp = serveRequest(t, client, "POST", process.url+"/threads/"+bot.ID+"/messages", owner, `{"id":"recall","text":"Find the avocado note."}`, 202)
			resp.Body.Close()
			awaitJob(t, db, "recall")
			if fails := emulator.Failures(); len(fails) > 0 {
				t.Fatalf("recall turn: %s", strings.Join(fails, " | "))
			}

			got := outcome{statuses: map[string]int{}, vectors: map[string][]float32{}, recall: recall}
			rows, err := db.Query(`SELECT message_id,model,embedding FROM media_vectors WHERE message_id LIKE 'zz%' ORDER BY message_id`)
			if err != nil {
				t.Fatal(err)
			}
			for rows.Next() {
				var id, model string
				var blob []byte
				if err := rows.Scan(&id, &model, &blob); err != nil {
					t.Fatal(err)
				}
				got.vectors[id+"|"+model] = floatsOf(blob)
			}
			rows.Close()
			raw, _ := os.ReadFile(logFile)
			for _, line := range strings.Split(strings.TrimSpace(string(raw)), "\n") {
				if line != "" {
					got.requests = append(got.requests, line)
					if strings.Contains(line, `"multimodal_data"`) && !strings.Contains(line, "png:(0,0)-(16,16)") {
						got.media = true
					}
				}
			}
			// The model-identification probe is sent again on every indexer tick until it
			// answers, and a CPU-only upstream needs longer than the 10 second deadline both
			// servers give it, so only its presence is compared, not its count.
			identified := false
			got.requests = slices.DeleteFunc(got.requests, func(line string) bool {
				if strings.Contains(line, "Polymux search index") {
					identified = true
					return true
				}
				return false
			})
			if !identified {
				t.Errorf("%s never sent its model-identification request", bin.runtime)
			}
			slices.Sort(got.requests)
			answers, _ := os.ReadFile(logFile + ".vectors")
			for _, line := range strings.Split(strings.TrimSpace(string(answers)), "\n") {
				var entry struct {
					Request string
					Status  int
					Error   string
				}
				if json.Unmarshal([]byte(line), &entry) == nil {
					kind := "text"
					if strings.Contains(entry.Request, `"multimodal_data"`) {
						kind = "media"
					}
					got.statuses[fmt.Sprintf("%s:%d", kind, entry.Status)]++
					if entry.Status != 200 && entry.Error != "" {
						t.Logf("upstream refused a %s request: %s", kind, entry.Error)
					}
				}
			}
			if !got.media {
				t.Errorf("%s: media embedding is off: the probe failed or no media request followed it", bin.runtime)
			}
			if got.statuses["media:200"] == 0 {
				t.Errorf("%s: the real server answered no media request with HTTP 200: %v", bin.runtime, got.statuses)
			}
			red, blue := got.vectors["zz1|"+modelOf(got.vectors, "zz1")], got.vectors["zz2|"+modelOf(got.vectors, "zz2")]
			if between, _ := cosineOf(red, blue); len(red) == 0 || between > 0.99 {
				t.Errorf("%s: the red and blue picture vectors are not distinct (cosine %.4f)", bin.runtime, between)
			} else {
				t.Logf("%s: red vs blue picture cosine %.4f (media embedding is enabled)", bin.runtime, between)
			}
			t.Logf("%s: %d requests, upstream answers %v, media enabled after the probe: %v", bin.runtime, len(got.requests), got.statuses, got.media)
			t.Logf("%s: semantic recall: %s", bin.runtime, preview(recall[0], 400))
			t.Logf("%s: keyword recall: %s", bin.runtime, preview(recall[1], 400))
			if reference == nil {
				reference = &got
				return
			}
			if !slices.Equal(got.requests, reference.requests) {
				t.Errorf("embedding requests differ:\nGo   %s\nRust %s", preview(strings.Join(reference.requests, "\n"), 4000), preview(strings.Join(got.requests, "\n"), 4000))
			}
			if got.media != reference.media {
				t.Errorf("media probe verdict differs: Go %v, Rust %v", reference.media, got.media)
			}
			if fmt.Sprint(got.statuses) != fmt.Sprint(reference.statuses) {
				t.Errorf("upstream answers differ: Go %v, Rust %v", reference.statuses, got.statuses)
			}
			if len(got.vectors) != len(reference.vectors) {
				t.Errorf("stored vectors differ in count: Go %d, Rust %d", len(reference.vectors), len(got.vectors))
			}
			for key, want := range reference.vectors {
				have, ok := got.vectors[key]
				if !ok {
					t.Errorf("Rust stored no vector for %s", key)
					continue
				}
				cosine, worst := cosineOf(want, have)
				t.Logf("%s: Go vs Rust cosine %.8f, max abs diff %.3g, identical %v", key, cosine, worst, slices.Equal(want, have))
				if cosine < 0.9999 {
					t.Errorf("stored vector for %s differs: cosine %.6f, max abs diff %.3g", key, cosine, worst)
				}
			}
			if !slices.Equal(got.recall, reference.recall) {
				t.Errorf("recall_history differs:\nGo   %q\nRust %q", reference.recall, got.recall)
			}
		}) {
			return
		}
	}
}
