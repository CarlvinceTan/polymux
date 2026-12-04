package providers

// Records this package's behaviour so the Rust port in apps/rust/providers can
// replay it. Set POLYMUX_PROVIDERS_GOLDEN=1 to rewrite the golden files after
// changing provider rules, then run the crate's `cargo test`.
//
// The corpus (tests/cases.json) comes from scripts/providers-corpus.py. Two files
// come out of this test: tests/meta.json, PiG's provider and model metadata as
// data, and tests/go-golden.json, this package's recorded behaviour.

import (
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"os"
	"path/filepath"
	"slices"
	"sort"
	"strings"
	"testing"

	"github.com/CarlvinceTan/polymux/apps/server/internal/settings"
	"github.com/MichaelKinsy/PiG/ai"
)

func TestGoGoldenForRust(t *testing.T) {
	if os.Getenv("POLYMUX_PROVIDERS_GOLDEN") == "" {
		t.Skip("set POLYMUX_PROVIDERS_GOLDEN=1 to rewrite the Rust port's golden files")
	}
	dir := filepath.Join("..", "..", "..", "..", "apps", "rust", "providers", "tests")
	raw, err := os.ReadFile(filepath.Join(dir, "cases.json"))
	if err != nil {
		t.Fatal(err)
	}
	var corpus goldCorpus
	if err := json.Unmarshal(raw, &corpus); err != nil {
		t.Fatal(err)
	}

	meta, err := json.Marshal(goldMeta())
	if err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(dir, "meta.json"), meta, 0644); err != nil {
		t.Fatal(err)
	}

	golden := map[string]any{
		"tables": map[string]any{
			"catalogue":   goldCatalogue(),
			"recommended": goldRecommended(),
			"generates":   goldGenerates(),
			"preferred":   goldPreferred(),
			"localLevels": LocalLevels,
		},
		"lookups":     goldLookups(corpus.Kinds),
		"options":     goldOptions(t),
		"keyHint":     goldKeyHints(corpus.KeyHint),
		"hashes":      goldHashes(corpus.Hashes),
		"keychains":   goldKeychains(corpus.Keychains),
		"migrate":     goldMigrations(corpus.Migrate),
		"connections": goldConnections(corpus.Connections),
		"names":       goldNames(corpus.Names),
		"levels":      goldLevels(corpus.Levels),
		"modelLists":  goldModelLists(t, corpus.ModelLists),
		"credentials": goldCredentials(t, corpus.Credentials),
		"codecs":      goldCodecs(corpus.Codecs),
		"fresh":       goldFreshBytes(corpus.Fresh),
		"registry":    goldSaves(t, corpus.Registry),
	}
	data, err := json.Marshal(golden)
	if err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(dir, "go-golden.json"), data, 0644); err != nil {
		t.Fatal(err)
	}
	t.Log("rewrote go-golden.json and meta.json")
}

// ---------------------------------------------------------------------- Corpus

type goldCorpus struct {
	Kinds       []string       `json:"kinds"`
	KeyHint     []string       `json:"keyHint"`
	Hashes      []string       `json:"hashes"`
	Keychains   []goldKeychain `json:"keychains"`
	Migrate     []goldMigrate  `json:"migrate"`
	Connections []goldOne      `json:"connections"`
	Names       []goldName     `json:"names"`
	Levels      []goldMigrate  `json:"levels"`
	ModelLists  []goldModels   `json:"modelLists"`
	Credentials []goldCred     `json:"credentials"`
	Codecs      []goldCodec    `json:"codecs"`
	Fresh       []goldFresh    `json:"fresh"`
	Registry    []goldRegistry `json:"registry"`
}

type goldCodec struct {
	Name string `json:"name"`
	Doc  string `json:"doc"`
}

type goldKeychain struct {
	Dir string `json:"dir"`
	ID  string `json:"id"`
}

type goldMigrate struct {
	Name      string     `json:"name"`
	Providers []Provider `json:"providers"`
}

type goldOne struct {
	Name     string   `json:"name"`
	Provider Provider `json:"provider"`
}

type goldName struct {
	Name     string   `json:"name"`
	Label    string   `json:"label"`
	Provider Provider `json:"provider"`
}

type goldModels struct {
	Name       string  `json:"name"`
	Provider   string  `json:"provider"`
	Credential string  `json:"credential"`
	Previous   []Model `json:"previous"`
}

