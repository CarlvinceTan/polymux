//go:build darwin

package evals

import (
	"bytes"
	"crypto/sha256"
	"encoding/base64"
	"encoding/json"
	"fmt"
	"image"
	"image/color"
	"image/png"
	"io"
	"log/slog"
	"net/http"
	"net/http/httptest"
	"net/http/httputil"
	"net/url"
	"os"
	"path/filepath"
	"slices"
	"strconv"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/CarlvinceTan/polymux/apps/server/internal/agentruntime"
	"github.com/CarlvinceTan/polymux/apps/server/internal/contract"
	"github.com/CarlvinceTan/polymux/apps/server/internal/plugins"
	"github.com/CarlvinceTan/polymux/apps/server/internal/server"
	"github.com/CarlvinceTan/polymux/apps/server/internal/settings"
	"github.com/CarlvinceTan/polymux/apps/server/internal/store"
)

const imageTool = "generate_image"
const imagePrompt = "A blue kite"
const imageReceipt = "Attached Generated image.png to the conversation."
const imageDenied = "The person declined this call."
const imageReply = "I handled the image request."

var fixturePixel = color.NRGBA{R: 30, G: 100, B: 240, A: 255}

func TestRustServerOctetImage(t *testing.T) {
	binary, worker := reactionBinaries(t)
	pixel := image.NewNRGBA(image.Rect(0, 0, 1, 1))
	pixel.SetNRGBA(0, 0, fixturePixel)
	var encoded bytes.Buffer
	if err := png.Encode(&encoded, pixel); err != nil {
		t.Fatal(err)
	}
	fixturePNG := encoded.Bytes()
	for _, scenario := range []string{"deny", "allow", "crash"} {
		t.Run(scenario, func(t *testing.T) {
			var profile []byte
			var live, recovered []string
			for i, kind := range []string{"go", "rust"} {
				if !t.Run(kind, func(t *testing.T) {
					dir, db, def := reactionDB(t)
					posted, release := make(chan struct{}, 4), make(chan struct{})
					end := sync.OnceFunc(func() { close(release) })
					effect := filepath.Join(dir, "image-submissions")
					service := imageService(t, db, effect, posted, release, scenario == "crash", fixturePNG)
					defer service.Close()
					defer end()
					if i == 0 {
						seedImageGate(t, dir, service.URL, db)
					}
					result := imageReceipt
					if scenario == "deny" {
						result = imageDenied
					}
					hold := make(chan struct{})
					finish := sync.OnceFunc(func() { close(hold) })
					steps := []Step{Fixed(nil, ToolReply(scriptedCall, imageTool, map[string]any{"prompt": imagePrompt}))}
					if scenario != "crash" {
						steps = append(steps, Step{Expect: func(req *ChatRequest) error {
							if !hasToolResult(req, scriptedCall, result) {
								message, _ := toolMessage(req, scriptedCall)
								return fmt.Errorf("image tool output %q, want %q", contentText(message.Content), result)
							}
							return nil
						}, Response: func(*ChatRequest) Response { <-hold; return TextReply(imageReply) }})
					}
					provider := StartEmulator(steps)
					defer provider.Close()
					defer finish()
					var stop func()
					defer func() {
						if stop != nil {
							stop()
						}
					}()
					var base string
					if i == 0 {
						if scenario == "crash" {
							base, stop = startImageChild(t, dir, provider.URL)
						} else {
							base, stop = goImageServer(t, dir, provider.URL, db, def)
						}
						waitImageGate(t, base)
					} else {
						base, stop = startRustAdmission(t, binary, worker, dir, provider.URL, imageProfile(t, profile, service.URL))
					}
					cursor, start := octetCursor(t, db), time.Now()
					postOctetText(t, base, contract.SendRequest{ID: firstJob, Text: freshInput}, http.StatusAccepted)
					run := RunID(firstJob, agentID)
					card := "approval:" + run + ":"+scriptedCall
					waitImageCard(t, db, card, "pending", "")
					checkImageReceipt(t, db, run, "")
					checkImageCount(t, effect, 0)
					option, status := "allow_once", "allowed"
					if scenario == "deny" {
						option, status = "deny", "denied"
					}
					answerImage(t, base, card, option)
					waitImageCard(t, db, card, status, option)
					if scenario != "deny" {
						select {
						case <-posted:
						case <-time.After(5 * time.Second):
							t.Fatalf("media request did not arrive: %v", provider.Failures())
						}
					}
					if scenario == "crash" {
						checkImageReceipt(t, db, run, "started")
						checkImageJob(t, dir, "uncertain", false)
						checkImageCount(t, effect, 1)
						stop()
						stop = nil
						end()
						if err := provider.Done(); err != nil {
							t.Fatal(err)
						}
						if i == 0 {
							profile = requestProfile(t, provider.Requests()[0])
						}
						cut := fetchAfterCrash(t, db, cursor, start)
						if i == 0 {
							live = cut
						} else {
							compareImageTrace(t, live, cut)
						}
						cursor = octetCursor(t, db)
						restart := StartEmulator(nil)
						defer restart.Close()
						if i == 0 {
							base, stop = goImageServer(t, dir, restart.URL, db, def)
						} else {
							base, stop = startRustAdmission(t, binary, worker, dir, restart.URL, imageProfile(t, profile, service.URL))
						}
						trace := readOctetTurn(t, base, cursor, start, "interrupted", &turnTiming{}, func() {})
						checkLedgerRestartEvents(t, trace)
						if replay := fetchOctetEvents(t, base, cursor, start); !slices.Equal(trace, replay) {
							t.Fatal("restart SSE and replay differ")
						}
						checkImageReceipt(t, db, run, "unknown")
						checkImageJob(t, dir, "uncertain", false)
						checkImageCount(t, effect, 1)
						got, err := db.Run(t.Context(), run)
						if err != nil || got.Status != "interrupted" || len(got.Tools) != 1 || got.Tools[0].Status != "interrupted" || restart.Count() != 0 {
							t.Fatalf("unexpected restart: %+v (%v), model requests=%d", got, err, restart.Count())
						}
						if err := restart.Done(); err != nil {
							t.Fatal(err)
						}
						var job string
						if err := db.DB.QueryRow("SELECT state FROM jobs WHERE id=?", firstJob).Scan(&job); err != nil || job != "done" {
							t.Fatalf("interrupted job remained runnable: %q (%v)", job, err)
						}
						if i == 0 {
							recovered = trace
						} else {
							compareImageTrace(t, recovered, trace)
						}
						t.Logf("one durable submission; started → unknown; %d recovery SSE events; no provider replay or attachment", len(trace))
						checkImageOutput(t, db, run, nil)
						return
					}
					trace := readOctetTurn(t, base, cursor, start, "completed", &turnTiming{}, finish)
					if replay := fetchOctetEvents(t, base, cursor, start); !slices.Equal(trace, replay) {
						t.Fatal("live and replayed approval events differ")
					}
					reply := imageReply
					if scenario == "allow" {
						reply = "Generated image.png\n" + reply
					}
					checkHTTPJob(t, db, firstJob, freshInput, reply, 1, 1, true)
					if err := provider.Done(); err != nil {
						t.Fatal(err)
					}
					if scenario == "deny" {
						checkImageReceipt(t, db, run, "")
						checkImageCount(t, effect, 0)
						if files, _ := filepath.Glob(filepath.Join(dir, "media-jobs", "*")); len(files) != 0 {
							t.Fatal("denial wrote a media journal")
						}
					} else {
						checkImageReceipt(t, db, run, "returned")
						checkImageJob(t, dir, "ready", true)
						checkImageCount(t, effect, 1)
					}
					var wantPNG []byte
					if scenario == "allow" {
						wantPNG = fixturePNG
					}
					checkImageOutput(t, db, run, wantPNG)
					if i == 0 {
						profile, live = requestProfile(t, provider.Requests()[0]), trace
					} else {
						compareImageTrace(t, live, trace)
					}
					t.Logf("approval %s; %d matching streamed and replayed SSE events", status, len(trace))
				}) {
					return
				}
			}
		})
	}
}

