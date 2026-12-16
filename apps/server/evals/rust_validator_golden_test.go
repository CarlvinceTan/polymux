//go:build unix

package evals

import (
	"bytes"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"maps"
	"math/rand/v2"
	"os"
	"path/filepath"
	"slices"
	"strings"
	"testing"

	"github.com/MichaelKinsy/PiG/ai"
)

// validatorCases is how many random schema and value pairs the validator golden holds.
const validatorCases = 5000

var (
	validatorNames   = []string{"a", "b", "c", "d", "x-y", "e/f", "~t"}
	validatorStrings = []string{"abc", "12", "3.5", "true", "false", "null", "", " 7 ", "0x10", "1e3", "-0", "Infinity", "foo", "bar", "baz",
		"hello@example.com", "2020-01-02", "550e8400-e29b-41d4-a716-446655440000", "10.0.0.1", "2020-01-02T03:04:05Z", "[]", "{}", "NaN", "1_0", "00", "+5", ".5", "5."}
	validatorNumbers = []any{0, 1, 2, 3, -1, 10, 100, 3.5, 0.1, 0.3, 2.5, 1e21, 1e-7, 4294967296, -0.5}
	validatorTypes   = []string{"string", "number", "integer", "boolean", "null", "object", "array"}
)

// validatorGen draws schemas and values: schemas out of every keyword the validator reads and values that sit near
// them, because a uniform draw is nearly all plain type errors.
type validatorGen struct{ r *rand.Rand }

func (g validatorGen) pick(list []string) string { return list[g.r.IntN(len(list))] }
func (g validatorGen) chance(n int) bool         { return g.r.IntN(n) == 0 }

func (g validatorGen) scalar() any {
	switch g.r.IntN(5) {
	case 0:
		return g.pick(validatorStrings)
	case 1:
		return validatorNumbers[g.r.IntN(len(validatorNumbers))]
	case 2:
		return g.chance(2)
	case 3:
		return nil
	}
	return g.pick(validatorStrings[:8])
}

func (g validatorGen) schema(depth int) any {
	if depth > 2 {
		return g.leaf()
	}
	if g.chance(40) {
		return g.chance(2)
	}
	s := map[string]any{}
	switch g.r.IntN(10) {
	case 0, 1, 2:
		g.typed(s, depth)
	case 3:
		s["anyOf"] = g.list(depth)
	case 4:
		s["oneOf"] = g.list(depth)
	case 5:
		s["allOf"] = g.list(depth)
	case 6:
		s["type"] = "object"
		g.object(s, depth)
		g.extras(s, depth)
	case 7:
		s["type"] = "array"
		g.array(s, depth)
		g.extras(s, depth)
	case 8:
		g.extras(s, depth)
		if len(s) == 0 {
			g.typed(s, depth)
		}
	default:
		// A reference names the root's own definitions, so only the root may use one: deeper ones could refer to
		// themselves without ever reading the value, which no validator can answer.
		if depth == 0 {
			g.reference(s, depth)
		} else {
			g.typed(s, depth)
		}
	}
	if g.chance(9) {
		g.extras(s, depth)
	}
	return s
}

func (g validatorGen) list(depth int) []any {
	out := make([]any, 1+g.r.IntN(2))
	for i := range out {
		out[i] = g.schema(depth + 1)
	}
	return out
}

func (g validatorGen) leaf() any {
	s := map[string]any{}
	g.typed(s, 9)
	return s
}

