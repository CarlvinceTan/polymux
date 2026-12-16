//go:build unix

package evals

import (
	"encoding/json"
	"fmt"
	"os/exec"
	"path/filepath"
	"regexp"
	"strings"
	"testing"
	"time"
)

// askService is a gate plugin that asks the person about calls whose command or text starts with "ask-", with a
// question shaped by what follows, and answers the second post by the answer it carries. Other kinds of answer let a
// test see how each server reads a reply it did not expect.
const askService = `#!/usr/bin/env python3
# -*- coding: utf-8 -*-
import http.server, json, os, signal, sys

PORT = int(os.environ["POLYMUX_PLUGIN_PORT"])
TOKEN = os.environ["POLYMUX_PLUGIN_TOKEN"]
LOG = os.path.join(os.path.dirname(os.environ["POLYMUX_PLUGIN_SETTINGS"]), "gate.log")

def option(id, label, outcome):
    return {"id": id, "label": label, "outcome": outcome}

YES, NO = option("yes", "Yes", "allow"), option("no", "No", "deny")

def question(kind):
    standard = {"title": "Run " + kind + "?", "detail": "Plugin detail", "options": [YES, NO]}
    shapes = {
        "clip": {"title": "  " + "T" * 300 + "  ", "detail": "  " + "D" * 5000 + "  ", "options": [option(" go ", " Go on ", "allow")]},
        "clipwide": {"title": "é" * 300, "detail": "é" * 3000, "options": [YES]},
        "keepwide": {"title": "é" * 200, "detail": "é" * 2000, "options": [YES]},
        "notitle": {"title": "  ", "options": [YES]},
        "noopts": {"title": "Nothing to pick", "options": []},
        "nullopts": {"title": "Nothing to pick", "options": None},
        "nine": {"title": "Too many", "options": [option("o" + str(n), "Option", "allow") for n in range(9)]},
        "eight": {"title": "Eight", "options": [option("o" + str(n), "Option", "allow" if n == 0 else "deny") for n in range(8)]},
        "badoutcome": {"title": "Odd", "options": [option("a", "A", "maybe")]},
        "emptyoutcome": {"title": "Odd", "options": [option("a", "A", "")]},
        "dup": {"title": "Twice", "options": [YES, option(" yes ", "Again", "deny")]},
        "longid": {"title": "Long id", "options": [option("x" * 65, "A", "allow")]},
        "maxid": {"title": "Max id", "options": [option("x" * 64, "A", "allow")]},
        "longlabel": {"title": "Long label", "options": [option("a", "x" * 129, "allow")]},
        "emptylabel": {"title": "No label", "options": [option("a", " ", "allow")]},
        "emptyid": {"title": "No id", "options": [option(" ", "A", "allow")]},
    }
    return shapes.get(kind, standard)

class Handler(http.server.BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass
    def send(self, status, doc):
        data = doc if isinstance(doc, bytes) else json.dumps(doc).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)
    def do_GET(self):
        if self.headers.get("Authorization") != "Bearer " + TOKEN:
            self.send_response(401)
            self.end_headers()
            return
        self.send(200, {"ok": True})
    def do_POST(self):
        if self.headers.get("Authorization") != "Bearer " + TOKEN:
            self.send_response(401)
            self.end_headers()
            return
        length = int(self.headers.get("Content-Length") or "0")
        body = json.loads(self.rfile.read(length) or "null")
        with open(LOG, "a") as handle:
            handle.write(self.path + " " + json.dumps(body, sort_keys=True) + "\n")
        args = body.get("args") or {}
        key = args.get("command") or args.get("text") or ""
        answer = body.get("answer", "")
        if not key.startswith("ask-"):
            return self.send(200, {"allow": True})
        kind = key[4:]
        if kind == "case":
            return self.send(200, {"Allow": True, "REASON": "ignored"})
        if kind == "wrongtype":
            return self.send(200, {"allow": "yes"})
        if kind == "nulls":
            return self.send(200, b'{"allow":null,"reason":null,"ask":null}')
        if kind == "topnull":
            return self.send(200, b"null")
        if kind == "extra":
            return self.send(200, {"allow": True, "unknown": [1, 2], "ask": None})
        if kind == "asknull":
            if answer:
                return self.send(200, {"allow": True})
            return self.send(200, {"allow": True, "ask": {"title": "Null detail", "detail": None, "options": [YES]}})
        if kind == "askcase":
            if answer:
                return self.send(200, {"allow": True})
            return self.send(200, {"allow": False, "Ask": {"TITLE": "Mixed case", "Options": [{"ID": "yes", "Label": "Yes", "OUTCOME": "allow"}]}})
        if kind == "askwrong":
            return self.send(200, {"ask": {"title": 5, "options": [YES]}})
        if kind == "asklist":
            return self.send(200, {"ask": {"title": "List", "options": {"id": "yes"}}})
        if answer:
            if kind == "again":
                return self.send(200, {"ask": question("again")})
            if answer in ("yes", "go", "o0", "x" * 64):
                return self.send(200, {"allow": True})
            return self.send(200, {"allow": False, "reason": "The person said " + answer + "."})
        self.send(200, {"allow": True, "ask": question(kind)})

server = http.server.HTTPServer(("127.0.0.1", PORT), Handler)
signal.signal(signal.SIGTERM, lambda *_: sys.exit(0))
server.serve_forever()
`