type goldCred struct {
	Name   string            `json:"name"`
	Seed   map[string]string `json:"seed"`
	FailAt *int              `json:"failAt"`
	Steps  []json.RawMessage `json:"steps"`
}

type goldRegistry struct {
	Name      string     `json:"name"`
	Providers []Provider `json:"providers"`
	SetKey    *struct {
		Connection string `json:"connection"`
		Key        string `json:"key"`
	} `json:"setKey"`
}

// -------------------------------------------------------------------- Sections

// goldRow is one entry of a sorted table dump.
type goldRow[V any] struct {
	Key   string `json:"key"`
	Value V      `json:"value"`
}

type goldPair struct {
	Tag string `json:"tag"`
	ID  string `json:"id"`
}

func goldCatalogue() any {
	out := []goldRow[[]string]{}
	for _, kind := range sortedKeys(Catalogue) {
		out = append(out, goldRow[[]string]{kind, slices.Clone(Catalogue[kind])})
	}
	return out
}

func goldPreferred() any {
	out := []goldRow[string]{}
	for _, kind := range sortedKeys(preferred) {
		out = append(out, goldRow[string]{kind, preferred[kind]})
	}
	return out
}

func goldRecommended() any {
	out := []goldRow[[]goldPair]{}
	for _, kind := range sortedKeys(Recommended) {
		pairs := []goldPair{}
		for _, tag := range sortedKeys(Recommended[kind]) {
			pairs = append(pairs, goldPair{Tag: tag, ID: Recommended[kind][tag]})
		}
		out = append(out, goldRow[[]goldPair]{kind, pairs})
	}
	return out
}

func goldGenerates() any {
	out := []goldRow[[]string]{}
	for _, kind := range sortedKeys(Generates) {
		out = append(out, goldRow[[]string]{kind, slices.Clone(Generates[kind])})
	}
	return out
}

type goldLookup struct {
	Kind         string     `json:"kind"`
	SettingsType string     `json:"settingsType"`
	Preferred    string     `json:"preferred"`
	Standalone   bool       `json:"standalone"`
	Valid        bool       `json:"valid"`
	Catalogue    *[]string  `json:"catalogue"`
	Generates    []string   `json:"generates"`
	Recommended  []goldPair `json:"recommended"`
}

func goldLookups(kinds []string) any {
	out := []goldLookup{}
	for _, kind := range kinds {
		row := goldLookup{
			Kind:         kind,
			SettingsType: settingsType(kind),
			Preferred:    Preferred(kind),
			Standalone:   Standalone(kind),
			Valid:        Valid(kind),
			Generates:    Generates[kind],
		}
		if tags, known := Catalogue[kind]; known {
			copied := slices.Clone(tags)
			row.Catalogue = &copied
		}
		for _, tag := range sortedKeys(Recommended[kind]) {
			row.Recommended = append(row.Recommended, goldPair{Tag: tag, ID: Recommended[kind][tag]})
		}
		out = append(out, row)
	}
	return out
}

func goldOptions(t *testing.T) any {
	first, second := Options(), Options()
	if goldJSON(first) != goldJSON(second) {
		// Go sorts a slice built from a map, so a name shared by two providers
		// would come out in random order, which no port can copy.
		t.Fatal("Options() order is not stable: two providers share a name")
	}
	return first
}

func goldKeyHints(keys []string) any {
	out := []goldRow[string]{}
	for _, key := range keys {
		out = append(out, goldRow[string]{key, KeyHint(key)})
	}
	return out
}

func goldHashes(values []string) any {
	out := []goldRow[string]{}
	for _, value := range values {
		out = append(out, goldRow[string]{value, fmt.Sprintf("%x", sha256.Sum256([]byte(value)))})
	}
	return out
}

func goldKeychains(cases []goldKeychain) any {
	out := []map[string]string{}
	for _, one := range cases {
		chain := NewKeychain(one.Dir)
		out = append(out, map[string]string{
			"dir": one.Dir, "id": one.ID,
			"account": chain.account(one.ID), "file": chain.file(one.ID),
		})
	}
	return out
}

func goldMigrations(cases []goldMigrate) any {
	out := []map[string]any{}
	for _, one := range cases {
		got, remap := Migrate(slices.Clone(one.Providers))
		out = append(out, map[string]any{
			"name": one.Name, "out": goldJSON(got), "remap": remap,
		})
	}
	return out
}