func (g validatorGen) typed(s map[string]any, depth int) {
	kind := g.pick(validatorTypes)
	if g.chance(8) {
		s["type"] = []any{kind, g.pick(validatorTypes)}
	} else {
		s["type"] = kind
	}
	switch kind {
	case "string":
		if g.chance(3) {
			s["minLength"] = g.r.IntN(4)
		}
		if g.chance(4) {
			s["maxLength"] = g.r.IntN(6)
		}
		if g.chance(6) {
			s["pattern"] = g.pick([]string{"^[a-z]+$", "^\\d+$", "a", "^(foo|bar)$", "^.{2,3}$"})
		}
		if g.chance(5) {
			s["format"] = g.pick([]string{"email", "date", "date-time", "uuid", "ipv4", "uri", "time", "hostname", "regex", "json-pointer"})
		}
		if g.chance(5) {
			s["enum"] = []any{g.pick(validatorStrings), g.pick(validatorStrings)}
		}
		if g.chance(8) {
			s["const"] = g.pick(validatorStrings)
		}
	case "number", "integer":
		if g.chance(3) {
			s["minimum"] = validatorNumbers[g.r.IntN(len(validatorNumbers))]
		}
		if g.chance(3) {
			s["maximum"] = validatorNumbers[g.r.IntN(len(validatorNumbers))]
		}
		if g.chance(8) {
			s["exclusiveMinimum"] = validatorNumbers[g.r.IntN(len(validatorNumbers))]
		}
		if g.chance(8) {
			s["exclusiveMaximum"] = validatorNumbers[g.r.IntN(len(validatorNumbers))]
		}
		if g.chance(6) {
			s["multipleOf"] = []any{1, 2, 0.1, 0.5, 3}[g.r.IntN(5)]
		}
		if g.chance(5) {
			s["enum"] = []any{validatorNumbers[g.r.IntN(len(validatorNumbers))], validatorNumbers[g.r.IntN(len(validatorNumbers))], g.pick(validatorStrings)}
		}
		if g.chance(8) {
			s["const"] = validatorNumbers[g.r.IntN(len(validatorNumbers))]
		}
	case "boolean":
		if g.chance(6) {
			s["const"] = g.chance(2)
		}
		if g.chance(8) {
			s["enum"] = []any{true, "true"}
		}
	case "null":
		if g.chance(6) {
			s["enum"] = []any{nil, "x"}
		}
	case "object":
		g.object(s, depth)
	case "array":
		g.array(s, depth)
	}
}

func (g validatorGen) object(s map[string]any, depth int) {
	props := map[string]any{}
	var required []any
	for i := 0; i < 1+g.r.IntN(2); i++ {
		name := g.pick(validatorNames)
		props[name] = g.schema(depth + 1)
		if g.chance(2) {
			required = append(required, name)
		}
	}
	s["properties"] = props
	if len(required) > 0 {
		s["required"] = required
	}
	switch g.r.IntN(8) {
	case 0:
		s["additionalProperties"] = false
	case 1:
		s["additionalProperties"] = g.schema(depth + 1)
	case 2:
		s["patternProperties"] = map[string]any{"^[ab]$": g.schema(depth + 1)}
	case 3:
		s["propertyNames"] = map[string]any{"maxLength": 1 + g.r.IntN(3)}
	case 4:
		s["minProperties"] = g.r.IntN(3)
		s["maxProperties"] = g.r.IntN(4)
	case 5:
		s["dependentRequired"] = map[string]any{g.pick(validatorNames): []any{g.pick(validatorNames)}}
	case 6:
		s["unevaluatedProperties"] = []any{false, g.schema(depth + 1)}[g.r.IntN(2)]
	}
}

func (g validatorGen) array(s map[string]any, depth int) {
	switch g.r.IntN(6) {
	case 0:
		s["prefixItems"] = g.list(depth)
		if g.chance(2) {
			s["items"] = g.schema(depth + 1)
		}
	case 1:
		s["items"] = false
		s["prefixItems"] = g.list(depth)
	default:
		s["items"] = g.schema(depth + 1)
	}
	if g.chance(4) {
		s["minItems"] = g.r.IntN(3)
	}
	if g.chance(4) {
		s["maxItems"] = 1 + g.r.IntN(3)
	}
	if g.chance(6) {
		s["uniqueItems"] = true
	}
	if g.chance(6) {
		s["contains"] = g.schema(depth + 1)
		if g.chance(2) {
			s["minContains"] = g.r.IntN(3)
		}
		if g.chance(3) {
			s["maxContains"] = 1 + g.r.IntN(2)
		}
	}
	if g.chance(8) {
		s["unevaluatedItems"] = []any{false, g.schema(depth + 1)}[g.r.IntN(2)]
	}
}

