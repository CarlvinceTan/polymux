//go:build unix

package evals

import (
	"bufio"
	"encoding/json"
	"fmt"
	"io"
	"maps"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"reflect"
	"strings"
	"sync/atomic"
	"testing"
	"time"

	"github.com/CarlvinceTan/polymux/apps/server/internal/contract"
)

const providerText = "The live provider is answering."

type providerProbe struct {
	release chan struct{}
	flushed chan struct{}
	session chan string
	calls   atomic.Int32
}

func TestRustServeProviderConfig(t *testing.T) {
	goBin, rustBin, worker := os.Getenv("POLYMUX_GO_SERVER"), os.Getenv("POLYMUX_RUST_SERVER"), os.Getenv("POLYMUX_OCTET_HOST")
	if goBin == "" || rustBin == "" || worker == "" {
		t.Skip("set POLYMUX_GO_SERVER, POLYMUX_RUST_SERVER, and POLYMUX_OCTET_HOST")
	}
	var active atomic.Pointer[providerProbe]
	provider := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		active.Load().respond(w, r)
	}))
	defer provider.Close()
	key := filepath.Join(t.TempDir(), "provider.key")
	if err := os.WriteFile(key, []byte(" disposable-model-key \n"), 0600); err != nil {
		t.Fatal(err)
	}
	config := map[string]any{
		"url": provider.URL + "/v1", "model": evalModel, "keyFile": key,
		"headers":       map[string]string{"X-Polymux-Probe": "from-model-json"},
		"sessionHeader": "X-Probe-Conversation", "contextWindow": 32768,
		"providerDiagnostics": true,
	}
	rustFlags := []string{"--octet-worker", absoluteOctetPath(t, worker), "--octet-agent", agentID}
	for _, bin := range []serveBinary{
		{file: absoluteOctetPath(t, goBin), runtime: "PiG", flags: []string{"--device-listen", "127.0.0.1:0", "--public-listen", "127.0.0.1:0"}},
		{file: absoluteOctetPath(t, rustBin), runtime: "Octet", flags: rustFlags},
		{file: absoluteOctetPath(t, rustBin), runtime: "Octet-default", flags: rustFlags},
		{file: absoluteOctetPath(t, rustBin), runtime: "Octet-overridden", flags: rustFlags},
	} {
		t.Run(bin.runtime, func(t *testing.T) {
			probe := &providerProbe{release: make(chan struct{}), flushed: make(chan struct{}), session: make(chan string, 2)}
			active.Store(probe)
			home := t.TempDir()
			data := filepath.Join(home, "data")
			seedServeAgent(t, data)
			settings := maps.Clone(config)
			switch bin.runtime {
			case "Octet-default":
				delete(settings, "providerDiagnostics")
			case "Octet-overridden":
				settings["url"] = provider.URL + "/old"
				bin.env = []string{"POLYMUX_MODEL_URL=" + provider.URL + "/v1"}
			}
			profile, err := json.Marshal(settings)
			if err != nil {
				t.Fatal(err)
			}
			if err := os.WriteFile(filepath.Join(data, "model.json"), profile, 0600); err != nil {
				t.Fatal(err)
			}
			if bin.runtime == "PiG" {
				bin.env = []string{"POLYMUX_AGENTS=" + filepath.Join(data, "agents.json")}
			}
			process := startServe(t, bin, home, data)
			endpoint := process.url + "/threads/" + agentID
			owner := serveOwner(t, data)
			client := &http.Client{Timeout: 12 * time.Second}
			defer client.CloseIdleConnections()
			serveRequest(t, client, "GET", endpoint+"/stream", "", "", 401).Body.Close()
			stream := serveRequest(t, client, "GET", endpoint+"/stream", owner, "", 200)
			defer stream.Body.Close()
			scan := bufio.NewScanner(stream.Body)
			send := func(id, text string) {
				t.Helper()
				body, _ := json.Marshal(contract.SendRequest{ID: id, Text: text, AttachmentIDs: []string{}})
				serveRequest(t, client, "POST", endpoint+"/messages", owner, string(body), 202).Body.Close()
			}

			send("provider-success", "Give a streaming reply.")
			start := readProviderEvent(t, scan, "run.start")
			waitServeSignal(t, probe.flushed, "provider did not flush both chunks")
			first := make(chan providerEvent, 1)
			go func() {
				event, err := nextProviderEvent(scan, "message.delta", "message.done", "message.error", "run.done")
				first <- providerEvent{event: event, err: err}
			}()
			var initial providerEvent
			select {
			case initial = <-first:
				delta := initial.event
				if initial.err != nil || delta.Type != "message.delta" || delta.Text == nil ||
					*delta.Text == "" || !strings.Contains(providerText, *delta.Text) {
					t.Fatalf("provider still held; expected live text, got %+v (%v)", delta, initial.err)
				}
				t.Log("owner received a text delta before provider completion")
				close(probe.release)
				initial.event = readProviderEvent(t, scan, "message.done", "message.error", "run.done")
			case <-time.After(2 * time.Second):
				close(probe.release)
				if bin.runtime != "PiG" {
					t.Fatal("no Rust text delta while the provider was held")
				}
				t.Log("PARITY GAP: Go emitted no text delta during the held provider stream")
				initial = <-first
				if initial.err == nil && initial.event.Type == "message.delta" {
					initial.event = readProviderEvent(t, scan, "message.done", "message.error", "run.done")
				}
			}
			if initial.err != nil {
				t.Fatal(initial.err)
			}
			done := initial.event
			want := contract.Usage{InputTokens: 23, OutputTokens: 7}
			textMatches := done.Message != nil && len(done.Message.Parts) == 1 &&
				done.Message.Parts[0].Text != nil && *done.Message.Parts[0].Text == providerText
			if done.Type != "message.done" || done.Usage == nil || *done.Usage != want ||
				!textMatches || done.Message.Status != "done" {
				t.Fatalf("unexpected completion: type=%s usage=%+v message=%+v", done.Type, done.Usage, done.Message)
			}
			run := readProviderEvent(t, scan, "run.done")
			if run.Run == nil || run.Run.Status != "completed" || done.RunID == nil || run.Run.ID != *done.RunID {
				t.Fatalf("unexpected completed run: %+v", run.Run)
			}
			t.Logf("live message.done usage: %d input, %d output",
				done.Usage.InputTokens, done.Usage.OutputTokens)

			send("provider-reject", "Make the provider reject this turn.")
			rejected := readProviderEvent(t, scan, "message.error", "message.done", "message.delta", "run.retrying", "run.done")
			if rejected.Type != "message.error" {
				t.Fatalf("expected message.error after provider rejection, got %s", rejected.Type)
			}
			failed := readProviderEvent(t, scan, "run.done")
			const publicMessage = "The agent could not complete this reply."
			detail := `the agent did not answer (model_error): 400: {"message":"Fixture provider rejected the request. [redacted] and [redacted] and [redacted]","type":"invalid_request_error","code":"invalid_request"}`
			if bin.runtime == "Octet-default" || bin.runtime == "Octet-overridden" {
				detail = "Octet worker failed"
			}
			if rejected.Error == nil || rejected.Error.Code != "provider" ||
				rejected.Error.Message != publicMessage || rejected.Message == nil || rejected.Message.Status != "error" ||
				rejected.Error.Detail != detail || rejected.Message.Error == nil || rejected.Message.Error.Detail != "" ||
				rejected.RunID == nil || failed.Run == nil || failed.Run.ID != *rejected.RunID ||
				failed.Run.Status != "failed" || failed.Run.Error == nil ||
				*failed.Run.Error != *rejected.Error {
				t.Fatalf("rejection: event=%s error=%+v message=%+v run=%+v", rejected.Type, rejected.Error, rejected.Message, failed.Run)
			}
			if got := probe.calls.Load(); got != 2 {
				t.Fatalf("provider calls = %d; want one streaming call and one rejection", got)
			}
			if len(probe.session) != 2 {
				t.Fatal("provider did not receive both authenticated model.json requests")
			}
			if first, second := <-probe.session, <-probe.session; first != second || !strings.HasPrefix(first, "polymux-") {
				t.Fatal("configured session header was not stable across the two requests")
			}

			replay := serveRequest(t, client, "GET", fmt.Sprintf("%s/events?after=%d&limit=100", endpoint, start.Seq), owner, "", 200)
			defer replay.Body.Close()
			var events []contract.Event
			if err := json.NewDecoder(replay.Body).Decode(&events); err != nil {
				t.Fatal(err)
			}
			for _, live := range []contract.Event{done, run, rejected, failed} {
				matches := 0
				for _, saved := range events {
					if saved.Seq == live.Seq && reflect.DeepEqual(saved, live) {
						matches++
					}
				}
				if matches != 1 {
					t.Fatalf("replay did not contain the same %s at seq %d", live.Type, live.Seq)
				}
			}
			t.Logf("replay matched completion and rejection; HTTP 400 was not retried; message.error detail=%q; run.done error detail=%q",
				rejected.Error.Detail, failed.Run.Error.Detail)
			stream.Body.Close()
			process.stop(t)
		})
	}
}

