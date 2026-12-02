//go:build darwin

package evals

import (
	"context"
	"crypto/sha256"
	"crypto/tls"
	"crypto/x509"
	"database/sql"
	"encoding/pem"
	"fmt"
	"io"
	"log/slog"
	"net"
	"net/http"
	"net/http/httptest"
	"os"
	"os/exec"
	"path/filepath"
	"slices"
	"testing"
	"time"

	"github.com/CarlvinceTan/polymux/apps/server/internal/agentruntime"
	"github.com/CarlvinceTan/polymux/apps/server/internal/contract"
	"github.com/CarlvinceTan/polymux/apps/server/internal/device"
	"github.com/CarlvinceTan/polymux/apps/server/internal/server"
	"github.com/CarlvinceTan/polymux/apps/server/internal/store"
)

func TestRustServerOctetTLSFreshIssuer(t *testing.T) {
	binary, worker := os.Getenv("POLYMUX_RUST_SERVER"), os.Getenv("POLYMUX_OCTET_HOST")
	if binary == "" || worker == "" {
		t.Skip("set POLYMUX_RUST_SERVER and POLYMUX_OCTET_HOST to the experimental binaries")
	}
	ctx, dir := t.Context(), absoluteOctetPath(t, t.TempDir())
	db, err := store.Open(ctx, filepath.Join(dir, "db"))
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	def := agentruntime.Definition{Agent: contract.Agent{ID: agentID, Name: "Polly", Model: evalModel}}
	if err := db.Register(ctx, []contract.Agent{def.Agent}); err != nil {
		t.Fatal(err)
	}
	const provider = "http://127.0.0.1:1/v1" // No chat job is submitted in this test.
	start := func() (string, func()) {
		return startRustHTTP(t, binary, worker, dir, provider, []byte(`{"system_prompt":"","tools":[]}`), "--octet-https-auth")
	}
	base, stop := start()
	defer func() {
		if stop != nil {
			stop()
		}
	}()
	pairFile := filepath.Join(dir, "devices", "pairing.db")
	pairDB := openPairDB(t, pairFile)
	for name, want := range map[string]os.FileMode{
		filepath.Dir(pairFile): 0700, pairFile: 0600, pairFile + "-wal": 0600, pairFile + "-shm": 0600,
	} {
		info, err := os.Stat(name)
		if err != nil || info.Mode().Perm() != want {
			t.Fatalf("unexpected permissions for %s: %v (%v)", filepath.Base(name), info, err)
		}
	}
	var caPEM []byte
	if err := pairDB.QueryRowContext(ctx, "SELECT certificate FROM identity WHERE id=1").Scan(&caPEM); err != nil {
		t.Fatal(err)
	}
	block, _ := pem.Decode(caPEM)
	if block == nil || block.Type != "CERTIFICATE" {
		t.Fatal("issuer is not a PEM certificate")
	}
	root, err := x509.ParseCertificate(block.Bytes)
	if err != nil {
		t.Fatal(err)
	}
	if !root.IsCA || !root.MaxPathLenZero || root.PublicKeyAlgorithm != x509.ECDSA ||
		root.KeyUsage != x509.KeyUsageCertSign|x509.KeyUsageDigitalSignature ||
		len(root.IPAddresses) != 1 || !root.IPAddresses[0].Equal(net.IPv4(127, 0, 0, 1)) ||
		root.CheckSignatureFrom(root) != nil {
		t.Fatal("Rust issuer does not match the Go CA profile for a loopback IP")
	}
	roots := x509.NewCertPool()
	roots.AddCert(root)
	transport := &http.Transport{TLSClientConfig: &tls.Config{RootCAs: roots, MinVersion: tls.VersionTLS13}}
	defer transport.CloseIdleConnections()
	client := &http.Client{Transport: transport, Timeout: 5 * time.Second}

	// Seed just the invite, without letting Go create or migrate the Rust database first.
	code, token := device.NewToken(), device.NewToken()
	_, err = pairDB.ExecContext(ctx, "INSERT INTO invitations(hash,expires,name) VALUES(?,?,?)",
		fmt.Sprintf("%x", sha256.Sum256([]byte(code))), time.Now().Add(time.Minute).Unix(), "Rust-born pairing")
	if err != nil {
		t.Fatal(err)
	}
	checkPair(t, client, base, fmt.Sprintf(`{"code":%q,"token":%q}`, code, token), "", "polymux-kit", 204, "", "")
	leaf := pinnedLeaf(t, client, base, token, root)
	version, rustSchema := pairSchema(t, pairDB)
	stop()
	stop = nil
	base, stop = start()
	restarted := pinnedLeaf(t, client, base, token, root)
	if slices.Equal(leaf.RawSubjectPublicKeyInfo, restarted.RawSubjectPublicKeyInfo) {
		t.Fatal("restarted Rust did not mint a new leaf")
	}
	stop()
	stop = nil

	goDir := t.TempDir()
	reference, err := device.Open(ctx, goDir, "127.0.0.1")
	if err != nil {
		t.Fatal(err)
	}
	defer reference.Close()
	_, goSchema := pairSchema(t, openPairDB(t, filepath.Join(goDir, "devices", "pairing.db")))
	if !slices.Equal(rustSchema, goSchema) {
		t.Fatalf("fresh pairing schema differs:\nRust %q\nGo %q", rustSchema, goSchema)
	}
	func() {
		pairs, err := device.Open(ctx, dir, "127.0.0.1")
		if err != nil {
			t.Fatal(err)
		}
		defer pairs.Close()
		after, _ := pairSchema(t, pairDB)
		if after != version {
			t.Fatalf("Go migrated the Rust database: schema version %d → %d", version, after)
		}
		pair, err := pairs.Authenticate(ctx, token)
		if err != nil || !pair.Paired || pair.Name != "Rust-born pairing" {
			t.Fatalf("Go did not recognize the enrolled device: %+v (%v)", pair, err)
		}
		api, err := server.New(ctx, db, server.Config{
			DataDir: dir, Definitions: []agentruntime.Definition{def}, Model: evalModel,
			Factory: newOctetFactory(dir, provider, evalModel), Devices: device.New(pairs),
			Log: slog.New(slog.NewTextHandler(io.Discard, nil)),
		})
		if err != nil {
			t.Fatal(err)
		}
		defer api.Close()
		web := httptest.NewUnstartedServer(api.Handler())
		web.TLS = pairs.TLSConfig()
		cert, err := web.TLS.GetCertificate(nil)
		if err != nil {
			t.Fatal(err)
		}
		web.TLS.Certificates = []tls.Certificate{*cert}
		web.StartTLS()
		defer web.Close()
		pinnedLeaf(t, client, web.URL, token, root)
	}()
	t.Log("Fresh Rust database matched Go schema; one issuer pin and Rust-enrolled device worked on Rust, restarted Rust, and Go")
	corruptDER := slices.Clone(root.Raw)
	corruptDER[len(corruptDER)-1] ^= 1
	corrupt, err := x509.ParseCertificate(corruptDER)
	if err != nil || !slices.Equal(corrupt.RawTBSCertificate, root.RawTBSCertificate) || corrupt.CheckSignatureFrom(corrupt) == nil {
		t.Fatal("fixture must change only the issuer signature")
	}
	corruptPEM := pem.EncodeToMemory(&pem.Block{Type: "CERTIFICATE", Bytes: corruptDER})
	if _, err := pairDB.ExecContext(ctx, "UPDATE identity SET certificate=? WHERE id=1", corruptPEM); err != nil {
		t.Fatal(err)
	}
	checkIssuerStartupRefused(t, binary, worker, dir, provider)
	var retained []byte
	if err := pairDB.QueryRowContext(ctx, "SELECT certificate FROM identity WHERE id=1").Scan(&retained); err != nil ||
		!slices.Equal(retained, corruptPEM) {
		t.Fatalf("failed start modified the corrupted issuer: %v", err)
	}
	t.Log("Changing only the stored issuer signature caused Rust startup to fail without replacing it")
	if _, err := pairDB.ExecContext(ctx, "DELETE FROM identity"); err != nil {
		t.Fatal(err)
	}
	checkIssuerStartupRefused(t, binary, worker, dir, provider)
	var count int
	if err := pairDB.QueryRowContext(ctx, "SELECT count(*) FROM identity").Scan(&count); err != nil || count != 0 {
		t.Fatalf("failed start replaced the missing issuer: rows=%d (%v)", count, err)
	}
	t.Log("Deleting the identity from a populated pairing database caused Rust startup to fail without replacing it")
}