func imageService(t *testing.T, db *store.Store, effect string, posted chan<- struct{}, release <-chan struct{}, park bool, fixturePNG []byte) *httptest.Server {
	t.Helper()
	return httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "application/json")
		switch r.URL.Path {
		case "/gate":
			var call plugins.Call
			var args struct{ Prompt string }
			if r.Method != http.MethodPost || json.NewDecoder(r.Body).Decode(&call) != nil ||
				call.Tool != imageTool || call.Chat != agentID || call.Agent != agentID ||
				json.Unmarshal(call.Args, &args) != nil || args.Prompt != imagePrompt {
				http.Error(w, "wrong gate scope", http.StatusBadRequest)
				return
			}
			decision := plugins.Decision{}
			switch call.Answer {
			case "":
				decision.Ask = &plugins.Ask{Title: "Generate this image?", Detail: imagePrompt, Options: []plugins.AskOption{
					{ID: "allow_once", Label: "Allow once", Outcome: "allow"},
					{ID: "deny", Label: "Deny", Outcome: "deny"},
				}}
			case "allow_once":
				decision.Allow = true
			default:
				decision.Reason = imageDenied
			}
			_ = json.NewEncoder(w).Encode(decision)
		case "/v1/images/generations":
			var request struct {
				Model, Prompt, OutputFormat string
				N                           int
			}
			var raw map[string]json.RawMessage
			if r.Method != http.MethodPost || r.Header.Get("Authorization") != "Bearer media-test-key" ||
				json.NewDecoder(r.Body).Decode(&raw) != nil || len(raw) != 4 ||
				json.Unmarshal(raw["model"], &request.Model) != nil || request.Model != "test-model" ||
				json.Unmarshal(raw["prompt"], &request.Prompt) != nil || request.Prompt != imagePrompt ||
				json.Unmarshal(raw["output_format"], &request.OutputFormat) != nil || request.OutputFormat != "png" ||
				json.Unmarshal(raw["n"], &request.N) != nil || request.N != 1 {
				t.Error("incorrect image submission")
				http.Error(w, "invalid", 400)
				return
			}
			run := RunID(firstJob, agentID)
			card, err := db.ApprovalCard(r.Context(), agentID, "approval:"+run+":"+scriptedCall)
			var receipt string
			receiptErr := db.DB.QueryRowContext(r.Context(),
				"SELECT status FROM effects WHERE run_id=? AND call_id='scripted-call'", run).Scan(&receipt)
			files, _ := filepath.Glob(filepath.Join(filepath.Dir(effect), "media-jobs", "*.json"))
			var intent []byte
			if len(files) == 1 {
				intent, _ = os.ReadFile(files[0])
			}
			if err != nil || card.Parts[0].Approval.Status != "allowed" || receiptErr != nil ||
				receipt != "started" || !bytes.Contains(intent, []byte(`"status":"uncertain"`)) {
				t.Error("image request crossed the approval or durable reservation boundary")
				http.Error(w, "no committed intent", 500)
				return
			}
			file, err := os.OpenFile(effect, os.O_CREATE|os.O_WRONLY|os.O_APPEND, 0600)
			if err != nil {
				t.Error(err)
				http.Error(w, "write failed", 500)
				return
			}
			_, writeErr := file.WriteString(imagePrompt + "\n")
			syncErr, closeErr := file.Sync(), file.Close()
			if writeErr != nil || syncErr != nil || closeErr != nil {
				t.Error("effect did not persist")
				http.Error(w, "write failed", 500)
				return
			}
			select {
			case posted <- struct{}{}:
			default:
				t.Error("too many image submissions")
			}
			if park {
				<-release
			}
			fmt.Fprintf(w, `{"data":[{"b64_json":%q}]}`, base64.StdEncoding.EncodeToString(fixturePNG))
		default:
			http.NotFound(w, r)
		}
	}))
}

