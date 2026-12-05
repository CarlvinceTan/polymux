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

// TestRustServeVoiceLive compares Go and Rust on one live voice consultation:
// the private turn's prompt and tool set, the message it publishes into the
// typed chat, the private run it records, its exact JSON answer, the replay
// refusal and the same validation Go applies.
//
//	go test -count=1 -v -tags sqlite_fts5 -run '^TestRustServeVoiceLive$' .
func TestRustServeVoiceLive(t *testing.T) {
	goBin, rustBin, worker := os.Getenv("POLYMUX_GO_SERVER"), os.Getenv("POLYMUX_RUST_SERVER"), os.Getenv("POLYMUX_OCTET_HOST")
	if goBin == "" || rustBin == "" || worker == "" {
		t.Skip("set POLYMUX_GO_SERVER, POLYMUX_RUST_SERVER, and POLYMUX_OCTET_HOST")
	}
	const published = "The launch moved to Friday."
	const answer = "Friday, two open items."
	var reference []string
	for _, bin := range []serveBinary{
		{file: absoluteOctetPath(t, goBin), runtime: "PiG"},
		{file: absoluteOctetPath(t, rustBin), runtime: "Octet", flags: []string{"--octet-worker", absoluteOctetPath(t, worker)}},
	} {
		if !t.Run(bin.runtime, func(t *testing.T) {
			var seen []string
			emulator := &Emulator{model: evalModel, key: evalKey, steps: []Step{
				Fixed(nil, TextReply("Orchard here.")),
				// The consultation speaks to the chat, then answers privately.
				Fixed(func(req *ChatRequest) error {
					prompt := systemPrompt(req)
					seen = append(seen, "voice-role="+fmt.Sprint(strings.Contains(prompt, "You are consulting privately with the user's spokesperson agent.")))
					// A private turn offers no chat or coordination tools, and every
					// tool it does offer reaches the user's chat through send_to_user.
					for _, unwanted := range []string{"ask_user", "set_status", "react_to_message", "handoff_agent", "manage_tasks", "task"} {
						if declares(req, unwanted) {
							return fmt.Errorf("the consultation declared %s", unwanted)
						}
					}
					for _, wanted := range []string{
						"send_to_user", "message_agent", "track_work", "recall_history", "save_memory",
						"recall_memory", "forget_memory", "manage_routines", "show_html", "attach_file",
						"http_request", "request_secret", "tool_search",
					} {
						if !declares(req, wanted) {
							return fmt.Errorf("the consultation omitted %s", wanted)
						}
					}
					seen = append(seen, "private-tools=ok")
					return nil
				}, ToolReply("v1", "send_to_user", map[string]any{"text": published})),
				Fixed(func(req *ChatRequest) error {
					if !hasToolResult(req, "v1", "Message sent to the user's typed conversation.") {
						return fmt.Errorf("send_to_user did not publish: %q", toolContent(req, "v1"))
					}
					return nil
				}, TextReply(answer)),
			}}
			provider := httptest.NewServer(http.HandlerFunc(emulator.serve))
			t.Cleanup(provider.Close)
			bin.env = append(bin.env, "POLYMUX_MODEL_URL="+provider.URL+"/v1", "POLYMUX_MODEL="+evalModel, "POLYMUX_MODEL_KEY="+evalKey)
			home := absoluteOctetPath(t, t.TempDir())
			data := filepath.Join(home, "data")
			process := startServe(t, bin, home, data)
			client := &http.Client{Timeout: 20 * time.Second}
			defer client.CloseIdleConnections()
			owner := serveOwner(t, data)
			db, err := sql.Open("sqlite3", filepath.Join(data, "polymux.db")+"?_busy_timeout=5000")
			if err != nil {
				t.Fatal(err)
			}
			defer db.Close()

			call := func(label, method, path, body string, want int) string {
				t.Helper()
				resp := serveRequest(t, client, method, process.url+path, owner, body, want)
				defer resp.Body.Close()
				page, err := io.ReadAll(resp.Body)
				if err != nil {
					t.Fatal(err)
				}
				// Only the status and error code travel: ids and answers differ per run.
				var reply struct{ Code string }
				_ = json.Unmarshal(page, &reply)
				seen = append(seen, fmt.Sprintf("%s: %d %s", label, resp.StatusCode, reply.Code))
				return string(page)
			}
			var bot struct{ ID string }
			if err := json.Unmarshal([]byte(call("create", "POST", "/agents", `{"name":"Orchard","role":"Keeper"}`, 201)), &bot); err != nil || bot.ID == "" {
				t.Fatalf("create: %v", err)
			}
			awaitServeTurn(t, db, "created:"+bot.ID, "completed", "done")
			// A group chat has no private voice channel.
			call("group", "POST", "/threads/orchard-group/voice", `{"id":"g1","text":"hi"}`, 404)
			call("unknown-thread", "POST", "/threads/ghost/voice", `{"id":"g1","text":"hi"}`, 404)
			call("blank-text", "POST", "/threads/"+bot.ID+"/voice", `{"id":"v0","text":"   "}`, 400)

			answer := call("voice", "POST", "/threads/"+bot.ID+"/voice", `{"id":"voice-live","text":"What moved?"}`, 200)
			var envelope struct{ Text string }
			if err := json.Unmarshal([]byte(answer), &envelope); err != nil {
				t.Fatalf("voice answer: %v (%s)", err, answer)
			}
			var replies []map[string]any
			if err := json.Unmarshal([]byte(envelope.Text), &replies); err != nil {
				t.Fatalf("voice replies: %v (%s)", err, envelope.Text)
			}
			seen = append(seen, fmt.Sprintf("replies: %s", maskBot(replies, bot.ID)))
			// The same task identity is never replayed.
			call("replay", "POST", "/threads/"+bot.ID+"/voice", `{"id":"voice-live","text":"again"}`, 409)

			recordPublished(t, db, bot.ID, &seen)
			recordVoiceRun(t, db, bot.ID, &seen)
			if fails := emulator.Failures(); len(fails) > 0 {
				t.Fatalf("emulator: %s", strings.Join(fails, " | "))
			}
			process.stop(t)
			if err := emulator.Done(); err != nil {
				t.Fatalf("%v\nseen:\n%s", err, strings.Join(seen, "\n"))
			}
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
			t.Logf("consultation matched Go: %s", strings.Join(seen, " | "))
		}) {
			return
		}
	}
}

