//go:build darwin

package evals

import (
	"bufio"
	"bytes"
	"context"
	"crypto/tls"
	"encoding/json"
	"fmt"
	"io"
	"log/slog"
	"net/http"
	"net/http/httptest"
	"net/url"
	"os"
	"os/exec"
	"path/filepath"
	"reflect"
	"sync/atomic"
	"testing"
	"time"

	"github.com/CarlvinceTan/polymux/apps/server/internal/agentruntime"
	"github.com/CarlvinceTan/polymux/apps/server/internal/device"
	"github.com/CarlvinceTan/polymux/apps/server/internal/server"
	"github.com/CarlvinceTan/polymux/apps/server/internal/store"
)

type swiftSnapshot struct {
	Stage  string
	Cursor int64
	Rows   []struct {
		Seq                int64
		Role, Status, Text string
	}
	RunStatuses []string
	LiveDeltas  int
	CaughtUp    int64
}

func TestRustServerOctetSwift(t *testing.T) {
	binary, worker := reactionBinaries(t)
	probe := os.Getenv("POLYMUX_SWIFT_PROBE")
	if probe == "" {
		t.Skip("set POLYMUX_SWIFT_PROBE to the Swift package's polymux-wire-probe executable")
	}
	probe = absoluteOctetPath(t, probe)
	var profile []byte
	var snapshots [2][2]swiftSnapshot
	for i, implementation := range []string{"go", "rust"} {
		if !t.Run(implementation, func(t *testing.T) {
			dir, db, def := reactionDB(t)
			pairs, err := device.Open(t.Context(), dir, "127.0.0.1")
			if err != nil {
				t.Fatal(err)
			}
			defer pairs.Close()
			code, err := pairs.IssueInvite(t.Context())
			if err != nil {
				t.Fatal(err)
			}
			cert, err := pairs.TLSConfig().GetCertificate(nil)
			if err != nil {
				t.Fatal(err)
			}
			scratch := t.TempDir()
			issuer := filepath.Join(scratch, "issuer.der")
			if err := os.WriteFile(issuer, cert.Certificate[len(cert.Certificate)-1], 0600); err != nil {
				t.Fatal(err)
			}
			first := StartEmulator([]Step{Fixed(nil, TextReply("First Swift reply"))})
			defer first.Close()
			var historyHits atomic.Int32
			start := func(endpoint string) (string, func()) {
				if i == 0 {
					return swiftGoServer(t, dir, endpoint, db, def, pairs, &historyHits)
				}
				return startRustHTTP(t, binary, worker, dir, endpoint, profile, "--octet-https-auth")
			}
			base, stop := start(first.URL)
			defer func() {
				if stop != nil {
					stop()
				}
			}()
			client := launchSwiftProbe(t, probe, scratch)
			defer client.stop()
			client.send(t, map[string]string{
				"url": base, "invite": code, "thread": agentID,
				"scratch": (&url.URL{Scheme: "file", Path: scratch}).String(),
				"issuer":  (&url.URL{Scheme: "file", Path: issuer}).String(),
			})
			snapshots[i][0] = client.next(t, "first")
			if snapshots[i][0].Cursor != 11 || len(snapshots[i][0].Rows) != 2 {
				t.Fatalf("first Swift snapshot: %+v", snapshots[i][0])
			}
			devices, err := pairs.List(t.Context())
			if err != nil || len(devices) != 1 || !devices[0].Paired {
				t.Fatalf("Swift did not enroll one device (%v)", err)
			}
			if err := first.Done(); err != nil {
				t.Fatal(err)
			}
			if i == 0 {
				profile = requestProfile(t, first.Requests()[0])
			}
			stop()
			stop = nil
			second := StartEmulator([]Step{
				Fixed(nil, TextReply("Missed Swift reply")), Fixed(nil, TextReply("Reconnected Swift reply")),
			})
			defer second.Close()
			base, stop = start(second.URL)
			client.send(t, map[string]string{"url": base})
			latest := client.next(t, "restarted")
			snapshots[i][1] = latest
			if latest.CaughtUp != 22 || latest.Cursor != 33 || len(latest.Rows) != 6 || latest.LiveDeltas == 0 {
				t.Fatalf("restart Swift snapshot: %+v", latest)
			}
			client.wait(t)
			if err := second.Done(); err != nil {
				t.Fatal(err)
			}
			var jobs, devicesUsed int
			var id string
			err = db.DB.QueryRow(`SELECT count(*),count(DISTINCT json_extract(input,'$.deviceID')),
				min(json_extract(input,'$.deviceID')) FROM jobs WHERE state='done'`).Scan(&jobs, &devicesUsed, &id)
			if err != nil || jobs != 3 || devicesUsed != 1 || id != devices[0].ID {
				t.Fatalf("Swift sends did not retain the enrolled device across restart: jobs=%d devices=%d (%v)", jobs, devicesUsed, err)
			}
			stop()
			stop = nil
			if hits := historyHits.Load(); i == 0 && hits < 8 {
				t.Fatalf("the SDK did not request history on both connections and page it explicitly: %d requests", hits)
			}
			t.Logf("Swift pairing, live send, reconnect catch-up and another live send: cursors 11 → 22 → 33, six cached messages and three completed runs")
		}) {
			return
		}
	}
	if !reflect.DeepEqual(snapshots[0], snapshots[1]) {
		t.Fatalf("Swift SDK snapshots differ:\nGo   %+v\nRust %+v", snapshots[0], snapshots[1])
	}
}