func seedImageGate(t *testing.T, dir, endpoint string, db *store.Store) {
	t.Helper()
	preferences, err := settings.Open(filepath.Join(dir, "settings.json"))
	if err != nil {
		t.Fatal(err)
	}
	if err := preferences.SetProviders([]settings.Provider{
		{ID: "media-test", Name: "Media", Type: "openai", BaseURL: endpoint + "/v1", Enabled: true,
			Headers: map[string]string{"Authorization": "Bearer media-test-key"},
			Models:  []settings.Model{{ID: "test-model", Enabled: true, Tags: []string{"image-gen"}}}},
	}); err != nil {
		t.Fatal(err)
	}
	const name = "image-gate"
	root := filepath.Join(dir, "plugins", name, "package")
	if err := os.MkdirAll(root, 0700); err != nil {
		t.Fatal(err)
	}
	bin, err := os.Executable()
	if err != nil {
		t.Fatal(err)
	}
	script := fmt.Sprintf("#!/bin/sh\nexport IMAGE_GATE_TARGET=%q\nexec %q -test.run='^TestImageGateChild$'\n", endpoint, bin)
	if err := os.WriteFile(filepath.Join(root, "gate"), []byte(script), 0700); err != nil {
		t.Fatal(err)
	}
	record, err := json.Marshal(map[string]any{"state": "ready", "title": "Image gate", "kind": "scoped",
		"manifest": plugins.Manifest{Name: name, Title: "Image gate", Kind: "scoped", Service: "gate", Provides: []string{"gate"}},
	})
	if err != nil {
		t.Fatal(err)
	}
	if err := db.SavePlugin(t.Context(), name, record); err != nil {
		t.Fatal(err)
	}
	if err := db.SetPluginChats(t.Context(), name, []string{agentID}); err != nil {
		t.Fatal(err)
	}
}

