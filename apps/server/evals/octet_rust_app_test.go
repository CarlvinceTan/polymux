//go:build darwin

package evals

import (
	"bufio"
	"bytes"
	"context"
	"database/sql"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"log/slog"
	"net/http"
	"net/http/httptest"
	"net/http/httputil"
	"net/url"
	"os"
	"os/exec"
	"path/filepath"
	"reflect"
	"regexp"
	"slices"
	"strings"
	"sync"
	"syscall"
	"testing"
	"time"

	"github.com/CarlvinceTan/polymux/apps/server/internal/agentruntime"
	"github.com/CarlvinceTan/polymux/apps/server/internal/contract"
	"github.com/CarlvinceTan/polymux/apps/server/internal/device"
	"github.com/CarlvinceTan/polymux/apps/server/internal/server"
	"github.com/CarlvinceTan/polymux/apps/server/internal/store"
)

func TestRustServerOctetPackagedApp(t *testing.T) {
	runPackagedApp(t, false)
}

func TestRustServerOctetPackagedSend(t *testing.T) {
	runPackagedApp(t, true)
}

const appSendText = "Packaged app parity message"
const appReplyText = "Packaged app parity reply."
const appDeviceName = `Packaged "probe" Mac`

func runPackagedApp(t *testing.T, send bool) {
	t.Helper()
	binary, worker := reactionBinaries(t)
	app := os.Getenv("POLYMUX_PACKAGED_APP")
	if app == "" {
		t.Skip("set POLYMUX_PACKAGED_APP to a disposable Debug Polymux.app from scripts/check.sh")
	}
	app = absoluteOctetPath(t, app)
	launcher, err := filepath.Abs("../../../scripts/run.sh")
	if err != nil {
		t.Fatal(err)
	}
	var referenceAgents, referenceThreads, referenceSidebar, referenceReplay, referenceRead any
	var referenceInput []string
	replayPath := "/threads/" + agentID + "/events"
	readPath := "/threads/" + agentID + "/read"
	for i, runtime := range []string{"go", "rust"} {
		if !t.Run(runtime, func(t *testing.T) {
			dir, db, def := reactionDB(t)
			other := contract.Agent{ID: "aaa", Name: "Startup probe", Role: "Second list entry", Model: evalModel}
			if err := db.Register(t.Context(), []contract.Agent{other}); err != nil {
				t.Fatal(err)
			}
			pairs, err := device.Open(t.Context(), dir, "127.0.0.1")
			if err != nil {
				t.Fatal(err)
			}
			defer pairs.Close()
			token, err := pairs.IssueAppToken(t.Context(), "Packaged app probe")
			if err != nil {
				t.Fatal(err)
			}
			var peerToken string
			if send {
				devices, err := pairs.List(t.Context())
				if err != nil || len(devices) != 1 {
					t.Fatalf("expected one paired fixture device: %d (%v)", len(devices), err)
				}
				if err := pairs.Relabel(t.Context(), devices[0].ID, appDeviceName); err != nil {
					t.Fatal(err)
				}
				invite, err := pairs.IssueGrant(t.Context(), device.Grant{Name: "Probe peer", Role: device.RolePeer})
				if err != nil {
					t.Fatal(err)
				}
				peerToken = device.NewToken()
				if err := pairs.RedeemInvite(t.Context(), invite, peerToken); err != nil {
					t.Fatal(err)
				}
			}
			tokenFile := filepath.Join(dir, "app-token")
			if err := os.WriteFile(tokenFile, []byte(token), 0600); err != nil {
				t.Fatal(err)
			}
			provider := "http://127.0.0.1:1/v1"
			var emulator *Emulator
			if send {
				emulator = StartEmulator([]Step{{Response: func(*ChatRequest) Response {
					return TextReply(appReplyText)
				}}})
				defer emulator.Close()
				provider = emulator.URL
			}
			// Compare the same Go-initialized profile, as in a server upgrade.
			api, err := server.New(t.Context(), db, server.Config{
				DataDir: dir, Model: evalModel, Definitions: []agentruntime.Definition{def, {Agent: other}},
				Factory: newOctetFactory(dir, provider, evalModel), Devices: device.New(pairs),
				Log: slog.New(slog.NewTextHandler(io.Discard, nil)),
			})
			if err != nil {
				t.Fatal(err)
			}
			seedAppThreads(t, db)
			seedAppSidebar(t, db, other.ID)
			assertServerRead(t, filepath.Join(dir, "db"), agentID, 0)
			var base string
			var stop func()
			if i == 0 {
				server := httptest.NewServer(api.Handler())
				base, stop = server.URL, func() { server.CloseClientConnections(); api.Close(); server.Close() }
			} else {
				if err := errors.Join(api.Close(), pairs.Close(), db.Close()); err != nil {
					t.Fatal(err)
				}
				profile := []byte(`{"system_prompt":"","tools":[]}`)
				base, stop = startRustHTTP(t, binary, worker, dir, provider, profile, "--octet-http-auth")
			}
			defer stop()
			proxy, traffic := recordAppStartup(t, base, send)
			defer func() { proxy.CloseClientConnections(); proxy.Close() }()
			ctx, cancel := context.WithTimeout(t.Context(), 40*time.Second)
			defer cancel()
			cmd := exec.CommandContext(ctx, launcher, "--against", proxy.URL, tokenFile)
			cmd.Env = append(os.Environ(), "POLYMUX_E2E_PREBUILT=1", "POLYMUX_E2E_APP="+app)
			probe := "0"
			if send {
				probe = "1"
			}
			cmd.Env = append(cmd.Env, "POLYMUX_PACKAGED_SEND_PROBE="+probe)
			cmd.Stderr = os.Stderr
			cmd.Cancel = func() error { return cmd.Process.Signal(syscall.SIGTERM) }
			cmd.WaitDelay = 20 * time.Second
			output, err := cmd.StdoutPipe()
			if err != nil {
				t.Fatal(err)
			}
			if err := cmd.Start(); err != nil {
				t.Fatal(err)
			}
			exited := make(chan error, 1)
			client := make(chan string, 1)
			var instance string
			go func() {
				lines := bufio.NewScanner(output)
				for lines.Scan() {
					line := lines.Text()
					fmt.Fprintln(os.Stdout, line)
					if data, ok := strings.CutPrefix(line, "  data:   "); ok {
						instance = filepath.Dir(data)
						client <- filepath.Join(instance, "client")
					}
				}
				exited <- cmd.Wait()
				close(exited)
			}()
			defer func() {
				cancel()
				if err := <-exited; err != nil && !errors.Is(err, ctx.Err()) {
					t.Errorf("packaged app launcher cleanup: %v", err)
				}
				if instance != "" {
					if _, err := os.Stat(instance); !errors.Is(err, os.ErrNotExist) {
						t.Errorf("disposable app instance was not removed: %s (%v)", instance, err)
					}
				}
			}()
			if send {
				input := slices.DeleteFunc(checkPackagedSend(t, ctx, client, traffic, exited, dir, emulator), func(text string) bool { return text == voiceReminder })
				if i == 0 {
					referenceInput = input
				} else if !reflect.DeepEqual(referenceInput, input) {
					t.Fatalf("provider user context differs:\nGo   %q\nRust %q", referenceInput, input)
				}
				checkClientReports(t, base, token, peerToken)
				return
			}
			var agents, threads, sidebar, replay, read *appRequest
			for agents == nil || threads == nil || sidebar == nil || replay == nil || read == nil {
				select {
				case row := <-traffic:
					switch row.path {
					case "/agents":
						if agents == nil {
							agents = &row
						}
					case "/threads":
						if threads == nil {
							threads = &row
						}
					case "/sidebar":
						sidebar = &row
					case replayPath:
						if row.after == "0" {
							replay = &row
						}
					case readPath:
						if row.readSeq == 1 {
							read = &row
						}
					}
				case err := <-exited:
					t.Fatalf("packaged app launcher stopped before startup traffic: %v", err)
				case <-ctx.Done():
					t.Fatalf("packaged app did not request startup routes: agents=%v threads=%v sidebar=%v replay=%v read=%v", agents != nil, threads != nil, sidebar != nil, replay != nil, read != nil)
				}
			}
			t.Logf("packaged app startup: GET /agents %d, GET /threads %d, GET /sidebar %d", agents.status, threads.status, sidebar.status)
			var got []contract.Agent
			err = json.Unmarshal(agents.body, &got)
			if agents.status != http.StatusOK || err != nil || len(got) != 2 || got[0].ID != agentID || got[1].ID != other.ID {
				t.Fatalf("packaged app received incompatible GET /agents: %d, %s (%v)", agents.status, agents.body, err)
			}
			var wire any
			if err := json.Unmarshal(agents.body, &wire); err != nil {
				t.Fatal(err)
			}
			if i == 0 {
				referenceAgents = wire
			} else if !reflect.DeepEqual(referenceAgents, wire) {
				t.Fatalf("the packaged app received different agent records:\nGo   %v\nRust %v", referenceAgents, wire)
			}
			var chats []contract.Thread
			err = json.Unmarshal(threads.body, &chats)
			if threads.status != http.StatusOK || err != nil || len(chats) != 4 ||
				chats[0].ID != agentID || chats[0].UnreadCount != 1 || chats[0].LastMessage == nil ||
				chats[1].ID != other.ID || chats[1].Runs == nil ||
				chats[2].ID != "invalid-date" || chats[3].ID != "pinned-old" {
				t.Fatalf("packaged app received incompatible GET /threads: %d, %s (%v)", threads.status, threads.body, err)
			}
			if err := json.Unmarshal(threads.body, &wire); err != nil {
				t.Fatal(err)
			}
			if i == 0 {
				referenceThreads = wire
			} else if !reflect.DeepEqual(referenceThreads, wire) {
				t.Fatalf("the packaged app received different thread records:\nGo   %v\nRust %v", referenceThreads, wire)
			}
			var layout contract.SidebarSnapshot
			err = json.Unmarshal(sidebar.body, &layout)
			if sidebar.status != http.StatusOK || sidebar.cacheControl != "no-store" || err != nil ||
				layout.Cursor != 42 || len(layout.Sections) != 2 || len(layout.Placements) != 2 ||
				layout.Sections[0].ID != "probe-section" || layout.Sections[0].ChatCount != 1 ||
				layout.Sections[1].ChatCount != 4 || layout.Placements[0].ThreadID != other.ID ||
				layout.Placements[0].SectionID == nil || *layout.Placements[0].SectionID != "probe-section" ||
				layout.Placements[1].ThreadID != agentID {
				t.Fatalf("packaged app received incompatible GET /sidebar: %d, %q, %s (%v)", sidebar.status, sidebar.cacheControl, sidebar.body, err)
			}
			if err := json.Unmarshal(sidebar.body, &wire); err != nil {
				t.Fatal(err)
			}
			if i == 0 {
				referenceSidebar = wire
			} else if !reflect.DeepEqual(referenceSidebar, wire) {
				t.Fatalf("the packaged app received different sidebar snapshots:\nGo   %v\nRust %v", referenceSidebar, wire)
			}
			var events []contract.Event
			err = json.Unmarshal(replay.body, &events)
			if replay.status != http.StatusOK || err != nil || len(events) != 1 ||
				events[0].Type != contract.EventTypeMessageDone || events[0].Message == nil ||
				events[0].Message.ID != "saved-reply" || events[0].Seq != 1 {
				t.Fatalf("packaged app received incompatible chat replay: %d, %s (%v)", replay.status, replay.body, err)
			}
			if err := json.Unmarshal(replay.body, &wire); err != nil {
				t.Fatal(err)
			}
			if i == 0 {
				referenceReplay = wire
			} else if !reflect.DeepEqual(referenceReplay, wire) {
				t.Fatalf("the packaged app received different chat replay:\nGo   %v\nRust %v", referenceReplay, wire)
			}
			var ack contract.Thread
			err = json.Unmarshal(read.body, &ack)
			if read.status != http.StatusOK || err != nil || ack.ID != agentID || ack.LastReadSeq != 1 ||
				ack.LastSeq != 1 || ack.UnreadCount != 0 || ack.LastMessage != nil {
				t.Fatalf("packaged app received incompatible read acknowledgement: %d, %s (%v)", read.status, read.body, err)
			}
			if err := json.Unmarshal(read.body, &wire); err != nil {
				t.Fatal(err)
			}
			if i == 0 {
				referenceRead = wire
			} else if !reflect.DeepEqual(referenceRead, wire) {
				t.Fatalf("the packaged app received different read acknowledgements:\nGo   %v\nRust %v", referenceRead, wire)
			}
			assertServerRead(t, filepath.Join(dir, "db"), agentID, 1)
			t.Log("packaged app acknowledged chat cursor 1")
			select {
			case dir := <-client:
				assertAppCache(t, ctx, dir, chats, layout)
			case <-ctx.Done():
				t.Fatal("launcher did not report the disposable cache directory")
			}
			checkReadRequests(t, base, token, filepath.Join(dir, "db"))
		}) {
			return
		}
	}
}