func goldConnections(cases []goldOne) any {
	out := []map[string]any{}
	for _, one := range cases {
		out = append(out, map[string]any{
			"name": one.Name, "active": goldJSON(Active(one.Provider)),
			"keyId": KeyID(one.Provider), "usable": Usable(one.Provider),
		})
	}
	return out
}

func goldNames(cases []goldName) any {
	out := []map[string]string{}
	for _, one := range cases {
		out = append(out, map[string]string{
			"name": one.Name, "out": NextName(one.Provider, one.Label),
		})
	}
	return out
}

func goldLevels(cases []goldMigrate) any {
	out := []map[string]string{}
	for _, one := range cases {
		out = append(out, map[string]string{
			"name": one.Name, "out": goldJSON(WithLevels(slices.Clone(one.Providers))),
		})
	}
	return out
}

func goldModelLists(t *testing.T, cases []goldModels) any {
	out := []map[string]string{}
	for _, one := range cases {
		builtin := Builtin(one.Provider)
		if builtin == nil {
			t.Fatalf("%s: %s is not a PiG provider", one.Name, one.Provider)
		}
		out = append(out, map[string]string{
			"name": one.Name, "provider": one.Provider, "credential": one.Credential,
			"out": goldListedModels(t, builtin, one.Credential, one.Previous),
		})
	}
	return out
}

// goldListedModels records Models in a canonical order: Go appends the recommended
// generation models in map order, which is unspecified, so their block is sorted by
// capability before it is recorded. The Rust port appends them in that order.
func goldListedModels(t *testing.T, builtin *ai.ModelsProvider, mode string, previous []Model) string {
	credential := goldCredential(mode)
	raw := Models(builtin, credential, previous)
	all, _ := builtin.GetModels()
	if builtin.FilterModels != nil {
		all = builtin.FilterModels(all, credential)
	}
	listed := map[string]bool{}
	for _, model := range all {
		listed[model.ID] = true
	}
	for _, model := range previous {
		if !listed[model.ID] && slices.ContainsFunc(model.Tags, media) {
			listed[model.ID] = true
		}
	}
	kind := settingsType(builtin.ID)
	tail, seen := 0, map[string]bool{}
	if credential == nil || credential.Type == ai.CredentialAPIKey {
		for tag, id := range Recommended[kind] {
			if slices.Contains(Generates[kind], tag) && !listed[id] && !seen[id] {
				seen[id] = true
				tail++
			}
		}
	}
	out := slices.Clone(raw)
	block := out[len(out)-tail:]
	sort.SliceStable(block, func(i, j int) bool { return firstTag(block[i]) < firstTag(block[j]) })
	if goldJSON(sortedModels(raw)) != goldJSON(sortedModels(out)) {
		t.Fatalf("%s: canonical order lost a model", builtin.ID)
	}
	if goldJSON(raw[:len(raw)-tail]) != goldJSON(out[:len(out)-tail]) {
		t.Fatalf("%s: canonical order moved a listed model", builtin.ID)
	}
	return goldJSON(out)
}

func firstTag(model Model) string {
	if len(model.Tags) == 0 {
		return ""
	}
	return model.Tags[0]
}

func sortedModels(list []Model) []Model {
	out := slices.Clone(list)
	sort.SliceStable(out, func(i, j int) bool {
		if out[i].ID != out[j].ID {
			return out[i].ID < out[j].ID
		}
		return goldJSON(out[i]) < goldJSON(out[j])
	})
	return out
}

func goldCredential(mode string) *ai.Credential {
	switch mode {
	case "api_key":
		return &ai.Credential{Type: ai.CredentialAPIKey, Key: "stored-key"}
	case "oauth":
		return &ai.Credential{Type: ai.CredentialOAuth, Access: "stored-access"}
	case "empty":
		return &ai.Credential{}
	default:
		return nil
	}
}

// -------------------------------------------------------------------- PiG data

type metaModel struct {
	ID            string   `json:"id"`
	Input         []string `json:"input"`
	ContextWindow int64    `json:"contextWindow"`
	Thinking      []string `json:"thinking"`
}

type metaAuth struct {
	Name         string `json:"name"`
	Subscription bool   `json:"subscription"`
}

type metaFilter struct {
	Credential string   `json:"credential"`
	IDs        []string `json:"ids"`
}

