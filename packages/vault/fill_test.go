package vault

import (
	"errors"
	"slices"
	"testing"
)

func TestReleaseOrigins(t *testing.T) {
	s, _, _ := testStore(t)
	item := Item{ID: "site", Kind: "login", Title: "Site", URL: "https://accounts.example.com/signin",
		Fields: map[string]string{"username": "u", "password": "p"}, Codes: []Code{}, Origins: []string{"https://login.example.net"}}
	saved, err := s.Save(t.Context(), item)
	if err != nil {
		t.Fatal(err)
	}
	for origin, want := range map[string]error{
		"https://accounts.example.com":      nil,
		"https://login.example.net":         nil,
		"https://example.com":               ErrOrigin,
		"https://evil.accounts.example.com": ErrOrigin,
		"http://accounts.example.com":       ErrInvalid,
		"https://*.example.com":             ErrInvalid,
	} {
		if _, err := s.Release(t.Context(), "site", origin, []string{"password"}); !errors.Is(err, want) {
			t.Errorf("%s: got %v, want %v", origin, err, want)
		}
	}
	// An edit that leaves origins out keeps them; an empty list clears them.
	saved.Origins = nil
	saved.Fields = map[string]string{}
	edited, err := s.EditWith(t.Context(), saved, nil, nil)
	if err != nil || !slices.Equal(edited.Origins, []string{"https://login.example.net"}) {
		t.Fatalf("origins after edit: %v %v", edited.Origins, err)
	}
	edited.Origins, edited.Fields = []string{}, map[string]string{}
	if _, err := s.EditWith(t.Context(), edited, nil, nil); err != nil {
		t.Fatal(err)
	}
	if _, err := s.Release(t.Context(), "site", "https://login.example.net", []string{"password"}); !errors.Is(err, ErrOrigin) {
		t.Fatalf("cleared origin still fills: %v", err)
	}
	if list, _ := s.List(t.Context()); len(list) != 1 || list[0].Origins == nil {
		t.Fatalf("summary origins: %+v", list)
	}
}
