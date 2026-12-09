//go:build unix

package evals

import (
	"bytes"
	"database/sql"
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"reflect"
	"regexp"
	"sort"
	"strings"
	"sync"
	"testing"
	"time"
)

// deferredEnv is what a scripted deferred-tool call can reach: the running server, its
// database, and the ids of the bots and chats the script made.
type deferredEnv struct {
	t       *testing.T
	home    string
	data    string
	client  *http.Client
	owner   string
	url     string
	db      *sql.DB
	ids     map[string]string
	runtime string

	schemaMu sync.Mutex
	// schemas holds the parameters of every tool a request has declared, by name.
	schemas map[string]json.RawMessage
}

// record remembers the tools a provider request declares.
func (e *deferredEnv) record(req *ChatRequest) {
	var tools []struct {
		Function struct {
			Name       string          `json:"name"`
			Parameters json.RawMessage `json:"parameters"`
		} `json:"function"`
	}
	if len(req.Tools) == 0 || json.Unmarshal(req.Tools, &tools) != nil {
		return
	}
	e.schemaMu.Lock()
	defer e.schemaMu.Unlock()
	if e.schemas == nil {
		e.schemas = map[string]json.RawMessage{}
	}
	for _, tool := range tools {
		e.schemas[tool.Function.Name] = tool.Function.Parameters
	}
}

func (e *deferredEnv) call(method, path, body string, want int) []byte {
	e.t.Helper()
	resp := serveRequest(e.t, e.client, method, e.url+path, e.owner, body, want)
	defer resp.Body.Close()
	page, _ := io.ReadAll(resp.Body)
	return page
}

// learn records the id of the bot with this name, under key.
func (e *deferredEnv) learn(name, key string) {
	e.t.Helper()
	var agents []struct{ ID, Name string }
	if err := json.Unmarshal(e.call("GET", "/agents", "", 200), &agents); err != nil {
		e.t.Fatal(err)
	}
	for _, agent := range agents {
		if agent.Name == name {
			e.ids[key] = agent.ID
			return
		}
	}
	e.ids[key] = ""
}

// ref reads an id the script learned, for a call's arguments.
func ref(key string) func(e *deferredEnv) any {
	return func(e *deferredEnv) any { return e.ids[key] }
}

// with builds a call whose arguments hold ids the script learned: a value that is a func(*deferredEnv) any is resolved when the call runs.
func with(name string, args map[string]any) deferredCall {
	return deferredCall{name: name, args: func(e *deferredEnv) map[string]any {
		out := map[string]any{}
		for key, value := range args {
			out[key] = resolve(e, value)
		}
		return out
	}}
}

func resolve(e *deferredEnv, value any) any {
	switch v := value.(type) {
	case func(e *deferredEnv) any:
		return v(e)
	case []any:
		out := make([]any, len(v))
		for i, item := range v {
			out[i] = resolve(e, item)
		}
		return out
	}
	return value
}

// deferredCall is one scripted tool call; args may read ids the script made.
type deferredCall struct {
	name string
	args func(e *deferredEnv) map[string]any
	// raw, when set, is the arguments text the model sends as it is, valid JSON or not.
	raw *string
}

// malformed calls a tool with the arguments text exactly as given.
func malformed(name, text string) deferredCall {
	return deferredCall{name: name, raw: &text}
}

// callReply is the model's answer that makes one scripted call.
func (c deferredCall) reply(e *deferredEnv, id string) Response {
	if c.raw != nil {
		return Response{Kind: "tool", ToolBatch: []ScriptedTool{{ID: id, Name: c.name, Arguments: *c.raw}}}
	}
	return ToolReply(id, c.name, c.args(e))
}

func plain(name string, args map[string]any) deferredCall {
	return deferredCall{name: name, args: func(*deferredEnv) map[string]any { return args }}
}

