//! Provider migration at startup: Go's `migrateProviders`.
//!
//! A provider saved before connections existed gets a connection list, records
//! that were one account each of the same account-based provider become one
//! provider, and everything that named a merged record (bots, the default
//! model, the media and voice orders) points at the provider that took it over.

use super::CATALOGUE;
use crate::serve::settings::Settings;
use polymux_providers::migrate;
use polymux_settings::SettingsPatch;
use polymux_store::Store;
use serde_json::Value;
use std::collections::BTreeMap;

pub(crate) fn run(store: &mut Store, settings: &Settings) {
    let list = settings.store.providers();
    let pending = list.iter().any(|provider| {
        provider
            .connections
            .0
            .as_deref()
            .is_none_or(<[_]>::is_empty)
    });
    if !pending {
        return;
    }
    let (next, remap) = migrate(&CATALOGUE, &list);
    // References move first, so a crash before the providers are written leaves
    // a migration that runs again.
    if !remap.is_empty() {
        if let Err(error) = store.rewrite_agents(|data| repoint_agent(data, &remap)) {
            eprintln!("repoint bots at merged providers: {error}");
            return;
        }
        remap_settings(settings, &remap);
    }
    // What is already saved is kept as it is, even where a save would now refuse it.
    if let Err(error) = settings.store.set_providers(&next) {
        eprintln!("migrate providers: {error:?}");
    }
    settings.providers_changed();
}

/// Repoints the default model and the media and voice orders at merged providers.
fn remap_settings(settings: &Settings, remap: &BTreeMap<String, String>) {
    let current = settings.store.snapshot();
    let mut patch = SettingsPatch::default();
    if let Some(next) = remap.get(&current.default_provider) {
        patch.default_provider = Some(next.clone());
    }
    for (order, slot) in [
        (&current.image_order, &mut patch.image_order),
        (&current.video_order, &mut patch.video_order),
    ] {
        let mut order = order.clone();
        let mut changed = false;
        for step in order.models.0.iter_mut().flatten() {
            if let Some(next) = remap.get(&step.provider) {
                step.provider = next.clone();
                changed = true;
            }
        }
        if changed {
            *slot = Some(order);
        }
    }
    let mut fallback = current.live_fallback.clone();
    let mut changed = false;
    for step in fallback.models.0.iter_mut().flatten() {
        if let Some(next) = remap.get(&step.provider) {
            step.provider = next.clone();
            changed = true;
        }
    }
    if changed {
        patch.live_fallback = Some(fallback);
    }
    if let Err(error) = settings.store.update(&patch) {
        eprintln!("repoint settings at merged providers: {error:?}");
    }
}

/// Go's \`repoint\` over one agent document: the agent's own provider and each
/// fallback step's. A document that is not an object, or names no merged
/// provider, is left alone.
pub(crate) fn repoint_agent(data: &str, remap: &BTreeMap<String, String>) -> Option<String> {
    let mut agent: Value = serde_json::from_str(data).ok()?;
    let object = agent.as_object_mut()?;
    let mut touched = repoint(object, remap);
    if let Some(Value::Array(models)) = object
        .get_mut("fallback")
        .and_then(Value::as_object_mut)
        .and_then(|fallback| fallback.get_mut("models"))
    {
        for step in models.iter_mut().filter_map(Value::as_object_mut) {
            touched |= repoint(step, remap);
        }
    }
    touched.then(|| go_json(&agent))
}

fn repoint(object: &mut serde_json::Map<String, Value>, remap: &BTreeMap<String, String>) -> bool {
    let current = object
        .get("provider")
        .and_then(Value::as_str)
        .unwrap_or_default();
    match remap.get(current) {
        Some(next) => {
            object.insert("provider".into(), Value::String(next.clone()));
            true
        }
        None => false,
    }
}

/// `json.Marshal` of a decoded document: object keys sorted, HTML characters and
/// line separators escaped, numbers as the float64 Go decoded them to.
pub(crate) fn go_json(value: &Value) -> String {
    let mut out = String::new();
    write_value(value, &mut out);
    out
}

fn write_value(value: &Value, out: &mut String) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(flag) => out.push_str(if *flag { "true" } else { "false" }),
        Value::Number(number) => {
            out.push_str(&polymux_providers::jsjson::js_number_string(
                number.as_f64().unwrap_or(0.0),
            ));
        }
        Value::String(text) => write_string(text, out),
        Value::Array(items) => {
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                write_value(item, out);
            }
            out.push(']');
        }
        Value::Object(members) => {
            let mut keys: Vec<&String> = members.keys().collect();
            keys.sort();
            out.push('{');
            for (index, key) in keys.into_iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                write_string(key, out);
                out.push(':');
                write_value(&members[key], out);
            }
            out.push('}');
        }
    }
}

fn write_string(text: &str, out: &mut String) {
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            '<' | '>' | '&' | '\u{2028}' | '\u{2029}' => {
                out.push_str(&format!("\\u{:04x}", c as u32))
            }
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
}

