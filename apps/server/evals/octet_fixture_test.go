//go:build darwin

package evals

import (
	"bufio"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net"
	"net/url"
	"os"
	"os/exec"
	"path/filepath"
	"slices"
	"strconv"
	"strings"
	"sync"
	"sync/atomic"
	"syscall"
	"testing"
	"time"

	"github.com/CarlvinceTan/polymux/apps/server/internal/agentruntime"
	"github.com/CarlvinceTan/polymux/apps/server/internal/contract"
	"github.com/CarlvinceTan/polymux/apps/server/internal/server"
	core "github.com/CarlvinceTan/polymux/packages/runtime"
	"github.com/MichaelKinsy/PiG/agent"
	"github.com/MichaelKinsy/PiG/ai"
)

// octetFactory is a test-only adapter for the experimental Rust worker. It is
// deliberately narrower than the durable runtime: no workspace, MCP, skills,
// attachments or per-turn hooks.
type octetFactory struct {
	dir, endpoint, model string
	ids                  atomic.Int64
	onlyTool             string
}

func newOctetFactory(dir, endpoint, model string) server.Factory {
	return &octetFactory{dir: filepath.Join(dir, "octet"), endpoint: endpoint, model: model}
}

func reactionFactory(dir, endpoint string) server.Factory {
	return scopedOctetFactory(dir, endpoint, "react_to_message")
}

func scopedOctetFactory(dir, endpoint, tool string) server.Factory {
	f := newOctetFactory(dir, endpoint, evalModel).(*octetFactory)
	f.onlyTool = tool
	return f
}

func (f *octetFactory) Open(_ context.Context, d agentruntime.Definition, path string) (agentruntime.Session, error) {
	id := ""
	if strings.HasPrefix(path, "octet:") {
		file := strings.TrimPrefix(path, "octet:")
		if filepath.Dir(file) != f.dir || filepath.Ext(file) != ".jsonl" {
			return nil, errors.New("invalid Octet session path")
		}
		id = strings.TrimSuffix(filepath.Base(file), ".jsonl")
	}
	if id == "" {
		id = "sess-" + strconv.FormatInt(f.ids.Add(1), 10)
	}
	if id != filepath.Base(id) || strings.Contains(id, "/") {
		return nil, errors.New("invalid Octet session")
	}
	if err := os.MkdirAll(f.dir, 0700); err != nil {
		return nil, err
	}
	return &octetSession{factory: f, id: id, definition: d, resumed: path != ""}, nil
}

type octetSession struct {
	factory    *octetFactory
	id         string
	definition agentruntime.Definition
	mu         sync.Mutex
	resumed    bool
	closed     bool
	cancel     context.CancelFunc
}

func (s *octetSession) Path() string {
	return "octet:" + filepath.Join(s.factory.dir, s.id+".jsonl")
}

func (s *octetSession) Close() error {
	s.mu.Lock()
	defer s.mu.Unlock()
	s.closed = true
	if s.cancel != nil {
		s.cancel()
	}
	return nil
}

func (s *octetSession) Abort(context.Context) error {
	s.mu.Lock()
	defer s.mu.Unlock()
	if s.cancel != nil {
		s.cancel()
	}
	return nil
}

func (s *octetSession) Send(ctx context.Context, message contract.Message, emit func(agentruntime.Delta) error) (agentruntime.Result, error) {
	parts := make([]string, 0, len(message.Parts))
	for _, part := range message.Parts {
		if part.Text != nil {
			parts = append(parts, *part.Text)
		}
	}
	return s.turn(ctx, parts, emit, false)
}

// Resume starts at the persisted session head without appending a user turn.
func (s *octetSession) Resume(ctx context.Context, _ int64, emit func(agentruntime.Delta) error) (agentruntime.Result, error) {
	return s.turn(ctx, nil, emit, true)
}

type octetFrame struct {
	Version   int             `json:"protocol_version"`
	RequestID string          `json:"request_id"`
	RunID     string          `json:"run_id"`
	SessionID string          `json:"session_id"`
	Seq       int             `json:"seq"`
	Type      string          `json:"type"`
	Data      json.RawMessage `json:"data"`
}

type octetTool struct {
	name, description string
	schema            map[string]any
}