func swiftGoServer(t *testing.T, dir, endpoint string, db *store.Store, def agentruntime.Definition, pairs *device.Store, historyHits *atomic.Int32) (string, func()) {
	t.Helper()
	api, err := server.New(t.Context(), db, server.Config{
		DataDir: dir, Model: evalModel, Definitions: []agentruntime.Definition{def},
		Factory: newOctetFactory(dir, endpoint, evalModel), Devices: device.New(pairs),
		Log: slog.New(slog.NewTextHandler(io.Discard, nil)),
	})
	if err != nil {
		t.Fatal(err)
	}
	handler := api.Handler()
	web := httptest.NewUnstartedServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path == "/threads/"+agentID+"/tool-runs" {
			historyHits.Add(1)
		}
		handler.ServeHTTP(w, r)
	}))
	web.TLS = pairs.TLSConfig()
	cert, err := web.TLS.GetCertificate(nil)
	if err != nil {
		api.Close()
		t.Fatal(err)
	}
	web.TLS.Certificates = []tls.Certificate{*cert}
	web.StartTLS()
	return web.URL, func() {
		web.CloseClientConnections()
		api.Close()
		web.Close()
	}
}

type swiftProbe struct {
	ctx    context.Context
	cancel context.CancelFunc
	in     *json.Encoder
	out    chan []byte
	result chan error
	stderr *bytes.Buffer
}

func launchSwiftProbe(t *testing.T, binary, scratch string) *swiftProbe {
	t.Helper()
	ctx, cancel := context.WithTimeout(t.Context(), 45*time.Second)
	t.Cleanup(cancel)
	cmd := exec.CommandContext(ctx, binary)
	cmd.Dir = scratch
	in, err := cmd.StdinPipe()
	if err != nil {
		t.Fatal(err)
	}
	out, err := cmd.StdoutPipe()
	if err != nil {
		t.Fatal(err)
	}
	client := &swiftProbe{ctx: ctx, cancel: cancel, in: json.NewEncoder(in), out: make(chan []byte, 2),
		result: make(chan error, 1), stderr: &bytes.Buffer{}}
	cmd.Stderr = client.stderr
	if err := cmd.Start(); err != nil {
		t.Fatal(err)
	}
	go func() {
		scanner := bufio.NewScanner(out)
		for scanner.Scan() {
			select {
			case client.out <- bytes.Clone(scanner.Bytes()):
			case <-ctx.Done():
			}
		}
		client.result <- cmd.Wait()
		close(client.out)
	}()
	return client
}

func (p *swiftProbe) stop() { p.cancel() }

func (p *swiftProbe) send(t *testing.T, value map[string]string) {
	t.Helper()
	if err := p.in.Encode(value); err != nil {
		t.Fatalf("write Swift probe command: %v", err)
	}
}

func (p *swiftProbe) next(t *testing.T, stage string) swiftSnapshot {
	t.Helper()
	select {
	case raw, ok := <-p.out:
		if !ok {
			p.wait(t)
			t.Fatalf("Swift probe exited before %s snapshot", stage)
		}
		var snapshot swiftSnapshot
		if err := json.Unmarshal(raw, &snapshot); err != nil || snapshot.Stage != stage {
			t.Fatalf("invalid Swift %s snapshot: %v", stage, err)
		}
		return snapshot
	case <-p.ctx.Done():
		t.Fatalf("Swift probe timed out before %s snapshot: %v", stage, p.ctx.Err())
		return swiftSnapshot{}
	}
}

func (p *swiftProbe) wait(t *testing.T) {
	t.Helper()
	select {
	case err := <-p.result:
		if err != nil {
			t.Fatal(fmt.Errorf("Swift probe: %w: %s", err, p.stderr.String()))
		}
	case <-p.ctx.Done():
		t.Fatalf("Swift probe did not exit: %v", p.ctx.Err())
	}
}