// deferredScenario is one turn: a message to a chat whose model answers with the calls in order.
type deferredScenario struct {
	label string
	// chat is "direct" (Orchard's own chat) or "group" (the Garden group, with @Orchard).
	chat    string
	prepare func(e *deferredEnv)
	calls   []deferredCall
	// after reads server state the scenario changed, one line per fact.
	after func(e *deferredEnv) []string
	// quiet skips the snapshot taken once the turn ends, for a scenario whose after reads state that settles on its own clock.
	quiet bool
	// bot, when set, names a new bot that takes this turn in its own chat, so a long script does not outgrow one context.
	bot string
	// build, when set, makes the calls once the turn starts, from what the server has declared by then (env.schemas).
	build func(e *deferredEnv) []deferredCall
	// erases names the bot this scenario deletes: its turn leaves no run behind, so the scenario waits for the bot to go.
	erases string
}

var (
	idPattern   = regexp.MustCompile("[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}|[0-9a-f]{24,64}")
	timePattern = regexp.MustCompile("[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9:.]+(Z|[+-][0-9:]{5})?")
	// randomNames are the names a bot created without one draws from, which differ run to run.
	randomNames = regexp.MustCompile(`\b(Adam|Aidan|Alex|Alice|Alma|Amir|Anika|Arlo|Asher|Avery|Beau|Blake|Cora|Daisy|Dana|Daria|Eden|Elena|Elise|Ella|Ellis|Emil|Emma|Enzo|Erin|Esme|Ezra|Felix|Finn|Flora|Hugo|Iris|Ivan|Jade|Jamie|Jesse|Jude|Julia|Kian|Kira|Lara|Leah|Leon|Levi|Liam|Lila|Luca|Lucy|Luna|Maia|Mara|Maya|Mila|Milo|Mira|Myra|Nash|Nico|Nina|Noah|Nora|Nova|Omar|Opal|Owen|Remi|Remy|Rhea|Riley|Robin|Rosa|Ruby|Ryan|Sage|Sara|Sean|Skye|Tara|Theo|Toby|Vera|Wren|Yara|Zane|Zara|Zora)\b`)
	// indexing_state is the search indexer's progress, which runs on its own clock.
	nextAtPattern   = regexp.MustCompile("next_at=[0-9]+")
	indexingPattern = regexp.MustCompile("indexing_state=[a-z]+")
	blocksPattern   = regexp.MustCompile(`"blocks":\[[^\]]*\]`)
	indexedPattern  = regexp.MustCompile(`"indexingState":"[a-z]+"`)
	loopbackPattern = regexp.MustCompile("127\\.0\\.0\\.1:[0-9]+")
	unixPattern     = regexp.MustCompile("\"(createdAt|updatedAt|at|nextAt|lastRun|ts|time)\":[0-9]{9,}")
)

// normalise hides what differs run to run: ids (the ones the script knows by name keep that name),
// timestamps and the temporary home folder.
func (e *deferredEnv) normalise(text string) string {
	names := make([]string, 0, len(e.ids))
	for name := range e.ids {
		names = append(names, name)
	}
	sort.Strings(names)
	for _, name := range names {
		if e.ids[name] != "" {
			text = strings.ReplaceAll(text, e.ids[name], "<"+name+">")
		}
	}
	text = strings.ReplaceAll(text, e.home, "<home>")
	text = loopbackPattern.ReplaceAllString(text, "<provider>")
	text = blocksPattern.ReplaceAllString(text, `"blocks":[...]`)
	text = strings.ReplaceAll(text, "\n", "\\n")
	text = timePattern.ReplaceAllString(text, "<time>")
	text = randomNames.ReplaceAllString(text, "<random-name>")
	text = nextAtPattern.ReplaceAllString(text, "next_at=<unix>")
	text = indexingPattern.ReplaceAllString(text, "indexing_state=<state>")
	text = indexedPattern.ReplaceAllString(text, `"indexingState":"<state>"`)
	text = unixPattern.ReplaceAllString(text, "\"$1\":<unix>")
	return idPattern.ReplaceAllString(text, "<id>")
}