#[cfg(test)]
mod tests {
    use super::*;

    fn remap() -> BTreeMap<String, String> {
        BTreeMap::from([("two".to_owned(), "one".to_owned())])
    }

    #[test]
    fn go_marshals_sorted_keys_and_escapes_html() {
        let value: Value = serde_json::from_str(
            r#"{"b":1,"a":"<x> & \u2028 \u0001 \b","c":[1.5,true,null,1e21,{"z":0,"y":-3}]}"#,
        )
        .unwrap();
        assert_eq!(
            go_json(&value),
            r#"{"a":"\u003cx\u003e \u0026 \u2028 \u0001 \b","b":1,"c":[1.5,true,null,1e+21,{"y":-3,"z":0}]}"#
        );
    }

    #[test]
    fn a_bot_and_its_fallback_follow_a_merged_provider() {
        let data = r#"{"provider":"two","name":"x","fallback":{"mode":"on","models":[{"provider":"two","model":"m"},{"provider":"keep","model":"n"}]}}"#;
        let next = repoint_agent(data, &remap()).unwrap();
        assert_eq!(
            next,
            r#"{"fallback":{"mode":"on","models":[{"model":"m","provider":"one"},{"model":"n","provider":"keep"}]},"name":"x","provider":"one"}"#
        );
    }

    #[test]
    fn a_document_that_names_no_merged_provider_is_left_alone() {
        assert_eq!(repoint_agent(r#"{"provider":"keep"}"#, &remap()), None);
        assert_eq!(repoint_agent(r#"{"name":"x"}"#, &remap()), None);
        assert_eq!(repoint_agent("null", &remap()), None);
        assert_eq!(repoint_agent("[]", &remap()), None);
        assert_eq!(repoint_agent("not json", &remap()), None);
        // Only the fallback needs a change.
        let only = r#"{"provider":"keep","fallback":{"models":[{"provider":"two"}]}}"#;
        assert_eq!(
            repoint_agent(only, &remap()).unwrap(),
            r#"{"fallback":{"models":[{"provider":"one"}]},"provider":"keep"}"#
        );
    }

    fn open(dir: &std::path::Path, document: &str) -> Settings {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join("settings.json"), document).unwrap();
        Settings::open(dir, dir.join("keys")).unwrap()
    }

    fn scratch(name: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("polymux-migrate-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn startup_merges_legacy_accounts_and_repoints_what_named_them() {
        let dir = scratch("merge");
        std::fs::create_dir_all(&dir).unwrap();
        let settings = Settings::open(&dir, dir.join("keys")).unwrap();
        let provider = |id: &str, kind: &str, name: &str, order: i64, model: &str| {
            polymux_settings::Provider {
                id: id.into(),
                kind: kind.into(),
                name: name.into(),
                base_url: "https://api.openai.com/v1".into(),
                enabled: true,
                order,
                models: polymux_settings::GoList(Some(vec![polymux_settings::ProviderModel {
                    id: model.into(),
                    enabled: true,
                    ..Default::default()
                }])),
                ..Default::default()
            }
        };
        settings
            .store
            .set_providers(&[
                provider("one", "openai", "Work", 0, "gpt-4o"),
                provider("two", "openai", "Home", 1, "gpt-4o"),
                provider("local", "ollama", "Local", 2, "c"),
            ])
            .unwrap();
        settings
            .store
            .update(&SettingsPatch {
                default_provider: Some("two".into()),
                default_model: Some("gpt-4o".into()),
                image_order: Some(polymux_settings::MediaOrder {
                    mode: "custom".into(),
                    models: polymux_settings::GoList(Some(vec![polymux_settings::MediaStep {
                        provider: "two".into(),
                        model: "i".into(),
                    }])),
                }),
                ..Default::default()
            })
            .unwrap();
        let mut store = Store::open(&dir.join("polymux.db")).unwrap();
        run(&mut store, &settings);
        let providers = settings.store.providers();
        assert_eq!(
            providers.len(),
            2,
            "the second OpenAI record became a connection"
        );
        let merged = &providers[0];
        assert_eq!(merged.id, "one");
        let connections = merged.connections.0.as_deref().unwrap();
        assert_eq!(
            connections
                .iter()
                .map(|c| (c.id.as_str(), c.name.as_str()))
                .collect::<Vec<_>>(),
            [("one", "Work"), ("two", "Home")]
        );
        assert_eq!(
            merged.models.0.as_deref().unwrap().len(),
            1,
            "a model both records list stays one"
        );
        let snapshot = settings.store.snapshot();
        assert_eq!(snapshot.default_provider, "one");
        assert_eq!(
            snapshot.image_order.models.0.as_deref().unwrap()[0].provider,
            "one"
        );
        // Migrating again changes nothing, so a restart is harmless.
        let before = std::fs::read(dir.join("settings.json")).unwrap();
        run(&mut store, &settings);
        assert_eq!(std::fs::read(dir.join("settings.json")).unwrap(), before);
        std::fs::remove_dir_all(&dir).ok();
    }
}
