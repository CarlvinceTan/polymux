//go:build unix

package evals

import (
	"database/sql"
	"encoding/json"
	"fmt"
	"io"
	"net"
	"net/http"
	"os"
	"path/filepath"
	"sort"
	"strconv"
	"strings"
	"testing"
	"time"

	"github.com/CarlvinceTan/polymux/apps/server/internal/agentruntime"
	"github.com/CarlvinceTan/polymux/apps/server/internal/contract"
	"github.com/CarlvinceTan/polymux/apps/server/internal/secrets"
	"github.com/CarlvinceTan/polymux/apps/server/internal/store"
)

// TestRustServeMover compares a live move and a live merge between two loopback
// servers: the copy the destination receives, and the tables, attachment files
// and credentials it ends up with. Both sides run as a supervised service so a
// target passes the move blockers.
func TestRustServeMover(t *testing.T) {
	goBin, rustBin, worker := os.Getenv("POLYMUX_GO_SERVER"), os.Getenv("POLYMUX_RUST_SERVER"), os.Getenv("POLYMUX_OCTET_HOST")
	if goBin == "" || rustBin == "" || worker == "" {
		t.Skip("set POLYMUX_GO_SERVER, POLYMUX_RUST_SERVER, and POLYMUX_OCTET_HOST")
	}
	var mergeReference, moveReference []string
	for _, bin := range []serveBinary{
		{file: absoluteOctetPath(t, goBin), runtime: "PiG", flags: []string{"--device-listen", "127.0.0.1:0", "--public-listen", "127.0.0.1:0"}},
		{file: absoluteOctetPath(t, rustBin), runtime: "Octet", flags: []string{"--octet-worker", absoluteOctetPath(t, worker), "--device-listen", "127.0.0.1:0", "--public-listen", "127.0.0.1:0"}},
	} {
		if !t.Run(bin.runtime, func(t *testing.T) {
			bin.env = append(bin.env, "POLYMUX_MODEL_URL=http://127.0.0.1:1", "POLYMUX_MODEL="+evalModel, "POLYMUX_MODEL_KEY="+evalKey, "INVOCATION_ID=move-eval")
			merged := runLiveMerge(t, bin)
			moved := runLiveMove(t, bin)
			if mergeReference == nil {
				mergeReference, moveReference = merged, moved
				return
			}
			compareMoverLines(t, "merge", mergeReference, merged)
			compareMoverLines(t, "move", moveReference, moved)
			t.Logf("merge matched on %d lines, move on %d", len(merged), len(moved))
		}) {
			return
		}
	}
}

// runLiveMerge moves one server into another. The destination absorbs the copy,
// stops, and is started again on the merged data.
func runLiveMerge(t *testing.T, bin serveBinary) []string {
	t.Helper()
	home := absoluteOctetPath(t, t.TempDir())
	data := filepath.Join(home, "data")
	seedMoverServer(t, data, "mvsrc", "Mover")
	seedMoverChat(t, data, "mvsrc", 2)
	source := startMover(t, bin, home, data, "mvsrc")

	homeB := absoluteOctetPath(t, t.TempDir())
	dataB := filepath.Join(homeB, "data")
	// The destination runs a bot of the same name, so the merge has to keep both.
	seedMoverServer(t, dataB, "mvdst", "Mover")
	target := startMover(t, bin, homeB, dataB, "mvdst")

	client := &http.Client{Timeout: 8 * time.Second}
	defer client.CloseIdleConnections()
	owner := serveOwner(t, data)
	peer := linkMoverPeers(t, client, source.url, owner, target.url, serveOwner(t, dataB))

	moverCall(t, client, "POST", source.url+"/network/move", owner, `{"target":"`+peer+`","merge":true}`, 202)
	state := moverDoc(t, client, source.url, owner)
	if state["moving"] == nil {
		t.Fatal("a merge that just started is not reported as moving")
	}
	if issue, _ := state["moveIssue"].(string); issue != "" {
		t.Fatalf("a merge that just started already reports %q", issue)
	}
	waitMoverExit(t, target, "the destination that merged")
	waitMoverExit(t, source, "the source that merged")

	lines := append([]string{"pending: " + moverPending(t, dataB)}, dumpMoverState(t, dataB, dataB)...)
	lines = append(lines, "credential: "+moverCredential(t, dataB, "mvsrc"))
	// Bots and chats that arrived in the database only reach a running server
	// through a restart, so the destination starts again on the merged data.
	restarted := startMover(t, bin, homeB, dataB, "mvdst")
	moverCall(t, client, "GET", restarted.url+"/health", serveOwner(t, dataB), "", 200)
	restarted.stop(t)
	return lines
}

