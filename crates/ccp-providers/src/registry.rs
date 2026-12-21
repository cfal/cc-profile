// Fireworks, Moonshot and GLM adapt the corresponding CodexBar v0.87.0
// provider scripts. See ../CODEXBAR-LICENSE.txt for attribution.
use crate::{ConfigField, FieldType, Provider, ProviderError::InvalidResponse, Result};
use rust_decimal::Decimal;
use serde_json::Value;

pub static PROVIDERS: &[&dyn Provider] = &[
    &crate::fireworks::Fireworks,
    &crate::together::Together,
    &crate::deepinfra::DeepInfra,
    &crate::moonshot::Moonshot,
    &crate::kimi::KimiCode,
    &crate::glm::Glm::BigModel,
    &crate::glm::Glm::Zai,
];

pub fn lookup(id: &str) -> Option<&'static dyn Provider> {
    PROVIDERS.iter().copied().find(|p| p.descriptor().id == id)
}

pub const fn api_key(hint: &'static str) -> ConfigField {
    ConfigField {
        key: "api_key",
        label: "API key",
        kind: FieldType::Secret,
        required: true,
        hint,
    }
}

pub fn decimal(value: &Value) -> Result<Decimal> {
    let parsed = match value {
        Value::Number(n) => n.to_string().parse(),
        Value::String(s) if !s.is_empty() && !s.contains('_') => s.parse(),
        _ => return Err(InvalidResponse),
    };
    parsed.map_err(|_| InvalidResponse)
}
