//go:build unix

package evals

import (
	"bytes"
	"encoding/json"
	"image"
	"image/color"
	"image/jpeg"
	"image/png"
	"io"
	"mime/multipart"
	"net/http"
	"os"
	"path/filepath"
	"reflect"
	"syscall"
	"testing"
	"time"

	"github.com/CarlvinceTan/polymux/apps/server/internal/contract"
	"github.com/CarlvinceTan/polymux/apps/server/internal/store"
)

func TestRustServeAttachments(t *testing.T) {
	goBin, rustBin := os.Getenv("POLYMUX_GO_SERVER"), os.Getenv("POLYMUX_RUST_SERVER")
	if goBin == "" || rustBin == "" {
		t.Skip("set POLYMUX_GO_SERVER and POLYMUX_RUST_SERVER to locally built binaries")
	}
	goServer := serveBinary{
		file:    absoluteOctetPath(t, goBin),
		runtime: "PiG",
		flags:   []string{"--device-listen", "127.0.0.1:0", "--public-listen", "127.0.0.1:0"},
	}
	rustServer := serveBinary{
		file:    absoluteOctetPath(t, rustBin),
		runtime: "bootstrap",
		flags:   []string{"--bootstrap-only"},
	}
	home := t.TempDir()
	data := filepath.Join(home, "data")
	client := &http.Client{Timeout: 8 * time.Second}
	defer client.CloseIdleConnections()
	legacy := startServe(t, goServer, home, data)
	owner := serveOwner(t, data)

	img := image.NewRGBA(image.Rect(0, 0, 16, 8))
	img.Set(3, 5, color.RGBA{R: 255, A: 255})
	var pngBytes bytes.Buffer
	if err := png.Encode(&pngBytes, img); err != nil {
		t.Fatal(err)
	}
	text := bytes.Repeat([]byte("stored plain text\n"), 16*1024)
	picture := uploadAttachment(
		t,
		client,
		legacy.url,
		owner,
		"café scene.png",
		pngBytes.Bytes(),
	)
	document := uploadAttachment(t, client, legacy.url, owner, "notes draft.txt", text)
	deleted := uploadAttachment(t, client, legacy.url, owner, "deleted.txt", []byte("unlinked"))
	if err := os.Remove(filepath.Join(data, "attachments", deleted.ID)); err != nil {
		t.Fatal(err)
	}
	if picture.ThumbnailURL == nil || document.ThumbnailURL != nil {
		t.Fatal("Go did not produce the expected thumbnail metadata")
	}
	thumbnailPath := *picture.ThumbnailURL
	thumbnailBytes, err := os.ReadFile(filepath.Join(data, "attachments", picture.ID+".jpg"))
	if err != nil {
		t.Fatal(err)
	}
	thumbnail, err := jpeg.DecodeConfig(bytes.NewReader(thumbnailBytes))
	if err != nil || thumbnail.Width != 16 || thumbnail.Height != 8 {
		t.Fatalf("expected a Go-generated 16×8 JPEG, got %v (%v)", thumbnail, err)
	}
	plain := &attachmentClient{client: client, endpoint: legacy.url, token: owner}
	lastModified := plain.get(t, http.MethodHead, document.URL, nil, http.StatusOK).headers["Last-Modified"]
	if _, err := http.ParseTime(lastModified); err != nil {
		t.Fatalf("Go did not provide a valid Last-Modified: %q", lastModified)
	}

	tests := []struct {
		name, url string
		status    int
		header    http.Header
		noAuth    bool
		expected  []byte
		mime      string
		filename  string
	}{
		{
			name: "png", url: picture.URL, status: http.StatusOK,
			expected: pngBytes.Bytes(), mime: "image/png", filename: "inline; filename*=utf-8''caf%C3%A9%20scene.png",
		},
		{
			name: "thumbnail", url: thumbnailPath, status: http.StatusOK,
			expected: thumbnailBytes, mime: "image/jpeg",
		},
		{
			name: "plain", url: document.URL, status: http.StatusOK,
			expected: text, mime: "text/plain", filename: `inline; filename="notes draft.txt"`,
		},
		{name: "missing_record", url: "/attachments/missing/content", status: http.StatusNotFound},
		{name: "missing_thumb_record", url: "/attachments/missing/thumbnail", status: http.StatusNotFound},
		{name: "missing_file", url: deleted.URL, status: http.StatusNotFound},
		{
			name: "no_thumbnail", url: "/attachments/" + document.ID + "/thumbnail",
			status: http.StatusNotFound,
		},
		{name: "unauthenticated", url: picture.URL, status: http.StatusUnauthorized, noAuth: true},
		{name: "unauthenticated_thumbnail", url: thumbnailPath, status: http.StatusUnauthorized, noAuth: true},
		{
			name: "bounded_range", url: document.URL, status: http.StatusPartialContent,
			header: http.Header{"Range": {"bytes=65530-65551"}}, expected: text[65530:65552],
		},
		{
			name: "suffix_range", url: thumbnailPath, status: http.StatusPartialContent,
			header: http.Header{"Range": {"bytes=-11"}}, expected: thumbnailBytes[len(thumbnailBytes)-11:],
		},
		{
			name: "matching_if_range", url: document.URL, status: http.StatusPartialContent,
			header: http.Header{"Range": {"bytes=250000-"}, "If-Range": {lastModified}}, expected: text[250000:],
		},
		{
			name: "stale_if_range", url: document.URL, status: http.StatusOK,
			header:   http.Header{"Range": {"bytes=1-3"}, "If-Range": {"Thu, 01 Jan 1970 00:00:00 GMT"}},
			expected: text, mime: "text/plain", filename: `inline; filename="notes draft.txt"`,
		},
		{
			name: "unsatisfiable_range", url: document.URL, status: http.StatusRequestedRangeNotSatisfiable,
			header: http.Header{"Range": {"bytes=9999999-"}},
		},
		{
			name: "invalid_range", url: document.URL, status: http.StatusRequestedRangeNotSatisfiable,
			header: http.Header{"Range": {"bytes=3-1"}},
		},
		{
			name: "not_modified", url: document.URL, status: http.StatusNotModified,
			header: http.Header{"If-Modified-Since": {lastModified}},
		},
		{
			name: "precondition_failed", url: document.URL, status: http.StatusPreconditionFailed,
			header: http.Header{"If-Unmodified-Since": {"Thu, 01 Jan 1970 00:00:00 GMT"}},
		},
	}

	type probe struct {
		name, method, url string
		status            int
		header            http.Header
		noAuth            bool
		control           attachmentReply
	}
	probes := []probe{}
	for _, test := range tests {
		api := *plain
		if test.noAuth {
			api.token = ""
		}
		for _, method := range []string{http.MethodGet, http.MethodHead} {
			got := api.get(t, method, test.url, test.header, test.status)
			switch {
			case method == http.MethodHead && len(got.body) != 0:
				t.Fatalf("Go %s HEAD returned a body", test.name)
			case method == http.MethodGet && test.expected != nil && !bytes.Equal(got.body, test.expected):
				t.Fatalf("Go %s content differed from the stored bytes", test.name)
			}
			if test.mime != "" {
				if got.headers["Content-Type"] != test.mime || got.headers["Content-Disposition"] != test.filename {
					t.Fatalf("Go %s presentation mismatch: %v", test.name, got.headers)
				}
				if got.headers["Cache-Control"] != "private, max-age=31536000, immutable" {
					t.Fatalf("Go %s response did not advertise a private immutable cache", test.name)
				}
			}
			probes = append(probes, probe{
				name: test.name, method: method, url: test.url, status: test.status,
				noAuth: test.noAuth, header: test.header, control: got,
			})
		}
	}
	legacy.stop(t)
	rejected := seedUnsafeAttachments(t, data)

	rust := startServe(t, rustServer, home, data)
	if got := serveOwner(t, data); got != owner {
		t.Fatal("attachment store handoff changed the valid owner credential")
	}
	for _, probe := range probes {
		t.Run(probe.name+"/"+probe.method, func(t *testing.T) {
			api := attachmentClient{client: client, endpoint: rust.url, token: owner}
			if probe.noAuth {
				api.token = ""
			}
			got := api.get(t, probe.method, probe.url, probe.header, probe.status)
			if !reflect.DeepEqual(got.headers, probe.control.headers) {
				t.Fatalf("headers differ:\nGo:   %v\nRust: %v", probe.control.headers, got.headers)
			}
			if !bytes.Equal(got.body, probe.control.body) {
				t.Fatalf("response bytes differ: Go %d bytes, Rust %d bytes", len(probe.control.body), len(got.body))
			}
		})
	}
	api := attachmentClient{client: client, endpoint: rust.url, token: owner}
	for _, url := range rejected {
		t.Run("refuses_"+url, func(t *testing.T) {
			api.get(t, http.MethodGet, url, nil, http.StatusNotFound)
		})
	}
	t.Run("ignores_multiple_ranges", func(t *testing.T) {
		got := api.get(t, http.MethodGet, document.URL, http.Header{"Range": {"bytes=0-2,5-9"}}, http.StatusOK)
		if got.headers["Content-Range"] != "" || !bytes.Equal(got.body, text) {
			t.Fatal("ignoring multipart Range did not return the full file")
		}
	})
	rust.stop(t)
	rust = startServe(t, rustServer, home, data)
	api.endpoint = rust.url
	if got := api.get(t, http.MethodGet, document.URL, nil, http.StatusOK); !bytes.Equal(got.body, text) {
		t.Fatal("Rust restart changed stored attachment bytes")
	}
	t.Run("refuses_symlinked_attachment_directory", func(t *testing.T) {
		dir := filepath.Join(data, "attachments")
		moved := filepath.Join(home, "outside-attachments")
		if err := os.Rename(dir, moved); err != nil {
			t.Fatal(err)
		}
		t.Cleanup(func() {
			_ = os.Remove(dir)
			if err := os.Rename(moved, dir); err != nil {
				t.Errorf("restore the disposable attachment directory: %v", err)
			}
		})
		if err := os.Symlink(moved, dir); err != nil {
			t.Fatal(err)
		}
		api.get(t, http.MethodGet, document.URL, nil, http.StatusNotFound)
	})
	rust.stop(t)
	legacy = startServe(t, goServer, home, data)
	plain.endpoint = legacy.url
	if got := plain.get(t, http.MethodGet, document.URL, nil, http.StatusOK); !bytes.Equal(got.body, text) {
		t.Fatal("Go could not reread the attachment after Rust")
	}
	const newText = "Go upload after the read-only Rust handoff"
	newFile := uploadAttachment(t, client, legacy.url, owner, "after.txt", []byte(newText))
	if got := plain.get(t, http.MethodGet, newFile.URL, nil, http.StatusOK); string(got.body) != newText {
		t.Fatal("Go could not read its new upload after Rust")
	}
	legacy.stop(t)
	t.Logf("compared %d Go/Rust responses across Go upload and Rust restart, then reopened Go (%d-byte text, PNG and generated JPEG)",
		len(probes), len(text))
}