func (g validatorGen) extras(s map[string]any, depth int) {
	switch g.r.IntN(7) {
	case 0:
		s["not"] = g.schema(depth + 1)
	case 1:
		s["if"] = g.schema(depth + 1)
		s["then"] = g.schema(depth + 1)
		if g.chance(2) {
			s["else"] = g.schema(depth + 1)
		}
	case 2:
		s["enum"] = []any{g.scalar(), g.scalar(), g.scalar()}
	case 3:
		s["const"] = g.scalar()
	case 4:
		s["default"] = g.scalar()
	case 5:
		s["description"] = "described"
	default:
		s["dependentSchemas"] = map[string]any{g.pick(validatorNames): g.schema(depth + 1)}
	}
}

func (g validatorGen) reference(s map[string]any, depth int) {
	switch g.r.IntN(5) {
	case 0:
		s["$defs"] = map[string]any{"n": g.schema(depth + 1)}
		s["$ref"] = "#/$defs/n"
	case 1:
		s["$defs"] = map[string]any{"n": g.schema(depth + 1)}
		s["properties"] = map[string]any{"a": map[string]any{"$ref": "#/$defs/n"}, "b": map[string]any{"$ref": "#/$defs/n"}}
		s["type"] = "object"
	case 2:
		// A tree that refers to itself.
		s["type"] = "object"
		s["properties"] = map[string]any{"a": g.schema(depth + 2), "next": map[string]any{"$ref": "#"}}
	case 3:
		// A dynamic reference to a dynamic anchor, with and without the anchor in the referring schema.
		s["$dynamicAnchor"] = "node"
		s["type"] = "object"
		s["properties"] = map[string]any{"a": g.schema(depth + 2), "kid": map[string]any{"$dynamicRef": "#node"}}
		if g.chance(2) {
			s["$defs"] = map[string]any{"leaf": map[string]any{"$dynamicAnchor": "node", "type": g.pick(validatorTypes)}}
			s["properties"].(map[string]any)["leaf"] = map[string]any{"$ref": "#/$defs/leaf"}
		}
	default:
		s["$defs"] = map[string]any{"s": map[string]any{"$dynamicAnchor": "x", "type": g.pick(validatorTypes)}}
		s["properties"] = map[string]any{"a": map[string]any{"$dynamicRef": "#x"}, "b": map[string]any{"$ref": "#/$defs/s"}}
		s["type"] = "object"
	}
}

// value draws a value near the schema: one that fits, one a coercion would fit, or one that does not.
func (g validatorGen) value(schema any, depth int) any {
	s, ok := schema.(map[string]any)
	if !ok || depth > 4 || g.chance(12) {
		if g.chance(3) {
			return g.noise(depth)
		}
		return g.scalar()
	}
	var raw any
	switch {
	case s["const"] != nil && g.chance(2):
		raw = s["const"]
	case s["enum"] != nil && g.chance(2):
		list := s["enum"].([]any)
		raw = list[g.r.IntN(len(list))]
	case s["anyOf"] != nil || s["oneOf"] != nil || s["allOf"] != nil:
		for _, key := range []string{"anyOf", "oneOf", "allOf"} {
			if list, ok := s[key].([]any); ok {
				raw = g.value(list[g.r.IntN(len(list))], depth+1)
			}
		}
	default:
		raw = g.byType(s, depth)
	}
	// Dress the value as a loosely typed caller would.
	switch g.r.IntN(9) {
	case 0:
		switch v := raw.(type) {
		case float64, int:
			b, _ := json.Marshal(v)
			return string(b)
		case bool:
			if v {
				return "true"
			}
			return "false"
		}
	case 1:
		if _, ok := raw.([]any); !ok && raw != nil {
			return []any{raw}
		}
	case 2:
		if list, ok := raw.([]any); ok && len(list) == 1 {
			return list[0]
		}
	case 3:
		if raw == nil && g.chance(2) {
			return map[string]any{}
		}
	}
	return raw
}

func (g validatorGen) noise(depth int) any {
	if depth > 3 || g.chance(2) {
		return g.scalar()
	}
	if g.chance(2) {
		return []any{g.scalar(), g.scalar()}
	}
	return map[string]any{g.pick(validatorNames): g.scalar()}
}

