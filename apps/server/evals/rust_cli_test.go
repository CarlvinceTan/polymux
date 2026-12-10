//go:build unix

package evals

import (
	"archive/tar"
	"bytes"
	"compress/gzip"
	"crypto/sha256"
	"errors"
	"fmt"
	"io"
	"net"
	"net/http"
	"net/http/httptest"
	"os"
	"os/exec"
	"path/filepath"
	"sort"
	"strings"
	"testing"
)

// TestRustCLICommands compares the `cmd/polymux` command table between Go and
// Rust: usage and version text, the errors for each subcommand's wrong arity,
// the `permissions` table and `serve --help`.
//
//	go test -count=1 -v -tags sqlite_fts5 -run '^TestRustCLICommands$' .
func TestRustCLICommands(t *testing.T) {
	goBin, rustBin := cliBinaries(t)
	cases := [][]string{
		{},
		{"help"},
		{"--help"},
		{"version"},
		{"bogus"},
		{"export"},
		{"import"},
		{"move"},
		{"move", "--bogus"},
		{"pair", "--bogus"},
		{"app"},
		{"app", "bogus"},
		{"app", "download"},
		{"permissions", "bogus"},
		{"permissions"},
		{"serve", "--help"},
	}
	for _, args := range cases {
		name := strings.Join(args, " ")
		if name == "" {
			name = "no arguments"
		}
		t.Run(name, func(t *testing.T) {
			env := cliEnv(t, t.TempDir())
			want := runCLI(t, goBin, env, args...)
			got := runCLI(t, rustBin, env, args...)
			compareCLI(t, want, got)
		})
	}
}

// TestRustCLIArchive compares `export FILE` and `import FILE [--force]`: the
// members each binary packs, and that each restores the other's archive.
//
//	go test -count=1 -v -tags sqlite_fts5 -run '^TestRustCLIArchive$' .
func TestRustCLIArchive(t *testing.T) {
	goBin, rustBin := cliBinaries(t)
	source := t.TempDir()
	seedArchive(t, source)

	goArchive := filepath.Join(t.TempDir(), "go.tar.gz")
	rustArchive := filepath.Join(t.TempDir(), "rust.tar.gz")
	for archive, bin := range map[string]string{goArchive: goBin, rustArchive: rustBin} {
		result := runCLI(t, bin, cliEnv(t, source), "export", archive)
		if result.code != 0 {
			t.Fatalf("export failed: %+v", result)
		}
		// Both report the link they leave out.
		const skipped = "Skipping escape: it links outside the data directory.\n"
		if result.stderr != skipped {
			t.Fatalf("export reported %q, want %q", result.stderr, skipped)
		}
	}
	if want, got := archiveMembers(t, goArchive), archiveMembers(t, rustArchive); !equalMembers(want, got) {
		t.Fatalf("exported members differ:\n go: %v\nrust: %v", want, got)
	}

	// Each binary restores what the other packed, into an empty data directory.
	// Both leave out the link that points outside the folder.
	restored := map[string]string{}
	for name, restoring := range map[string][2]string{
		"Rust restores Go": {rustBin, goArchive},
		"Go restores Rust": {goBin, rustArchive},
	} {
		t.Run(name, func(t *testing.T) {
			data := filepath.Join(t.TempDir(), "data")
			result := runCLI(t, restoring[0], cliEnv(t, data), "import", restoring[1])
			if result.code != 0 {
				t.Fatalf("import failed: %+v", result)
			}
			restored[name] = tree(t, data)
		})
	}
	if len(restored) == 2 {
		var trees []string
		for _, got := range restored {
			trees = append(trees, got)
		}
		if trees[0] != trees[1] {
			t.Fatalf("restored trees differ:\n%s\n---\n%s", trees[0], trees[1])
		}
		want := tree(t, source)
		var kept []string
		for _, line := range strings.Split(want, "\n") {
			if !strings.HasPrefix(line, "escape ") {
				kept = append(kept, line)
			}
		}
		if got := strings.Join(kept, "\n"); got != trees[0] {
			t.Fatalf("restored tree differs from the folder:\nwant:\n%s\ngot:\n%s", got, trees[0])
		}
	}

	// A populated data directory needs --force, and a taken name is refused.
	t.Run("import without force", func(t *testing.T) {
		data := filepath.Join(t.TempDir(), "data")
		if err := os.MkdirAll(data, 0700); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(filepath.Join(data, "polymux.db"), []byte("x"), 0600); err != nil {
			t.Fatal(err)
		}
		want := runCLI(t, goBin, cliEnv(t, data), "import", goArchive)
		got := runCLI(t, rustBin, cliEnv(t, data), "import", rustArchive)
		compareCLI(t, want, got)
	})
	t.Run("export over an existing file", func(t *testing.T) {
		dir := t.TempDir()
		existing := filepath.Join(dir, "taken.tar.gz")
		if err := os.WriteFile(existing, nil, 0600); err != nil {
			t.Fatal(err)
		}
		want := runCLI(t, goBin, cliEnv(t, source), "export", existing)
		got := runCLI(t, rustBin, cliEnv(t, source), "export", existing)
		compareCLI(t, want, got)
	})
	t.Run("export without a data directory", func(t *testing.T) {
		missing := filepath.Join(t.TempDir(), "absent")
		want := runCLI(t, goBin, cliEnv(t, missing), "export", filepath.Join(t.TempDir(), "x.tar.gz"))
		got := runCLI(t, rustBin, cliEnv(t, missing), "export", filepath.Join(t.TempDir(), "y.tar.gz"))
		compareCLI(t, want, got)
	})
	t.Run("import a missing archive", func(t *testing.T) {
		missing := filepath.Join(t.TempDir(), "absent.tar.gz")
		want := runCLI(t, goBin, cliEnv(t, t.TempDir()), "import", missing)
		got := runCLI(t, rustBin, cliEnv(t, t.TempDir()), "import", missing)
		compareCLI(t, want, got)
	})
}

