package device

import (
	"errors"
	"testing"
	"time"
)

func TestFillDailyLimit(t *testing.T) {
	s, err := Open(t.Context(), t.TempDir(), "localhost")
	if err != nil {
		t.Fatal(err)
	}
	defer s.Close()
	now := time.Unix(1_800_000_000, 0)
	s.clock = func() time.Time { return now }
	if _, err := s.IssueAppToken(t.Context(), "Panes"); err != nil {
		t.Fatal(err)
	}
	pairs, _ := s.List(t.Context())
	id := pairs[0].ID
	if _, err := s.BeginFill(t.Context(), id, "item", "https://example.com", []string{"password"}); !errors.Is(err, ErrNoFill) {
		t.Fatalf("fill without the grant: %v", err)
	}
	if err := s.SetVaultFill(t.Context(), id, true); err != nil {
		t.Fatal(err)
	}
	// Spaced out, the minute limit never trips, but the hundred-and-first request in a day does.
	for n := range FillsPerDay {
		if _, err := s.BeginFill(t.Context(), id, "item", "https://example.com", []string{"password"}); err != nil {
			t.Fatalf("fill %d: %v", n+1, err)
		}
		now = now.Add(7 * time.Minute)
	}
	if _, err := s.BeginFill(t.Context(), id, "item", "https://example.com", []string{"password"}); !errors.Is(err, ErrFillLocked) {
		t.Fatalf("fill past the daily limit: %v", err)
	}
	if p, _ := s.Device(t.Context(), id); !p.FillLocked || len(p.Capabilities) != 0 {
		t.Fatalf("grant still held: %+v", p)
	}
	// A day later the lock still holds until the owner turns the grant on again.
	now = now.Add(48 * time.Hour)
	if _, err := s.BeginFill(t.Context(), id, "item", "https://example.com", []string{"password"}); !errors.Is(err, ErrFillLocked) {
		t.Fatalf("lock lifted on its own: %v", err)
	}
	if err := s.SetVaultFill(t.Context(), id, true); err != nil {
		t.Fatal(err)
	}
	if _, err := s.BeginFill(t.Context(), id, "item", "https://example.com", []string{"password"}); err != nil {
		t.Fatalf("fill after the owner turned it on again: %v", err)
	}
	// A linked server never gets the grant.
	if _, err := s.db.Exec(`INSERT INTO devices(id,name,agent,capabilities,token_hash) VALUES('peer','Peer','local','["peer"]','h')`); err != nil {
		t.Fatal(err)
	}
	if err := s.SetVaultFill(t.Context(), "peer", true); err == nil {
		t.Fatal("a peer got vault fill")
	}
}
