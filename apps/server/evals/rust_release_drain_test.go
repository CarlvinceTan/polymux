//go:build darwin && arm64

package evals

import (
	"context"
	"database/sql"
	"encoding/json"
	"fmt"
	"io"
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

func TestRustReleaseDrain(t *testing.T) {
	if os.Getenv("POLYMUX_TEST_RELEASE_UPGRADE") != "1" {
		t.Skip("set POLYMUX_TEST_RELEASE_UPGRADE=1 for packaged launchd cutover")
	}
	previous := releaseCLI(t, "POLYMUX_RUST_RELEASE_PREVIOUS")
	next := releaseCLI(t, "POLYMUX_RUST_SERVER")
	oldBuild, newBuild := hostCommand(t, previous, "version"), hostCommand(t, next, "version")
	if oldBuild == newBuild {
		t.Fatal("Rust release probe requires distinct build stamps")
	}
	worker := absoluteOctetPath(t, os.Getenv("POLYMUX_OCTET_HOST"))
	home := absoluteOctetPath(t, t.TempDir())
	data := filepath.Join(home, "data")
	seedServeAgent(t, data)
	installed := filepath.Join(home, "polymux")
	hostCommand(t, "/usr/bin/install", "-m", "0755", previous, installed)
	marker := filepath.Join(data, "maintenance")
	held, release := make(chan struct{}), make(chan struct{})
	const firstText = "Keep this turn in the transcript."
	const queuedText = "Run only after the upgrade."
	const firstReply = "The in-flight reply completed."
	const nextReply = "The queued reply completed."
	provider := StartEmulator([]Step{
		Fixed(nil, HoldReply(firstReply, release, func() { close(held) }, nil)),
		Fixed(func(req *ChatRequest) error {
			if _, err := os.Lstat(marker); !os.IsNotExist(err) {
				return fmt.Errorf("provider called before activation: %v", err)
			}
			text := requestText(req)
			if !strings.Contains(text, firstReply) || !strings.Contains(text, queuedText) {
				return fmt.Errorf("queued request did not resume the incumbent transcript")
			}
			return nil
		}, TextReply(nextReply)),
	})
	t.Cleanup(provider.Close)
	listener, err := net.Listen("tcp4", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	address := listener.Addr().String()
	listener.Close()
	domain, label := "gui/"+strconv.Itoa(os.Getuid()), serveJobLabel("rust-release-drain")
	bin := serveBinary{file: installed, runtime: "Octet",
		env:   []string{"POLYMUX_LISTEN=" + address},
		flags: []string{"--octet-worker", worker, "--octet-agent", agentID}}
	target, log := startServeJob(t, domain, label, bin, home, data, filepath.Join(home, "logs"), provider.URL)
	pid, endpoint := awaitServeJob(t, target, log, 0, 1)
	owner := serveOwner(t, data)
	client := &http.Client{Timeout: 12 * time.Second}
	defer client.CloseIdleConnections()
	checkServe(t, client, endpoint, owner, bin)
	msgURL := endpoint + "/threads/" + agentID + "/messages"
	send := func(id, text string, code int) {
		t.Helper()
		body, _ := json.Marshal(contract.SendRequest{ID: id, Text: text, AttachmentIDs: []string{}})
		serveRequest(t, client, "POST", msgURL, owner, string(body), code).Body.Close()
	}
	type status struct {
		activationStatus
		BuildSHA string
	}
	waitStatus := func(phase string, count int) status {
		t.Helper()
		for end := time.Now().Add(8 * time.Second); ; time.Sleep(25 * time.Millisecond) {
			resp := serveRequest(t, client, "GET", endpoint+"/maintenance", owner, "", 200)
			var value status
			err := json.NewDecoder(resp.Body).Decode(&value)
			resp.Body.Close()
			if err != nil {
				t.Fatal(err)
			}
			if value.State == phase && value.Active == count {
				return value
			}
			if time.Now().After(end) {
				t.Fatalf("maintenance is %+v; expected %s with active=%d", value, phase, count)
			}
		}
	}
	dbURL := (&url.URL{Scheme: "file", Path: filepath.Join(data, "polymux.db"), RawQuery: "mode=ro&_busy_timeout=500"}).String()
	db, err := sql.Open("sqlite3", dbURL)
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	queued := func() {
		t.Helper()
		var state string
		err := db.QueryRow("SELECT state FROM jobs WHERE id='release-queued'").Scan(&state)
		// A message sent while a turn runs steers it, as in Go (store.go's insertJobTx); either way the draining server
		// must not have started it.
		if err != nil || (state != "queued" && state != "steer") || provider.Count() != 1 {
			t.Fatalf("queued job claimed early: state=%s calls=%d (%v)", state, provider.Count(), err)
		}
	}
	session := func() string {
		t.Helper()
		var path string
		if err := db.QueryRow("SELECT path FROM sessions WHERE agent_id=?", agentID).Scan(&path); err != nil {
			t.Fatal(err)
		}
		return path
	}
	send("release-in-flight", firstText, 202)
	waitServeSignal(t, held, "incumbent did not reach provider")
	transcript := session()
	ctx, cancel := context.WithTimeout(t.Context(), 90*time.Second)
	defer cancel()
	script := absoluteOctetPath(t, "../../../scripts/lib/drain.sh")
	plist := filepath.Join(home, label+".plist")
	const upgrade = `. "$1"
DOMAIN=$2 LABEL=$3 PLIST=$4 candidate_plist=$4
candidate=$5 endpoint=$6 installed=$7
trap cancel_drain EXIT
drain_server "$candidate" "$endpoint"
`
	cmd := exec.CommandContext(ctx, "/bin/sh", "-eu", "-c", upgrade+replaceRelease, "rust-drain",
		script, domain, label, plist, next, endpoint, installed)
	cmd.Env = []string{"HOME=" + home, "PATH=/usr/bin:/bin:/usr/sbin:/sbin",
		"POLYMUX_TOKEN_FILE=" + filepath.Join(data, "devices", "local-token")}
	done := make(chan error, 1)
	go func() {
		out, err := cmd.CombinedOutput()
		if err != nil {
			err = fmt.Errorf("%w: %s", err, out)
		}
		done <- err
	}()
	finished := false
	defer func() {
		if !finished {
			cancel()
			<-done
		}
	}()
	old := waitStatus("draining", 1)
	id, err := os.ReadFile(marker)
	if err != nil || len(id) == 0 {
		t.Fatalf("missing drain identity: %v", err)
	}
	send("release-queued", queuedText, 202)
	queued()

	// A POST admitted before the seal may still be reading its body.
	reader, writer := io.Pipe()
	defer writer.Close()
	req, err := http.NewRequestWithContext(ctx, "POST", msgURL, reader)
	if err != nil {
		t.Fatal(err)
	}
	req.Header.Set("Authorization", "Bearer "+owner)
	post := make(chan int, 1)
	go func() {
		resp, err := client.Do(req)
		if err != nil {
			post <- 0
			return
		}
		resp.Body.Close()
		post <- resp.StatusCode
	}()
	if _, err := io.WriteString(writer, "{"); err != nil {
		t.Fatal(err)
	}
	waitStatus("draining", 2)
	close(release)
	first := awaitServeTurn(t, db, "release-in-flight", "completed", "done")
	waitStatus("draining", 1)
	queued()
	if first.text != firstReply || first.attempt != 1 {
		t.Fatalf("in-flight turn did not settle normally: %+v", first)
	}
	writer.Close()
	if code := <-post; code != 400 {
		t.Fatalf("incomplete body expected HTTP 400, got %d", code)
	}
	t.Log("Rust drain queued a second turn and waited for the in-flight reply and outstanding POST")

	cutoverErr := <-done
	finished = true
	if cutoverErr != nil {
		t.Fatal(cutoverErr)
	}
	awaitJobExit(t, pid, time.Now().Add(3*time.Second))
	sealed := waitStatus("ready", 0)
	if old.BuildSHA != oldBuild || sealed.BuildSHA != newBuild || old.Instance == sealed.Instance ||
		old.Instance == "" || sealed.Instance == "" || sealed.Blocked != 0 || serveOwner(t, data) != owner {
		t.Fatalf("invalid installed seal: old=%+v new=%+v", old, sealed)
	}
	hostCommand(t, "/usr/bin/cmp", installed, next)
	send("release-rejected", "Do not admit a sealed write.", 503)
	queued()
	if session() != transcript {
		t.Fatal("replacement changed the incumbent transcript pointer")
	}
	after, err := os.ReadFile(marker)
	if err != nil || string(after) != string(id) {
		t.Fatalf("replacement changed the inherited seal: %v", err)
	}
	hostCommand(t, next, "drain", "--url", endpoint, "--token-file",
		filepath.Join(data, "devices", "local-token"), "--id", string(id), "--cancel")
	waitStatus("running", 0)
	second := awaitServeTurn(t, db, "release-queued", "completed", "done")
	send("release-queued", queuedText, 200)
	checkServeEvents(t, client, serveProcess{url: endpoint}, owner, first, second)
	if second.text != nextReply || second.attempt != 1 || provider.Count() != 2 ||
		provider.Done() != nil || session() != transcript {
		t.Fatalf("queued work did not run exactly once on the existing transcript: %+v, calls=%d", second, provider.Count())
	}
	t.Log("installed Rust stayed sealed until activation; queued work resumed the same transcript and completed once on attempt 1")
}
