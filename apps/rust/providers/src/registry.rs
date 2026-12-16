//! The provider registry: what Settings accepts as metadata, and where a key
//! goes once it is saved.

use crate::credentials::{Credentials, Error, SecretStore};
use polymux_settings::{Provider, Store};

/// Why Settings refused a provider list.
#[derive(Debug, Clone, PartialEq)]
pub enum Refusal {
    InvalidId,
    CredentialHeader,
    UnknownConnection,
    Secret(Error),
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Refusal::InvalidId => f.write_str("invalid provider ID"),
            Refusal::CredentialHeader => {
                f.write_str("credential headers belong in the secret store")
            }
            Refusal::UnknownConnection => f.write_str("unknown connection"),
            Refusal::Secret(error) => f.write_str(&error.to_string()),
        }
    }
}

impl Refusal {
    pub fn kind(&self) -> String {
        match self {
            Refusal::InvalidId => "invalid-id".to_owned(),
            Refusal::CredentialHeader => "credential-header".to_owned(),
            Refusal::UnknownConnection => "unknown-connection".to_owned(),
            Refusal::Secret(error) => error.kind(),
        }
    }
}

/// The header names that carry a credential, and so may never be saved as
/// provider metadata.
const SECRET_HEADERS: [&str; 5] = [
    "authorization",
    "proxy-authorization",
    "x-api-key",
    "api-key",
    "x-goog-api-key",
];

/// Saves provider metadata, refusing a list whose IDs repeat or whose headers
/// hold a credential.
pub fn save(store: &Store, providers: &[Provider]) -> Result<(), Refusal> {
    let mut ids: Vec<&str> = Vec::new();
    for provider in providers {
        if provider.id.is_empty() || ids.contains(&provider.id.as_str()) {
            return Err(Refusal::InvalidId);
        }
        ids.push(&provider.id);
        for name in provider.headers.0.iter().flatten().map(|(name, _)| name) {
            if SECRET_HEADERS.contains(&name.to_lowercase().as_str()) {
                return Err(Refusal::CredentialHeader);
            }
        }
    }
    store
        .set_providers(providers)
        .map_err(|error| Refusal::Secret(Error::Secret(error.to_string())))
}

/// Stores an API key under a connection of a saved provider, replacing the one it
/// had.
pub fn set_key<S: SecretStore>(
    store: &Store,
    credentials: &mut Credentials<S>,
    connection: &str,
    key: &str,
) -> Result<(), Refusal> {
    let known = store.providers().iter().any(|provider| {
        matches!(&provider.connections.0, Some(connections)
            if connections.iter().any(|c| c.id == connection))
    });
    if !known {
        return Err(Refusal::UnknownConnection);
    }
    credentials
        .store_key(connection, key)
        .map_err(Refusal::Secret)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::connect;
    use polymux_settings::{GoList, ProviderConnection};

    fn provider(id: &str) -> Provider {
        Provider {
            id: id.to_owned(),
            kind: "openai".to_owned(),
            name: "OpenAI".to_owned(),
            enabled: true,
            ..Default::default()
        }
    }

    #[test]
    fn refuses_bad_metadata() {
        let store = Store::open(
            &std::env::temp_dir().join(format!("polymux-registry-{}.json", std::process::id())),
        )
        .unwrap();
        assert!(save(&store, &[]).is_ok(), "an empty list is still valid");
        let blank = provider("");
        assert_eq!(
            save(&store, &[blank.clone()]).err().unwrap().kind(),
            "invalid-id"
        );
        let twin = provider("a");
        assert_eq!(
            save(&store, &[twin.clone(), twin]).err().unwrap().kind(),
            "invalid-id"
        );
        let mut keyed = provider("hdr");
        keyed.headers = polymux_settings::GoMap(Some(std::collections::BTreeMap::from([(
            "Authorization".to_owned(),
            "secret".to_owned(),
        )])));
        assert_eq!(
            save(&store, &[keyed]).err().unwrap().kind(),
            "credential-header"
        );
    }

    #[test]
    fn keys_only_go_to_the_secret_store() {
        let path =
            std::env::temp_dir().join(format!("polymux-registry-key-{}.json", std::process::id()));
        let store = Store::open(&path).unwrap();
        let mut credentials = Credentials::new(crate::credentials::MemoryStore::default());
        let mut provider = provider("p2");
        provider.connections = GoList(Some(vec![ProviderConnection {
            id: "p2".to_owned(),
            enabled: true,
            ..Default::default()
        }]));
        save(&store, &[provider]).unwrap();
        assert_eq!(
            set_key(&store, &mut credentials, "missing", "secret")
                .err()
                .unwrap()
                .kind(),
            "unknown-connection"
        );
        set_key(&store, &mut credentials, "p2", "p2-secret").unwrap();
        assert_eq!(
            credentials.secrets().dump(),
            vec![("p2".to_owned(), "p2-secret".to_owned())]
        );
        assert_eq!(connect::key_id(&store.providers()[0]), "p2");
        std::fs::remove_file(&path).ok();
    }
}
