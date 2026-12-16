//go:build polymux_test_gateway

package runtime

import (
	"net/url"
	"os"
	"strings"

	"github.com/MichaelKinsy/PiG/ai"
)

// Test builds only: POLYMUX_TEST_PROVIDER_URL names a literal loopback HTTP origin (the Rust server's debug builds read
// the same variable the same way) that stands in for the Radius gateway, so a Go-vs-Rust eval can serve its pi-messages
// requests. Other providers keep their own endpoints.
func init() {
	raw := os.Getenv("POLYMUX_TEST_PROVIDER_URL")
	parsed, err := url.Parse(raw)
	if raw == "" || err != nil || parsed.Scheme != "http" || parsed.Hostname() != "127.0.0.1" || parsed.Port() == "" || parsed.Path != "" && parsed.Path != "/" || parsed.RawQuery != "" {
		return
	}
	origin := strings.TrimRight(raw, "/")
	testGateway = func(model *ai.Model) {
		if model.ProviderMeta.API == ai.APIPiMessages {
			model.ProviderMeta.BaseURL = origin + "/v1"
		}
	}
}