var approvalRun = regexp.MustCompile(`run:[0-9a-f]{64}`)

// TestRustServeGateAsk has a gate plugin ask the person about tool calls, and answers, ignores or stops them: the
// card the chat shows, the second post the plugin gets with the answer, what the model reads, the run's status line,
// the notice and the answer route all have to match the Go server's.
func TestRustServeGateAsk(t *testing.T) {
	if _, err := exec.LookPath("python3"); err != nil {
		t.Skip("python3 is needed for the plugin service")
	}
	marketURL := guardMarketWith(t, askService)
	type scenario struct {
		name   string
		answer string // the option to answer with, or "" to leave the question alone
		code   string // a script the model runs instead of bash
		wrong  bool   // answer with an option that is not offered first
		stop   bool   // stop the run while the question waits
	}
	scenarios := []scenario{
		{name: "allow", answer: "yes", wrong: true},
		{name: "deny", answer: "no"},
		{name: "expire"},
		{name: "stop", stop: true},
		{name: "again", answer: "yes"},
		{name: "clip", answer: "go"},
		{name: "clipwide", answer: "yes"},
		{name: "keepwide", answer: "yes"},
		{name: "notitle"},
		{name: "noopts"},
		{name: "nullopts"},
		{name: "nine"},
		{name: "eight", answer: "o0"},
		{name: "badoutcome"},
		{name: "emptyoutcome"},
		{name: "dup"},
		{name: "longid"},
		{name: "maxid", answer: strings.Repeat("x", 64)},
		{name: "longlabel"},
		{name: "emptylabel"},
		{name: "emptyid"},
		{name: "case"},
		{name: "wrongtype"},
		{name: "nulls"},
		{name: "topnull"},
		{name: "extra"},
		{name: "asknull", answer: "yes"},
		{name: "askcase", answer: "yes"},
		{name: "askwrong"},
		{name: "asklist"},
		{name: "nested", answer: "yes", code: "const out = []; for (const call of [() => tools.docs__echo({text: 'ask-nested'})]) { try { out.push(JSON.stringify(await call())); } catch (e) { out.push('caught ' + e.message); } } return out;"},
		{name: "nesteddeny", answer: "no", code: "try { return JSON.stringify(await tools.docs__echo({text: 'ask-nesteddeny'})); } catch (e) { return 'caught ' + e.message; }"},
	}
	codemodeScenarioWith(t, []string{"POLYMUX_PLUGIN_INDEX=" + marketURL + "/index.json", "POLYMUX_APPROVAL_TIMEOUT_MS=1500"}, func(python, fixture, logPath string) string {
		return fmt.Sprintf(`{"name":"docs","command":%q,"args":[%q,"stdio",%q]}`, python, fixture, logPath)
	}, func(h *codemodeHandle) []Step {
		steps := []Step{}
		for _, s := range scenarios {
			s := s
			id := "c-" + s.name
			args := map[string]any{"command": "ask-" + s.name}
			tool := "bash"
			if s.code != "" {
				tool, args = "codemode", map[string]any{"code": s.code}
			}
			steps = append(steps, Fixed(nil, ToolReply(id, tool, args)))
			if !s.stop {
				steps = append(steps, Fixed(func(req *ChatRequest) error {
					h.record("%s sees: %s", s.name, approvalRun.ReplaceAllString(codemodeText(toolText(toolContent(req, id))), "RUN"))
					return nil
				}, TextReply("Done "+s.name)))
			}
		}
		return steps
	}, func(h *codemodeHandle) {
		if code := h.status("POST", "/plugins", `{"name":"guard"}`); code != 202 {
			h.t.Fatalf("install: HTTP %d", code)
		}
		for end := time.Now().Add(15 * time.Second); ; time.Sleep(50 * time.Millisecond) {
			if h.status("GET", "/plugins/guard/api/ping", "") == 200 {
				break
			}
			if time.Now().After(end) {
				h.t.Fatal("the plugin service never answered")
			}
		}
		h.call("PATCH", "/plugins/guard", fmt.Sprintf(`{"chats":[%q]}`, h.bot), 200)
		answerURL := func(card string) string { return "/threads/" + h.bot + "/messages/" + card + "/approval" }
		route := func(label, card, body string, want int) {
			page := h.call("POST", answerURL(card), body, want)
			h.record("%s: %d %s", label, want, maskedCard(string(page)))
		}
		pending := func() string {
			var id string
			_ = h.db.QueryRow(`SELECT id FROM messages WHERE id LIKE 'approval:%' AND json_extract(data,'$.parts[0].approval.status')='pending'`).Scan(&id)
			return id
		}
		for _, s := range scenarios {
			job := "m-" + s.name
			h.call("POST", "/threads/"+h.bot+"/messages", fmt.Sprintf(`{"id":%q,"text":%q}`, job, "Please "+s.name), 202)
			end := time.Now().Add(12 * time.Second)
			handled := false
			for time.Now().Before(end) {
				var state string
				_ = h.db.QueryRow(`SELECT state FROM jobs WHERE id=?`, job).Scan(&state)
				if state == "done" {
					break
				}
				if card := pending(); card != "" && !handled {
					handled = true
					h.record("%s waits: %s", s.name, maskedCard(cardJSON(h, card)))
					var status, summary string
					for settle := time.Now().Add(2 * time.Second); time.Now().Before(settle); time.Sleep(20 * time.Millisecond) {
						_ = h.db.QueryRow(`SELECT COALESCE(json_extract(data,'$.statusText'),''),COALESCE(json_extract(data,'$.summary'),'') FROM runs WHERE job_id=?`, job).Scan(&status, &summary)
						if status != "" {
							break
						}
					}
					h.record("%s run while waiting: %q %q", s.name, status, summary)
					if s.wrong {
						route("wrong option", card, `{"optionID":"maybe"}`, 400)
						route("empty option", card, `{}`, 400)
					}
					switch {
					case s.stop:
						h.call("POST", "/threads/"+h.bot+"/stop", "", 200)
					case s.answer != "":
						route("answer", card, fmt.Sprintf(`{"optionID":%q}`, s.answer), 200)
					default:
						// Left alone, the question runs out of time.
					}
				}
				time.Sleep(20 * time.Millisecond)
			}
			awaitJob(h.t, h.db, job)
			rows, err := h.db.Query(`SELECT id FROM messages WHERE id LIKE 'approval:%' ORDER BY seq`)
			if err != nil {
				h.t.Fatal(err)
			}
			var cards []string
			for rows.Next() {
				var id string
				_ = rows.Scan(&id)
				cards = append(cards, id)
			}
			rows.Close()
			for _, card := range cards {
				h.record("%s card: %s", s.name, maskedCard(cardJSON(h, card)))
				if s.name == "allow" || s.name == "expire" || s.name == "stop" {
					route("replay "+s.name, card, `{"optionID":"yes"}`, 200)
				}
			}
			var status, summary, state string
			_ = h.db.QueryRow(`SELECT status,COALESCE(json_extract(data,'$.statusText'),''),COALESCE(json_extract(data,'$.summary'),'') FROM runs WHERE job_id=?`, job).Scan(&state, &status, &summary)
			h.record("%s run: %s %q %q", s.name, state, status, summary)
			_, _ = h.db.Exec(`DELETE FROM messages WHERE id LIKE 'approval:%'`)
		}
		route("ghost", "approval:missing", `{"optionID":"yes"}`, 409)
		nrows, err := h.db.Query(`SELECT notice_key,json_extract(data,'$.title'),json_extract(data,'$.body'),json_extract(data,'$.outcome') FROM notices WHERE notice_key LIKE 'approval:%' ORDER BY seq`)
		if err != nil {
			h.t.Fatal(err)
		}
		for nrows.Next() {
			var key, title, body, outcome string
			_ = nrows.Scan(&key, &title, &body, &outcome)
			h.record("notice %s %s %s %s", approvalRun.ReplaceAllString(key, "RUN"), title, body, outcome)
		}
		nrows.Close()
		h.record("gate log:\n%s", approvalRun.ReplaceAllString(strings.ReplaceAll(codemodeLines(filepath.Join(h.home, "data", "plugins", "guard", "data", "gate.log")), h.bot, "AGENT"), "RUN"))
	})
}

func cardJSON(h *codemodeHandle, id string) string {
	var data string
	_ = h.db.QueryRow(`SELECT data FROM messages WHERE id=?`, id).Scan(&data)
	var card struct {
		ID    string          `json:"id"`
		Role  string          `json:"role"`
		Agent string          `json:"agentID"`
		Run   string          `json:"runID"`
		Parts json.RawMessage `json:"parts"`
		Stat  string          `json:"status"`
	}
	_ = json.Unmarshal([]byte(data), &card)
	return fmt.Sprintf("%s %s %s agent=%v run=%v %s", card.ID, card.Role, card.Stat, card.Agent != "", card.Run != "", card.Parts)
}

var cardNoise = regexp.MustCompile(`"createdAt":"[^"]*"|"seq":\d+|[0-9a-f]{32}`)

func maskedCard(text string) string {
	return cardNoise.ReplaceAllString(approvalRun.ReplaceAllString(text, "RUN"), "N")
}
