#!/usr/bin/env python3
"""Writes the provider parity corpus: apps/rust/providers/tests/cases.json.

The Go package on the golang branch replays this corpus into go-golden.json (see
golang:apps/server/internal/providers/golden_test.go); the Rust crate replays it
the same way and compares. Re-run this script only to add cases; both ports read
the same file.
"""

import json
import os

OUT = os.path.join(os.path.dirname(os.path.dirname(os.path.abspath(__file__))),
                   "apps", "rust", "providers", "tests", "cases.json")

BUILTIN_IDS = [
    "amazon-bedrock", "ant-ling", "anthropic", "azure", "baseten", "cerebras",
    "cloudflare-ai-gateway", "cloudflare-workers-ai", "deepseek", "fireworks",
    "github-copilot", "google", "google-vertex", "groq", "huggingface",
    "kimi-coding", "meta", "minimax", "minimax-cn", "mistral", "moonshotai",
    "moonshotai-cn", "nvidia", "openai", "openai-codex", "opencode",
    "opencode-go", "openrouter", "qwen-token-plan", "qwen-token-plan-cn",
    "qwen-token-plan-individual", "radius", "together", "vercel-ai-gateway",
    "xai", "xiaomi", "xiaomi-token-plan-ams", "xiaomi-token-plan-cn",
    "xiaomi-token-plan-sgp", "zai", "zai-coding-cn",
]


def model(mid, tags=(), enabled=False, window=0, reasoning=None):
    out = {"id": mid, "tags": list(tags), "enabled": enabled}
    if window:
        out["contextWindow"] = window
    if reasoning is not None:
        out["reasoning"] = list(reasoning)
    return out


def provider(pid, kind="deepseek", name="", enabled=True, order=0, models=None,
             connections=None, headers=None, base_url="", session=""):
    out = {"id": pid, "type": kind, "name": name, "enabled": enabled, "order": order,
           "models": models if models is not None else [],
           "connections": connections if connections is not None else []}
    if headers:
        out["headers"] = headers
    if base_url:
        out["baseURL"] = base_url
    if session:
        out["sessionHeader"] = session
    return out


def connection(cid, name="", enabled=True, status="", key_hint=""):
    out = {"id": cid, "name": name, "enabled": enabled}
    if status:
        out["status"] = status
    if key_hint:
        out["keyHint"] = key_hint
    return out


def fresh(name, kind="api_key", key="", env=None, refresh="", access="", expires=0,
          project="", account="", enterprise="", scope="", available=None,
          gateway=None, extras=None):
    out = {"name": name, "type": kind, "key": key}
    if env is not None:
        out["env"] = env
    if refresh:
        out["refresh"] = refresh
    if access:
        out["access"] = access
    if expires:
        out["expires"] = expires
    if project:
        out["projectId"] = project
    if account:
        out["accountId"] = account
    if enterprise:
        out["enterpriseUrl"] = enterprise
    if scope:
        out["scope"] = scope
    if available is not None:
        out["availableModelIds"] = available
    if gateway is not None:
        out["gatewayConfig"] = gateway
    if extras is not None:
        out["extras"] = extras
    return out


def codec(name, doc):
    return {"name": name, "doc": doc}


def credential(kind="api_key", key="", env=None, extra=0, refresh="", access="",
               expires=0, project="", account="", enterprise="", scope="",
               available=None, gateway=None):
    out = {"type": kind, "key": key, "extra": extra}
    if env is not None:
        out["env"] = env
    if refresh:
        out["refresh"] = refresh
    if access:
        out["access"] = access
    if expires:
        out["expires"] = expires
    if project:
        out["projectId"] = project
    if account:
        out["accountId"] = account
    if enterprise:
        out["enterpriseUrl"] = enterprise
    if scope:
        out["scope"] = scope
    if available:
        out["availableModelIds"] = available
    if gateway:
        out["gatewayConfig"] = gateway
    return out


