//go:build darwin

package evals

import (
	"context"
	"database/sql"
	"encoding/json"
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
	"github.com/CarlvinceTan/polymux/apps/server/internal/device"
)

func TestRustServeLaunchdActivation(t *testing.T) {
	if os.Getenv("POLYMUX_TEST_LAUNCHD") != "1" {
		t.Skip("set POLYMUX_TEST_LAUNCHD=1 to install disposable launchd jobs")
	}
	goBin, rustBin, worker := os.Getenv("POLYMUX_GO_SERVER"), os.Getenv("POLYMUX_RUST_SERVER"), os.Getenv("POLYMUX_OCTET_HOST")
	if goBin == "" || rustBin == "" || worker == "" {
		t.Fatal("set POLYMUX_GO_SERVER, POLYMUX_RUST_SERVER, and POLYMUX_OCTET_HOST")
	}
	goBin = absoluteOctetPath(t, goBin)
	domain := "gui/" + strconv.Itoa(os.Getuid())
	launchctl(t, "print", domain)
	home := t.TempDir()
	data := filepath.Join(home, "data")
	seedServeAgent(t, data)
	const queuedReply, freshReply = "Queued turn completed.", "New turn completed."
	provider := StartEmulator([]Step{Fixed(nil, TextReply(queuedReply)), Fixed(nil, TextReply(freshReply))})
	t.Cleanup(provider.Close)
	goServer := serveBinary{file: goBin, runtime: "PiG", flags: []string{"--device-listen", "127.0.0.1:0", "--public-listen", "127.0.0.1:0"}}
	rustServer := serveBinary{file: absoluteOctetPath(t, rustBin), runtime: "Octet", flags: []string{"--octet-worker", absoluteOctetPath(t, worker), "--octet-agent", agentID}}
	target, log := startServeJob(t, domain, goServer, home, data, filepath.Join(home, "go-logs"), provider.URL)
	pid, endpoint := awaitServeJob(t, target, log, 0, 1)
	owner := serveOwner(t, data)
	client := &http.Client{Timeout: 5 * time.Second}
	defer client.CloseIdleConnections()
	checkServe(t, client, endpoint, owner, goServer)
	pairs, err := device.Open(t.Context(), data, "localhost")
	if err != nil {
		t.Fatal(err)
	}
	paired, err := pairs.IssueAppToken(t.Context(), "Disposable paired client")
	pairs.Close()
	if err != nil {
		t.Fatal(err)
	}
	file := (&url.URL{Scheme: "file", Path: filepath.Join(data, "polymux.db"), RawQuery: "mode=ro&_busy_timeout=500"}).String()
	db, err := sql.Open("sqlite3", file)
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()

	const update = "disposable-launchd-update-001"
	marker := filepath.Join(data, "maintenance")
	control := func(endpoint, token, id, action string, status int) *http.Response {
		t.Helper()
		body, _ := json.Marshal(map[string]string{"id": id, "action": action})
		return serveRequest(t, client, "POST", endpoint+"/maintenance", token, string(body), status)
	}
	send := func(endpoint, id, text string, status int) *http.Response {
		t.Helper()
		body, _ := json.Marshal(contract.SendRequest{ID: id, Text: text, AttachmentIDs: []string{}})
		return serveRequest(t, client, "POST", endpoint+"/threads/"+agentID+"/messages", owner, string(body), status)
	}
	drain := func(endpoint string, flags ...string) []byte {
		t.Helper()
		args := []string{"drain", "--url", endpoint, "--token-file", filepath.Join(data, "devices", "local-token")}
		ctx, cancel := context.WithTimeout(t.Context(), 10*time.Second)
		defer cancel()
		out, err := exec.CommandContext(ctx, goBin, append(args, flags...)...).CombinedOutput()
		if err != nil {
			t.Fatalf("Go drain %v: %v: %s", flags, err, out)
		}
		return out
	}
	queued := func() {
		t.Helper()
		var state string
		if err := db.QueryRow(`SELECT state FROM jobs WHERE id='queued-before-seal'`).Scan(&state); err != nil || state != "queued" || provider.Count() != 0 {
			t.Fatalf("sealed queue changed: state=%q provider calls=%d (%v)", state, provider.Count(), err)
		}
	}
	assertMarker := func() {
		t.Helper()
		if value, err := os.ReadFile(marker); err != nil || string(value) != update {
			t.Fatalf("maintenance marker: %q (%v)", value, err)
		}
	}
	begin := control(endpoint, owner, update, "begin", 200)
	var beginning activationStatus
	if err := json.NewDecoder(begin.Body).Decode(&beginning); err != nil || beginning.State != "draining" {
		t.Fatalf("Go did not start draining: %+v (%v)", beginning, err)
	}
	begin.Body.Close()
	send(endpoint, "queued-before-seal", "Queued on Go while draining.", 202).Body.Close()
	drain(endpoint, "--id", update)
	goSeal := decodeActivationStatus(t, drain(endpoint, "--status", "--ready"))
	assertMarker()
	queued()
	t.Logf("Go drain sealed instance %s with one queued turn and zero provider calls", goSeal.Instance)
	removeServeJob(t, target)
	awaitJobExit(t, pid, time.Now().Add(3*time.Second))

	target, log = startServeJob(t, domain, rustServer, home, data, filepath.Join(home, "rust-logs"), provider.URL)
	_, endpoint = awaitServeJob(t, target, log, 0, 1)
	if serveOwner(t, data) != owner {
		t.Fatal("candidate rotated the owner token")
	}
	version, err := exec.Command(rustServer.file, "serve", "--version").Output()
	if err != nil {
		t.Fatal(err)
	}
	rustSeal := decodeActivationStatus(t, drain(endpoint, "--status", "--ready", "--build", strings.TrimSpace(string(version))))
	if rustSeal.Instance == goSeal.Instance {
		t.Fatal("candidate reused the old process's maintenance instance")
	}
	health := serveRequest(t, client, "GET", endpoint+"/health", owner, "", 200)
	var info struct{ Maintenance activationStatus }
	if err := json.NewDecoder(health.Body).Decode(&info); err != nil || info.Maintenance.State != "ready" ||
		info.Maintenance.Active != 0 || info.Maintenance.Blocked != 0 {
		t.Fatalf("candidate health did not report the seal: %+v (%v)", info, err)
	}
	health.Body.Close()
	refused := send(endpoint, "rejected-while-sealed", "Do not persist this turn.", 503)
	var body struct{ Code string }
	if err := json.NewDecoder(refused.Body).Decode(&body); err != nil || body.Code != "updating" || refused.Header.Get("Retry-After") != "2" {
		t.Fatalf("sealed send did not return updating and Retry-After: %v (%v)", body, err)
	}
	refused.Body.Close()
	serveRequest(t, client, "GET", endpoint+"/maintenance", paired, "", 200).Body.Close()
	control(endpoint, paired, update, "cancel", 403).Body.Close()
	control(endpoint, owner, "different-launchd-update-001", "cancel", 409).Body.Close()
	assertMarker()
	queued()
	var rejected int
	if err := db.QueryRow(`SELECT count(*) FROM messages WHERE id='rejected-while-sealed'`).Scan(&rejected); err != nil || rejected != 0 {
		t.Fatalf("sealed write persisted a message: %d (%v)", rejected, err)
	}
	t.Log("Go CLI verified candidate ready; Rust rejected writes and unauthorized activation without claiming the queued turn")

	drain(endpoint, "--id", update, "--cancel")
	if _, err := os.Stat(marker); !os.IsNotExist(err) {
		t.Fatalf("activation did not remove the maintenance marker: %v", err)
	}
	old := awaitServeTurn(t, db, "queued-before-seal", "completed", "done")
	send(endpoint, "rejected-while-sealed", "Do not persist this turn.", 202).Body.Close()
	fresh := awaitServeTurn(t, db, "rejected-while-sealed", "completed", "done")
	if old.text != queuedReply || fresh.text != freshReply || provider.Count() != 2 || provider.Done() != nil {
		t.Fatalf("activation did not complete exactly two turns: old=%+v new=%+v calls=%d", old, fresh, provider.Count())
	}
	checkServe(t, client, endpoint, owner, rustServer)
	removeServeJob(t, target)
	t.Log("owner activation removed the seal; the Go-queued turn and a new Rust send each completed once")
}

type activationStatus struct {
	Instance string
	State    string
	Active   int
	Blocked  int
}

func decodeActivationStatus(t *testing.T, body []byte) activationStatus {
	t.Helper()
	var status activationStatus
	if err := json.Unmarshal(body, &status); err != nil || status.Instance == "" || status.State != "ready" || status.Active != 0 || status.Blocked != 0 {
		t.Fatalf("invalid ready status: %s (%v)", body, err)
	}
	return status
}