// TestRustCLIPair compares `pair --no-qr`: the link each binary builds from the
// server's invite, and the errors for a missing or empty owner token.
//
//	go test -count=1 -v -tags sqlite_fts5 -run '^TestRustCLIPair$' .
func TestRustCLIPair(t *testing.T) {
	goBin, rustBin := cliBinaries(t)
	const invite = `{"url":"https://192.168.1.5:7339/a path?x=1&y=2","token":"abc-DEF_123+/=","ticket":"tkt&z=9"}`
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path != "/network/invite" || r.Header.Get("Authorization") != "Bearer owner-token" {
			w.WriteHeader(http.StatusUnauthorized)
			return
		}
		_, _ = io.WriteString(w, invite)
	}))
	t.Cleanup(server.Close)

	token := filepath.Join(t.TempDir(), "local-token")
	if err := os.WriteFile(token, []byte("owner-token\n"), 0600); err != nil {
		t.Fatal(err)
	}
	empty := filepath.Join(t.TempDir(), "empty-token")
	if err := os.WriteFile(empty, []byte("\n"), 0600); err != nil {
		t.Fatal(err)
	}
	missing := filepath.Join(t.TempDir(), "no-token")

	for name, args := range map[string][]string{
		"pairing link":  {"pair", "--url", server.URL + "/", "--token-file", token, "--no-qr"},
		"empty token":   {"pair", "--url", server.URL, "--token-file", empty, "--no-qr"},
		"missing token": {"pair", "--url", server.URL, "--token-file", missing, "--no-qr"},
		"unreachable":   {"pair", "--url", "http://" + closedAddress(t), "--token-file", token, "--no-qr"},
	} {
		t.Run(name, func(t *testing.T) {
			env := cliEnv(t, t.TempDir())
			want := runCLI(t, goBin, env, args...)
			got := runCLI(t, rustBin, env, args...)
			if name == "unreachable" {
				// The two HTTP clients words their dial failures differently.
				if want.code != got.code {
					t.Fatalf("exit %d, want %d:\n%s", got.code, want.code, got.stderr)
				}
				return
			}
			compareCLI(t, want, got)
		})
	}
}

type cliResult struct {
	stdout, stderr string
	code           int
}

func cliBinaries(t *testing.T) (string, string) {
	t.Helper()
	goBin, rustBin := os.Getenv("POLYMUX_GO_SERVER"), os.Getenv("POLYMUX_RUST_SERVER")
	if goBin == "" || rustBin == "" {
		t.Skip("set POLYMUX_GO_SERVER and POLYMUX_RUST_SERVER")
	}
	return absoluteOctetPath(t, goBin), absoluteOctetPath(t, rustBin)
}

// cliEnv is a clean environment for both binaries, so nothing here depends on
// the machine's own Polymux install.
func cliEnv(t *testing.T, data string) []string {
	t.Helper()
	home := t.TempDir()
	return append([]string{
		"PATH=" + os.Getenv("PATH"),
		"HOME=" + home,
		"POLYMUX_DATA_DIR=" + data,
		"POLYMUX_LOG_DIR=" + filepath.Join(home, "logs"),
	}, guardEnv()...)
}