func toolDefinition(t agent.AgentTool) octetTool {
	schema := t.Schema()
	return octetTool{name: schema.Name, description: schema.Description, schema: schema.Parameters}
}

func (s *octetSession) turn(ctx context.Context, parts []string, emit func(agentruntime.Delta) error, resumeOnly bool) (agentruntime.Result, error) {
	s.mu.Lock()
	if s.closed || s.cancel != nil {
		s.mu.Unlock()
		return agentruntime.Result{}, errors.New("Octet session closed or busy")
	}
	resume, create := s.resumed || resumeOnly, !s.resumed && !resumeOnly
	s.resumed = true
	ctx, cancel := context.WithCancel(ctx)
	s.cancel = cancel
	s.mu.Unlock()
	defer func() {
		cancel()
		s.mu.Lock()
		s.cancel = nil
		s.mu.Unlock()
	}()
	binary := os.Getenv("POLYMUX_OCTET_HOST")
	if binary == "" {
		return agentruntime.Result{}, errors.New("POLYMUX_OCTET_HOST is not set")
	}
	u, err := url.Parse(s.factory.endpoint)
	if err != nil || u.Scheme != "http" || !net.ParseIP(u.Hostname()).IsLoopback() || u.Port() == "" {
		return agentruntime.Result{}, errors.New("Octet fixture requires a literal loopback provider")
	}
	profile := fmt.Sprintf(`(version 1)(allow default)(deny network*)(allow network-outbound (remote ip %q))`, "localhost:"+u.Port())
	cmd := exec.CommandContext(ctx, "/usr/bin/sandbox-exec", "-p", profile, binary)
	cmd.Dir = s.factory.dir
	cmd.Env = []string{"HOME=" + s.factory.dir, "PATH=/usr/bin:/bin", "OCTET_CACHE_WARMING=off"}
	cmd.Stderr = io.Discard
	cmd.SysProcAttr = &syscall.SysProcAttr{Setpgid: true}
	cmd.Cancel = func() error {
		err := syscall.Kill(-cmd.Process.Pid, syscall.SIGKILL)
		if errors.Is(err, syscall.ESRCH) {
			return os.ErrProcessDone
		}
		return err
	}
	in, err := cmd.StdinPipe()
	if err != nil {
		return agentruntime.Result{}, err
	}
	out, err := cmd.StdoutPipe()
	if err != nil {
		return agentruntime.Result{}, err
	}
	if err := cmd.Start(); err != nil {
		return agentruntime.Result{}, err
	}
	pidFile := os.Getenv("POLYMUX_OCTET_PIDFILE")
	if pidFile != "" {
		_ = os.WriteFile(pidFile, []byte(strconv.Itoa(cmd.Process.Pid)), 0600)
		defer os.Remove(pidFile)
	}
	waited := false
	defer func() {
		if !waited {
			cancel()
			_ = cmd.Wait()
		}
	}()
	encoder := json.NewEncoder(in)
	stdout := bufio.NewScanner(out)
	stdout.Buffer(make([]byte, 4096), 1<<20)
	if err := encoder.Encode(map[string]any{"protocol_version": 1, "request_id": "hello", "command": "hello"}); err != nil {
		return agentruntime.Result{}, err
	}
	if !stdout.Scan() {
		return agentruntime.Result{}, errors.Join(errors.New("Octet host ended before its handshake"), stdout.Err())
	}
	hello, err := parseOctetFrame(stdout.Bytes(), "hello", 1)
	if err != nil {
		return agentruntime.Result{}, err
	}
	var capabilities struct {
		Version  string `json:"sdk_version"`
		Features struct {
			Streaming bool `json:"streaming"`
			Wire      bool `json:"polymux_wire"`
			Steering  bool `json:"fixture_steer_batch"`
		} `json:"features"`
	}
	if err := json.Unmarshal(hello.Data, &capabilities); err != nil || hello.Type != "hello" ||
		capabilities.Version != "0.10.7" || !capabilities.Features.Streaming || !capabilities.Features.Wire ||
		os.Getenv("POLYMUX_OCTET_STEER") == "1" && !capabilities.Features.Steering {
		return agentruntime.Result{}, errors.New("expected the experimental Octet worker")
	}
	model := s.definition.Agent.Model
	if model == "" {
		model = s.factory.model
	}
	tools := make([]map[string]any, 0, len(s.definition.ExtraTools))
	for _, tool := range s.definition.ExtraTools {
		if s.factory.onlyTool != "" && tool.Name() != s.factory.onlyTool {
			continue
		}
		spec := toolDefinition(tool)
		tools = append(tools, map[string]any{"name": spec.name, "description": spec.description, "parameters": spec.schema})
	}
	text := strings.Join(parts, "\n")
	now := time.Now().UTC()
	clock := fmt.Sprintf("Current UTC time: %s (%s)", now.Format(time.RFC3339), now.Weekday())
	request := map[string]any{
		"protocol_version": 1, "request_id": "run", "command": "run", "run_id": "run",
		"session_id": s.id, "dir": s.factory.dir, "create": create, "resume": resume,
		"model": model, "base_url": s.factory.endpoint, "context_window_tokens": agentruntime.DefaultWindow,
		"api_key":      evalKey,
		"display_text": text, "system_prompt": s.definition.SystemPrompt(),
		"resume_without_input": resumeOnly, "tools": tools,
	}
	if os.Getenv("POLYMUX_OCTET_STEER") == "1" {
		request["steer_before_request"] = true
	}
	if !resumeOnly {
		input := append([]string{clock}, parts...)
		request["input_parts"] = input
	}
	submission := s.factory.ids.Add(1)
	if emit != nil {
		if err := emit(agentruntime.Delta{Kind: "submission", ToolID: strconv.FormatInt(submission, 10)}); err != nil {
			return agentruntime.Result{}, err
		}
	}
	if err := encoder.Encode(request); err != nil {
		return agentruntime.Result{}, err
	}
	var result agentruntime.Result
	for seq := 1; ; {
		if !stdout.Scan() {
			if ctx.Err() != nil {
				return agentruntime.Result{}, ctx.Err()
			}
			return agentruntime.Result{}, errors.Join(errors.New("Octet host ended before settlement"), stdout.Err())
		}
		line := append([]byte(nil), stdout.Bytes()...)
		var head struct{ Type string }
		if err := json.Unmarshal(line, &head); err != nil {
			return agentruntime.Result{}, err
		}
		if head.Type == "tool_call" {
			if err := s.runTool(ctx, line, in, emit); err != nil {
				return agentruntime.Result{}, err
			}
			continue
		}
		if head.Type == "steer_ready" && os.Getenv("POLYMUX_OCTET_STEER") == "1" {
			if err := octetSteer(ctx, line, in, stdout); err != nil {
				return agentruntime.Result{}, err
			}
			continue
		}
		frame, err := parseOctetFrame(line, "run", seq)
		seq++
		if err != nil {
			return agentruntime.Result{}, err
		}
		switch frame.Type {
		case "model_delta":
			var delta struct{ Channel, Text string }
			if err := json.Unmarshal(frame.Data, &delta); err != nil {
				return agentruntime.Result{}, err
			}
			if emit != nil && delta.Channel == "text" {
				if err := emit(agentruntime.Delta{Text: delta.Text}); err != nil {
					return agentruntime.Result{}, err
				}
			}
		case "model_step":
			var step struct {
				RunUsage struct {
					Input, Output int64
				} `json:"run_usage"`
			}
			if err := json.Unmarshal(frame.Data, &step); err != nil {
				return agentruntime.Result{}, err
			}
			result.Usage = contract.Usage{InputTokens: step.RunUsage.Input, OutputTokens: step.RunUsage.Output}
		case "final_result":
			var final struct{ Status, Output, Error string }
			if err := json.Unmarshal(frame.Data, &final); err != nil {
				return agentruntime.Result{}, err
			}
			if final.Status != "completed" {
				return agentruntime.Result{}, errors.New(final.Error)
			}
			_ = in.Close()
			waited = true
			if err := cmd.Wait(); err != nil {
				return agentruntime.Result{}, err
			}
			result.Text = final.Output
			return result, nil
		case "protocol_error", "tool_start", "tool_finish":
			return agentruntime.Result{}, fmt.Errorf("unexpected Octet event %s: %s", frame.Type, frame.Data)
		}
	}
}

