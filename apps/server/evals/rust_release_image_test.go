//go:build darwin && arm64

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
	"mime/multipart"
	"net/http"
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
	pixels := image.NewNRGBA(image.Rect(0, 0, 2, 1))
	pixels.SetNRGBA(0, 0, color.NRGBA{R: 31, G: 103, B: 197, A: 255})
	pixels.SetNRGBA(1, 0, color.NRGBA{R: 244, G: 117, B: 11, A: 99})
	var data bytes.Buffer
	if err := png.Encode(&data, pixels); err != nil {
		t.Fatal(err)
	}
	return &imageHistory{data: data.Bytes()}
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

func (h *imageHistory) check(t *testing.T, req *ChatRequest, original, reply, followup, runtime string) {
	t.Helper()
	imagePart := fmt.Sprintf("image/png:%x", sha256.Sum256(h.data))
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
				case part.Text == original || (followup != "" && part.Text == followup):
					got = append(got, part.Text)
				case part.Text == h.attachment:
					got = append(got, imageName)
				case strings.Contains(part.Text, original) ||
					(followup != "" && strings.Contains(part.Text, followup)) ||
					(reply != "" && strings.Contains(part.Text, reply)) ||
					strings.Contains(part.Text, imageName):
					t.Fatalf("%s coalesced or changed attachment history: %q", runtime, part.Text)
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
	want := []string{"user", original, imagePart, imageName}
	if followup != "" {
		want = append(want, "assistant", reply, "user", followup)
	}
	if !slices.Equal(got, want) {
		t.Fatalf("%s image context = %q, want %q", runtime, got, want)
	}
	if followup == "" {
		return
	}
	if runtime == "PiG" {
		h.oracle = got
	} else if !slices.Equal(got, h.oracle) {
		t.Fatalf("Rust image history = %q, Go = %q", got, h.oracle)
	}
	t.Logf("%s follow-up: ordered context %q; %d original PNG bytes", runtime, got, len(h.data))
}