func maskBot(replies []map[string]any, bot string) string {
	out := make([]map[string]any, 0, len(replies))
	for _, reply := range replies {
		masked := make(map[string]any, len(reply))
		for key, value := range reply {
			if text, ok := value.(string); ok && text == bot {
				masked[key] = "BOT"
				continue
			}
			masked[key] = value
		}
		out = append(out, masked)
	}
	encoded, _ := json.Marshal(out)
	return string(encoded)
}

// recordPublished reports the message the consultation put in the typed chat.
func recordPublished(t *testing.T, db *sql.DB, bot string, seen *[]string) {
	t.Helper()
	rows, err := db.Query(`SELECT id,thread_id,relation,agent_id,status,text FROM (
		SELECT id,thread_id,json_extract(data,'$.role') relation,COALESCE(json_extract(data,'$.agentID'),'') agent_id,
			json_extract(data,'$.status') status,COALESCE(json_extract(data,'$.parts[0].text'),'') text
		FROM messages WHERE id LIKE 'voice-publish-%' OR id=? ORDER BY seq)
		WHERE id LIKE 'voice-publish-%'`, bot)
	if err != nil {
		t.Fatal(err)
	}
	defer rows.Close()
	for rows.Next() {
		var id, thread, relation, agent, status, text string
		if err := rows.Scan(&id, &thread, &relation, &agent, &status, &text); err != nil {
			t.Fatal(err)
		}
		prefix := "other"
		if strings.HasPrefix(id, "voice-publish-") {
			prefix = "voice-publish"
		}
		*seen = append(*seen, fmt.Sprintf("published: %s %s %s %s %s", prefix, status, relation, maskID(agent, bot), text))
	}
	if err := rows.Err(); err != nil {
		t.Fatal(err)
	}
}

// recordVoiceRun reports the private run row, which no chat journal carries.
func recordVoiceRun(t *testing.T, db *sql.DB, bot string, seen *[]string) {
	t.Helper()
	rows, err := db.Query(`SELECT json_extract(data,'$.jobID'),COALESCE(json_extract(data,'$.agentID'),''),
		COALESCE(json_extract(data,'$.conversationID'),''),COALESCE(json_extract(data,'$.trigger'),''),
		COALESCE(json_extract(data,'$.status'),''),COALESCE(json_extract(data,'$.summary'),''),
		COALESCE(json_extract(data,'$.outcome'),''),COALESCE(json_extract(data,'$.error.code'),''),
		json_extract(data,'$.finishedAt') IS NOT NULL
		FROM runs WHERE json_extract(data,'$.jobID') LIKE 'voice-job:%'`)
	if err != nil {
		t.Fatal(err)
	}
	defer rows.Close()
	for rows.Next() {
		var job, agent, conversation, trigger, status, summary, outcome, code string
		var finished bool
		if err := rows.Scan(&job, &agent, &conversation, &trigger, &status, &summary, &outcome, &code, &finished); err != nil {
			t.Fatal(err)
		}
		*seen = append(*seen, fmt.Sprintf("run: %s %s %s %s %s %q %s %s finished=%t",
			maskID(agent, bot), maskID(conversation, bot), trigger, status, summary, outcome, code,
			"private", finished))
	}
	if err := rows.Err(); err != nil {
		t.Fatal(err)
	}
}

func maskID(id, bot string) string {
	if id == bot {
		return "BOT"
	}
	return id
}
