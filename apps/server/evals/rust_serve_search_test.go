//go:build unix

package evals

import (
	"database/sql"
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

// TestRustServeSearch drives the search index worker and both search routes.
// Agents, chats, messages and attachments are seeded over SQL so the corpus
// starts pending; the worker must index the finished messages, extract the
// text attachment, fail the phantom attachment and park the streaming one.
// The steps then compare the global search page, its type and thread scopes,
// the thread search page and the X-Polymux-Search mode, and the worker dumps
// the corpus tables so the resulting index is compared too.
func TestRustServeSearch(t *testing.T) {
	goBin, rustBin, worker := os.Getenv("POLYMUX_GO_SERVER"), os.Getenv("POLYMUX_RUST_SERVER"), os.Getenv("POLYMUX_OCTET_HOST")
	if goBin == "" || rustBin == "" || worker == "" {
		t.Skip("set POLYMUX_GO_SERVER, POLYMUX_RUST_SERVER, and POLYMUX_OCTET_HOST")
	}
	var reference []any
	var referenceDump string
	for _, bin := range []serveBinary{
		{file: absoluteOctetPath(t, goBin), runtime: "PiG", flags: []string{"--device-listen", "127.0.0.1:0", "--public-listen", "127.0.0.1:0"}},
		{file: absoluteOctetPath(t, rustBin), runtime: "Octet", flags: []string{"--octet-worker", absoluteOctetPath(t, worker), "--octet-agent", agentID, "--device-listen", "127.0.0.1:0", "--public-listen", "127.0.0.1:0"}},
	} {
		if !t.Run(bin.runtime, func(t *testing.T) {
			home := absoluteOctetPath(t, t.TempDir())
			data := filepath.Join(home, "data")
			seedServeAgent(t, data)
			notes := filepath.Join(data, "search-notes.txt")
			if err := os.WriteFile(notes, []byte("lighthouse journal entry"), 0600); err != nil {
				t.Fatal(err)
			}
			bin.env = append(bin.env, "POLYMUX_MODEL_URL=http://127.0.0.1:1", "POLYMUX_MODEL="+evalModel, "POLYMUX_MODEL_KEY="+evalKey)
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

			// An agent with HTML-sensitive characters, a group chat it
			// belongs to, its own main chat, and messages the index worker
			// must sort out: plain text, a ready image, an extracted PDF, a
			// phantom attachment, a pending text file and a streaming draft.
			seeds := []string{
				`INSERT INTO agents(id,data) VALUES('buddy','{"id":"buddy","name":"Buddy & Co","role":"Sidekick <helper>","model":"m","active":false}')`,
				`INSERT INTO threads(id,agent_id,title,last_seq) VALUES('crew','assistant','Crew work',1)`,
				`INSERT INTO threads(id,agent_id) VALUES('buddy','buddy')`,
				`INSERT INTO thread_members(thread_id,agent_id,position) VALUES('crew','assistant',0),('crew','buddy',1),('buddy','buddy',0)`,
				`INSERT INTO attachments(id,data,path) VALUES('att1','{"id":"att1","kind":"image","name":"salad.png","mimeType":"image/png","size":10,"url":"/media/att1","indexingState":"ready"}','/tmp/att1.png')`,
				`INSERT INTO attachments(id,data,path) VALUES('att2','{"id":"att2","kind":"file","name":"report.pdf","mimeType":"application/pdf","size":20,"url":"/media/att2","extractedText":"quarterly numbers inside","indexingState":"ready"}','/tmp/att2.pdf')`,
				`INSERT INTO attachments(id,data,path) VALUES('att3','{"id":"att3","kind":"file","name":"notes.txt","mimeType":"text/plain","size":25,"url":"/media/att3","indexingState":"pending"}','` + filepath.ToSlash(notes) + `')`,
				`INSERT INTO messages(id,thread_id,seq,role,status,data) VALUES('m1','assistant',1,'user','done','{"id":"m1","threadID":"assistant","role":"user","parts":[{"kind":"text","text":"green avocado smoothie recipe"}],"createdAt":"2026-12-01T00:00:00Z","status":"done","seq":1}')`,
				`INSERT INTO messages(id,thread_id,seq,role,status,data) VALUES('m2','assistant',2,'user','done','{"id":"m2","threadID":"assistant","role":"user","parts":[{"kind":"text","text":"garden salad bowl photo","attachment":{"id":"att1","kind":"image","name":"salad.png","mimeType":"image/png","size":10,"url":"/media/att1","indexingState":"ready"}}],"createdAt":"2026-12-01T00:00:01Z","status":"done","seq":2}')`,
				`INSERT INTO messages(id,thread_id,seq,role,status,data) VALUES('m3','assistant',3,'user','done','{"id":"m3","threadID":"assistant","role":"user","parts":[{"kind":"text","text":"the quarterly numbers","attachment":{"id":"att2","kind":"file","name":"report.pdf","mimeType":"application/pdf","size":20,"url":"/media/att2","extractedText":"quarterly numbers inside","indexingState":"ready"}}],"createdAt":"2026-12-01T00:00:02Z","status":"done","seq":3}')`,
				`INSERT INTO messages(id,thread_id,seq,role,status,data) VALUES('m4','assistant',4,'user','done','{"id":"m4","threadID":"assistant","role":"user","parts":[{"kind":"text","text":"phantom attachment case","attachment":{"id":"gone","kind":"file","name":"gone.txt","mimeType":"text/plain","size":0,"url":"","indexingState":"pending"}}],"createdAt":"2026-12-01T00:00:03Z","status":"done","seq":4}')`,
				`INSERT INTO messages(id,thread_id,seq,role,status,data) VALUES('m5','assistant',5,'assistant','streaming','{"id":"m5","threadID":"assistant","role":"assistant","parts":[{"kind":"text","text":"unfinished draft words"}],"createdAt":"2026-12-01T00:00:04Z","status":"streaming","seq":5}')`,
				`INSERT INTO messages(id,thread_id,seq,role,status,data) VALUES('m6','assistant',6,'user','done','{"id":"m6","threadID":"assistant","role":"user","parts":[{"kind":"text","text":"extracted lighthouse","attachment":{"id":"att3","kind":"file","name":"notes.txt","mimeType":"text/plain","size":25,"url":"/media/att3","indexingState":"pending"}}],"createdAt":"2026-12-01T00:00:05Z","status":"done","seq":6}')`,
				`INSERT INTO messages(id,thread_id,seq,role,status,data) VALUES('m7','crew',1,'assistant','done','{"id":"m7","threadID":"crew","role":"assistant","parts":[{"kind":"text","text":"avocado toast at the crew table"}],"createdAt":"2026-12-01T00:00:06Z","status":"done","seq":1}')`,
			}
			for _, statement := range seeds {
				if _, err := db.Exec(statement); err != nil {
					t.Fatal(err)
				}
			}

			// The worker keeps five rows: m4 fails on its missing attachment
			// and m5 never finished. The m6 extraction re-publishes the
			// message, so both servers must converge on the same five.
			deadline := time.Now().Add(20 * time.Second)
			for {
				var count int
				if err := db.QueryRow(`SELECT count(*) FROM messages_fts`).Scan(&count); err != nil {
					t.Fatal(err)
				}
				if count == 5 {
					break
				}
				if time.Now().After(deadline) {
					t.Fatalf("the index worker never finished: %d of 5 rows", count)
				}
				time.Sleep(100 * time.Millisecond)
			}

			// search compares the page and its X-Polymux-Search mode.
			search := func(label, path string, want int) {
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
				script.steps = append(script.steps, map[string]any{
					"label": label, "method": "GET", "path": path,
					"mode": resp.Header.Get("X-Polymux-Search"), "value": value,
				})
			}

			search("search-bad-type", "/search?q=hello&type=nope", 400)
			search("search-long", "/search?q="+strings.Repeat("a", 2049), 400)
			search("search-all", "/search", 200)
			search("search-trim", "/search?q=%20%20", 200)
			search("search-bots", "/search?type=bots", 200)
			search("search-conversations", "/search?type=conversations", 200)
			search("search-buddy", "/search?q=buddy", 200)
			search("search-crew", "/search?q=crew", 200)
			search("search-avocado", "/search?q=avocado", 200)
			search("search-avocado-upper", "/search?q=%20AVOCADO%20", 200)
			search("search-salad", "/search?q=salad", 200)
			search("search-media", "/search?q=salad&type=media", 200)
			search("search-numbers", "/search?q=numbers", 200)
			search("search-files", "/search?q=numbers&type=files", 200)
			search("search-messages", "/search?q=salad&type=messages", 200)
			search("search-journal", "/search?q=journal", 200)
			search("search-phantom", "/search?q=phantom", 200)
			search("search-draft", "/search?q=unfinished", 200)
			search("search-thread-crew", "/search?thread=crew&q=avocado", 200)
			search("threadsearch-avocado", "/threads/assistant/search?q=avocado", 200)
			search("threadsearch-toast", "/threads/assistant/search?q=toast", 200)
			search("threadsearch-empty", "/threads/assistant/search", 200)
			search("threadsearch-long", "/threads/assistant/search?q="+strings.Repeat("a", 2049), 400)
			search("threadsearch-crew", "/threads/crew/search?q=avocado", 200)
			search("threadsearch-ghost", "/threads/ghost/search?q=x", 404)
			script.call("search-options", "OPTIONS", "/search", `{}`, 405)

			var dump strings.Builder
			sections := map[string]string{
				"corpus":  `SELECT 'fts:'||message_id||'|'||thread_id||'|'||body FROM messages_fts UNION ALL SELECT 'media:'||message_id||'|'||text FROM media_index ORDER BY 1`,
				"rows":    `SELECT id||'|'||seq||'|'||status||'|'||indexing_state FROM messages ORDER BY id`,
				"events":  `SELECT thread_id||'|'||seq||'|'||json_extract(data,'$.type')||'|'||COALESCE(json_extract(data,'$.messageID'),'') FROM events ORDER BY thread_id,seq`,
				"attachs": `SELECT id||'|'||json_extract(data,'$.indexingState')||'|'||COALESCE(json_extract(data,'$.extractedText'),'') FROM attachments ORDER BY id`,
			}
			for _, name := range []string{"attachs", "corpus", "events", "rows"} {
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

			if reference == nil {
				reference = script.steps
				referenceDump = dump.String()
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
			t.Logf("%d search steps and the index tables matched the Go server", len(script.steps))
		}) {
			return
		}
	}
}
