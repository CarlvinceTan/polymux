//go:build unix

package evals

import (
	"bytes"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"os"
	"path/filepath"
	"slices"
	"strings"
	"testing"
	"time"

	"github.com/tobischo/gokeepasslib/v3"
	w "github.com/tobischo/gokeepasslib/v3/wrappers"
)

const formatPassword = "shared-password"

func formatValue(key, value string, protected bool) gokeepasslib.ValueData {
	v := gokeepasslib.ValueData{Key: key, Value: gokeepasslib.V{Content: value}}
	v.Value.Protected = w.NewBoolWrapper(protected)
	return v
}

// formatEntry is a Polymux login entry whose values come in the given order.
func formatEntry(id string, at time.Time, revision string, values ...gokeepasslib.ValueData) gokeepasslib.Entry {
	entry := gokeepasslib.NewEntry()
	raw, _ := hex.DecodeString(id)
	copy(entry.UUID[:], raw)
	entry.Values = append([]gokeepasslib.ValueData{
		formatValue("polymux.kind", "login", false),
		formatValue("polymux.revision", revision, false),
	}, values...)
	stamp := w.TimeWrapper{Time: at.UTC()}
	entry.Times.LastModificationTime = &stamp
	entry.Times.CreationTime = &stamp
	return entry
}

// formatAttach adds a named binary to an entry in db's pool.
func formatAttach(db *gokeepasslib.Database, entry *gokeepasslib.Entry, name, content string) {
	entry.Binaries = append(entry.Binaries, db.AddBinary([]byte(content)).CreateReference(name))
}

// formatFile writes a vault holding entries, with a 4.1 or 4.0 header.
func formatFile(t *testing.T, path string, minor41 bool, build func(db *gokeepasslib.Database) []gokeepasslib.Entry, groups ...gokeepasslib.Group) {
	t.Helper()
	option := gokeepasslib.WithDatabaseKDBXVersion40()
	if minor41 {
		option = gokeepasslib.WithDatabaseKDBXVersion41()
	}
	db := gokeepasslib.NewDatabase(option)
	db.Credentials = gokeepasslib.NewPasswordCredentials(formatPassword)
	if kdf := db.Header.FileHeaders.KdfParameters; kdf != nil {
		kdf.Memory, kdf.Iterations = 1<<20, 1
	}
	root := gokeepasslib.NewGroup()
	root.Name = "Vault"
	root.Entries = build(db)
	root.Groups = groups
	db.Content.Root.Groups = []gokeepasslib.Group{root}
	db.Content.Meta.DatabaseName = "Vault"
	db.Content.Meta.HistoryMaxItems = 10
	if err := db.LockProtectedEntries(); err != nil {
		t.Fatal(err)
	}
	var out bytes.Buffer
	if err := gokeepasslib.NewEncoder(&out).Encode(db); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(path, out.Bytes(), 0o600); err != nil {
		t.Fatal(err)
	}
}

type formatVersion struct {
	Time     string            `json:"time"`
	Values   []string          `json:"values"`
	Binaries map[string]string `json:"binaries"`
}

type formatEntryView struct {
	formatVersion
	Group   string          `json:"group"`
	Quality string          `json:"quality"`
	History []formatVersion `json:"history"`
}

type formatView struct {
	Version string                     `json:"version"`
	Groups  []string                   `json:"groups"`
	Entries map[string]formatEntryView `json:"entries"`
	Deleted []string                   `json:"deleted"`
}