func checkClientReports(t *testing.T, base, token, peerToken string) {
	t.Helper()
	const minimal = `{"platform":"macos","timezone":"Australia/Sydney"}`
	for _, row := range []struct {
		body, auth, origin, fetch, want string
		status                          int
	}{
		{minimal, "", "", "", "", 401},
		{minimal, "Bearer invalid", "", "", "", 401},
		{minimal, "Bearer " + peerToken, "", "", "route unavailable to this device", 403},
		{`!`, "Bearer " + token, "https://example.test", "", `{"code":"native_only","message":"Use the Polymux app to manage settings and speech."}`, 403},
		{minimal, "Bearer " + token, "", "same-origin", `{"code":"native_only","message":"Use the Polymux app to manage settings and speech."}`, 403},
		{`{"platform":"ios","timezone":"Australia/Sydney","capabilities":["computer"]}`, "Bearer " + token, "", "", `{"code":"client","message":"Report a platform, an IANA timezone and known connections."}`, 400},
		{`{"platform":"macos","timezone":"Asia/Not-A-Zone"}`, "Bearer " + token, "", "", `{"code":"client","message":"Report a platform, an IANA timezone and known connections."}`, 400},
		{`{"platform":"macos","timezone":"Australia/Sydney","extra":1}`, "Bearer " + token, "", "", `{"code":"invalid_request","message":"Invalid JSON request."}`, 400},
		{minimal + ` {}`, "Bearer " + token, "", "", `{"code":"invalid_request","message":"Expected one JSON object."}`, 400},
		{minimal, "Bearer " + token, "", "", `{"platform":"macos","timezone":"Australia/Sydney","capabilities":[]}`, 200},
		{`{"Platform":"macos","platform":null,"timezone":"Australia/Sydney","capabilities":["location","alarms","location"],"permissions":["screenRecording","accessibility"]}`, "Bearer " + token, "", "", `{"platform":"macos","timezone":"Australia/Sydney","capabilities":["alarms","location"],"permissions":["accessibility","screenRecording"]}`, 200},
	} {
		req, err := http.NewRequestWithContext(t.Context(), http.MethodPut, base+"/client", strings.NewReader(row.body))
		if err != nil {
			t.Fatal(err)
		}
		req.Header.Set("Authorization", row.auth)
		req.Header.Set("Origin", row.origin)
		req.Header.Set("Sec-Fetch-Site", row.fetch)
		resp, err := (&http.Client{Timeout: 5 * time.Second}).Do(req)
		if err != nil {
			t.Fatal(err)
		}
		body, err := io.ReadAll(io.LimitReader(resp.Body, 4096))
		_ = resp.Body.Close()
		if err != nil || resp.StatusCode != row.status || row.want != "" && strings.TrimSpace(string(body)) != row.want {
			t.Fatalf("PUT /client %s: got HTTP %d %s (%v), want %d %s", row.body, resp.StatusCode, body, err, row.status, row.want)
		}
	}
	t.Log("client reports matched authorization, native guard, validation, and list normalization")
}

