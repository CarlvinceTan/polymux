//go:build darwin

package runtime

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
	"strings"
	"sync"
	"syscall"
	"time"

	"github.com/MichaelKinsy/PiG/agent"
	"github.com/MichaelKinsy/PiG/ai"
)

// octetText is an experimental native-host session for offline text fixtures.
// It is not a DurableSession: the host cannot resume an interrupted submission.
type octetText struct {
	binary, dir, endpoint, model, prompt, id string
	tools                                    []agent.AgentTool
	mu                                       sync.Mutex
	created, resumed, closed                 bool
	cancel                                   context.CancelFunc
}

var _ Session = (*octetText)(nil)

const octetPrefix = "octet:"

func openOctetText(binary, dir, endpoint, model string, d Definition, path string) (*octetText, error) {
	u, err := url.Parse(endpoint)
	if err != nil || u.Scheme != "http" || !net.ParseIP(u.Hostname()).IsLoopback() || u.Port() == "" ||
		u.User != nil || u.RawQuery != "" || u.Fragment != "" {
		return nil, errors.New("Octet fixture requires a literal loopback HTTP provider")
	}
	if d.Tools == nil || len(d.Tools)+len(d.MCP)+len(d.Skills)+len(d.Devices)+len(d.CodeTools) != 0 ||
		d.Workspace != "" || d.Worktree != "" || d.BeforeTool != nil || d.AfterInner != nil || d.TurnContext != nil {
		return nil, errors.New("Octet fixture only supports extra tools and text conversations")
	}
	if d.Ephemeral || d.Intro || d.Automatic || d.Agent.Provider != "" || d.Agent.Reasoning != "" ||
		d.Agent.Fallback.Mode != "" || len(d.Agent.Fallback.Models) != 0 {
		return nil, errors.New("Octet fixture requires an ordinary persistent conversation on the fixture provider")
	}
	var id string
	if path == "" {
		token, err := os.MkdirTemp(dir, "session-")
		if err != nil {
			return nil, err
		}
		id = filepath.Base(token)
	} else {
		var ok bool
		id, ok = strings.CutPrefix(path, octetPrefix)
		if !ok || id != filepath.Base(id) || !strings.HasPrefix(id, "session-") {
			return nil, errors.New("not an Octet fixture session")
		}
	}
	prompt, err := buildPrompt(d, nil, false, nil)
	if err != nil {
		return nil, err
	}
	// PiG wraps the configured instructions in its provider-visible transcript.
	prompt = "\n\n<instructions>\n" + prompt + "\n</instructions>"
	return &octetText{binary: binary, dir: dir, endpoint: endpoint, model: model, prompt: prompt, id: id, tools: append([]agent.AgentTool(nil), d.ExtraTools...), resumed: path != ""}, nil
}

func (s *octetText) Path() string { return octetPrefix + s.id }

func (s *octetText) Abort(context.Context) error {
	s.mu.Lock()
	defer s.mu.Unlock()
	if s.cancel != nil {
		s.cancel()
	}
	return nil
}