func uploadAttachment(
	t *testing.T, client *http.Client, endpoint, token, name string, data []byte,
) contract.Attachment {
	t.Helper()
	var body bytes.Buffer
	form := multipart.NewWriter(&body)
	part, err := form.CreateFormFile("file", name)
	if err != nil {
		t.Fatal(err)
	}
	if _, err := part.Write(data); err != nil {
		t.Fatal(err)
	}
	if err := form.Close(); err != nil {
		t.Fatal(err)
	}
	req, err := http.NewRequestWithContext(t.Context(), http.MethodPost, endpoint+"/attachments", &body)
	if err != nil {
		t.Fatal(err)
	}
	req.Header.Set("Authorization", "Bearer "+token)
	req.Header.Set("Content-Type", form.FormDataContentType())
	reply, err := client.Do(req)
	if err != nil {
		t.Fatal(err)
	}
	defer reply.Body.Close()
	if reply.StatusCode != http.StatusCreated {
		t.Fatalf("Go upload returned %s", reply.Status)
	}
	var attachment contract.Attachment
	if err := json.NewDecoder(reply.Body).Decode(&attachment); err != nil {
		t.Fatal(err)
	}
	return attachment
}

type attachmentClient struct {
	client          *http.Client
	endpoint, token string
}

type attachmentReply struct {
	headers map[string]string
	body    []byte
}

