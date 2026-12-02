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
			for i, id := range jobs {
				cursor, start := octetCursor(t, db), time.Now()
				request := contract.SendRequest{ID: id, Text: inputs[i], AttachmentIDs: []string{}}
				accepted := postOctetText(t, base, request, http.StatusAccepted)
				select {
				case <-opened[i]:
				case <-time.After(5 * time.Second):
					t.Fatalf("turn %d did not reach provider: %v", i+1, provider.Failures())
				}
				replay := postOctetText(t, base, request, http.StatusOK)
				if accepted != replay {
					t.Fatalf("retry changed the admitted message: %s vs %s", accepted, replay)
				}
				request.Text += " changed"
				conflict := postOctetText(t, base, request, http.StatusConflict)
				if n == 1 && i == 0 {
					request.ID = "overlap-not-admitted"
					if body := postOctetText(t, base, request, http.StatusConflict); !strings.Contains(body, `"code":"fixture_busy"`) {
						t.Fatalf("wrong overlap rejection: %s", body)
					}
				}
				ev := &results[n][i]
				ev.responses = [3]string{normalizeOctetEvent(t, accepted, start), normalizeOctetEvent(t, replay, start), conflict}
				var timing turnTiming
				ev.trace = readOctetTurn(t, base, cursor, start, "completed", &timing, func() { allow(i) })
				const eventCount = 11 // three admission events and eight execution events
				if len(ev.trace) != eventCount || !slices.Equal(timing.deltas, []string{replies[i]}) {
					t.Fatalf("turn %d: events=%d deltas=%q", i+1, len(ev.trace), timing.deltas)
				}
				if !slices.Equal(ev.trace, fetchOctetEvents(t, base, cursor, start)) {
					t.Fatalf("turn %d live stream and replay differ", i+1)
				}
				ev.job = checkHTTPJob(t, db, id, inputs[i], replies[i], i+1, i+1)
				next := checkReviewSchedule(t, db)
				if i == 0 {
					review = next
					admitted := time.Unix(review, 0).Add(-store.ReviewInterval)
					if admitted.Before(start.Truncate(time.Second)) || admitted.After(time.Now()) {
						t.Fatalf("review clock did not start at first admission: %v", admitted)
					}
					// Cross the admission second so replacing the review schedule is observable.
					if wait := time.Until(admitted.Add(time.Second)); wait > 0 {
						time.Sleep(wait)
					}
				} else if next != review {
					t.Fatalf("second admission rescheduled review: %d to %d", review, next)
				}
				received := provider.Requests()
				if len(received) != i+1 {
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
				transcript := checkOctetTranscript(t, db, dir, i+1, freshInput)
				if !bytes.HasPrefix(transcript, prior) {
					t.Fatal("second turn replaced saved transcript bytes")
				}
				prior = transcript
				t.Logf("turn %d: POST 202, retry 200, conflict 409; %d SSE events; job done; submission %d", i+1, len(ev.trace), i+2)
			}
			if err := provider.Done(); err != nil {
				t.Fatal(err)
			}
			if checkHTTPJob(t, db, jobs[0], inputs[0], replies[0], 1, len(jobs)) != results[n][0].job {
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

func postOctetText(t *testing.T, base string, body contract.SendRequest, status int) string {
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
	resp, err := http.DefaultClient.Do(req)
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

func checkHTTPJob(t *testing.T, db *store.Store, id, text, reply string, turn, jobs int) string {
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
	if err != nil || work.Trigger != "message" || work.Routing != "mentions" || !reflect.DeepEqual(work.Targets, []string{agentID}) ||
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
		Scan(&count, &active); err != nil || count != jobs || active != 0 {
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
	config := filepath.Join(dir, "runtime-profile.json")
	if err := os.WriteFile(config, profile, 0600); err != nil {
		t.Fatal(err)
	}
	cmd := exec.CommandContext(t.Context(), binary, "--fixture", filepath.Join(dir, "db"), agentID, "--octet-http", worker, provider, evalModel, config)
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
			return "http://" + info.Address, stop
		}
		stop()
		t.Fatalf("invalid Rust fixture readiness: %q", line)
	case <-time.After(5 * time.Second):
		stop()
		t.Fatal("Rust HTTP admission fixture did not start on an empty inbox")
	}
	return "", nil
}