var deviceTime = regexp.MustCompile(`(Local time there: )([A-Za-z]+ \d{1,2} [A-Za-z]+ \d{4} \d{2}:\d{2})( [+-]\d{2}:\d{2})`)

func checkPackagedSend(t *testing.T, ctx context.Context, client <-chan string, traffic <-chan appRequest, exited <-chan error, dir string, emulator *Emulator) []string {
	t.Helper()
	start := time.Now()
	var sent appRequest
	var report contract.ClientState
	for sent.path == "" {
		select {
		case row := <-traffic:
			if row.path == "/client" {
				if err := json.Unmarshal(row.body, &report); row.status != 200 || err != nil ||
					report.Platform != "macos" || report.Timezone == "" || report.Capabilities == nil {
					t.Fatalf("packaged client report: HTTP %d %s (%v)", row.status, row.body, err)
				}
			}
			if row.path == "/threads/"+agentID+"/messages" {
				sent = row
			}
		case err := <-exited:
			t.Fatalf("packaged app stopped before sending: %v", err)
		case <-ctx.Done():
			t.Fatal("packaged app did not send a direct chat")
		}
	}
	if report.Timezone == "" {
		t.Fatal("packaged app did not successfully announce its device before sending")
	}
	location, err := time.LoadLocation(report.Timezone)
	if err != nil {
		t.Fatal(err)
	}
	if sent.status != http.StatusAccepted || sent.send.ID == "" || sent.send.Text != appSendText {
		t.Fatalf("packaged app send: HTTP %d, request %+v, response %s", sent.status, sent.send, sent.body)
	}
	var accepted contract.Message
	if err := json.Unmarshal(sent.body, &accepted); err != nil || accepted.ID != sent.send.ID ||
		accepted.ThreadID != agentID || accepted.Role != "user" || accepted.Status != "done" ||
		len(accepted.Parts) != 1 || accepted.Parts[0].Text == nil || *accepted.Parts[0].Text != appSendText {
		t.Fatalf("packaged app send returned an incompatible accepted message: %s (%v)", sent.body, err)
	}
	var root string
	select {
	case root = <-client:
	case <-ctx.Done():
		t.Fatal("launcher did not report the disposable cache directory")
	}
	files, err := filepath.Glob(filepath.Join(root, "server-*", "cache.sqlite"))
	if err != nil || len(files) != 1 {
		t.Fatalf("expected one packaged-app cache: %v (%v)", files, err)
	}
	open := func(file string) *sql.DB {
		db, err := sql.Open("sqlite3", (&url.URL{Scheme: "file", Path: file, RawQuery: "mode=ro&_busy_timeout=500"}).String())
		if err != nil {
			t.Fatal(err)
		}
		t.Cleanup(func() { _ = db.Close() })
		return db
	}
	server, cache := open(filepath.Join(dir, "db")), open(files[0])
	tick := time.NewTicker(100 * time.Millisecond)
	defer tick.Stop()
	for {
		err := checkSentRows(ctx, server, cache, sent.send.ID)
		if err == nil {
			break
		}
		select {
		case <-ctx.Done():
			t.Fatalf("packaged send did not persist: %v (provider failures: %v)", err, emulator.Failures())
		case <-tick.C:
		}
	}
	if err := emulator.Done(); err != nil {
		t.Fatal(err)
	}
	req := emulator.Requests()[0]
	var seen bool
	var input []string
	var deviceParts int
	for _, message := range req.Messages {
		if message.Role != "user" {
			continue
		}
		var parts []struct{ Type, Text string }
		if err := json.Unmarshal(message.Content, &parts); err != nil {
			t.Fatalf("provider did not receive structured user parts: %v", err)
		}
		for _, part := range parts {
			if part.Type != "text" {
				t.Fatalf("unexpected provider user part type %q", part.Type)
			}
			text := part.Text
			switch {
			case strings.HasPrefix(text, "Current UTC time: "):
				text = "Current UTC time: <normalized>"
			case strings.HasPrefix(text, "The user sent this from "):
				deviceParts++
				allowed := strings.Join(report.Capabilities, ", ")
				if allowed == "" {
					allowed = "none"
				}
				matched := false
				for minute, end := start.Truncate(time.Minute), time.Now(); !minute.After(end); minute = minute.Add(time.Minute) {
					want := fmt.Sprintf(`The user sent this from %q (macOS). Local time there: %s (%s). Use this device's timezone for times and schedules; its location is where the user is. Connections allowed on it: %s.`,
						appDeviceName, minute.In(location).Format("Monday 2 January 2006 15:04 -07:00"), report.Timezone, allowed)
					matched = matched || text == want
				}
				if !matched {
					t.Fatal("provider device context did not match the paired device, report and time zone")
				}
				text = deviceTime.ReplaceAllString(text, `${1}<normalized>${3}`)
			}
			input = append(input, text)
			seen = seen || text == appSendText
		}
	}
	if !seen || deviceParts != 1 {
		t.Fatalf("provider did not receive the app's user message and one device context: sent=%v device parts=%d", seen, deviceParts)
	}
	t.Logf("packaged app PUT /client 200 and POST 202; provider saw %q (macOS, %s); reply %q in server and app databases; outbox empty", appDeviceName, report.Timezone, appReplyText)
	return input
}

