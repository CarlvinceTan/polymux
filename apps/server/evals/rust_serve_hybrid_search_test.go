//go:build unix

package evals

import (
	"database/sql"
	"encoding/json"
	"io"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"reflect"
	"slices"
	"sort"
	"strings"
	"sync"
	"testing"
	"time"
)

// TestRustServeHybridSearch drives the embedding and extraction runtime.
// Both servers start with POLYMUX_EMBED_URL pointing at one loopback
// /v1/embeddings stub and POLYMUX_EXTRACTOR at a script, so the index worker
// must store message and entity vectors, the extractor must produce the stored
// text, and both search routes must answer the same hybrid page. The stub's
// vectors make one message reachable only by its vector, so a lexical-only
// answer is visible. The requests each server sent to the endpoint are compared
// too, which pins the task prefixes, the model, the dimensions and the exact
// document text.
func TestRustServeHybridSearch(t *testing.T) {
	goBin, rustBin, worker := os.Getenv("POLYMUX_GO_SERVER"), os.Getenv("POLYMUX_RUST_SERVER"), os.Getenv("POLYMUX_OCTET_HOST")
	if goBin == "" || rustBin == "" || worker == "" {
		t.Skip("set POLYMUX_GO_SERVER, POLYMUX_RUST_SERVER, and POLYMUX_OCTET_HOST")
	}
	stub := newEmbedStub()
	endpoint := httptest.NewServer(stub)
	defer endpoint.Close()
	var reference []any
	var referenceDump string
	var referenceRequests []string
	for _, bin := range []serveBinary{
		{file: absoluteOctetPath(t, goBin), runtime: "PiG", flags: []string{"--device-listen", "127.0.0.1:0", "--public-listen", "127.0.0.1:0"}},
		{file: absoluteOctetPath(t, rustBin), runtime: "Octet", flags: []string{"--octet-worker", absoluteOctetPath(t, worker), "--octet-agent", agentID, "--device-listen", "127.0.0.1:0", "--public-listen", "127.0.0.1:0"}},
	} {
		if !t.Run(bin.runtime, func(t *testing.T) {
			home := absoluteOctetPath(t, t.TempDir())
			data := filepath.Join(home, "data")
			seedServeAgent(t, data)
			// The extractor reads only the mime type, so the two runs' different
			// temporary paths cannot reach the compared rows.
			tool := filepath.Join(home, "media-text")
			if err := os.WriteFile(tool, []byte("#!/bin/sh\nprintf '{\"text\":\"extract %s\"}' \"$2\"\n"), 0700); err != nil {
				t.Fatal(err)
			}
			notes := filepath.Join(data, "search-notes.txt")
			if err := os.WriteFile(notes, []byte("lighthouse journal entry"), 0600); err != nil {
				t.Fatal(err)
			}
			report := filepath.Join(data, "quarterly.pdf")
			if err := os.WriteFile(report, []byte("%PDF-1.4 quarterly"), 0600); err != nil {
				t.Fatal(err)
			}
			bin.env = append(bin.env,
				"POLYMUX_MODEL_URL=http://127.0.0.1:1", "POLYMUX_MODEL="+evalModel, "POLYMUX_MODEL_KEY="+evalKey,
				"POLYMUX_EMBED_URL="+endpoint.URL+"/v1/embeddings", "POLYMUX_EXTRACTOR="+tool)
			stub.reset()
			process := startServe(t, bin, home, data)
			defer process.stop(t)
			client := &http.Client{Timeout: 8 * time.Second}
			defer client.CloseIdleConnections()
			script := &sidebarScript{t: t, client: client, url: process.url, owner: serveOwner(t, data), ids: map[string]string{}}

			db, err := sql.Open("sqlite3", filepath.Join(data, "polymux.db")+"?_busy_timeout=5000")
			if err != nil {
				t.Fatal(err)
			}
			defer db.Close()

			seeds := []string{
				`INSERT INTO agents(id,data) VALUES('buddy','{"id":"buddy","name":"Buddy & Co","role":"Sidekick <helper>","model":"m","active":false}')`,
				`INSERT INTO threads(id,agent_id,title,last_seq) VALUES('crew','assistant','Crew work',1)`,
				`INSERT INTO threads(id,agent_id) VALUES('buddy','buddy')`,
				`INSERT INTO thread_members(thread_id,agent_id,position) VALUES('crew','assistant',0),('crew','buddy',1),('buddy','buddy',0)`,
				`INSERT INTO attachments(id,data,path) VALUES('att1','{"id":"att1","kind":"image","name":"salad.png","mimeType":"image/png","size":10,"url":"/media/att1","indexingState":"ready"}','/tmp/att1.png')`,
				`INSERT INTO attachments(id,data,path) VALUES('att2','{"id":"att2","kind":"file","name":"report.pdf","mimeType":"application/pdf","size":20,"url":"/media/att2","extractedText":"quarterly numbers inside","indexingState":"ready"}','/tmp/att2.pdf')`,
				`INSERT INTO attachments(id,data,path) VALUES('att3','{"id":"att3","kind":"file","name":"notes.txt","mimeType":"text/plain","size":25,"url":"/media/att3","indexingState":"pending"}','` + filepath.ToSlash(notes) + `')`,
				`INSERT INTO attachments(id,data,path) VALUES('att4','{"id":"att4","kind":"file","name":"quarterly.pdf","mimeType":"application/pdf","size":20,"url":"/media/att4","indexingState":"pending"}','` + filepath.ToSlash(report) + `')`,
				`INSERT INTO messages(id,thread_id,seq,role,status,data) VALUES('m1','assistant',1,'user','done','{"id":"m1","threadID":"assistant","role":"user","parts":[{"kind":"text","text":"green avocado smoothie recipe"}],"createdAt":"2026-12-01T00:00:00Z","status":"done","seq":1}')`,
				`INSERT INTO messages(id,thread_id,seq,role,status,data) VALUES('m2','assistant',2,'user','done','{"id":"m2","threadID":"assistant","role":"user","parts":[{"kind":"text","text":"garden salad bowl photo","attachment":{"id":"att1","kind":"image","name":"salad.png","mimeType":"image/png","size":10,"url":"/media/att1","indexingState":"ready"}}],"createdAt":"2026-12-01T00:00:01Z","status":"done","seq":2}')`,
				`INSERT INTO messages(id,thread_id,seq,role,status,data) VALUES('m3','assistant',3,'user','done','{"id":"m3","threadID":"assistant","role":"user","parts":[{"kind":"text","text":"the quarterly numbers","attachment":{"id":"att2","kind":"file","name":"report.pdf","mimeType":"application/pdf","size":20,"url":"/media/att2","extractedText":"quarterly numbers inside","indexingState":"ready"}}],"createdAt":"2026-12-01T00:00:02Z","status":"done","seq":3}')`,
				`INSERT INTO messages(id,thread_id,seq,role,status,data) VALUES('m4','assistant',4,'user','done','{"id":"m4","threadID":"assistant","role":"user","parts":[{"kind":"text","text":"phantom attachment case","attachment":{"id":"gone","kind":"file","name":"gone.txt","mimeType":"text/plain","size":0,"url":"","indexingState":"pending"}}],"createdAt":"2026-12-01T00:00:03Z","status":"done","seq":4}')`,
				`INSERT INTO messages(id,thread_id,seq,role,status,data) VALUES('m5','assistant',5,'assistant','streaming','{"id":"m5","threadID":"assistant","role":"assistant","parts":[{"kind":"text","text":"unfinished draft words"}],"createdAt":"2026-12-01T00:00:04Z","status":"streaming","seq":5}')`,
				`INSERT INTO messages(id,thread_id,seq,role,status,data) VALUES('m6','assistant',6,'user','done','{"id":"m6","threadID":"assistant","role":"user","parts":[{"kind":"text","text":"extracted lighthouse","attachment":{"id":"att3","kind":"file","name":"notes.txt","mimeType":"text/plain","size":25,"url":"/media/att3","indexingState":"pending"}}],"createdAt":"2026-12-01T00:00:05Z","status":"done","seq":6}')`,
				`INSERT INTO messages(id,thread_id,seq,role,status,data) VALUES('m7','crew',1,'assistant','done','{"id":"m7","threadID":"crew","role":"assistant","parts":[{"kind":"text","text":"avocado toast at the crew table"}],"createdAt":"2026-12-01T00:00:06Z","status":"done","seq":1}')`,
				`INSERT INTO messages(id,thread_id,seq,role,status,data) VALUES('m8','assistant',7,'user','done','{"id":"m8","threadID":"assistant","role":"user","parts":[{"kind":"text","text":"see the attached report","attachment":{"id":"att4","kind":"file","name":"quarterly.pdf","mimeType":"application/pdf","size":20,"url":"/media/att4","indexingState":"pending"}}],"createdAt":"2026-12-01T00:00:07Z","status":"done","seq":7}')`,
				`INSERT INTO messages(id,thread_id,seq,role,status,data) VALUES('m9','assistant',8,'user','done','{"id":"m9","threadID":"assistant","role":"user","parts":[{"kind":"text","text":"guacamole on toast"}],"createdAt":"2026-12-01T00:00:08Z","status":"done","seq":8}')`,
			}
			for _, statement := range seeds {
				if _, err := db.Exec(statement); err != nil {
					t.Fatal(err)
				}
			}

			// Seven messages finish; m4 fails on its missing attachment and m5
			// never finished. Every chat and bot gets an entity vector, though the
			// count is not fixed: a chat created and dropped mid-pass leaves its
			// own row, so that table only has to settle.
			waitIndexed(t, db, `SELECT count(*) FROM media_vectors`, 7)
			waitSettled(t, db, `SELECT count(*) FROM search_entities`)

			search := func(label, path string, want int) any {
				t.Helper()
				request, err := http.NewRequestWithContext(t.Context(), "GET", process.url+path, nil)
				if err != nil {
					t.Fatal(err)
				}
				request.Header.Set("Authorization", "Bearer "+script.owner)
				resp, err := client.Do(request)
				if err != nil {
					t.Fatal(err)
				}
				defer resp.Body.Close()
				page, err := io.ReadAll(resp.Body)
				if err != nil {
					t.Fatal(err)
				}
				if resp.StatusCode != want {
					t.Fatalf("%s replied HTTP %d, want %d: %s", label, resp.StatusCode, want, page)
				}
				var value any
				if len(page) > 0 {
					if err := json.Unmarshal(page, &value); err != nil {
						value = strings.TrimSpace(string(page))
					}
				}
				// Two hits with the same score are unordered in both
				// engines, so compare a canonical order instead of the
				// order the tie happened to land in.
				settleTies(value)
				step := map[string]any{
					"label": label, "method": "GET", "path": path,
					"mode": resp.Header.Get("X-Polymux-Search"), "value": value,
				}
				script.steps = append(script.steps, step)
				return value
			}

			// The stub's vectors put m9 next to an avocado query although only
			// its vector mentions guacamole, so hybrid search must reach it.
			semantic := search("search-avocado", "/search?q=avocado", 200)
			if !strings.Contains(render(t, semantic), `"message/m9"`) {
				t.Fatalf("hybrid search dropped the vector-only message: %v", semantic)
			}
			search("search-avocado-upper", "/search?q=%20AVOCADO%20", 200)
			search("search-guacamole", "/search?q=guacamole", 200)
			search("search-lighthouse", "/search?q=lighthouse", 200)
			search("search-report", "/search?q=report", 200)
			search("search-salad", "/search?q=salad", 200)
			search("search-salad-media", "/search?q=salad&type=media", 200)
			search("search-report-files", "/search?q=report&type=files", 200)
			search("search-bots", "/search?q=buddy&type=bots", 200)
			search("search-crew", "/search?q=crew&thread=crew", 200)
			search("search-all", "/search", 200)
			search("threadsearch-avocado", "/threads/assistant/search?q=avocado", 200)
			search("threadsearch-toast", "/threads/assistant/search?q=toast", 200)
			search("threadsearch-empty", "/threads/assistant/search", 200)
			// A query reaches the endpoint once per page; an empty global page never
			// does, and an empty thread page answers before it sets the mode.
			assertMode(t, script.steps, "search-avocado", "hybrid")
			assertMode(t, script.steps, "search-avocado-upper", "hybrid")
			assertMode(t, script.steps, "threadsearch-avocado", "hybrid")
			assertMode(t, script.steps, "search-all", "lexical")
			assertMode(t, script.steps, "threadsearch-empty", "")

			var dump strings.Builder
			sections := map[string]string{
				"corpus":  `SELECT 'fts:'||message_id||'|'||thread_id||'|'||body FROM messages_fts UNION ALL SELECT 'media:'||message_id||'|'||text FROM media_index ORDER BY 1`,
				"rows":    `SELECT id||'|'||seq||'|'||status||'|'||indexing_state FROM messages ORDER BY id`,
				"attachs": `SELECT id||'|'||json_extract(data,'$.indexingState')||'|'||COALESCE(json_extract(data,'$.extractedText'),'') FROM attachments ORDER BY id`,
				"vectors": `SELECT message_id||'|'||model||'|'||length(embedding)||'|'||hex(substr(embedding,1,24)) FROM media_vectors ORDER BY message_id`,
				// Only live chats are compared: a row left behind by a chat the
				// server removed is filtered out by both search routes, so no request
				// can observe it. A bot with no name is skipped too: Go's
				// indexer writes a transient `bot/` row for one while a bot is
				// still being named, and neither search route can return it.
				"entities": `SELECT e.id||'|'||e.thread_id||'|'||e.body||'|'||e.model||'|'||length(e.embedding)||'|'||hex(substr(e.embedding,1,24)) FROM search_entities e JOIN threads t ON t.id=e.thread_id WHERE e.id NOT IN ('bot/','conversation/') ORDER BY e.id`,
			}
			for _, name := range []string{"attachs", "corpus", "entities", "rows", "vectors"} {
				rows, err := db.Query(sections[name])
				if err != nil {
					t.Fatal(err)
				}
				dump.WriteString(name + "\n")
				for rows.Next() {
					var line string
					if err := rows.Scan(&line); err != nil {
						t.Fatal(err)
					}
					dump.WriteString(line + "\n")
				}
				if err := rows.Err(); err != nil {
					t.Fatal(err)
				}
				rows.Close()
			}
			requests := stub.requests()

			if reference == nil {
				reference = script.steps
				referenceDump = dump.String()
				referenceRequests = requests
				return
			}
			if !reflect.DeepEqual(script.steps, reference) {
				for i := range max(len(script.steps), len(reference)) {
					var got, want any
					if i < len(script.steps) {
						got = script.steps[i]
					}
					if i < len(reference) {
						want = reference[i]
					}
					if !reflect.DeepEqual(got, want) {
						t.Fatalf("step %d differs:\nGo   %+v\nRust %+v", i, want, got)
					}
				}
			}
			if dump.String() != referenceDump {
				t.Fatalf("index dumps differ:\nGo   %s\nRust %s", referenceDump, dump.String())
			}
			if !slices.Equal(requests, referenceRequests) {
				t.Fatalf("embedding requests differ:\nGo   %s\nRust %s", referenceRequests, requests)
			}
			t.Logf("%d hybrid search steps, the index tables and %d embedding requests matched the Go server",
				len(script.steps), len(requests))
		}) {
			return
		}
	}
}

