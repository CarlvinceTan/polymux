//go:build darwin

package evals

import (
	"bytes"
	"context"
	"encoding/json"
	"fmt"
	"io"
	"log/slog"
	"net/http/httptest"
	"os"
	"os/exec"
	"path/filepath"
	"strconv"
	"strings"
	"syscall"
	"testing"
	"time"

	"github.com/CarlvinceTan/polymux/apps/server/internal/agentruntime"
	"github.com/CarlvinceTan/polymux/apps/server/internal/contract"
	"github.com/CarlvinceTan/polymux/apps/server/internal/server"
	"github.com/CarlvinceTan/polymux/apps/server/internal/store"
	"github.com/MichaelKinsy/PiG/agent"
	"github.com/MichaelKinsy/PiG/ai"
)

type fileEffect struct {
	path string
	hold bool
}

func (*fileEffect) Name() string                           { return "side_effect" }
func (*fileEffect) Label() string                          { return "Side effect" }
func (*fileEffect) Description() string                    { return "Run one side effect." }
func (*fileEffect) ExecutionMode() agent.ToolExecutionMode { return agent.ToolModeSequential }
func (*fileEffect) Schema() ai.ToolSchema {
	return ai.ToolSchema{Name: "side_effect", Description: "Run one side effect.", Parameters: map[string]any{
		"type": "object", "additionalProperties": false, "properties": map[string]any{},
	}}
}
func (f *fileEffect) Execute(ctx context.Context, _ string, _ json.RawMessage, _ agent.ToolUpdateCallback) (agent.AgentToolResult, error) {
	file, err := os.OpenFile(f.path, os.O_APPEND|os.O_CREATE|os.O_WRONLY, 0600)
	if err != nil {
		return agent.AgentToolResult{}, err
	}
	defer file.Close()
	if _, err := file.WriteString("effect\n"); err != nil {
		return agent.AgentToolResult{}, err
	}
	if f.hold {
		<-ctx.Done()
		return agent.AgentToolResult{}, ctx.Err()
	}
	return agent.AgentToolResult{Content: []ai.ToolResultMessageContent{ai.TextContent{Text: "effect-ok"}}}, nil
}

// TestX2KillChild is the worker half of the hard-kill test.
func TestX2KillChild(t *testing.T) {
	if os.Getenv("X2_CHILD") == "" {
		t.Skip("child process only")
	}
	dir, mode := os.Getenv("X2_DIR"), os.Getenv("X2_MODE")
	ctx := t.Context()
	db, err := store.Open(ctx, filepath.Join(dir, "db"))
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	factory := newOctetFactory(dir, os.Getenv("X2_MODEL"), evalModel)
	if mode == "reaction" {
		factory = reactionFactory(dir, os.Getenv("X2_MODEL"))
	}
	if mode == "image" {
		factory = scopedOctetFactory(dir, os.Getenv("X2_MODEL"), "generate_image")
	}
	api, err := server.New(ctx, db, server.Config{
		DataDir: dir, Model: evalModel,
		Definitions: []agentruntime.Definition{{
			Agent:      contract.Agent{ID: agentID, Name: "Polly", Model: evalModel},
			Tools:      []string{},
			ExtraTools: []agent.AgentTool{&fileEffect{path: filepath.Join(dir, "effects"), hold: mode == "effect-ledger"}},
		}},
		Factory: factory,
		Log:     slog.New(slog.NewTextHandler(io.Discard, nil)),
	})
	if err != nil {
		t.Fatal(err)
	}
	defer api.Close()
	http := httptest.NewServer(api)
	defer http.Close()
	if mode == "image" {
		if err := os.WriteFile(filepath.Join(dir, "image-ready"), []byte(http.URL), 0600); err != nil {
			t.Fatal(err)
		}
		select {}
	}
	if mode == "start" || mode == "effect-ledger" || mode == "reaction" {
		body, _ := json.Marshal(contract.SendRequest{ID: "x2k-user", Text: "effect then crash", AttachmentIDs: []string{}})
		resp, err := http.Client().Post(http.URL+"/threads/"+agentID+"/messages", "application/json", bytes.NewReader(body))
		if err != nil {
			t.Fatal(err)
		}
		_ = resp.Body.Close()
		select {} // The parent kills this process while the provider holds.
	}
	runID := os.Getenv("X2_RUN_ID")
	deadline := time.Now().Add(20 * time.Second)
	for time.Now().Before(deadline) {
		run, err := db.Run(ctx, runID)
		if err == nil && run.Status != contract.RunStatusRunning && run.Status != contract.RunStatusResuming && run.Status != contract.RunStatusQueued {
			_ = os.WriteFile(filepath.Join(dir, "status"), []byte(run.Status), 0600)
			return
		}
		time.Sleep(50 * time.Millisecond)
	}
	_ = os.WriteFile(filepath.Join(dir, "status"), []byte("timeout"), 0600)
	t.Fatal("resume did not settle")
}

