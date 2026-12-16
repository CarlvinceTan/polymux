//go:build unix

package evals

import (
	"database/sql"
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"reflect"
	"strings"
	"testing"
	"time"
)

// TestRustServeMgmtOutputTools compares the management and output tools that
// Go does not defer behind tool_search: update_agent (own role and prompt),
// select_model (declared once a provider offers chat models), show_html (an
// HTML card lands as an attachment, a DB row, a message part and an artifact
// outcome) and attach_file (a workspace file copied into attachments).
//
//	go test -count=1 -v -tags sqlite_fts5 -run '^TestRustServeMgmtOutputTools$' .
func TestRustServeMgmtOutputTools(t *testing.T) {
	goBin, rustBin, worker := os.Getenv("POLYMUX_GO_SERVER"), os.Getenv("POLYMUX_RUST_SERVER"), os.Getenv("POLYMUX_OCTET_HOST")
	if goBin == "" || rustBin == "" || worker == "" {
		t.Skip("set POLYMUX_GO_SERVER, POLYMUX_RUST_SERVER, and POLYMUX_OCTET_HOST")
	}
	var reference []string
	for _, bin := range []serveBinary{
		{file: absoluteOctetPath(t, goBin), runtime: "PiG"},
		{file: absoluteOctetPath(t, rustBin), runtime: "Octet", flags: []string{"--octet-worker", absoluteOctetPath(t, worker)}},
	} {
		if !t.Run(bin.runtime, func(t *testing.T) {
			var seen []string
			answers := func(callID, want string, reply Response) Step {
				return Fixed(func(req *ChatRequest) error {
					if !hasToolResult(req, callID, want) {
						return fmt.Errorf("model request omitted result of %s (%q); got %q", callID, want, toolContent(req, callID))
					}
					return nil
				}, reply)
			}
			emulator := &Emulator{model: evalModel, key: evalKey, steps: []Step{
				// The introduction, before the turn that uses every tool.
				Fixed(nil, TextReply("Orchard here.")),
				// update_agent: the bot saves a new role and prompt.
				Fixed(nil, ToolReply("u1", "update_agent", map[string]any{
					"role":   "polymux maintainer",
					"prompt": "Keep the orchard tidy.",
				})),
				// select_model: the bot reads the models it could run on.
				answers("u1", "\"role\":\"Polymux Maintainer\"", ToolReply("m1", "select_model", map[string]any{})),
				// show_html: an interactive card lands in the bubble.
				answers("m1", "\"models\":", ToolReply("h1", "show_html", map[string]any{
					"html":  "<button id=\"go\">Go</button>",
					"title": "Orchard card",
				})),
				// attach_file: a workspace file reaches the chat.
				answers("h1", "Displayed \"Orchard card\"", ToolReply("f1", "attach_file", map[string]any{
					"path": "report.txt",
					"name": "Release report.txt",
				})),
				// attach_file sniffs a file with no extension by its leading bytes.
				answers("f1", "Attached Release report.txt", ToolReply("f2", "attach_file", map[string]any{
					"path": "snapshot",
					"name": "snapshot",
				})),
				answers("f2", "Attached snapshot", TextReply("Everything is done.")),
			}}
			provider := httptest.NewServer(http.HandlerFunc(emulator.serve))
			t.Cleanup(provider.Close)
			bin.env = append(bin.env, "POLYMUX_MODEL_URL="+provider.URL+"/v1", "POLYMUX_MODEL="+evalModel, "POLYMUX_MODEL_KEY="+evalKey)
			home := absoluteOctetPath(t, t.TempDir())
			data := filepath.Join(home, "data")
			// Seed one provider with a chat model and key so the bot runs on it
			// and select_model is declared.
			seedServeModels(t, data, evalModel)
			process := startServe(t, bin, home, data)
			client := &http.Client{Timeout: 8 * time.Second}
			defer client.CloseIdleConnections()
			owner := serveOwner(t, data)
			db, err := sql.Open("sqlite3", filepath.Join(data, "polymux.db")+"?mode=ro&_busy_timeout=5000")
			if err != nil {
				t.Fatal(err)
			}
			defer db.Close()

			call := func(label, method, path, body string, want int) []byte {
				t.Helper()
				resp := serveRequest(t, client, method, process.url+path, owner, body, want)
				defer resp.Body.Close()
				page, err := io.ReadAll(resp.Body)
				if err != nil {
					t.Fatal(err)
				}
				seen = append(seen, fmt.Sprintf("%s: %d", label, resp.StatusCode))
				return page
			}
			var bot struct{ ID string }
			if err := json.Unmarshal(call("create", "POST", "/agents", fmt.Sprintf(`{"name":"Orchard","role":"Keeper","model":%q}`, evalModel), 201), &bot); err != nil || bot.ID == "" {
				t.Fatalf("create: %v", err)
			}
			awaitServeTurn(t, db, "created:"+bot.ID, "completed", "done")
			// The workspace file the bot will attach.
			report := "The amber release is ready."
			agents := filepath.Join(data, "agents", bot.ID)
			if err := os.MkdirAll(agents, 0700); err != nil {
				t.Fatal(err)
			}
			if err := os.WriteFile(filepath.Join(agents, "report.txt"), []byte(report), 0600); err != nil {
				t.Fatal(err)
			}
			// A file with no extension, so attach_file sniffs its leading bytes.
			png := []byte("\x89PNG\x0d\x0a\x1a\x0a\x00\x00\x00\x0dIHDR")
			if err := os.WriteFile(filepath.Join(agents, "snapshot"), png, 0600); err != nil {
				t.Fatal(err)
			}

			call("mgmt", "POST", "/threads/"+bot.ID+"/messages", `{"id":"mgmt","text":"Tidy up and show me the report."}`, 202)
			awaitJob(t, db, "mgmt")
			if fails := emulator.Failures(); len(fails) > 0 {
				t.Fatalf("mgmt turn: %s", strings.Join(fails, " | "))
			}
			runID, reply, outcome, summary := awaitRun(db, "mgmt")
			seen = append(seen, fmt.Sprintf("turn: %s %s %s %q", reply, outcome, summary, masked(reportContext(t, db, runID))))

			// update_agent patched the stored profile and definition.
			var profile, definition string
			if err := db.QueryRow(`SELECT data FROM agents WHERE id=?`, bot.ID).Scan(&profile); err != nil {
				t.Fatal(err)
			}
			if err := db.QueryRow(`SELECT data FROM agent_definitions WHERE agent_id=?`, bot.ID).Scan(&definition); err != nil {
				t.Fatal(err)
			}
			seen = append(seen, "profile role: "+fieldValue(profile, "role"))
			seen = append(seen, "definition role: "+fieldValue(definition, "role"))
			seen = append(seen, "definition prompt: "+fieldValue(definition, "prompt"))
			seen = append(seen, "definition delegation: "+fieldValue(definition, "delegationDisabled"))

			// show_html and attach_file published attachments and message parts.
			recordAttachments(t, db, data, bot.ID, &seen)
			if err := emulator.Done(); err != nil {
				t.Fatalf("%v\nseen:\n%s", err, strings.Join(seen, "\n"))
			}
			if outcome != "artifact" {
				t.Fatalf("show_html turn outcome = %q, want artifact", outcome)
			}
			// The profile, card and file rows landed: one HTML, one plain file.
			var kinds []string
			rows, err := db.Query(`SELECT json_extract(data,'$.kind') FROM attachments a
				WHERE EXISTS(SELECT 1 FROM messages m, json_each(m.data,'$.parts') p
					WHERE m.thread_id=? AND json_extract(p.value,'$.attachment.id')=a.id) ORDER BY 1`, bot.ID)
			if err != nil {
				t.Fatal(err)
			}
			for rows.Next() {
				var kind string
				if err := rows.Scan(&kind); err != nil {
					t.Fatal(err)
				}
				kinds = append(kinds, kind)
			}
			rows.Close()
			if !reflect.DeepEqual(kinds, []string{"file", "html", "image"}) {
				t.Fatalf("attachments = %v, want [file html image]", kinds)
			}
			if _, err := os.Stat(filepath.Join(data, "attachments")); err != nil {
				t.Fatal(err)
			}
			if outcome != "artifact" {
				t.Fatalf("show_html turn outcome = %q, want artifact", outcome)
			}

			process.stop(t)
			if reference == nil {
				reference = seen
			} else if !reflect.DeepEqual(seen, reference) {
				for i := range min(len(seen), len(reference)) {
					if seen[i] != reference[i] {
						t.Errorf("Rust = %q\nGo = %q", seen[i], reference[i])
					}
				}
				t.Fatalf("recorded %d vs %d", len(seen), len(reference))
			}
		}) {
			return
		}
	}
}

