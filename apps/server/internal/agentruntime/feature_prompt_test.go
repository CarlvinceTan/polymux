package agentruntime

import (
	"strings"
	"testing"

	"github.com/CarlvinceTan/polymux/apps/server/internal/chatstyle"
	"github.com/CarlvinceTan/polymux/apps/server/internal/contract"
	"github.com/CarlvinceTan/polymux/apps/server/internal/skills"
)

func TestWorkspaceWithoutCheckout(t *testing.T) {
	prompt, err := buildPrompt(Definition{Workspace: t.TempDir(), Ephemeral: true}, nil, false, nil)
	if err != nil {
		t.Fatal(err)
	}
	for _, claim := range []string{"detached conversation checkout", "This conversation's checkout"} {
		if strings.Contains(prompt, claim) {
			t.Errorf("prompt claims an unprepared workspace: %q", claim)
		}
	}
}

func TestPromptLayers(t *testing.T) {
	for _, test := range []struct {
		name, instructions, last string
	}{{"default", "", DefaultPrompt}, {"custom", "Reply only in French.", "Reply only in French."}} {
		t.Run(test.name, func(t *testing.T) {
			prompt, err := buildPrompt(Definition{Agent: contract.Agent{ID: "a", Name: "A"}, Prompt: test.instructions}, nil, false, nil)
			if err != nil {
				t.Fatal(err)
			}
			library, system := strings.Index(prompt, "Agent policy"), strings.Index(prompt, "Polymux policy")
			if library != 0 || system < library || !strings.HasSuffix(prompt, test.last) {
				t.Fatalf("layers out of order: library %d, system %d", library, system)
			}
			if test.instructions != "" && strings.Contains(prompt, "How you talk") {
				t.Fatal("custom instructions should replace the default ones")
			}
			if !strings.Contains(prompt, "Keep your plumbing out") {
				t.Fatal("custom instructions must not remove the system layer")
			}
		})
	}
}

func TestStoredInstructions(t *testing.T) {
	if got := CustomPrompt("\n" + DefaultPrompt + " "); got != "" {
		t.Fatalf("the unedited default was stored: %q", got)
	}
	if got := CustomPrompt(DefaultPrompt + " Be blunt."); got == "" {
		t.Fatal("an edited default was dropped")
	}
	if got := StartPrompt("Run releases."); !strings.HasPrefix(got, DefaultBehavior) || !strings.Contains(got, "Run releases.") || !strings.HasSuffix(got, DefaultVoice) {
		t.Fatalf("new bot instructions lost a part: %q", got)
	}
	if got := StartPrompt(" "); got != "" {
		t.Fatalf("a blank start was stored: %q", got)
	}
}

func TestCardsComeWithTheTool(t *testing.T) {
	installed := []skills.Skill{{Name: "polymux", Description: "About Polymux", Path: "/s/polymux/SKILL.md"}, {Name: skills.CardsName, Path: "/s/html-cards/REFERENCE.md"}}
	for _, test := range []struct {
		name          string
		tools         []string
		path, inlined bool
	}{{"read", []string{"show_html", "read"}, true, false}, {"no read", []string{"show_html"}, false, true}, {"no tool", []string{"read"}, false, false}} {
		t.Run(test.name, func(t *testing.T) {
			prompt, err := buildPrompt(Definition{Agent: contract.Agent{ID: "a"}}, test.tools, false, installed)
			if err != nil {
				t.Fatal(err)
			}
			if strings.Contains(prompt, `<skill name="html-cards"`) {
				t.Fatal("the card reference was listed as a skill")
			}
			// With read the reference loads by path; without it, it's inline, since cards are too frequent for a load each.
			if strings.Contains(prompt, "/s/html-cards/REFERENCE.md") != test.path || strings.Contains(prompt, "polymuxSend") != test.inlined {
				t.Fatalf("card reference delivered wrongly: %q", prompt[:200])
			}
		})
	}
}

func TestVoiceOnlyInDirectChat(t *testing.T) {
	ack := "your only voice"
	tools := []string{"send_to_user"}
	for _, test := range []struct {
		name  string
		scope string
		want  bool
	}{{"direct", "", true}, {"group", "group-1", false}, {"peer", "peer-1", false}, {"child", "child-1", false}, {"voice", "voice-1", false}} {
		t.Run(test.name, func(t *testing.T) {
			prompt, err := buildPrompt(Definition{Agent: contract.Agent{ID: "a"}, Scope: test.scope}, tools, false, nil)
			if err != nil {
				t.Fatal(err)
			}
			if strings.Contains(prompt, ack) != test.want {
				t.Fatalf("voice guidance present = %v, want %v", !test.want, test.want)
			}
		})
	}
}

func TestWorkerPrompt(t *testing.T) {
	d := Definition{Worker: true, Prompt: "Be Linus.", Agent: contract.Agent{Role: "Maintainer"}}
	got := d.SystemPrompt()
	if strings.Contains(got, DefaultVoice) || !strings.Contains(got, "Maintainer") || !strings.Contains(got, "Be Linus.") {
		t.Fatalf("worker prompt lost the role or the bot's own instructions, or kept the chat voice: %q", got)
	}
	if blank := (Definition{Worker: true}).SystemPrompt(); blank != WorkerPrompt("") || strings.Contains(blank, "How you talk") {
		t.Fatalf("a blank bot should give the plain worker text: %q", blank)
	}
}

func TestPromptRulesOnce(t *testing.T) {
	chat, err := buildPrompt(Definition{Agent: contract.Agent{ID: "a", Name: "A"}}, nil, false, nil)
	if err != nil {
		t.Fatal(err)
	}
	worker, err := buildPrompt(Definition{Worker: true, Agent: contract.Agent{ID: "a", Name: "A"}}, nil, false, nil)
	if err != nil {
		t.Fatal(err)
	}
	for _, rule := range []string{DefaultBehavior, DefaultVoice} {
		if strings.Count(chat, rule) != 1 {
			t.Fatalf("the combined agent rules should appear once in a chat prompt, got %d", strings.Count(chat, rule))
		}
		if strings.Contains(worker, rule) {
			t.Fatal("a delegated task should not carry the chat agent rules")
		}
	}
	if strings.Count(worker, WorkerPrompt("")) != 1 || strings.Contains(chat, "delegated task for the user's bot") {
		t.Fatal("worker rules belong to delegated tasks only, once")
	}
}

func TestVoiceExamples(t *testing.T) {
	// Right-hand examples must follow the voice: no assistant tells, and none restates the request.
	for _, line := range strings.Split(DefaultVoice, "\n") {
		_, rest, ok := strings.Cut(line, "User: ")
		if !ok {
			continue
		}
		request, answers, found := strings.Cut(rest, " Wrong: ")
		_, right, rightFound := strings.Cut(answers, "Right: ")
		if !found || !rightFound {
			t.Fatalf("malformed example: %s", line)
		}
		request = strings.TrimRight(request, ".?")
		if label, _ := chatstyle.Tell(right); label != "" {
			t.Errorf("example for %q has %s: %s", request, label, right)
		}
		for _, answer := range strings.Split(right, `" then "`) {
			answer = strings.Trim(answer, `" `)
			if strings.Contains(strings.ToLower(answer), strings.ToLower(strings.TrimSpace(request))) {
				t.Errorf("example answer repeats the request %q: %s", request, answer)
			}
		}
	}
	if !strings.Contains(DefaultVoice, "Don't echo or paraphrase the request") {
		t.Fatal("the voice should forbid parroting the request")
	}
}