func parseOctetFrame(line []byte, request string, seq int) (octetFrame, error) {
	var frame octetFrame
	if err := json.Unmarshal(line, &frame); err != nil {
		return octetFrame{}, err
	}
	if frame.Version != 1 || frame.RequestID != request || frame.Seq != seq {
		return octetFrame{}, errors.New("unexpected Octet frame identity")
	}
	return frame, nil
}

func (s *octetSession) runTool(ctx context.Context, line []byte, in io.Writer, emit func(agentruntime.Delta) error) error {
	var call struct {
		Type   string          `json:"type"`
		CallID string          `json:"call_id"`
		Name   string          `json:"name"`
		Args   json.RawMessage `json:"args"`
	}
	if err := json.Unmarshal(line, &call); err != nil {
		return err
	}
	if s.factory.onlyTool != "" && (call.Name != s.factory.onlyTool || !slices.ContainsFunc(s.definition.ExtraTools, func(tool agent.AgentTool) bool {
		return tool.Name() == call.Name
	})) {
		return errors.New("unsupported production tool call")
	}
	result := struct {
		Type      string `json:"type"`
		CallID    string `json:"call_id"`
		Content   string `json:"content"`
		IsError   bool   `json:"is_error,omitempty"`
		Terminate bool   `json:"terminate,omitempty"`
	}{Type: "tool_result", CallID: call.CallID}
	if emit != nil {
		if err := emit(agentruntime.Delta{Tool: call.Name, ToolID: call.CallID}); err != nil {
			return err
		}
	}
	if os.Getenv("POLYMUX_OCTET_EFFECT_LEDGER") == "1" {
		var args map[string]json.RawMessage
		if call.Name != "side_effect" || call.CallID != "call-0" ||
			json.Unmarshal(call.Args, &args) != nil || args == nil || len(args) != 0 {
			return errors.New("unsupported ledger fixture tool call")
		}
		if s.definition.BeforeTool == nil {
			return errors.New("missing Polymux tool reservation hook")
		}
		if gate := s.definition.BeforeTool(ctx, call.CallID, call.Name, call.Args); gate.Block || gate.Err != nil {
			return fmt.Errorf("Polymux declined the fixture effect: %s", gate.Reason)
		}
	}
	if s.factory.onlyTool != "" {
		if s.definition.BeforeTool == nil {
			return errors.New("missing Polymux authorization hook")
		}
		if gate := s.definition.BeforeTool(ctx, call.CallID, call.Name, call.Args); gate.Block || gate.Err != nil {
			if s.factory.onlyTool == "generate_image" && gate.Block && !gate.Terminate && gate.Err == nil {
				result.Content, result.IsError = gate.Reason, true
				if emit != nil {
					if err := emit(agentruntime.Delta{Kind: "tool.done", Tool: call.Name, ToolID: call.CallID, Failed: true}); err != nil {
						return err
					}
				}
				return json.NewEncoder(in).Encode(result)
			}
			return fmt.Errorf("Polymux declined the tool: %s", gate.Reason)
		}
	}
	for _, tool := range s.definition.ExtraTools {
		if tool.Name() != call.Name {
			continue
		}
		value, err := tool.Execute(ctx, call.CallID, call.Args, nil)
		for _, part := range value.Content {
			if text, ok := part.(ai.TextContent); ok {
				result.Content += text.Text
			}
		}
		result.IsError = err != nil || value.IsError
		result.Terminate = value.Terminate
		if err != nil {
			result.Content = err.Error()
		}
		break
	}
	if emit != nil {
		if err := emit(agentruntime.Delta{Kind: "tool.done", Tool: call.Name, ToolID: call.CallID, Failed: result.IsError}); err != nil {
			return err
		}
	}
	if result.Content == "" && !result.IsError {
		result.Content = "No result."
	}
	return json.NewEncoder(in).Encode(result)
}

