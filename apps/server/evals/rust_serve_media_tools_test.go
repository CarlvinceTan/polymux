//go:build unix

package evals

import (
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"regexp"
	"sort"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/CarlvinceTan/polymux/apps/server/internal/settings"
)

const mediaPNG = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+jRZkAAAAASUVORK5CYII="

var mediaMP4 = []byte{0, 0, 0, 24, 'f', 't', 'y', 'p', 'm', 'p', '4', '2', 0, 0, 0, 0, 'm', 'p', '4', '2', 'i', 's', 'o', 'm'}

// mediaFake is a loopback image and video provider that answers by what the prompt asks for.
type mediaFake struct {
	mu   sync.Mutex
	seen map[string]bool
	url  string
}

func (f *mediaFake) note(line string) {
	f.mu.Lock()
	defer f.mu.Unlock()
	f.seen[line] = true
}

func (f *mediaFake) lines() []string {
	f.mu.Lock()
	defer f.mu.Unlock()
	var out []string
	for line := range f.seen {
		out = append(out, line)
	}
	sort.Strings(out)
	return out
}

var operationName = regexp.MustCompile("[^a-z]+")

func (f *mediaFake) serve(w http.ResponseWriter, r *http.Request) {
	body, _ := io.ReadAll(r.Body)
	auth := "key"
	if strings.HasPrefix(r.URL.Path, "/openai/") {
		auth = "bearer"
	}
	if (auth == "key" && r.Header.Get("X-Goog-Api-Key") != "fixture-key") || (auth == "bearer" && r.Header.Get("Authorization") != "Bearer fixture-key") {
		f.note(fmt.Sprintf("%s %s unauthorised", r.Method, r.URL.Path))
		http.Error(w, "credential missing", http.StatusUnauthorized)
		return
	}
	f.note(fmt.Sprintf("%s %s %s %s", r.Method, r.URL.Path, auth, body))
	var request struct {
		Prompt   string `json:"prompt"`
		Contents []struct {
			Parts []struct {
				Text string `json:"text"`
			} `json:"parts"`
		} `json:"contents"`
		Instances []struct {
			Prompt string `json:"prompt"`
		} `json:"instances"`
	}
	_ = json.Unmarshal(body, &request)
	prompt := request.Prompt
	if len(request.Contents) > 0 && len(request.Contents[0].Parts) > 0 {
		prompt = request.Contents[0].Parts[0].Text
	}
	if len(request.Instances) > 0 {
		prompt = request.Instances[0].Prompt
	}
	switch {
	case strings.Contains(prompt, "boom"):
		http.Error(w, "sk-secret-in-body", http.StatusInternalServerError)
	case strings.HasSuffix(r.URL.Path, ":generateContent"):
		switch {
		case strings.Contains(prompt, "empty"):
			fmt.Fprint(w, `{"candidates":[]}`)
		case strings.Contains(prompt, "thought"):
			fmt.Fprintf(w, `{"candidates":[{"content":{"parts":[{"thought":true,"inlineData":{"mimeType":"image/png","data":"AAAA"}},{"text":"hi"},{"inlineData":{"mimeType":"image/png","data":%q}}]}}]}`, mediaPNG)
		case strings.Contains(prompt, "text-only"):
			fmt.Fprint(w, `{"candidates":[{"content":{"parts":[{"text":"no picture"}]}}]}`)
		default:
			fmt.Fprintf(w, `{"candidates":[{"content":{"parts":[{"inlineData":{"mimeType":"image/png","data":%q}}]}}]}`, mediaPNG)
		}
	case strings.HasSuffix(r.URL.Path, "/images/generations"):
		fmt.Fprintf(w, `{"data":[{"b64_json":%q}]}`, mediaPNG)
	case strings.HasSuffix(r.URL.Path, ":predictLongRunning"):
		if strings.Contains(prompt, "invalid-op") {
			fmt.Fprint(w, `{"name":"/absolute"}`)
			return
		}
		fmt.Fprintf(w, `{"name":"models/eval-video/operations/%s"}`, operationName.ReplaceAllString(strings.ToLower(prompt), ""))
	case strings.Contains(r.URL.Path, "/operations/"):
		switch {
		case strings.Contains(r.URL.Path, "slow"):
			fmt.Fprint(w, `{"done":false}`)
		case strings.Contains(r.URL.Path, "fail"):
			fmt.Fprint(w, `{"done":true,"error":{"message":"refused"}}`)
		case strings.Contains(r.URL.Path, "foreign"):
			fmt.Fprint(w, `{"done":true,"response":{"generateVideoResponse":{"generatedSamples":[{"video":{"uri":"https://elsewhere.example/video"}}]}}}`)
		case strings.Contains(r.URL.Path, "notvideo"):
			fmt.Fprintf(w, `{"done":true,"response":{"generateVideoResponse":{"generatedSamples":[{"video":{"uri":%q}}]}}}`, f.url+"/text")
		default:
			fmt.Fprintf(w, `{"done":true,"response":{"generateVideoResponse":{"generatedSamples":[{"video":{"uri":%q}}]}}}`, f.url+"/video")
		}
	case r.URL.Path == "/video":
		w.Header().Set("Content-Type", "video/mp4")
		_, _ = w.Write(mediaMP4)
	case r.URL.Path == "/text":
		fmt.Fprint(w, "not a video")
	default:
		http.NotFound(w, r)
	}
}

