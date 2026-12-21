//! Read-only provider monitoring. No profile, login, storage or scheduling dependencies.
mod deepinfra;
mod fireworks;
mod glm;
mod http;
mod kimi;
mod metrics;
mod moonshot;
mod registry;
mod together;
pub use registry::{PROVIDERS, lookup};

use async_trait::async_trait;
use serde::Serialize;
use std::collections::BTreeMap;
use time::OffsetDateTime;

pub use http::{Http, HttpClient, ProxyMode};
pub use metrics::*;

pub type Config = BTreeMap<String, String>;
pub type Result<T> = std::result::Result<T, ProviderError>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderError {
    InvalidConfig(&'static str),
    Unauthorized,
    PreconditionFailed,
    RateLimited,
    Network,
    Unavailable,
    InvalidResponse,
    Account(&'static str),
}

impl ProviderError {
    // Never forward response bodies, request URLs or transport messages to the panel.
    pub fn message(self) -> &'static str {
        match self {
            Self::InvalidConfig(s) | Self::Account(s) => s,
            Self::Unauthorized => "Check the API key and its billing or quota permissions.",
            Self::PreconditionFailed => {
                "The provider rejected the request (HTTP 412). Check the account status."
            }
            Self::RateLimited => "Provider rate limit reached.",
            Self::Network => "Connection failed. Check the network and proxy settings.",
            Self::Unavailable => "The provider could not complete the request.",
            Self::InvalidResponse => "The provider returned an unsupported response.",
        }
    }
}

#[derive(Serialize)]
pub struct ProviderDescriptor {
    pub id: &'static str,
    pub name: &'static str,
    pub website: &'static str,
    pub dashboard_url: Option<&'static str>,
    pub fields: &'static [ConfigField],
}

#[derive(Serialize)]
pub struct ConfigField {
    pub key: &'static str,
    pub label: &'static str,
    #[serde(flatten)]
    pub kind: FieldType,
    pub required: bool,
    pub hint: &'static str,
}

#[derive(Serialize)]
#[serde(tag = "kind", content = "options", rename_all = "snake_case")]
pub enum FieldType {
    Text,
    Secret,
    Select(&'static [(&'static str, &'static str)]),
}

impl ProviderDescriptor {
    pub fn validate(&self, config: &Config) -> Result<()> {
        use ProviderError::InvalidConfig;
        if config
            .keys()
            .any(|k| !self.fields.iter().any(|f| f.key == k))
        {
            return Err(InvalidConfig("Unknown configuration field."));
        }
        for field in self.fields {
            let Some(value) = config.get(field.key) else {
                if field.required {
                    return Err(InvalidConfig("Complete all required fields."));
                }
                continue;
            };
            if value.is_empty() || value.trim() != value || value.chars().any(char::is_control) {
                return Err(InvalidConfig("Enter a non-empty, single-line value."));
            }
            match field.kind {
                FieldType::Secret
                    if value.len() > 4096 || !value.bytes().all(|b| b.is_ascii_graphic()) =>
                {
                    return Err(InvalidConfig("Invalid API key format."));
                }
                FieldType::Text if value.len() > 256 => {
                    return Err(InvalidConfig("Text field is too long."));
                }
                FieldType::Select(choices) if !choices.iter().any(|(key, _)| key == value) => {
                    return Err(InvalidConfig("Unknown selection."));
                }
                _ => {}
            }
        }
        Ok(())
    }
}

pub struct FetchContext<'a> {
    pub http: &'a dyn Http,
    pub config: &'a Config,
    pub now: OffsetDateTime,
}

#[async_trait]
pub trait Provider: Send + Sync {
    fn descriptor(&self) -> &'static ProviderDescriptor;

    fn validate(&self, config: &Config) -> Result<()> {
        self.descriptor().validate(config)
    }

    async fn fetch(&self, ctx: &FetchContext<'_>) -> Result<ProviderSnapshot>;
}
