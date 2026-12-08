//! The rules that list providers and their models: `Options`, `WithLevels` and
//! `Models`.

use crate::catalogue;
use crate::codec::Credential;
use crate::meta::{AuthKind, Meta};
use polymux_settings::{GoList, Provider, ProviderModel};
use serde::{Deserialize, Serialize};

/// One way to add a PiG provider, as pi's login selector lists it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderOption {
    #[serde(rename = "type")]
    pub kind: String,
    pub name: String,
    pub auth: String,
    pub label: String,
    #[serde(default)]
    pub subscription: bool,
}

/// Every way to add a PiG provider, sorted by name with sign-in before API key.
///
/// Go sorts a slice built from a map, so two providers sharing a name would come
/// out in map order; the parity corpus asserts that never happens.
pub fn options(meta: &Meta) -> Vec<ProviderOption> {
    let mut out: Vec<ProviderOption> = Vec::new();
    for provider in &meta.providers {
        let kind = catalogue::settings_type(&provider.id).to_owned();
        if let Some(oauth) = &provider.oauth {
            out.push(ProviderOption {
                kind: kind.clone(),
                name: provider.name.clone(),
                auth: "oauth".to_owned(),
                label: oauth.name.clone(),
                subscription: oauth.subscription,
            });
        }
        if let Some(label) = &provider.api_key {
            out.push(ProviderOption {
                kind,
                name: provider.name.clone(),
                auth: "api_key".to_owned(),
                label: label.clone(),
                subscription: false,
            });
        }
    }
    out.sort_by(|a, b| {
        a.name
            .to_lowercase()
            .cmp(&b.name.to_lowercase())
            .then_with(|| b.auth.cmp(&a.auth))
    });
    out
}

/// The reasoning levels PiG lists for each of a provider list's models. A local
/// server gets [`catalogue::LOCAL_LEVELS`] until its model declares its own.
pub fn with_levels(meta: &Meta, list: &[Provider]) -> Vec<Provider> {
    list.iter()
        .map(|provider| {
            let mut provider = provider.clone();
            let builtin = meta.builtin(&provider.kind);
            for model in provider.models.0.iter_mut().flatten() {
                let empty = model.reasoning.0.as_deref().unwrap_or_default().is_empty();
                let Some(builtin) = builtin else {
                    if empty {
                        model.reasoning = GoList(Some(
                            catalogue::LOCAL_LEVELS
                                .iter()
                                .map(|s| s.to_string())
                                .collect(),
                        ));
                    }
                    continue;
                };
                let Some(listed) = builtin.models.iter().find(|m| m.id == model.id) else {
                    continue;
                };
                model.reasoning = GoList(Some(
                    listed.thinking.iter().map(|s| s.to_string()).collect(),
                ));
            }
            provider
        })
        .collect()
}

/// The chat models a PiG provider offers to a credential, keeping earlier
/// choices: the models PiG lists, then the earlier media models it dropped, then
/// the recommended models for what the provider generates.
///
/// Go appends the recommended models in map order, which is unspecified, so this
/// port appends them sorted by capability; the corpus compares that canonical
/// order.
pub fn models(
    meta: &Meta,
    kind: &str,
    auth: AuthKind,
    previous: &[ProviderModel],
) -> Option<Vec<ProviderModel>> {
    listed_models(meta, kind, auth, None, previous)
}

/// `Models` for a stored credential: its kind picks the list, and a GitHub Copilot
/// sign-in keeps only the model IDs its account can use (`filterGitHubCopilotModels`).
pub fn models_for(
    meta: &Meta,
    kind: &str,
    credential: Option<&Credential>,
    previous: &[ProviderModel],
) -> Option<Vec<ProviderModel>> {
    let auth = match credential {
        None => AuthKind::None,
        Some(credential) if credential.is_oauth() => AuthKind::OAuth,
        Some(credential) if credential.is_api_key() => AuthKind::ApiKey,
        Some(_) => AuthKind::Empty,
    };
    let available = credential
        .filter(|credential| credential.is_oauth())
        .and_then(|credential| credential.available_model_ids.as_deref())
        .and_then(available_ids);
    listed_models(meta, kind, auth, available.as_deref(), previous)
}