// seedServeModels writes settings with one enabled provider and chat model, so
// the turn declares select_model.
func seedServeModels(t *testing.T, data, model string) {
	t.Helper()
	if err := os.MkdirAll(data, 0700); err != nil {
		t.Fatal(err)
	}
	// The bot stays Not set so it runs on the loopback fallback endpoint; an
	// enabled chat model only makes select_model part of the turn. No default
	// provider or model is set, which would pin the bot to a provider key.
	seed := fmt.Sprintf(`{"settings":{"revision":12,"appearance":"dark","liveProvider":"gemini","liveModel":"gemini-3.8-live","liveVoice":"Aoede","voicePrompt":"Disposable voice prompt.","defaultReasoning":"off"},"providers":[
		{"id":"models","type":"custom","name":"Models","baseURL":"http://127.0.0.1:1/v1/","enabled":true,"order":0,
		 "models":[{"id":%q,"tags":["text"],"enabled":true,"contextWindow":1024}],
		 "connections":[{"id":"models","name":"Primary","enabled":true}]}]}`, model)
	if err := os.WriteFile(filepath.Join(data, "settings.json"), []byte(seed), 0600); err != nil {
		t.Fatal(err)
	}
}

// reportContext reads the reply text a run saved.
func reportContext(t *testing.T, db *sql.DB, run string) string {
	t.Helper()
	var text string
	err := db.QueryRow(`SELECT COALESCE(json_extract(m.data,'$.parts[0].text'),'') FROM runs r
		JOIN messages m ON m.id=json_extract(r.data,'$.messageID') WHERE r.id=?`, run).Scan(&text)
	if err != nil {
		return ""
	}
	return text
}