// assertMode checks the X-Polymux-Search mode one recorded step reported.
// settleTies orders hits with equal scores by id. Reciprocal-rank fusion gives
// two equally close rows adjacent ranks, and which one wins is unspecified, so a
// page is only comparable once those runs are canonical.
func settleTies(page any) {
	body, ok := page.(map[string]any)
	if !ok {
		return
	}
	hits, ok := body["hits"].([]any)
	if !ok {
		return
	}
	score := func(hit any) float64 {
		entry, ok := hit.(map[string]any)
		if !ok {
			return 0
		}
		number, _ := entry["score"].(float64)
		return number
	}
	id := func(hit any) string {
		entry, ok := hit.(map[string]any)
		if !ok {
			return ""
		}
		name, _ := entry["id"].(string)
		return name
	}
	for start := 0; start < len(hits); {
		end := start + 1
		for end < len(hits) && score(hits[end]) == score(hits[start]) {
			end++
		}
		run := hits[start:end]
		sort.SliceStable(run, func(a, b int) bool { return id(run[a]) < id(run[b]) })
		start = end
	}
}

func assertMode(t *testing.T, steps []any, label, want string) {
	t.Helper()
	for _, step := range steps {
		recorded, ok := step.(map[string]any)
		if !ok || recorded["label"] != label {
			continue
		}
		if recorded["mode"] != want {
			t.Fatalf("%s reported search mode %v, want %s", label, recorded["mode"], want)
		}
		return
	}
	t.Fatalf("%s was never requested", label)
}

