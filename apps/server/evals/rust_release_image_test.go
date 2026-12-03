//go:build darwin && arm64

package evals

import (
	"bytes"
	"crypto/sha256"
	"database/sql"
	"encoding/base64"
	"encoding/json"
	"fmt"
	"image"
	"image/color"
	"image/png"
	"mime/multipart"
	"net/http"
	"net/url"
	"os"
	"path/filepath"
	"slices"
	"strings"
	"testing"

	"github.com/CarlvinceTan/polymux/apps/server/internal/agentruntime"
	"github.com/CarlvinceTan/polymux/apps/server/internal/contract"
	"github.com/CarlvinceTan/polymux/apps/server/internal/settings"
)

const imageName = "history.png"

type imageHistory struct {
	data       []byte
	oracle     []string
	attachment string
}

func newImageHistory(t *testing.T) *imageHistory {
	t.Helper()
	return &imageHistory{data: fixturePNG(t, 31)}
}

func fixturePNG(t *testing.T, red uint8) []byte {
	t.Helper()
	pixels := image.NewNRGBA(image.Rect(0, 0, 2, 1))
	pixels.SetNRGBA(0, 0, color.NRGBA{R: red, G: 103, B: 197, A: 255})
	pixels.SetNRGBA(1, 0, color.NRGBA{R: 244, G: 117, B: 11, A: 99})
	var data bytes.Buffer
	if err := png.Encode(&data, pixels); err != nil {
		t.Fatal(err)
	}
	return data.Bytes()
}

func (h *imageHistory) configure(t *testing.T, data, endpoint string) {
	t.Helper()
	const provider = "image-fixture"
	preferences, err := settings.Open(filepath.Join(data, "settings.json"))
	if err != nil {
		t.Fatal(err)
	}
	if err := preferences.SetProviders([]contract.Provider{{
		ID: provider, Type: "custom", Name: "Image fixture", Enabled: true, BaseURL: endpoint,
		Headers:     map[string]string{"Authorization": "Bearer " + evalKey},
		Models:      []contract.ProviderModel{{ID: evalModel, Enabled: true, Tags: []string{"text", "vision"}}},
		Connections: []contract.ProviderConnection{{ID: provider, Enabled: true}},
	}}); err != nil {
		t.Fatal(err)
	}
	agents := []agentruntime.Definition{{
		Agent: contract.Agent{ID: agentID, Name: "Serve probe", Model: evalModel, Provider: provider},
		Tools: []string{},
	}}
	write := func(name string, value any) {
		t.Helper()
		body, err := json.Marshal(value)
		if err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(filepath.Join(data, name), body, 0600); err != nil {
			t.Fatal(err)
		}
	}
	write("agents.json", agents)
	write("model.json", map[string]any{"url": endpoint, "model": evalModel, "imageInput": true})
}

func (h *imageHistory) upload(t *testing.T, client *http.Client, endpoint, owner, data string) string {
	t.Helper()
	var body bytes.Buffer
	form := multipart.NewWriter(&body)
	file, err := form.CreateFormFile("file", imageName)
	if err != nil {
		t.Fatal(err)
	}
	if _, err := file.Write(h.data); err != nil {
		t.Fatal(err)
	}
	if err := form.Close(); err != nil {
		t.Fatal(err)
	}
	req, err := http.NewRequestWithContext(t.Context(), http.MethodPost, endpoint+"/attachments", &body)
	if err != nil {
		t.Fatal(err)
	}
	req.Header.Set("Authorization", "Bearer "+owner)
	req.Header.Set("Content-Type", form.FormDataContentType())
	resp, err := client.Do(req)
	if err != nil {
		t.Fatal(err)
	}
	defer resp.Body.Close()
	var attachment contract.Attachment
	if err := json.NewDecoder(resp.Body).Decode(&attachment); err != nil ||
		resp.StatusCode != http.StatusCreated || attachment.ID == "" || attachment.Name != imageName ||
		attachment.Kind != "image" || attachment.MimeType != "image/png" || attachment.Size != int64(len(h.data)) {
		t.Fatalf("Go upload: HTTP %d, %+v (%v)", resp.StatusCode, attachment, err)
	}
	h.attachment = "Attachment: " + imageName + " (image/png)\nLocal file: " + filepath.Join(data, "attachments", attachment.ID)
	return attachment.ID
}

