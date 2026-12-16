//go:build unix

package evals

import (
	"encoding/json"
	"os"
	"path/filepath"
	"testing"

	"github.com/CarlvinceTan/polymux/apps/server/internal/device"
)

// Helpers the serve families share with the darwin-only reaction fixtures,
// kept here so the Linux serve evals compile.

type octetFrame struct {
	Version   int             `json:"protocol_version"`
	RequestID string          `json:"request_id"`
	RunID     string          `json:"run_id"`
	SessionID string          `json:"session_id"`
	Seq       int             `json:"seq"`
	Type      string          `json:"type"`
	Data      json.RawMessage `json:"data"`
}

type activationStatus struct {
	Instance string
	State    string
	Active   int
	Blocked  int
}

type authSeed struct {
	db                            []byte
	valid, revoked, peer, unknown string
	validID, revokedID, peerID    string
}

func makeAuthSeed(t *testing.T) authSeed {
	t.Helper()
	dir, ctx := t.TempDir(), t.Context()
	pairs, err := device.Open(ctx, dir, "localhost")
	if err != nil {
		t.Fatal(err)
	}
	defer pairs.Close()
	var seed authSeed
	seed.valid, err = pairs.IssueAppToken(ctx, "Fixture app")
	if err != nil {
		t.Fatal(err)
	}
	seed.revoked, err = pairs.IssueAppToken(ctx, "Revoked app")
	if err != nil {
		t.Fatal(err)
	}
	invite, err := pairs.IssueGrant(ctx, device.Grant{Name: "Fixture peer", Role: device.RolePeer})
	if err != nil {
		t.Fatal(err)
	}
	seed.peer, seed.unknown = device.NewToken(), device.NewToken()
	if err := pairs.RedeemInvite(ctx, invite, seed.peer); err != nil {
		t.Fatal(err)
	}
	rows, err := pairs.List(ctx)
	if err != nil {
		t.Fatal(err)
	}
	for _, row := range rows {
		switch row.Name {
		case "Fixture app":
			seed.validID = row.ID
		case "Revoked app":
			seed.revokedID = row.ID
		case "Fixture peer":
			seed.peerID = row.ID
		}
	}
	if seed.validID == "" || seed.revokedID == "" || seed.peerID == "" {
		t.Fatal("missing seeded device")
	}
	if err := pairs.Revoke(ctx, seed.revokedID); err != nil {
		t.Fatal(err)
	}
	if err := pairs.Close(); err != nil {
		t.Fatal(err)
	}
	seed.db, err = os.ReadFile(filepath.Join(dir, "devices", "pairing.db"))
	if err != nil {
		t.Fatal(err)
	}
	return seed
}