// snapshot lists the rows the deferred tools write.
func (e *deferredEnv) snapshot(tables ...string) []string {
	var lines []string
	for _, table := range tables {
		rows, err := e.db.Query("SELECT * FROM " + table + " ORDER BY 1,2")
		if err != nil {
			lines = append(lines, table+": "+err.Error())
			continue
		}
		columns, _ := rows.Columns()
		var found []string
		for rows.Next() {
			values := make([]any, len(columns))
			pointers := make([]any, len(columns))
			for i := range values {
				pointers[i] = &values[i]
			}
			if err := rows.Scan(pointers...); err != nil {
				e.t.Fatal(err)
			}
			var cells []string
			for i, value := range values {
				switch v := value.(type) {
				case []byte:
					value = string(v)
				}
				cells = append(cells, fmt.Sprintf("%s=%v", columns[i], value))
			}
			found = append(found, table+": "+e.normalise(strings.Join(cells, " | ")))
		}
		_ = rows.Close()
		sort.Strings(found)
		lines = append(lines, found...)
	}
	return lines
}

// settle waits for every queued job to finish, so a snapshot sees the introductions and follow-ups
// a scenario started.
func (e *deferredEnv) settle() {
	e.t.Helper()
	deadline := time.Now().Add(15 * time.Second)
	for time.Now().Before(deadline) {
		var open int
		if err := e.db.QueryRow("SELECT count(*) FROM jobs WHERE state NOT IN ('done','failed','cancelled','dead')").Scan(&open); err == nil && open == 0 {
			time.Sleep(250 * time.Millisecond)
			if err := e.db.QueryRow("SELECT count(*) FROM jobs WHERE state NOT IN ('done','failed','cancelled','dead')").Scan(&open); err == nil && open == 0 {
				return
			}
		}
		time.Sleep(60 * time.Millisecond)
	}
	e.t.Fatalf("jobs did not settle")
}

// indexed waits for the search indexer to take every finished message that carries an attachment: it extracts
// their text and announces the result on its own one-second clock, so a snapshot taken earlier sees an
// arbitrary part of it.
func (e *deferredEnv) indexed() {
	e.t.Helper()
	deadline := time.Now().Add(20 * time.Second)
	for time.Now().Before(deadline) {
		var open int
		if err := e.db.QueryRow(`SELECT count(*) FROM messages WHERE indexing_state='pending' AND status IN ('done','error') AND data LIKE '%"kind":"attachment"%'`).Scan(&open); err == nil && open == 0 {
			time.Sleep(150 * time.Millisecond)
			if err := e.db.QueryRow(`SELECT count(*) FROM messages WHERE indexing_state='pending' AND status IN ('done','error') AND data LIKE '%"kind":"attachment"%'`).Scan(&open); err == nil && open == 0 {
				return
			}
		}
		time.Sleep(60 * time.Millisecond)
	}
	e.t.Fatalf("attachments were not indexed")
}

// deferredTables are the tables the tools in these scenarios write.
var deferredTables = []string{"agents", "agent_definitions", "deleted_agents", "threads", "thread_members", "messages", "sections", "sidebar_audit", "mcp_servers", "mcp_bindings", "plugins", "plugin_chats", "attachments", "events", "proactivity"}

type deferredOptions struct {
	// env adds to the server's environment, given the provider emulator's URL.
	env func(provider string) []string
	// before runs ahead of the server's start, to seed the data directory (providers, say).
	before func(t *testing.T, e *deferredEnv)
	// emulator lets a test serve more than the chat model (a media provider, say).
	setup func(t *testing.T, e *deferredEnv)
	// tables overrides deferredTables.
	tables []string
	// extra lists more lines to compare after all scenarios.
	extra func(e *deferredEnv) []string
}

