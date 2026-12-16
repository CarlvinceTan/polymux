//go:build unix

package evals

import (
	"bytes"
	"context"
	"crypto/tls"
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"reflect"
	"regexp"
	"runtime"
	"strings"
	"syscall"
	"testing"
	"time"

	"github.com/CarlvinceTan/polymux/apps/server/internal/link"
)

// TestRustServeBonjour starts each server the way `polymux serve` runs in production,
// with the Bonjour advertisement on and the device listener on all interfaces, and
// reads the advertisement back with dns-sd: the service type, the instance name,
// the port, the TXT records in order, and its removal when the server stops. The
// data directory is disposable, the ports are unused ones and the instance name is
// unique to the run (POLYMUX_BONJOUR_INSTANCE, honoured only with the file keychain
// backend), so nothing here touches a real server or collides with one. The name
// both servers choose without it is the host's name, which the servers' own tests
// check; here it is the advertisement's shape that is compared.
//
//	go test -count=1 -v -tags sqlite_fts5 -run '^TestRustServeBonjour$' .
func TestRustServeBonjour(t *testing.T) {
	goBin, rustBin := os.Getenv("POLYMUX_GO_SERVER"), os.Getenv("POLYMUX_RUST_SERVER")
	if goBin == "" || rustBin == "" {
		t.Skip("set POLYMUX_GO_SERVER and POLYMUX_RUST_SERVER")
	}
	if runtime.GOOS != "darwin" {
		t.Skip("Bonjour is advertised through macOS dns-sd")
	}
	if _, err := os.Stat("/usr/bin/dns-sd"); err != nil {
		t.Skip("dns-sd is missing")
	}
	var reference []string
	for _, bin := range []serveBinary{{file: absoluteOctetPath(t, goBin), runtime: "PiG"}, {file: absoluteOctetPath(t, rustBin), runtime: "Octet"}} {
		if !t.Run(bin.runtime, func(t *testing.T) {
			home := absoluteOctetPath(t, t.TempDir())
			data := filepath.Join(home, "server-data")
			port := freePortPair(t)
			device := port + 2
			if bin.runtime == "PiG" {
				seedServeAgent(t, filepath.Join(home, "seed", "data"))
			}
			ctx, cancel := context.WithCancel(t.Context())
			defer cancel()
			args := []string{"serve", "--listen", fmt.Sprintf("127.0.0.1:%d", port), "--device-listen", fmt.Sprintf("0.0.0.0:%d", device), "--no-tunnel", "--public-listen", "127.0.0.1:0"}
			server := exec.Command(bin.file, args...)
			server.SysProcAttr = &syscall.SysProcAttr{Setpgid: true}
			server.Env = []string{"PATH=" + os.Getenv("PATH"), "HOME=" + home, "POLYMUX_DATA_DIR=" + data, "POLYMUX_LOG_DIR=" + filepath.Join(home, "logs"),
				"POLYMUX_MODEL_URL=http://127.0.0.1:1", "POLYMUX_MODEL=" + evalModel, "POLYMUX_MODEL_KEY=" + evalKey}
			server.Env = append(server.Env, guardEnv()...)
			// A real server on this network may already hold the host's name; a taken name is
			// refused rather than renamed, so the instance is one nobody else uses.
			instance := fmt.Sprintf("polymux-test-%d-%s-%d", os.Getpid(), strings.ToLower(bin.runtime), device)
			server.Env = append(server.Env, "POLYMUX_BONJOUR_INSTANCE="+instance)
			// Files, not pipes: nothing then waits on a descendant that holds a pipe open.
			logFile, err := os.Create(filepath.Join(home, "server.log"))
			if err != nil {
				t.Fatal(err)
			}
			defer logFile.Close()
			server.Stderr = logFile
			logs := fileText{logFile.Name()}
			// The browse starts first, so it sees both the advertisement and its removal.
			browseFile, err := os.Create(filepath.Join(home, "browse.log"))
			if err != nil {
				t.Fatal(err)
			}
			defer browseFile.Close()
			browser := exec.CommandContext(ctx, "/usr/bin/dns-sd", "-B", "_polymux._tcp", "local.")
			browser.Stdout = browseFile
			browse := fileText{browseFile.Name()}
			if err := browser.Start(); err != nil {
				t.Fatal(err)
			}
			defer func() { _ = browser.Process.Kill(); _ = browser.Wait() }()
			if err := server.Start(); err != nil {
				t.Fatal(err)
			}
			exited := make(chan error, 1) // closed once the server is gone
			go func() { exited <- server.Wait(); close(exited) }()
			defer func() {
				select {
				case <-exited:
				default:
					_ = syscall.Kill(-server.Process.Pid, syscall.SIGKILL)
					<-exited
				}
			}()

			// Find the instance advertising our device port.
			var name string
			var records []string
			deadline := time.Now().Add(40 * time.Second)
			resolved := map[string]bool{}
			for name == "" && time.Now().Before(deadline) {
				select {
				case err := <-exited:
					t.Fatalf("server exited early: %v\n%s", err, logs.String())
				case <-time.After(1500 * time.Millisecond):
				}
				for _, found := range regexp.MustCompile(`(?m)^\s*\S+\s+Add\s+\S+\s+\d+\s+local\.\s+_polymux\._tcp\.\s+(.+?)\s*$`).FindAllStringSubmatch(browse.String(), -1) {
					instance := found[1]
					if resolved[instance] {
						continue
					}
					lookup, cancelLookup := context.WithTimeout(ctx, 4*time.Second)
					var out bytes.Buffer
					resolver := exec.CommandContext(lookup, "/usr/bin/dns-sd", "-L", instance, "_polymux._tcp", "local.")
					resolver.Stdout = &out
					_ = resolver.Run()
					cancelLookup()
					reached := regexp.MustCompile(fmt.Sprintf(`can be reached at \S+:%d\b`, device)).MatchString(out.String())
					if reached {
						name = instance
						after := out.String()[strings.Index(out.String(), "can be reached"):]
						if line := strings.SplitN(after, "\n", 3); len(line) > 1 {
							records = strings.Fields(line[1])
						}
						break
					}
					resolved[instance] = true
				}
			}
			if name == "" {
				t.Fatalf("no Bonjour instance advertised port %d\nbrowse:\n%s\nserver:\n%s", device, browse.String(), logs.String())
			}
			if name != instance {
				t.Errorf("instance %q, want %q", name, instance)
			}
			identity, err := link.LoadIdentity(data)
			if err != nil {
				t.Fatal(err)
			}
			want := []string{"k=" + link.Fingerprint(identity.PublicKey), "v=1"}
			if !reflect.DeepEqual(records, want) {
				t.Errorf("TXT records %v, want %v", records, want)
			}
			if len(reference) == 0 {
				reference = []string{strings.Join(records[1:], " "), fmt.Sprint(len(records[0]))}
			} else if got := []string{strings.Join(records[1:], " "), fmt.Sprint(len(records[0]))}; !reflect.DeepEqual(got, reference[:2]) {
				t.Errorf("Rust = %v\nGo = %v", got, reference)
			}

			// The device certificate names the address a paired device dials: for a listener on
			// all interfaces, the LAN address both servers pick the same way.
			conn, err := tls.Dial("tcp", fmt.Sprintf("127.0.0.1:%d", device), &tls.Config{InsecureSkipVerify: true})
			if err != nil {
				t.Fatalf("device TLS: %v\n%s", err, logs.String())
			}
			var sans []string
			for _, ip := range conn.ConnectionState().PeerCertificates[0].IPAddresses {
				sans = append(sans, ip.String())
			}
			conn.Close()
			if len(sans) == 0 {
				t.Errorf("the device certificate names no address")
			}
			if len(reference) == 2 {
				reference = append(reference, strings.Join(sans, ","))
			} else if got := strings.Join(sans, ","); reference[2] != got {
				t.Errorf("device certificate addresses: Rust = %q, Go = %q", got, reference[2])
			}

			// SIGTERM ends the server, and the advertisement goes with it.
			if err := syscall.Kill(-server.Process.Pid, syscall.SIGTERM); err != nil {
				t.Fatal(err)
			}
			select {
			case err := <-exited:
				if err != nil {
					t.Errorf("server did not stop cleanly: %v", err)
				}
			case <-time.After(15 * time.Second):
				t.Fatalf("server did not stop on SIGTERM\n%s", logs.String())
			}
			removed := regexp.MustCompile(`(?m)\bRmv\b.*_polymux\._tcp\.\s+` + regexp.QuoteMeta(name) + `\s*$`)
			for end := time.Now().Add(10 * time.Second); !removed.MatchString(browse.String()); time.Sleep(200 * time.Millisecond) {
				if time.Now().After(end) {
					t.Fatalf("instance %q was not removed after shutdown\nbrowse:\n%s", name, browse.String())
				}
			}
			if out, _ := exec.Command("/usr/bin/pgrep", "-f", fmt.Sprintf("dns-sd -R .* local\\. %d ", device)).Output(); len(out) > 0 {
				t.Errorf("an advertising dns-sd outlived the server: %s", out)
			}
		}) {
			return
		}
	}
}

// fileText reads a log file as it grows.
type fileText struct{ path string }

func (f fileText) String() string {
	data, _ := os.ReadFile(f.path)
	return string(data)
}
