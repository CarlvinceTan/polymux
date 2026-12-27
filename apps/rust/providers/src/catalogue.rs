//! The provider tables `golang:apps/server/internal/providers` keeps, and the lookups
//! over them.

/// The reasoning levels an OpenAI-compatible endpoint takes before its model
/// declares its own.
pub const LOCAL_LEVELS: [&str; 4] = ["off", "low", "medium", "high"];

/// Types PiG doesn't serve; the empty list means model metadata or endpoint
/// discovery is required.
pub const CATALOGUE: &[(&str, &[&str])] = &[
    ("custom", &[]),
    ("elevenlabs", &["stt", "tts"]),
    ("lmstudio", &[]),
    ("ollama", &[]),
];

/// Preset IDs to default model IDs by capability; discovery presets have none.
pub const RECOMMENDED: &[(&str, &[(&str, &str)])] = &[
    (
        "anthropic",
        &[("text", "claude-opus-4-8"), ("vision", "claude-opus-4-8")],
    ),
    ("deepseek", &[("text", "deepseek-v4-pro")]),
    ("elevenlabs", &[("stt", "scribe_v3"), ("tts", "eleven_v4")]),
    (
        "gemini",
        &[
            ("text", "gemini-3.8-flash"),
            ("vision", "gemini-3.8-flash"),
            ("image-gen", "gemini-3.1-flash-image"),
            ("video-gen", "gemini-omni-1.2-flash"),
            ("stt", "gemini-3.8-flash"),
            ("tts", "gemini-3.8-flash-tts"),
            ("live", "gemini-3.8-live"),
            ("embed", "gemini-embedding-001"),
        ],
    ),
    (
        "openai",
        &[
            ("text", "gpt-6.2-sol"),
            ("vision", "gpt-6.2-sol"),
            ("image-gen", "gpt-image-2.6-flare"),
            ("stt", "gpt-transcribe"),
            ("tts", "gpt-4o-mini-tts"),
            ("live", "gpt-realtime"),
            ("embed", "text-embedding-3-small"),
        ],
    ),
    (
        "xai",
        &[
            ("text", "grok-4.7"),
            ("vision", "grok-4.7"),
            ("image-gen", "grok-imagine-image-2.0"),
        ],
    ),
];

/// The native generation each provider type supports.
pub const GENERATES: &[(&str, &[&str])] = &[
    ("gemini", &["image-gen", "video-gen"]),
    ("openai", &["image-gen"]),
];

/// Pi's default model for each provider, ported from PiG's
/// `DefaultModelPerProvider`.
pub const PREFERRED: &[(&str, &str)] = &[
    ("amazon-bedrock", "us.anthropic.claude-opus-4-6-v1"),
    ("ant-ling", "Ring-2.6-1T"),
    ("anthropic", "claude-opus-4-8"),
    ("openai", "gpt-6.2-sol"),
    ("azure", "gpt-5.4"),
    ("openai-codex", "gpt-6.2-sol"),
    ("radius", "balanced"),
    ("nvidia", "nvidia/nemotron-3.5-super-vl-120b-a12b"),
    ("deepseek", "deepseek-v4-pro"),
    ("google", "gemini-3.1-pro-preview"),
    ("google-vertex", "gemini-3.1-pro-preview"),
    ("github-copilot", "gpt-6.1-sol"),
    ("openrouter", "moonshotai/kimi-k2.6"),
    ("vercel-ai-gateway", "zai/glm-5.1"),
    ("xai", "grok-4.7"),
    ("groq", "openai/gpt-oss-120b"),
    ("cerebras", "gpt-oss-120b"),
    ("zai", "glm-5.3"),
    ("zai-coding-cn", "glm-5.3"),
    ("mistral", "devstral-medium-latest"),
    ("minimax", "MiniMax-M2.7"),
    ("minimax-cn", "MiniMax-M2.7"),
    ("moonshotai", "kimi-k2.6"),
    ("moonshotai-cn", "kimi-k2.6"),
    ("huggingface", "moonshotai/Kimi-K2.6"),
    ("fireworks", "accounts/fireworks/models/kimi-k3"),
    ("together", "moonshotai/Kimi-K3"),
    ("baseten", "zai-org/GLM-5.2"),
    ("opencode", "kimi-k2.6"),
    ("opencode-go", "kimi-k3"),
    ("kimi-coding", "kimi-for-coding"),
    ("meta", "muse-spark-1.3"),
    ("cloudflare-workers-ai", "@cf/moonshotai/kimi-k2.6"),
    (
        "cloudflare-ai-gateway",
        "workers-ai/@cf/moonshotai/kimi-k2.6",
    ),
    ("qwen-token-plan", "qwen3.7-max"),
    ("qwen-token-plan-cn", "qwen3.7-max"),
    ("qwen-token-plan-individual", "qwen3.8-max"),
    ("xiaomi", "mimo-v2.6-pro"),
    ("xiaomi-token-plan-cn", "mimo-v2.6-pro"),
    ("xiaomi-token-plan-ams", "mimo-v2.6-pro"),
    ("xiaomi-token-plan-sgp", "mimo-v2.6-pro"),
];

