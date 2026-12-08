package server

import "testing"

// The Keychain account names the vault folder by the digest of its cleaned absolute
// path. The Rust server computes the same name (apps/rust/vault/src/keys.rs), so the
// two stay readable by each other; both tests pin this value.
func TestVaultKeychainAccountCleansTheFolder(t *testing.T) {
	const want = "61f97427d95425dfafd2e5b80dbaf785eb07c5d1f8c31ad3d1ecb613ceec46f2/password"
	if got := (hostKeys{Dir: "/a/b/../c/"}).account(); got != want {
		t.Fatalf("account = %s, want %s", got, want)
	}
}