func octetSteer(ctx context.Context, line []byte, in io.Writer, out *bufio.Scanner) error {
	var ready struct {
		CallID string `json:"call_id"`
	}
	if err := json.Unmarshal(line, &ready); err != nil || ready.CallID == "" {
		return errors.New("missing Octet steer boundary ID")
	}
	batch := make([][]string, 0)
	send := json.NewEncoder(in)
	err := core.DrainSteers(ctx, func(messages []core.Message) error {
		if len(messages) > 8 {
			return errors.New("oversized fixture steer batch")
		}
		for _, message := range messages {
			var parts []string
			for _, part := range message.Parts {
				if part.Kind != "text" || part.Text == nil || *part.Text == "" {
					return errors.New("fixture supports text-only steering")
				}
				parts = append(parts, *part.Text)
			}
			batch = append(batch, parts)
		}
		if err := send.Encode(map[string]any{"type": "steer_batch", "call_id": ready.CallID, "messages": batch}); err != nil {
			return err
		}
		var ack struct {
			Type   string
			CallID string `json:"call_id"`
			Count  int
		}
		if !out.Scan() || json.Unmarshal(out.Bytes(), &ack) != nil || ack.Type != "steer_saved" || ack.CallID != ready.CallID || ack.Count != len(batch) {
			return errors.New("missing Octet steer persistence acknowledgement")
		}
		return nil
	})
	if err != nil {
		return err
	}
	if len(batch) == 0 {
		return send.Encode(map[string]any{"type": "steer_batch", "call_id": ready.CallID, "messages": batch})
	}
	return send.Encode(map[string]string{"type": "steer_commit", "call_id": ready.CallID})
}

