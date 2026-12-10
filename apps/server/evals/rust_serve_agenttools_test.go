//go:build unix

package evals

import (
	"bytes"
	"crypto/sha256"
	"database/sql"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"image"
	"image/color"
	"image/gif"
	"image/jpeg"
	"image/png"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"reflect"
	"regexp"
	"sort"
	"strings"
	"syscall"
	"testing"
	"time"
)

// agentToolCall is one scripted tool call of the agent-tools comparison.
type agentToolCall struct {
	id, name string
	args     map[string]any
	// how the recorded result is compared: "" exact, "set" ignores the order
	// of the listed lines, "count" keeps the number of lines and the notice.
	mode string
}

var spillPath = regexp.MustCompile("[^ \n\"]*pi-output-[A-Za-z0-9-]+\\.log")

// TestRustServeAgentTools compares the directory tools (find and ls), images
// from read, read's truncation markers and bash's full-output spill file
// between Go and Rust, as the model sees them in its next request.
//
//	go test -count=1 -v -tags sqlite_fts5 -run '^TestRustServeAgentTools$' .
func TestRustServeAgentTools(t *testing.T) {
	goBin, rustBin, worker := os.Getenv("POLYMUX_GO_SERVER"), os.Getenv("POLYMUX_RUST_SERVER"), os.Getenv("POLYMUX_OCTET_HOST")
	if goBin == "" || rustBin == "" || worker == "" {
		t.Skip("set POLYMUX_GO_SERVER, POLYMUX_RUST_SERVER, and POLYMUX_OCTET_HOST")
	}
	calls := []agentToolCall{
		{id: "ls-default", name: "ls", args: map[string]any{"path": "lsdir"}},
		{id: "ls-collate", name: "ls", args: map[string]any{"path": "collate"}},
		{id: "ls-collate-marks", name: "ls", args: map[string]any{"path": "collate-marks"}},
		{id: "ls-bytes", name: "ls", args: map[string]any{"path": "lsbytes"}},
		{id: "ls-bytes-limit", name: "ls", args: map[string]any{"path": "lsbytes", "limit": 4}},
		{id: "ls-limit", name: "ls", args: map[string]any{"path": "lsdir", "limit": 3}},
		{id: "ls-empty", name: "ls", args: map[string]any{"path": "emptydir"}},
		{id: "ls-missing", name: "ls", args: map[string]any{"path": "nope"}},
		{id: "ls-file", name: "ls", args: map[string]any{"path": "lsdir/alpha.txt"}},
		{id: "ls-home", name: "ls", args: map[string]any{"path": "~/lshome"}},
		{id: "find-glob", name: "find", args: map[string]any{"pattern": "*.txt", "path": "tree"}, mode: "set"},
		{id: "find-path", name: "find", args: map[string]any{"pattern": "sub/**/*.md", "path": "tree"}, mode: "set"},
		{id: "find-all", name: "find", args: map[string]any{"pattern": "*", "path": "tree"}, mode: "set"},
		{id: "find-limit", name: "find", args: map[string]any{"pattern": "*", "path": "tree", "limit": 2}, mode: "count"},
		{id: "find-none", name: "find", args: map[string]any{"pattern": "*.zzz", "path": "tree"}},
		{id: "find-missing", name: "find", args: map[string]any{"pattern": "*", "path": "nope"}},
		{id: "find-cwd", name: "find", args: map[string]any{"pattern": "a.txt"}, mode: "set"},
		{id: "read-png", name: "read", args: map[string]any{"path": "img/pixel.png"}},
		{id: "read-jpg", name: "read", args: map[string]any{"path": "img/pixel.jpg"}},
		{id: "read-gif", name: "read", args: map[string]any{"path": "img/pixel.gif"}},
		{id: "read-wide", name: "read", args: map[string]any{"path": "img/wide.png"}},
		{id: "read-bmp", name: "read", args: map[string]any{"path": "img/pixel.bmp"}},
		{id: "read-text", name: "read", args: map[string]any{"path": "text/plain.txt"}},
		{id: "read-empty", name: "read", args: map[string]any{"path": "text/empty.txt"}},
		{id: "read-lines", name: "read", args: map[string]any{"path": "text/many.txt"}},
		{id: "read-lines-offset", name: "read", args: map[string]any{"path": "text/many.txt", "offset": 1500}},
		{id: "read-bytes", name: "read", args: map[string]any{"path": "text/wide.txt"}},
		{id: "read-longline", name: "read", args: map[string]any{"path": "text/longline.txt"}},
		{id: "read-longline-offset", name: "read", args: map[string]any{"path": "text/longline.txt", "offset": 2}},
		{id: "read-limit", name: "read", args: map[string]any{"path": "text/many.txt", "offset": 10, "limit": 5}},
		{id: "read-limit-zero", name: "read", args: map[string]any{"path": "text/many.txt", "limit": 0}},
		{id: "read-beyond", name: "read", args: map[string]any{"path": "text/plain.txt", "offset": 99}},
		{id: "read-bom", name: "read", args: map[string]any{"path": "text/bom.txt"}},
		{id: "read-dir", name: "read", args: map[string]any{"path": "text"}},
		{id: "read-missing", name: "read", args: map[string]any{"path": "text/missing.txt"}},
		{id: "edit-fuzzy", name: "edit", args: map[string]any{"path": "text/smart.txt", "edits": []map[string]any{{"oldText": "He said \"hi\" - ok", "newText": "He said bye"}}}},
		{id: "read-fuzzy", name: "read", args: map[string]any{"path": "text/smart.txt"}},
		{id: "edit-fuzzy-two", name: "edit", args: map[string]any{"path": "text/smart2.txt", "edits": []map[string]any{{"oldText": "it's", "newText": "it is"}, {"oldText": "a - b", "newText": "a to b"}}}},
		{id: "read-fuzzy-two", name: "read", args: map[string]any{"path": "text/smart2.txt"}},
		{id: "edit-dup", name: "edit", args: map[string]any{"path": "text/plain.txt", "edits": []map[string]any{{"oldText": "i", "newText": "I"}}}},
		{id: "edit-missing", name: "edit", args: map[string]any{"path": "text/plain.txt", "edits": []map[string]any{{"oldText": "zzz", "newText": "y"}}}},
		{id: "edit-overlap", name: "edit", args: map[string]any{"path": "text/plain.txt", "edits": []map[string]any{{"oldText": "first\nsec", "newText": "a"}, {"oldText": "second\nthi", "newText": "b"}}}},
		{id: "edit-nochange", name: "edit", args: map[string]any{"path": "text/plain.txt", "edits": []map[string]any{{"oldText": "first", "newText": "first"}}}},
		{id: "edit-nofile", name: "edit", args: map[string]any{"path": "text/none.txt", "edits": []map[string]any{{"oldText": "a", "newText": "b"}}}},
		{id: "write-denied", name: "write", args: map[string]any{"path": "lsdir/alpha.txt/inside", "content": "x"}},
		{id: "bash-small", name: "bash", args: map[string]any{"command": "echo hi"}},
		{id: "bash-spill", name: "bash", args: map[string]any{"command": "seq 1 5000"}},
		{id: "bash-spill-fail", name: "bash", args: map[string]any{"command": "seq 1 5000; exit 2"}},
		{id: "bash-bytes", name: "bash", args: map[string]any{"command": "head -c 60000 /dev/zero | tr '\\0' x"}},
		{id: "bash-timeout", name: "bash", args: map[string]any{"command": "seq 1 3000; sleep 8", "timeout": 1}},
	}
	var reference []string
	for _, bin := range []serveBinary{
		{file: absoluteOctetPath(t, goBin), runtime: "PiG"},
		{file: absoluteOctetPath(t, rustBin), runtime: "Octet", flags: []string{"--octet-worker", absoluteOctetPath(t, worker)}},
	} {
		if !t.Run(bin.runtime, func(t *testing.T) {
			var seen []string
			var declared, schemas string
			record := func(call agentToolCall, req *ChatRequest) {
				text := toolTranscript(req, call.id)
				var spill string
				if found := spillPath.FindString(text); found != "" {
					if data, err := os.ReadFile(found); err == nil {
						sum := sha256.Sum256(data)
						spill = fmt.Sprintf("spill file: %d bytes sha=%s", len(data), hex.EncodeToString(sum[:8]))
					} else {
						spill = "spill file unreadable: " + err.Error()
					}
				}
				text = spillPath.ReplaceAllString(text, "SPILL")
				switch call.mode {
				case "set":
					lines := strings.Split(text, "\n")
					sort.Strings(lines)
					text = strings.Join(lines, "\n")
				case "count":
					lines := strings.Split(text, "\n")
					kept := []string{fmt.Sprintf("%d lines", len(lines))}
					for _, line := range lines {
						if strings.HasPrefix(line, "[") {
							kept = append(kept, line)
						}
					}
					text = strings.Join(kept, "\n")
				}
				seen = append(seen, call.id+": "+text)
				if spill != "" {
					seen = append(seen, call.id+": "+spill)
				}
			}
			steps := []Step{Fixed(func(req *ChatRequest) error { return nil }, TextReply("Orchard here."))}
			for i, call := range calls {
				prev := i - 1
				steps = append(steps, Fixed(func(req *ChatRequest) error {
					if prev >= 0 {
						record(calls[prev], req)
					} else {
						declared = strings.Join(filter(declaredTools(t, req), map[string]bool{"read": true, "write": true, "edit": true, "bash": true, "find": true, "ls": true}), ",")
						schemas = fileSchemaJSON(t, req, map[string]bool{"find": true, "ls": true, "read": true, "bash": true})
					}
					return nil
				}, ToolReply(call.id, call.name, call.args)))
			}
			steps = append(steps, Fixed(func(req *ChatRequest) error {
				record(calls[len(calls)-1], req)
				return nil
			}, TextReply("Tools done.")))
			emulator := &Emulator{model: evalModel, key: evalKey, steps: steps}
			provider := httptest.NewServer(http.HandlerFunc(emulator.serve))
			t.Cleanup(provider.Close)
			bin.env = append(bin.env, "POLYMUX_MODEL_URL="+provider.URL+"/v1", "POLYMUX_MODEL="+evalModel, "POLYMUX_MODEL_KEY="+evalKey)
			home := absoluteOctetPath(t, t.TempDir())
			data := filepath.Join(home, "data")
			bin.env = append(bin.env, "POLYMUX_VAULT_TEST_KEYS="+filepath.Join(home, "vaultkeys"))
			process := startServe(t, bin, home, data)
			client := &http.Client{Timeout: 8 * time.Second}
			defer client.CloseIdleConnections()
			owner := serveOwner(t, data)
			db, err := sql.Open("sqlite3", filepath.Join(data, "polymux.db")+"?mode=ro&_busy_timeout=5000")
			if err != nil {
				t.Fatal(err)
			}
			defer db.Close()
			call := func(label, method, path, body string, want int) []byte {
				t.Helper()
				resp := serveRequest(t, client, method, process.url+path, owner, body, want)
				defer resp.Body.Close()
				var page bytes.Buffer
				_, _ = page.ReadFrom(resp.Body)
				return page.Bytes()
			}
			var bot struct{ ID string }
			if err := json.Unmarshal(call("create", "POST", "/agents", `{"name":"Orchard","role":"Keeper"}`, 201), &bot); err != nil || bot.ID == "" {
				t.Fatalf("create: %v", err)
			}
			awaitServeTurn(t, db, "created:"+bot.ID, "completed", "done")
			call("tools", "PATCH", "/agents/"+bot.ID+"/configuration", `{"tools":["read","write","edit","bash","find","ls"]}`, 200)
			folder := filepath.Join(data, "agents", bot.ID)
			if err := os.MkdirAll(folder, 0o700); err != nil {
				t.Fatal(err)
			}
			if err := os.MkdirAll(filepath.Join(home, "lshome"), 0o700); err != nil {
				t.Fatal(err)
			}
			if err := os.WriteFile(filepath.Join(home, "lshome", "inside.txt"), []byte("x"), 0o600); err != nil {
				t.Fatal(err)
			}
			agentToolFixtures(t, folder)
			call("files", "POST", "/threads/"+bot.ID+"/messages", `{"id":"files","text":"Look around."}`, 202)
			awaitServeTurn(t, db, "files", "completed", "done")
			seen = append(seen, "declared: "+declared, "schemas: "+schemas)
			process.stop(t)
			if err := emulator.Done(); err != nil {
				t.Fatalf("%v\nseen:\n%s", err, strings.Join(seen, "\n"))
			}
			compared := make([]string, len(seen))
			for i, line := range seen {
				compared[i] = strings.ReplaceAll(strings.ReplaceAll(strings.ReplaceAll(line, home, "HOME"), bot.ID, "AGENT"), "/private", "")
			}
			if reference == nil {
				reference = compared
				if dump := os.Getenv("POLYMUX_DUMP_AGENT_TOOLS"); dump != "" {
					_ = os.WriteFile(dump, []byte(strings.Join(compared, "\n---\n")), 0o600)
				}
			} else if !reflect.DeepEqual(compared, reference) {
				for i := range min(len(compared), len(reference)) {
					if compared[i] != reference[i] {
						at := 0
						for at < len(compared[i]) && at < len(reference[i]) && compared[i][at] == reference[i][at] {
							at++
						}
						window := func(text string) string { return text[max(0, at-60):min(len(text), at+160)] }
						t.Errorf("%s differs at byte %d (rust %d bytes, go %d bytes)\nRust ...%q\nGo   ...%q", strings.SplitN(reference[i], ":", 2)[0], at, len(compared[i]), len(reference[i]), window(compared[i]), window(reference[i]))
					}
				}
				t.Fatalf("recorded %d vs %d", len(compared), len(reference))
			}
		}) {
			return
		}
	}
}

