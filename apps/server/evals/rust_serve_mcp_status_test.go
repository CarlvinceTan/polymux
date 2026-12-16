//go:build unix

package evals

import (
	"fmt"
	"strings"
	"testing"
)

// TestRustServeMCPStatusEnv probes a stdio MCP server through GET /agents/{id}/mcp/status. The probe starts the server
// with the bot's shell environment (its proxy address, CA file and key agent socket), as a session does, so a server
// that reads them starts the same way under both runtimes. The wrapper records what it was started with.
func TestRustServeMCPStatusEnv(t *testing.T) {
	codemodeScenario(t, func(python, fixture, logPath string) string {
		script := fmt.Sprintf("printf 'start HTTP_PROXY=%%s HTTPS_PROXY=%%s CA=%%s TOKEN=%%s\\n' \"$([ -n \"$HTTP_PROXY\" ] && echo set)\" \"$([ -n \"$HTTPS_PROXY\" ] && echo set)\" \"$([ -n \"$NODE_EXTRA_CA_CERTS\" ] && echo set)\" \"$(printf %%s \"$http_proxy\" | grep -c '^http://polymux:[0-9a-f]*@127.0.0.1:[0-9]*$')\" >> %s; exec %s %s stdio %s", logPath+".env", python, fixture, logPath)
		return fmt.Sprintf(`{"name":"docs","command":"sh","args":["-c",%q]}`, script)
	}, func(h *codemodeHandle) []Step { return nil }, func(h *codemodeHandle) {
		h.record("status: %s", h.call("GET", "/agents/"+h.bot+"/mcp/status", "", 200))
		h.record("env: %s", strings.TrimSpace(codemodeLines(h.logPath+".env")))
	})
}