func TestImageGateChild(t *testing.T) {
	target, port, token := os.Getenv("IMAGE_GATE_TARGET"), os.Getenv("POLYMUX_PLUGIN_PORT"), os.Getenv("POLYMUX_PLUGIN_TOKEN")
	if target == "" || port == "" || token == "" {
		t.Skip("plugin child only")
	}
	u, err := url.Parse(target)
	if err != nil || u.Scheme != "http" || u.Hostname() != "127.0.0.1" {
		t.Fatal("not a loopback fixture endpoint")
	}
	proxy := httputil.NewSingleHostReverseProxy(u)
	director := proxy.Director
	proxy.Director = func(r *http.Request) { director(r); r.Header.Del("Authorization") }
	if err := os.WriteFile(filepath.Join(os.Getenv("POLYMUX_PLUGIN_DATA"), "pid"), []byte(strconv.Itoa(os.Getpid())), 0600); err != nil {
		t.Fatal(err)
	}
	mux := http.NewServeMux()
	mux.HandleFunc("GET /health", func(w http.ResponseWriter, r *http.Request) { w.WriteHeader(200) })
	mux.Handle("POST /gate", proxy)
	server := &http.Server{Addr: "127.0.0.1:" + port, Handler: http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.Header.Get("Authorization") != "Bearer "+token {
			http.Error(w, "unauthorized", 401)
			return
		}
		mux.ServeHTTP(w, r)
	}), ReadHeaderTimeout: 3 * time.Second}
	if err := server.ListenAndServe(); err != nil {
		t.Fatal(err)
	}
}

func waitImageGate(t *testing.T, base string) {
	t.Helper()
	client := &http.Client{Timeout: time.Second}
	for deadline := time.Now().Add(6 * time.Second); time.Now().Before(deadline); time.Sleep(20 * time.Millisecond) {
		if resp, err := client.Get(base + "/plugins/image-gate/api/health"); err == nil {
			resp.Body.Close()
			if resp.StatusCode == 200 {
				return
			}
		}
	}
	t.Fatal("image gate never became ready through the Go manager")
}