type metaProvider struct {
	ID       string       `json:"id"`
	Name     string       `json:"name"`
	BaseURL  string       `json:"baseURL,omitempty"`
	OAuth    *metaAuth    `json:"oauth,omitempty"`
	APIKey   *string      `json:"apiKey,omitempty"`
	Models   []metaModel  `json:"models"`
	Filtered []metaFilter `json:"filtered,omitempty"`
}

type metaDocument struct {
	Providers []metaProvider `json:"providers"`
}

// goldMeta records what PiG serves, so the Rust port runs its rules on the same
// provider and model lists.
func goldMeta() metaDocument {
	document := metaDocument{Providers: []metaProvider{}}
	for _, provider := range ai.BuiltinProviders() {
		all, _ := provider.GetModels()
		if len(all) == 0 {
			continue
		}
		entry := metaProvider{
			ID: provider.ID, Name: provider.Name, BaseURL: provider.BaseURL, Models: []metaModel{},
		}
		if provider.Auth.OAuth != nil {
			entry.OAuth = &metaAuth{Name: provider.Auth.OAuth.Name, Subscription: provider.Auth.OAuth.IsSubscription}
		}
		if provider.Auth.APIKey != nil && provider.Auth.APIKey.Login != nil {
			label := provider.Auth.APIKey.Name
			entry.APIKey = &label
		}
		for _, model := range all {
			inputs, levels := []string{}, []string{}
			for _, input := range model.Input {
				inputs = append(inputs, string(input))
			}
			for _, level := range ai.GetSupportedThinkingLevels(model) {
				levels = append(levels, string(level))
			}
			entry.Models = append(entry.Models, metaModel{
				ID: model.ID, Input: inputs,
				ContextWindow: int64(model.Capabilities.ContextWindow), Thinking: levels,
			})
		}
		if provider.FilterModels != nil {
			for _, mode := range []string{"", "api_key", "oauth", "empty"} {
				ids := []string{}
				for _, model := range provider.FilterModels(all, goldCredential(mode)) {
					ids = append(ids, model.ID)
				}
				entry.Filtered = append(entry.Filtered, metaFilter{Credential: mode, IDs: ids})
			}
		}
		document.Providers = append(document.Providers, entry)
	}
	sort.Slice(document.Providers, func(i, j int) bool {
		return document.Providers[i].ID < document.Providers[j].ID
	})
	return document
}

// ---------------------------------------------------------------- Credentials

type goldSecret struct {
	values      map[string]string
	generations []string
	writes      int
	failAt      int
}

func (s *goldSecret) Set(id, key string) error {
	s.writes++
	if s.failAt > 0 && s.writes == s.failAt {
		return fmt.Errorf("store unavailable")
	}
	if prefix, _, ok := goldChunk(id); ok && !slices.Contains(s.generations, prefix) {
		s.generations = append(s.generations, prefix)
	}
	s.values[id] = key
	return nil
}

func (s *goldSecret) Get(id string) (string, error) { return s.values[id], nil }

func (s *goldSecret) Delete(id string) error {
	delete(s.values, id)
	return nil
}

type goldCredSpec struct {
	Type       string            `json:"type"`
	Key        string            `json:"key"`
	Env        map[string]string `json:"env"`
	Extra      int               `json:"extra"`
	Refresh    string            `json:"refresh"`
	Access     string            `json:"access"`
	Expires    int64             `json:"expires"`
	ProjectID  string            `json:"projectId"`
	AccountID  string            `json:"accountId"`
	Enterprise string            `json:"enterpriseUrl"`
	Scope      string            `json:"scope"`
	Available  string            `json:"availableModelIds"`
	Gateway    string            `json:"gatewayConfig"`
}

func (spec goldCredSpec) credential() *ai.Credential {
	credential := &ai.Credential{
		Type: ai.CredentialType(spec.Type), Key: spec.Key, Env: spec.Env,
		Refresh: spec.Refresh, Access: spec.Access, Expires: spec.Expires,
		ProjectID: spec.ProjectID, AccountID: spec.AccountID,
		EnterpriseDomain: spec.Enterprise, Scope: spec.Scope,
		AvailableModelIDs: json.RawMessage(spec.Available), GatewayConfig: json.RawMessage(spec.Gateway),
	}
	if spec.Extra > 0 {
		credential.Extra = map[string]json.RawMessage{}
		for i := range spec.Extra {
			credential.Extra[fmt.Sprintf("extra%d", i)] = json.RawMessage(`1`)
		}
	}
	return credential
}