func checkSentRows(ctx context.Context, server, cache *sql.DB, user string) error {
	read := func(db *sql.DB, column, role, text string) (contract.Message, error) {
		var msg contract.Message
		rows, err := db.QueryContext(ctx, fmt.Sprintf(`SELECT %s FROM messages
			WHERE thread_id=? AND id!='saved-reply' AND json_extract(%s,'$.role')=?`, column, column), agentID, role)
		if err != nil {
			return msg, err
		}
		defer rows.Close()
		if rows.Next() {
			var data []byte
			if err := rows.Scan(&data); err != nil {
				return msg, err
			}
			if err := json.Unmarshal(data, &msg); err != nil {
				return msg, err
			}
		}
		if rows.Next() || msg.ID == "" || msg.Status != contract.MessageStatusDone ||
			len(msg.Parts) != 1 || msg.Parts[0].Text == nil || *msg.Parts[0].Text != text {
			return msg, fmt.Errorf("%s message: id=%q, status=%q, expected exactly one done row with text %q", role, msg.ID, msg.Status, text)
		}
		return msg, rows.Err()
	}
	var reply contract.Message
	for _, probe := range []struct{ role, text, id string }{
		{"user", appSendText, user}, {"assistant", appReplyText, ""},
	} {
		saved, err := read(server, "data", probe.role, probe.text)
		if err != nil {
			return fmt.Errorf("server: %w", err)
		}
		cached, err := read(cache, "json", probe.role, probe.text)
		if err != nil {
			return fmt.Errorf("app cache: %w", err)
		}
		if saved.ID != cached.ID || saved.Seq != cached.Seq || (probe.id != "" && saved.ID != probe.id) {
			return fmt.Errorf("uncorrelated %s message: server=%s/%d app=%s/%d POST=%s", probe.role, saved.ID, saved.Seq, cached.ID, cached.Seq, probe.id)
		}
		reply = saved
	}
	var runs, pending int
	var jobState string
	if err := server.QueryRowContext(ctx, `SELECT count(*) FROM runs WHERE thread_id=? AND status='completed'`, agentID).Scan(&runs); err != nil {
		return err
	}
	if err := cache.QueryRowContext(ctx, `SELECT count(*) FROM outbox`).Scan(&pending); err != nil {
		return err
	}
	if err := server.QueryRowContext(ctx, `SELECT state FROM jobs WHERE thread_id=? AND id=?`, agentID, user).Scan(&jobState); err != nil {
		return err
	}
	if runs != 1 || pending != 0 || jobState != "done" {
		return fmt.Errorf("completed runs=%d, pending outbox=%d, inbox job=%q", runs, pending, jobState)
	}
	var linked int
	if err := server.QueryRowContext(ctx, `SELECT count(*) FROM runs WHERE thread_id=? AND status='completed'
		AND json_extract(data,'$.sourceMessageID')=? AND json_extract(data,'$.messageID')=?`, agentID, user, reply.ID).Scan(&linked); err != nil {
		return err
	}
	if linked != 1 {
		return errors.New("completed run is not linked to the sent message and its reply")
	}
	return nil
}