func goImageServer(t *testing.T, dir, endpoint string, db *store.Store, def agentruntime.Definition) (string, func()) {
	t.Helper()
	api, err := server.New(t.Context(), db, server.Config{DataDir: dir, Model: evalModel, Definitions: []agentruntime.Definition{def},
		Factory: scopedOctetFactory(dir, endpoint, imageTool), Log: slog.New(slog.NewTextHandler(io.Discard, nil))})
	if err != nil {
		t.Fatal(err)
	}
	web := httptest.NewServer(api)
	return web.URL, func() { web.Close(); api.Close() }
}

func startImageChild(t *testing.T, dir, endpoint string) (string, func()) {
	t.Helper()
	child := startOctetChild(t, dir, endpoint, "image", "")
	stop := sync.OnceFunc(func() {
		killGroup(t, child.Process.Pid)
		for _, file := range []string{filepath.Join(dir, "worker.pid"), filepath.Join(dir, "plugins", "image-gate", "data", "pid")} {
			if raw, err := os.ReadFile(file); err == nil {
				if pid, err := strconv.Atoi(string(raw)); err == nil {
					killGroup(t, pid)
				}
			}
		}
		_ = child.Wait()
	})
	var base string
	ready := false
	defer func() {
		if !ready {
			stop()
		}
	}()
	waitFixtureCut(t, filepath.Join(dir, "image-ready"), func(raw []byte) bool {
		base = string(raw)
		return strings.HasPrefix(base, "http://127.0.0.1:")
	})
	ready = true
	return base, stop
}

func imageProfile(t *testing.T, profile []byte, service string) []byte {
	t.Helper()
	var value map[string]any
	if err := json.Unmarshal(profile, &value); err != nil {
		t.Fatal(err)
	}
	value["fixture_image"] = service
	body, err := json.Marshal(value)
	if err != nil {
		t.Fatal(err)
	}
	return body
}

func waitImageCard(t *testing.T, db *store.Store, id, status, option string) {
	t.Helper()
	for deadline := time.Now().Add(5 * time.Second); time.Now().Before(deadline); time.Sleep(15 * time.Millisecond) {
		card, err := db.ApprovalCard(t.Context(), agentID, id)
		if err == nil {
			a := card.Parts[0].Approval
			if a.Status == status && (option == "" && a.AnswerID == nil || a.AnswerID != nil && *a.AnswerID == option) {
				return
			}
		}
	}
	t.Fatalf("approval never reached %s", status)
}

func answerImage(t *testing.T, base, id, option string) {
	t.Helper()
	client := &http.Client{Timeout: time.Second}
	for deadline := time.Now().Add(3 * time.Second); time.Now().Before(deadline); time.Sleep(15 * time.Millisecond) {
		resp, err := client.Post(base+"/threads/"+agentID+"/messages/"+id+"/approval", "application/json",
			strings.NewReader(fmt.Sprintf(`{"optionID":%q}`, option)))
		if err != nil {
			t.Fatal(err)
		}
		body, _ := io.ReadAll(resp.Body)
		resp.Body.Close()
		if resp.StatusCode == 200 {
			return
		}
		if resp.StatusCode != 409 {
			t.Fatalf("answer: %s %s", resp.Status, body)
		}
	}
	t.Fatal("approval answer was not accepted")
}

func checkImageReceipt(t *testing.T, db *store.Store, run, state string) {
	t.Helper()
	var got, name, digest string
	err := db.DB.QueryRow("SELECT status,name,digest FROM effects WHERE run_id=? AND call_id='scripted-call'", run).Scan(&got, &name, &digest)
	if state == "" {
		var n int
		if err := db.DB.QueryRow("SELECT count(*) FROM effects WHERE run_id=?", run).Scan(&n); err != nil || n != 0 {
			t.Fatalf("unapproved image left %d effect rows: %v", n, err)
		}
		return
	}
	want := fmt.Sprintf("%x", sha256.Sum256([]byte(`{"prompt":"A blue kite"}`)))
	if err != nil || got != state || name != imageTool || digest != want {
		t.Fatalf("image receipt state=%q tool=%q digest=%q (%v)", got, name, digest, err)
	}
}