corpus = {
    "kinds": sorted(set(BUILTIN_IDS + [
        "gemini", "google", "custom", "ollama", "lmstudio", "elevenlabs",
        "openai-codex", "azure", "radius", "ant-ling", "", "unknown", "OpenAI",
        "OPENAI", "gemini ", " google",
    ])),

    "keyHint": [
        "", "a", "abcd", "123456789012", "1234567890123", "abcd-private-wxyz",
        "short-key", "sk-proj-\u4f60\u597d\u4e16\u754c-private-\u518d\u89c1\u670b\u53cb",
        "\U0001f600\U0001f601\U0001f602key\U0001f603\U0001f604\U0001f605\U0001f606",
        "éxtra wide characters here", "line\nbreak inside", "tab\tinside\there",
        "quote\"and\\slash inside value", "a" * 100, "  spaces  around  ",
        "combining é vs é prefix", "\u0000\u0001nul bytes at the start",
    ],

    "hashes": [
        "", "abc", "com.polymux.provider/p1", "settings:one#auth",
        "\u4f60\u597d\u4e16\u754c", "x" * 55, "x" * 56, "x" * 63, "x" * 64,
        "x" * 65, "x" * 119, "x" * 120, "/var/folders/b4/polymux/data",
        "z" * 1000,
    ],

    "keychains": [
        {"dir": "/tmp/polymux-data", "id": "p1"},
        {"dir": "/tmp/polymux-data/", "id": "p1"},
        {"dir": "/tmp//polymux-data", "id": "p1"},
        {"dir": "/tmp/polymux/./data", "id": "p1"},
        {"dir": "/tmp/polymux/other/../data", "id": "p1"},
        {"dir": "/tmp/polymux-data", "id": "settings:one#auth"},
        {"dir": "/tmp/polymux-data", "id": "p1~0011223344556677"},
        {"dir": "/tmp/polymux-data", "id": ""},
        {"dir": "/tmp/polymux-data", "id": "\u4f60\u597d"},
        {"dir": "/private/tmp/polymux-data", "id": "p1"},
    ],

    "migrate": [
        {"name": "two-accounts-and-two-custom", "providers": [
            provider("one", "deepseek", "Work", True, 0, [model("shared", ["text"], True)]),
            provider("mine", "custom", "Mine", True, 1),
            provider("two", "deepseek", "Personal", False, 2,
                     [model("shared", ["text"], True), model("extra", [], True)]),
            provider("also", "custom", "Also", True, 3),
        ]},
        {"name": "already-migrated-stays", "providers": [
            provider("p", "deepseek", "DeepSeek", True, 0,
                     connections=[connection("p", "Work", True)]),
        ]},
        {"name": "legacy-joins-migrated-type", "providers": [
            provider("p", "deepseek", "DeepSeek", True, 0,
                     connections=[connection("p", "Work", True)]),
            provider("q", "deepseek", "Second", True, 1),
        ]},
        {"name": "standalone-duplicates", "providers": [
            provider("o1", "ollama", "Local", True, 0),
            provider("o2", "ollama", "Lab", False, 1),
            provider("l1", "lmstudio", "Studio", True, 2),
            provider("c1", "custom", "Proxy", True, 3),
        ]},
        {"name": "tied-orders-keep-list-order", "providers": [
            provider("a", "deepseek", "A", True, 4),
            provider("b", "openai", "B", True, 4),
            provider("c", "anthropic", "C", True, 4),
            provider("d", "deepseek", "D", True, 4),
        ]},
        {"name": "reversed-orders", "providers": [
            provider("late", "deepseek", "Late", True, 9),
            provider("early", "deepseek", "Early", True, -3),
            provider("middle", "groq", "Middle", True, 0),
        ]},
        {"name": "both-off-merge-ready", "providers": [
            provider("a", "deepseek", "A", False, 0),
            provider("b", "deepseek", "B", False, 1),
        ]},
        {"name": "off-then-on-merge", "providers": [
            provider("a", "groq", "A", False, 0),
            provider("b", "groq", "B", True, 1),
        ]},
        {"name": "catalogue-type-merges", "providers": [
            provider("e1", "elevenlabs", "Voice", True, 0,
                     [model("scribe_v3", ["stt"], True)]),
            provider("e2", "elevenlabs", "Backup", True, 1,
                     [model("scribe_v3", ["stt"], True), model("eleven_v4", ["tts"], True)]),
        ]},
        {"name": "unknown-type-merges", "providers": [
            provider("u1", "bogus", "One", True, 0),
            provider("u2", "bogus", "Two", True, 1),
        ]},
        {"name": "duplicate-ids-remap", "providers": [
            provider("same", "deepseek", "First", True, 0),
            provider("same", "deepseek", "Second", True, 1),
        ]},
        {"name": "migrated-and-legacy-mixed", "providers": [
            provider("legacy", "openai", "Legacy", True, 0),
            provider("modern", "anthropic", "Anthropic", True, 1,
                     connections=[connection("modern", "Key", True),
                                  connection("modern~1", "Second", False)]),
            provider("legacy2", "openai", "Legacy two", False, 2),
        ]},
        {"name": "models-union-order", "providers": [
            provider("a", "xai", "A", True, 0,
                     [model("grok-4.7", ["text", "vision"], True), model("only-a", ["image-gen"], True)]),
            provider("b", "xai", "B", True, 1,
                     [model("grok-4.7", ["text"], False), model("only-b", ["text"], True)]),
        ]},
        {"name": "single-provider-untouched", "providers": [
            provider("solo", "anthropic", "Anthropic", True, 7,
                     [model("claude-opus-4-8", ["text", "vision"], True)],
                     headers={"X-Test": "yes"}, base_url="https://example.test/v1",
                     session="X-Session"),
        ]},
    ],

    "connections": [
        {"name": "one-enabled", "provider": provider("p", enabled=True, connections=[
            connection("p"), connection("p~2", "Key", True)])},
        {"name": "provider-off", "provider": provider("p", enabled=False, connections=[
            connection("p", "", True)])},
        {"name": "no-connections", "provider": provider("p", enabled=True)},
        {"name": "all-off", "provider": provider("p", enabled=True, connections=[
            connection("p"), connection("p~2")])},
        {"name": "middle-enabled", "provider": provider("p", enabled=True, connections=[
            connection("p~1", "A", False), connection("p~2", "B", True),
            connection("p~3", "C", True)])},
        {"name": "first-enabled-wins", "provider": provider("p", enabled=True, connections=[
            connection("p~9", "Nine", True), connection("p~1", "One", True)])},
        {"name": "status-carried", "provider": provider("p", enabled=True, connections=[
            connection("p~1", "One", True, "rate-limited", "abcd••••wxyz")])},
    ],

    "names": [
        {"name": "none-yet", "label": "API key", "provider": provider("p")},
        {"name": "gap-in-names", "label": "API key", "provider": provider("p", connections=[
            connection("a", "API key 2", True)])},
        {"name": "account-label", "label": "Google", "provider": provider("p", connections=[
            connection("a", "Google 1", True), connection("b", "Google 3", True)])},
        {"name": "empty-label", "label": "", "provider": provider("p", connections=[
            connection("a", " 1", True)])},
        {"name": "off-provider", "label": "API key", "provider": provider("p", enabled=False, connections=[
            connection("a", "API key 1", False)])},
    ],

    "levels": [
        {"name": "builtin-and-unlisted", "providers": [
            provider("p", "deepseek", "DeepSeek", True, 0,
                     [model("deepseek-v4-pro"), model("unlisted")])]},
        {"name": "local-server", "providers": [
            provider("p", "custom", "Mine", True, 0, [model("local")])]},
        {"name": "declared-levels-kept", "providers": [
            provider("p", "custom", "Mine", True, 0,
                     [model("local", reasoning=["low", "medium", "xhigh"])])]},
        {"name": "gemini-name", "providers": [
            provider("p", "gemini", "Gemini", True, 0,
                     [model("gemini-3.8-flash"), model("gemini-embedding-001")])]},
        {"name": "empty-replaced", "providers": [
            provider("p", "ollama", "Local", True, 0, [model("llama", reasoning=[])])]},
        {"name": "catalogue-and-builtin", "providers": [
            provider("p", "anthropic", "Anthropic", True, 0,
                     [model("claude-opus-4-8", reasoning=["off"])]),
            provider("e", "elevenlabs", "ElevenLabs", True, 1,
                     [model("scribe_v3", ["stt"], True)]),
            provider("u", "bogus", "Unknown", True, 2, [model("m")])]},
    ],

    "modelLists": [
        {"name": "openai-fresh", "provider": "openai", "credential": "nil", "previous": []},
        {"name": "openai-key", "provider": "openai", "credential": "api_key", "previous": []},
        {"name": "openai-oauth", "provider": "openai", "credential": "oauth", "previous": []},
        {"name": "anthropic-fresh", "provider": "anthropic", "credential": "api_key", "previous": []},
        {"name": "gemini-fresh", "provider": "gemini", "credential": "nil", "previous": []},
        {"name": "google-type", "provider": "google", "credential": "api_key", "previous": []},
        {"name": "xai-image-gen-kept", "provider": "xai", "credential": "api_key", "previous": [
            model("grok-4.7", ["text", "image-gen"], True)]},
        {"name": "deepseek-earlier-off", "provider": "deepseek", "credential": "nil", "previous": [
            model("deepseek-v4-pro", ["text"], False)]},
        {"name": "media-models-survive", "provider": "openai", "credential": "api_key", "previous": [
            model("gpt-image-1", ["image-gen"], True),
            model("gpt-4o-transcribe", ["stt"], True),
            model("text-embedding-3-small", ["embed"], True),
            model("gpt-4o-chat-only", ["text"], True)]},
        {"name": "duplicates-in-previous", "provider": "deepseek", "credential": "nil", "previous": [
            model("deepseek-v4-pro", ["text"], False),
            model("deepseek-v4-pro", ["text", "vision"], True)]},
        {"name": "context-window-refreshed", "provider": "groq", "credential": "api_key", "previous": [
            model("openai/gpt-oss-120b", ["text"], True, window=12345)]},
        {"name": "unknown-earlier-media", "provider": "groq", "credential": "nil", "previous": [
            model("retired-tts", ["tts"], True), model("retired-text", ["text"], True)]},
        {"name": "copilot-filtered-api-key", "provider": "github-copilot", "credential": "api_key",
         "previous": []},
        {"name": "copilot-filtered-nil", "provider": "github-copilot", "credential": "nil",
         "previous": []},
        {"name": "copilot-filtered-oauth", "provider": "github-copilot", "credential": "oauth",
         "previous": []},
        {"name": "bedrock-key", "provider": "amazon-bedrock", "credential": "api_key",
         "previous": []},
        {"name": "empty-type-credential", "provider": "openai", "credential": "empty",
         "previous": []},
        {"name": "tags-order-preserved", "provider": "anthropic", "credential": "api_key",
         "previous": [model("claude-opus-4-8", ["vision", "image-gen", "text"], True)]},
    ],

    "credentials": [
        {"name": "short-key", "steps": [
            {"modify": credential(key="a-key")}, {"read": True}, {"describe": "one"},
            {"prefixed": "settings:one"}, {"delete": "one"}, {"describe": "one"}, {"read": True}]},
        {"name": "long-unicode-key", "steps": [
            {"modify": credential(key="\u4f60\u597d" * 400)}, {"read": True}, {"describe": "one"},
            {"delete": "one"}]},
        {"name": "key-at-chunk-edge", "steps": [
            {"modify": credential(key="k" * 1500)}, {"read": True}, {"describe": "one"}]},
        {"name": "key-over-chunk-edge", "steps": [
            {"modify": credential(key="k" * 1501)}, {"read": True}, {"describe": "one"},
            {"delete": "one"}]},
        {"name": "key-splitting-a-character", "steps": [
            {"modify": credential(key=("a" * 1499) + "\u4f60" + "b" * 20)}, {"read": True}]},
        {"name": "sign-in-round-trip", "steps": [
            {"modify": credential(kind="oauth", refresh="refresh", access="tok" * 5000,
                                  expires=123)},
            {"read": True}, {"describe": "one"},
            {"delete": "one"}, {"read": True}]},
        {"name": "sign-in-then-key-then-env", "steps": [
            {"modify": credential(kind="oauth", access="access", refresh="refresh", expires=42)},
            {"read": True},
            {"modify": credential(key="replacement-key")}, {"read": True},
            {"modify": credential(env={"GOOGLE_CLOUD_PROJECT": "project"})}, {"read": True},
            {"describe": "one"}, {"delete": "one"}]},
        {"name": "credential-with-extra", "steps": [
            {"modify": credential(key="short", extra=1)}, {"read": True},
            {"modify": credential(key="short")}, {"read": True}]},
        {"name": "credential-with-raw-fields", "steps": [
            {"modify": credential(kind="oauth", access="a",
                                  available='["a","b"]',
                                  gateway='{"tiers":["a"],"n":1.5}')},
            {"read": True}, {"modify": credential(key="later")}, {"read": True}]},
        {"name": "all-fields", "steps": [
            {"modify": credential(kind="oauth", key="k", env={"B": "2", "A": "1"},
                                  refresh="r", access="a", expires=9, project="p",
                                  account="acct", enterprise="https://ent.test",
                                  scope="chat read")},
            {"read": True}]},
        {"name": "empty-credential", "steps": [
            {"modify": credential(kind="")}, {"read": True}, {"describe": "one"}]},
        {"name": "html-in-a-value", "steps": [
            {"modify": credential(kind="oauth", access="a<b>&c", refresh="\u2028x")},
            {"read": True}]},
        {"name": "seed-bare-key-then-sign-in", "seed": {"one": "legacy-key"}, "steps": [
            {"read": True}, {"describe": "one"},
            {"modify": credential(kind="oauth", access="a", refresh="r")},
            {"read": True}]},
        {"name": "fail-first-write", "failAt": 1, "steps": [
            {"modify": credential(kind="oauth", access="z" * 4000)}]},
        {"name": "fail-second-write", "failAt": 2, "steps": [
            {"modify": credential(kind="oauth", access="z" * 4000)}]},
        {"name": "fail-last-chunk", "failAt": 4, "steps": [
            {"modify": credential(kind="oauth", access="z" * 4000)}]},
        {"name": "fail-publish", "failAt": 5, "steps": [
            {"modify": credential(kind="oauth", access="z" * 4000)}]},
        {"name": "fail-then-retry", "failAt": 2, "steps": [
            {"modify": credential(kind="oauth", access="z" * 4000, refresh="new")},
            {"resetWrites": True},
            {"modify": credential(kind="oauth", access="y" * 4000, refresh="retry")},
            {"read": True}]},
        {"name": "manifest-generation-bad", "seed": {
            "one#auth": "zz23456789abcdef:1"}, "steps": [
            {"read": True}, {"delete": "one"}]},
        {"name": "manifest-count-bad", "seed": {"one#auth": "0123456789abcdef:0"},
         "steps": [{"read": True}, {"delete": "one"}]},
        {"name": "manifest-no-colon", "seed": {"one#auth": "0123456789abcdef"},
         "steps": [{"read": True}, {"delete": "one"}]},
        {"name": "manifest-uppercase-generation", "seed": {
            "one#auth": "ABCDEF0123456789:1",
            "one#auth.ABCDEF0123456789.0": '{"type":"api_key","key":"up-case"}'},
         "steps": [{"read": True}, {"describe": "one"}]},
        {"name": "manifest-missing-chunk", "seed": {
            "one#auth": "0123456789abcdef:2",
            "one#auth.0123456789abcdef.0": '{"type":"api_key","key":"k"}'},
         "steps": [{"read": True}]},
        {"name": "manifest-broken-json", "seed": {
            "one#auth": "0123456789abcdef:1",
            "one#auth.0123456789abcdef.0": "{not json"}, "steps": [{"read": True}]},
        {"name": "manifest-wrong-types", "seed": {
            "one#auth": "0123456789abcdef:1",
            "one#auth.0123456789abcdef.0": '{"type":3}'}, "steps": [{"read": True}]},
        {"name": "manifest-null-document", "seed": {
            "one#auth": "0123456789abcdef:1",
            "one#auth.0123456789abcdef.0": "null"}, "steps": [{"read": True}, {"describe": "one"}]},
        {"name": "manifest-case-folded-fields", "seed": {
            "one#auth": "0123456789abcdef:1",
            "one#auth.0123456789abcdef.0":
                '{"TYPE":"api_key","Key":"folded","EXPIRES":0}'},
         "steps": [{"read": True}, {"describe": "one"}]},
        {"name": "empty-value-secret", "seed": {"one": ""}, "steps": [
            {"read": True}, {"describe": "one"}, {"delete": "one"}]},
        {"name": "delete-nothing", "steps": [{"delete": "gone"}, {"read": True}]},
    ],

    "codecs": [
        # Non-object and malformed documents.
        codec("null", "null"),
        codec("array", "[]"),
        codec("array-values", "[1,2]"),
        codec("true", "true"),
        codec("number", "3"),
        codec("string", '"hi"'),
        codec("empty-object", "{}"),
        codec("empty-with-space", " \n\t "),
        codec("truncated", "{"),
        codec("truncated-object", '{"type":"api_key"'),
        codec("not-json", "{not json"),
        codec("trailing-garbage", '{"type":"api_key"}}'),
        codec("bad-escape", '{"a":"\\x"}'),
        codec("leading-space-ok", '  {"type":"api_key","key":"k"}'),
        codec("double-negated", "--3"),
        codec("nul-in-string", '{"type":"api_key","key":"a\\u0000b"}'),
        # Case-folded names are never typed.
        codec("folded-names", '{"TYPE":"api_key","Key":"folded","EXPIRES":0}'),
        codec("title-type", '{"Type":"oauth"}'),
        codec("title-key", '{"Key":"k","type":"api_key"}'),
        codec("snake-key", '{"api_key":"k"}'),
        # Type discriminators.
        codec("oauth-empty", '{"type":"oauth"}'),
        codec("number-type", '{"type":3,"expires":1}'),
        codec("bool-type", '{"type":true}'),
        codec("upper-oauth", '{"type":"OAUTH"}'),
        codec("string-number-type", '{"type":"3"}'),
        codec("null-type", '{"type":null,"key":"k"}'),
        codec("duplicate-type", '{"type":"api_key","type":"oauth"}'),
        codec("legacy-apikey", '{"apiKey":"x","type":"api_key"}'),
        # Typed field mismatches (error text is recorded, kinds compared).
        codec("key-number", '{"key":3}'),
        codec("env-number", '{"env":3}'),
        codec("env-value-number", '{"env":{"q":3}}'),
        codec("env-value-array", '{"env":{"q":[1],"r":2}}'),
        codec("key-and-env-bad", '{"key":3,"env":4}'),
        codec("scope-object", '{"scope":{}}'),
        codec("refresh-array", '{"refresh":[[]]}'),
        codec("key-bad-before-type", '{"type":3,"key":4}'),
        codec("raw-available", '{"availableModelIds":5}'),
        codec("raw-gateway", '{"gatewayConfig":"x"}'),
        codec("null-available", '{"availableModelIds":null,"type":"api_key"}'),
        codec("null-gateway", '{"gatewayConfig":null,"type":"api_key","key":"k"}'),
        codec("strict-oauth-access", '{"type":"oauth","access":3}'),
        # Expires on api-key credentials.
        codec("key-expires-nine", '{"type":"api_key","expires":9,"key":"k"}'),
        codec("key-expires-zero", '{"type":"api_key","expires":0}'),
        codec("key-expires-minus-zero", '{"type":"api_key","expires":-0}'),
        codec("key-expires-e-two", '{"type":"api_key","expires":1e2}'),
        codec("key-expires-one-zero", '{"type":"api_key","expires":1.0}'),
        codec("key-expires-string", '{"type":"api_key","expires":"5"}'),
        codec("key-expires-fraction", '{"type":"api_key","expires":1.5}'),
        codec("key-expires-big-e", '{"type":"api_key","expires":1e21}'),
        codec("key-expires-neg-inf", '{"type":"api_key","expires":-1e400}'),
        codec("key-expires-inf", '{"type":"api_key","expires":1e400}'),
        codec("key-expires-over-safe", '{"type":"api_key","expires":9007199254740993}'),
        codec("key-expires-u64", '{"type":"api_key","expires":18446744073709551615}'),
        codec("key-expires-max-i64", '{"type":"api_key","expires":9223372036854775807}'),
        codec("key-expires-true", '{"type":"api_key","expires":true}'),
        codec("key-expires-null", '{"type":"api_key","expires":null}'),
        codec("key-expires-object", '{"type":"api_key","expires":{"deep":1},"key":"k"}'),
        codec("key-expires-array", '{"type":"api_key","expires":[1]}'),
        codec("key-expires-string-one-zero", '{"type":"api_key","expires":"1.0"}'),
        # Expires on oauth credentials (retained values re-spell through JSON.stringify).
        codec("oauth-expires-five", '{"type":"oauth","expires":5}'),
        codec("oauth-expires-minus-zero", '{"type":"oauth","expires":-0}'),
        codec("oauth-expires-e-two", '{"type":"oauth","expires":1e2}'),
        codec("oauth-expires-one-zero", '{"type":"oauth","expires":1.0}'),
        codec("oauth-expires-fraction", '{"type":"oauth","expires":1.5}'),
        codec("oauth-expires-big-e", '{"type":"oauth","expires":1e21}'),
        codec("oauth-expires-inf", '{"type":"oauth","expires":1e400}'),
        codec("oauth-expires-neg-inf", '{"type":"oauth","expires":-1e400}'),
        codec("oauth-expires-over-safe", '{"type":"oauth","expires":9007199254740993}'),
        codec("oauth-expires-u64", '{"type":"oauth","expires":18446744073709551615}'),
        codec("oauth-expires-two-e60", '{"type":"oauth","expires":1152921504606846976}'),
        codec("oauth-expires-string-five", '{"type":"oauth","expires":"5"}'),
        codec("oauth-expires-string-space", '{"type":"oauth","expires":" 5 "}'),
        codec("oauth-expires-string-hex", '{"type":"oauth","expires":"0x10"}'),
        codec("oauth-expires-string-empty", '{"type":"oauth","expires":""}'),
        codec("oauth-expires-string-abc", '{"type":"oauth","expires":"abc"}'),
        codec("oauth-expires-true", '{"type":"oauth","expires":true}'),
        codec("oauth-expires-false", '{"type":"oauth","expires":false}'),
        codec("oauth-expires-null", '{"type":"oauth","expires":null}'),
        codec("oauth-expires-object", '{"type":"oauth","expires":{"deep":1},"aa":1}'),
        codec("oauth-expires-array", '{"type":"oauth","expires":[5]}'),
        codec("oauth-expires-empty-array", '{"type":"oauth","expires":[]}'),
        codec("oauth-expires-duplicate", '{"type":"oauth","expires":5,"expires":1.5}'),
        codec("oauth-expires-zero", '{"type":"oauth","expires":0}'),
        # OAuth removes api-key fields and non-string convenience values.
        codec("oauth-drops-key-env", '{"type":"oauth","key":"k","apiKey":"x","env":{"a":"1"}}'),
        codec("oauth-convenience", '{"type":"oauth","projectId":3,"accountId":"a","enterpriseUrl":[],"scope":"s"}'),
        codec("oauth-key-object", '{"type":"oauth","key":{"deep":1}}'),
        codec("oauth-empty-tokens", '{"type":"oauth","access":"","refresh":""}'),
        codec("oauth-empty-access", '{"type":"oauth","access":"","refresh":"r"}'),
        # Key order: decoded order retained, integer keys first, duplicates.
        codec("oauth-int-keys", '{"type":"oauth","expires":5,"2":"two","10":"ten"}'),
        codec("oauth-duplicate-int", '{"2":"a","type":"oauth","10":"b","2":"c"}'),
        codec("extras-then-key", '{"type":"api_key","aa":1,"key":"k"}'),
        codec("env-doc-order-extra", '{"type":"api_key","zz":1,"aa":2,"env":{"Q":"1"},"key":"k"}'),
        codec("env-unordered", '{"env":{"b":"1","a":"2"},"type":"api_key","key":"k"}'),
        codec("env-duplicate", '{"env":{"a":"1","b":"2","a":"3"},"type":"api_key"}'),
        codec("env-null", '{"env":null,"type":"api_key","key":"k"}'),
        codec("env-empty-doc", '{"env":{},"type":"api_key"}'),
        codec("duplicate-key", '{"key":"a","type":"x","key":"b"}'),
        codec("custom-all", '{"type":"custom","key":"k","zz":1,"aa":2,"env":{"Q":"1"}}'),
        codec("spacey", '{"type":"api_key" , "key" : "k" , "extra" : 1e21}'),
        codec("index-lookalikes", '{"2":"x","007":"y","01":"z","type":"api_key"}'),
        codec("max-index-key", '{"4294967294":"a","4294967295":"b","type":"api_key"}'),
        codec("empty-key", '{"":{"a":1},"":2,"type":"api_key"}'),
        codec("near-miss-name", '{"type":"api_key","key":"k","key2":"v2"}'),
        codec("oauth-then-extras", '{"type":"oauth","aa":1,"zz":2}'),
        codec("oauth-zz-first", '{"type":"oauth","zz":2,"aa":1}'),
        codec("oauth-fraction-extra", '{"type":"oauth","expires":1.5,"aa":1,"zz":2}'),
        # Raw token preservation in extras.
        codec("extra-verbatim-number", '{"type":"api_key","extra":1e21,"key":"k"}'),
        codec("extra-duplicate-inner", '{"type":"api_key","extra" : { "b" : 1.50 , "a" : 2 , "a" : 3 },"key":"k"}'),
        codec("extra-string-escapes", '{"type":"api_key","extra":"a\\u0026b\\u003cc\\u2028\\u0001\\u007f","key":"k"}'),
        codec("extra-html-chars", '{"type":"api_key","extra":"<x>& ","key":"k"}'),
        codec("extra-amp", '{"type":"api_key","extra":"a&b","key":"k"}'),
        codec("extra-lone-surrogate", '{"type":"api_key","extra":"\\ud800x","key":"k"}'),
        codec("unicode-key", '{"type":"api_key","é":"1","key":"k"}'),
        codec("extra-null", '{"type":"api_key","extra":null,"key":"k"}'),
        codec("extra-empty-object", '{"type":"api_key","extra":{},"key":"k"}'),
        # Typed strings re-encode with Go's escaping.
        codec("key-surrogate", '{"type":"api_key","key":"\\ud800"}'),
        codec("key-html-chars", '{"type":"api_key","key":"a<b>&c\\nd"}'),
        codec("key-unicode", '{"type":"api_key","key":"éü"}'),
        codec("key-del", '{"type":"api_key","key":"a\\u007fb"}'),
        codec("oauth-secret-chars", '{"type":"oauth","expires":"a\\u0026b","aa":1}'),
        # Canonicalize and compact escape policies.
        codec("oauth-expires-mixed-escape", '{"type":"oauth","expires":"a\\nb&<>"}'),
        codec("oauth-expires-raw-chars", '{"type":"oauth","expires":"<&> "}'),
        codec("oauth-expires-surrogate", '{"type":"oauth","expires":"\\ud800x"}'),
        codec("oauth-expires-key-order", '{"type":"oauth","expires":{"b":1,"1":2},"aa":1}'),
        codec("oauth-expires-nested-magic", '{"type":"oauth","expires":{"a":1.50,"b":1e21,"c":-0,"d":1e400}}'),
        codec("extra-raw-del", '{"type":"api_key","extra":"ab","key":"k"}'),
        codec("key-raw-sep", '{"type":"api_key","key":"a b"}'),
        codec("extra-nested-html", '{"type":"api_key","extra":{"n":"<x>&"},"key":"k"}'),
    ],

    "fresh": [
        fresh("plain-key", key="k"),
        fresh("key-and-env", key="k", env={"GOOGLE_CLOUD_PROJECT": "project"}),
        fresh("env-unordered-no-extras", key="k", env={"B": "2", "A": "1"}),
        fresh("env-and-extras", key="k", env={"B": "2", "A": "1"},
              extras={"x": "1", "availableModelIds": "[]"}),
        fresh("oauth-fresh-expires", kind="oauth", refresh="r", access="a", expires=5),
        fresh("oauth-fresh-no-expires", kind="oauth", access="a"),
        fresh("oauth-extras-int", kind="oauth", extras={"2": '"x"', "10": '"y"'}),
        fresh("oauth-shadow-type", kind="oauth", extras={"type": '"x"'}),
        fresh("custom-extras", kind="custom", extras={"b": "1", "a": "2"}),
        fresh("custom-extra-raw", kind="custom",
              extras={"nested": '{"text": "<&", "numbers": [1.50]}' }),
        fresh("custom-extras-int", kind="custom", extras={"10": '"x"', "2": '"y"'}),
        fresh("custom-extras-ordered", kind="custom",
              extras={"beta": "1", "alpha": "2", "gamma": "3"}),
        fresh("empty-type-extras", kind="", extras={"a": "1"}),
        fresh("shadow-key-extra", key="", extras={"key": '"k2"'}),
        fresh("shadow-expires-oauth", kind="oauth", expires=0,
              extras={"expires": "9"}),
        fresh("all-fields", kind="oauth", key="k", env={"B": "2", "A": "1"},
              refresh="r", access="a", expires=9, project="p", account="acct",
              enterprise="https://ent.test", scope="chat read"),
        fresh("available-gateway-no-extras", kind="custom",
              available="[]", gateway='{"a":1}'),
        fresh("oauth-available", kind="oauth", available="[]", access="a"),
        fresh("empty-env", key="k", env={}, extras={"x": "1"}),
        fresh("no-fields", kind=""),
        fresh("oauth-all-zero", kind="oauth"),
    ],

    "registry": [
        {"name": "valid-list", "providers": [
            provider("p2", "openai", "Test", True, 7,
                     [model("text", ["text", "vision"], True), model("off", [], False)],
                     connections=[connection("p2", "", True)],
                     headers={"X-Test": "yes"}, base_url="https://example.test/v1",
                     session="X-Session"),
            provider("disabled", "deepseek", "", False, 1)],
         "setKey": {"connection": "p2", "key": "p2-secret-never-persist"}},
        {"name": "empty-id", "providers": [provider("", "deepseek", "X", True, 0)]},
        {"name": "duplicate-id", "providers": [
            provider("a", "deepseek", "A", True, 0), provider("a", "groq", "B", True, 1)]},
        {"name": "authorization-header", "providers": [
            provider("a", "deepseek", "A", True, 0, headers={"Authorization": "secret"})]},
        {"name": "proxy-header-case", "providers": [
            provider("a", "deepseek", "A", True, 0, headers={"PROXY-Authorization": "s"})]},
        {"name": "x-api-key-header", "providers": [
            provider("a", "deepseek", "A", True, 0, headers={"X-API-Key": "s"})]},
        {"name": "api-key-header", "providers": [
            provider("a", "deepseek", "A", True, 0, headers={"api-key": "s"})]},
        {"name": "goog-key-header", "providers": [
            provider("a", "deepseek", "A", True, 0, headers={"x-goog-api-key": "s"})]},
        {"name": "harmless-header", "providers": [
            provider("a", "deepseek", "A", True, 0, headers={"X-Session-Id": "ok", "X-Test": "1"})],
         "setKey": {"connection": "a", "key": "k"}},
        {"name": "empty-list", "providers": []},
        {"name": "unknown-connection", "providers": [
            provider("a", "deepseek", "A", True, 0, connections=[connection("a", "", True)])],
         "setKey": {"connection": "missing", "key": "k"}},
    ],
}

os.makedirs(os.path.dirname(OUT), exist_ok=True)
with open(OUT, "w") as handle:
    json.dump(corpus, handle, indent=1, ensure_ascii=False, sort_keys=False)
    handle.write("\n")
print(f"wrote {OUT}: {len(json.dumps(corpus))} bytes")