func (api *attachmentClient) get(
	t *testing.T, method, url string, extra http.Header, status int,
) attachmentReply {
	t.Helper()
	req, err := http.NewRequestWithContext(t.Context(), method, api.endpoint+url, nil)
	if err != nil {
		t.Fatal(err)
	}
	for key, values := range extra {
		req.Header[key] = values
	}
	if api.token != "" {
		req.Header.Set("Authorization", "Bearer "+api.token)
	}
	reply, err := api.client.Do(req)
	if err != nil {
		t.Fatal(err)
	}
	defer reply.Body.Close()
	if reply.StatusCode != status {
		t.Fatalf("%s %s returned %s, want %d", method, url, reply.Status, status)
	}
	result := attachmentReply{headers: make(map[string]string)}
	for _, key := range []string{
		"Content-Type", "Content-Disposition", "Cache-Control", "Content-Length",
		"Content-Range", "Accept-Ranges", "Last-Modified", "X-Content-Type-Options",
	} {
		result.headers[key] = reply.Header.Get(key)
	}
	result.body, err = io.ReadAll(reply.Body)
	if err != nil {
		t.Fatal(err)
	}
	return result
}

func seedUnsafeAttachments(t *testing.T, data string) []string {
	t.Helper()
	db, err := store.Open(t.Context(), filepath.Join(data, "polymux.db"))
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	dir := filepath.Join(data, "attachments")
	outside := filepath.Join(filepath.Dir(data), "escape")
	if err := os.WriteFile(outside, []byte("not attachment data"), 0600); err != nil {
		t.Fatal(err)
	}
	link := filepath.Join(dir, "link")
	thumb := filepath.Join(dir, "linked-thumbnail")
	folder := filepath.Join(dir, "directory")
	fifo := filepath.Join(dir, "fifo")
	if err := os.Symlink(outside, link); err != nil {
		t.Fatal(err)
	}
	if err := os.Symlink(outside, thumb+".jpg"); err != nil {
		t.Fatal(err)
	}
	if err := os.Mkdir(folder, 0700); err != nil {
		t.Fatal(err)
	}
	if err := syscall.Mkfifo(fifo, 0600); err != nil {
		t.Fatal(err)
	}
	rejected := []string{"/attachments/%2e%2e%2fescape/content"}
	for _, file := range []string{outside, link, thumb, fifo, folder} {
		id := filepath.Base(file)
		url := "/attachments/" + id + "/content"
		row := contract.Attachment{ID: id, Name: id, MimeType: "text/plain", URL: url}
		if file == thumb {
			url = "/attachments/" + id + "/thumbnail"
			row.ThumbnailURL = &url
		}
		if err := db.SaveAttachment(t.Context(), row, file); err != nil {
			t.Fatal(err)
		}
		rejected = append(rejected, url)
	}
	return rejected
}