// render encodes one search page so a test can look for one entry.
func render(t *testing.T, page any) string {
	t.Helper()
	encoded, err := json.Marshal(page)
	if err != nil {
		t.Fatal(err)
	}
	return string(encoded)
}

// waitSettled blocks until a counting query stops changing, so a pass that is
// still writing cannot be compared.
func waitSettled(t *testing.T, db *sql.DB, query string) {
	t.Helper()
	deadline := time.Now().Add(60 * time.Second)
	last := -1
	for {
		var count int
		if err := db.QueryRow(query).Scan(&count); err != nil {
			t.Fatal(err)
		}
		if count > 0 && count == last {
			return
		}
		if time.Now().After(deadline) {
			t.Fatalf("never settled at %d rows (%s)", count, query)
		}
		last = count
		// The indexer works in one-second passes, so a count that looks
		// unchanged for less than a pass can still be mid-pass: sample
		// slower than the tick so two equal counts mean it finished.
		time.Sleep(1200 * time.Millisecond)
	}
}

// render encodes one search page so a test can look for one entry.
// waitIndexed blocks until a counting query reaches want.
func waitIndexed(t *testing.T, db *sql.DB, query string, want int) {
	t.Helper()
	// Generous, because the pass returns as soon as the rows land.
	deadline := time.Now().Add(60 * time.Second)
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
		time.Sleep(100 * time.Millisecond)
	}
}

