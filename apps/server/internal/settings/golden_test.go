package settings_test

import (
	"encoding/base64"
	"encoding/json"
	"errors"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"unicode/utf8"

	"github.com/CarlvinceTan/polymux/apps/server/internal/contract"
	"github.com/CarlvinceTan/polymux/apps/server/internal/settings"
)

// The Rust port in apps/rust/settings replays cases.json against this package's
// recorded behaviour. Set POLYMUX_SETTINGS_GOLDEN=1 to rewrite that golden file
// after changing settings rules, then run the crate's `cargo test`.
func TestGoGoldenForRust(t *testing.T) {
	if os.Getenv("POLYMUX_SETTINGS_GOLDEN") == "" {
		t.Skip("set POLYMUX_SETTINGS_GOLDEN=1 to rewrite the Rust port's golden file")
	}
	dir := filepath.Join("..", "..", "..", "..", "apps", "rust", "settings", "tests")
	raw, err := os.ReadFile(filepath.Join(dir, "cases.json"))
	if err != nil {
		t.Fatal(err)
	}
	var cases []goldCase
	if err := json.Unmarshal(raw, &cases); err != nil {
		t.Fatal(err)
	}
	rows := map[string][]goldRecord{}
	order := []string{}
	for _, testCase := range cases {
		path := filepath.Join(t.TempDir(), "settings.json")
		if testCase.File != nil {
			if err := os.WriteFile(path, []byte(*testCase.File), 0644); err != nil {
				t.Fatal(err)
			}
		}
		if testCase.FileB64 != nil {
			// Raw bytes, for files that are not valid UTF-8.
			data, err := base64.StdEncoding.DecodeString(*testCase.FileB64)
			if err != nil {
				t.Fatal(err)
			}
			if err := os.WriteFile(path, data, 0644); err != nil {
				t.Fatal(err)
			}
		}
		records := []goldRecord{}
		store, err := settings.Open(path)
		record := func(store *settings.Store, err error, result string) {
			body, mode := goldFile(path)
			snapshot := ""
			if store != nil {
				snapshot = goldJSON(store.Snapshot())
			}
			next := goldRecord{Err: goldClassify(err), Snapshot: snapshot,
				Bytes: body, Mode: mode, Result: result}
			if len(records) > 0 {
				// "=" keeps a repeated file or snapshot from doubling the file size.
				previous := records[len(records)-1]
				if previous.Snapshot == next.Snapshot {
					next.Snapshot = goldSame
				}
				if previous.Bytes != nil && next.Bytes != nil && *previous.Bytes == *next.Bytes {
					unchanged := goldSame
					next.Bytes = &unchanged
				}
			}
			records = append(records, next)
		}
		record(store, err, "")
		for _, step := range testCase.Steps {
			if store == nil {
				break
			}
			var op struct {
				Update          json.RawMessage `json:"update"`
				SetProviders    json.RawMessage `json:"setProviders"`
				SetCapabilities json.RawMessage `json:"setCapabilities"`
				GetProviders    *bool           `json:"getProviders"`
				GetCapabilities *bool           `json:"getCapabilities"`
				Reopen          *bool           `json:"reopen"`
			}
			if err := json.Unmarshal(step, &op); err != nil {
				t.Fatal(err)
			}
			switch {
			case op.Reopen != nil:
				store, err = settings.Open(path)
				record(store, err, "")
			case op.Update != nil:
				var patch contract.SettingsPatch
				goldUnmarshal(t, op.Update, &patch)
				value, err := store.Update(patch)
				result := ""
				if err == nil {
					result = goldJSON(value)
				}
				record(store, err, result)
			case op.SetProviders != nil:
				var providers []contract.Provider
				goldUnmarshal(t, op.SetProviders, &providers)
				record(store, store.SetProviders(providers), "")
			case op.SetCapabilities != nil:
				var values map[string]settings.Capability
				goldUnmarshal(t, op.SetCapabilities, &values)
				record(store, store.SetCapabilities(values), "")
			case op.GetProviders != nil:
				record(store, nil, goldJSON(store.Providers()))
			case op.GetCapabilities != nil:
				record(store, nil, goldJSON(store.Capabilities()))
			default:
				t.Fatalf("unknown step %s", step)
			}
		}
		rows[testCase.Name] = records
		order = append(order, testCase.Name)
	}
	document := struct {
		Order []string                `json:"order"`
		Rows  map[string][]goldRecord `json:"rows"`
	}{order, rows}
	data, err := json.Marshal(document)
	if err != nil {
		t.Fatal(err)
	}
	path := filepath.Join(dir, "go-golden.json")
	if err := os.Remove(path); err != nil && !errors.Is(err, os.ErrNotExist) {
		t.Fatal(err)
	}
	if err := os.WriteFile(path, data, 0644); err != nil {
		t.Fatal(err)
	}
	t.Logf("rewrote go-golden.json for %d cases", len(order))
}

type goldCase struct {
	Name    string            `json:"name"`
	File    *string           `json:"file"`
	FileB64 *string           `json:"fileB64"`
	Steps   []json.RawMessage `json:"steps"`
}

// goldBinary starts a file that is not valid UTF-8, which the golden keeps as base64.
const goldBinary = "b64:"

// goldSame marks a value identical to the previous record's.
const goldSame = "="

type goldRecord struct {
	Err      string  `json:"err"`
	Snapshot string  `json:"snapshot"`
	Bytes    *string `json:"bytes"`
	Mode     int     `json:"mode"`
	Result   string  `json:"result"`
}

func goldUnmarshal(t *testing.T, raw json.RawMessage, target any) {
	t.Helper()
	if err := json.Unmarshal(raw, target); err != nil {
		t.Fatal(err)
	}
}

func goldClassify(err error) string {
	switch {
	case err == nil:
		return ""
	case errors.Is(err, settings.ErrInvalid):
		return "invalid"
	case strings.Contains(err.Error(), "load settings"):
		return "load"
	default:
		return "io"
	}
}

func goldFile(path string) (*string, int) {
	info, err := os.Stat(path)
	if err != nil {
		return nil, 0
	}
	data, err := os.ReadFile(path)
	if err != nil {
		return nil, 0
	}
	text := string(data)
	if !utf8.Valid(data) {
		// JSON cannot carry these bytes, so the golden spells them out.
		text = goldBinary + base64.StdEncoding.EncodeToString(data)
	}
	return &text, int(info.Mode().Perm())
}

// goldJSON keeps the encoder's own bytes, so the golden compares text exactly.
func goldJSON(value any) string {
	data, err := json.Marshal(value)
	if err != nil {
		return ""
	}
	if !utf8.Valid(data) {
		// A capability choice is a json.RawMessage, which keeps bytes JSON text cannot hold.
		return goldBinary + base64.StdEncoding.EncodeToString(data)
	}
	return string(data)
}
