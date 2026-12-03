//go:build unix

package evals

import (
	"bufio"
	"encoding/json"
	"io"
	"net/http"
	"net/url"
	"os"
	"path/filepath"
	"reflect"
	"strconv"
	"strings"
	"testing"
	"time"

	"github.com/CarlvinceTan/polymux/apps/server/internal/contract"
	"github.com/CarlvinceTan/polymux/apps/server/internal/device"
	"github.com/CarlvinceTan/polymux/apps/server/internal/store"
)

func TestRustServeUserReaction(t *testing.T) {
	goBin, rustBin, worker := os.Getenv("POLYMUX_GO_SERVER"), os.Getenv("POLYMUX_RUST_SERVER"), os.Getenv("POLYMUX_OCTET_HOST")
	if goBin == "" || rustBin == "" || worker == "" {
		t.Skip("set POLYMUX_GO_SERVER, POLYMUX_RUST_SERVER, and POLYMUX_OCTET_HOST")
	}
	var oracle []contract.Event
	for _, bin := range []serveBinary{
		{file: absoluteOctetPath(t, goBin), runtime: "PiG", flags: []string{"--device-listen", "127.0.0.1:0", "--public-listen", "127.0.0.1:0"}},
		{file: absoluteOctetPath(t, rustBin), runtime: "Octet", flags: []string{"--octet-worker", absoluteOctetPath(t, worker), "--octet-agent", agentID}},
	} {
		t.Run(bin.runtime, func(t *testing.T) {
			home := t.TempDir()
			data := filepath.Join(home, "data")
			group, target, failed, paired, peer := seedUserReaction(t, data)
			provider := StartEmulator(nil)
			t.Cleanup(provider.Close)
			bin.env = []string{"POLYMUX_MODEL_URL=" + provider.URL, "POLYMUX_MODEL=" + evalModel, "POLYMUX_MODEL_KEY=" + evalKey}
			if bin.runtime == "PiG" {
				bin.env = append(bin.env, "POLYMUX_AGENTS="+filepath.Join(data, "agents.json"))
			}
			client := &http.Client{Timeout: 8 * time.Second}
			t.Cleanup(client.CloseIdleConnections)
			process := startServe(t, bin, home, data)
			owner := serveOwner(t, data)
			path := "/threads/" + group + "/messages/" + target.ID + "/reaction"
			for _, auth := range []struct {
				name, token, body string
				status            int
			}{
				{"missing", "", "device unauthorized\n", 401},
				{"invalid", "not-a-credential", "device unauthorized\n", 401},
				{"peer", peer, "route unavailable to this device\n", 403},
			} {
				t.Run(auth.name, func(t *testing.T) {
					resp := serveRequest(t, client, "PUT", process.url+path, auth.token, `{"emoji":"👍"}`, auth.status)
					defer resp.Body.Close()
					if body, err := io.ReadAll(resp.Body); err != nil || string(body) != auth.body {
						t.Fatalf("authorization response %q (%v)", body, err)
					}
				})
			}
			resp := serveRequest(t, client, "GET", process.url+path, owner, "", 405)
			resp.Body.Close()
			if allow := resp.Header.Get("Allow"); allow != "PUT" {
				t.Fatalf("Allow = %q", allow)
			}
			for _, tc := range []struct {
				name, path, input, code, message string
				status                           int
			}{
				{"missing thread before decode", "/threads/absent/messages/m/reaction", "!", "not_found", "Conversation not found.", 404},
				{"missing message after decode", "/threads/" + group + "/messages/absent/reaction", "!", "invalid_request", "Invalid JSON request.", 400},
				{"unknown actor", path, `{"emoji":"👍","agentID":"assistant"}`, "invalid_request", "Invalid JSON request.", 400},
				{"invalid field type before trailing JSON", path, `{"remove":0} {}`, "invalid_request", "Invalid JSON request.", 400},
				{"trailing JSON", path, `{"emoji":"👍"} {}`, "invalid_request", "Expected one JSON object.", 400},
				{"oversize first object", path, `{"emoji":"` + strings.Repeat("x", 1<<20) + `"}`, "invalid_request", "Invalid JSON request.", 400},
				{"oversize suffix", path, `{"emoji":"👍"}` + strings.Repeat(" ", 1<<20), "invalid_request", "Expected one JSON object.", 400},
				{"null object", path, `null`, "reaction", "This reaction or message is unavailable.", 400},
				{"unpaired surrogate", path, `{"emoji":"\ud800"}`, "reaction", "This reaction or message is unavailable.", 400},
				{"invalid UTF-8", path, "{\"emoji\":\"\xff\"}", "reaction", "This reaction or message is unavailable.", 400},
				{"multiple graphemes", path, `{"emoji":"👍👍"}`, "reaction", "This reaction or message is unavailable.", 400},
				{"ASCII digit", path, `{"emoji":"1"}`, "reaction", "This reaction or message is unavailable.", 400},
				{"non-emoji mark", path, `{"emoji":"👍́"}`, "reaction", "This reaction or message is unavailable.", 400},
				{"a different chat", "/threads/" + agentID + "/messages/" + target.ID + "/reaction", `{"emoji":"👍"}`, "reaction", "This reaction or message is unavailable.", 400},
				{"ineligible status", "/threads/" + group + "/messages/silent/reaction", `{"emoji":"👍"}`, "reaction", "This reaction or message is unavailable.", 400},
				{"ineligible role", "/threads/" + group + "/messages/system/reaction", `{"emoji":"👍"}`, "reaction", "This reaction or message is unavailable.", 400},
			} {
				t.Run(tc.name, func(t *testing.T) {
					got := reactionJSON[contract.Error](t, client, "PUT", process.url+tc.path, owner, tc.input, tc.status)
					if got.Code != tc.code || got.Message != tc.message {
						t.Fatalf("error = %+v", got)
					}
				})
			}
			bot := target.Reactions[0]
			user := contract.Reaction{Emoji: bot.Emoji}
			keycap := contract.Reaction{Emoji: "1️⃣"}
			put := func(route, token, body string, want contract.Message, reactions ...contract.Reaction) {
				t.Helper()
				want.Reactions = reactions
				resp := serveRequest(t, client, "PUT", process.url+route, token, body, 200)
				defer resp.Body.Close()
				raw, err := io.ReadAll(resp.Body)
				if err != nil {
					t.Fatal(err)
				}
				length, transfer := strconv.Itoa(len(raw)), ""
				if len(raw) > 2048 {
					length, transfer = "", "chunked"
				}
				if resp.Proto != "HTTP/1.1" || resp.Header.Get("Content-Type") != "application/json" ||
					resp.Header.Get("Content-Length") != length || strings.Join(resp.TransferEncoding, ",") != transfer {
					t.Errorf("%s reaction body (%d bytes): Content-Type=%q Content-Length=%q Transfer-Encoding=%v, want JSON with length=%q transfer=%q",
						resp.Proto, len(raw), resp.Header.Get("Content-Type"), resp.Header.Get("Content-Length"), resp.TransferEncoding, length, transfer)
				}
				var got contract.Message
				if err := json.Unmarshal(raw, &got); err != nil {
					t.Fatal(err)
				}
				if !reflect.DeepEqual(got, want) {
					t.Fatalf("message = %+v, want %+v", got, want)
				}
			}
			stream := serveRequest(t, client, "GET", process.url+"/threads/"+group+"/stream?after=3", owner, "", 200)
			scan := bufio.NewScanner(stream.Body)
			if seed := reactionFrame(t, scan); seed.Seq != 4 || seed.Type != "message.done" {
				t.Fatalf("unexpected initial stream event: %+v", seed)
			}
			put(path, paired, `{"emoji":"👩🏽‍💻","remove":true}`, target, bot)
			put(path, paired, `{"emoji":"👍","EMOJI":"\ud83d\udc69\ud83c\udffd\u200d\ud83d\udcbb","emoji":null}`, target, bot, user)
			live := reactionFrame(t, scan)
			stream.Body.Close()
			put(path, owner, `{"emoji":"👩🏽‍💻"}`, target, bot, user)
			failedPath := "/%74hreads/" + group + "/messages/" + url.PathEscape(failed.ID) + "/%72eaction"
			put(failedPath, owner, `{"emoji":"1️⃣"}`, failed, keycap)
			process.stop(t)
			process = startServe(t, bin, home, data)
			put(path, owner, `{"emoji":"👩🏽‍💻"}`, target, bot, user)
			put(path, owner, `{"emoji":"👩🏽‍💻","remove":false,"REMOVE":true,"remove":null}`, target, bot)
			put(path, paired, `{"emoji":"👩🏽‍💻","remove":true}`, target, bot)
			put(failedPath, owner, `{"emoji":"1️⃣","remove":true}`, failed)

			events := reactionJSON[[]contract.Event](t, client, "GET", process.url+"/threads/"+group+"/events?after=4", owner, "", 200)
			if len(events) != 4 {
				t.Fatalf("want only four reaction transitions, got %+v", events)
			}
			if !reflect.DeepEqual(live, events[0]) {
				t.Fatalf("live reaction differs from durable replay: %+v vs %+v", live, events[0])
			}
			messages := []contract.Message{target, failed, target, failed}
			for i, reactions := range [][]contract.Reaction{{bot, user}, {keycap}, {bot}, nil} {
				want := messages[i]
				want.Reactions = reactions
				event := &events[i]
				if event.Seq != int64(5+i) || event.Type != "message.reactions" || event.ConversationID != group ||
					event.AgentID != nil || event.RunID != nil || event.MessageID == nil || *event.MessageID != want.ID ||
					event.CreatedAt == "" || !reflect.DeepEqual(event.Message, &want) {
					t.Fatalf("event %d = %+v (message %+v), want message %+v", i, event, event.Message, want)
				}
				event.CreatedAt = ""
			}
			t.Run("corrupt thread", func(t *testing.T) {
				// The disposable database retains a valid message but cannot scan the full thread.
				db := stopOracleDB(t, "sqlite3", filepath.Join(data, "polymux.db"), "mode=rw")
				if _, err := db.ExecContext(t.Context(), `UPDATE threads SET pin_order='invalid' WHERE id=?`, group); err != nil {
					t.Fatal(err)
				}
				for _, tc := range []struct{ name, input string }{
					{"before decode", "!"},
					{"before write", `{"emoji":"👍"}`},
				} {
					t.Run(tc.name, func(t *testing.T) {
						got := reactionJSON[contract.Error](t, client, "PUT", process.url+path, owner, tc.input, 500)
						if got.Code != "server" || got.Message != "The server could not complete this request." {
							t.Fatalf("error = %+v", got)
						}
					})
				}
				var seq int64
				var raw string
				if err := db.QueryRowContext(t.Context(), `
					SELECT t.last_seq, m.data FROM threads t
					JOIN messages m ON m.thread_id=t.id WHERE t.id=? AND m.id=?`, group, target.ID).Scan(&seq, &raw); err != nil {
					t.Fatal(err)
				}
				var got contract.Message
				if err := json.Unmarshal([]byte(raw), &got); err != nil {
					t.Fatal(err)
				}
				if seq != events[len(events)-1].Seq || !reflect.DeepEqual(got, target) {
					t.Fatalf("corrupt thread reaction changed journal: seq=%d message=%+v", seq, got)
				}
			})
			process.stop(t)
			if bin.runtime == "PiG" {
				oracle = events
			} else if !reflect.DeepEqual(oracle, events) {
				t.Fatal("Go and Rust reaction replay differ")
			}
			db := stopOracleDB(t, "sqlite3", filepath.Join(data, "polymux.db"), "mode=ro")
			var jobs, runs int
			if err := db.QueryRowContext(t.Context(), `SELECT (SELECT count(*) FROM jobs),(SELECT count(*) FROM runs)`).Scan(&jobs, &runs); err != nil || jobs != 0 || runs != 0 {
				t.Fatalf("reaction started work: jobs=%d runs=%d (%v)", jobs, runs, err)
			}
			if err := provider.Done(); err != nil || provider.Count() != 0 {
				t.Fatalf("reaction called the provider: %d (%v)", provider.Count(), err)
			}
		})
	}
}

