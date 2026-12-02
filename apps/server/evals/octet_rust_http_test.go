//go:build darwin

package evals

import (
	"bufio"
	"bytes"
	"context"
	"encoding/json"
	"io"
	"log/slog"
	"net/http"
	"net/http/httptest"
	"os"
	"os/exec"
	"path/filepath"
	"reflect"
	"slices"
	"strings"
	"syscall"
	"testing"
	"time"

	"github.com/CarlvinceTan/polymux/apps/server/internal/agentruntime"
	"github.com/CarlvinceTan/polymux/apps/server/internal/contract"
	"github.com/CarlvinceTan/polymux/apps/server/internal/server"
	"github.com/CarlvinceTan/polymux/apps/server/internal/store"
)

func TestRustServerOctetHTTP(t *testing.T) {
	testRustServerOctetHTTP(t, false)
}

func TestRustServerOctetOverlap(t *testing.T) {
	testRustServerOctetHTTP(t, true)
}

func testRustServerOctetHTTP(t *testing.T, overlap bool) {
	t.Helper()
	binary, worker := os.Getenv("POLYMUX_RUST_SERVER"), os.Getenv("POLYMUX_OCTET_HOST")
	if binary == "" || worker == "" {
		t.Skip("set POLYMUX_RUST_SERVER and POLYMUX_OCTET_HOST to the experimental binaries")
	}
	var profile []byte
	type evidence struct {
		responses [3]string
		trace     []string
		provider  string
		job       string
	}
	var results [2][2]evidence
	for n, name := range []string{"go", "rust"} {
		if !t.Run(name, func(t *testing.T) {
			dir, err := filepath.EvalSymlinks(t.TempDir())
			if err != nil {
				t.Fatal(err)
			}
			db, err := store.Open(t.Context(), filepath.Join(dir, "db"))
			if err != nil {
				t.Fatal(err)
			}
			defer db.Close()
			def := agentruntime.Definition{Agent: contract.Agent{ID: agentID, Name: "Polly", Model: evalModel}, Tools: []string{}}
			if err := db.Register(t.Context(), []contract.Agent{def.Agent}); err != nil {
				t.Fatal(err)
			}
			jobs := [2]string{firstJob, "second-http-user"}
			inputs, replies := [2]string{freshInput, secondInput}, [2]string{firstReply, secondReply}
			var opened, release [2]chan struct{}
			var steps []Step
			for i := range jobs {
				opened[i], release[i] = make(chan struct{}), make(chan struct{})
				steps = append(steps, Step{Response: func(*ChatRequest) Response {
					close(opened[i])
					<-release[i]
					return TextReply(replies[i])
				}})
			}
			provider := StartEmulator(steps)
			defer provider.Close()
			var released [2]bool
			allow := func(i int) {
				if !released[i] {
					close(release[i])
					released[i] = true
				}
			}
			var base string
			var stop func()
			defer func() {
				for i := range jobs {
					allow(i)
				}
				if stop != nil {
					stop()
				}
			}()
			if n == 0 {
				api, err := server.New(t.Context(), db, server.Config{
					DataDir: dir, Model: evalModel, Definitions: []agentruntime.Definition{def},
					Factory: newOctetFactory(dir, provider.URL, evalModel), Log: slog.New(slog.NewTextHandler(io.Discard, nil)),
				})
				if err != nil {
					t.Fatal(err)
				}
				web := httptest.NewServer(api)
				base, stop = web.URL, func() { web.Close(); api.Close() }
			} else {
				base, stop = startRustAdmission(t, binary, worker, dir, provider.URL, profile)
			}
			checkAdmissionRollback(t, db, base)
			var prior []byte
			var clock string
			var firstUser json.RawMessage
			var review int64
			var nextCursor int64
			var nextStart time.Time
			record := func(i int, request contract.SendRequest, accepted string, start time.Time) {
				replay := postOctetText(t, base, request, http.StatusOK)
				if accepted != replay {
					t.Fatalf("retry changed the admitted message: %s vs %s", accepted, replay)
				}
				request.Text += " changed"
				conflict := postOctetText(t, base, request, http.StatusConflict)
				results[n][i].responses = [3]string{normalizeOctetEvent(t, accepted, start), normalizeOctetEvent(t, replay, start), conflict}
			}
			for i, id := range jobs {
				cursor, start := octetCursor(t, db), time.Now()
				request := contract.SendRequest{ID: id, Text: inputs[i], AttachmentIDs: []string{}}
				var accepted string
				if overlap && i == 1 {
					cursor, start = nextCursor, nextStart
				} else {
					accepted = postOctetText(t, base, request, http.StatusAccepted)
				}
				select {
				case <-opened[i]:
				case <-time.After(5 * time.Second):
					t.Fatalf("turn %d did not reach provider: %v", i+1, provider.Failures())
				}
				if accepted != "" {
					record(i, request, accepted, start)
				}
				if overlap && i == 0 {
					nextStart = time.Now()
					second := contract.SendRequest{ID: jobs[1], Text: inputs[1], AttachmentIDs: []string{}}
					secondAccepted := postOctetText(t, base, second, http.StatusAccepted)
					record(1, second, secondAccepted, nextStart)
					checkParkedSteer(t, db, jobs[0], jobs[1])
					if len(provider.Requests()) != 1 {
						t.Fatal("overlapping message reached the provider before first turn finished")
					}
					prior, err = os.ReadFile(filepath.Join(dir, "octet", "sess-1.jsonl"))
					if err != nil || len(prior) == 0 {
						t.Fatalf("first turn has no saved input: %v", err)
					}
				}
				ev := &results[n][i]
				var timing turnTiming
				ev.trace = readOctetTurn(t, base, cursor, start, "completed", &timing, func() { allow(i) })
				eventCount, jobCount := 11, i+1 // three admission events and eight execution events
				if overlap {
					jobCount = 2
					if i == 0 {
						eventCount = 14 // also the second user events and promoted run.start
						nextCursor = cursor + int64(eventCount)
						checkSteerEvents(t, ev.trace, jobs)
					} else {
						eventCount = 8 // second run.start was emitted before first idle
					}
				}
				if len(ev.trace) != eventCount || !slices.Equal(timing.deltas, []string{replies[i]}) {
					t.Fatalf("turn %d: events=%d deltas=%q", i+1, len(ev.trace), timing.deltas)
				}
				replay := fetchOctetEvents(t, base, cursor, start)
				duringHandoff := overlap && i == 0
				if len(replay) < len(ev.trace) || !duringHandoff && len(replay) != len(ev.trace) ||
					!slices.Equal(ev.trace, replay[:len(ev.trace)]) {
					t.Fatalf("turn %d live stream and replay differ", i+1)
				}
				ev.job = checkHTTPJob(t, db, id, inputs[i], replies[i], i+1, jobCount, !duringHandoff)
				next := checkReviewSchedule(t, db)
				if i == 0 {
					review = next
					admitted := time.Unix(review, 0).Add(-store.ReviewInterval)
					if admitted.Before(start.Truncate(time.Second)) || admitted.After(time.Now()) {
						t.Fatalf("review clock did not start at first admission: %v", admitted)
					}
					// Cross the admission second so replacing the review schedule is observable.
					if wait := time.Until(admitted.Add(time.Second)); !overlap && wait > 0 {
						time.Sleep(wait)
					}
				} else if next != review {
					t.Fatalf("second admission rescheduled review: %d to %d", review, next)
				}
				received := provider.Requests()
				if len(received) < i+1 || !overlap && len(received) != i+1 {
					t.Fatalf("turn %d: got %d provider requests", i+1, len(received))
				}
				req := received[i]
				if i == 0 && n == 0 {
					profile = requestProfile(t, req)
				}
				clock = normalizeDirectRequest(t, req, start, clock, freshInput)
				if i == 0 {
					firstUser = req.Messages[1].Content
				} else if !bytes.Equal(firstUser, req.Messages[1].Content) {
					t.Fatal("second request changed the first user message")
				}
				ev.provider = string(req.raw)
				if !duringHandoff {
					transcript := checkOctetTranscript(t, db, dir, i+1, freshInput)
					if !bytes.HasPrefix(transcript, prior) {
						t.Fatal("second turn replaced saved transcript bytes")
					}
					prior = transcript
				}
				t.Logf("turn %d: POST 202, retry 200, conflict 409; %d SSE events; job done; submission %d", i+1, len(ev.trace), i+2)
			}
			if err := provider.Done(); err != nil {
				t.Fatal(err)
			}
			if checkHTTPJob(t, db, jobs[0], inputs[0], replies[0], 1, len(jobs), true) != results[n][0].job {
				t.Fatal("second turn changed first job")
			}
		}) {
			return
		}
	}
	for i := range results[0] {
		goTurn, rustTurn := results[0][i], results[1][i]
		if goTurn.responses != rustTurn.responses || goTurn.provider != rustTurn.provider || goTurn.job != rustTurn.job ||
			!slices.Equal(goTurn.trace, rustTurn.trace) {
			for j := range min(len(goTurn.trace), len(rustTurn.trace)) {
				if goTurn.trace[j] != rustTurn.trace[j] {
					t.Fatalf("turn %d SSE event %d: Go %s; Rust %s", i+1, j, goTurn.trace[j], rustTurn.trace[j])
				}
			}
			t.Fatalf("turn %d mismatch: responses=%v provider=%v job=%v",
				i+1, goTurn.responses == rustTurn.responses, goTurn.provider == rustTurn.provider, goTurn.job == rustTurn.job)
		}
	}
	t.Log("matched both HTTP responses, provider requests, SSE replay, and persisted jobs without restarting")
}