// formatRead opens the vault file Go wrote or Rust wrote and lists what Go sees in it. A time
// no fixture used is the server's own clock, so it reads LOCAL.
func formatRead(t *testing.T, path string, known map[string]string) formatView {
	t.Helper()
	data, err := os.ReadFile(path)
	if err != nil {
		t.Fatal(err)
	}
	db := gokeepasslib.NewDatabase()
	db.Credentials = gokeepasslib.NewPasswordCredentials(formatPassword)
	if err := gokeepasslib.NewDecoder(bytes.NewReader(data)).Decode(db); err != nil {
		t.Fatal(err)
	}
	if err := db.UnlockProtectedEntries(); err != nil {
		t.Fatal(err)
	}
	pool := func(e gokeepasslib.Entry) map[string]string {
		out := map[string]string{}
		for _, ref := range e.Binaries {
			b := db.FindBinary(ref.Value.ID)
			if b == nil {
				out[ref.Name] = "MISSING"
				continue
			}
			content, err := b.GetContentBytes()
			if err != nil {
				out[ref.Name] = "UNREADABLE"
				continue
			}
			sum := sha256.Sum256(content)
			out[ref.Name] = string(content) + "/" + hex.EncodeToString(sum[:4])
		}
		return out
	}
	version := func(e gokeepasslib.Entry) formatVersion {
		stamp := "NONE"
		if e.Times.LastModificationTime != nil {
			stamp = e.Times.LastModificationTime.Time.UTC().Format(time.RFC3339)
			if name, ok := known[stamp]; ok {
				stamp = name
			} else {
				stamp = "LOCAL"
			}
		}
		values := []string{}
		for _, v := range e.Values {
			if strings.HasPrefix(v.Key, "polymux.") && v.Key != "polymux.kind" && v.Key != "polymux.revision" {
				continue
			}
			values = append(values, v.Key+"="+v.Value.Content)
		}
		if strings.HasPrefix(stamp, "LOCAL") && !slices.Contains(values, "zeta=last") {
			// An item the server created has its fields set in Go's map order, which varies
			// between runs. One that came from a file keeps the file's order, compared as is.
			slices.Sort(values)
		}
		return formatVersion{Time: stamp, Values: values, Binaries: pool(e)}
	}
	view := formatView{
		Version: strings.TrimSpace(strings.Join([]string{string(rune('0' + db.Header.Signature.MajorVersion)), ".", string(rune('0' + db.Header.Signature.MinorVersion))}, "")),
		Entries: map[string]formatEntryView{},
	}
	var walk func(g gokeepasslib.Group)
	walk = func(g gokeepasslib.Group) {
		for _, e := range g.Entries {
			quality := "unset"
			if e.QualityCheck != nil {
				quality = fmt.Sprint(bool(e.QualityCheck.Bool))
			}
			item := formatEntryView{formatVersion: version(e), Group: g.Name, Quality: quality, History: []formatVersion{}}
			for _, h := range e.Histories {
				for _, old := range h.Entries {
					item.History = append(item.History, version(old))
				}
			}
			view.Entries[hex.EncodeToString(e.UUID[:])] = item
		}
		for _, child := range g.Groups {
			walk(child)
		}
	}
	for _, g := range db.Content.Root.Groups {
		walk(g)
	}
	var names func(prefix string, g gokeepasslib.Group)
	names = func(prefix string, g gokeepasslib.Group) {
		view.Groups = append(view.Groups, prefix+g.Name+" tags="+g.Tags)
		for _, child := range g.Groups {
			names(prefix+g.Name+"/", child)
		}
	}
	for _, g := range db.Content.Root.Groups {
		names("", g)
	}
	for _, d := range db.Content.Root.DeletedObjects {
		view.Deleted = append(view.Deleted, hex.EncodeToString(d.UUID[:]))
	}
	return view
}

func formatJSON(t *testing.T, v any) string {
	t.Helper()
	out, err := json.MarshalIndent(v, "", " ")
	if err != nil {
		t.Fatal(err)
	}
	return string(out)
}