func (s *octetText) Close() error {
	s.mu.Lock()
	defer s.mu.Unlock()
	s.closed = true
	if s.cancel != nil {
		s.cancel()
	}
	return nil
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

const octetFrameLimit = 1 << 20

func parseOctetFrame(line []byte, request string, seq int) (octetFrame, error) {
	var frame octetFrame
	if err := json.Unmarshal(line, &frame); err != nil {
		return octetFrame{}, fmt.Errorf("decode Octet host frame: %w", err)
	}
	if frame.Version != 1 || frame.RequestID != request || frame.Seq != seq {
		return octetFrame{}, errors.New("unexpected Octet host frame identity")
	}
	return frame, nil
}

// runOctetTool executes one tool call from the Rust worker. The worker blocks
// until this exact result arrives, so the parent keeps authority and effects.
func (s *octetText) runOctetTool(ctx context.Context, line []byte, in io.Writer) error {
	var call struct {
		Type   string          `json:"type"`
		CallID string          `json:"call_id"`
		Name   string          `json:"name"`
		Args   json.RawMessage `json:"args"`
	}
	if err := json.Unmarshal(line, &call); err != nil {
		return err
	}
	result := struct {
		Type      string `json:"type"`
		CallID    string `json:"call_id"`
		Content   string `json:"content"`
		IsError   bool   `json:"is_error,omitempty"`
		Terminate bool   `json:"terminate,omitempty"`
	}{Type: "tool_result", CallID: call.CallID}
	for _, tool := range s.tools {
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
	if result.Content == "" && !result.IsError {
		result.Content = "No result."
	}
	return json.NewEncoder(in).Encode(result)
}

func (s *octetText) Send(ctx context.Context, message Message, emit func(Delta) error) (Result, error) {
	return s.send(ctx, message, emit, false)
}

// Resume asks the worker to continue the persisted head without a new user
// message, as a host does after recording a tool result before a crash.
func (s *octetText) Resume(ctx context.Context, emit func(Delta) error) (Result, error) {
	return s.send(ctx, Message{}, emit, true)
}

func (s *octetText) send(ctx context.Context, message Message, emit func(Delta) error, resumeOnly bool) (Result, error) {
	texts := make([]string, 0, len(message.Parts))
	if !resumeOnly {
		if message.Reply != nil || len(message.Parts) == 0 {
			return Result{}, errors.New("Octet fixture requires nonempty unquoted text")
		}
		for _, part := range message.Parts {
			if part.Text == nil || *part.Text == "" || part.Attachment != nil {
				return Result{}, errors.New("Octet fixture requires nonempty text parts")
			}
			texts = append(texts, *part.Text)
		}
	}
	s.mu.Lock()
	if s.closed || s.cancel != nil {
		s.mu.Unlock()
		return Result{}, errors.New("Octet fixture session is closed or busy")
	}
	resume, create := s.resumed || resumeOnly, !s.created || resumeOnly
	if resume {
		create = false
	}
	s.created, s.resumed = true, true // The file exists once the host starts.
	ctx, cancel := context.WithCancel(ctx)
	s.cancel = cancel
	s.mu.Unlock()
	defer func() {
		cancel()
		s.mu.Lock()
		s.cancel = nil
		s.mu.Unlock()
	}()

	// No ambient provider auth, extensions, project instructions, or cache warming.
	// The native host disables executable extensions and file mutation in this lane.
	u, _ := url.Parse(s.endpoint) // Already restricted to a literal loopback address.
	profile := fmt.Sprintf(`(version 1)(allow default)(deny network*)(allow network-outbound (remote ip %q))`, "localhost:"+u.Port())
	cmd := exec.CommandContext(ctx, "/usr/bin/sandbox-exec", "-p", profile, s.binary)
	cmd.Dir = s.dir
	cmd.Env = []string{"HOME=" + s.dir, "PATH=/usr/bin:/bin", "OCTET_CACHE_WARMING=off"}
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
		return Result{}, err
	}
	out, err := cmd.StdoutPipe()
	if err != nil {
		return Result{}, err
	}
	if err := cmd.Start(); err != nil {
		return Result{}, err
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
	stdout.Buffer(make([]byte, 4096), octetFrameLimit)
	if err := encoder.Encode(map[string]any{"protocol_version": 1, "request_id": "hello", "command": "hello"}); err != nil {
		return Result{}, err
	}
	if !stdout.Scan() {
		return Result{}, errors.Join(errors.New("Octet host ended before its handshake"), stdout.Err())
	}
	hello, err := parseOctetFrame(stdout.Bytes(), "hello", 1)
	if err != nil {
		return Result{}, err
	}
	var capabilities struct {
		Version  string `json:"sdk_version"`
		Features struct {
			Streaming   bool `json:"streaming"`
			Inline      bool `json:"inline_models"`
			Persist     bool `json:"persistent_sessions"`
			DisplayText bool `json:"prompt_display_text"`
			PolymuxWire bool `json:"polymux_wire"`
		} `json:"features"`
	}
	if err := json.Unmarshal(hello.Data, &capabilities); err != nil {
		return Result{}, err
	}
	if hello.Type != "hello" || capabilities.Version != "0.10.7" ||
		!capabilities.Features.Streaming || !capabilities.Features.Inline || !capabilities.Features.Persist || !capabilities.Features.DisplayText {
		return Result{}, errors.New("expected Octet native host 0.10.7 with streaming, inline models and persistence")
	}

	text := strings.Join(texts, "\n")
	now := time.Now().UTC()
	clock := fmt.Sprintf("Current UTC time: %s (%s)", now.Format(time.RFC3339), now.Weekday())
	const run = "text"
	request := map[string]any{
		"protocol_version": 1, "request_id": run, "command": "run", "run_id": run,
		"session_id": s.id, "workspace": s.dir, "session_dir": s.dir,
		"model": s.model, "provider": "local", "base_url": s.endpoint, "api_key": "fixture",
		"provider_mode": "openai-compatible", "context_window_tokens": DefaultWindow,
		"prompt": clock + "\n" + text, "prompt_display_text": text, "system_prompt": s.prompt,
		"tools": []string{}, "context_files": false, "allow_file_mutation": false, "offline": true,
	}
	if capabilities.Features.PolymuxWire {
		tools := make([]map[string]any, 0, len(s.tools))
		for _, tool := range s.tools {
			schema := tool.Schema()
			tools = append(tools, map[string]any{"name": schema.Name, "description": schema.Description, "parameters": schema.Parameters})
		}
		inputParts := []string{}
		if !resumeOnly {
			inputParts = append(inputParts, clock)
			inputParts = append(inputParts, texts...)
		}
		request = map[string]any{
			"protocol_version": 1, "request_id": run, "command": "run", "run_id": run,
			"session_id": s.id, "dir": s.dir, "create": create, "resume": resume, "model": s.model,
			"base_url": s.endpoint, "context_window_tokens": DefaultWindow,
			"input_parts": inputParts, "display_text": text, "system_prompt": s.prompt,
			"resume_without_input": resumeOnly, "tools": tools,
		}
	} else if resume {
		request["resume_session"] = filepath.Join(s.dir, s.id+".jsonl")
	}
	if err := encoder.Encode(request); err != nil {
		return Result{}, err
	}
	var result Result
	for seq := 1; ; {
		if !stdout.Scan() {
			if ctx.Err() != nil {
				return Result{}, ctx.Err()
			}
			return Result{}, errors.Join(errors.New("Octet host ended before settlement"), stdout.Err())
		}
		line := append([]byte(nil), stdout.Bytes()...)
		var head struct {
			Type string `json:"type"`
		}
		if err := json.Unmarshal(line, &head); err != nil {
			return Result{}, fmt.Errorf("decode Octet host frame: %w", err)
		}
		if head.Type == "tool_call" {
			if err := s.runOctetTool(ctx, line, in); err != nil {
				return Result{}, err
			}
			continue
		}
		frame, err := parseOctetFrame(line, run, seq)
		seq++
		if ctx.Err() != nil {
			return Result{}, ctx.Err()
		}
		if err != nil {
			return Result{}, err
		}
		if frame.RunID != run || frame.SessionID != s.id {
			return Result{}, errors.New("unexpected Octet host run or session")
		}
		switch frame.Type {
		case "accepted":
			var accepted struct {
				Tools []string `json:"registered_tools"`
			}
			if err := json.Unmarshal(frame.Data, &accepted); err != nil {
				return Result{}, err
			}
			if len(accepted.Tools) != 0 {
				return Result{}, errors.New("Octet registered tools in the text fixture")
			}
		case "model_delta":
			var delta struct{ Channel, Text string }
			if err := json.Unmarshal(frame.Data, &delta); err != nil {
				return Result{}, err
			}
			if emit != nil && delta.Channel == "text" {
				if err := emit(Delta{Text: delta.Text}); err != nil {
					return Result{}, err
				}
			}
		case "model_step":
			var step struct {
				RunUsage struct {
					Input  int64 `json:"input_tokens"`
					Output int64 `json:"output_tokens"`
				} `json:"run_usage"`
			}
			if err := json.Unmarshal(frame.Data, &step); err != nil {
				return Result{}, err
			}
			result.Usage = Usage{InputTokens: step.RunUsage.Input, OutputTokens: step.RunUsage.Output}
		case "final_result":
			var final struct {
				Status, Output, Error string
				SessionFile           string `json:"sessionFile"`
			}
			if err := json.Unmarshal(frame.Data, &final); err != nil {
				return Result{}, err
			}
			if final.Status != "completed" {
				return Result{}, fmt.Errorf("Octet run %s: %s", final.Status, final.Error)
			}
			if filepath.Base(final.SessionFile) != s.id+".jsonl" {
				return Result{}, errors.New("unexpected Octet transcript")
			}
			_ = in.Close()
			waited = true
			if err := cmd.Wait(); err != nil {
				return Result{}, fmt.Errorf("close Octet host: %w", err)
			}
			s.mu.Lock()
			s.created, s.resumed = true, true // The JSONL exists after settlement.
			s.mu.Unlock()
			result.Text = final.Output
			return result, nil
		case "protocol_error", "tool_start", "tool_finish":
			return Result{}, fmt.Errorf("unexpected Octet host event %s: %s", frame.Type, frame.Data)
		}
	}
}
