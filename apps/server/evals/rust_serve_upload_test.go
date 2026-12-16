//go:build unix

package evals

import (
	"bytes"
	"database/sql"
	"encoding/json"
	"fmt"
	"io"
	"mime/multipart"
	"net/http"
	"net/textproto"
	"os"
	"path/filepath"
	"reflect"
	"regexp"
	"strings"
	"testing"
	"time"

	"github.com/CarlvinceTan/polymux/apps/server/internal/contract"
)

func TestRustServeUpload(t *testing.T) {
	goBin, rustBin, worker := os.Getenv("POLYMUX_GO_SERVER"), os.Getenv("POLYMUX_RUST_SERVER"), os.Getenv("POLYMUX_OCTET_HOST")
	if goBin == "" || rustBin == "" || worker == "" {
		t.Skip("set POLYMUX_GO_SERVER, POLYMUX_RUST_SERVER, and POLYMUX_OCTET_HOST")
	}
	legacy := serveBinary{
		file: absoluteOctetPath(t, goBin), runtime: "PiG",
		flags: []string{"--device-listen", "127.0.0.1:0", "--public-listen", "127.0.0.1:0"},
	}
	foreground := serveBinary{
		file: absoluteOctetPath(t, rustBin), runtime: "Octet",
		flags: []string{"--octet-worker", absoluteOctetPath(t, worker), "--octet-agent", agentID},
		env:   []string{"POLYMUX_MODEL_URL=http://127.0.0.1:1/v1", "POLYMUX_MODEL_KEY=" + evalKey},
	}
	home, err := filepath.EvalSymlinks(t.TempDir())
	if err != nil {
		t.Fatal(err)
	}
	data := filepath.Join(home, "data")
	auth := makeAuthSeed(t)
	if err := os.MkdirAll(filepath.Join(data, "devices"), 0700); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(data, "devices", "pairing.db"), auth.db, 0600); err != nil {
		t.Fatal(err)
	}
	seedServeAgent(t, data)
	db, err := sql.Open("sqlite3", filepath.Join(data, "polymux.db")+"?_busy_timeout=500")
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	client := &http.Client{Timeout: 25 * time.Second}
	defer client.CloseIdleConnections()

	const boundary = "polymux-upload-boundary"
	const malformed = "Cannot read upload (maximum 128 MB)."
	const missing = "Expected multipart field 'file'."
	payload := bytes.Repeat([]byte("\x00binary\r\n--"+boundary+"-tail\r\n\xff"), 250_000)
	docType, docBody := uploadForm(t, boundary, "notes/rapport café.TXT", "image/png", payload)
	audioType, audioBody := uploadForm(t, boundary, "recording.unknown-ext", "audio/example; version=1", nil)
	defaultType, defaultBody := uploadForm(t, boundary, "archive.unknown-ext", "", []byte("unsniffed file"))
	pngType, pngBody := uploadForm(t, boundary, "corrupt.png", "application/octet-stream", []byte("not PNG"))
	videoType, videoBody := uploadForm(t, boundary, "corrupt.mp4", "application/octet-stream", []byte("not MP4"))
	quotedType, quotedBody := uploadForm(t, boundary, "encoded.txt", "text/plain", []byte("escaped=20content"))
	quotedBody = bytes.Replace(quotedBody, []byte("Content-Type: text/plain\r\n"), []byte("Content-Type: text/plain\r\nContent-Transfer-Encoding: quoted-printable\r\n"), 1)
	absentType, absentBody := uploadForm(t, boundary, "", "", []byte("just a form value"))
	badEnd := bytes.Replace(docBody, []byte("--"+boundary+"--\r\n"), []byte("--"+boundary+"--broken\r\n"), 1)
	short := docBody[:len(docBody)-len(boundary)-7]

	type uploadCase struct {
		name, token, contentType string
		body                     []byte
		status                   int
		message                  string
	}
	goProcess := startServe(t, legacy, home, data)
	owner := serveOwner(t, data)
	common := []uploadCase{
		{"owner first file, extension and basename", owner, docType, docBody, 201, ""},
		{"paired app and zero-length audio", auth.valid, audioType, audioBody, 201, ""},
		{"default content type", owner, defaultType, defaultBody, 201, ""},
		{"missing credential", "", defaultType, defaultBody, 401, "device unauthorized\n"},
		{"revoked app", auth.revoked, defaultType, defaultBody, 401, "device unauthorized\n"},
		{"peer", auth.peer, defaultType, defaultBody, 403, "route unavailable to this device\n"},
		{"wrong media", owner, "application/json", nil, 400, malformed},
		{"missing filename", owner, absentType, absentBody, 400, missing},
		{"truncated file", owner, docType, short, 400, malformed},
		{"invalid closing delimiter", owner, docType, badEnd, 400, malformed},
	}
	type savedUpload struct {
		record contract.Attachment
		data   []byte
	}
	var records []savedUpload
	var reference []contract.Attachment
	for _, process := range []string{"Go", "Rust"} {
		isRust := process == "Rust"
		active := goProcess
		if isRust {
			active = startServe(t, foreground, home, data)
		}
		for i, tc := range common {
			if !t.Run(process+"/"+tc.name, func(t *testing.T) {
				raw := postUpload(t, client, active.url+"/att%61chments", tc.token, tc.contentType, bytes.NewReader(tc.body), tc.status)
				if tc.status != 201 {
					checkUploadError(t, raw, tc.status, tc.message)
					return
				}
				files := [][]byte{payload, nil, []byte("unsniffed file")}
				record := checkUpload(t, db, data, raw, files[i])
				records = append(records, savedUpload{record, files[i]})
				api := &attachmentClient{client: client, endpoint: active.url, token: owner}
				if got := api.get(t, http.MethodGet, record.URL, nil, 200).body; !bytes.Equal(got, files[i]) {
					t.Fatal("uploaded content differs from request")
				}
				record.ID, record.URL = "", ""
				if !isRust {
					reference = append(reference, record)
				} else if !reflect.DeepEqual(record, reference[i]) {
					t.Fatalf("Rust metadata %+v differs from Go %+v", record, reference[i])
				}
			}) {
				t.FailNow()
			}
		}
		t.Run(process+"/chunked body limit", func(t *testing.T) {
			header := fmt.Sprintf("--%s\r\nContent-Disposition: form-data\r\n\r\n", boundary)
			footer := fmt.Sprintf("\r\n--%s--\r\n", boundary)
			oversize := io.MultiReader(strings.NewReader(header), io.LimitReader(uploadZeros{}, 128<<20), strings.NewReader(footer))
			raw := postUpload(t, client, active.url+"/attachments", owner, docType, oversize, 400)
			checkUploadError(t, raw, 400, malformed)
		})
		for _, tc := range []struct {
			name, media, contents, reason string
			body                          []byte
		}{
			{"corrupt image", pngType, "not PNG", "Rust uploads do not support image or video thumbnails.", pngBody},
			{"corrupt video", videoType, "not MP4", "Rust uploads do not support image or video thumbnails.", videoBody},
			{"quoted-printable file", quotedType, "escaped content", "Rust uploads do not support quoted-printable files.", quotedBody},
		} {
			t.Run(process+"/"+tc.name, func(t *testing.T) {
				endpoint := active.url + "/attachments"
				if isRust {
					raw := postUpload(t, client, endpoint, owner, tc.media, bytes.NewReader(tc.body), 415)
					checkUploadError(t, raw, 415, tc.reason)
				} else {
					contents := []byte(tc.contents)
					raw := postUpload(t, client, endpoint, owner, tc.media, bytes.NewReader(tc.body), 201)
					record := checkUpload(t, db, data, raw, contents)
					if record.ThumbnailURL != nil || record.Width != nil || record.Height != nil {
						t.Fatalf("Go returned unexpected thumbnail metadata: %+v", record)
					}
					records = append(records, savedUpload{record, contents})
				}
			})
		}
		if isRust {
			t.Run("Rust/SQL rollback removes published bytes", func(t *testing.T) {
				if _, err := db.Exec(`CREATE TRIGGER fail_upload BEFORE INSERT ON attachments BEGIN SELECT RAISE(ABORT, 'eval failure'); END`); err != nil {
					t.Fatal(err)
				}
				defer func() {
					if _, err := db.Exec(`DROP TRIGGER fail_upload`); err != nil {
						t.Fatal(err)
					}
				}()
				postUpload(t, client, active.url+"/attachments", owner, defaultType, bytes.NewReader(defaultBody), 500)
			})
			t.Run("Rust/linked attachment directory is refused", func(t *testing.T) {
				dir := filepath.Join(data, "attachments")
				saved := filepath.Join(data, "attachments-eval")
				outside := t.TempDir()
				if err := os.Rename(dir, saved); err != nil {
					t.Fatal(err)
				}
				defer func() {
					if err := os.Rename(saved, dir); err != nil {
						t.Fatal(err)
					}
				}()
				if err := os.Symlink(outside, dir); err != nil {
					t.Fatal(err)
				}
				defer func() {
					if err := os.Remove(dir); err != nil {
						t.Fatal(err)
					}
				}()
				postUpload(t, client, active.url+"/attachments", owner, defaultType, bytes.NewReader(defaultBody), 500)
				entries, err := os.ReadDir(outside)
				if err != nil || len(entries) != 0 {
					t.Fatalf("upload wrote outside the pinned directory: %v (%v)", entries, err)
				}
			})
			t.Run("Rust/sealed admission", func(t *testing.T) {
				serveRequest(t, client, "POST", active.url+"/maintenance", owner, `{"id":"upload-parity-eval","action":"begin"}`, 200).Body.Close()
				seal := serveRequest(t, client, "POST", active.url+"/maintenance", owner, `{"id":"upload-parity-eval","action":"seal"}`, 200)
				var status activationStatus
				err := json.NewDecoder(seal.Body).Decode(&status)
				seal.Body.Close()
				if err != nil || status.State != "ready" {
					t.Fatalf("upload admission never sealed: %+v (%v)", status, err)
				}
				postUpload(t, client, active.url+"/attachments", owner, defaultType, bytes.NewReader(defaultBody), 503)
				serveRequest(t, client, "POST", active.url+"/maintenance", owner, `{"id":"upload-parity-eval","action":"cancel"}`, 200).Body.Close()
			})
		}
		var count int
		if err := db.QueryRow(`SELECT count(*) FROM attachments`).Scan(&count); err != nil || count != len(records) {
			t.Fatalf("%s left %d attachment rows, expected %d: %v", process, count, len(records), err)
		}
		entries, err := os.ReadDir(filepath.Join(data, "attachments"))
		if err != nil || len(entries) != len(records) {
			t.Fatalf("%s left unexpected attachment files (%d vs %d): %v", process, len(entries), len(records), err)
		}
		active.stop(t)
	}
	for _, bin := range []serveBinary{foreground, legacy} {
		active := startServe(t, bin, home, data)
		api := &attachmentClient{client: client, endpoint: active.url, token: owner}
		for _, saved := range records {
			result := api.get(t, http.MethodGet, saved.record.URL, nil, 200)
			if !bytes.Equal(result.body, saved.data) || result.headers["Content-Type"] != saved.record.MimeType {
				t.Fatalf("%s reopened %+v with %d bytes and headers %v", bin.runtime, saved.record, len(result.body), result.headers)
			}
		}
		active.stop(t)
		t.Logf("%s reopened and served all %d attachments", bin.runtime, len(records))
	}
	bootstrap := serveBinary{file: foreground.file, runtime: "bootstrap", flags: []string{"--bootstrap-only"}}
	active := startServe(t, bootstrap, home, data)
	postUpload(t, client, active.url+"/attachments", owner, defaultType, bytes.NewReader(defaultBody), 503)
	active.stop(t)
}