func checkParkedSteer(t *testing.T, db *store.Store, parent, child string) {
	t.Helper()
	var state, delivery, parentID string
	var seq, runs int
	err := db.DB.QueryRow(`SELECT state,delivery,json_extract(input,'$.parentRunID'),enqueued_seq,
		(SELECT count(*) FROM runs WHERE job_id=jobs.id) FROM jobs WHERE id=?`, child).
		Scan(&state, &delivery, &parentID, &seq, &runs)
	if err != nil || state != "steer" || delivery != "steer" || parentID != RunID(parent, agentID) || seq != 2 || runs != 0 {
		t.Fatalf("overlap not parked: state=%q delivery=%q parent=%q seq=%d runs=%d (%v)", state, delivery, parentID, seq, runs, err)
	}
	t.Log("overlapping POST is parked as a steer with no run while the provider is blocked")
}

func checkSteerEvents(t *testing.T, trace []string, jobs [2]string) {
	t.Helper()
	var kinds []string
	for _, data := range trace {
		var event contract.Event
		if err := json.Unmarshal([]byte(data), &event); err != nil {
			t.Fatal(err)
		}
		kind := event.Type
		if event.Type == "run.start" && event.Run != nil {
			kind += ":" + event.Run.JobID
		}
		kinds = append(kinds, kind)
	}
	want := []string{"message.start", "message.done", "run.start:" + jobs[0], "run.update", "agent.presence",
		"message.start", "run.update", "message.start", "message.done", "message.delta",
		"message.done", "run.done", "run.start:" + jobs[1], "agent.presence"}
	if !slices.Equal(kinds, want) {
		t.Fatalf("overlap SSE ordering: %v, want %v", kinds, want)
	}
}

