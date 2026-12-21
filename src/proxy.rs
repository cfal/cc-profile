//! Shared form semantics for routed profiles and dashboard-only providers.
use crate::types::{Error, Result};
use serde_json::{Value, json};
use url::Url;

pub fn redact(raw: Option<&str>) -> Value {
    raw.and_then(|s| Url::parse(s).ok())
        .map(|mut url| {
            let saved = !url.username().is_empty() || url.password().is_some();
            let _ = url.set_password(None);
            let _ = url.set_username("");
            json!({"url":url.as_str(),"credentials_saved":saved})
        })
        .unwrap_or(Value::Null)
}

fn proxy(raw: &Value) -> Result<Option<String>> {
    if raw.is_null() {
        return Ok(None);
    }
    let bad = || {
        Error::bad(
            "bad_proxy",
            "Expected an HTTP(S) proxy URL without a path, query or fragment.",
        )
    };
    let s = raw.as_str().ok_or_else(bad)?;
    if s.len() > 2048
        || s.chars()
            .any(|c| c.is_control() || c.is_whitespace() || c == '\\')
    {
        return Err(bad());
    }
    let u = Url::parse(s).map_err(|_| bad())?;
    if !matches!(u.scheme(), "http" | "https")
        || u.host().is_none()
        || u.path() != "/"
        || u.query().is_some()
        || u.fragment().is_some()
    {
        return Err(bad());
    }
    Ok(Some(u.to_string()))
}
pub fn settings(
    v: &Value,
    prior: Option<(&str, Option<&str>)>,
) -> Result<(String, Option<String>)> {
    let mode = match v.get("proxy_mode") {
        Some(v) => v.as_str().unwrap_or(""),
        None => prior.map(|(mode, _)| mode).unwrap_or("inherit"),
    };
    if !matches!(mode, "inherit" | "custom" | "direct") {
        return Err(Error::bad("bad_proxy", "Unknown proxy mode."));
    }
    let url = v
        .get("proxy_url")
        .map(proxy)
        .transpose()?
        .unwrap_or_else(|| prior.and_then(|(_, url)| url.map(str::to_owned)));
    if mode == "custom" && url.is_none() {
        return Err(Error::bad("bad_proxy", "Set a proxy URL for Custom mode."));
    }
    Ok((mode.to_owned(), if mode == "custom" { url } else { None }))
}