func goldCredentials(t *testing.T, cases []goldCred) any {
	out := []map[string]any{}
	for _, one := range cases {
		secrets := &goldSecret{values: map[string]string{}}
		for id, value := range one.Seed {
			secrets.values[id] = value
		}
		if one.FailAt != nil {
			secrets.failAt = *one.FailAt
		}
		store := &Credentials{Secrets: secrets}
		records := []map[string]any{}
		for _, step := range one.Steps {
			var op struct {
				Modify      *goldCredSpec `json:"modify"`
				Read        bool          `json:"read"`
				Prefixed    string        `json:"prefixed"`
				Describe    string        `json:"describe"`
				Delete      string        `json:"delete"`
				ResetWrites bool          `json:"resetWrites"`
			}
			if err := json.Unmarshal(step, &op); err != nil {
				t.Fatalf("%s: %v", one.Name, err)
			}
			var err error
			result := ""
			switch {
			case op.ResetWrites:
				secrets.writes = 0
			case op.Modify != nil:
				next := op.Modify.credential()
				saved, modifyErr := store.Modify(t.Context(), Prefix+"one", func(*ai.Credential) (*ai.Credential, error) {
					return next, nil
				})
				result, err = goldJSON(saved), modifyErr
			case op.Read:
				var credential *ai.Credential
				credential, err = store.Read(t.Context(), Prefix+"one")
				result = goldJSON(credential)
			case op.Prefixed != "":
				var credential *ai.Credential
				credential, err = store.Read(t.Context(), op.Prefixed)
				result = goldJSON(credential)
			case op.Describe != "":
				status, hint := store.Describe(t.Context(), op.Describe)
				result = status + "|" + hint
			case op.Delete != "":
				err = store.Delete(t.Context(), op.Delete)
			default:
				t.Fatalf("%s: unknown step %s", one.Name, step)
			}
			records = append(records, map[string]any{
				"err": goldClassify(err), "text": goldText(err),
				"result": result, "store": secrets.snapshot(),
			})
		}
		out = append(out, map[string]any{"name": one.Name, "records": records})
	}
	return out
}

// ---------------------------------------------------------------- Codecs

// goldCodecs records ai.Credential decode and re-encode over raw documents, so
// the Rust codec can replay PiG's JSON rules byte for byte. Decode error text
// is recorded for reference; the Rust port compares the failure, not the
// decoder's wording.
func goldCodecs(cases []goldCodec) any {
	out := []map[string]any{}
	for _, one := range cases {
		var credential ai.Credential
		result, text := "", ""
		if err := json.Unmarshal([]byte(one.Doc), &credential); err != nil {
			text = err.Error()
		} else if data, err := json.Marshal(&credential); err != nil {
			text = "marshal: " + err.Error()
		} else {
			result = string(data)
		}
		out = append(out, map[string]any{
			"name": one.Name, "err": text != "", "text": text, "result": result, "expires": credential.Expires,
		})
	}
	return out
}

type goldFresh struct {
	Name       string            `json:"name"`
	Type       string            `json:"type"`
	Key        string            `json:"key"`
	Env        map[string]string `json:"env"`
	Refresh    string            `json:"refresh"`
	Access     string            `json:"access"`
	Expires    int64             `json:"expires"`
	ProjectID  string            `json:"projectId"`
	AccountID  string            `json:"accountId"`
	Enterprise string            `json:"enterpriseUrl"`
	Scope      string            `json:"scope"`
	Available  string            `json:"availableModelIds"`
	Gateway    string            `json:"gatewayConfig"`
	Extras     map[string]string `json:"extras"`
}

// goldFreshBytes records the bytes a credential built in Go writes.
func goldFreshBytes(cases []goldFresh) any {
	out := []map[string]any{}
	for _, one := range cases {
		credential := &ai.Credential{
			Type: ai.CredentialType(one.Type), Key: one.Key, Env: one.Env,
			Refresh: one.Refresh, Access: one.Access, Expires: one.Expires,
			ProjectID: one.ProjectID, AccountID: one.AccountID,
			EnterpriseDomain: one.Enterprise, Scope: one.Scope,
			AvailableModelIDs: json.RawMessage(one.Available), GatewayConfig: json.RawMessage(one.Gateway),
		}
		if len(one.Extras) > 0 {
			credential.Extra = make(map[string]json.RawMessage, len(one.Extras))
			for name, raw := range one.Extras {
				credential.Extra[name] = json.RawMessage(raw)
			}
		}
		result, text := "", ""
		if data, err := json.Marshal(credential); err != nil {
			text = err.Error()
		} else {
			result = string(data)
		}
		out = append(out, map[string]any{"name": one.Name, "result": result, "text": text})
	}
	return out
}