func checkReadRequests(t *testing.T, base, token, db string) {
	t.Helper()
	client := &http.Client{Timeout: 3 * time.Second}
	const hidden = "hidden-old"
	for _, row := range []struct {
		thread, request, code, message string
		status                         int
		read                           int64
	}{
		{hidden, `{"seq":-1}`, "cursor", "Invalid read cursor.", 400, 0},
		{hidden, `{"seq":1.0}`, "invalid_request", "Invalid JSON request.", 400, 0},
		{hidden, `{"seq":9223372036854775808}`, "invalid_request", "Invalid JSON request.", 400, 0},
		{hidden, `{"seq":4,"extra":1}`, "invalid_request", "Invalid JSON request.", 400, 0},
		{hidden, `{"seq":4} {}`, "invalid_request", "Expected one JSON object.", 400, 0},
		{hidden, `{"seq":4}` + strings.Repeat(" ", 1<<20), "invalid_request", "Expected one JSON object.", 400, 0},
		{hidden, strings.Repeat(" ", 1<<20) + `{"seq":4}`, "invalid_request", "Invalid JSON request.", 400, 0},
		{"missing", `!`, "not_found", "Conversation not found.", 404, 0},
		{hidden, `null`, "", "", 200, 0},
		{hidden, `{"SEQ":-0,"ſEQ":3,"seq":null}`, "", "", 200, 3},
		{hidden, `{"seq":9223372036854775807}`, "", "", 200, 5},
		{hidden, `{"seq":1}`, "", "", 200, 5},
		{hidden, `{"seq":5}`, "", "", 200, 5},
	} {
		req, err := http.NewRequestWithContext(t.Context(), http.MethodPost, base+"/threads/"+row.thread+"/read", strings.NewReader(row.request))
		if err != nil {
			t.Fatal(err)
		}
		req.Header.Set("Authorization", "Bearer "+token)
		req.Header.Set("X-Polymux-Client", "polymux-kit")
		resp, err := client.Do(req)
		if err != nil {
			t.Fatal(err)
		}
		body, err := io.ReadAll(io.LimitReader(resp.Body, 1<<20))
		_ = resp.Body.Close()
		if err != nil || resp.StatusCode != row.status {
			t.Fatalf("read %.80q returned HTTP %d %s (%v), want %d", row.request, resp.StatusCode, body, err, row.status)
		}
		if row.code != "" {
			var got contract.Error
			if err := json.Unmarshal(body, &got); err != nil || got.Code != row.code || got.Message != row.message {
				t.Fatalf("read %.80q error response: %s (%v)", row.request, body, err)
			}
		} else {
			var got contract.Thread
			if err := json.Unmarshal(body, &got); err != nil || got.ID != hidden || got.LastReadSeq != row.read ||
				got.LastSeq != 5 || got.Task == nil || got.Task.Status != "done" || got.Runs == nil {
				t.Fatalf("read %.80q thread response: %s (%v)", row.request, body, err)
			}
		}
		assertServerRead(t, db, hidden, row.read)
	}
}

