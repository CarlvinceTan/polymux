//go:build darwin

package evals

import (
	"context"
	"net"
	"os"
	"os/exec"
	"path/filepath"
	"strconv"
	"strings"
	"testing"
	"time"
)

func TestRustHostUpdateLeavesFailedCandidateSealed(t *testing.T) {
	if os.Getenv("POLYMUX_TEST_LAUNCHD") != "1" {
		t.Skip("set POLYMUX_TEST_LAUNCHD=1 for disposable launchd jobs")
	}
	goBin := os.Getenv("POLYMUX_GO_SERVER")
	if goBin == "" {
		t.Fatal("set POLYMUX_GO_SERVER to a build-stamped Go incumbent")
	}
	rust, worker := reactionBinaries(t)
	home := absoluteOctetPath(t, t.TempDir())
	data, agents, logs := filepath.Join(home, "data"), filepath.Join(home, "agents"), filepath.Join(home, "logs")
	seedServeAgent(t, data)
	for _, dir := range []string{agents, logs} {
		if err := os.Mkdir(dir, 0700); err != nil {
			t.Fatal(err)
		}
	}
	listener, err := net.Listen("tcp4", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	address := listener.Addr().String()
	listener.Close()
	helper := filepath.Join(home, "Polymux Failure.app", "Contents/Helpers/Polymux Server.app/Contents/MacOS/polymux")
	if err := os.MkdirAll(filepath.Dir(helper), 0700); err != nil {
		t.Fatal(err)
	}
	hostCommand(t, "/usr/bin/install", "-m", "0755", absoluteOctetPath(t, goBin), helper)
	label := serveJobLabel("host-failed-update")
	target := "gui/" + strconv.Itoa(os.Getuid()) + "/" + label
	log := filepath.Join(logs, "launchd.log")
	t.Cleanup(func() { removeServeJob(t, target) })
	env := append(os.Environ(),
		"POLYMUX_RUST_HOST_FIXTURE=1", "POLYMUX_HOST_IMPORT_PIG=1",
		"POLYMUX_HOST_LABEL="+label, "POLYMUX_HOST_DIR="+agents, "POLYMUX_DATA_DIR="+data,
		"POLYMUX_LOG_DIR="+logs, "POLYMUX_LISTEN="+address, "POLYMUX_NO_MDNS=1", "POLYMUX_TUNNEL=0",
		"POLYMUX_OCTET_HOST="+absoluteOctetPath(t, worker), "POLYMUX_HOST_OCTET_AGENT=unregistered",
		"POLYMUX_MODEL_URL=http://127.0.0.1:1/v1", "POLYMUX_MODEL="+evalModel,
	)
	run := func(path, action string, extra ...string) ([]byte, error) {
		ctx, cancel := context.WithTimeout(t.Context(), 70*time.Second)
		defer cancel()
		cmd := exec.CommandContext(ctx, path, "host", action)
		cmd.Env = append(append([]string(nil), env...), extra...)
		return cmd.CombinedOutput()
	}
	if out, err := run(helper, "install"); err != nil {
		t.Fatalf("install disposable Go: %v: %s", err, out)
	}
	oldPID, _ := awaitServeJob(t, target, log, 0, 1)
	owner := serveOwner(t, data)
	marker := filepath.Join(data, "maintenance")
	if out, err := run(absoluteOctetPath(t, rust), "update"); err == nil || !strings.Contains(string(out), "embedded server helper") && !strings.Contains(string(out), "same bundled helper") {
		t.Fatalf("unbundled updater was not refused: %v: %s", err, out)
	}
	if _, err := os.Lstat(marker); !os.IsNotExist(err) {
		t.Fatalf("unbundled updater changed Go admission: %v", err)
	}
	staged := helper + ".next"
	hostCommand(t, "/usr/bin/install", "-m", "0755", absoluteOctetPath(t, rust), staged)
	if err := os.Rename(staged, helper); err != nil {
		t.Fatal(err)
	}
	if out, err := run(helper, "update", "POLYMUX_OCTET_HOST=relative-worker"); err == nil ||
		!strings.Contains(string(out), "absolute canonical fixture worker path") {
		t.Fatalf("relative worker was not refused: %v: %s", err, out)
	}
	if _, err := os.Lstat(marker); !os.IsNotExist(err) {
		t.Fatalf("relative worker changed Go admission: %v", err)
	}
	if out, err := run(helper, "update"); err == nil || !strings.Contains(string(out), "leaving it sealed") {
		logBytes, _ := os.ReadFile(log)
		t.Fatalf("failed candidate was not refused at readiness: %v: %s\n%s", err, out, logBytes)
	}
	awaitJobExit(t, oldPID, time.Now().Add(time.Second))
	id, err := os.ReadFile(marker)
	if err != nil || len(id) != 32 || serveOwner(t, data) != owner {
		t.Fatalf("candidate failure did not preserve the sealed store and owner: %v", err)
	}
	logBytes, err := os.ReadFile(log)
	if err != nil || !strings.Contains(string(logBytes), "requires a registered direct agent") {
		t.Fatalf("candidate did not reject the injected startup error: %v: %s", err, logBytes)
	}
	if out, err := run(helper, "update"); err == nil || !strings.Contains(string(out), "refusing automatic replay") {
		t.Fatalf("update retried an armed bootout: %v: %s", err, out)
	}
	for _, action := range []string{"install", "remove"} {
		if out, err := run(helper, action); err == nil || !strings.Contains(string(out), "update intent is pending") {
			t.Fatalf("%s ignored an armed update: %v: %s", action, err, out)
		}
	}
	if got, err := os.ReadFile(marker); err != nil || string(got) != string(id) {
		t.Fatalf("refusal changed the update identity: %v: %q", err, got)
	}
	t.Log("Unbundled update left Go running; embedded update sealed Go and the failed Rust candidate left the marker and owner intact.")
}