// embedStub answers /v1/embeddings with a vector chosen by keyword, so text
// alone decides the ranking and both servers can be compared.
type embedStub struct {
	mu   sync.Mutex
	seen []string
}

func newEmbedStub() *embedStub { return &embedStub{} }

func (s *embedStub) reset() {
	s.mu.Lock()
	defer s.mu.Unlock()
	s.seen = nil
}

// requests reports the sorted canonical payloads this run sent.
func (s *embedStub) requests() []string {
	s.mu.Lock()
	defer s.mu.Unlock()
	out := slices.Clone(s.seen)
	slices.Sort(out)
	return out
}

func (s *embedStub) ServeHTTP(w http.ResponseWriter, r *http.Request) {
	if r.URL.Path != "/v1/embeddings" || r.Method != http.MethodPost {
		http.Error(w, "unexpected request", http.StatusNotFound)
		return
	}
	var body map[string]any
	if err := json.NewDecoder(io.LimitReader(r.Body, 4<<20)).Decode(&body); err != nil {
		http.Error(w, err.Error(), http.StatusBadRequest)
		return
	}
	encoded, err := json.Marshal(body)
	if err != nil {
		http.Error(w, err.Error(), http.StatusBadRequest)
		return
	}
	s.mu.Lock()
	s.seen = append(s.seen, string(encoded))
	s.mu.Unlock()
	text, _ := body["input"].(string)
	json.NewEncoder(w).Encode(map[string]any{"embedding": stubVector(text), "model": "stub/embedding"})
}

// stubVector tags a text with the topic family it mentions. Component zero is
// always set so no embedding is empty.
func stubVector(text string) []float32 {
	families := [][]string{
		{"avocado", "guacamole", "toast"},
		{"lighthouse", "journal", "extract"},
		{"quarterly", "report", "numbers"},
		{"salad", "photo"},
	}
	text = strings.ToLower(text)
	vector := make([]float32, 768)
	vector[0] = 1
	for index, keywords := range families {
		for _, keyword := range keywords {
			if strings.Contains(text, keyword) {
				vector[1+index] = 1
				break
			}
		}
	}
	return vector
}