/// The IDs of an `availableModelIds` array; anything that is not an array of
/// strings leaves the list unfiltered.
fn available_ids(raw: &str) -> Option<Vec<String>> {
    let Ok(serde_json::Value::Array(items)) = serde_json::from_str(raw) else {
        return None;
    };
    items
        .into_iter()
        .map(|item| match item {
            serde_json::Value::String(id) => Some(id),
            _ => None,
        })
        .collect()
}

fn listed_models(
    meta: &Meta,
    kind: &str,
    auth: AuthKind,
    available: Option<&[String]>,
    previous: &[ProviderModel],
) -> Option<Vec<ProviderModel>> {
    meta.builtin(kind)?;
    let id = catalogue::builtin_id(kind);
    let mut all = meta.listed(id, auth);
    if let (Some(available), "github-copilot") = (available, id) {
        all.retain(|model| available.contains(&model.id));
    }
    let mut out: Vec<ProviderModel> = Vec::new();
    let mut listed: Vec<String> = Vec::new();

    for model in &all {
        let mut tags: Vec<String> = vec!["text".to_owned()];
        if model.input.iter().any(|input| input == "image") {
            tags.push("vision".to_owned());
        }
        let earlier = previous.iter().rfind(|m| m.id == model.id);
        let known = earlier.is_some();
        if let Some(earlier) = earlier {
            for tag in earlier.tags.0.iter().flatten() {
                if !tags.contains(tag) {
                    tags.push(tag.clone());
                }
            }
        }
        listed.push(model.id.clone());
        out.push(ProviderModel {
            id: model.id.clone(),
            tags: GoList(Some(tags)),
            enabled: earlier.map(|m| m.enabled).unwrap_or(false) || !known,
            context_window: model.context_window,
            reasoning: GoList(None),
        });
    }

    for model in previous {
        if !listed.iter().any(|id| *id == model.id)
            && model
                .tags
                .0
                .iter()
                .flatten()
                .any(|tag| catalogue::media(tag))
        {
            listed.push(model.id.clone());
            out.push(model.clone());
        }
    }

    if auth.lists_recommended() {
        let kind = catalogue::settings_type(id);
        let mut adds: Vec<(&str, &str)> = catalogue::recommended(kind)
            .iter()
            .filter(|(tag, _)| catalogue::generates(kind).contains(tag))
            .map(|(tag, id)| (*tag, *id))
            .collect();
        adds.sort_by(|a, b| a.0.cmp(b.0));
        for (tag, id) in adds {
            if !listed.iter().any(|listed| *listed == id) {
                listed.push(id.to_owned());
                out.push(ProviderModel {
                    id: id.to_owned(),
                    tags: GoList(Some(vec![tag.to_owned()])),
                    enabled: true,
                    ..Default::default()
                });
            }
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn model(id: &str, tags: &[&str], enabled: bool) -> ProviderModel {
        ProviderModel {
            id: id.to_owned(),
            tags: GoList(Some(tags.iter().map(|t| t.to_string()).collect())),
            enabled,
            ..Default::default()
        }
    }

    fn meta() -> Meta {
        Meta::load(
            r#"{"providers":[{"id":"test","name":"Test","models":[
                {"id":"a","input":["text"],"contextWindow":100,"thinking":["off","low"]},
                {"id":"b","input":["text","image"],"contextWindow":200}
            ]}]}"#,
        )
        .unwrap()
    }

    #[test]
    fn a_copilot_sign_in_keeps_only_the_models_its_account_can_use() {
        let meta = Meta::load(
            r#"{"providers":[{"id":"github-copilot","name":"Copilot","models":[
                {"id":"a","input":["text"],"contextWindow":1},
                {"id":"b","input":["text"],"contextWindow":2}
            ]}]}"#,
        )
        .unwrap();
        let credential = |ids: Option<&str>| Credential {
            kind: b"oauth".to_vec(),
            available_model_ids: ids.map(str::to_owned),
            ..Default::default()
        };
        let ids = |credential: &Credential| -> Vec<String> {
            models_for(&meta, "github-copilot", Some(credential), &[])
                .unwrap()
                .into_iter()
                .map(|model| model.id)
                .collect()
        };
        assert_eq!(ids(&credential(Some(r#"["b"]"#))), ["b"]);
        assert_eq!(ids(&credential(Some("[]"))), Vec::<String>::new());
        // Not filtered: no list, a null, or an element that is not a string.
        assert_eq!(ids(&credential(None)), ["a", "b"]);
        assert_eq!(ids(&credential(Some("null"))), ["a", "b"]);
        assert_eq!(ids(&credential(Some(r#"["b",2]"#))), ["a", "b"]);
        // An API key is never filtered.
        let key = Credential {
            available_model_ids: Some(r#"["b"]"#.to_owned()),
            ..Credential::api_key("k")
        };
        assert_eq!(ids(&key), ["a", "b"]);
    }

    #[test]
    fn listed_models_keep_earlier_choices() {
        let meta = meta();
        let got = models(
            &meta,
            "test",
            AuthKind::None,
            &[
                model("a", &["text", "image-gen"], false),
                model("gone", &["text", "tts"], true),
                model("chat-only", &["text"], true),
            ],
        )
        .unwrap();
        assert_eq!(got.len(), 3, "an earlier media model survives");
        assert_eq!(got[0].tags.0.clone().unwrap(), ["text", "image-gen"]);
        assert!(!got[0].enabled, "an earlier choice that was off stays off");
        assert_eq!(got[1].id, "b");
        assert_eq!(got[1].tags.0.clone().unwrap(), ["text", "vision"]);
        assert!(got[1].enabled, "a model not chosen before is on");
        assert_eq!(got[2].id, "gone");
    }

    #[test]
    fn local_models_get_default_levels() {
        let meta = meta();
        let list = vec![
            Provider {
                kind: "test".to_owned(),
                models: GoList(Some(vec![
                    model("a", &[], false),
                    model("unknown", &[], false),
                ])),
                ..Default::default()
            },
            Provider {
                kind: "custom".to_owned(),
                models: GoList(Some(vec![ProviderModel {
                    reasoning: GoList(Some(vec!["low".to_owned(), "xhigh".to_owned()])),
                    ..model("local", &[], false)
                }])),
                ..Default::default()
            },
        ];
        let got = with_levels(&meta, &list);
        assert_eq!(
            got[0].models.0.as_ref().unwrap()[0]
                .reasoning
                .0
                .clone()
                .unwrap(),
            ["off", "low"]
        );
        assert_eq!(got[0].models.0.as_ref().unwrap()[1].reasoning, GoList(None));
        assert_eq!(
            got[1].models.0.as_ref().unwrap()[0]
                .reasoning
                .0
                .clone()
                .unwrap(),
            ["low", "xhigh"]
        );
    }

    #[test]
    fn options_sort_by_name_then_auth() {
        let meta = Meta::load(
            r#"{"providers":[
                {"id":"zeta","name":"Zeta","oauth":{"name":"Sign in","subscription":true},
                 "apiKey":"API key","models":[{"id":"m"}]},
                {"id":"alpha","name":"Alpha","apiKey":"API key","models":[{"id":"m"}]}
            ]}"#,
        )
        .unwrap();
        let got = options(&meta);
        let pairs: Vec<(&str, &str)> = got
            .iter()
            .map(|option| (option.kind.as_str(), option.auth.as_str()))
            .collect();
        assert_eq!(
            pairs,
            [("alpha", "api_key"), ("zeta", "oauth"), ("zeta", "api_key")]
        );
        assert!(got[1].subscription);
    }
}
