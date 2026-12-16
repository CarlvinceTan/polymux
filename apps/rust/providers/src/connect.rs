//! Connections: how one provider record became a list of accounts, and which of
//! them a chat may use.

use crate::catalogue;
use crate::meta::Meta;
use crate::sha256::hex;
use polymux_settings::{GoList, Provider, ProviderConnection, ProviderModel};
use std::collections::BTreeMap;

/// The connections a chat may use, in the order they are tried.
pub fn active(provider: &Provider) -> Option<Vec<ProviderConnection>> {
    if !provider.enabled {
        return None;
    }
    // A provider saved before connections existed is its own single connection.
    let connections = provider.connections.0.as_deref().unwrap_or_default();
    if connections.is_empty() {
        return Some(vec![ProviderConnection {
            id: provider.id.clone(),
            enabled: true,
            ..Default::default()
        }]);
    }
    let enabled: Vec<_> = connections
        .iter()
        .filter(|connection| connection.enabled)
        .cloned()
        .collect();
    (!enabled.is_empty()).then_some(enabled)
}

/// The first free "<label> N" among a provider's connections.
pub fn next_name(provider: &Provider, label: &str) -> String {
    let connections = provider.connections.0.as_deref().unwrap_or_default();
    let mut n = connections.len() + 1;
    loop {
        let name = format!("{label} {n}");
        if !connections.iter().any(|c| c.name == name) {
            return name;
        }
        n += 1;
    }
}

/// The connection whose key stands for the provider where only one is used: its
/// first enabled connection, else its first.
pub fn key_id(provider: &Provider) -> String {
    let connections = provider.connections.0.as_deref().unwrap_or_default();
    if let Some(first) = active(provider).and_then(|list| list.into_iter().next()) {
        return first.id;
    }
    connections
        .first()
        .map(|first| first.id.clone())
        .unwrap_or_else(|| provider.id.clone())
}

/// Whether chats can run on the provider: it is on and has a connection that is.
pub fn usable(provider: &Provider) -> bool {
    active(provider).is_some()
}

/// Keeps the first list and adds models only the second has.
pub fn union(first: &[ProviderModel], second: &[ProviderModel]) -> Vec<ProviderModel> {
    let mut out = first.to_vec();
    for model in second {
        if !out.iter().any(|kept| kept.id == model.id) {
            out.push(model.clone());
        }
    }
    out
}

/// Names a connection after its provider; the first keeps the provider's own ID.
pub fn new_connection_id(provider: &str) -> String {
    let mut bytes = [0u8; 8];
    crate::random::fill(&mut bytes);
    format!("{provider}~{}", hex(&bytes))
}

/// Gives every provider a connection list. Records that were one account each of
/// the same account-based provider become one provider with a connection apiece;
/// `remap` says which provider each retired record's ID now belongs to. It
/// changes nothing once a list is migrated.
pub fn migrate(meta: &Meta, list: &[Provider]) -> (Vec<Provider>, BTreeMap<String, String>) {
    let mut remap: BTreeMap<String, String> = BTreeMap::new();
    let mut out: Vec<Provider> = Vec::new();
    let mut base: BTreeMap<String, usize> = BTreeMap::new();

    // Go's stable sort keeps records with the same order in the list's order.
    let mut sorted = list.to_vec();
    sorted.sort_by_key(|provider| provider.order);

    for mut provider in sorted {
        if !provider
            .connections
            .0
            .as_deref()
            .unwrap_or_default()
            .is_empty()
        {
            out.push(provider);
            continue;
        }
        let mut connection = ProviderConnection {
            id: provider.id.clone(),
            enabled: provider.enabled,
            ..Default::default()
        };
        let first_of_kind = !standalone(&provider.kind) && !base.contains_key(&provider.kind);
        if standalone(&provider.kind) || first_of_kind {
            if first_of_kind {
                // The record's own name becomes the connection's; the provider
                // takes the name PiG gives its type.
                if let Some(builtin) = meta.builtin(&provider.kind) {
                    connection.name = provider.name.clone();
                    provider.name = builtin.name.clone();
                }
                base.insert(provider.kind.clone(), out.len());
            }
            provider.connections = GoList(Some(vec![connection]));
            out.push(provider);
            continue;
        }
        let index = base[&provider.kind];
        connection.name = provider.name.clone();
        out[index].enabled |= provider.enabled;
        out[index]
            .connections
            .0
            .get_or_insert_with(Vec::new)
            .push(connection);
        let added = std::mem::take(&mut provider.models);
        let kept = std::mem::take(&mut out[index].models);
        out[index].models = GoList(Some(union(
            kept.0.as_deref().unwrap_or_default(),
            added.0.as_deref().unwrap_or_default(),
        )));
        remap.insert(provider.id.clone(), out[index].id.clone());
    }

    for (order, provider) in out.iter_mut().enumerate() {
        provider.order = order as i64;
        // A provider that was off keeps its connections on, so turning it on
        // brings them back.
        if !provider.enabled {
            for connection in provider.connections.0.iter_mut().flatten() {
                connection.enabled = true;
            }
        }
    }
    (out, remap)
}

