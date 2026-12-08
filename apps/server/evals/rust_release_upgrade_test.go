//go:build darwin && arm64

package evals

import (
	"context"
	"crypto/sha256"
	"database/sql"
	"encoding/json"
	"errors"
	"fmt"
	"net"
	"net/http"
	"net/url"
	"os"
	"os/exec"
	"path/filepath"
	"reflect"
	"strconv"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/CarlvinceTan/polymux/apps/server/internal/agentruntime"
	"github.com/CarlvinceTan/polymux/apps/server/internal/contract"
)

func TestRustReleaseUpgradeGate(t *testing.T) {
	if os.Getenv("POLYMUX_TEST_RELEASE_UPGRADE") != "1" {
		t.Skip("set POLYMUX_TEST_RELEASE_UPGRADE=1 for the disposable release-package and launchd probe")
	}
	signer := localFixtureSigner(t)
	previous := signer.releaseCLI(t, "POLYMUX_GO_RELEASE_PREVIOUS")
	goNext := signer.releaseCLI(t, "POLYMUX_GO_SERVER")
	rustNext := signer.releaseCLI(t, "POLYMUX_RUST_SERVER")
	if hostCommand(t, previous, "version") == hostCommand(t, goNext, "version") {
		t.Fatal("Go release control needs two distinct build stamps")
	}
	worker := os.Getenv("POLYMUX_OCTET_HOST")
	if worker == "" {
		t.Fatal("set POLYMUX_OCTET_HOST to the Polymux Octet worker")
	}
	for _, tc := range []struct {
		name, file, runtime string
		rollback, migrate   bool
	}{
		{name: "GoActivate", file: goNext, runtime: "PiG"},
		{name: "GoRollback", file: goNext, runtime: "PiG", rollback: true},
		{name: "RustActivate", file: rustNext, runtime: "Octet"},
		{name: "RustRollback", file: rustNext, runtime: "Octet", rollback: true},
		{name: "RustContinuePiG", file: rustNext, runtime: "Octet", migrate: true},
		{name: "RustRollbackPiG", file: rustNext, runtime: "Octet", rollback: true, migrate: true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			signer.runReleaseUpgrade(t, previous, serveBinary{file: tc.file, runtime: tc.runtime}, worker, tc.rollback, tc.migrate, nil)
		})
	}
	t.Run("RustContinuePiGTool", func(t *testing.T) {
		oracle := &releaseHistory{tool: &toolHistory{}}
		signer.runReleaseUpgrade(t, previous, serveBinary{file: goNext, runtime: "PiG"}, worker, false, false, oracle)
		signer.runReleaseUpgrade(t, previous, serveBinary{file: rustNext, runtime: "Octet"}, worker, false, true, oracle)
	})
	t.Run("RustContinuePiGMultiCall", func(t *testing.T) {
		oracle := &releaseHistory{tool: &toolHistory{batches: 1}}
		signer.runReleaseUpgrade(t, previous, serveBinary{file: goNext, runtime: "PiG"}, worker, false, false, oracle)
		signer.runReleaseUpgrade(t, previous, serveBinary{file: rustNext, runtime: "Octet"}, worker, false, true, oracle)
	})
	t.Run("RustContinuePiGSuccessiveBatches", func(t *testing.T) {
		oracle := &releaseHistory{tool: &toolHistory{batches: 2}}
		signer.runReleaseUpgrade(t, previous, serveBinary{file: goNext, runtime: "PiG"}, worker, false, false, oracle)
		signer.runReleaseUpgrade(t, previous, serveBinary{file: rustNext, runtime: "Octet"}, worker, false, true, oracle)
	})
	t.Run("RustContinuePiGImage", func(t *testing.T) {
		oracle := &releaseHistory{image: newImageHistory(t)}
		signer.runReleaseUpgrade(t, previous, serveBinary{file: goNext, runtime: "PiG"}, worker, false, false, oracle)
		signer.runReleaseUpgrade(t, previous, serveBinary{file: rustNext, runtime: "Octet"}, worker, false, true, oracle)
	})
	t.Run("RustRefuseRollbackAfterTurn", func(t *testing.T) {
		signer.runReleaseUpgrade(t, previous, serveBinary{file: rustNext, runtime: "Octet"}, worker, false, true,
			&releaseHistory{refuseRollback: true})
	})
	t.Run("RustHandbackText", func(t *testing.T) {
		signer.runReleaseUpgrade(t, previous, serveBinary{file: rustNext, runtime: "Octet"}, worker, false, true,
			&releaseHistory{refuseRollback: true, handbackCLI: goNext})
	})
	t.Run("RustHandbackPiGImage", func(t *testing.T) {
		signer.runReleaseUpgrade(t, previous, serveBinary{file: rustNext, runtime: "Octet"}, worker, false, true,
			&releaseHistory{image: newImageHistory(t), refuseRollback: true, handbackCLI: goNext})
	})
	t.Run("RustHandbackFreshText", func(t *testing.T) {
		signer.runReleaseUpgrade(t, previous, serveBinary{file: rustNext, runtime: "Octet"}, worker, false, false,
			&releaseHistory{refuseRollback: true, handbackCLI: goNext})
	})
	t.Run("RustRefuseUnacceptedHandback", func(t *testing.T) {
		signer.runReleaseUpgrade(t, previous, serveBinary{file: rustNext, runtime: "Octet"}, worker, false, true,
			&releaseHistory{refuseRollback: true, handbackCLI: goNext, dropResult: true})
	})
}

type releaseHistory struct {
	tool           *toolHistory
	image          *imageHistory
	refuseRollback bool
	handbackCLI    string
	dropResult     bool
}

type toolHistory struct {
	batches   int
	goContext []toolHistoryMessage
}

type toolHistoryMessage struct {
	Role, Text, ResultID string
	Calls                []toolHistoryCall
}

type toolHistoryCall struct {
	ID, Type string
	Function struct {
		Name, Arguments string
	}
}

const (
	historyCall = "pig-history-call"
	historyArgs = `{"shared":false,"query":"disposable history"}`
)

