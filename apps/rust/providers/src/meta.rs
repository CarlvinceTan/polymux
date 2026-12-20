//! PiG's provider and model metadata, as data.
//!
//! The Rust port of the provider rules needs PiG's provider list, model list and
//! reasoning levels. Those come from PiG, so the parity corpus records them once
//! (`tests/meta.json`, written by Go) and the rules in this crate run against
//! that fixture exactly as they run against the live library.

use serde::{Deserialize, Serialize};

/// One chat model as PiG lists it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelMeta {
    pub id: String,
    /// What the model takes as input: "text", "image", …
    #[serde(default)]
    pub input: Vec<String>,
    #[serde(default)]
    pub context_window: i64,
    /// The reasoning levels PiG says the model supports.
    #[serde(default)]
    pub thinking: Vec<String>,
}

/// How a provider lets a user sign in.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OAuthMeta {
    pub name: String,
    #[serde(default)]
    pub subscription: bool,
}

/// A PiG provider with chat models.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderMeta {
    pub id: String,
    pub name: String,
    /// PiG's endpoint for the provider, pinned into a saved provider's URL.
    #[serde(rename = "baseURL", default)]
    pub base_url: String,
    /// The OAuth option, when the provider offers sign-in.
    #[serde(default)]
    pub oauth: Option<OAuthMeta>,
    /// The name of the API-key option, when the provider can log one in.
    #[serde(default)]
    pub api_key: Option<String>,
    pub models: Vec<ModelMeta>,
    /// The models PiG keeps for each credential, from `FilterModels`. The key is
    /// the credential type, or "" when there is no credential.
    #[serde(default)]
    pub filtered: Vec<FilteredModels>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FilteredModels {
    pub credential: String,
    pub ids: Vec<String>,
}

/// The credential a model list is fetched for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthKind {
    /// No credential at all.
    None,
    ApiKey,
    OAuth,
    /// A stored credential that carries no type.
    Empty,
}

impl AuthKind {
    fn key(self) -> &'static str {
        match self {
            AuthKind::None => "",
            AuthKind::ApiKey => "api_key",
            AuthKind::OAuth => "oauth",
            AuthKind::Empty => "empty",
        }
    }

    /// Whether the provider's recommended generation models are listed too, as
    /// `Models` decides.
    pub fn lists_recommended(self) -> bool {
        matches!(self, AuthKind::None | AuthKind::ApiKey)
    }
}

/// PiG's chat providers by ID.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
pub struct Meta {
    pub providers: Vec<ProviderMeta>,
}

impl Meta {
    pub fn load(text: &str) -> Result<Self, serde_json::Error> {
        serde_json::from_str(text)
    }

    /// The recorded catalogue with verified PiG v0.9.5 additions, scoped to their own routes.
    pub fn catalogue() -> Self {
        let mut meta =
            Self::load(include_str!("../tests/meta.json")).expect("embedded provider catalogue");
        let additions: std::collections::BTreeMap<String, ModelMeta> =
            serde_json::from_str(include_str!("sol.json")).expect("Sol metadata");
        for (kind, model) in additions {
            let provider = meta
                .providers
                .iter_mut()
                .find(|p| p.id == kind)
                .expect("known provider");
            // ChatGPT subscriptions use the Codex catalogue, not the API-key route.
            let excluded: &[AuthKind] = match kind.as_str() {
                "openai" => &[AuthKind::OAuth, AuthKind::Empty],
                "openai-codex" => &[AuthKind::ApiKey, AuthKind::Empty],
                _ => unreachable!(),
            };
            for auth in excluded {
                if !provider.filtered.iter().any(|f| f.credential == auth.key()) {
                    provider.filtered.push(FilteredModels {
                        credential: auth.key().to_owned(),
                        ids: provider.models.iter().map(|m| m.id.clone()).collect(),
                    });
                }
            }
            let index = provider.models.partition_point(|entry| entry.id < model.id);
            provider.models.insert(index, model);
        }
        meta
    }

    /// The PiG provider a Settings type names, or `None` for a local type.
    pub fn builtin(&self, kind: &str) -> Option<&ProviderMeta> {
        let id = crate::catalogue::builtin_id(kind);
        self.providers.iter().find(|p| p.id == id)
    }

    /// Whether a Settings provider type is known.
    pub fn valid(&self, kind: &str) -> bool {
        crate::catalogue::catalogue(kind).is_some() || self.builtin(kind).is_some()
    }

    /// The models PiG lists for a provider under a credential.
    pub fn listed(&self, id: &str, auth: AuthKind) -> Vec<ModelMeta> {
        let Some(provider) = self.providers.iter().find(|p| p.id == id) else {
            return Vec::new();
        };
        match provider
            .filtered
            .iter()
            .find(|f| f.credential == auth.key())
        {
            Some(filtered) => filtered
                .ids
                .iter()
                .filter_map(|id| provider.models.iter().find(|m| &m.id == id).cloned())
                .collect(),
            None => provider.models.clone(),
        }
    }
}