// recordAttachments lists the attachments a bot's messages carry, plus each
// stored file's kind, size and first bytes.
func recordAttachments(t *testing.T, db *sql.DB, data, agent string, seen *[]string) {
	t.Helper()
	// Both servers extract text from a plain file after the turn ends and then rewrite the
	// message part, so a snapshot taken at once races the indexer. Images stay pending, so only
	// the extractable kinds are awaited.
	deadline := time.Now().Add(20 * time.Second)
	for {
		var pending int
		if err := db.QueryRow(`SELECT count(*) FROM messages m, json_each(m.data,'$.parts') p
			WHERE m.thread_id=? AND json_extract(p.value,'$.attachment.kind') IN ('file','html')
			AND json_extract(p.value,'$.attachment.indexingState')='pending'`, agent).Scan(&pending); err != nil {
			t.Fatal(err)
		}
		if pending == 0 || time.Now().After(deadline) {
			break
		}
		time.Sleep(20 * time.Millisecond)
	}
	rows, err := db.Query(`SELECT a.id,a.data,a.path FROM attachments a
		WHERE EXISTS(SELECT 1 FROM messages m, json_each(m.data,'$.parts') p
			WHERE m.thread_id=? AND json_extract(p.value,'$.attachment.id')=a.id)
		ORDER BY json_extract(a.data,'$.kind'),a.id`, agent)
	if err != nil {
		t.Fatal(err)
	}
	defer rows.Close()
	for rows.Next() {
		var id, row, path string
		if err := rows.Scan(&id, &row, &path); err != nil {
			t.Fatal(err)
		}
		var record struct {
			Kind     string `json:"kind"`
			Name     string `json:"name"`
			MimeType string `json:"mimeType"`
			Size     int64  `json:"size"`
		}
		if err := json.Unmarshal([]byte(row), &record); err != nil {
			t.Fatal(err)
		}
		bytes, err := os.ReadFile(path)
		if err != nil {
			t.Fatal(err)
		}
		*seen = append(*seen, fmt.Sprintf("attachment: %s %s %s %d %q",
			record.Kind, record.Name, record.MimeType, record.Size, masked(string(bytes))))
	}
	// The parts a reply carried, so a card and a file are both recorded.
	var parts sql.NullString
	if err := db.QueryRow(`SELECT json_extract(data,'$.parts') FROM messages
		WHERE thread_id=? AND role='assistant' AND json_extract(data,'$.parts') IS NOT NULL
		ORDER BY seq DESC LIMIT 1`, agent).Scan(&parts); err == nil && parts.Valid {
		*seen = append(*seen, "parts: "+masked(parts.String))
	}
}
