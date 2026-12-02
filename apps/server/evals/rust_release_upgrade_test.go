//go:build darwin && arm64

package evals

import (
	"context"
	"database/sql"
	"encoding/json"
	"errors"
	"net"
	"net/http"
	"net/url"
	"os"
	"os/exec"
	"path/filepath"
	"strconv"
	"strings"
	"testing"
	"time"

	"github.com/CarlvinceTan/polymux/apps/server/internal/contract"
)

func TestRustReleaseUpgradeGate(t *testing.T) {
	if os.Getenv("POLYMUX_TEST_RELEASE_UPGRADE") != "1" {
		t.Skip("set POLYMUX_TEST_RELEASE_UPGRADE=1 for the disposable release-package and launchd probe")
	}
	previous := releaseCLI(t, "POLYMUX_GO_RELEASE_PREVIOUS")
	goNext := releaseCLI(t, "POLYMUX_GO_SERVER")
	rustNext := releaseCLI(t, "POLYMUX_RUST_SERVER")
	if hostCommand(t, previous, "version") == hostCommand(t, goNext, "version") {
		t.Fatal("Go release control needs two distinct build stamps")
	}
	home := absoluteOctetPath(t, t.TempDir())
	data := filepath.Join(home, "data")
	seedServeAgent(t, data)
	installed := filepath.Join(home, "polymux")
	hostCommand(t, "/usr/bin/install", "-m", "0755", previous, installed)
	const beforeReply = "The incumbent stayed available."
	const afterReply = "Packaged Go survived rollback."
	provider := StartEmulator([]Step{Fixed(nil, TextReply(beforeReply)), Fixed(nil, TextReply(afterReply))})
	t.Cleanup(provider.Close)
	socket, err := net.Listen("tcp4", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	address := socket.Addr().String()
	socket.Close()
	domain := "gui/" + strconv.Itoa(os.Getuid())
	label := serveJobLabel("release")
	bin := serveBinary{file: installed, runtime: "PiG", env: []string{"POLYMUX_LISTEN=" + address},
		flags: []string{"--device-listen", "127.0.0.1:0", "--public-listen", "127.0.0.1:0"}}
	target, log := startServeJob(t, domain, label, bin, home, data, filepath.Join(home, "logs"), provider.URL)
	pid, endpoint := awaitServeJob(t, target, log, 0, 1)
	owner := serveOwner(t, data)
	client := &http.Client{Timeout: 5 * time.Second}
	defer client.CloseIdleConnections()
	checkServe(t, client, endpoint, owner, bin)
	dbURL := (&url.URL{Scheme: "file", Path: filepath.Join(data, "polymux.db"), RawQuery: "mode=ro&_busy_timeout=500"}).String()
	db, err := sql.Open("sqlite3", dbURL)
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	send := func(id, text string) serveTurn {
		t.Helper()
		body, _ := json.Marshal(contract.SendRequest{ID: id, Text: text, AttachmentIDs: []string{}})
		serveRequest(t, client, "POST", endpoint+"/threads/"+agentID+"/messages", owner, string(body), 202).Body.Close()
		return awaitServeTurn(t, db, id, "completed", "done")
	}
	marker := filepath.Join(data, "maintenance")
	script := absoluteOctetPath(t, "../../../scripts/lib/drain.sh")
	plist := filepath.Join(home, label+".plist")
	env := []string{
		"HOME=" + home, "PATH=/usr/bin:/bin:/usr/sbin:/sbin",
		"POLYMUX_TOKEN_FILE=" + filepath.Join(data, "devices", "local-token"),
	}
	run := func(body string, candidate string) ([]byte, error) {
		t.Helper()
		const setup = `. "$1"
DOMAIN=$2 LABEL=$3 PLIST=$4
candidate=$5 endpoint=$6 installed=$7 previous=$8 data=$9
trap cancel_drain EXIT
`
		ctx, cancel := context.WithTimeout(t.Context(), 90*time.Second)
		defer cancel()
		cmd := exec.CommandContext(ctx, "/bin/sh", "-eu", "-c", setup+body, "release-upgrade", script,
			domain, label, plist, candidate, endpoint, installed, previous, data)
		cmd.Env = env
		return cmd.CombinedOutput()
	}

	// This is the exact early gate install.sh uses, including its defer status.
	const gate = `drain_server "$candidate" "$endpoint" || exit 75
`
	var rejected *exec.ExitError
	if out, err := run(gate, rustNext); !errors.As(err, &rejected) || rejected.ExitCode() != 75 ||
		!strings.Contains(string(out), "usage: polymux-server-fixture") {
		t.Fatalf("Rust release candidate did not defer on its own drain command: %v: %s", err, out)
	}
	if _, err := os.Lstat(marker); !os.IsNotExist(err) {
		t.Fatalf("deferred upgrade changed the maintenance marker: %v", err)
	}
	if current, _ := awaitServeJob(t, target, log, 0, 1); current != pid || serveOwner(t, data) != owner {
		t.Fatal("deferred upgrade replaced the incumbent process or its owner")
	}
	hostCommand(t, "/usr/bin/cmp", installed, previous)
	checkServe(t, client, endpoint, owner, bin)
	const incumbentTurn = "after-deferred-release"
	first := send(incumbentTurn, "Check admission after the deferred upgrade.")
	if first.text != beforeReply || provider.Count() != 1 {
		t.Fatalf("deferred upgrade stopped work on the incumbent: %+v, calls=%d", first, provider.Count())
	}
	t.Log("Rust package: installer returned 75 before shutdown; Go PID, executable, owner and open admission were unchanged")

	// Continue the Go control through the production verification and rollback
	// functions. Leave the candidate sealed to exercise preactivation rollback.
	const replace = `launchctl bootout "$DOMAIN/$LABEL"
DRAIN_STOPPED=1
install -S -m 0755 "$candidate" "$installed"
launchctl bootstrap "$DOMAIN" "$PLIST"
verify_server
`
	if out, err := run(gate+replace, goNext); err != nil {
		t.Fatalf("Go release control did not install and verify: %v: %s", err, out)
	}
	hostCommand(t, "/usr/bin/cmp", installed, goNext)
	if _, err := os.Stat(marker); err != nil {
		t.Fatalf("verified candidate was not sealed: %v", err)
	}
	awaitJobExit(t, pid, time.Now().Add(3*time.Second))
	t.Log("Go control: extracted candidate replaced the executable and passed production sealed readiness and PID stability checks")

	const rollback = `rollback_server "$previous" "$installed" "$data" "$endpoint"`
	if out, err := run(rollback, goNext); err != nil {
		t.Fatalf("production rollback helper failed for the packaged Go control: %v: %s", err, out)
	}
	hostCommand(t, "/usr/bin/cmp", installed, previous)
	hostCommand(t, "/usr/bin/codesign", "--verify", "--strict", installed)
	if _, err := os.Lstat(marker); !os.IsNotExist(err) || serveOwner(t, data) != owner {
		t.Fatalf("Go rollback did not reopen admission with the original owner: %v", err)
	}
	checkServe(t, client, endpoint, owner, bin)
	if got := awaitServeTurn(t, db, incumbentTurn, "completed", "done"); got != first {
		t.Fatalf("rollback changed incumbent history: got %+v, want %+v", got, first)
	}
	got := send("after-release-rollback", "Check the restored executable.")
	if got.text != afterReply || provider.Count() != 2 || provider.Done() != nil {
		t.Fatalf("rollback did not restore working Go: %+v, calls=%d", got, provider.Count())
	}
	t.Log("Go control: production rollback restored the signed package bytes, cleared the seal and completed a new authenticated turn")
	removeServeJob(t, target)

	t.Run("RustRollbackWithGoControl", func(t *testing.T) {
		t.Setenv("POLYMUX_TEST_LAUNCHD", "1")
		t.Setenv("POLYMUX_GO_SERVER", previous)
		t.Setenv("POLYMUX_RUST_SERVER", rustNext)
		runServeHandoff(t, true)
	})
}

func releaseCLI(t *testing.T, variable string) string {
	t.Helper()
	source := os.Getenv(variable)
	if source == "" {
		t.Fatalf("set %s to a local Release binary", variable)
	}
	stage, extractedDir := t.TempDir(), t.TempDir()
	binary, archive := filepath.Join(stage, "polymux"), filepath.Join(stage, "polymux-cli-darwin-arm64.zip")
	hostCommand(t, "/usr/bin/install", "-m", "0755", absoluteOctetPath(t, source), binary)
	if arch := hostCommand(t, "/usr/bin/lipo", "-archs", binary); arch != "arm64" {
		t.Fatalf("%s is %q, want arm64", variable, arch)
	}
	// Same CLI archive layout and hardened runtime as release.yml, with disposable ad-hoc signing.
	hostCommand(t, "/usr/bin/codesign", "--force", "--sign", "-", "--options", "runtime",
		"--identifier", "com.flarehq.polymux.cli", binary)
	hostCommand(t, "/usr/bin/ditto", "--norsrc", "-ck", binary, archive)
	if entries := hostCommand(t, "/usr/bin/unzip", "-Z1", archive); entries != "polymux" {
		t.Fatalf("%s contains unexpected entries: %q", variable, entries)
	}
	hostCommand(t, "/usr/bin/ditto", "-xk", archive, extractedDir)
	extracted := filepath.Join(extractedDir, "polymux")
	hostCommand(t, "/usr/bin/cmp", binary, extracted)
	hostCommand(t, "/usr/bin/codesign", "--verify", "--strict", extracted)
	t.Logf("%s: extracted signed arm64 release-layout ZIP; build %s", variable, hostCommand(t, extracted, "version"))
	return extracted
}