func checkImageCount(t *testing.T, path string, n int) {
	t.Helper()
	data, err := os.ReadFile(path)
	if n == 0 && os.IsNotExist(err) {
		return
	}
	if err != nil || string(data) != strings.Repeat(imagePrompt+"\n", n) {
		t.Fatalf("expected %d persisted submissions, got %q (%v)", n, data, err)
	}
}

func checkImageJob(t *testing.T, dir, status string, delivered bool) {
	t.Helper()
	files, err := filepath.Glob(filepath.Join(dir, "media-jobs", "*.json"))
	if err != nil || len(files) != 1 {
		t.Fatalf("expected one media job, found %v (%v)", files, err)
	}
	data, err := os.ReadFile(files[0])
	var job struct {
		Status    string
		Delivered bool
	}
	if err != nil || json.Unmarshal(data, &job) != nil || job.Status != status || job.Delivered != delivered {
		t.Fatalf("unexpected media job %s (%v)", data, err)
	}
}

func checkImageOutput(t *testing.T, db *store.Store, run string, want []byte) {
	t.Helper()
	message, err := db.Message(t.Context(), "reply:"+run)
	if err != nil {
		t.Fatal(err)
	}
	var attachments []contract.Attachment
	for _, part := range message.Parts {
		if part.Attachment != nil {
			attachments = append(attachments, *part.Attachment)
		}
	}
	if want == nil {
		if len(attachments) != 0 {
			t.Fatal("unexpected image attachment")
		}
		return
	}
	if len(attachments) != 1 || attachments[0].Name != "Generated image.png" || attachments[0].MimeType != "image/png" {
		t.Fatalf("expected a PNG attachment: %+v", attachments)
	}
	_, path, err := db.Attachment(t.Context(), attachments[0].ID)
	if err != nil {
		t.Fatal(err)
	}
	got, err := os.ReadFile(path)
	if err != nil || !bytes.Equal(got, want) {
		t.Fatal("attachment bytes differ from the provider result", err)
	}
	decoded, err := png.Decode(bytes.NewReader(got))
	if err != nil || decoded.Bounds() != image.Rect(0, 0, 1, 1) ||
		color.NRGBAModel.Convert(decoded.At(0, 0)) != fixturePixel {
		t.Fatalf("stored PNG did not decode to the generated pixel: %v", err)
	}
}

func fetchAfterCrash(t *testing.T, db *store.Store, cursor int64, start time.Time) []string {
	t.Helper()
	records, err := db.Events(t.Context(), agentID, cursor, 500)
	if err != nil {
		t.Fatal(err)
	}
	var trace []string
	for _, event := range records {
		raw, err := json.Marshal(event)
		if err != nil {
			t.Fatal(err)
		}
		trace = append(trace, normalizeOctetEvent(t, string(raw), start))
	}
	return trace
}

func compareImageTrace(t *testing.T, goTrace, rustTrace []string) {
	t.Helper()
	// The fixture publishes the PNG itself; native thumbnail generation is outside this slice.
	normalize := func(raw string) string {
		var event contract.Event
		if err := json.Unmarshal([]byte(raw), &event); err != nil {
			t.Fatal(err)
		}
		if event.Attachment != nil {
			event.Attachment.ThumbnailURL = nil
		}
		if event.Message != nil {
			for _, part := range event.Message.Parts {
				if part.Attachment != nil {
					part.Attachment.ThumbnailURL = nil
				}
			}
		}
		data, err := json.Marshal(event)
		if err != nil {
			t.Fatal(err)
		}
		return string(data)
	}
	for i := range min(len(goTrace), len(rustTrace)) {
		if normalize(goTrace[i]) != normalize(rustTrace[i]) {
			t.Fatalf("image SSE event %d differs:\nGo %s\nRust %s", i+1, goTrace[i], rustTrace[i])
		}
	}
	if len(goTrace) != len(rustTrace) {
		t.Fatalf("Go %d image SSE events, Rust %d", len(goTrace), len(rustTrace))
	}
}