/// What auto fallbacks try after a provider's preferred model, best first.
pub const SUCCESSORS: &[(&str, &[&str])] = &[
    ("github-copilot", &["gpt-6-sol", "gpt-5.6-sol"]),
    ("openai", &["gpt-6.1-sol", "gpt-6-sol", "gpt-5.6-sol"]),
    ("openai-codex", &["gpt-6.1-sol", "gpt-6-sol", "gpt-5.6-sol"]),
];

fn lookup<'a>(table: &'a [(&'a str, &'a str)], key: &str) -> Option<&'a str> {
    table.iter().find(|(id, _)| *id == key).map(|(_, v)| *v)
}

/// The Settings type of a PiG provider: Gemini keeps its Polymux name, which
/// media and voice rely on.
pub fn settings_type(id: &str) -> &str {
    if id == "google" {
        return "gemini";
    }
    id
}

/// The PiG provider a Settings type names.
pub fn builtin_id(kind: &str) -> &str {
    if kind == "gemini" {
        return "google";
    }
    kind
}

/// The capability tags a Catalogue type lists, or `None` when PiG serves it.
pub fn catalogue(kind: &str) -> Option<&'static [&'static str]> {
    CATALOGUE
        .iter()
        .find(|(id, _)| *id == kind)
        .map(|(_, tags)| *tags)
}

/// The default models a preset lists, by capability.
pub fn recommended(kind: &str) -> &'static [(&'static str, &'static str)] {
    RECOMMENDED
        .iter()
        .find(|(id, _)| *id == kind)
        .map(|(_, list)| *list)
        .unwrap_or_default()
}

/// The capability PiG's recommended model for a type serves, if any.
pub fn recommended_model(kind: &str, tag: &str) -> Option<&'static str> {
    recommended(kind)
        .iter()
        .find(|(t, _)| *t == tag)
        .map(|(_, id)| *id)
}

/// The native generation a provider type supports.
pub fn generates(kind: &str) -> &'static [&'static str] {
    GENERATES
        .iter()
        .find(|(id, _)| *id == kind)
        .map(|(_, list)| *list)
        .unwrap_or_default()
}

/// The model Pi picks first for a Settings provider type, or empty when it has
/// none.
pub fn preferred(kind: &str) -> &str {
    lookup(PREFERRED, builtin_id(kind)).unwrap_or_default()
}

/// The models auto fallbacks may pick for a type, best first: its preferred model, then its successors.
pub fn preferences(kind: &str) -> Vec<&'static str> {
    let kind = builtin_id(kind);
    let first = PREFERRED
        .iter()
        .find(|(id, _)| *id == kind)
        .map(|(_, model)| *model);
    let rest = SUCCESSORS
        .iter()
        .find(|(id, _)| *id == kind)
        .map(|(_, models)| *models)
        .unwrap_or_default();
    first.into_iter().chain(rest.iter().copied()).collect()
}

/// Whether each provider of this type is its own server, so two of them are two
/// providers rather than two connections of one.
pub fn standalone(kind: &str) -> bool {
    matches!(kind, "custom" | "ollama" | "lmstudio")
}

