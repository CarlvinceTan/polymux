//go:build unix

package evals

import (
	"os"
	"testing"
)

func TestZZProbeStoppedReply(t *testing.T) {
	goBin := os.Getenv("POLYMUX_GO_SERVER")
	if goBin == "" {
		t.Skip("set POLYMUX_GO_SERVER")
	}
	f := startStopFixture(t, goBin, TextReply(nextStopReply))
	settled := f.stopReply(t, "", nil)
	var raw string
	if err := f.db.QueryRowContext(t.Context(), `SELECT data FROM messages WHERE id=?`, settled.replyID).Scan(&raw); err != nil {
		t.Fatal(err)
	}
	t.Logf("STOPPED REPLY ROW: %s", raw)
	var streaming string
	_ = f.db.QueryRowContext(t.Context(), `SELECT count(*) FROM messages WHERE thread_id=? AND role='assistant'`, agentID).Scan(&streaming)
	t.Logf("assistant rows: %s", streaming)
	f.process.stop(t)
}