func (h *imageHistory) check(t *testing.T, req *ChatRequest, runtime, original string, turns ...string) {
	t.Helper()
	imagePart := fmt.Sprintf("image/png:%x", sha256.Sum256(h.data))
	want := []string{"user", original, imagePart, imageName}
	users := []string{original}
	for i := 0; i < len(turns); i += 2 {
		want = append(want, "assistant", turns[i], "user", turns[i+1])
		users = append(users, turns[i+1])
	}
	fixtureTexts := append([]string{original, imageName}, turns...)
	var got []string
	for _, message := range req.Messages {
		if message.Role == "system" || message.Role == "developer" {
			continue
		}
		got = append(got, message.Role)
		if message.Role == "assistant" {
			got = append(got, contentText(message.Content))
			continue
		}
		if message.Role != "user" {
			t.Fatalf("unexpected role %q in image replay", message.Role)
		}
		var parts []struct {
			Type, Text string
			ImageURL   struct {
				URL    string
				Detail json.RawMessage
			} `json:"image_url"`
		}
		if err := json.Unmarshal(message.Content, &parts); err != nil {
			t.Fatalf("%s user parts: %s (%v)", runtime, message.Content, err)
		}
		for _, part := range parts {
			switch part.Type {
			case "text":
				switch {
				case slices.Contains(users, part.Text):
					got = append(got, part.Text)
				case part.Text == h.attachment:
					got = append(got, imageName)
				default:
					for _, text := range fixtureTexts {
						if strings.Contains(part.Text, text) {
							t.Fatalf("%s coalesced or changed attachment history: %q", runtime, part.Text)
						}
					}
				}
			case "image_url":
				encoded, ok := strings.CutPrefix(part.ImageURL.URL, "data:image/png;base64,")
				data, err := base64.StdEncoding.DecodeString(encoded)
				if !ok || err != nil || !bytes.Equal(data, h.data) || len(part.ImageURL.Detail) != 0 {
					t.Fatalf("%s image changed: data URL %q, detail %s (%v)", runtime, part.ImageURL.URL, part.ImageURL.Detail, err)
				}
				got = append(got, imagePart)
			default:
				t.Fatalf("%s unexpected user part type %q", runtime, part.Type)
			}
		}
	}
	if !slices.Equal(got, want) {
		t.Fatalf("%s image context = %q, want %q", runtime, got, want)
	}
	if len(turns) == 0 {
		return
	}
	if runtime == "PiG" && len(turns) == 2 {
		h.oracle = got
	} else if runtime == "Octet" && h.oracle != nil && !slices.Equal(got, h.oracle) {
		t.Fatalf("Rust image history = %q, Go = %q", got, h.oracle)
	}
	t.Logf("%s follow-up: ordered context %q; %d original PNG bytes", runtime, got, len(h.data))
}

func (h *imageHistory) withChangedPNG(t *testing.T, data, source string, check func()) {
	t.Helper()
	location := url.URL{Scheme: "file", Path: filepath.Join(data, "durable.db"), RawQuery: "mode=rw"}
	db, err := sql.Open("sqlite", location.String())
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	ctx := t.Context()
	conversation := strings.TrimPrefix(source, "durable:")
	png := `"` + base64.StdEncoding.EncodeToString(h.data) + `"`
	var id int64
	var original string
	if err := db.QueryRowContext(ctx, `SELECT id, record FROM entries
		WHERE conversation_id=? AND instr(record,?)>0`, conversation, png).Scan(&id, &original); err != nil {
		t.Fatal(err)
	}
	if strings.Count(original, png) != 1 {
		t.Fatal("fixture needs one inline PNG in the original PiG user entry")
	}
	update := func(record string) {
		t.Helper()
		if _, err := db.ExecContext(ctx, `UPDATE entries SET record=? WHERE id=?`, record, id); err != nil {
			t.Fatal(err)
		}
	}
	changedPNG := `"` + base64.StdEncoding.EncodeToString(fixturePNG(t, 32)) + `"`
	changed := strings.Replace(original, png, changedPNG, 1)
	update(changed)
	defer update(original)
	count := func() int {
		t.Helper()
		var n int
		if err := db.QueryRowContext(ctx, `SELECT count(*) FROM entries WHERE conversation_id=?`, conversation).Scan(&n); err != nil {
			t.Fatal(err)
		}
		return n
	}
	before := count()
	check()
	var retained string
	if err := db.QueryRowContext(ctx, `SELECT record FROM entries WHERE id=?`, id).Scan(&retained); err != nil {
		t.Fatal(err)
	}
	if retained != changed || count() != before {
		t.Fatal("handback changed the PiG transcript after refusing a different PNG")
	}
}

func (h *imageHistory) originalParts(t *testing.T, entries []releaseEntry) (int, []string) {
	t.Helper()
	for _, row := range entries {
		var entry struct {
			Kind  string
			Model []struct {
				Role    string
				Content []struct {
					Type, Text, MimeType string
					Data                 []byte
				}
			}
		}
		if err := json.Unmarshal([]byte(row.record), &entry); err != nil {
			t.Fatal(err)
		}
		if entry.Kind != "pi.user" {
			continue
		}
		if len(entry.Model) != 1 || entry.Model[0].Role != "user" {
			t.Fatal("PiG user entry has no single model message")
		}
		slot := -1
		var text []string
		for i, part := range entry.Model[0].Content {
			switch part.Type {
			case "text":
				text = append(text, part.Text)
			case "image":
				if slot >= 0 || part.MimeType != "image/png" || !bytes.Equal(part.Data, h.data) {
					t.Fatal("PiG user entry does not contain exactly the original PNG")
				}
				slot = i
			default:
				t.Fatalf("unexpected PiG user block: %s", part.Type)
			}
		}
		if slot < 0 {
			t.Fatal("PiG user entry has no image")
		}
		return slot, text
	}
	t.Fatal("original PiG conversation has no user entry")
	return -1, nil
}

type releaseEntry struct {
	id     int64
	head   sql.NullInt64
	record string
}

func imageEntries(t *testing.T, data, source string) []releaseEntry {
	t.Helper()
	location := url.URL{Scheme: "file", Path: filepath.Join(data, "durable.db"), RawQuery: "mode=ro"}
	db, err := sql.Open("sqlite", location.String())
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	rows, err := db.QueryContext(t.Context(), `SELECT id, head, record FROM entries
		WHERE conversation_id=? ORDER BY id`, strings.TrimPrefix(source, "durable:"))
	if err != nil {
		t.Fatal(err)
	}
	defer rows.Close()
	var entries []releaseEntry
	for rows.Next() {
		var entry releaseEntry
		if err := rows.Scan(&entry.id, &entry.head, &entry.record); err != nil {
			t.Fatal(err)
		}
		entries = append(entries, entry)
	}
	if err := rows.Err(); err != nil || len(entries) == 0 {
		t.Fatalf("read PiG entries: got %d (%v)", len(entries), err)
	}
	return entries
}