/// A capability no chat model list covers.
pub fn media(tag: &str) -> bool {
    tag != "text" && tag != "vision"
}

/// What a stored key looks like in Settings: its first and last four characters.
pub fn key_hint(key: &str) -> String {
    let chars: Vec<char> = key.chars().collect();
    if chars.len() <= 12 {
        return "••••••••".to_owned();
    }
    let mut out: String = chars[..4].iter().collect();
    out.push_str("••••");
    out.extend(chars[chars.len() - 4..].iter());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tables_have_no_duplicate_keys() {
        for table in [
            CATALOGUE.iter().map(|(id, _)| *id).collect(),
            RECOMMENDED.iter().map(|(id, _)| *id).collect(),
            GENERATES.iter().map(|(id, _)| *id).collect(),
            PREFERRED.iter().map(|(id, _)| *id).collect(),
            SUCCESSORS.iter().map(|(id, _)| *id).collect(),
        ] {
            let names: Vec<&str> = table;
            let mut sorted = names.clone();
            sorted.sort_unstable();
            sorted.dedup();
            assert_eq!(sorted.len(), names.len(), "duplicate key in a table");
        }
    }

    #[test]
    fn names_map_both_ways() {
        assert_eq!(settings_type("google"), "gemini");
        assert_eq!(settings_type("openai"), "openai");
        assert_eq!(builtin_id("gemini"), "google");
        assert_eq!(builtin_id("openai"), "openai");
        assert_eq!(preferred("gemini"), preferred("google"));
    }

    #[test]
    fn preferences_start_with_the_preferred_model_and_never_repeat() {
        assert_eq!(
            preferences("openai"),
            ["gpt-6.2-sol", "gpt-6.1-sol", "gpt-6-sol", "gpt-5.6-sol"]
        );
        assert_eq!(preferences("gemini"), [preferred("gemini")]);
        assert!(preferences("custom").is_empty());
        for (kind, _) in SUCCESSORS {
            let all = preferences(kind);
            let mut unique = all.clone();
            unique.sort_unstable();
            unique.dedup();
            assert_eq!(unique.len(), all.len(), "{kind} repeats a model");
            assert!(
                !preferred(kind).is_empty(),
                "{kind} has successors but no preferred model"
            );
        }
    }

    #[test]
    fn hints() {
        assert_eq!(key_hint("abcd-private-wxyz"), "abcd••••wxyz");
        assert_eq!(key_hint("short-key"), "••••••••");
        assert_eq!(key_hint(""), "••••••••");
        assert_eq!(
            key_hint("你好世界-private-再见朋友"),
            "你好世界••••再见朋友"
        );
    }
}

static NAMES: std::sync::LazyLock<
    std::collections::BTreeMap<String, std::collections::BTreeMap<String, String>>,
> = std::sync::LazyLock::new(|| {
    type Names = std::collections::BTreeMap<String, std::collections::BTreeMap<String, String>>;
    let mut names: Names = serde_json::from_str(include_str!("../tests/model-names.json"))
        .expect("recorded model names");
    let updates: Names =
        serde_json::from_str(include_str!("model-names.json")).expect("PiG v0.9.5 display names");
    for (provider, models) in updates {
        names.entry(provider).or_default().extend(models);
    }
    names
});

/// The catalogue's display name for a built-in provider's model (PiG's `DisplayName`), or empty.
pub fn model_name(builtin: &str, model: &str) -> &'static str {
    NAMES
        .get(builtin)
        .and_then(|models| models.get(model))
        .map_or("", String::as_str)
}

#[cfg(test)]
mod name_tests {
    use super::model_name;

    #[test]
    fn names_come_from_pigs_catalogue() {
        assert_eq!(model_name("openai", "gpt-6.2-sol"), "GPT-6.2 Sol");
        assert_eq!(model_name("openai", "gpt-4"), "GPT-4");
        assert_eq!(model_name("openai", "gpt-6.1-sol"), "GPT-6.1 Sol");
        assert_eq!(model_name("openai", "nothing-like-it"), "");
        assert_eq!(model_name("custom", "gpt-6.1-sol"), "");
    }
}
