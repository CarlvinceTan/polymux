package server

import (
	"errors"
	"net/http"
	"slices"

	"github.com/CarlvinceTan/polymux/apps/server/internal/contract"
	"github.com/CarlvinceTan/polymux/apps/server/internal/device"
	"github.com/CarlvinceTan/polymux/packages/vault"
)

// fillVault releases login values to a client the owner has trusted with vault-fill, for one
// exact origin. Every request is checked against the device's limits and audited without values.
func (s *Server) fillVault(w http.ResponseWriter, r *http.Request) {
	if s.config.Devices == nil {
		fail(w, 503, "pair_unavailable", "Device pairing is unavailable.")
		return
	}
	var input contract.VaultFill
	if !decode(w, r, &input) {
		return
	}
	origin, err := vault.StrictOrigin(input.Origin)
	valid := err == nil && len(input.Fields) > 0 && len(input.Fields) <= len(vault.FillFields)
	for n, field := range input.Fields {
		valid = valid && slices.Contains(vault.FillFields, field) && !slices.Contains(input.Fields[:n], field)
	}
	if !valid {
		fail(w, 400, "vault_fill_invalid", "Send an HTTPS origin and fields from username, password and code.")
		return
	}
	self, id := device.Self(r.Context()), r.PathValue("id")
	store := s.config.Devices.Store()
	row, err := store.BeginFill(r.Context(), self, id, origin, input.Fields)
	audit := func(outcome string) {
		s.config.Log.Info("vault fill", "device", self, "item", id, "origin", origin, "fields", input.Fields, "outcome", outcome)
	}
	switch {
	case errors.Is(err, device.ErrFillLocked):
		audit(device.FillLocked)
		status := 403
		if row != 0 {
			status = 429
		}
		fail(w, status, "vault_fill_locked", "Vault fill is locked for this device after too many requests. The server owner must turn it on again.")
		return
	case errors.Is(err, device.ErrNoFill):
		fail(w, 403, "vault_fill_grant", "The server owner hasn’t allowed this device to fill from the vault.")
		return
	case err != nil:
		fail(w, 500, "vault_failed", "Couldn’t complete this vault action.")
		return
	}
	values, err := s.vault.Release(r.Context(), id, origin, input.Fields)
	outcome := device.FillReleased
	if err != nil {
		outcome = device.FillRefused
	}
	if endErr := store.EndFill(r.Context(), row, outcome); endErr != nil && err == nil {
		// Nothing leaves unless its release is on record.
		fail(w, 500, "vault_failed", "Couldn’t complete this vault action.")
		return
	}
	audit(outcome)
	switch {
	case err == nil:
		write(w, 200, values)
	case errors.Is(err, vault.ErrUnbound):
		fail(w, 403, "vault_fill_unbound", "Save a website on this entry before filling it.")
	case errors.Is(err, vault.ErrOrigin):
		fail(w, 403, "vault_fill_origin", "This entry isn’t saved for that website.")
	case errors.Is(err, vault.ErrFillField):
		fail(w, 404, "vault_fill_field", "This entry has no value for a requested field.")
	default:
		vaultError(w, err)
	}
}

// setVaultFill lets the owner turn a device's vault-fill grant on or off.
func (s *Server) setVaultFill(w http.ResponseWriter, r *http.Request) {
	w.Header().Set("Cache-Control", "no-store")
	if !nativeRequest(w, r) {
		return
	}
	if s.noPairing(w) {
		return
	}
	self := device.Self(r.Context())
	if self == "" || self != s.config.Devices.Host(r.Context(), s.config.DataDir) {
		fail(w, 403, "owner_required", "Only the server owner can change vault fill.")
		return
	}
	var input contract.DeviceVaultFill
	if !decode(w, r, &input) {
		return
	}
	if err := s.config.Devices.Store().SetVaultFill(r.Context(), r.PathValue("id"), input.Enabled); err != nil {
		fail(w, 404, "not_found", "That device isn’t paired, or can’t fill from the vault.")
		return
	}
	s.config.Log.Info("vault fill grant", "device", r.PathValue("id"), "enabled", input.Enabled)
	w.WriteHeader(204)
}