// runLiveMove moves one server's data to an unused destination, which keeps the
// copy aside until the commit this transfer makes.
func runLiveMove(t *testing.T, bin serveBinary) []string {
	t.Helper()
	home := absoluteOctetPath(t, t.TempDir())
	data := filepath.Join(home, "data")
	seedMoverServer(t, data, "mvsrc", "Mover")
	seedMoverChat(t, data, "mvsrc", 2)
	source := startMover(t, bin, home, data, "mvsrc")

	homeB := absoluteOctetPath(t, t.TempDir())
	dataB := filepath.Join(homeB, "data")
	seedMoverServer(t, dataB, "mvdst", "Mover")
	target := startMover(t, bin, homeB, dataB, "mvdst")
	// A move needs a destination with nothing on it: the bot booting needed is
	// not a chat.
	forgetMoverBots(t, dataB)

	client := &http.Client{Timeout: 8 * time.Second}
	defer client.CloseIdleConnections()
	owner := serveOwner(t, data)
	peer := linkMoverPeers(t, client, source.url, owner, target.url, serveOwner(t, dataB))

	moverCall(t, client, "POST", source.url+"/network/move", owner, `{"target":"`+peer+`"}`, 202)
	incoming := dataB + ".incoming"
	waitMoverReady(t, incoming)
	waitMoverExit(t, source, "the source that moved")

	lines := dumpMoverState(t, incoming, data)
	lines = append(lines, "copy: "+strings.Join(moverFiles(t, incoming), ","))
	return lines
}

func startMover(t *testing.T, bin serveBinary, home, data, agent string) serveProcess {
	t.Helper()
	t.Cleanup(func() {
		if t.Failed() {
			moverLogs(t, home)
		}
	})
	bin.flags = append(append([]string(nil), bin.flags...), "--listen", moverAddr(t))
	// Each server keeps its vault password in a file so none reaches the Keychain.
	bin.env = append(append([]string(nil), bin.env...), "XPC_SERVICE_NAME=", "POLYMUX_VAULT_TEST_KEYS="+filepath.Join(home, "vaultkeys"))
	// The Octet fixture names the bot it runs for; Go reads every definition.
	if bin.runtime == "Octet" {
		bin.flags = append(bin.flags, "--octet-agent", agent)
	}
	return startServe(t, bin, home, data)
}

// moverLogs prints what a server kept in its log directory, so a move that never
// landed says why.
func moverLogs(t *testing.T, home string) {
	t.Helper()
	files, err := filepath.Glob(filepath.Join(home, "logs", "*.log"))
	if err != nil {
		return
	}
	sort.Strings(files)
	for _, file := range files {
		raw, err := os.ReadFile(file)
		if err != nil {
			continue
		}
		lines := strings.Split(strings.TrimSpace(string(raw)), "\n")
		if len(lines) > 20 {
			lines = lines[len(lines)-20:]
		}
		t.Logf("%s:\n%s", file, strings.Join(lines, "\n"))
	}
}

func moverAddr(t *testing.T) string {
	t.Helper()
	listener, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	address := listener.Addr().String()
	listener.Close()
	return address
}

// seedMoverServer registers the bot a server runs for, which the fixture needs
// before it starts; it also seeds that bot's direct chat.
func seedMoverServer(t *testing.T, data, bot, name string) {
	t.Helper()
	if err := os.MkdirAll(data, 0o700); err != nil {
		t.Fatal(err)
	}
	db, err := store.Open(t.Context(), filepath.Join(data, "polymux.db"))
	if err != nil {
		t.Fatal(err)
	}
	agent := contract.Agent{ID: bot, Name: name, Model: evalModel}
	err = db.Register(t.Context(), []contract.Agent{agent})
	_ = db.Close()
	if err != nil {
		t.Fatal(err)
	}
	body, err := json.Marshal([]agentruntime.Definition{{Agent: agent, Tools: []string{}}})
	if err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(data, "agents.json"), body, 0o600); err != nil {
		t.Fatal(err)
	}
}

// forgetMoverBots leaves a data folder with no bot at all, which is what an
// unused server has.
func forgetMoverBots(t *testing.T, data string) {
	t.Helper()
	db, err := sql.Open("sqlite3", filepath.Join(data, "polymux.db")+"?_busy_timeout=5000")
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	for _, statement := range []string{
		`DELETE FROM thread_members`,
		`DELETE FROM messages`,
		`DELETE FROM threads`,
		`DELETE FROM agents`,
	} {
		if _, err := db.Exec(statement); err != nil {
			t.Fatalf("%s: %v", statement, err)
		}
	}
}