func checkIssuerStartupRefused(t *testing.T, binary, worker, dir, provider string) {
	t.Helper()
	ctx, cancel := context.WithTimeout(t.Context(), 5*time.Second)
	defer cancel()
	cmd := exec.CommandContext(ctx, binary, "--fixture", filepath.Join(dir, "db"), agentID,
		"--octet-https-auth", worker, provider, evalModel)
	output, err := cmd.Output()
	if _, exited := err.(*exec.ExitError); !exited || ctx.Err() != nil || len(output) != 0 {
		t.Fatalf("Rust did not refuse startup with an invalid identity: %v", err)
	}
}

func openPairDB(t *testing.T, file string) *sql.DB {
	t.Helper()
	db, err := sql.Open("sqlite3", "file:"+file+"?mode=rw&_busy_timeout=5000")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = db.Close() })
	if err := db.PingContext(t.Context()); err != nil {
		t.Fatal(err)
	}
	return db
}

func pairSchema(t *testing.T, db *sql.DB) (int, []string) {
	t.Helper()
	ctx := t.Context()
	var version int
	if err := db.QueryRowContext(ctx, "PRAGMA schema_version").Scan(&version); err != nil {
		t.Fatal(err)
	}
	rows, err := db.QueryContext(ctx, `
		SELECT json_array('object', type, name, tbl_name) AS shape FROM sqlite_schema WHERE name NOT LIKE 'sqlite_%'
		UNION ALL
		SELECT json_array('column', s.name,p.cid,p.name,p.type,p."notnull",p.dflt_value,p.pk)
		FROM sqlite_schema s JOIN pragma_table_info(s.name) p WHERE s.type='table'
		UNION ALL
		SELECT json_array('index',s.name,i.name,i."unique",i.origin,i.partial,p.seqno,p.cid,p.name)
		FROM sqlite_schema s JOIN pragma_index_list(s.name) i JOIN pragma_index_info(i.name) p WHERE s.type='table'
		ORDER BY shape`)
	if err != nil {
		t.Fatal(err)
	}
	defer rows.Close()
	var shape []string
	for rows.Next() {
		var entry string
		if err := rows.Scan(&entry); err != nil {
			t.Fatal(err)
		}
		shape = append(shape, entry)
	}
	if err := rows.Err(); err != nil {
		t.Fatal(err)
	}
	return version, shape
}
