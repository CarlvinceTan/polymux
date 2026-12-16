package server

import (
	"bytes"
	"encoding/json"
	"io"
	"log/slog"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"

	"github.com/CarlvinceTan/polymux/apps/server/internal/contract"
	"github.com/CarlvinceTan/polymux/apps/server/internal/device"
)

func TestVaultFill(t *testing.T) {
	s := settingsAPI(t)
	testVault(t, s)
	var logs bytes.Buffer
	s.config.Log = slog.New(slog.NewTextHandler(&logs, nil))
	pairs, err := device.Open(t.Context(), s.config.DataDir, "localhost")
	if err != nil {
		t.Fatal(err)
	}
	defer pairs.Close()
	owner, err := pairs.Local(t.Context(), s.config.DataDir)
	if err != nil {
		t.Fatal(err)
	}
	client, err := pairs.IssueAppToken(t.Context(), "Panes")
	if err != nil {
		t.Fatal(err)
	}
	clientID := ""
	listed, _ := pairs.List(t.Context())
	for _, p := range listed {
		if p.Name == "Panes" {
			clientID = p.ID
		}
	}
	s.config.Devices = device.New(pairs)
	api := httptest.NewServer(s.Handler())
	defer api.Close()
	call := func(method, path, body, token string, status int, code string) map[string]string {
		t.Helper()
		req, _ := http.NewRequest(method, api.URL+path, strings.NewReader(body))
		req.Header.Set("Authorization", "Bearer "+token)
		response, err := api.Client().Do(req)
		if err != nil {
			t.Fatal(err)
		}
		defer response.Body.Close()
		data, _ := io.ReadAll(response.Body)
		if response.StatusCode != status {
			t.Fatalf("%s %s: got %d, want %d: %s", method, path, response.StatusCode, status, data)
		}
		out := map[string]string{}
		_ = json.Unmarshal(data, &out)
		if code != "" && out["code"] != code {
			t.Fatalf("%s %s: got code %q, want %q", method, path, out["code"], code)
		}
		return out
	}
	item := contract.VaultItem{ID: "google", Kind: "login", Title: "Google", URL: "https://accounts.google.com",
		Fields: map[string]string{"username": "fill-user", "password": "fill-secret", "totp": "JBSWY3DPEHPK3PXP"}, Codes: []contract.VaultCode{}}
	body, _ := json.Marshal(item)
	call("PUT", "/vault/items/google", string(body), owner, 200, "")
	unbound := contract.VaultItem{ID: "nosite", Kind: "login", Title: "No site", Fields: map[string]string{"password": "x"}, Codes: []contract.VaultCode{}}
	body, _ = json.Marshal(unbound)
	call("PUT", "/vault/items/nosite", string(body), owner, 200, "")
	fill := `{"origin":"https://accounts.google.com","fields":["username","password"]}`

	// No grant: refused, and pairing never carries one.
	call("POST", "/vault/items/google/fill", fill, client, 403, "vault_fill_grant")
	if _, err := pairs.IssueGrant(t.Context(), device.Grant{Role: device.GrantVaultFill}); err == nil {
		t.Fatal("an invitation carried the vault-fill grant")
	}
	// Only the owner turns it on.
	call("PUT", "/network/devices/"+clientID+"/vault-fill", `{"enabled":true}`, client, 403, "owner_required")
	call("PUT", "/network/devices/"+clientID+"/vault-fill", `{"enabled":true}`, owner, 204, "")

	got := call("POST", "/vault/items/google/fill", fill, client, 200, "")
	if len(got) != 2 || got["username"] != "fill-user" || got["password"] != "fill-secret" {
		t.Fatalf("fill returned %v", got)
	}
	got = call("POST", "/vault/items/google/fill", `{"origin":"https://accounts.google.com","fields":["code"]}`, client, 200, "")
	if len(got) != 1 || len(got["code"]) != 6 {
		t.Fatalf("code fill returned %v", got)
	}
	got = call("POST", "/vault/items/google/fill", `{"origin":"https://accounts.google.com/","fields":["password"]}`, client, 200, "")
	if len(got) != 1 || got["password"] != "fill-secret" {
		t.Fatalf("password-only fill returned %v", got)
	}
	// Exact origins only: no sibling hosts, no domain matching, no HTTP, no wildcards.
	for _, origin := range []string{"https://google.com", "https://mail.google.com", "https://accounts.google.com:8443"} {
		call("POST", "/vault/items/google/fill", `{"origin":"`+origin+`","fields":["password"]}`, client, 403, "vault_fill_origin")
	}
	for _, origin := range []string{"http://accounts.google.com", "https://*.google.com", "https://accounts.google.com/login", "http://192.168.1.2"} {
		call("POST", "/vault/items/google/fill", `{"origin":"`+origin+`","fields":["password"]}`, client, 400, "vault_fill_invalid")
	}
	call("POST", "/vault/items/google/fill", `{"origin":"https://accounts.google.com","fields":["notes"]}`, client, 400, "vault_fill_invalid")
	call("POST", "/vault/items/nosite/fill", `{"origin":"https://accounts.google.com","fields":["password"]}`, client, 403, "vault_fill_unbound")

	// An extra origin, added through the ordinary PUT, works exactly; an unnormalized one is refused.
	var saved contract.VaultItem
	req, _ := http.NewRequest("GET", api.URL+"/vault/items/google", nil)
	req.Header.Set("Authorization", "Bearer "+owner)
	response, err := api.Client().Do(req)
	if err != nil {
		t.Fatal(err)
	}
	json.NewDecoder(response.Body).Decode(&saved)
	response.Body.Close()
	saved.Origins = []string{"https://*.youtube.com"}
	body, _ = json.Marshal(saved)
	call("PUT", "/vault/items/google", string(body), owner, 400, "vault_invalid")
	saved.Origins = []string{"https://accounts.youtube.com"}
	body, _ = json.Marshal(saved)
	call("PUT", "/vault/items/google", string(body), owner, 200, "")
	got = call("POST", "/vault/items/google/fill", `{"origin":"https://accounts.youtube.com","fields":["username"]}`, client, 200, "")
	if len(got) != 1 || got["username"] != "fill-user" {
		t.Fatalf("extra-origin fill returned %v", got)
	}
	call("POST", "/vault/items/google/fill", `{"origin":"https://www.youtube.com","fields":["username"]}`, client, 403, "vault_fill_origin")
	req, _ = http.NewRequest("GET", api.URL+"/vault/items", nil)
	req.Header.Set("Authorization", "Bearer "+owner)
	response, _ = api.Client().Do(req)
	var summaries []contract.VaultSummary
	json.NewDecoder(response.Body).Decode(&summaries)
	response.Body.Close()
	if len(summaries) != 2 || summaries[0].ID != "google" || len(summaries[0].Origins) != 1 || summaries[0].Origins[0] != "https://accounts.youtube.com" {
		t.Fatalf("summary doesn't show extra origins: %+v", summaries)
	}

	// Every request with the grant is audited, values never.
	fills, err := pairs.Fills(t.Context(), clientID, 100)
	if err != nil {
		t.Fatal(err)
	}
	released := 0
	for _, f := range fills {
		if f.Outcome == device.FillReleased {
			released++
		}
	}
	if released != 4 || fills[len(fills)-1].Item != "google" || fills[len(fills)-1].Origin != "https://accounts.google.com" || strings.Join(fills[len(fills)-1].Fields, ",") != "username,password" {
		t.Fatalf("audit: %d released, oldest %+v", released, fills[len(fills)-1])
	}
	for _, secret := range []string{"fill-user", "fill-secret"} {
		if strings.Contains(logs.String(), secret) {
			t.Fatal("audit log contains a vault value")
		}
	}
	if !strings.Contains(logs.String(), `msg="vault fill"`) || !strings.Contains(logs.String(), "origin=https://accounts.google.com") {
		t.Fatal("fill not in the server log")
	}

	// Past the per-minute limit the grant is removed, not throttled; the owner must turn it on again.
	if len(fills) != 9 {
		t.Fatalf("expected 9 audited requests so far, got %d", len(fills))
	}
	call("POST", "/vault/items/google/fill", fill, client, 200, "")
	call("POST", "/vault/items/google/fill", fill, client, 429, "vault_fill_locked")
	call("POST", "/vault/items/google/fill", fill, client, 403, "vault_fill_locked")
	p, _ := pairs.Device(t.Context(), clientID)
	if !p.FillLocked || len(p.Capabilities) != 0 {
		t.Fatalf("grant not locked: %+v", p)
	}
	call("PUT", "/network/devices/"+clientID+"/vault-fill", `{"enabled":true}`, owner, 204, "")
	call("POST", "/vault/items/google/fill", fill, client, 200, "")
	call("PUT", "/network/devices/"+clientID+"/vault-fill", `{"enabled":false}`, owner, 204, "")
	call("POST", "/vault/items/google/fill", fill, client, 403, "vault_fill_grant")
}
