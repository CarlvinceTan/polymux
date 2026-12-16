package providers

import (
	"os"
	"runtime"
	"testing"
)

// BackendEnv set to "file" keeps every secret in owner-only files and never calls
// the macOS security tool, so tests and disposable servers cannot reach the login
// Keychain. Rust reads the same variable.
const BackendEnv = "POLYMUX_KEYCHAIN_BACKEND"

// SecurityEnv names a stand-in for the security tool. It is honoured only with the
// file backend, where a call to it means a Keychain call slipped past the switch,
// and the stand-in lets a test catch that without touching the real Keychain.
const SecurityEnv = "POLYMUX_SECURITY_BIN"

// FileBackend reports whether secrets stay out of the Keychain: asked for by the
// environment, and always inside a Go test binary.
func FileBackend() bool {
	return os.Getenv(BackendEnv) == "file" || testing.Testing()
}

// UseSecurity reports whether secrets live in the macOS login Keychain.
func UseSecurity() bool {
	return runtime.GOOS == "darwin" && !FileBackend()
}

// SecurityBin is the tool that reads and writes Keychain items.
func SecurityBin() string {
	if p := os.Getenv(SecurityEnv); p != "" && FileBackend() {
		return p
	}
	return "/usr/bin/security"
}