func assertServerRead(t *testing.T, file, thread string, want int64) {
	t.Helper()
	db, err := sql.Open("sqlite3", (&url.URL{Scheme: "file", Path: file, RawQuery: "mode=ro"}).String())
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	var read int64
	if err := db.QueryRowContext(t.Context(), `SELECT last_read_seq FROM threads WHERE id=?`, thread).Scan(&read); err != nil || read != want {
		t.Fatalf("server thread %q read cursor = %d, want %d (%v)", thread, read, want, err)
	}
}

func assertAppCache(t *testing.T, parent context.Context, dir string, want []contract.Thread, sidebar contract.SidebarSnapshot) {
	t.Helper()
	files, err := filepath.Glob(filepath.Join(dir, "server-*", "cache.sqlite"))
	if err != nil || len(files) != 1 {
		t.Fatalf("expected one packaged-app cache in %s: %v (%v)", dir, files, err)
	}
	cache, err := sql.Open("sqlite3", (&url.URL{Scheme: "file", Path: files[0], RawQuery: "mode=ro"}).String())
	if err != nil {
		t.Fatal(err)
	}
	defer cache.Close()
	ctx, cancel := context.WithTimeout(parent, 6*time.Second)
	defer cancel()
	ticker := time.NewTicker(100 * time.Millisecond)
	defer ticker.Stop()
	var data []byte
	var got []contract.Thread
	var layout contract.SidebarSnapshot
	var cursor int64
	var message contract.Message
	for {
		err := cache.QueryRowContext(ctx, `SELECT json FROM metadata WHERE key='threads'`).Scan(&data)
		if err == nil && json.Unmarshal(data, &got) == nil && len(got) == len(want) {
			err = cache.QueryRowContext(ctx, `SELECT json FROM metadata WHERE key='sidebar'`).Scan(&data)
			if err == nil && json.Unmarshal(data, &layout) == nil && reflect.DeepEqual(sidebar, layout) {
				err = cache.QueryRowContext(ctx, `SELECT m.json,c.seq FROM messages m JOIN cursors c USING(thread_id) WHERE m.id='saved-reply'`).Scan(&data, &cursor)
				if err == nil && json.Unmarshal(data, &message) == nil && cursor == 1 && reflect.DeepEqual(want[0].LastMessage, &message) {
					break
				}
			}
		}
		select {
		case <-ticker.C:
		case <-ctx.Done():
			t.Fatalf("packaged app didn't persist matching startup data: %s (%v)", data, err)
		}
	}
	for i, thread := range got {
		if thread.ID != want[i].ID || thread.LastSeq != want[i].LastSeq ||
			(i != 0 && thread.UnreadCount != want[i].UnreadCount) {
			t.Fatalf("packaged app persisted incompatible thread at index %d: %+v", i, thread)
		}
	}
	t.Logf("packaged app cached %d chats, sidebar cursor %d and replayed message %q at chat cursor %d", len(got), layout.Cursor, message.ID, cursor)
}