// TestRustServeVaultFormat has a Go server and a Rust server merge the same KeePass files into
// a vault and compares what Go reads back from the folder each one writes: the format
// version, the order of an entry's values, and the attachments of its history versions.
func TestRustServeVaultFormat(t *testing.T) {
	const (
		kept   = "11111111111111111111111111111111" // local first, replaced by a newer external edit
		fresh  = "22222222222222222222222222222222" // only in the external file
		stale  = "33333333333333333333333333333333" // local is newer than the external copy
		second = "44444444444444444444444444444444" // replaced twice, so version 1 becomes history
	)
	at := func(year int) time.Time { return time.Date(year, 3, 4, 5, 6, 7, 0, time.UTC) }
	known := map[string]string{}
	for _, year := range []int{2001, 2031, 2032, 2033, 2034, 2035} {
		known[at(year).Format(time.RFC3339)] = at(year).Format("2006")
	}
	login := func(id string, year int, revision string, password string) gokeepasslib.Entry {
		return formatEntry(id, at(year), revision,
			formatValue("Title", "Title "+id[:2], false), formatValue("URL", "https://example.com", false),
			formatValue("UserName", "owner", false), formatValue("Password", password, true),
			formatValue("Notes", "note", false), formatValue("zeta", "last", false), formatValue("alpha", "first", false))
	}
	external := func(t *testing.T, path string, minor41 bool, stage int) {
		formatFile(t, path, minor41, func(db *gokeepasslib.Database) []gokeepasslib.Entry {
			edited := login(kept, 2034, "2", "kept-external")
			formatAttach(db, &edited, "edited.txt", "edited live")
			prior := login(kept, 2032, "1", "kept-prior")
			formatAttach(db, &prior, "prior.txt", "prior version file")
			edited.Histories = []gokeepasslib.History{{Entries: []gokeepasslib.Entry{prior}}}

			old := login(stale, 2001, "1", "stale-external")
			formatAttach(db, &old, "ignored.txt", "never merged")

			// Entries the vault lacks come last: Go's merge keeps pointers into the group's
			// entry list, so a new entry ahead of an edit would lose that edit there.
			newest := login(fresh, 2035, "3", "fresh-3")
			formatAttach(db, &newest, "live.txt", "live "+fresh)
			formatAttach(db, &newest, "shared.txt", "shared newest")
			old1 := login(fresh, 2031, "1", "fresh-1")
			formatAttach(db, &old1, "old1.txt", "first version file")
			formatAttach(db, &old1, "shared.txt", "shared oldest")
			old2 := login(fresh, 2033, "2", "fresh-2")
			formatAttach(db, &old2, "old2.txt", "second version file")
			newest.Histories = []gokeepasslib.History{{Entries: []gokeepasslib.Entry{old1, old2}}}

			entries := []gokeepasslib.Entry{edited, old, newest}
			if stage == 1 {
				one := login(second, 2033, "1", "second-1")
				formatAttach(db, &one, "v1.txt", "stage one live")
				formatAttach(db, &one, "gone.txt", "dropped in stage two")
				entries = append(entries, one)
			} else {
				next := login(second, 2035, "2", "second-2")
				formatAttach(db, &next, "v2.txt", "stage two live")
				prev := login(second, 2033, "1", "second-1")
				formatAttach(db, &prev, "v1.txt", "stage one from history")
				next.Histories = []gokeepasslib.History{{Entries: []gokeepasslib.Entry{prev}}}
				entries = append(entries, next)
			}
			return entries
		})
	}
	run := func(t *testing.T, rust bool) []string {
		s, stop := startVaultSyncServer(t, rust)
		defer stop()
		folder := t.TempDir()
		file := filepath.Join(folder, "vault.kdbx")
		var log []string
		show := func(label string) {
			t.Helper()
			log = append(log, label+"\n"+formatJSON(t, formatRead(t, file, known)))
		}
		// Local items first, so the external edit of kept merges as a newer version.
		item := func(id string) string {
			return `{"id":"` + id + `","kind":"login","title":"Local ` + id[:2] + `","url":"https://example.com","fields":{"username":"owner","password":"local","notes":"note"},"codes":[],"revision":0}`
		}
		s.must(200, "PUT", "/vault/items/"+kept, item(kept))
		s.must(200, "PUT", "/vault/items/"+stale, item(stale))
		external(t, file, true, 1)
		join := `{"location":"` + folder + `","password":"` + formatPassword + `"}`
		s.must(200, "PUT", "/vault/sync", join)
		show("joined a 4.1 file")
		// A second device's later edit reaches the held vault and demotes version one.
		time.Sleep(1100 * time.Millisecond)
		external(t, file, true, 2)
		s.must(200, "GET", "/vault/sync", "")
		show("merged a later file")
		s.must(200, "PUT", "/vault/items/"+fresh, `{"id":"`+fresh+`","kind":"login","title":"Title 22","url":"https://example.com","fields":{"username":"owner","password":"edited-here","notes":"note"},"codes":[],"revision":3}`)
		show("edited after the merge")
		return log
	}
	// Content only KDBX 4.1 can hold raises the header from 4.0, as it does in KeePass.
	newer := func(t *testing.T, rust bool) []string {
		s, stop := startVaultSyncServer(t, rust)
		defer stop()
		folder := t.TempDir()
		file := filepath.Join(folder, "vault.kdbx")
		known := map[string]string{at(2035).Format(time.RFC3339): "2035"}
		group := gokeepasslib.NewGroup()
		group.Name = "Work"
		group.Tags = "alpha;beta"
		formatFile(t, file, false, func(db *gokeepasslib.Database) []gokeepasslib.Entry {
			plain := login(kept, 2035, "1", "plain")
			opted := login(fresh, 2035, "1", "opted-out")
			quality := w.NewBoolWrapper(false)
			opted.QualityCheck = &quality
			return []gokeepasslib.Entry{plain, opted}
		}, group)
		// A local item the file lacks makes the server write its own copy back.
		s.must(200, "PUT", "/vault/items/"+stale, `{"id":"`+stale+`","kind":"login","title":"Local","url":"https://example.com","fields":{"password":"local"},"codes":[],"revision":0}`)
		join := `{"location":"` + folder + `","password":"` + formatPassword + `"}`
		s.must(200, "PUT", "/vault/sync", join)
		return []string{formatJSON(t, formatRead(t, file, known))}
	}
	// A 4.1 file with nothing 4.1 only in it stays 4.0 in the vault.
	older := func(t *testing.T, rust bool) []string {
		s, stop := startVaultSyncServer(t, rust)
		defer stop()
		folder := t.TempDir()
		file := filepath.Join(folder, "vault.kdbx")
		known := map[string]string{at(2035).Format(time.RFC3339): "2035"}
		formatFile(t, file, true, func(db *gokeepasslib.Database) []gokeepasslib.Entry {
			return []gokeepasslib.Entry{login(kept, 2035, "1", "plain")}
		})
		// A local item the file lacks makes the server write its own copy back.
		s.must(200, "PUT", "/vault/items/"+stale, `{"id":"`+stale+`","kind":"login","title":"Local","url":"https://example.com","fields":{"password":"local"},"codes":[],"revision":0}`)
		join := `{"location":"` + folder + `","password":"` + formatPassword + `"}`
		s.must(200, "PUT", "/vault/sync", join)
		return []string{formatJSON(t, formatRead(t, file, known))}
	}
	// An explicit QualityCheck of True is still a 4.1 element, so it raises the header too.
	explicit := func(t *testing.T, rust bool) []string {
		s, stop := startVaultSyncServer(t, rust)
		defer stop()
		folder := t.TempDir()
		file := filepath.Join(folder, "vault.kdbx")
		known := map[string]string{at(2035).Format(time.RFC3339): "2035"}
		formatFile(t, file, true, func(db *gokeepasslib.Database) []gokeepasslib.Entry {
			checked := login(kept, 2035, "1", "checked")
			quality := w.NewBoolWrapper(true)
			checked.QualityCheck = &quality
			return []gokeepasslib.Entry{checked}
		})
		s.must(200, "PUT", "/vault/items/"+stale, `{"id":"`+stale+`","kind":"login","title":"Local","url":"https://example.com","fields":{"password":"local"},"codes":[],"revision":0}`)
		join := `{"location":"` + folder + `","password":"` + formatPassword + `"}`
		s.must(200, "PUT", "/vault/sync", join)
		return []string{formatJSON(t, formatRead(t, file, known))}
	}
	goLog := append(append(append(run(t, false), newer(t, false)...), explicit(t, false)...), older(t, false)...)
	rustLog := append(append(append(run(t, true), newer(t, true)...), explicit(t, true)...), older(t, true)...)
	if len(goLog) != len(rustLog) {
		t.Fatalf("Go has %d steps, Rust %d", len(goLog), len(rustLog))
	}
	// Go raises the header to 4.1 for 4.1-only content and keeps 4.0 otherwise.
	for i, want := range map[int]string{len(goLog) - 3: `"version": "4.1"`, len(goLog) - 2: `"version": "4.1"`, len(goLog) - 1: `"version": "4.0"`} {
		if !strings.Contains(goLog[i], want) || !strings.Contains(rustLog[i], want) {
			t.Errorf("step %d should hold %s\nGo:\n%s\nRust:\n%s", i, want, goLog[i], rustLog[i])
		}
	}
	for i := range goLog {
		if goLog[i] != rustLog[i] {
			t.Errorf("step %d differs\nGo:\n%s\nRust:\n%s", i, goLog[i], rustLog[i])
		}
	}
}