func (p *providerProbe) respond(w http.ResponseWriter, r *http.Request) {
	call := p.calls.Add(1)
	var req struct {
		Model  string `json:"model"`
		Stream bool   `json:"stream"`
	}
	err := json.NewDecoder(r.Body).Decode(&req)
	session := r.Header.Get("X-Probe-Conversation")
	if err != nil || r.Method != "POST" || r.URL.Path != "/v1/chat/completions" ||
		req.Model != evalModel || !req.Stream || r.Header.Get("Authorization") != "Bearer disposable-model-key" ||
		r.Header.Get("X-Polymux-Probe") != "from-model-json" || session == "" || call > 2 {
		http.Error(w, "unexpected model.json request", 422)
		return
	}
	p.session <- session
	if call == 2 {
		w.Header().Set("Content-Type", "application/json")
		w.WriteHeader(http.StatusBadRequest)
		fmt.Fprint(w, `{
  "error": {"message": "Fixture provider rejected the request. t\u006fken=diagnostic-only-sentinel and sk-from-model-json-privatepart and token=first\u00a0nonbreaking-suffix",
            "type": "invalid_request_error", "code": "invalid_request"}
}`)
		return
	}
	w.Header().Set("Content-Type", "text/event-stream")
	emit := func(choices string) error {
		fmt.Fprintf(w, "data: {\"id\":\"probe\",\"model\":%q,\"object\":\"chat.completion.chunk\",\"created\":1,\"choices\":%s}\n\n",
			evalModel, choices)
		return http.NewResponseController(w).Flush()
	}
	if err := emit(`[{"index":0,"delta":{"role":"assistant","content":"The live provider"},"finish_reason":null}]`); err != nil {
		return
	}
	// PiG publishes partial durable snapshots on a throttle; exercise two chunks before the hold.
	timer := time.NewTimer(250 * time.Millisecond)
	defer timer.Stop()
	select {
	case <-timer.C:
	case <-r.Context().Done():
		return
	}
	if err := emit(`[{"index":0,"delta":{"content":" is answering."},"finish_reason":null}]`); err != nil {
		return
	}
	close(p.flushed)
	select {
	case <-p.release:
	case <-r.Context().Done():
		return
	}
	_ = emit(`[{"index":0,"delta":{},"finish_reason":"stop"}]`)
	fmt.Fprintf(w, "data: {\"id\":\"probe\",\"model\":%q,\"object\":\"chat.completion.chunk\",\"created\":1,\"choices\":[],\"usage\":{\"prompt_tokens\":23,\"completion_tokens\":7,\"total_tokens\":30}}\n\n"+
		"data: [DONE]\n\n", evalModel)
}

func readProviderEvent(t *testing.T, scan *bufio.Scanner, kinds ...string) contract.Event {
	t.Helper()
	event, err := nextProviderEvent(scan, kinds...)
	if err != nil {
		t.Fatal(err)
	}
	return event
}

type providerEvent struct {
	event contract.Event
	err   error
}

func nextProviderEvent(scan *bufio.Scanner, kinds ...string) (contract.Event, error) {
	for scan.Scan() {
		data, ok := strings.CutPrefix(scan.Text(), "data: ")
		if !ok {
			continue
		}
		var event contract.Event
		if err := json.Unmarshal([]byte(data), &event); err != nil {
			return contract.Event{}, err
		}
		if event.Type == "message.done" && event.RunID == nil {
			continue // The user's accepted message also emits message.done.
		}
		for _, kind := range kinds {
			if kind == event.Type {
				return event, nil
			}
		}
	}
	err := scan.Err()
	if err == nil {
		err = io.EOF
	}
	return contract.Event{}, fmt.Errorf("SSE ended before %v: %w", kinds, err)
}
