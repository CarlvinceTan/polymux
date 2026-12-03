//go:build unix

package evals

import (
	"bufio"
	"bytes"
	"context"
	"encoding/json"
	"os"
	"os/exec"
	"path/filepath"
	"reflect"
	"testing"
	"time"
)

func TestOctetPromptFence(t *testing.T) {
	worker := os.Getenv("POLYMUX_OCTET_HOST")
	if worker == "" {
		t.Skip("set POLYMUX_OCTET_HOST to the experimental Rust worker")
	}
	worker = absoluteOctetPath(t, worker)
	const prompt = "Keep this prompt exactly once."
	const reply = "Provider ran after prompt commit."
	const hostRun = "run:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
	parts := []string{"Clock", prompt}

	for _, tc := range []struct {
		name          string
		sessionCommit bool
		ack           bool
		reopen        bool
	}{
		{name: "EOF before ACK", sessionCommit: true},
		{name: "ACK continues the turn", ack: true},
		{name: "reopened journal", ack: true, reopen: true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			dir := absoluteOctetPath(t, t.TempDir())
			var steps []Step
			if tc.ack {
				steps = []Step{{Response: func(*ChatRequest) Response {
					return Response{Kind: "text", Text: reply}
				}}}
			}
			provider := StartEmulator(steps)
			defer provider.Close()

			ctx, cancel := context.WithTimeout(t.Context(), 10*time.Second)
			defer cancel()
			journal := filepath.Join(dir, "session.jsonl")
			var previous []byte
			var previousHead string
			if tc.reopen {
				seed := exec.CommandContext(ctx, worker, "--import-pig", "session.jsonl", "durable:1", "assistant")
				seed.Dir = dir
				seed.Stdin = bytes.NewBufferString(`[{"User":["Earlier prompt"]},{"Assistant":{"model":"probe","parts":["Earlier reply"]}}]`)
				if out, err := seed.CombinedOutput(); err != nil {
					t.Fatalf("seed established journal: %v: %s", err, out)
				}
				previous, _, previousHead = readPromptJournal(t, journal)
			}
			cmd := exec.CommandContext(ctx, worker)
			cmd.Dir = dir
			cmd.Env = []string{"HOME=" + dir, "PATH=/usr/bin:/bin", "OCTET_CACHE_WARMING=off"}
			cmd.Stderr = os.Stderr
			stdin, err := cmd.StdinPipe()
			if err != nil {
				t.Fatal(err)
			}
			stdout, err := cmd.StdoutPipe()
			if err != nil {
				t.Fatal(err)
			}
			if err := cmd.Start(); err != nil {
				t.Fatal(err)
			}
			waited := false
			defer func() {
				if !waited {
					cancel()
					_ = cmd.Wait()
				}
			}()

			encoder := json.NewEncoder(stdin)
			send := func(data map[string]any) {
				t.Helper()
				if err := encoder.Encode(data); err != nil {
					t.Fatalf("write %v: %v", data, err)
				}
			}
			scanner := bufio.NewScanner(stdout)
			frame := func() (string, json.RawMessage) {
				t.Helper()
				var message struct {
					Type string
					Data json.RawMessage
				}
				if err := json.Unmarshal(scanner.Bytes(), &message); err != nil {
					t.Fatalf("invalid worker frame %s: %v", scanner.Bytes(), err)
				}
				return message.Type, message.Data
			}
			read := func(want string, dst any) {
				t.Helper()
				if !scanner.Scan() {
					t.Fatalf("worker closed before %s: scan=%v, context=%v", want, scanner.Err(), ctx.Err())
				}
				kind, data := frame()
				if kind != want {
					t.Fatalf("want %s, got %s", want, scanner.Bytes())
				}
				if dst != nil {
					if err := json.Unmarshal(data, dst); err != nil {
						t.Fatalf("invalid %s data: %v", want, err)
					}
				}
			}

			send(map[string]any{"protocol_version": 1, "request_id": "hello", "command": "hello"})
			var hello struct {
				Features struct {
					PromptCommit bool `json:"prompt_commit"`
				}
			}
			read("hello", &hello)
			if !hello.Features.PromptCommit {
				t.Fatal("worker did not advertise prompt_commit")
			}

			send(map[string]any{
				"protocol_version": 1, "request_id": "turn", "command": "run",
				"run_id": "run", "session_id": "session", "dir": dir, "create": !tc.reopen, "resume": tc.reopen,
				"host_run_id":      hostRun,
				"stop_on_host_eof": true, "wait_for_prompt_commit": true,
				"wait_for_session_commit": tc.sessionCommit,
				"base_url":                provider.URL, "model": evalModel, "api_key": evalKey,
				"context_window_tokens": 131072, "input_parts": parts, "display_text": prompt,
				"system_prompt": "",
			})
			read("accepted", nil)
			if tc.sessionCommit {
				send(map[string]any{"type": "session_commit"})
			}
			var checkpoint struct {
				Bytes   int
				Entry   string
				HostRun string `json:"host_run_id"`
			}
			read("prompt_checkpoint", &checkpoint)
			prefix, messages, head := readPromptJournal(t, journal)
			if len(prefix) != checkpoint.Bytes || checkpoint.Entry != head || checkpoint.HostRun != hostRun {
				t.Fatalf("checkpoint %+v does not bind the %d-byte journal head %q to the run", checkpoint, len(prefix), head)
			}
			wantMessages := 1
			if tc.reopen {
				wantMessages += 2
			}
			if len(messages) != wantMessages || !bytes.HasPrefix(prefix, previous) {
				t.Fatalf("checkpoint rewrote the original journal or added unexpected messages:\n%s", prefix)
			}
			user := messages[wantMessages-1]
			if user.ID == "" || user.ID != head || user.Parent != previousHead || user.Value.Assistant != nil ||
				!reflect.DeepEqual(user.Value.User, promptParts(parts...)) {
				t.Fatalf("checkpoint must contain exactly the submitted user message as head:\n%s", prefix)
			}
			if count := provider.Count(); count != 0 {
				t.Fatalf("provider called %d times before prompt commit", count)
			}

			var final struct{ Status, Output, Error string }
			if tc.ack {
				send(map[string]any{"type": "prompt_commit"})
			} else if err := stdin.Close(); err != nil {
				t.Fatal(err)
			}
			for scanner.Scan() {
				kind, data := frame()
				if kind == "final_result" {
					if err := json.Unmarshal(data, &final); err != nil {
						t.Fatalf("invalid final_result: %v", err)
					}
				}
			}
			if err := scanner.Err(); err != nil {
				t.Fatal(err)
			}
			err = cmd.Wait()
			waited = true
			if err != nil || ctx.Err() != nil {
				t.Fatalf("worker did not exit cleanly: wait=%v, context=%v", err, ctx.Err())
			}

			data, messages, head := readPromptJournal(t, journal)
			if err := provider.Done(); err != nil {
				t.Fatal(err)
			}
			if !tc.ack {
				if !bytes.Equal(data, prefix) || provider.Count() != 0 {
					t.Fatalf("EOF before ACK changed the journal or called provider: calls=%d\n%s", provider.Count(), data)
				}
				return
			}
			if final.Status != "completed" || final.Output != reply || provider.Count() != 1 {
				t.Fatalf("ACK did not complete the provider turn: result=%+v, calls=%d", final, provider.Count())
			}
			if !bytes.HasPrefix(data, prefix) || len(messages) != wantMessages+1 {
				t.Fatalf("committed turn rewrote the checkpoint or added unexpected messages:\n%s", data)
			}
			answer := messages[wantMessages]
			if answer.ID == "" || answer.Parent != user.ID || answer.Value.User != nil ||
				!reflect.DeepEqual(answer.Value.Assistant, promptParts(reply)) {
				t.Fatalf("committed turn must preserve the checkpoint and append its assistant reply:\n%s", data)
			}
			if tc.reopen {
				if answer.ID == head || !bytes.Contains(data[len(prefix):], []byte("completed-run-v1")) {
					t.Fatal("reopened PiG journal lost its completion receipt")
				}
			} else if answer.ID != head {
				t.Fatal("assistant is not the head of the new journal")
			}
		})
	}
}

type promptContent struct {
	Content []map[string]string
}

func promptParts(parts ...string) *promptContent {
	content := &promptContent{}
	for _, text := range parts {
		content.Content = append(content.Content, map[string]string{"Text": text})
	}
	return content
}

type promptRecord struct {
	Type, ID, Parent string
	Value            struct {
		Type            string
		User, Assistant *promptContent
	}
}

func readPromptJournal(t *testing.T, path string) ([]byte, []promptRecord, string) {
	t.Helper()
	data, err := os.ReadFile(path)
	if err != nil {
		t.Fatal(err)
	}
	records, complete := bytes.CutSuffix(data, []byte("\n"))
	if !complete {
		t.Fatalf("incomplete JSONL journal: %q", data)
	}
	var messages []promptRecord
	var head string
	for line := range bytes.SplitSeq(records, []byte("\n")) {
		var record promptRecord
		if err := json.Unmarshal(line, &record); err != nil {
			t.Fatalf("invalid JSONL record %q: %v", line, err)
		}
		switch {
		case record.Type == "entry" && record.Value.Type == "message":
			messages = append(messages, record)
		case record.Type == "head":
			head = record.ID
		}
	}
	return data, messages, head
}
