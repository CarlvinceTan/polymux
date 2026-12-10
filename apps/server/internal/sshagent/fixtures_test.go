package sshagent

import (
	"errors"
	"os"
	"path/filepath"
	"strings"
	"testing"

	"golang.org/x/crypto/ssh"
	"golang.org/x/crypto/ssh/agent"
)

// TestRustKeyFixtures holds Go to the key files the Rust agent's tests parse
// (apps/rust/server/src/sshagent/fixtures): Go loads each one, offers the public key
// ssh-keygen derived, signs with the algorithms Rust signs with, and refuses the flags
// Rust refuses. Locked keys cannot be loaded, as in Rust.
func TestRustKeyFixtures(t *testing.T) {
	isolate(t)
	dir := filepath.Join("..", "..", "..", "rust", "server", "src", "sshagent", "fixtures")
	loadable := []string{
		"ed-openssh", "ed-pkcs8", "rsa-openssh", "rsa-pkcs1", "rsa-pkcs8", "p256-openssh",
		"p256-sec1", "p256-pkcs8", "p384-openssh", "p384-sec1", "p384-pkcs8", "p521-openssh",
		"p521-sec1", "p521-pkcs8",
	}
	for _, name := range loadable {
		t.Run(name, func(t *testing.T) {
			text, err := os.ReadFile(filepath.Join(dir, name))
			if err != nil {
				t.Fatal(err)
			}
			raw, err := ssh.ParseRawPrivateKey(text)
			if err != nil {
				t.Fatal(err)
			}
			signer, err := ssh.NewSignerFromKey(raw)
			if err != nil {
				t.Fatal(err)
			}
			if public, err := os.ReadFile(filepath.Join(dir, name+".pub")); err == nil {
				want, _, _, _, err := ssh.ParseAuthorizedKey(public)
				if err != nil {
					t.Fatal(err)
				}
				if string(want.Marshal()) != string(signer.PublicKey().Marshal()) {
					t.Fatal("public key differs from ssh-keygen's")
				}
			}
			a, err := Start(func(string) []agent.AddedKey {
				return []agent.AddedKey{{PrivateKey: raw, Comment: name}}
			})
			if err != nil {
				t.Fatal(err)
			}
			defer a.Close()
			client := connect(t, a, "assistant")
			data := []byte("data to sign")
			rsa := strings.HasPrefix(name, "rsa")
			flags := map[agent.SignatureFlags]string{0: "", agent.SignatureFlagRsaSha256: "rsa-sha2-256", agent.SignatureFlagRsaSha512: "rsa-sha2-512"}
			for flag, algorithm := range flags {
				signature, err := client.SignWithFlags(signer.PublicKey(), data, flag)
				if flag != 0 && !rsa {
					if err == nil {
						t.Fatalf("flags %d signed with a non-RSA key", flag)
					}
					continue
				}
				if err != nil {
					t.Fatalf("flags %d: %v", flag, err)
				}
				if algorithm != "" && signature.Format != algorithm {
					t.Fatalf("flags %d signed as %s", flag, signature.Format)
				}
				if err := signer.PublicKey().Verify(data, signature); err != nil {
					t.Fatalf("flags %d: %v", flag, err)
				}
			}
			if rsa {
				if _, err := client.SignWithFlags(signer.PublicKey(), data, agent.SignatureFlagRsaSha256|agent.SignatureFlagRsaSha512); err == nil {
					t.Fatal("both RSA flags signed")
				}
			}
		})
	}
	// Go cannot serve DSA keys in either container, so neither can Rust (it skips them).
	for name, want := range map[string]string{
		"dsa-pem": "unsupported key type", "dsa-pkcs8": "unknown", "dsa-openssh": "unhandled key type",
	} {
		text, err := os.ReadFile(filepath.Join(dir, name))
		if err != nil {
			t.Fatal(err)
		}
		_, err = ssh.ParseRawPrivateKey(text)
		var locked *ssh.PassphraseMissingError
		if err == nil || errors.As(err, &locked) || !strings.Contains(err.Error(), want) {
			t.Fatalf("%s: Go did not refuse the DSA key as unsupported (%q): %v", name, want, err)
		}
	}
	for _, name := range []string{"ed-locked", "rsa-locked"} {
		text, err := os.ReadFile(filepath.Join(dir, name))
		if err != nil {
			t.Fatal(err)
		}
		_, err = ssh.ParseRawPrivateKey(text)
		var locked *ssh.PassphraseMissingError
		if !errors.As(err, &locked) {
			t.Fatalf("%s: %v", name, err)
		}
	}
}