type historyTool struct {
	ScriptedTool
	file, result string
}

func (h *toolHistory) fixture() [][]historyTool {
	if h.batches == 0 {
		return [][]historyTool{{{ScriptedTool: ScriptedTool{historyCall, "recall_memory", historyArgs}, result: "[]"}}}
	}
	return [][]historyTool{
		{
			{ScriptedTool{"pig-batch-z", "read", `{"path":"first.txt","offset":1}`}, "first.txt", "first result"},
			{ScriptedTool{"pig-batch-a", "read", `{"path":"second.txt","limit":1}`}, "second.txt", "second result"},
		},
		{
			{ScriptedTool{"pig-next-y", "read", `{"path":"third.txt","limit":1}`}, "third.txt", "third result"},
			{ScriptedTool{"pig-next-b", "read", `{"path":"fourth.txt","offset":1}`}, "fourth.txt", "fourth result"},
		},
	}[:h.batches]
}

func toolContext(req *ChatRequest, fixtureTexts ...string) ([]toolHistoryMessage, error) {
	var history []toolHistoryMessage
	for _, msg := range req.Messages {
		if msg.Role == "system" || msg.Role == "developer" {
			continue
		}
		entry := toolHistoryMessage{Role: msg.Role, Text: contentText(msg.Content), ResultID: msg.ToolCallID}
		if msg.Role == "user" {
			// Go and Rust prepend different host context (clock, peers, policy).
			for _, text := range fixtureTexts {
				prefix, ok := strings.CutSuffix(entry.Text, text)
				if !ok {
					continue
				}
				for _, prior := range fixtureTexts {
					if strings.Contains(prefix, prior) {
						return nil, fmt.Errorf("provider user prefix duplicated fixture history: %q", prior)
					}
				}
				entry.Text = text
				break
			}
		}
		if len(msg.ToolCalls) != 0 {
			if err := json.Unmarshal(msg.ToolCalls, &entry.Calls); err != nil {
				return nil, err
			}
		}
		history = append(history, entry)
	}
	return history, nil
}