func uploadForm(t *testing.T, boundary, name, media string, contents []byte) (string, []byte) {
	t.Helper()
	var body bytes.Buffer
	form := multipart.NewWriter(&body)
	if err := form.SetBoundary(boundary); err != nil {
		t.Fatal(err)
	}
	if err := form.WriteField("file", "choose a file part, not a form value"); err != nil {
		t.Fatal(err)
	}
	headers := make(textproto.MIMEHeader)
	headers.Set("Content-Disposition", fmt.Sprintf(`form-data; name="file"; filename=%q`, name))
	if media != "" {
		headers.Set("Content-Type", media)
	}
	part, err := form.CreatePart(headers)
	if err != nil {
		t.Fatal(err)
	}
	if _, err := part.Write(contents); err != nil {
		t.Fatal(err)
	}
	if name != "" {
		other, err := form.CreateFormFile("file", "ignored.bin")
		if err != nil {
			t.Fatal(err)
		}
		if _, err := io.WriteString(other, "the first file wins"); err != nil {
			t.Fatal(err)
		}
	}
	if err := form.Close(); err != nil {
		t.Fatal(err)
	}
	return form.FormDataContentType(), body.Bytes()
}

type uploadZeros struct{}

func (uploadZeros) Read(p []byte) (int, error) {
	clear(p)
	return len(p), nil
}