func runCLI(t *testing.T, bin string, env []string, args ...string) cliResult {
	t.Helper()
	cmd := exec.Command(bin, args...)
	cmd.Env = env
	// A command that writes to its working directory (app download) must not find the
	// other binary's file there, or leave one in the repository.
	cmd.Dir = t.TempDir()
	cmd.Stdin = strings.NewReader("")
	var stdout, stderr bytes.Buffer
	cmd.Stdout, cmd.Stderr = &stdout, &stderr
	err := cmd.Run()
	result := cliResult{stdout: stdout.String(), stderr: stderr.String()}
	var exit *exec.ExitError
	if err != nil && !errors.As(err, &exit) {
		t.Fatalf("%s %v: %v", bin, args, err)
	}
	if exit != nil {
		result.code = exit.ExitCode()
	}
	return result
}

func compareCLI(t *testing.T, want, got cliResult) {
	t.Helper()
	if want.stdout != got.stdout {
		t.Errorf("stdout differs:\n go: %q\nrust: %q", want.stdout, got.stdout)
	}
	if want.stderr != got.stderr {
		t.Errorf("stderr differs:\n go: %q\nrust: %q", want.stderr, got.stderr)
	}
	if want.code != got.code {
		t.Errorf("exit %d, want %d", got.code, want.code)
	}
}

func closedAddress(t *testing.T) string {
	t.Helper()
	listener, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	address := listener.Addr().String()
	listener.Close()
	return address
}

// seedArchive builds a data folder with nested files, permissions, a link
// inside it and one that leaves it.
func seedArchive(t *testing.T, root string) {
	t.Helper()
	if err := os.MkdirAll(filepath.Join(root, "attachments", "nested"), 0700); err != nil {
		t.Fatal(err)
	}
	if err := os.MkdirAll(filepath.Join(root, "devices"), 0700); err != nil {
		t.Fatal(err)
	}
	files := map[string]string{
		"polymux.db":                  "database bytes",
		".hidden":                     "h",
		"attachments/nested/file.bin": "nested payload",
		"devices/local-token":         "token",
	}
	for name, content := range files {
		if err := os.WriteFile(filepath.Join(root, name), []byte(content), 0600); err != nil {
			t.Fatal(err)
		}
	}
	if err := os.Chmod(filepath.Join(root, "devices", "local-token"), 0700); err != nil {
		t.Fatal(err)
	}
	if err := os.Symlink("../polymux.db", filepath.Join(root, "attachments", "link.db")); err != nil {
		t.Fatal(err)
	}
	if err := os.Symlink("/etc/passwd", filepath.Join(root, "escape")); err != nil {
		t.Fatal(err)
	}
}

// archiveMembers describes every member the way an import would see it.
func archiveMembers(t *testing.T, path string) []string {
	t.Helper()
	file, err := os.Open(path)
	if err != nil {
		t.Fatal(err)
	}
	defer file.Close()
	reader, err := gzip.NewReader(file)
	if err != nil {
		t.Fatal(err)
	}
	archive := tar.NewReader(reader)
	var members []string
	for {
		header, err := archive.Next()
		if err == io.EOF {
			break
		}
		if err != nil {
			t.Fatal(err)
		}
		body, err := io.ReadAll(archive)
		if err != nil {
			t.Fatal(err)
		}
		members = append(members, fmt.Sprintf("%s %c %04o %d %x %s",
			strings.TrimSuffix(header.Name, "/"), header.Typeflag, header.Mode,
			len(body), sha256.Sum256(body), header.Linkname))
	}
	sort.Strings(members)
	return members
}

func equalMembers(want, got []string) bool {
	return strings.Join(want, "\n") == strings.Join(got, "\n")
}

// tree lists a folder with each entry's kind, mode and content hash.
func tree(t *testing.T, root string) string {
	t.Helper()
	var lines []string
	err := filepath.Walk(root, func(path string, info os.FileInfo, err error) error {
		if err != nil {
			return err
		}
		relative, err := filepath.Rel(root, path)
		if err != nil {
			return err
		}
		if relative == "." {
			return nil
		}
		detail := fmt.Sprintf("%s %s", relative, info.Mode())
		switch {
		case info.Mode()&os.ModeSymlink != 0:
			target, err := os.Readlink(path)
			if err != nil {
				return err
			}
			detail += " " + target
		case info.Mode().IsRegular():
			content, err := os.ReadFile(path)
			if err != nil {
				return err
			}
			detail += fmt.Sprintf(" %x", sha256.Sum256(content))
		}
		lines = append(lines, detail)
		return nil
	})
	if err != nil {
		t.Fatal(err)
	}
	sort.Strings(lines)
	return strings.Join(lines, "\n")
}