func postOctetText(t *testing.T, base string, body contract.SendRequest, status int, token ...string) string {
	t.Helper()
	return postOctetTextWith(t, http.DefaultClient, base, body, status, token...)
}

func postOctetTextWith(t *testing.T, client *http.Client, base string, body contract.SendRequest, status int, token ...string) string {
	t.Helper()
	ctx, cancel := context.WithTimeout(t.Context(), 4*time.Second)
	defer cancel()
	data, err := json.Marshal(body)
	if err != nil {
		t.Fatal(err)
	}
	req, err := http.NewRequestWithContext(ctx, http.MethodPost, base+"/threads/"+agentID+"/messages", bytes.NewReader(data))
	if err != nil {
		t.Fatal(err)
	}
	req.Header.Set("Content-Type", "application/json")
	octetBearer(req, token)
	resp, err := client.Do(req)
	if err != nil {
		t.Fatal(err)
	}
	defer resp.Body.Close()
	out, err := io.ReadAll(resp.Body)
	if err != nil || resp.StatusCode != status || resp.Header.Get("Content-Type") != "application/json" {
		t.Fatalf("POST status %s want %d: %s (%v)", resp.Status, status, out, err)
	}
	if status < 300 {
		var message contract.Message
		if err := json.Unmarshal(out, &message); err != nil || message.ID != body.ID || message.ThreadID != agentID ||
			message.Role != "user" || message.Status != "done" || store.Text(message) != body.Text {
			t.Fatalf("unexpected POST message: %s (%v)", out, err)
		}
	}
	return string(out)
}

func checkAdmissionRollback(t *testing.T, db *store.Store, base string) {
	t.Helper()
	cursor := octetCursor(t, db)
	_, err := db.DB.Exec(`CREATE TRIGGER fail_fixture_admission BEFORE INSERT ON events
		WHEN json_extract(NEW.data,'$.type')='run.start'
		BEGIN SELECT RAISE(ABORT,'fixture admission rollback'); END;`)
	if err != nil {
		t.Fatal(err)
	}
	request := contract.SendRequest{ID: firstJob, Text: freshInput, AttachmentIDs: []string{}}
	if body := postOctetText(t, base, request, http.StatusInternalServerError); !strings.Contains(body, `"code":"server"`) {
		t.Fatalf("wrong admission error: %s", body)
	}
	var rows int
	err = db.DB.QueryRow(`SELECT (SELECT count(*) FROM jobs)+(SELECT count(*) FROM messages)+
		(SELECT count(*) FROM runs)+(SELECT count(*) FROM proactivity)`).Scan(&rows)
	if err != nil || rows != 0 || octetCursor(t, db) != cursor || len(fetchOctetEvents(t, base, cursor, time.Now())) != 0 {
		t.Fatalf("admission rollback left rows=%d or advanced the journal (%v)", rows, err)
	}
	if _, err := db.DB.Exec("DROP TRIGGER fail_fixture_admission"); err != nil {
		t.Fatal(err)
	}
}