func (g validatorGen) byType(s map[string]any, depth int) any {
	kind, _ := s["type"].(string)
	if list, ok := s["type"].([]any); ok && len(list) > 0 {
		kind, _ = list[g.r.IntN(len(list))].(string)
	}
	if kind == "" {
		if s["properties"] != nil {
			kind = "object"
		} else if s["items"] != nil || s["prefixItems"] != nil {
			kind = "array"
		} else {
			return g.scalar()
		}
	}
	switch kind {
	case "string":
		return g.pick(validatorStrings)
	case "number", "integer":
		return validatorNumbers[g.r.IntN(len(validatorNumbers))]
	case "boolean":
		return g.chance(2)
	case "null":
		return nil
	case "array":
		var out []any
		n := g.r.IntN(4)
		for i := 0; i < n; i++ {
			if prefix, ok := s["prefixItems"].([]any); ok && i < len(prefix) {
				out = append(out, g.value(prefix[i], depth+1))
			} else {
				out = append(out, g.value(s["items"], depth+1))
			}
		}
		if out == nil {
			out = []any{}
		}
		return out
	}
	out := map[string]any{}
	props, _ := s["properties"].(map[string]any)
	// Sorted, so the same seed draws the same corpus on every run.
	for _, name := range slices.Sorted(maps.Keys(props)) {
		sub := props[name]
		if g.chance(4) {
			continue
		}
		out[name] = g.value(sub, depth+1)
	}
	if g.chance(6) {
		out[g.pick(validatorNames)] = g.scalar()
	}
	if s["additionalProperties"] != nil && g.chance(2) {
		out["zz"] = g.scalar()
	}
	return out
}

// shortened keeps the failures of a validation message whole and the arguments it repeats as a digest, so the file
// stays small; the layout of those arguments has its own tests.
func shortened(message string) string {
	failures, received, found := strings.Cut(message, "\n\nReceived arguments:\n")
	if !found {
		return message
	}
	sum := sha256.Sum256([]byte(received))
	return failures + "\n#" + hex.EncodeToString(sum[:8])
}

// TestRustValidatorGolden writes what pi-schema answers to random schemas and arguments (the way PiG validates a tool
// call: coerce, check, explain) and compares it with the file the Rust server's validator is tested against.
func TestRustValidatorGolden(t *testing.T) {
	g := validatorGen{r: rand.New(rand.NewPCG(14, 2026))}
	cases := make([][4]any, 0, validatorCases)
	for len(cases) < validatorCases {
		schema := g.schema(0)
		text, err := json.Marshal(schema)
		if err != nil {
			t.Fatal(err)
		}
		for n := 0; n < 2 && len(cases) < validatorCases; n++ {
			arg, err := json.Marshal(g.value(schema, 0))
			if err != nil {
				t.Fatal(err)
			}
			out, verr := ai.ValidateToolArgumentsJSON("tool", text, arg)
			if verr != nil {
				cases = append(cases, [4]any{string(text), string(arg), 0, shortened(verr.Error())})
			} else {
				cases = append(cases, [4]any{string(text), string(arg), 1, string(out)})
			}
		}
	}
	var buffer bytes.Buffer
	encoder := json.NewEncoder(&buffer)
	encoder.SetEscapeHTML(false)
	if err := encoder.Encode(cases); err != nil {
		t.Fatal(err)
	}
	var valid, failed, broken int
	for _, c := range cases {
		switch {
		case c[2] == 1:
			valid++
		case strings.HasPrefix(c[3].(string), "Validation failed"):
			failed++
		default:
			broken++
		}
	}
	t.Logf("%d cases: %d valid, %d rejected, %d other errors", len(cases), valid, failed, broken)
	path := filepath.Join("..", "..", "rust", "server", "src", "octet", "codemode", "validate_golden.json")
	if os.Getenv("POLYMUX_VALIDATOR_WRITE") == "1" {
		if err := os.WriteFile(path, buffer.Bytes(), 0o644); err != nil {
			t.Fatal(err)
		}
		return
	}
	saved, err := os.ReadFile(path)
	if err != nil {
		t.Fatal(err)
	}
	if !bytes.Equal(saved, buffer.Bytes()) {
		t.Fatal("the file no longer matches pi-schema's answers; rewrite it with POLYMUX_VALIDATOR_WRITE=1")
	}
}