func (signer fixtureSigner) runReleaseUpgrade(t *testing.T, previous string, candidate serveBinary, worker string, rollback, migrate bool, history *releaseHistory) {
	t.Helper()
	home := absoluteOctetPath(t, t.TempDir())
	data := filepath.Join(home, "data")
	seedServeAgent(t, data)
	var tool *toolHistory
	var image *imageHistory
	var batches [][]historyTool
	var toolCount int
	if history != nil {
		tool, image = history.tool, history.image
	}
	if tool != nil {
		batches = tool.fixture()
		agents := []agentruntime.Definition{{
			Agent: contract.Agent{ID: agentID, Name: "Serve probe", Model: evalModel},
			Tools: []string{batches[0][0].Name},
		}}
		if tool.batches != 0 {
			dir := filepath.Join(data, "agents", agentID)
			if err := os.MkdirAll(dir, 0700); err != nil {
				t.Fatal(err)
			}
			for _, batch := range batches {
				for _, call := range batch {
					if err := os.WriteFile(filepath.Join(dir, call.file), []byte(call.result), 0600); err != nil {
						t.Fatal(err)
					}
				}
			}
		}
		body, err := json.Marshal(agents)
		if err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(filepath.Join(data, "agents.json"), body, 0600); err != nil {
			t.Fatal(err)
		}
	}
	historyAgent := agentID
	if candidate.runtime == "Octet" && !migrate {
		// On the non-migration cases, leave the Octet worker's chat fresh.
		historyAgent = "release-history"
		addReleaseHistoryAgent(t, data, historyAgent)
	}
	installed := filepath.Join(home, "polymux")
	hostCommand(t, "/usr/bin/install", "-m", "0755", previous, installed)
	signer.verify(t, installed)
	const beforeReply = "From the packaged incumbent."
	const beforeText = "Check persisted history across the update."
	const resumeText = "Continue after refusing the unsafe rollback."
	const resumeReply = "The complete conversation is still available."
	const resumeID = "after-rollback-refusal"
	const handbackID = "release-handback-queued-turn"
	refuseRollback := history != nil && history.refuseRollback
	handback := history != nil && history.handbackCLI != ""
	freshHandback := handback && !migrate
	afterText, afterReply := "Check the verified executable.", "Admission reopened after the update."
	if freshHandback {
		afterText, afterReply = "Keep  both spaces.\n雪", "Both spaces stay.  Café ☕"
	}
	dropResult := history != nil && history.dropResult
	queuedHandback := handback && !dropResult
	if dropResult {
		wrapper := filepath.Join(home, "drop-final-result")
		worker = "'" + strings.ReplaceAll(absoluteOctetPath(t, worker), "'", "'\\''") + "'"
		body := "#!/bin/sh\ncase \"${1:-}\" in\n  --import-pig|--export-handback) exec " + worker + " \"$@\" ;;\nesac\n" +
			worker + " \"$@\" | /usr/bin/sed -l '/\"type\":\"final_result\"/d'\n"
		if err := os.WriteFile(wrapper, []byte(body), 0700); err != nil {
			t.Fatal(err)
		}
		worker = wrapper
	}
	marker := filepath.Join(data, "maintenance")
	var steps []Step
	var verify func(*ChatRequest) error
	for _, batch := range batches {
		var calls []ScriptedTool
		for _, call := range batch {
			calls = append(calls, call.ScriptedTool)
		}
		steps = append(steps, Fixed(verify, Response{Kind: "tool", ToolBatch: calls}))
		toolCount += len(calls)
		verify = func(req *ChatRequest) error {
			for _, call := range batch {
				result, ok := toolMessage(req, call.ID)
				if !ok || contentText(result.Content) != call.result {
					history, _ := toolContext(req)
					return fmt.Errorf("incumbent did not return the expected %s result: %+v", call.ID, history)
				}
			}
			return nil
		}
	}
	steps = append(steps, Fixed(verify, TextReply(beforeReply)))
	beforeCalls := len(steps)
	afterResponse := TextReply(afterReply)
	opened, release := make(chan struct{}), make(chan struct{})
	releaseTurn := sync.OnceFunc(func() { close(release) })
	if queuedHandback {
		afterResponse = HoldReply(afterReply, release, func() { close(opened) }, nil)
	}
	steps = append(steps, Fixed(func(req *ChatRequest) error {
		if _, err := os.Lstat(marker); !os.IsNotExist(err) {
			return fmt.Errorf("provider contacted before admission reopened: %v", err)
		}
		if tool != nil || image != nil {
			return nil // Compare the captured request on the test goroutine.
		}
		if migrate {
			return checkReleaseText(req, beforeText, beforeReply, afterText)
		}
		return nil
	}, afterResponse))
	if refuseRollback {
		steps = append(steps, Fixed(func(req *ChatRequest) error {
			if _, err := os.Lstat(marker); !os.IsNotExist(err) {
				return fmt.Errorf("provider called before Go reopened admission: %v", err)
			}
			if freshHandback {
				var assists []string
				for _, msg := range req.Messages {
					text := contentText(msg.Content)
					if strings.Contains(text, beforeText) || strings.Contains(text, beforeReply) {
						return errors.New("fresh Rust handback borrowed the unrelated Go session")
					}
					if msg.Role == "assistant" {
						assists = append(assists, text)
					}
				}
				if !reflect.DeepEqual(assists, []string{afterReply}) {
					return fmt.Errorf("fresh Rust assistant context changed: %q", assists)
				}
				return checkReleaseText(req, afterText, afterReply, resumeText)
			}
			return checkReleaseText(req, beforeText, beforeReply, afterText, afterReply, resumeText)
		}, TextReply(resumeReply)))
	}
	provider := StartEmulator(steps)
	t.Cleanup(provider.Close)
	t.Cleanup(releaseTurn)
	if image != nil {
		image.configure(t, data, provider.URL)
	}
	socket, err := net.Listen("tcp4", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	address := socket.Addr().String()
	socket.Close()
	domain := "gui/" + strconv.Itoa(os.Getuid())
	label := serveJobLabel("release")
	bin := serveBinary{file: installed, runtime: "PiG", env: []string{"POLYMUX_LISTEN=" + address},
		flags: []string{"--device-listen", "127.0.0.1:0", "--public-listen", "127.0.0.1:0"}}
	target, log := startServeJob(t, domain, label, bin, home, data, filepath.Join(home, "logs"), provider.URL)
	pid, endpoint := awaitServeJob(t, target, log, 0, 1)
	owner := serveOwner(t, data)
	client := &http.Client{Timeout: 5 * time.Second}
	defer client.CloseIdleConnections()
	checkServe(t, client, endpoint, owner, bin)
	dbURL := (&url.URL{Scheme: "file", Path: filepath.Join(data, "polymux.db"), RawQuery: "mode=ro&_busy_timeout=500"}).String()
	db, err := sql.Open("sqlite3", dbURL)
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	session := func() string {
		t.Helper()
		var path string
		if err := db.QueryRow("SELECT path FROM sessions WHERE agent_id=?", agentID).Scan(&path); err != nil {
			t.Fatal(err)
		}
		return path
	}
	toolStarts := func() int {
		t.Helper()
		var count int
		if err := db.QueryRow(`SELECT count(*) FROM events WHERE thread_id=? AND json_extract(data,'$.type')='tool.start'`, agentID).Scan(&count); err != nil {
			t.Fatal(err)
		}
		return count
	}
	post := func(agent, id, text string, status int, attachments ...string) {
		t.Helper()
		body, _ := json.Marshal(contract.SendRequest{ID: id, Text: text, AttachmentIDs: append([]string{}, attachments...)})
		serveRequest(t, client, "POST", endpoint+"/threads/"+agent+"/messages", owner, string(body), status).Body.Close()
	}
	send := func(agent, id, text string, attachments ...string) serveTurn {
		t.Helper()
		post(agent, id, text, 202, attachments...)
		return awaitServeTurn(t, db, id, "completed", "done")
	}
	script := absoluteOctetPath(t, "../../../scripts/lib/drain.sh")
	plist := filepath.Join(home, label+".plist")
	candidatePlist := plist
	if candidate.runtime == "Octet" {
		candidatePlist = filepath.Join(home, "candidate.plist")
		hostCommand(t, "/bin/cp", plist, candidatePlist)
		hostCommand(t, "/usr/bin/plutil", "-remove", "EnvironmentVariables.POLYMUX_AGENTS", candidatePlist)
		flags := []string{"--octet-worker", absoluteOctetPath(t, worker), "--octet-agent", agentID}
		if migrate {
			flags = append(flags, "--import-pig")
		}
		for i, arg := range flags {
			key := fmt.Sprintf("ProgramArguments.%d", i+2+len(bin.flags))
			hostCommand(t, "/usr/bin/plutil", "-insert", key, "-string", arg, candidatePlist)
		}
	}
	env := []string{
		"HOME=" + home, "PATH=/usr/bin:/bin:/usr/sbin:/sbin",
		"POLYMUX_TOKEN_FILE=" + filepath.Join(data, "devices", "local-token"),
	}
	env = append(env, guardEnv()...)
	run := func(body string) ([]byte, error) {
		t.Helper()
		const setup = `. "$1"
DOMAIN=$2 LABEL=$3 PLIST=$4
candidate=$5 endpoint=$6 installed=$7 previous=$8 data=$9
candidate_plist=${10}
trap cancel_drain EXIT
`
		ctx, cancel := context.WithTimeout(t.Context(), 90*time.Second)
		defer cancel()
		cmd := exec.CommandContext(ctx, "/bin/sh", "-eu", "-c", setup+body, "release-upgrade", script,
			domain, label, plist, candidate.file, endpoint, installed, previous, data, candidatePlist)
		cmd.Env = env
		return cmd.CombinedOutput()
	}

	const incumbentTurn = "before-release-update"
	var attachments []string
	if image != nil {
		attachments = []string{image.upload(t, client, endpoint, owner, data)}
	}
	first := send(historyAgent, incumbentTurn, beforeText, attachments...)
	// A tool turn can put a non-text part first in the visible reply.
	if (tool == nil && first.text != beforeReply) || provider.Count() != beforeCalls {
		t.Fatalf("incumbent turn failed: %+v, calls=%d: %v", first, provider.Count(), provider.Done())
	}
	if tool != nil && toolStarts() != toolCount {
		t.Fatalf("incumbent did not dispatch exactly %d tools", toolCount)
	}
	if image != nil {
		image.check(t, provider.Requests()[0], "PiG", beforeText)
	}
	var pigPath string
	if migrate {
		pigPath = session()
		if !strings.HasPrefix(pigPath, "durable:") {
			t.Fatalf("incumbent did not create a PiG transcript: %s", pigPath)
		}
	}
	const premature = `"$candidate" drain --url "$endpoint" --status --ready`
	if out, err := run(premature); err == nil || !strings.Contains(string(out), "candidate admission is not sealed") {
		t.Fatalf("candidate CLI accepted unsealed admission as ready: %v: %s", err, out)
	}
	// Same gate as install.sh; the disposable Rust plist supplies its opt-in worker.
	const gate = `drain_server "$candidate" "$endpoint" || exit 75
`
	if out, err := run(gate + replaceRelease); err != nil {
		logged, _ := os.ReadFile(log)
		t.Fatalf("%s release candidate did not install and verify: %v: %s\n%s", candidate.runtime, err, out, logged)
	}
	hostCommand(t, "/usr/bin/cmp", installed, candidate.file)
	signer.verify(t, installed)
	update, err := os.ReadFile(marker)
	if err != nil || len(update) == 0 || serveOwner(t, data) != owner {
		t.Fatalf("verified candidate did not retain the seal and owner: %v", err)
	}
	awaitJobExit(t, pid, time.Now().Add(3*time.Second))
	ready := serveRequest(t, client, "GET", endpoint+"/health", owner, "", 200)
	var info struct {
		Runtime     string
		Maintenance activationStatus
	}
	if err := json.NewDecoder(ready.Body).Decode(&info); err != nil || info.Runtime != candidate.runtime ||
		info.Maintenance.State != "ready" || info.Maintenance.Active != 0 || info.Maintenance.Blocked != 0 {
		t.Fatalf("release candidate not sealed: %+v (%v)", info, err)
	}
	ready.Body.Close()
	refused := serveRequest(t, client, "POST", endpoint+"/threads/"+agentID+"/messages", owner,
		`{"id":"release-sealed-write","text":"Do not admit this.","attachmentIDs":[]}`, 503)
	refused.Body.Close()
	if provider.Count() != beforeCalls {
		t.Fatal("sealed candidate contacted the provider")
	}
	if migrate && session() != pigPath {
		t.Fatal("sealed Rust replaced the Go pointer before activation")
	}
	sourceDigest := func() [32]byte {
		t.Helper()
		original, err := os.ReadFile(filepath.Join(data, "durable.db"))
		if err != nil {
			t.Fatal(err)
		}
		return sha256.Sum256(original)
	}
	var beforeDigest [32]byte
	if migrate && !rollback {
		beforeDigest = sourceDigest()
	}
	const wrongID = `"$candidate" drain --url "$endpoint" --id stale-release-update --cancel`
	if out, err := run(wrongID); err == nil || !strings.Contains(string(out), "HTTP 409") {
		t.Fatalf("candidate CLI accepted a foreign update ID: %v: %s", err, out)
	}
	if candidate.runtime == "Octet" {
		for _, option := range []string{"--build wrong-build", "--ready", "--build=", "--ready=false"} {
			out, err := run(`"$candidate" drain --url "$endpoint" --id "$(cat "$data/maintenance")" --cancel ` + option)
			if got, readErr := os.ReadFile(marker); readErr != nil || string(got) != string(update) {
				t.Fatalf("rejected --cancel %s changed the seal: %v; CLI: %v: %s", option, readErr, err, out)
			}
			if err == nil || !strings.Contains(string(out), "--cancel cannot be used with --build or --ready") {
				t.Fatalf("invalid --cancel %s: %v: %s", option, err, out)
			}
			serveRequest(t, client, "POST", endpoint+"/threads/"+agentID+"/messages", owner,
				`{"id":"release-still-sealed","text":"Do not admit this.","attachmentIDs":[]}`, 503).Body.Close()
		}
		t.Log("invalid Rust cancel flags left the original update marker and HTTP write seal intact")
	}
	t.Logf("%s package: candidate CLI sealed Go; extracted executable passed sealed readiness and PID stability", candidate.runtime)

	const restore = `rollback_server "$previous" "$installed" "$data" "$endpoint"`
	const activate = `DRAIN_ID=$(cat "$data/maintenance")
DRAIN_BINARY=$candidate DRAIN_URL=$endpoint DRAIN_STOPPED=1
resume_drain
`
	expected := candidate
	if rollback {
		if out, err := run(restore); err != nil {
			t.Fatalf("production rollback helper failed for the packaged candidate: %v: %s", err, out)
		}
		expected = serveBinary{file: previous, runtime: "PiG"}
	} else if out, err := run(activate); err != nil {
		t.Fatalf("candidate drain CLI failed to activate the sealed candidate: %v: %s", err, out)
	}
	hostCommand(t, "/usr/bin/cmp", installed, expected.file)
	signer.verify(t, installed)
	if _, err := os.Lstat(marker); !os.IsNotExist(err) || serveOwner(t, data) != owner {
		t.Fatalf("upgrade did not reopen admission with the original owner: %v", err)
	}
	checkServe(t, client, endpoint, owner, expected)
	if got := awaitServeTurn(t, db, incumbentTurn, "completed", "done"); got != first {
		t.Fatalf("upgrade changed incumbent history: got %+v, want %+v", got, first)
	}
	const afterID = "after-release-update"
	var got serveTurn
	if queuedHandback {
		post(agentID, afterID, afterText, 202)
		select {
		case <-opened:
		case <-time.After(8 * time.Second):
			t.Fatal("Rust did not reach the held provider turn")
		}
		serveRequest(t, client, "POST", endpoint+"/maintenance", owner,
			`{"id":"`+handbackID+`","action":"begin"}`, 200).Body.Close()
		post(agentID, resumeID, resumeText, 202)
		var queue string
		if err := db.QueryRowContext(t.Context(), `SELECT state FROM jobs WHERE id=?`, resumeID).Scan(&queue); err != nil || queue != "queued" {
			t.Fatalf("next turn was not queued during drain: %q (%v)", queue, err)
		}
		releaseTurn()
		got = awaitServeTurn(t, db, afterID, "completed", "done")
	} else if dropResult {
		post(agentID, afterID, afterText, 202)
		got = awaitServeTurn(t, db, afterID, "failed", "done")
		if got.reply != "error" {
			t.Fatalf("host did not record the lost final result as a failed reply: %+v", got)
		}
	} else {
		got = send(agentID, afterID, afterText)
	}
	providerErr := provider.Done()
	if refuseRollback {
		providerErr = provider.DoneAllowExtra()
	}
	if (!dropResult && got.text != afterReply) || provider.Count() != beforeCalls+1 || providerErr != nil {
		t.Fatalf("upgrade did not restore working admission: %+v, calls=%d: %v", got, provider.Count(), providerErr)
	}
	if tool != nil {
		if toolStarts() != toolCount {
			t.Fatal("cutover or follow-up redispatched a historical tool")
		}
		history, err := toolContext(provider.Requests()[beforeCalls], beforeText, afterText, beforeReply)
		if err != nil {
			t.Fatal(err)
		}
		if candidate.runtime == "PiG" {
			n := toolCount + len(batches) + 1
			if len(history) != n+2 || history[0].Role != "user" || history[0].Text != beforeText ||
				history[n].Role != "assistant" || history[n].Text != beforeReply ||
				history[n+1].Role != "user" || history[n+1].Text != afterText {
				t.Fatalf("unexpected PiG follow-up context: %+v", history)
			}
			index := 1
			for _, batch := range batches {
				assistant := history[index]
				if assistant.Role != "assistant" || len(assistant.Calls) != len(batch) {
					t.Fatalf("unexpected PiG tool batch grouping: %+v", history)
				}
				index++
				for i, want := range batch {
					call, result := assistant.Calls[i], history[index+i]
					if call.ID != want.ID || call.Type != "function" || call.Function.Name != want.Name ||
						call.Function.Arguments != want.Arguments ||
						result.Role != "tool" || result.ResultID != want.ID || result.Text != want.result {
						t.Fatalf("unexpected PiG tool batch: %+v", history)
					}
				}
				index += len(batch)
			}
			tool.goContext = history
			t.Logf("Go provider oracle: %+v", history)
		} else if !reflect.DeepEqual(history, tool.goContext) {
			t.Fatalf("Rust follow-up context = %+v; Go = %+v", history, tool.goContext)
		} else {
			t.Logf("Rust follow-up matched Go's %d ordered batches, raw arguments and result IDs/text; tool.start count stayed at %d", len(batches), toolCount)
		}
	}
	if image != nil {
		image.check(t, provider.Requests()[beforeCalls], expected.runtime, beforeText, beforeReply, afterText)
	}
	if migrate {
		path := session()
		if rollback && path != pigPath || !rollback && !strings.HasPrefix(path, "octet:") {
			t.Fatalf("unexpected session after cutover: %q", path)
		}
		if !rollback && sourceDigest() != beforeDigest {
			t.Fatal("Rust modified the original PiG database")
		}
		if tool == nil && image == nil {
			t.Logf("%s provider follow-up saw the prior PiG user and assistant context exactly once, in order", expected.runtime)
		}
	}
	if rollback {
		t.Log("production rollback restored the original signed Go bytes, history and a working authenticated turn")
	} else {
		t.Logf("%s CLI activated the same sealed release candidate; original history and a fresh authenticated turn verified", candidate.runtime)
	}
	if refuseRollback {
		current := func() int {
			t.Helper()
			match := launchdPID.FindStringSubmatch(hostCommand(t, "/bin/launchctl", "print", target))
			if len(match) != 2 {
				t.Fatal("release job does not have a PID")
			}
			pid, err := strconv.Atoi(match[1])
			if err != nil || pid <= 0 {
				t.Fatalf("release job has an invalid PID: %q", match[1])
			}
			return pid
		}
		beforePID := current()
		path := session()
		sealCommand := gate + `trap - EXIT`
		if queuedHandback {
			sealCommand = `"$candidate" drain --url "$endpoint" --id "$(cat "$data/maintenance")"`
		}
		if out, err := run(sealCommand); err != nil {
			t.Fatalf("seal the active Rust release: %v: %s", err, out)
		}
		seal, err := os.ReadFile(marker)
		if err != nil || len(seal) == 0 {
			t.Fatalf("second drain did not persist a seal: %v", err)
		}
		var original []releaseEntry
		if image != nil {
			original = imageEntries(t, data, pigPath)
		}
		if freshHandback {
			checkHandbackExport(t, worker, path, "", nil, nil, afterText, afterReply)
		} else {
			checkHandbackExport(t, worker, path, pigPath, image, original, beforeText, beforeReply, afterText, afterReply)
		}
		out, err := run(restore)
		if err == nil || !strings.Contains(string(out), "Octet transcripts") {
			t.Fatalf("rollback over an active Octet transcript was not refused: %v: %s", err, out)
		}
		if actual := current(); actual != beforePID {
			t.Fatalf("refusal replaced the active Rust process: %d, want %d", actual, beforePID)
		}
		hostCommand(t, "/usr/bin/cmp", installed, candidate.file)
		if actual, err := os.ReadFile(marker); err != nil || string(actual) != string(seal) || session() != path {
			t.Fatalf("refusal changed the seal or transcript pointer: %v", err)
		}
		serveRequest(t, client, "POST", endpoint+"/threads/"+agentID+"/messages", owner,
			`{"id":"after-refusal-still-sealed","text":"Do not admit this.","attachmentIDs":[]}`, 503).Body.Close()
		if handback {
			migrateBack := func() ([]byte, error) {
				ctx, cancel := context.WithTimeout(t.Context(), 50*time.Second)
				defer cancel()
				cmd := exec.CommandContext(ctx, history.handbackCLI, "handback-fixture", data,
					absoluteOctetPath(t, worker), string(seal))
				cmd.Env = append(os.Environ(), "POLYMUX_RUST_HANDBACK_FIXTURE=1")
				return cmd.CombinedOutput()
			}
			if out, err := migrateBack(); err == nil || !strings.Contains(string(out), "owns this data directory") {
				t.Fatalf("handback did not refuse a live owner: %v: %s", err, out)
			}
			removeServeJob(t, target)
			awaitJobExit(t, beforePID, time.Now().Add(5*time.Second))
			if dropResult {
				out, err := migrateBack()
				if err == nil || !strings.Contains(string(out), "without a committed Polymux reply") ||
					session() != path || sourceDigest() != beforeDigest {
					t.Fatalf("handoff accepted or changed the source after a lost final result: %v: %s", err, out)
				}
				t.Log("Octet had durable completed text, but Go refused handback because Polymux never accepted the reply.")
				return
			}
			// Model a failed pointer publication after the PiG transaction commits.
			// The retry must verify what is already present, not append a second copy.
			writeURL := (&url.URL{Scheme: "file", Path: filepath.Join(data, "polymux.db"), RawQuery: "mode=rw"}).String()
			offline, err := sql.Open("sqlite3", writeURL)
			if err != nil {
				t.Fatal(err)
			}
			defer offline.Close()
			if !freshHandback {
				alias := "durable:+0" + strings.TrimPrefix(pigPath, "durable:")
				if _, err := offline.ExecContext(t.Context(), `INSERT INTO sessions(agent_id,path) VALUES('eval-alias',?)`, alias); err != nil {
					t.Fatal(err)
				}
				out, err := migrateBack()
				if err == nil || !strings.Contains(string(out), "belongs to another active session") ||
					session() != path || sourceDigest() != beforeDigest {
					t.Fatalf("handback accepted or changed a PiG destination aliased by another session: %v: %s", err, out)
				}
				if _, err := offline.ExecContext(t.Context(), `DELETE FROM sessions WHERE agent_id='eval-alias'`); err != nil {
					t.Fatal(err)
				}
			}
			var restored []releaseEntry
			if image != nil {
				image.withChangedPNG(t, data, pigPath, func() {
					out, err := migrateBack()
					if err == nil || !strings.Contains(string(out), "PiG history diverges at message 1") ||
						session() != path || provider.Count() != beforeCalls+1 {
						t.Fatalf("handback did not refuse the changed PNG before publication or dispatch: %v: %s", err, out)
					}
					if value, err := os.ReadFile(marker); err != nil || string(value) != string(seal) {
						t.Fatalf("refusing the changed PNG altered the maintenance seal: %v", err)
					}
				})
			}
			if _, err := offline.ExecContext(t.Context(), `CREATE TRIGGER handback_fail BEFORE UPDATE OF path ON sessions
				BEGIN SELECT RAISE(ABORT, 'handback publication failpoint'); END`); err != nil {
				t.Fatal(err)
			}
			var conversations []int64
			if freshHandback {
				conversations = releaseConversations(t, data)
			}
			if out, err := migrateBack(); err == nil || !strings.Contains(string(out), "handback publication failpoint") || session() != path {
				t.Fatalf("handback did not leave the old pointer on publication failure: %v: %s", err, out)
			}
			if image != nil {
				restored = imageEntries(t, data, pigPath)
				if len(restored) != len(original)+2 || !reflect.DeepEqual(restored[:len(original)], original) {
					t.Fatal("handback changed original PiG rows or appended more than one Rust text turn")
				}
			}
			if freshHandback {
				created := releaseConversations(t, data)
				if len(created) != len(conversations)+1 || !reflect.DeepEqual(created[:len(conversations)], conversations) {
					t.Fatalf("first handback did not commit exactly one new PiG conversation: %v → %v", conversations, created)
				}
				conversations = created
				pigPath = fmt.Sprintf("durable:%d", created[len(created)-1])
			}
			if _, err := offline.ExecContext(t.Context(), `DROP TRIGGER handback_fail`); err != nil {
				t.Fatal(err)
			}
			if out, err := migrateBack(); err != nil {
				t.Fatalf("offline text handback failed: %v: %s", err, out)
			}
			if image != nil && !reflect.DeepEqual(imageEntries(t, data, pigPath), restored) {
				t.Fatal("handback retry rewrote PiG entries")
			}
			if freshHandback && !reflect.DeepEqual(releaseConversations(t, data), conversations) {
				t.Fatal("fresh handback retry allocated another PiG conversation")
			}
			if session() != pigPath || serveOwner(t, data) != owner {
				t.Fatal("handback did not publish the original PiG pointer and preserve the owner")
			}
			if value, err := os.ReadFile(marker); err != nil || string(value) != string(seal) {
				t.Fatalf("handback changed the maintenance seal: %v", err)
			}
			if out, err := run(restore); err != nil {
				t.Fatalf("restore the original Go binary after handback: %v: %s", err, out)
			}
			hostCommand(t, "/usr/bin/cmp", installed, previous)
			signer.verify(t, installed)
		} else if out, err := run(activate); err != nil {
			t.Fatalf("resume Rust after rollback refusal: %v: %s", err, out)
		}
		var resumed serveTurn
		if handback {
			resumed = awaitServeTurn(t, db, resumeID, "completed", "done")
			post(agentID, resumeID, resumeText, 200)
			for deadline := time.Now().Add(5 * time.Second); ; time.Sleep(25 * time.Millisecond) {
				reply := serveRequest(t, client, "GET", endpoint+"/maintenance", owner, "", 200)
				var phase activationStatus
				err := json.NewDecoder(reply.Body).Decode(&phase)
				reply.Body.Close()
				if err != nil {
					t.Fatal(err)
				}
				if phase.State == "running" && phase.Active == 0 {
					break
				}
				if time.Now().After(deadline) {
					t.Fatalf("Go did not return to idle after the queued turn: %+v", phase)
				}
			}
			checkServe(t, client, endpoint, owner, serveBinary{file: previous, runtime: "PiG"})
			if resumed.attempt != 1 {
				t.Fatalf("queued turn ran more than once: %+v", resumed)
			}
		} else {
			resumed = send(agentID, resumeID, resumeText)
		}
		if resumed.text != resumeReply ||
			provider.Count() != beforeCalls+2 || provider.Done() != nil {
			t.Fatalf("resumed server did not continue the same transcript: %+v, calls=%d: %v", resumed, provider.Count(), provider.Done())
		}
		if handback {
			recorded := withoutVoiceReminder(releaseUserContent(t, provider.Requests()[beforeCalls], afterText))
			replayed := releaseUserContent(t, provider.Requests()[beforeCalls+1], afterText)
			if !reflect.DeepEqual(recorded, replayed) {
				t.Fatalf("Go changed the ordered model-visible blocks from the Rust turn\nrust:   %q\nreplay: %q", recorded, replayed)
			}
			if image != nil {
				image.check(t, provider.Requests()[beforeCalls+1], "PiG", beforeText, beforeReply, afterText, afterReply, resumeText)
			}
			if freshHandback {
				t.Log("Go replayed the fresh Rust turn from one allocated PiG conversation, completed the queued turn once, and deduplicated its retry.")
			} else {
				t.Log("Go replayed the original Go and Rust turns, completed the queued turn on attempt one, and deduplicated its retry.")
			}
		} else {
			t.Log("Rollback refused before stopping Rust; admission stayed sealed until Rust resumed with the same provider history.")
		}
	}
	if image != nil && expected.runtime == "Octet" && !handback {
		previousSession := session()
		removeServeJob(t, target)
		hostCommand(t, "/usr/bin/plutil", "-replace", "EnvironmentVariables.POLYMUX_MODEL", "-string", "not-vision", candidatePlist)
		if err := os.Truncate(log, 0); err != nil {
			t.Fatal(err)
		}
		launchctl(t, "bootstrap", domain, candidatePlist)
		_, endpoint = awaitServeJob(t, target, log, 0, 1)
		serveRequest(t, client, "POST", endpoint+"/threads/"+agentID+"/messages", owner,
			`{"id":"image-route-changed","text":"Do not replay without the image.","attachmentIDs":[]}`, 202).Body.Close()
		failed := awaitServeTurn(t, db, "image-route-changed", "failed", "done")
		if !strings.Contains(failed.detail, "not configured for image input") ||
			provider.Count() != beforeCalls+1 || session() != previousSession {
			t.Fatalf("changed route silently replayed or changed the image history: %+v, calls=%d", failed, provider.Count())
		}
		t.Log("model override refused replay before any provider request and retained the Octet pointer")
	}
	removeServeJob(t, target)
}

// withoutVoiceReminder drops the per-request voicing reminder: Go adds it to the live
// request only and never stores it, so a replayed history does not carry it.
func withoutVoiceReminder(blocks any) any {
	list, ok := blocks.([]any)
	if !ok {
		return blocks
	}
	kept := make([]any, 0, len(list))
	for _, block := range list {
		if item, ok := block.(map[string]any); ok {
			if text, _ := item["text"].(string); strings.HasPrefix(text, "Reminder: the user sees only what you send with send_to_user") {
				continue
			}
		}
		kept = append(kept, block)
	}
	return kept
}

func releaseUserContent(t *testing.T, request *ChatRequest, text string) any {
	t.Helper()
	for _, message := range request.Messages {
		if message.Role == "user" && strings.HasSuffix(contentText(message.Content), text) {
			var blocks any
			if err := json.Unmarshal(message.Content, &blocks); err != nil {
				t.Fatal(err)
			}
			return blocks
		}
	}
	t.Fatalf("model request omitted user content ending in %q", text)
	return nil
}

func releaseConversations(t *testing.T, data string) []int64 {
	t.Helper()
	location := url.URL{Scheme: "file", Path: filepath.Join(data, "durable.db"), RawQuery: "mode=ro"}
	db, err := sql.Open("sqlite", location.String())
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	rows, err := db.QueryContext(t.Context(), "SELECT id FROM conversations ORDER BY id")
	if err != nil {
		t.Fatal(err)
	}
	defer rows.Close()
	ids := []int64{}
	for rows.Next() {
		var id int64
		if err := rows.Scan(&id); err != nil {
			t.Fatal(err)
		}
		ids = append(ids, id)
	}
	if err := rows.Err(); err != nil {
		t.Fatal(err)
	}
	return ids
}

func checkHandbackExport(t *testing.T, worker, pointer, source string, image *imageHistory, sourceRows []releaseEntry, texts ...string) {
	t.Helper()
	journal, ok := strings.CutPrefix(pointer, "octet:")
	if !ok {
		t.Fatalf("expected an Octet pointer, got %q", pointer)
	}
	export := func(path string) ([]byte, error) {
		ctx, cancel := context.WithTimeout(t.Context(), 10*time.Second)
		defer cancel()
		cmd := exec.CommandContext(ctx, worker, "--export-handback", filepath.Base(path))
		cmd.Dir = filepath.Dir(path)
		return cmd.Output()
	}
	original, err := os.ReadFile(journal)
	if err != nil {
		t.Fatal(err)
	}
	out, err := export(journal)
	if err != nil {
		var failure *exec.ExitError
		if errors.As(err, &failure) {
			t.Fatalf("export sealed Octet transcript: %v: %s", err, failure.Stderr)
		}
		t.Fatal(err)
	}
	var exported struct {
		Source   string
		Journal  string
		Agent    string
		Imported int
		Messages []struct {
			Role  string
			Parts []string
			PNG   *struct {
				Index *int
				Data  []byte
			}
		}
	}
	if err := json.Unmarshal(out, &exported); err != nil {
		t.Fatalf("decode handback export: %v", err)
	}
	imported := 2
	if source == "" {
		imported = 0
	}
	if exported.Source != source || (source == "") != (len(exported.Journal) == 32) ||
		exported.Agent != agentID || exported.Imported != imported || len(exported.Messages) != len(texts) {
		t.Fatalf("unexpected source or transcript length: source=%q imported=%d messages=%d",
			exported.Source, exported.Imported, len(exported.Messages))
	}
	for i, expected := range texts {
		msg := exported.Messages[i]
		if image != nil {
			if i == 0 {
				slot, parts := image.originalParts(t, sourceRows)
				if msg.Role != "user" || msg.PNG == nil || msg.PNG.Index == nil || *msg.PNG.Index != slot ||
					!reflect.DeepEqual(msg.PNG.Data, image.data) || !reflect.DeepEqual(msg.Parts, parts) {
					t.Fatalf("handback changed the PNG or user blocks: expected image at %d and %d text blocks, got %+v",
						slot, len(parts), msg)
				}
				continue
			}
			if msg.PNG != nil {
				t.Fatalf("handback exported an unexpected PNG on message %d", i)
			}
		}
		if i%2 == 0 {
			if msg.Role != "user" || len(msg.Parts) == 0 || !strings.HasSuffix(msg.Parts[len(msg.Parts)-1], expected) {
				t.Fatalf("handback changed user message %d", i)
			}
		} else if msg.Role != "assistant" || !reflect.DeepEqual(msg.Parts, []string{expected}) {
			t.Fatalf("handback changed assistant message %d", i)
		}
	}
	if after, err := os.ReadFile(journal); err != nil || sha256.Sum256(after) != sha256.Sum256(original) {
		t.Fatalf("read-only export changed the Octet journal: %v", err)
	}
	torn := filepath.Join(t.TempDir(), "torn.jsonl")
	if err := os.WriteFile(torn, original[:len(original)-1], 0600); err != nil {
		t.Fatal(err)
	}
	if _, err := export(torn); err == nil {
		t.Fatal("handback accepted a torn journal tail")
	}
	t.Log("handback exported provenance and exact text parts without changing the Octet file; torn tail refused")
}

func checkReleaseText(req *ChatRequest, texts ...string) error {
	var got, want []string
	for i, text := range texts {
		role := "user"
		if i%2 != 0 {
			role = "assistant"
		}
		want = append(want, role+":"+text)
	}
	for _, message := range req.Messages {
		content := contentText(message.Content)
		for _, text := range texts {
			for range strings.Count(content, text) {
				got = append(got, message.Role+":"+text)
			}
		}
	}
	if !reflect.DeepEqual(got, want) {
		return fmt.Errorf("provider context = %q, want %q", got, want)
	}
	return nil
}

func addReleaseHistoryAgent(t *testing.T, data, id string) {
	t.Helper()
	file := filepath.Join(data, "agents.json")
	body, err := os.ReadFile(file)
	if err != nil {
		t.Fatal(err)
	}
	var defs []agentruntime.Definition
	if err := json.Unmarshal(body, &defs); err != nil {
		t.Fatal(err)
	}
	defs = append(defs, agentruntime.Definition{
		Agent: contract.Agent{ID: id, Name: "Incumbent history", Model: evalModel},
		Tools: []string{},
	})
	body, err = json.Marshal(defs)
	if err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(file, body, 0600); err != nil {
		t.Fatal(err)
	}
}

const replaceRelease = `target="$DOMAIN/$LABEL"
launchctl bootout "$target"
DRAIN_STOPPED=1
attempts=0
while :; do
  if ! job=$(launchctl print "$target" 2>&1); then
    case "$job" in
      *"Could not find service"*) if ! kill -0 "$DRAIN_PID" 2>/dev/null; then break; fi ;;
      *) printf '%s\n' "$job" >&2; exit 1 ;;
    esac
  fi
  attempts=$((attempts + 1))
  [ "$attempts" -lt 50 ] || exit 1
  sleep 0.2
done
install -S -m 0755 "$candidate" "$installed"
# Like the normal Go host installer, allow launchd time to release its slot.
attempts=0
until launchctl bootstrap "$DOMAIN" "$candidate_plist"; do
  attempts=$((attempts + 1))
  [ "$attempts" -lt 5 ] || exit 1
  sleep 1
done
verify_server
`

func releaseCLI(t *testing.T, variable string) string {
	t.Helper()
	return (fixtureSigner{}).releaseCLI(t, variable)
}

func (signer fixtureSigner) releaseCLI(t *testing.T, variable string) string {
	t.Helper()
	source := os.Getenv(variable)
	if source == "" {
		t.Fatalf("set %s to a local Release binary", variable)
	}
	stage, extractedDir := t.TempDir(), t.TempDir()
	binary, archive := filepath.Join(stage, "polymux"), filepath.Join(stage, "polymux-cli-darwin-arm64.zip")
	hostCommand(t, "/usr/bin/install", "-m", "0755", absoluteOctetPath(t, source), binary)
	if arch := hostCommand(t, "/usr/bin/lipo", "-archs", binary); arch != "arm64" {
		t.Fatalf("%s is %q, want arm64", variable, arch)
	}
	// Match the CLI signature in release.yml when using a Developer ID.
	identity := "-"
	args := []string{"--force", "--options", "runtime", "--identifier", "com.flarehq.polymux.cli"}
	if signer.hash != "" {
		identity = signer.hash
		args = append(args, "--timestamp")
	}
	hostCommand(t, "/usr/bin/codesign", append(args, "--sign", identity, binary)...)
	hostCommand(t, "/usr/bin/ditto", "--norsrc", "-ck", binary, archive)
	if entries := hostCommand(t, "/usr/bin/unzip", "-Z1", archive); entries != "polymux" {
		t.Fatalf("%s contains unexpected entries: %q", variable, entries)
	}
	hostCommand(t, "/usr/bin/ditto", "-xk", archive, extractedDir)
	extracted := filepath.Join(extractedDir, "polymux")
	hostCommand(t, "/usr/bin/cmp", binary, extracted)
	signer.verify(t, extracted)
	t.Logf("%s: extracted signed arm64 release-layout ZIP; build %s", variable, hostCommand(t, extracted, "version"))
	return extracted
}