// -------------------------------------------------------------------- Registry

func goldSaves(t *testing.T, cases []goldRegistry) any {
	out := []map[string]any{}
	for _, one := range cases {
		path := filepath.Join(t.TempDir(), "settings.json")
		store, err := settings.Open(path)
		if err != nil {
			t.Fatal(err)
		}
		secrets := &goldSecret{values: map[string]string{}}
		registry := &Registry{Settings: store, Secrets: secrets}
		err = registry.Save(one.Providers)
		record := map[string]any{"name": one.Name, "err": goldClassify(err), "text": goldText(err)}
		if one.SetKey != nil {
			err = registry.SetKey(one.SetKey.Connection, one.SetKey.Key)
			record["setKey"] = goldClassify(err)
			record["setKeyText"] = goldText(err)
		}
		reopened, err := settings.Open(path)
		if err != nil {
			t.Fatal(err)
		}
		record["providers"] = goldJSON(reopened.Providers())
		record["store"] = secrets.snapshot()
		out = append(out, record)
	}
	return out
}

// ---------------------------------------------------------------------- Helpers

func goldChunk(id string) (prefix, index string, ok bool) {
	at := strings.LastIndexByte(id, '.')
	if at < 0 {
		return "", "", false
	}
	prefix, index = id[:at], id[at:]
	manifest, generation, ok := strings.Cut(prefix, "#auth.")
	_, err := hex.DecodeString(generation)
	return prefix, index, ok && manifest != "" && len(generation) == 16 && err == nil
}

// Number only generated IDs in write order and retain payload bytes, including
// UTF-8 runes split across two chunks.
func (s *goldSecret) snapshot() map[string]string {
	out := map[string]string{}
	for id, value := range s.values {
		if prefix, index, ok := goldChunk(id); ok {
			if n := slices.Index(s.generations, prefix); n >= 0 {
				id = prefix[:len(prefix)-16] + fmt.Sprintf("G%d", n) + index
			}
		}
		if strings.HasSuffix(id, "#auth") {
			generation, count, _ := strings.Cut(value, ":")
			if n := slices.Index(s.generations, id+"."+generation); n >= 0 {
				value = fmt.Sprintf("G%d:%s", n, count)
			}
		}
		out[id] = fmt.Sprintf("%x", value)
	}
	return out
}

// goldText is the message Settings reports. Go's JSON detail behind a decode
// failure belongs to its own decoder, so the Rust port compares the kind there.
func goldText(err error) string {
	if err == nil {
		return ""
	}
	return err.Error()
}

func goldClassify(err error) string {
	if err == nil {
		return ""
	}
	kinds := []string{}
	for _, line := range strings.Split(err.Error(), "\n") {
		kinds = append(kinds, goldClassifyOne(line))
	}
	return strings.Join(kinds, "+")
}

func goldClassifyOne(text string) string {
	switch {
	case strings.Contains(text, "incomplete provider credential"):
		return "incomplete"
	case strings.Contains(text, "invalid provider credential manifest"):
		return "manifest"
	case strings.Contains(text, "invalid provider credential generation"):
		return "generation"
	case strings.HasPrefix(text, "decode provider credential:"):
		return "decode"
	case strings.HasPrefix(text, "store provider key:"):
		return "store-key"
	case strings.HasPrefix(text, "store credential chunk:"):
		return "store-chunk"
	case strings.HasPrefix(text, "publish provider credential:"):
		return "publish"
	case strings.HasPrefix(text, "create credential generation:"):
		return "generation"
	default:
		return "secret"
	}
}

func goldJSON(value any) string {
	if value == nil {
		return ""
	}
	data, err := json.Marshal(value)
	if err != nil {
		return ""
	}
	return string(data)
}

func sortedKeys[V any](values map[string]V) []string {
	out := make([]string, 0, len(values))
	for key := range values {
		out = append(out, key)
	}
	sort.Strings(out)
	return out
}