func seedAppSidebar(t *testing.T, db *store.Store, chat string) {
	t.Helper()
	ctx := t.Context()
	const stamp = "2020-01-01T00:00:00Z"
	if _, err := db.DB.ExecContext(ctx, `UPDATE sections SET created_at=?,updated_at=?`, stamp, stamp); err != nil {
		t.Fatal(err)
	}
	if _, err := db.DB.ExecContext(ctx, `INSERT INTO sections(id,name,position,created_at,updated_at) VALUES('probe-section','Startup section',-100,?,?)`, stamp, stamp); err != nil {
		t.Fatal(err)
	}
	if _, err := db.DB.ExecContext(ctx, `UPDATE threads SET section_id='probe-section',section_order=1.5 WHERE id=?`, chat); err != nil {
		t.Fatal(err)
	}
	if _, err := db.DB.ExecContext(ctx, `INSERT INTO sidebar_events(seq,actor_id,at,data) VALUES(42,'',0,'{}')`); err != nil {
		t.Fatal(err)
	}
}

func seedAppThreads(t *testing.T, db *store.Store) {
	t.Helper()
	ctx := t.Context()
	old := "2020-01-01T00:00:00Z"
	for _, row := range []struct {
		id, updated string
		pinned      *string
	}{{"hidden-old", old, nil}, {"invalid-date", "invalid", nil}, {"pinned-old", old, &old}} {
		if _, err := db.DB.ExecContext(ctx, `INSERT INTO threads(id,agent_id,title) VALUES(?,?,?)`, row.id, agentID, row.id); err != nil {
			t.Fatal(err)
		}
		if _, err := db.DB.ExecContext(ctx, `INSERT INTO thread_members(thread_id,agent_id,position) VALUES(?,?,0)`, row.id, agentID); err != nil {
			t.Fatal(err)
		}
		if _, err := db.DB.ExecContext(ctx, `INSERT INTO task_threads(thread_id,description,status,pinned_at,updated_at) VALUES(?,?,'done',?,?)`, row.id, "Probe task", row.pinned, row.updated); err != nil {
			t.Fatal(err)
		}
	}
	text := "Saved reply"
	message := contract.Message{ID: "saved-reply", ThreadID: agentID, Role: "assistant", Status: "done",
		CreatedAt: old, Parts: []contract.Part{{Kind: "text", Text: &text}}}
	if _, err := db.Append(ctx, contract.Event{ConversationID: agentID, Type: "message.done", CreatedAt: old}, &message); err != nil {
		t.Fatal(err)
	}
	for range 5 {
		if _, err := db.Append(ctx, contract.Event{ConversationID: "hidden-old", Type: contract.EventTypeMessageRead, CreatedAt: old}, nil); err != nil {
			t.Fatal(err)
		}
	}
}