// seedMoverChat adds a chat with messages, a file on disk and one credential, all
// with names both runtimes keep as they are.
func seedMoverChat(t *testing.T, data, bot string, messages int) {
	t.Helper()
	db, err := sql.Open("sqlite3", filepath.Join(data, "polymux.db")+"?_busy_timeout=5000")
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	thread := bot + "-chat"
	if _, err := db.Exec(`INSERT INTO threads(id,agent_id,title,last_seq,last_read_seq) VALUES(?,?,?,?,?)`,
		thread, bot, "Moved chat", messages, messages); err != nil {
		t.Fatal(err)
	}
	if _, err := db.Exec(`INSERT INTO thread_members(thread_id,agent_id,position) VALUES(?,?,0)`, thread, bot); err != nil {
		t.Fatal(err)
	}
	for seq := 1; seq <= messages; seq++ {
		id := fmt.Sprintf("%s-m%d", thread, seq)
		message := `{"id":"` + id + `","threadID":"` + thread + `","role":"assistant","status":"done",` +
			`"createdAt":"2026-01-02T03:04:05Z","seq":` + strconv.Itoa(seq) + `,"agentID":"` + bot + `",` +
			`"parts":[{"kind":"text","text":"moved message ` + strconv.Itoa(seq) + `"}]}`
		if _, err := db.Exec(`INSERT INTO messages(id,thread_id,seq,role,status,data) VALUES(?,?,?,'assistant','done',?)`,
			id, thread, seq, message); err != nil {
			t.Fatal(err)
		}
	}
	file := filepath.Join(data, "attachments", "att1")
	if err := os.MkdirAll(filepath.Dir(file), 0o700); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(file, []byte("attached bytes\n"), 0o600); err != nil {
		t.Fatal(err)
	}
	attachment := `{"id":"att1","kind":"document","name":"notes.txt","mimeType":"text/plain","size":15,"url":"/media/att1"}`
	if _, err := db.Exec(`INSERT INTO attachments(id,data,path) VALUES('att1',?,?)`, attachment, file); err != nil {
		t.Fatal(err)
	}
	// A credential only the source's own key can open.
	vault, err := secrets.Open(filepath.Join(data, "credentials"), db)
	if err != nil {
		t.Fatal(err)
	}
	if err := vault.Save(bot, secrets.Credential{
		Name: "apikey", Origin: "https://api.example", Header: "Authorization", Scheme: "Bearer",
		Value: "from-the-source",
	}); err != nil {
		t.Fatal(err)
	}
}

// linkMoverPeers links the source to the destination, the way the app does.
func linkMoverPeers(t *testing.T, client *http.Client, source, owner, target, ownerB string) string {
	t.Helper()
	invite, err := json.Marshal(moverCall(t, client, "GET", target+"/network/invite?role=peer", ownerB, "", 200))
	if err != nil {
		t.Fatal(err)
	}
	linked, ok := moverCall(t, client, "POST", source+"/network/peers", owner, string(invite), 200).(map[string]any)
	if !ok {
		t.Fatal("linking answered no peer record")
	}
	peer, _ := linked["id"].(string)
	if peer == "" {
		t.Fatalf("linking answered no peer id: %v", linked)
	}
	return peer
}

func moverCall(t *testing.T, client *http.Client, method, url, token, body string, want int) any {
	t.Helper()
	request, err := http.NewRequestWithContext(t.Context(), method, url, strings.NewReader(body))
	if err != nil {
		t.Fatal(err)
	}
	if token != "" {
		request.Header.Set("Authorization", "Bearer "+token)
	}
	response, err := client.Do(request)
	if err != nil {
		t.Fatalf("%s %s: %v", method, url, err)
	}
	defer response.Body.Close()
	raw, err := io.ReadAll(response.Body)
	if err != nil {
		t.Fatal(err)
	}
	if response.StatusCode != want {
		t.Fatalf("%s %s: HTTP %d, want %d: %s", method, url, response.StatusCode, want, raw)
	}
	var value any
	if len(raw) > 0 {
		if err := json.Unmarshal(raw, &value); err != nil {
			value = strings.TrimSpace(string(raw))
		}
	}
	return value
}

func moverDoc(t *testing.T, client *http.Client, url, owner string) map[string]any {
	t.Helper()
	doc, ok := moverCall(t, client, "GET", url+"/network", owner, "", 200).(map[string]any)
	if !ok {
		t.Fatal("GET /network answered no document")
	}
	return doc
}