func postUpload(t *testing.T, client *http.Client, endpoint, token, media string, body io.Reader, want int) []byte {
	t.Helper()
	req, err := http.NewRequestWithContext(t.Context(), http.MethodPost, endpoint, body)
	if err != nil {
		t.Fatal(err)
	}
	req.Header.Set("Content-Type", media)
	if token != "" {
		req.Header.Set("Authorization", "Bearer "+token)
	}
	reply, err := client.Do(req)
	if err != nil {
		t.Fatal(err)
	}
	defer reply.Body.Close()
	raw, err := io.ReadAll(reply.Body)
	if err != nil || reply.StatusCode != want {
		t.Fatalf("upload returned %s, want %d: %s (%v)", reply.Status, want, raw, err)
	}
	return raw
}

func checkUploadError(t *testing.T, raw []byte, status int, message string) {
	t.Helper()
	if status == 401 || status == 403 {
		if string(raw) != message {
			t.Fatalf("upload error %q, want %q", raw, message)
		}
		return
	}
	var got contract.Error
	if err := json.Unmarshal(raw, &got); err != nil || got.Code != "upload" || got.Message != message {
		t.Fatalf("upload error %s, want %q (%v)", raw, message, err)
	}
}

func checkUpload(t *testing.T, db *sql.DB, data string, raw, content []byte) contract.Attachment {
	t.Helper()
	var record contract.Attachment
	if err := json.Unmarshal(raw, &record); err != nil {
		t.Fatal(err)
	}
	if !regexp.MustCompile(`^[0-9a-f]{32}$`).MatchString(record.ID) ||
		record.URL != "/attachments/"+record.ID+"/content" ||
		record.IndexingState != contract.AttachmentIndexingStatePending ||
		record.Size != int64(len(content)) {
		t.Fatalf("unexpected upload metadata: %+v", record)
	}
	path := filepath.Join(data, "attachments", record.ID)
	var stored, storedPath string
	if err := db.QueryRow(`SELECT data,path FROM attachments WHERE id=?`, record.ID).Scan(&stored, &storedPath); err != nil ||
		stored != strings.TrimSuffix(string(raw), "\n") || storedPath != path {
		t.Fatalf("attachment row data=%q path=%q (%v)", stored, storedPath, err)
	}
	info, err := os.Stat(path)
	if err != nil || info.Mode().Perm() != 0600 || !info.Mode().IsRegular() {
		t.Fatalf("attachment file mode: %v (%v)", info, err)
	}
	if got, err := os.ReadFile(path); err != nil || !bytes.Equal(got, content) {
		t.Fatalf("attachment file bytes = %d, want %d (%v)", len(got), len(content), err)
	}
	return record
}