type appRequest struct {
	path         string
	status       int
	cacheControl string
	after        string
	readSeq      int64
	send         contract.SendRequest
	body         []byte
}

type appReadKey struct{}
type appSendKey struct{}

func recordAppStartup(t *testing.T, target string, send bool) (*httptest.Server, <-chan appRequest) {
	t.Helper()
	upstream, err := url.Parse(target)
	if err != nil {
		t.Fatal(err)
	}
	proxy := httputil.NewSingleHostReverseProxy(upstream)
	proxy.FlushInterval = -1
	traffic := make(chan appRequest, 16)
	reported := make(chan struct{})
	signalReport := sync.OnceFunc(func() { close(reported) })
	proxy.ModifyResponse = func(resp *http.Response) error {
		req := resp.Request
		if req.Header.Get("X-Polymux-Client") != "polymux-kit" {
			return nil
		}
		path := req.URL.Path
		switch {
		case send && req.Method == http.MethodPut && path == "/client":
		case req.Method == http.MethodPost && (path == "/threads/"+agentID+"/read" || path == "/threads/"+agentID+"/messages"):
		case req.Method == http.MethodGet && (path == "/agents" || path == "/threads" || path == "/sidebar" || path == "/threads/"+agentID+"/events"):
		default:
			return nil
		}
		const limit = 1 << 20
		body, err := io.ReadAll(io.LimitReader(resp.Body, limit+1))
		_ = resp.Body.Close()
		if err != nil {
			return err
		}
		if len(body) > limit {
			return errors.New("startup fixture received an oversized response")
		}
		resp.Body = io.NopCloser(bytes.NewReader(body))
		readSeq, _ := req.Context().Value(appReadKey{}).(int64)
		send, _ := req.Context().Value(appSendKey{}).(contract.SendRequest)
		row := appRequest{path: path, status: resp.StatusCode, cacheControl: resp.Header.Get("Cache-Control"), after: req.URL.Query().Get("after"), readSeq: readSeq, send: send, body: body}
		select {
		case traffic <- row:
		default:
		}
		if path == "/client" {
			signalReport()
		}
		return nil
	}
	return httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		// The app starts its chat and check-in independently. Let the real
		// check-in reach the backend before forwarding the app's send.
		if send && r.Method == http.MethodPost && r.URL.Path == "/threads/"+agentID+"/messages" {
			select {
			case <-reported:
			case <-r.Context().Done():
				return
			}
		}
		if r.Method == http.MethodPost && (r.URL.Path == "/threads/"+agentID+"/read" || r.URL.Path == "/threads/"+agentID+"/messages") {
			body, err := io.ReadAll(http.MaxBytesReader(w, r.Body, 1<<20))
			_ = r.Body.Close()
			if err != nil {
				http.Error(w, "could not record chat request", http.StatusBadRequest)
				return
			}
			if strings.HasSuffix(r.URL.Path, "/read") {
				var read contract.ReadRequest
				_ = json.Unmarshal(body, &read)
				r = r.WithContext(context.WithValue(r.Context(), appReadKey{}, read.Seq))
			} else {
				var send contract.SendRequest
				_ = json.Unmarshal(body, &send)
				r = r.WithContext(context.WithValue(r.Context(), appSendKey{}, send))
			}
			r.Body = io.NopCloser(bytes.NewReader(body))
		}
		proxy.ServeHTTP(w, r)
	})), traffic
}