func TestX2Octet(t *testing.T) {
	if os.Getenv("POLYMUX_OCTET_HOST") == "" {
		t.Skip("set POLYMUX_OCTET_HOST to the experimental Rust worker")
	}
	counter := &atomic.Int32{}
	opened := make(chan struct{})
	release := make(chan struct{})
	h := Start(t, Options{
		ID:      "X2O",
		Effects: map[string]*atomic.Int32{agentID: counter},
		Factory: newOctetFactory,
		Steps: []Step{
			Fixed(nil, ToolReply("x2-call", "side_effect", map[string]any{})),
			Fixed(func(req *ChatRequest) error {
				if !hasToolResult(req, "x2-call", "effect-ok") {
					return fmt.Errorf("expected x2-call result effect-ok in model request")
				}
				return nil
			}, HoldReply("", release, func() { close(opened) }, nil)),
			Fixed(func(req *ChatRequest) error {
				if !hasToolResult(req, "x2-call", "effect-ok") {
					return fmt.Errorf("resume missing x2-call result effect-ok")
				}
				return nil
			}, TextReply("RESUMED_X2")),
		},
	})
	if code := h.Send(agentID, "x2o-user", "effect then crash"); code != 202 && code != 200 {
		fail(t, "X2O", fmt.Sprintf("send status %d", code))
		return
	}
	WaitHold(t, "X2O", opened, holdWait)
	if counter.Load() != 1 {
		fail(t, "X2O", fmt.Sprintf("tool did not complete before restart: %d", counter.Load()))
		return
	}
	if len(h.Emulator.Requests()) < 2 || !hasToolResult(h.Emulator.Requests()[1], "x2-call", "effect-ok") {
		fail(t, "X2O", "tool result did not reach the model before restart")
		return
	}
	runID := RunID("x2o-user", agentID)
	h.Restart()
	run := h.WaitRunID(runID, deadline)
	reqs := h.Emulator.Requests()
	done := h.AssistantDone(agentID)
	if len(reqs) < 3 || !hasToolResult(reqs[2], "x2-call", "effect-ok") {
		fail(t, "X2O", fmt.Sprintf("resumed request missing tool result (status %s, requests %d)", run.Status, len(reqs)))
		return
	}
	if err := h.Emulator.DoneAllowExtra(); err != nil {
		fail(t, "X2O", err.Error())
		return
	}
	resumed := ""
	if len(done) > 0 {
		resumed = messageText(done[len(done)-1])
	}
	switch {
	case counter.Load() != 1:
		fail(t, "X2O", fmt.Sprintf("side_effect re-ran after restart: %d", counter.Load()))
	case run.Status != "completed":
		fail(t, "X2O", "run status "+run.Status)
	case assistantsFor(h.Messages(agentID), run.ID) != 1:
		fail(t, "X2O", fmt.Sprintf("assistant messages for run: %d", assistantsFor(h.Messages(agentID), run.ID)))
	case !strings.Contains(resumed, "RESUMED_X2"):
		fail(t, "X2O", "missing resumed final text: "+resumed)
	default:
		pass(t, "X2O", "Rust worker resumed from the saved tool result")
	}
}