func checkHTTPJob(t *testing.T, db *store.Store, id, text, reply string, turn, jobs int, idle bool) string {
	t.Helper()
	ctx, cancel := context.WithTimeout(t.Context(), 3*time.Second)
	defer cancel()
	var request, state, delivery string
	var seq int
	for {
		if err := db.DB.QueryRowContext(ctx, `SELECT request,state,delivery,enqueued_seq FROM jobs WHERE id=?`, id).
			Scan(&request, &state, &delivery, &seq); err != nil {
			t.Fatal(err)
		}
		if state == "done" {
			break
		}
		select {
		case <-ctx.Done():
			t.Fatal("job did not settle")
		case <-time.After(10 * time.Millisecond):
		}
	}
	work, err := db.Work(ctx, id)
	if err != nil || work.Trigger != "message" || work.Routing != "mentions" || work.ParentRunID != nil || !reflect.DeepEqual(work.Targets, []string{agentID}) ||
		store.Text(work.Message) != text || seq != turn || delivery != "queue" {
		t.Fatalf("unexpected admitted work: %+v delivery=%q seq=%d (%v)", work, delivery, seq, err)
	}
	runID := RunID(id, agentID)
	run, err := db.Run(ctx, runID)
	if err != nil || run.Status != "completed" || run.Attempt != 1 || run.Outcome == nil || *run.Outcome != "reply" {
		t.Fatalf("unexpected completed run: %+v (%v)", run, err)
	}
	message, err := db.Message(ctx, "reply:"+runID)
	if err != nil || message.Status != "done" || store.Text(message) != reply || message.ReplyToID == nil || *message.ReplyToID != id {
		t.Fatalf("unexpected reply: %+v (%v)", message, err)
	}
	if got, ok := db.Submission(ctx, runID); !ok || got != int64(turn+1) {
		t.Fatalf("submission=%d %v, want %d", got, ok, turn+1)
	}
	var count, active int
	if err := db.DB.QueryRowContext(ctx, `SELECT (SELECT count(*) FROM jobs), json_extract(data,'$.active') FROM agents WHERE id=?`, agentID).
		Scan(&count, &active); err != nil || count != jobs || idle && active != 0 {
		t.Fatalf("jobs=%d active=%d (%v)", count, active, err)
	}
	return request
}

func checkReviewSchedule(t *testing.T, db *store.Store) int64 {
	t.Helper()
	var next int64
	var data string
	if err := db.DB.QueryRow("SELECT next_at,data FROM proactivity WHERE agent_id=?", agentID).Scan(&next, &data); err != nil {
		t.Fatal(err)
	}
	var settings contract.Proactivity
	if err := json.Unmarshal([]byte(data), &settings); err != nil || !settings.Enabled ||
		settings.IntervalSeconds != int64(store.ReviewInterval/time.Second) || settings.NextAt == nil ||
		*settings.NextAt != time.Unix(next, 0).UTC().Format(time.RFC3339) {
		t.Fatalf("unexpected review schedule: %d %s (%v)", next, data, err)
	}
	return next
}

func startRustAdmission(t *testing.T, binary, worker, dir, provider string, profile []byte) (string, func()) {
	t.Helper()
	return startRustHTTP(t, binary, worker, dir, provider, profile, "--octet-http")
}

func startRustHTTP(t *testing.T, binary, worker, dir, provider string, profile []byte, mode string) (string, func()) {
	t.Helper()
	config := filepath.Join(dir, "runtime-profile.json")
	if err := os.WriteFile(config, profile, 0600); err != nil {
		t.Fatal(err)
	}
	cmd := exec.CommandContext(t.Context(), binary, "--fixture", filepath.Join(dir, "db"), agentID, mode, worker, provider, evalModel, config)
	cmd.SysProcAttr = &syscall.SysProcAttr{Setpgid: true}
	cmd.Stderr = os.Stderr
	out, err := cmd.StdoutPipe()
	if err != nil {
		t.Fatal(err)
	}
	if err := cmd.Start(); err != nil {
		t.Fatal(err)
	}
	stop := func() { killGroup(t, cmd.Process.Pid); _ = cmd.Wait() }
	ready := make(chan string, 1)
	go func() {
		line, _ := bufio.NewReader(out).ReadString('\n')
		ready <- line
	}()
	select {
	case line := <-ready:
		var info struct{ Address string }
		if err := json.Unmarshal([]byte(line), &info); err == nil && info.Address != "" {
			scheme := "http://"
			if mode == "--octet-https-auth" {
				scheme = "https://"
			}
			return scheme + info.Address, stop
		}
		stop()
		t.Fatalf("invalid Rust fixture readiness: %q", line)
	case <-time.After(5 * time.Second):
		stop()
		t.Fatal("Rust HTTP admission fixture did not start on an empty inbox")
	}
	return "", nil
}