/// Whether each provider of this type is its own server.
fn standalone(kind: &str) -> bool {
    catalogue::standalone(kind)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(id: &str, kind: &str, name: &str, enabled: bool, order: i64) -> Provider {
        Provider {
            id: id.to_owned(),
            kind: kind.to_owned(),
            name: name.to_owned(),
            enabled,
            order,
            ..Default::default()
        }
    }

    fn model(id: &str) -> ProviderModel {
        ProviderModel {
            id: id.to_owned(),
            ..Default::default()
        }
    }

    #[test]
    fn merges_accounts_of_one_type() {
        let meta = Meta::load(
            r#"{"providers":[{"id":"deepseek","name":"DeepSeek","models":[{"id":"m"}]}]}"#,
        )
        .unwrap();
        let mut work = record("one", "deepseek", "Work", true, 0);
        work.models = GoList(Some(vec![model("shared")]));
        let mut personal = record("two", "deepseek", "Personal", false, 2);
        personal.models = GoList(Some(vec![model("shared"), model("extra")]));
        let list = vec![
            work,
            record("mine", "custom", "Mine", true, 1),
            personal,
            record("also", "custom", "Also", true, 3),
        ];
        let (out, remap) = migrate(&meta, &list);
        let ids: Vec<&str> = out.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(ids, ["one", "mine", "also"]);
        assert_eq!(remap.get("two").map(String::as_str), Some("one"));
        assert_eq!(out[0].name, "DeepSeek");
        let connections = out[0].connections.0.as_ref().unwrap();
        assert_eq!(connections[0].name, "Work");
        assert!(connections[0].enabled);
        assert!(!connections[1].enabled, "a record that was off stays off");
        assert_eq!(out[1].connections.0.as_ref().unwrap()[0].name, "");
        let models: Vec<&str> = out[0]
            .models
            .0
            .as_ref()
            .unwrap()
            .iter()
            .map(|m| m.id.as_str())
            .collect();
        assert_eq!(models, ["shared", "extra"]);
        for (order, provider) in out.iter().enumerate() {
            assert_eq!(provider.order, order as i64);
        }
        let (again, remapped) = migrate(&meta, &out);
        assert!(remapped.is_empty(), "migrating twice remapped something");
        assert_eq!(again, out, "migrating twice changed something");
    }

    #[test]
    fn disabled_provider_keeps_connections_ready() {
        let meta = Meta::load(
            r#"{"providers":[{"id":"deepseek","name":"DeepSeek","models":[{"id":"m"}]}]}"#,
        )
        .unwrap();
        let (out, _) = migrate(
            &meta,
            &[
                record("a", "deepseek", "A", false, 0),
                record("b", "deepseek", "B", false, 1),
            ],
        );
        assert_eq!(out.len(), 1);
        assert!(!out[0].enabled);
        assert!(out[0].connections.0.as_ref().unwrap()[0].enabled);
        assert!(out[0].connections.0.as_ref().unwrap()[1].enabled);
    }

    #[test]
    fn picks_the_first_enabled_connection() {
        let mut held = record("p", "deepseek", "P", true, 0);
        held.connections = GoList(Some(vec![
            ProviderConnection {
                id: "p".to_owned(),
                ..Default::default()
            },
            ProviderConnection {
                id: "p~2".to_owned(),
                enabled: true,
                ..Default::default()
            },
        ]));
        assert_eq!(active(&held).unwrap().len(), 1);
        assert_eq!(key_id(&held), "p~2");
        assert!(usable(&held));
        held.enabled = false;
        assert!(active(&held).is_none());
        assert!(!usable(&held));
        assert_eq!(key_id(&held), "p", "a disabled provider still names a key");
        assert_eq!(key_id(&record("bare", "custom", "", false, 0)), "bare");
    }

    #[test]
    fn names_the_next_free_account() {
        let mut held = record("p", "deepseek", "P", true, 0);
        held.connections = GoList(Some(vec![
            ProviderConnection {
                id: "a".to_owned(),
                name: "API key 2".to_owned(),
                enabled: true,
                ..Default::default()
            },
            ProviderConnection {
                id: "b".to_owned(),
                name: "Account".to_owned(),
                enabled: true,
                ..Default::default()
            },
        ]));
        assert_eq!(next_name(&held, "API key"), "API key 3");
        assert_eq!(next_name(&held, "Account"), "Account 3");
        assert_eq!(
            next_name(&record("p", "deepseek", "", true, 0), "API key"),
            "API key 1"
        );
    }

    #[test]
    fn connection_ids_look_like_gos() {
        let id = new_connection_id("openai");
        let (provider, suffix) = id.split_once('~').unwrap();
        assert_eq!(provider, "openai");
        assert_eq!(suffix.len(), 16);
        assert!(suffix.bytes().all(|b| b.is_ascii_hexdigit()));
    }
}
