//! Replays recorded Go outcomes for the provider cases in `cases.json`.

use polymux_providers::catalogue::{
    self, CATALOGUE, GENERATES, LOCAL_LEVELS, PREFERRED, RECOMMENDED,
};
use polymux_providers::codec::text;
use polymux_providers::credentials::{Credential, Credentials, Error, MemoryStore, SecretStore};
#[cfg(unix)]
use polymux_providers::keychain::Keychain;
use polymux_providers::meta::{AuthKind, Meta};
use polymux_providers::{
    active, hex, key_hint, key_id, migrate, models, next_name, options, preferred, recommended,
    save, set_key, sha256, standalone, usable, with_levels,
};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;

fn cases() -> Value {
    serde_json::from_str(include_str!("cases.json")).expect("cases.json")
}

fn golden() -> Value {
    serde_json::from_str(include_str!("go-golden.json")).expect("go-golden.json")
}

fn meta() -> Meta {
    Meta::catalogue()
}

fn catalogue_golden() -> Value {
    let mut data = golden();
    let preferred = |kind: &str, id: &mut Value| {
        if matches!(kind, "openai" | "openai-codex") {
            assert_eq!(*id, "gpt-6.1-sol");
            *id = json!("gpt-6.2-sol");
        }
    };
    for row in data["tables"]["preferred"].as_array_mut().unwrap() {
        let kind = row["key"].as_str().unwrap().to_owned();
        preferred(&kind, &mut row["value"]);
    }
    let update = |kind: &str, pairs: &mut Value| {
        for pair in pairs.as_array_mut().into_iter().flatten() {
            let (old, new) = match (kind, pair["tag"].as_str().unwrap()) {
                ("gemini", "video-gen") => ("veo-3.1-generate-preview", "gemini-omni-1.2-flash"),
                ("openai", "text" | "vision") => ("gpt-6.1-sol", "gpt-6.2-sol"),
                ("openai", "image-gen") => ("gpt-image-2", "gpt-image-2.6-flare"),
                ("openai", "stt") => ("gpt-4o-transcribe", "gpt-transcribe"),
                _ => continue,
            };
            assert_eq!(pair["id"], old);
            pair["id"] = json!(new);
        }
    };
    for row in data["tables"]["recommended"].as_array_mut().unwrap() {
        let kind = row["key"].as_str().unwrap().to_owned();
        update(&kind, &mut row["value"]);
    }
    for row in data["lookups"].as_array_mut().unwrap() {
        let kind = row["kind"].as_str().unwrap().to_owned();
        preferred(&kind, &mut row["preferred"]);
        update(&kind, &mut row["recommended"]);
    }
    data
}

/// Classifies an error message the way the recording labels them, so Go's
/// wording behind an error does not have to match to compare the kind.
fn classify(message: &str) -> String {
    message
        .lines()
        .map(|line| {
            for (needle, kind) in [
                ("incomplete provider credential", "incomplete"),
                ("invalid provider credential manifest", "manifest"),
                ("invalid provider credential generation", "generation"),
            ] {
                if line.contains(needle) {
                    return kind.to_owned();
                }
            }
            for (prefix, kind) in [
                ("decode provider credential:", "decode"),
                ("store provider key:", "store-key"),
                ("store credential chunk:", "store-chunk"),
                ("publish provider credential:", "publish"),
                ("create credential generation:", "generation"),
            ] {
                if line.starts_with(prefix) {
                    return kind.to_owned();
                }
            }
            "secret".to_owned()
        })
        .collect::<Vec<_>>()
        .join("+")
}

fn sorted_rows(table: &[(&'static str, &'static str)]) -> Vec<Value> {
    let mut rows: Vec<&(&str, &str)> = table.iter().collect();
    rows.sort_by_key(|(key, _)| *key);
    rows.iter()
        .map(|(key, value)| json!({"key": key, "value": value}))
        .collect()
}

