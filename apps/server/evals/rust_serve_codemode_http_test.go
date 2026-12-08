//go:build unix

package evals

import (
	"fmt"
	"os/exec"
	"strconv"
	"strings"
	"testing"
	"time"
)

// startMCPHTTP runs the fixture as an HTTP server and returns its port.
func startMCPHTTP(t *testing.T, python, fixture, logPath string) string {
	t.Helper()
	portFile := logPath + ".port"
	cmd := exec.Command(python, fixture, "http", logPath, portFile)
	if err := cmd.Start(); err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = cmd.Process.Kill(); _ = cmd.Wait() })
	for end := time.Now().Add(10 * time.Second); time.Now().Before(end); time.Sleep(25 * time.Millisecond) {
		if data := codemodeLines(portFile); strings.TrimSpace(data) != "" {
			if _, err := strconv.Atoi(strings.TrimSpace(data)); err == nil {
				return strings.TrimSpace(data)
			}
		}
	}
	t.Fatal("the HTTP fixture never listened")
	return ""
}

func httpCases() []codemodeCase {
	return []codemodeCase{
		{"echo", "return await tools.docs__echo({text: 'hi'});"},
		{"parallel", "const r = await Promise.all([1, 2, 3].map(n => tools.docs__echo({text: 'p' + n}))); return r.map(x => x.content[0].text);"},
		{"fail", "return JSON.stringify(await tools.docs__fail({why: 'because'}));"},
		{"rpcerror", "try { await tools.docs__rpcerror({}); } catch (e) { return 'caught ' + e.message; }"},
		{"timeout", "// @options: {\"timeout_ms\": 400}\nawait tools.docs__slow({ms: 5000});"},
		{"structured", "return JSON.stringify(await tools.docs__structured({}));"},
		{"image", "const r = await tools.docs__pic({}); for (const c of r.content) { if (c.type === 'image') image(c); else text(c.text); }"},
	}
}

// TestRustServeCodemodeHTTP runs scripts against a Streamable HTTP MCP server answering in JSON, then one answering in
// event streams, and compares what the model sees and what reached the server (its session and its close).
func TestRustServeCodemodeHTTP(t *testing.T) {
	for _, path := range []string{"/mcp", "/sse"} {
		t.Run(strings.TrimPrefix(path, "/"), func(t *testing.T) {
			codemodeRun(t, codemodeConfig{unordered: true, cases: httpCases(), server: func(t *testing.T, python, fixture, logPath string) string {
				port := startMCPHTTP(t, python, fixture, logPath)
				return fmt.Sprintf(`{"name":"docs","url":"http://127.0.0.1:%s%s"}`, port, path)
			}})
		})
	}
}