// TestX2ProcessKill kills the server process after the tool result, then
// starts a fresh server on the same data and checks recovery.
func TestX2ProcessKill(t *testing.T) {
	if os.Getenv("POLYMUX_OCTET_HOST") == "" {
		t.Skip("set POLYMUX_OCTET_HOST to the experimental Rust worker")
	}
	dir := t.TempDir()
	opened := make(chan struct{})
	release := make(chan struct{})
	emulator := StartEmulator([]Step{
		Fixed(nil, ToolReply("x2k-call", "side_effect", map[string]any{})),
		Fixed(func(req *ChatRequest) error {
			if !hasToolResult(req, "x2k-call", "effect-ok") {
				return fmt.Errorf("missing tool result before kill")
			}
			return nil
		}, HoldReply("", release, func() { close(opened) }, nil)),
		Fixed(func(req *ChatRequest) error {
			if !hasToolResult(req, "x2k-call", "effect-ok") {
				return fmt.Errorf("missing tool result after kill")
			}
			return nil
		}, TextReply("RESUMED_X2K")),
	})
	defer emulator.Close()
	child := startOctetChild(t, dir, emulator.URL, "start", "")
	select {
	case <-opened:
	case <-time.After(15 * time.Second):
		_ = child.Process.Kill()
		log, _ := os.ReadFile(filepath.Join(dir, "child-start.log"))
		t.Fatalf("hold did not open: %s", log)
	}
	pidfile := filepath.Join(dir, "worker.pid")
	pid := waitPID(t, pidfile)
	killGroup(t, child.Process.Pid)
	killGroup(t, pid)
	_, _ = child.Process.Wait()
	start := time.Now()
	resume := startOctetChild(t, dir, emulator.URL, "resume", RunID("x2k-user", agentID))
	if err := resume.Wait(); err != nil {
		t.Fatalf("resume child: %v", err)
	}
	status, err := os.ReadFile(filepath.Join(dir, "status"))
	if err != nil || string(status) != contract.RunStatusCompleted {
		t.Fatalf("status %q err %v after %s", status, err, time.Since(start))
	}
	effects, err := os.ReadFile(filepath.Join(dir, "effects"))
	if err != nil || strings.Count(string(effects), "effect") != 1 {
		t.Fatalf("effects %q err %v", effects, err)
	}
	if len(emulator.Requests()) != 3 || !hasToolResult(emulator.Requests()[2], "x2k-call", "effect-ok") {
		t.Fatalf("requests %d", len(emulator.Requests()))
	}
	if err := emulator.DoneAllowExtra(); err != nil {
		t.Fatal(err)
	}
	pass(t, "X2K", "hard-killed server resumed once from the saved tool result")
}

func startOctetChild(t *testing.T, dir, endpoint, mode, runID string) *exec.Cmd {
	t.Helper()
	cmd := exec.Command(os.Args[0], "-test.run=^TestX2KillChild$", "-test.v", "-test.timeout=60s")
	cmd.Env = append(os.Environ(),
		"X2_CHILD=1", "X2_DIR="+dir, "X2_MODEL="+endpoint, "X2_MODE="+mode,
		"X2_RUN_ID="+runID, "POLYMUX_OCTET_PIDFILE="+filepath.Join(dir, "worker.pid"),
	)
	cmd.SysProcAttr = &syscall.SysProcAttr{Setpgid: true}
	log, err := os.Create(filepath.Join(dir, "child-"+mode+".log"))
	if err != nil {
		t.Fatal(err)
	}
	cmd.Stdout, cmd.Stderr = log, log
	t.Cleanup(func() { _ = log.Close() })
	if err := cmd.Start(); err != nil {
		t.Fatal(err)
	}
	return cmd
}

func waitPID(t *testing.T, path string) int {
	t.Helper()
	deadline := time.Now().Add(10 * time.Second)
	for time.Now().Before(deadline) {
		raw, err := os.ReadFile(path)
		if err == nil {
			pid, err := strconv.Atoi(string(raw))
			if err == nil {
				return pid
			}
		}
		time.Sleep(50 * time.Millisecond)
	}
	t.Fatal("worker pid did not appear")
	return 0
}

func killGroup(t *testing.T, pid int) {
	t.Helper()
	err := syscall.Kill(-pid, syscall.SIGKILL)
	if err != nil && err != syscall.ESRCH {
		t.Fatal(err)
	}
}