// runDeferredScenarios runs scripted deferred-tool turns against Go and Rust and compares what the model saw
// and what the server stored.
func runDeferredScenarios(t *testing.T, scenarios []deferredScenario, options deferredOptions) {
	goBin, rustBin, worker := os.Getenv("POLYMUX_GO_SERVER"), os.Getenv("POLYMUX_RUST_SERVER"), os.Getenv("POLYMUX_OCTET_HOST")
	if goBin == "" || rustBin == "" || worker == "" {
		t.Skip("set POLYMUX_GO_SERVER, POLYMUX_RUST_SERVER, and POLYMUX_OCTET_HOST")
	}
	var reference []string
	for _, bin := range []serveBinary{
		{file: absoluteOctetPath(t, goBin), runtime: "PiG"},
		{file: absoluteOctetPath(t, rustBin), runtime: "Octet", flags: []string{"--octet-worker", absoluteOctetPath(t, worker)}},
	} {
		if !t.Run(bin.runtime, func(t *testing.T) {
			var (
				mu     sync.Mutex
				seen   []string
				intros []string
				env    = &deferredEnv{t: t, ids: map[string]string{}, runtime: bin.runtime}
			)
			note := func(format string, args ...any) {
				mu.Lock()
				defer mu.Unlock()
				seen = append(seen, fmt.Sprintf(format, args...))
			}
			respond := func(req *ChatRequest) Response {
				names := declaredTools(t, req)
				env.record(req)
				if len(names) == 1 {
					mu.Lock()
					intros = append(intros, env.normalise(lastUserText(req)))
					mu.Unlock()
					return TextReply("Hello.")
				}
				text := lastUserText(req)
				id := ""
				if n := len(req.Messages); n > 0 && req.Messages[n-1].Role == "tool" {
					id = req.Messages[n-1].ToolCallID
				}
				mu.Lock()
				current := append([]deferredScenario(nil), scenarios...)
				mu.Unlock()
				for index, scenario := range current {
					prefix := fmt.Sprintf("s%d-", index)
					switch {
					case id == "" && strings.HasSuffix(strings.TrimSpace(text), fmt.Sprintf("Scenario %d.", index)):
						if len(scenario.calls) == 0 {
							return TextReply("NO_RESPONSE")
						}
						return scenario.calls[0].reply(env, prefix+"0")
					case strings.HasPrefix(id, prefix):
						var k int
						_, _ = fmt.Sscanf(strings.TrimPrefix(id, prefix), "%d", &k)
						mu.Lock()
						seen = append(seen, fmt.Sprintf("%s %s result: %s", scenario.label, scenario.calls[k].name, env.normalise(toolContent(req, id))))
						if scenario.calls[k].raw != nil {
							// What the model is told it called with: the history carries the call as the harness stored it.
							seen = append(seen, fmt.Sprintf("%s %s replay: %s", scenario.label, scenario.calls[k].name, env.normalise(replayedCall(req, id))))
						}
						mu.Unlock()
						if k+1 < len(scenario.calls) {
							return scenario.calls[k+1].reply(env, fmt.Sprintf("%s%d", prefix, k+1))
						}
						return TextReply("NO_RESPONSE")
					}
				}
				return TextReply("NO_RESPONSE")
			}
			steps := make([]Step, 4000)
			for i := range steps {
				steps[i] = Step{Response: respond}
			}
			emulator := &Emulator{model: evalModel, key: evalKey, steps: steps}
			provider := httptest.NewServer(http.HandlerFunc(emulator.serve))
			t.Cleanup(provider.Close)
			env.home = absoluteOctetPath(t, t.TempDir())
			env.data = filepath.Join(env.home, "data")
			bin.env = append(bin.env, "POLYMUX_MODEL_URL="+provider.URL+"/v1", "POLYMUX_MODEL="+evalModel, "POLYMUX_MODEL_KEY="+evalKey,
				"POLYMUX_KEYCHAIN_BACKEND=file", "POLYMUX_VAULT_TEST_KEYS="+filepath.Join(env.home, "vaultkeys"))
			if options.env != nil {
				bin.env = append(bin.env, options.env(provider.URL)...)
			}
			if options.before != nil {
				if err := os.MkdirAll(env.data, 0o700); err != nil {
					t.Fatal(err)
				}
				options.before(t, env)
			}
			process := startServe(t, bin, env.home, env.data)
			env.url = process.url
			env.client = &http.Client{Timeout: 8 * time.Second}
			defer env.client.CloseIdleConnections()
			env.owner = serveOwner(t, env.data)
			db, err := sql.Open("sqlite3", filepath.Join(env.data, "polymux.db")+"?mode=ro&_busy_timeout=5000")
			if err != nil {
				t.Fatal(err)
			}
			defer db.Close()
			env.db = db
			create := func(name, body string) {
				var bot struct{ ID string }
				if err := json.Unmarshal(env.call("POST", "/agents", body, 201), &bot); err != nil || bot.ID == "" {
					t.Fatalf("create %s: %v", name, err)
				}
				env.ids[name] = bot.ID
				awaitServeTurn(t, db, "created:"+bot.ID, "completed", "done")
			}
			create("orchard", `{"name":"Orchard","role":"Keeper"}`)
			create("notebook", `{"name":"Notebook"}`)
			var group struct{ ID string }
			if err := json.Unmarshal(env.call("POST", "/threads", fmt.Sprintf(`{"title":"Garden","agentIDs":[%q,%q]}`, env.ids["orchard"], env.ids["notebook"]), 201), &group); err != nil || group.ID == "" {
				t.Fatalf("group: %v", err)
			}
			env.ids["garden"] = group.ID
			if options.setup != nil {
				options.setup(t, env)
			}
			tables := deferredTables
			if options.tables != nil {
				tables = options.tables
			}
			for index, scenario := range scenarios {
				if scenario.prepare != nil {
					scenario.prepare(env)
				}
				if scenario.build != nil {
					calls := scenario.build(env)
					mu.Lock()
					scenarios[index].calls = calls
					mu.Unlock()
					scenario.calls = calls
				}
				thread, text := env.ids["orchard"], fmt.Sprintf("Scenario %d.", index)
				if scenario.bot != "" {
					create(scenario.bot, fmt.Sprintf(`{"name":%q}`, scenario.bot))
					thread = env.ids[scenario.bot]
				}
				if scenario.chat == "group" {
					thread, text = env.ids["garden"], fmt.Sprintf("@Orchard Scenario %d.", index)
				}
				id := fmt.Sprintf("m%d", index)
				env.call("POST", "/threads/"+thread+"/messages", fmt.Sprintf(`{"id":%q,"text":%q}`, id, text), 202)
				if scenario.erases != "" {
					deadline := time.Now().Add(15 * time.Second)
					for time.Now().Before(deadline) && strings.Contains(string(env.call("GET", "/agents", "", 200)), env.ids[scenario.erases]) {
						time.Sleep(60 * time.Millisecond)
					}
				} else {
					awaitServeTurn(t, db, id, "completed", "done")
				}
				env.settle()
				env.indexed()
				note("-- %s", scenario.label)
				if !scenario.quiet {
					mu.Lock()
					seen = append(seen, env.snapshot(tables...)...)
					mu.Unlock()
				}
				if scenario.after != nil {
					for _, line := range scenario.after(env) {
						note("%s: %s", scenario.label, env.normalise(line))
					}
				}
			}
			// The schemas as the model reads them: the order of their members is part of the request.
			env.schemaMu.Lock()
			var wired []string
			for name := range env.schemas {
				wired = append(wired, name)
			}
			sort.Strings(wired)
			for _, name := range wired {
				var compact bytes.Buffer
				if err := json.Compact(&compact, env.schemas[name]); err != nil {
					t.Fatal(err)
				}
				note("wire %s: %s", name, compact.String())
			}
			env.schemaMu.Unlock()
			if options.extra != nil {
				for _, line := range options.extra(env) {
					note("extra: %s", env.normalise(line))
				}
			}
			process.stop(t)
			mu.Lock()
			sort.Strings(intros)
			got := append(append([]string(nil), seen...), intros...)
			mu.Unlock()
			if reference == nil {
				reference = got
				return
			}
			if !reflect.DeepEqual(got, reference) {
				t.Fatalf("Rust =\n%s\n\nGo =\n%s", strings.Join(got, "\n"), strings.Join(reference, "\n"))
			}
			t.Logf("%d lines match", len(got))
		}) {
			return
		}
	}
}

// replayedCall is the assistant tool call the request's history holds for a call ID.
func replayedCall(req *ChatRequest, id string) string {
	for _, message := range req.Messages {
		if message.Role == "assistant" && strings.Contains(string(message.ToolCalls), `"`+id+`"`) {
			return string(message.ToolCalls)
		}
	}
	return "<none>"
}
