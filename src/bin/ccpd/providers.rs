//! Dashboard-only monitoring. No routing, login or native quota workers are involved.
mod accounts;

use self::accounts::{Account, Accounts};
use crate::service::{Shared, blocking};
use axum::{
    Json,
    extract::{Path, State},
    http::StatusCode,
};
use ccp_providers::{
    FetchContext, HttpClient, PROVIDERS, ProviderError, ProviderSnapshot, ProxyMode,
};
use ccpd::types::{Result, now};
use serde::Deserialize;
use serde_json::{Value, json};
use std::time::Duration;
use tokio::sync::{Mutex, Semaphore};

const FRESH_MS: i64 = 5 * 60_000;

pub struct Monitors {
    // A damaged optional credentials file must not prevent the router from starting.
    accounts: Result<Mutex<Accounts>>,
    slots: Semaphore,
}

impl Monitors {
    pub fn new(dir: &std::path::Path) -> Self {
        Self {
            accounts: Accounts::open(dir).map(Mutex::new),
            slots: Semaphore::new(3),
        }
    }

    fn accounts(&self) -> Result<&Mutex<Accounts>> {
        self.accounts.as_ref().map_err(Clone::clone)
    }
}

#[derive(Default)]
struct Reading {
    loading: bool,
    success: Option<i64>,
    retry: i64,
    error: Option<ProviderError>,
    snapshot: Option<ProviderSnapshot>,
}

impl Reading {
    fn stale(&self, ms: i64) -> bool {
        self.error.is_some()
            || self
                .success
                .is_none_or(|t| !(0..FRESH_MS).contains(&(ms - t)))
    }

    fn invalidate(&mut self, changed: bool) {
        self.loading = false;
        if changed {
            self.snapshot = None;
            self.success = None;
            if self.error != Some(ProviderError::RateLimited) {
                self.error = None;
                self.retry = 0;
            }
        }
    }

    fn finish(&mut self, result: ccp_providers::Result<ProviderSnapshot>, ms: i64) {
        self.loading = false;
        match result {
            Ok(snapshot) => {
                self.success = Some(ms);
                self.snapshot = Some(snapshot);
                self.error = None;
                self.retry = 0;
            }
            Err(error) => {
                self.error = Some(error);
                self.retry = ms
                    + if error == ProviderError::RateLimited {
                        FRESH_MS
                    } else {
                        30_000
                    };
            }
        }
    }

    fn view(&self, ms: i64) -> Value {
        json!({"loading":self.loading, "success_ms":self.success, "retry_ms":self.retry,
            "stale":self.stale(ms), "error":self.error.map(ProviderError::message), "snapshot":self.snapshot})
    }
}

pub async fn list(State(s): State<Shared>) -> Result<Json<Value>> {
    let accounts = s.providers.accounts()?.lock().await;
    let ms = now();
    let empty = Reading::default();
    let items: Vec<_> = accounts
        .entries
        .iter()
        .map(|a| {
            let mut v = a.public();
            v["reading"] = accounts.readings.get(&a.id).unwrap_or(&empty).view(ms);
            v
        })
        .collect();
    let catalog: Vec<_> = PROVIDERS.iter().map(|p| p.descriptor()).collect();
    Ok(Json(
        json!({"items":items,"catalog":catalog,"fresh_ms":FRESH_MS}),
    ))
}

pub async fn add(
    State(s): State<Shared>,
    Json(v): Json<Value>,
) -> Result<(StatusCode, Json<Value>)> {
    blocking(move || {
        let account = s.providers.accounts()?.blocking_lock().upsert(None, &v)?;
        Ok((StatusCode::CREATED, Json(account)))
    })
    .await
}

pub async fn edit(
    State(s): State<Shared>,
    Path(id): Path<String>,
    Json(v): Json<Value>,
) -> Result<Json<Value>> {
    blocking(move || {
        s.providers
            .accounts()?
            .blocking_lock()
            .upsert(Some(&id), &v)
            .map(Json)
    })
    .await
}