// toolTranscript is what the model saw for one call: the tool message and any
// message the provider layer added after it for an image, with image bytes
// replaced by their type and a digest.
func toolTranscript(req *ChatRequest, callID string) string {
	var out []string
	found := false
	for _, message := range req.Messages {
		if !found {
			if message.Role == "tool" && message.ToolCallID == callID {
				found = true
				out = append(out, "tool: "+summariseContent(message.Content))
			}
			continue
		}
		if message.Role == "assistant" || message.Role == "tool" {
			break
		}
		out = append(out, message.Role+": "+summariseContent(message.Content))
	}
	return strings.Join(out, "\n")
}

var dataURL = regexp.MustCompile("data:([a-z/+-]+);base64,([A-Za-z0-9+/=]+)")

func summariseContent(raw json.RawMessage) string {
	text := string(raw)
	var plain string
	if json.Unmarshal(raw, &plain) == nil {
		text = plain
	} else if parts := []map[string]any{}; json.Unmarshal(raw, &parts) == nil {
		var lines []string
		for _, part := range parts {
			if value, ok := part["text"].(string); ok && part["type"] == "text" {
				lines = append(lines, value)
				continue
			}
			encoded, _ := json.Marshal(part)
			lines = append(lines, "<"+string(encoded)+">")
		}
		text = strings.Join(lines, "\n")
	}
	return dataURL.ReplaceAllStringFunc(text, func(match string) string {
		groups := dataURL.FindStringSubmatch(match)
		sum := sha256.Sum256([]byte(groups[2]))
		return fmt.Sprintf("data:%s;sha=%s;len=%d", groups[1], hex.EncodeToString(sum[:6]), len(groups[2]))
	})
}