fn list_rows(table: &[(&'static str, &'static [&'static str])]) -> Vec<Value> {
    let mut rows: Vec<Value> = table
        .iter()
        .map(|(key, tags)| json!({"key": key, "value": tags}))
        .collect();
    rows.sort_by(|one, two| one["key"].as_str().cmp(&two["key"].as_str()));
    rows
}

#[test]
fn tables_match_the_recording() {
    let want = catalogue_golden();
    let tables = &want["tables"];
    assert_eq!(json!(list_rows(CATALOGUE)), tables["catalogue"]);
    assert_eq!(json!(list_rows(GENERATES)), tables["generates"]);
    assert_eq!(json!(sorted_rows(PREFERRED)), tables["preferred"]);
    assert_eq!(json!(LOCAL_LEVELS), tables["localLevels"]);
    let recommended: Vec<Value> = {
        let mut rows: Vec<&(&str, &[(&str, &str)])> = RECOMMENDED.iter().collect();
        rows.sort_by_key(|(key, _)| *key);
        rows.iter()
            .map(|(key, pairs)| {
                let mut pairs: Vec<&(&str, &str)> = pairs.iter().collect();
                pairs.sort_by_key(|(tag, _)| *tag);
                json!({
                    "key": key,
                    "value": pairs.iter().map(|(tag, id)| json!({"tag": tag, "id": id})).collect::<Vec<_>>(),
                })
            })
            .collect()
    };
    assert_eq!(json!(recommended), tables["recommended"]);
}

#[test]
fn lookups_match_the_recording() {
    let meta = meta();
    let golden = catalogue_golden();
    for row in golden["lookups"].as_array().unwrap() {
        let kind = row["kind"].as_str().unwrap();
        let generates = GENERATES
            .iter()
            .find(|(id, _)| *id == kind)
            .map(|(_, tags)| json!(tags));
        let pairs = recommended(kind);
        let mut pairs: Vec<(&str, &str)> = pairs.to_vec();
        pairs.sort();
        let got = json!({
            "kind": kind,
            "settingsType": catalogue::settings_type(kind),
            "preferred": preferred(kind),
            "standalone": standalone(kind),
            "valid": meta.valid(kind),
            "catalogue": catalogue::catalogue(kind).map(|tags| json!(tags)),
            "generates": generates.unwrap_or(Value::Null),
            "recommended": (!pairs.is_empty()).then(|| {
                pairs.iter()
                    .map(|(tag, id)| json!({"tag": tag, "id": id}))
                    .collect::<Vec<_>>()
            }),
        });
        assert_eq!(got, *row, "lookup {kind}");
    }
}

#[test]
fn options_match_the_recording() {
    assert_eq!(json!(options(&meta())), golden()["options"]);
}

#[test]
fn key_hints_match_the_recording() {
    for row in golden()["keyHint"].as_array().unwrap() {
        assert_eq!(key_hint(row["key"].as_str().unwrap()), row["value"]);
    }
}

#[test]
fn hashes_match_the_recording() {
    for row in golden()["hashes"].as_array().unwrap() {
        let value = row["key"].as_str().unwrap();
        assert_eq!(hex(&sha256(value.as_bytes())), row["value"]);
    }
}

// The recording holds Unix paths, which Windows resolves differently.
#[cfg(unix)]
#[test]
fn keychain_names_match_the_recording() {
    for row in golden()["keychains"].as_array().unwrap() {
        let chain = Keychain::new(row["dir"].as_str().unwrap());
        let id = row["id"].as_str().unwrap();
        assert_eq!(chain.account(id), row["account"], "account for {id}");
        assert_eq!(
            chain.file(id).to_string_lossy(),
            row["file"].as_str().unwrap(),
            "file for {id}"
        );
    }
}

fn providers(value: &Value) -> Vec<polymux_settings::Provider> {
    serde_json::from_value(value.clone()).expect("provider list")
}

#[test]
fn migrations_match_the_recording() {
    let meta = meta();
    let golden = golden();
    for one in golden["migrate"].as_array().unwrap() {
        let name = one["name"].as_str().unwrap();
        let input = providers(&cases()["migrate"][index_of("migrate", name)]["providers"]);
        let (out, remap) = migrate(&meta, &input);
        assert_eq!(
            json!(serde_json::to_string(&out).unwrap()),
            one["out"],
            "migrate {name}"
        );
        assert_eq!(json!(remap), one["remap"], "remap for {name}");
    }
}

#[test]
fn connections_match_the_recording() {
    let golden = golden();
    for one in golden["connections"].as_array().unwrap() {
        let name = one["name"].as_str().unwrap();
        let provider_input =
            cases()["connections"][index_of("connections", name)]["provider"].clone();
        let provider = &providers(&json!([provider_input]))[0];
        let want: Value = serde_json::from_str(one["active"].as_str().unwrap()).unwrap();
        let got = json!(active(provider));
        assert_eq!(got, want, "active for {name}");
        assert_eq!(json!(key_id(provider)), one["keyId"], "key id for {name}");
        assert_eq!(json!(usable(provider)), one["usable"], "usable for {name}");
    }
}

#[test]
fn names_match_the_recording() {
    let golden = golden();
    for one in golden["names"].as_array().unwrap() {
        let name = one["name"].as_str().unwrap();
        let case = &cases()["names"][index_of("names", name)];
        let provider = &providers(&json!([case["provider"].clone()]))[0];
        let got = next_name(provider, case["label"].as_str().unwrap());
        assert_eq!(json!(got), one["out"], "next name for {name}");
    }
}

#[test]
fn levels_match_the_recording() {
    let meta = meta();
    let golden = golden();
    for one in golden["levels"].as_array().unwrap() {
        let name = one["name"].as_str().unwrap();
        let input = providers(&cases()["levels"][index_of("levels", name)]["providers"]);
        let out = with_levels(&meta, &input);
        assert_eq!(
            json!(serde_json::to_string(&out).unwrap()),
            one["out"],
            "levels for {name}"
        );
    }
}

#[test]
fn model_lists_match_the_recording() {
    let meta = meta();
    let golden = golden();
    for one in golden["modelLists"].as_array().unwrap() {
        let name = one["name"].as_str().unwrap();
        let case = &cases()["modelLists"][index_of("modelLists", name)];
        let kind = case["provider"].as_str().unwrap();
        let auth = match one["credential"].as_str().unwrap() {
            "api_key" => AuthKind::ApiKey,
            "oauth" => AuthKind::OAuth,
            "empty" => AuthKind::Empty,
            _ => AuthKind::None,
        };
        let previous: Vec<polymux_settings::ProviderModel> =
            serde_json::from_value(case["previous"].clone()).unwrap();
        let listed = models(&meta, kind, auth, &previous).expect("provider metadata");
        let recorded = one["out"].as_str().unwrap();
        let expected = match name {
            "openai-fresh" | "openai-key" | "media-models-survive" => {
                recorded.replace(r#""id":"gpt-image-2""#, r#""id":"gpt-image-2.6-flare""#)
                    .replacen(r#"{"id":"gpt-daybreak-blue-latest""#, r#"{"id":"gpt-6.2-sol","tags":["text","vision"],"enabled":true,"contextWindow":272000},{"id":"gpt-daybreak-blue-latest""#,1)
            }
            "gemini-fresh" | "google-type" => recorded.replace(
                r#""id":"veo-3.1-generate-preview""#,
                r#""id":"gemini-omni-1.2-flash""#,
            ),
            _ => recorded.to_owned(),
        };
        assert_eq!(
            serde_json::to_string(&listed).unwrap(),
            expected,
            "models for {name}"
        );
    }
}

#[test]
fn sol_discovery_stays_on_the_supported_routes() {
    let meta = meta();
    for (kind, auth, window) in [
        ("openai", AuthKind::ApiKey, 272000),
        ("openai-codex", AuthKind::OAuth, 500000),
    ] {
        let list = models(&meta, kind, auth, &[]).unwrap();
        let mut sol = list.into_iter().find(|m| m.id == "gpt-6.2-sol").unwrap();
        assert!(sol.enabled);
        assert_eq!(sol.context_window, window);
        assert_eq!(json!(sol.tags), json!(["text", "vision"]));
        sol.enabled = false;
        let refreshed = models(&meta, kind, auth, &[sol]).unwrap();
        assert!(
            !refreshed
                .iter()
                .find(|m| m.id == "gpt-6.2-sol")
                .unwrap()
                .enabled
        );
    }
    for (kind, auth) in [
        ("openai", AuthKind::OAuth),
        ("openai-codex", AuthKind::ApiKey),
    ] {
        assert!(models(&meta, kind, auth, &[])
            .unwrap()
            .iter()
            .all(|m| m.id != "gpt-6.2-sol"));
    }
}

/// Builds a credential the way the recording built one.
fn built(spec: &Value) -> Credential {
    let string = |name: &str| spec[name].as_str().unwrap_or("").to_owned();
    Credential {
        kind: text(&string("type")),
        key: text(&string("key")),
        env: spec["env"].as_object().map(|entries| {
            entries
                .iter()
                .map(|(name, value)| (text(name), text(value.as_str().unwrap_or(""))))
                .collect::<BTreeMap<_, _>>()
        }),
        refresh: text(&string("refresh")),
        access: text(&string("access")),
        expires: spec["expires"].as_i64().unwrap_or(0),
        project_id: text(&string("projectId")),
        account_id: text(&string("accountId")),
        enterprise_url: text(&string("enterpriseUrl")),
        scope: text(&string("scope")),
        available_model_ids: spec["availableModelIds"].as_str().map(str::to_owned),
        gateway_config: spec["gatewayConfig"].as_str().map(str::to_owned),
        extra: extra_fields(spec),
        ..Default::default()
    }
}

/// The extras a spec carries: either a counted set (`extra0…`) or named ones.
fn extra_fields(spec: &Value) -> BTreeMap<Vec<u8>, String> {
    let mut extra = BTreeMap::new();
    for index in 0..spec["extra"].as_i64().unwrap_or(0) {
        extra.insert(format!("extra{index}").into_bytes(), "1".to_owned());
    }
    if let Some(entries) = spec["extras"].as_object() {
        for (name, raw) in entries {
            extra.insert(text(name), raw.as_str().unwrap().to_owned());
        }
    }
    extra
}

#[derive(Default)]
struct ReplayStore {
    secrets: MemoryStore,
    generations: Vec<String>,
}

fn chunk_id(id: &str) -> Option<(&str, &str)> {
    let (prefix, index) = id.rsplit_once('.')?;
    let (account, generation) = prefix.split_once("#auth.")?;
    (!account.is_empty()
        && generation.len() == 16
        && generation.bytes().all(|b| b.is_ascii_hexdigit()))
    .then_some((prefix, index))
}

impl SecretStore for ReplayStore {
    fn set(&mut self, id: &str, value: &[u8]) -> Result<(), String> {
        self.secrets.set(id, value)?;
        if let Some((prefix, _)) = chunk_id(id) {
            if self.generation(prefix).is_none() {
                self.generations.push(prefix.to_owned());
            }
        }
        Ok(())
    }

    fn get(&mut self, id: &str) -> Result<Vec<u8>, String> {
        self.secrets.get(id)
    }

    fn delete(&mut self, id: &str) -> Result<(), String> {
        self.secrets.delete(id)
    }
}

impl ReplayStore {
    fn generation(&self, prefix: &str) -> Option<usize> {
        self.generations.iter().position(|name| name == prefix)
    }

    fn snapshot(&self) -> Value {
        self.secrets
            .values
            .iter()
            .map(|(id, value)| {
                let mut key = id.clone();
                let mut bytes = hex(value);
                if let Some((prefix, index)) = chunk_id(id) {
                    if let Some(n) = self.generation(prefix) {
                        key = format!("{}G{n}.{index}", &prefix[..prefix.len() - 16]);
                    }
                }
                if id.ends_with("#auth") {
                    if let Some((generation, count)) = std::str::from_utf8(value)
                        .ok()
                        .and_then(|v| v.split_once(':'))
                    {
                        if let Some(n) = self.generation(&format!("{id}.{generation}")) {
                            bytes = hex(format!("G{n}:{count}").as_bytes());
                        }
                    }
                }
                (key, Value::String(bytes))
            })
            .collect::<Map<_, _>>()
            .into()
    }
}

#[test]
fn credentials_match_the_recording() {
    let golden = golden();
    for one in golden["credentials"].as_array().unwrap() {
        let name = one["name"].as_str().unwrap();
        let case = &cases()["credentials"][index_of("credentials", name)];
        let mut secrets = ReplayStore::default();
        if let Some(seed) = case["seed"].as_object() {
            for (id, value) in seed {
                secrets
                    .secrets
                    .values
                    .insert(id.clone(), value.as_str().unwrap().as_bytes().to_vec());
            }
        }
        secrets.secrets.fail_at = case["failAt"].as_i64().map(|at| at as usize);
        let mut store = Credentials::new(secrets);
        for (index, step) in case["steps"].as_array().unwrap().iter().enumerate() {
            let record = &one["records"][index];
            let (result, error) = if step["resetWrites"].as_bool().unwrap_or(false) {
                store.secrets_mut().secrets.writes = 0;
                (String::new(), None)
            } else if let Some(spec) = step.get("modify") {
                let next = built(spec);
                let (saved, error) = store.modify("settings:one", |_| Ok(Some(next)));
                (cred_json(saved), error)
            } else if step["read"].as_bool().unwrap_or(false) {
                read_result(store.read_prefixed("settings:one"))
            } else if let Some(id) = step.get("prefixed").and_then(Value::as_str) {
                read_result(store.read_prefixed(id))
            } else if let Some(id) = step.get("describe").and_then(Value::as_str) {
                let (status, hint) = store.describe(id);
                (format!("{status}|{hint}"), None)
            } else if let Some(id) = step.get("delete").and_then(Value::as_str) {
                (String::new(), store.delete(id).err())
            } else {
                panic!("unknown step in {name}: {step}")
            };
            let got = json!({
                "err": error.as_ref().map(|error| classify(&error.to_string())).unwrap_or_default(),
                "result": result,
                "store": store.secrets().snapshot(),
            });
            let want = json!({
                "err": record["err"], "result": record["result"], "store": record["store"],
            });
            assert_eq!(got, want, "{name} step {index}: {step} (error: {error:?})");
        }
    }
}

fn read_result(read: Result<Option<Credential>, Error>) -> (String, Option<Error>) {
    match read {
        Ok(credential) => (cred_json(credential), None),
        Err(error) => (cred_json(None), Some(error)),
    }
}

fn cred_json(credential: Option<Credential>) -> String {
    credential.map_or_else(|| "null".to_owned(), |saved| saved.encoded().unwrap())
}

#[test]
fn codecs_match_the_recording() {
    let cases = cases();
    let golden = golden();
    for (index, one) in golden["codecs"].as_array().unwrap().iter().enumerate() {
        let doc = cases["codecs"][index]["doc"].as_str().unwrap();
        let name = one["name"].as_str().unwrap();
        match Credential::decoded(doc)
            .and_then(|credential| Ok((credential.encoded()?, credential.expires)))
        {
            Ok((bytes, expires)) => {
                assert!(!one["err"].as_bool().unwrap(), "{name} should have failed");
                assert_eq!(bytes, one["result"].as_str().unwrap(), "codec {name}");
                assert_eq!(
                    expires,
                    one["expires"].as_i64().unwrap(),
                    "expiry projection for {name}"
                );
            }
            Err(error) => {
                assert!(
                    one["err"].as_bool().unwrap(),
                    "{name} should decode: {error}"
                );
            }
        }
    }
}

#[test]
fn fresh_credentials_match_the_recording() {
    let cases = cases();
    let golden = golden();
    for (index, one) in golden["fresh"].as_array().unwrap().iter().enumerate() {
        let name = one["name"].as_str().unwrap();
        let bytes = built(&cases["fresh"][index]).encoded();
        match bytes {
            Ok(bytes) => {
                assert_eq!(bytes, one["result"].as_str().unwrap(), "fresh {name}");
                assert!(one["text"].as_str().unwrap().is_empty());
            }
            Err(error) => panic!("fresh {name} should encode: {error}"),
        }
    }
}

#[test]
fn registry_matches_the_recording() {
    let golden = golden();
    for one in golden["registry"].as_array().unwrap() {
        let name = one["name"].as_str().unwrap();
        let case = &cases()["registry"][index_of("registry", name)];
        let path = std::env::temp_dir().join(format!(
            "polymux-providers-parity-{}-{name}.json",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let store = polymux_settings::Store::open(&path).unwrap();
        let mut credentials = Credentials::new(ReplayStore::default());

        let refused = save(&store, &providers(&case["providers"]));
        let got_err = refused
            .err()
            .map(|refusal| refusal.to_string())
            .unwrap_or_default();

        let key_error = if let Some(set) = case.get("setKey") {
            let refused = set_key(
                &store,
                &mut credentials,
                set["connection"].as_str().unwrap(),
                set["key"].as_str().unwrap(),
            );
            Some(
                refused
                    .err()
                    .map(|refusal| refusal.to_string())
                    .unwrap_or_default(),
            )
        } else {
            None
        };
        let reopened = polymux_settings::Store::open(&path);
        std::fs::remove_file(&path).unwrap();
        let actual = serde_json::to_string(&reopened.unwrap().providers()).unwrap();
        assert_eq!(json!(got_err), one["text"], "registry {name}");
        assert_eq!(
            json!(key_error),
            one["setKeyText"],
            "registry {name} set key"
        );
        assert_eq!(json!(actual), one["providers"], "registry {name} reopened");
        assert_eq!(
            credentials.secrets().snapshot(),
            one["store"],
            "registry {name} store"
        );
    }
}

/// Where a named case sits in its corpus section.
fn index_of(section: &str, name: &str) -> usize {
    cases()[section]
        .as_array()
        .unwrap()
        .iter()
        .position(|one| one["name"].as_str() == Some(name))
        .unwrap_or_else(|| panic!("{section} has no case {name}"))
}