// mediaJobID finds the journal id of the job made for this prompt.
func mediaJobID(e *deferredEnv, kind, prompt string) string {
	files, _ := filepath.Glob(filepath.Join(e.data, "media-jobs", "*.json"))
	for _, file := range files {
		data, _ := os.ReadFile(file)
		var job struct{ ID, Kind, Prompt string }
		if json.Unmarshal(data, &job) == nil && job.Kind == kind && job.Prompt == prompt {
			return job.ID
		}
	}
	return "00000000000000000000000000000000"
}

func poll(prompt string) deferredCall {
	return deferredCall{name: "generate_video", args: func(e *deferredEnv) map[string]any {
		return map[string]any{"job_id": mediaJobID(e, "video", prompt)}
	}}
}

// mediaJobs lists what the journal holds, one line a job.
func mediaJobs(e *deferredEnv) []string {
	files, _ := filepath.Glob(filepath.Join(e.data, "media-jobs", "*.json"))
	var lines []string
	for _, file := range files {
		data, _ := os.ReadFile(file)
		var job map[string]any
		if json.Unmarshal(data, &job) != nil {
			continue
		}
		delete(job, "nextAt")
		delete(job, "id")
		delete(job, "owner")
		delete(job, "conversation")
		delete(job, "message")
		delete(job, "call")
		if operation, ok := job["operation"].(string); ok && strings.Contains(operation, "/") {
			job["operation"] = operation
		}
		out, _ := json.Marshal(job)
		bin := "no bytes"
		if info, err := os.Stat(strings.TrimSuffix(file, ".json") + ".bin"); err == nil {
			bin = fmt.Sprintf("%d bytes", info.Size())
		}
		lines = append(lines, "job: "+e.normalise(string(out))+" | "+bin)
	}
	sort.Strings(lines)
	return lines
}