// agentToolFixtures lays out the files the scripted calls look at.
func agentToolFixtures(t *testing.T, folder string) {
	t.Helper()
	write := func(name string, data []byte) {
		t.Helper()
		path := filepath.Join(folder, name)
		if err := os.MkdirAll(filepath.Dir(path), 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(path, data, 0o644); err != nil {
			t.Fatal(err)
		}
	}
	for _, name := range []string{".hidden", "Zeta.txt", "alpha.txt", "Beta.txt", "_under", "-dash", "10-ten", "9-nine", "éclair", "eclair", "Eclair2", "a b", "A_b", "ñandú", "z.TXT", "ß", "ss", "ab", "a-b", "a.b", "Ab"} {
		write(filepath.Join("lsdir", name), []byte("x"))
	}
	for _, name := range []string{"中文", "日本", "Åland", "ångström", "a1", "a10", "a2", "A1", "Ä", "ä", "ae", "æ", "ø", "o", "ö", "O", "z", "Z", "_", "~", "#", "$", "@a", "[x]", "(p)", "a_b", " lead", "a.b.c", "a..b", "Straße", "strasse", "Ωmega", "omega", "Ελλάδα", "Привет", "ﬁle", "file", "ǅ", "İstanbul", "istanbul", "ı", "i", "I", "co-op", "coop", "co_op", "résumé", "resume", "Resume", "1", "01", "001", "١", "٢", "½", "x\ty"} {
		write(filepath.Join("collate", name), []byte("x"))
	}
	// Names where x/text's collation and lowercasing are hardest: marks, contractions, prefix vowels,
	// Hangul, other digits and U+FFFD, none canonically equivalent to another (APFS would merge those).
	for _, name := range []string{"e\u0301x", "ex", "a\u0323\u0301", "a\u0301", "\u0e40\u0e01", "\u0e01", "\u0e40", "\u0ec0\u0e81", "\u0e81", "\u1100\u1161", "\uac01", "\uac00", "\u1100", "\u0627\u064b", "ch", "cz", "l\u00b7l", "ll", "\u0f40\u0fb1", "\u0f40", "٣", "४", "①", "ａ", "𝐚", "ǆ", "Ꜳ", "ᴀ", "\u0300", "\u0301a", "a\u200d", "a\u034f", "𠀀", "a\ufffdb", "ab\u0334\u0303\u0316", "Σ", "ΑΣ", "ΑΣ.", "Σα", "\u00e5\u0323", "\u01c5\u0308", "\u0ba4\u0bc6", "\ufb01\u0301", "\u2460\u0338"} {
		write(filepath.Join("collate-marks", name), []byte("x"))
	}
	// Names that are not UTF-8 are read as U+FFFD by Node and by Go, and the stat of the decoded name misses the
	// entry unless a file really has that name, so it shows once for each such entry. A file system that refuses these
	// names (APFS) leaves only the valid ones, which the comparison still holds to the same list.
	for _, name := range []string{"plain", "b\ufffdc", "x\ufffdy", "\ufffd"} {
		write(filepath.Join("lsbytes", name), []byte("x"))
	}
	for _, name := range []string{"b\xffc", "b\xfec", "x\xe2\x82y", "x\xf0\x9f\x98y", "\xed\xa0\x80", "\xc0\x80", "lone\xff", "\xff"} {
		if err := os.WriteFile(filepath.Join(folder, "lsbytes", name), []byte("x"), 0o644); err != nil && !errors.Is(err, syscall.EILSEQ) {
			t.Fatal(err)
		}
	}
	for _, name := range []string{"Subdir", "emptydir"} {
		if err := os.MkdirAll(filepath.Join(folder, name), 0o755); err != nil {
			t.Fatal(err)
		}
	}
	if err := os.Rename(filepath.Join(folder, "Subdir"), filepath.Join(folder, "lsdir", "Subdir")); err != nil {
		t.Fatal(err)
	}
	if err := os.Symlink("Subdir", filepath.Join(folder, "lsdir", "linkdir")); err != nil {
		t.Fatal(err)
	}
	if err := os.Symlink("missing-target", filepath.Join(folder, "lsdir", "broken")); err != nil {
		t.Fatal(err)
	}
	for _, name := range []string{"a.txt", "b.md", "sub/c.txt", "sub/deep/d.md", ".hidden.txt", "node_modules/x.txt", "ignored.txt"} {
		write(filepath.Join("tree", name), []byte("x"))
	}
	write("tree/.gitignore", []byte("ignored.txt\n"))
	write("a.txt", []byte("root"))
	pixel := image.NewNRGBA(image.Rect(0, 0, 1, 1))
	pixel.SetNRGBA(0, 0, color.NRGBA{R: 30, G: 100, B: 240, A: 255})
	var buf bytes.Buffer
	_ = png.Encode(&buf, pixel)
	write("img/pixel.png", buf.Bytes())
	buf.Reset()
	_ = jpeg.Encode(&buf, pixel, nil)
	write("img/pixel.jpg", buf.Bytes())
	buf.Reset()
	_ = gif.Encode(&buf, pixel, nil)
	write("img/pixel.gif", buf.Bytes())
	buf.Reset()
	_ = png.Encode(&buf, image.NewNRGBA(image.Rect(0, 0, 2100, 4)))
	write("img/wide.png", buf.Bytes())
	bmp := make([]byte, 58)
	copy(bmp, "BM")
	bmp[2] = 58
	bmp[10] = 54
	bmp[14] = 40
	bmp[18], bmp[22], bmp[26], bmp[28] = 1, 1, 1, 24
	write("img/pixel.bmp", bmp)
	write("text/smart.txt", []byte("He said \u201chi\u201d \u2014 ok  \nkeep trailing   \nlast\n"))
	write("text/smart2.txt", []byte("it\u2019s here\nmid line\na \u2013 b\n"))
	write("text/plain.txt", []byte("first\nsecond\nthird\n"))
	write("text/empty.txt", nil)
	var many strings.Builder
	for i := 1; i <= 3000; i++ {
		fmt.Fprintf(&many, "line %d\n", i)
	}
	write("text/many.txt", []byte(many.String()))
	var wide strings.Builder
	for i := 1; i <= 1000; i++ {
		fmt.Fprintf(&wide, "%s %d\n", strings.Repeat("w", 80), i)
	}
	write("text/wide.txt", []byte(wide.String()))
	write("text/longline.txt", []byte(strings.Repeat("é", 40000)+"\nnext\n"))
	write("text/bom.txt", []byte("\ufeffbom text\n"))
}
