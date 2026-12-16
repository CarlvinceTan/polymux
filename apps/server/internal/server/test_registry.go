//go:build polymux_test_gateway

package server

import (
	"net/url"
	"os"
	"strings"
)

// Test builds only: POLYMUX_TEST_REGISTRY_URL names a literal loopback HTTP address (the Rust server's debug builds read
// the same variable the same way) that serves the ACP registry, so an eval can change what the registry lists while a
// conversation runs. No production build can move the registry.
func init() {
	raw := os.Getenv("POLYMUX_TEST_REGISTRY_URL")
	parsed, err := url.Parse(raw)
	if raw == "" || err != nil || parsed.Scheme != "http" || parsed.Hostname() != "127.0.0.1" || parsed.Port() == "" || parsed.RawQuery != "" {
		return
	}
	testRegistryURL = strings.TrimRight(raw, "/")
}