// TestRustServeMediaTools drives generate_image and generate_video against a loopback provider on both servers:
// what the model reads back, the attachments and journal each leaves, and what the provider was asked.
//
//	go test -count=1 -v -tags sqlite_fts5 -run '^TestRustServeMediaTools$' .
func TestRustServeMediaTools(t *testing.T) {
	var fake *mediaFake
	key := func(e *deferredEnv, id string) {
		var list []struct {
			ID          string
			Connections []struct{ ID string }
		}
		body := e.call("GET", "/providers", "", 200)
		if err := json.Unmarshal(body, &list); err != nil {
			t.Fatal(err)
		}
		for _, provider := range list {
			if provider.ID == id && len(provider.Connections) > 0 {
				e.call("PUT", "/providers/"+id+"/connections/"+provider.Connections[0].ID+"/key", `{"key":"fixture-key"}`, 200)
				return
			}
		}
		t.Fatalf("no connection for provider %s", id)
	}
	order := func(e *deferredEnv, field, mode string, steps ...map[string]string) {
		body, _ := json.Marshal(map[string]any{field: map[string]any{"mode": mode, "models": steps}})
		e.call("PATCH", "/settings", string(body), 200)
	}
	// The worker finishes a background job on its own clock and in the order of its random job IDs, so each job gets
	// a scenario of its own and the scenario waits for it.
	background := func(label, prompt string, want int) deferredScenario {
		return deferredScenario{label: label, chat: "direct", quiet: true, calls: []deferredCall{
			plain("generate_video", map[string]any{"prompt": prompt}),
		}, after: func(e *deferredEnv) []string {
			deadline := time.Now().Add(45 * time.Second)
			for time.Now().Before(deadline) {
				var count int
				if err := e.db.QueryRow("SELECT count(*) FROM messages WHERE id LIKE 'media-result:%'").Scan(&count); err == nil && count == want {
					break
				}
				time.Sleep(200 * time.Millisecond)
			}
			e.settle()
			e.indexed()
			return e.snapshot("messages", "attachments", "events")
		}}
	}
	scenarios := []deferredScenario{
		{label: "load", chat: "direct", calls: []deferredCall{
			plain("tool_search", map[string]any{"query": "generate_image generate_video", "limit": 5}),
		}},
		{label: "none", chat: "direct", prepare: func(e *deferredEnv) {
			order(e, "imageOrder", "custom", map[string]string{"provider": "absent", "model": "none"})
			order(e, "videoOrder", "custom", map[string]string{"provider": "absent", "model": "none"})
		}, calls: []deferredCall{
			plain("generate_image", map[string]any{"prompt": "A blue kite"}),
			plain("generate_video", map[string]any{"prompt": "A blue kite"}),
			plain("generate_video", map[string]any{"job_id": "00000000000000000000000000000000"}),
			plain("generate_video", map[string]any{"job_id": "xyz"}),
			plain("generate_video", map[string]any{"prompt": "p", "job_id": "00000000000000000000000000000000"}),
			plain("generate_video", map[string]any{}),
			plain("generate_image", map[string]any{"prompt": "   "}),
		}},
		{label: "keys", chat: "direct", prepare: func(e *deferredEnv) {
			order(e, "imageOrder", "custom", map[string]string{"provider": "fake", "model": "eval-image"})
		}, calls: []deferredCall{
			plain("generate_image", map[string]any{"prompt": "A blue kite"}),
		}},
		{label: "image", chat: "direct", prepare: func(e *deferredEnv) {
			key(e, "fake")
			order(e, "imageOrder", "auto")
		}, calls: []deferredCall{
			plain("generate_image", map[string]any{"prompt": "A blue kite"}),
			plain("generate_image", map[string]any{"prompt": "A blue kite"}),
			plain("generate_image", map[string]any{"prompt": "thought first"}),
			plain("generate_image", map[string]any{"prompt": "empty"}),
			plain("generate_image", map[string]any{"prompt": "text-only"}),
			plain("generate_image", map[string]any{"prompt": "boom"}),
			plain("generate_image", map[string]any{"prompt": "凧が空を飛ぶ & <tag>"}),
		}},
		{label: "openai", chat: "direct", prepare: func(e *deferredEnv) {
			key(e, "fake-openai")
			order(e, "imageOrder", "custom", map[string]string{"provider": "fake-openai", "model": "gpt-eval"})
		}, calls: []deferredCall{
			plain("generate_image", map[string]any{"prompt": "Openai kite"}),
			plain("generate_video", map[string]any{"prompt": "Openai video"}),
		}},
		{label: "video", chat: "direct", prepare: func(e *deferredEnv) {
			order(e, "imageOrder", "auto")
			order(e, "videoOrder", "auto")
		}, calls: []deferredCall{
			plain("generate_video", map[string]any{"prompt": "The kite flies"}),
			poll("The kite flies"),
			poll("The kite flies"),
			plain("generate_video", map[string]any{"prompt": "invalid-op video"}),
			plain("generate_video", map[string]any{"prompt": "boom video"}),
			plain("generate_video", map[string]any{"prompt": "foreign video"}),
			poll("foreign video"),
			plain("generate_video", map[string]any{"prompt": "notvideo video"}),
			poll("notvideo video"),
			plain("generate_video", map[string]any{"prompt": "slow video"}),
			poll("slow video"),
		}},
		{label: "group", chat: "group", calls: []deferredCall{
			plain("generate_image", map[string]any{"prompt": "Group kite"}),
			plain("generate_video", map[string]any{"prompt": "Group video"}),
			poll("Group video"),
		}},
		background("background fail", "fail video", 1),
		background("background", "Background video", 2),
	}
	runDeferredScenarios(t, scenarios, deferredOptions{
		before: func(t *testing.T, e *deferredEnv) {
			fake = &mediaFake{seen: map[string]bool{}}
			server := httptest.NewServer(http.HandlerFunc(fake.serve))
			t.Cleanup(server.Close)
			fake.url = server.URL
			preferences, err := settings.Open(filepath.Join(e.data, "settings.json"))
			if err != nil {
				t.Fatal(err)
			}
			image := settings.Model{ID: "eval-image", Enabled: true, Tags: []string{"image-gen"}}
			video := settings.Model{ID: "eval-video", Enabled: true, Tags: []string{"video-gen"}}
			if err := preferences.SetProviders([]settings.Provider{
				{ID: "fake", Type: "gemini", Name: "fake", BaseURL: fake.url + "/v1beta", Enabled: true, Models: []settings.Model{image, video}},
				{ID: "fake-openai", Type: "openai", Name: "fake-openai", BaseURL: fake.url + "/openai/v1", Enabled: true, Models: []settings.Model{{ID: "gpt-eval", Enabled: true, Tags: []string{"image-gen"}}}},
			}); err != nil {
				t.Fatal(err)
			}
		},
		extra: func(e *deferredEnv) []string {
			lines := mediaJobs(e)
			for _, line := range fake.lines() {
				lines = append(lines, "provider: "+line)
			}
			return lines
		},
	})
}