func seedUserReaction(t *testing.T, data string) (string, contract.Message, contract.Message, string, string) {
	t.Helper()
	seedServeAgent(t, data)
	ctx := t.Context()
	db, err := store.Open(ctx, filepath.Join(data, "polymux.db"))
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	const group = "reaction-group"
	if err := db.Register(ctx, []contract.Agent{{ID: "other", Name: "Other bot", Model: evalModel}}); err != nil {
		t.Fatal(err)
	}
	if _, err := db.CreateThread(ctx, group, contract.CreateThreadRequest{AgentIDs: []string{agentID, "other"}}); err != nil {
		t.Fatal(err)
	}
	messages := []contract.Message{
		{ID: strings.Repeat("a", 129), Role: "user", Status: "done", Reactions: []contract.Reaction{{Emoji: "👩🏽‍💻", AgentID: new(agentID)}}},
		{ID: "bot/error", Role: "assistant", Status: "error", AgentID: new(agentID)},
		{ID: "silent", Role: "assistant", Status: "silent"},
		{ID: "system", Role: "system", Status: "done"},
	}
	for i := range messages {
		m := &messages[i]
		m.ThreadID, m.CreatedAt = group, "2026-01-01T00:00:00Z"
		m.Parts = []contract.Part{{Kind: "text", Text: new(m.ID)}}
		if m.ID == "bot/error" {
			m.Parts[0].Text = new(strings.Repeat("x", 2048))
		}
		if _, err := db.Append(ctx, contract.Event{ConversationID: group, Type: "message.done"}, m); err != nil {
			t.Fatal(err)
		}
	}
	pairs, err := device.Open(ctx, data, "reaction.local")
	if err != nil {
		t.Fatal(err)
	}
	defer pairs.Close()
	paired, err := pairs.IssueAppToken(ctx, "Reaction app")
	if err != nil {
		t.Fatal(err)
	}
	invite, err := pairs.IssueGrant(ctx, device.Grant{Role: device.RolePeer})
	if err != nil {
		t.Fatal(err)
	}
	peer := device.NewToken()
	if err := pairs.RedeemInvite(ctx, invite, peer); err != nil {
		t.Fatal(err)
	}
	return group, messages[0], messages[1], paired, peer
}

func reactionFrame(t *testing.T, scan *bufio.Scanner) contract.Event {
	t.Helper()
	for scan.Scan() {
		if data, ok := strings.CutPrefix(scan.Text(), "data: "); ok {
			var event contract.Event
			if err := json.Unmarshal([]byte(data), &event); err != nil {
				t.Fatal(err)
			}
			return event
		}
	}
	t.Fatalf("missing stream event (%v)", scan.Err())
	return contract.Event{}
}

func reactionJSON[T any](t *testing.T, client *http.Client, method, endpoint, token, body string, status int) T {
	t.Helper()
	resp := serveRequest(t, client, method, endpoint, token, body, status)
	defer resp.Body.Close()
	var got T
	if err := json.NewDecoder(resp.Body).Decode(&got); err != nil {
		t.Fatal(err)
	}
	return got
}