pub async fn remove(
    State(s): State<Shared>,
    Path(id): Path<String>,
    Json(v): Json<Value>,
) -> Result<Json<Value>> {
    blocking(move || {
        s.providers.accounts()?.blocking_lock().remove(&id, &v)?;
        Ok(Json(json!({})))
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Refresh {
    id: Option<String>,
    revision: Option<u64>,
    #[serde(default)]
    stale_only: bool,
}

pub async fn refresh(State(s): State<Shared>, Json(request): Json<Refresh>) -> Result<Json<Value>> {
    let mut accounts = s.providers.accounts()?.lock().await;
    if let Some(id) = &request.id {
        let a = &accounts.entries[accounts.index(id)?];
        a.check_revision(request.revision)?;
    }
    let ms = now();
    let Accounts {
        entries, readings, ..
    } = &mut *accounts;
    let mut queued = 0;
    for account in entries
        .iter()
        .filter(|a| a.enabled && request.id.as_ref().is_none_or(|id| id == &a.id))
    {
        let reading = readings.entry(account.id.clone()).or_default();
        // Back off automatic checks. An explicit refresh can retry immediately.
        if reading.loading || (request.stale_only && (reading.retry > ms || !reading.stale(ms))) {
            continue;
        }
        reading.loading = true;
        queued += 1;
        tokio::spawn(run(s.clone(), account.id.clone(), account.revision));
    }
    Ok(Json(json!({"queued":queued})))
}

async fn run(s: Shared, id: String, revision: u64) {
    let Ok(_slot) = s.providers.slots.acquire().await else {
        return;
    };
    let Ok(accounts) = s.providers.accounts() else {
        return;
    };
    let current = |a: &&Account| a.id == id && a.revision == revision && a.enabled;
    // Discard queued work after a change. Drop the lock before doing any network I/O.
    let Some(account) = accounts.lock().await.entries.iter().find(current).cloned() else {
        return;
    };
    let result = tokio::time::timeout(Duration::from_secs(35), collect(&account))
        .await
        .unwrap_or(Err(ProviderError::Network));
    let mut state = accounts.lock().await;
    if state.entries.iter().any(|a| current(&a))
        && let Some(r) = state.readings.get_mut(&id)
    {
        r.finish(result, now());
    }
}

async fn collect(account: &Account) -> ccp_providers::Result<ProviderSnapshot> {
    let mode = match (account.proxy_mode.as_str(), account.proxy_url.as_deref()) {
        ("direct", _) => ProxyMode::Direct,
        ("inherit", _) => ProxyMode::Inherit,
        ("custom", Some(url)) => ProxyMode::Custom(url),
        _ => return Err(ProviderError::InvalidConfig("Invalid proxy settings.")),
    };
    let provider = ccp_providers::lookup(&account.provider)
        .ok_or(ProviderError::InvalidConfig("Unknown provider."))?;
    let key = account
        .config
        .get("api_key")
        .ok_or(ProviderError::Unauthorized)?;
    let http = HttpClient::new(mode, key)?;
    let snapshot = provider
        .fetch(&FetchContext {
            http: &http,
            config: &account.config,
            now: time::OffsetDateTime::now_utc(),
        })
        .await?;
    snapshot.validate()?;
    Ok(snapshot)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn failure_preserves_last_success_until_inputs_change() {
        let mut reading = Reading::default();
        reading.finish(Ok(ProviderSnapshot::default()), 1);
        assert!(!reading.stale(100));
        assert!(reading.stale(1 + FRESH_MS));
        reading.finish(Err(ProviderError::Network), 2);
        assert!(reading.stale(2) && reading.snapshot.is_some());
        reading.invalidate(true);
        assert!(reading.snapshot.is_none() && reading.success.is_none());
        assert_eq!(reading.retry, 0);
        reading.finish(Err(ProviderError::RateLimited), 3);
        reading.invalidate(true);
        assert!(reading.retry > 3);
    }
}