func waitMoverExit(t *testing.T, process serveProcess, label string) {
	t.Helper()
	select {
	case err := <-process.done:
		if err != nil {
			t.Fatalf("%s exited with %v", label, err)
		}
	case <-time.After(2 * time.Minute):
		t.Fatalf("%s did not stop", label)
	}
}

// waitMoverReady waits for a destination to mark the copy it received.
func waitMoverReady(t *testing.T, incoming string) {
	t.Helper()
	deadline := time.Now().Add(2 * time.Minute)
	for time.Now().Before(deadline) {
		if _, err := os.Stat(filepath.Join(incoming, ".ready")); err == nil {
			return
		}
		time.Sleep(100 * time.Millisecond)
	}
	t.Fatal("the destination never took the copy")
}

// dumpMoverState describes the tables a move carries, with the data folder
// itself replaced in stored paths so two runs compare.
func dumpMoverState(t *testing.T, data, folder string) []string {
	t.Helper()
	db, err := sql.Open("sqlite3", filepath.Join(data, "polymux.db")+"?_busy_timeout=5000")
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	out := []string{}
	for _, query := range []struct{ label, sql string }{
		{"agents", `SELECT id,json_extract(data,'$.name') FROM agents ORDER BY id`},
		{"threads", `SELECT id,agent_id,title FROM threads ORDER BY id`},
		{"messages", `SELECT thread_id,count(*) FROM messages GROUP BY thread_id ORDER BY thread_id`},
		{"attachments", `SELECT id,replace(path,?,'{data}') FROM attachments ORDER BY id`},
		{"sections", `SELECT name FROM sections ORDER BY position`},
		{"credentials", `SELECT owner,name FROM credentials ORDER BY owner,name`},
	} {
		args := []any{}
		if strings.Contains(query.sql, "replace(path") {
			args = append(args, folder)
		}
		rows, err := db.Query(query.sql, args...)
		if err != nil {
			t.Fatalf("%s: %v", query.label, err)
		}
		columns, err := rows.Columns()
		if err != nil {
			t.Fatal(err)
		}
		for rows.Next() {
			values := make([]any, len(columns))
			for i := range values {
				values[i] = new(sql.NullString)
			}
			if err := rows.Scan(values...); err != nil {
				t.Fatal(err)
			}
			fields := make([]string, len(values))
			for i, value := range values {
				text := value.(*sql.NullString)
				if !text.Valid {
					fields[i] = "-"
					continue
				}
				fields[i] = text.String
			}
			out = append(out, query.label+": "+strings.Join(fields, "|"))
		}
		if err := rows.Err(); err != nil {
			t.Fatal(err)
		}
		rows.Close()
	}
	return out
}

// moverCredential reads a merged credential back through the destination's own
// key, which is the only way to tell the value survived.
func moverCredential(t *testing.T, data, owner string) string {
	t.Helper()
	db, err := sql.Open("sqlite3", filepath.Join(data, "polymux.db")+"?_busy_timeout=5000")
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	vault, err := secrets.Open(filepath.Join(data, "credentials"), db)
	if err != nil {
		t.Fatal(err)
	}
	credential, err := vault.Get(owner, "apikey")
	if err != nil {
		return "unreadable: " + err.Error()
	}
	return credential.Value
}

// moverPending names what a landing merge must not leave behind.
func moverPending(t *testing.T, data string) string {
	t.Helper()
	found := []string{}
	for _, name := range []string{".incoming", ".ready", "maintenance", "move-issue", ".move-unknown", ".relocated"} {
		if _, err := os.Stat(filepath.Join(data, name)); err == nil {
			found = append(found, name)
		}
	}
	return strings.Join(found, ",")
}

func moverFiles(t *testing.T, root string) []string {
	t.Helper()
	found := []string{}
	err := filepath.WalkDir(root, func(name string, entry os.DirEntry, err error) error {
		if err != nil || entry.IsDir() {
			return err
		}
		// durable.db is Go's durable store, which the Octet server does not keep.
		if entry.Name() == "durable.db" {
			return nil
		}
		relative, err := filepath.Rel(root, name)
		if err != nil {
			return err
		}
		found = append(found, filepath.ToSlash(relative))
		return nil
	})
	if err != nil {
		t.Fatal(err)
	}
	sort.Strings(found)
	return found
}

func compareMoverLines(t *testing.T, label string, reference, found []string) {
	t.Helper()
	for i := range max(len(found), len(reference)) {
		var got, want string
		if i < len(found) {
			got = found[i]
		}
		if i < len(reference) {
			want = reference[i]
		}
		if got != want {
			t.Fatalf("%s line %d differs:\nGo   %s\nRust %s", label, i, want, got)
		}
	}
}
