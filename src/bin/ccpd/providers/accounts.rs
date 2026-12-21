use super::Reading;
use ccp_providers::{Config, FieldType, Provider, lookup};
use ccpd::{
    paths, proxy,
    types::{Error, Result},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    fs::OpenOptions,
    io::{ErrorKind, Read},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
};
use uuid::Uuid;

const MAX_FILE: usize = 1 << 20;

// This serialization is for the private file only. Panel responses go through public().
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Account {
    pub id: String,
    pub revision: u64,
    pub provider: String,
    label: String,
    pub enabled: bool,
    pub config: Config,
    pub proxy_mode: String,
    pub proxy_url: Option<String>,
}

fn invalid() -> Error {
    Error::bad("bad_provider", "Invalid provider configuration.")
}

fn adapter(id: &str) -> Result<&'static dyn Provider> {
    lookup(id).ok_or_else(|| Error::bad("unknown_provider", "Unknown monitoring provider."))
}

impl Account {
    fn parse(v: &Value, old: Option<&Self>) -> Result<Self> {
        let mut account = match old {
            Some(a) => {
                a.check_revision(v["revision"].as_u64())?;
                if v.get("provider").is_some_and(|id| id != &a.provider) {
                    return Err(invalid());
                }
                let mut a = a.clone();
                a.revision = a.revision.checked_add(1).ok_or_else(invalid)?;
                a
            }
            None => Account {
                id: Uuid::new_v4().to_string(),
                revision: 1,
                provider: v["provider"].as_str().ok_or_else(invalid)?.to_owned(),
                label: String::new(),
                enabled: true,
                config: Config::new(),
                proxy_mode: "inherit".into(),
                proxy_url: None,
            },
        };
        let provider = adapter(&account.provider)?;
        if let Some(label) = v.get("label") {
            account.label = label.as_str().ok_or_else(invalid)?.trim().to_owned();
        }
        if account.label.chars().count() > 100 || account.label.chars().any(char::is_control) {
            return Err(Error::bad(
                "bad_label",
                "Use a label of at most 100 characters.",
            ));
        }
        if let Some(enabled) = v.get("enabled") {
            account.enabled = enabled.as_bool().ok_or_else(invalid)?;
        }
        (account.proxy_mode, account.proxy_url) = proxy::settings(
            v,
            old.map(|a| (a.proxy_mode.as_str(), a.proxy_url.as_deref())),
        )?;
        if let Some(fields) = v.get("config") {
            let fields = fields.as_object().ok_or_else(invalid)?;
            for (key, val) in fields {
                let field = provider
                    .descriptor()
                    .fields
                    .iter()
                    .find(|f| f.key == key)
                    .ok_or_else(invalid)?;
                let text = val.as_str().ok_or_else(invalid)?;
                if !text.is_empty() {
                    account.config.insert(key.clone(), text.to_owned());
                } else if !matches!(field.kind, FieldType::Secret) {
                    account.config.remove(key);
                }
            }
            // Never send an existing regional secret to a newly selected origin.
            if let Some(old) = old
                && provider.descriptor().fields.iter().any(|field| {
                    matches!(field.kind, FieldType::Select(_))
                        && old.config.get(field.key) != account.config.get(field.key)
                })
                && fields
                    .get("api_key")
                    .and_then(Value::as_str)
                    .is_none_or(str::is_empty)
            {
                return Err(Error::bad(
                    "new_key_required",
                    "Enter the API key for the new region.",
                ));
            }
        }
        provider
            .validate(&account.config)
            .map_err(|e| Error::bad("bad_provider", e.message()))?;
        Ok(account)
    }

    pub fn check_revision(&self, revision: Option<u64>) -> Result<()> {
        if revision != Some(self.revision) {
            return Err(Error::conflict(
                "stale_config",
                "This provider changed. Reload before editing.",
            ));
        }
        Ok(())
    }

    pub fn public(&self) -> Value {
        let descriptor = lookup(&self.provider).unwrap().descriptor();
        let mut config = json!({});
        let mut saved = Vec::new();
        for field in descriptor.fields {
            if let Some(value) = self.config.get(field.key) {
                if matches!(field.kind, FieldType::Secret) {
                    saved.push(field.key);
                } else {
                    config[field.key] = json!(value);
                }
            }
        }
        json!({"id":self.id, "revision":self.revision, "provider":self.provider,
            "label":self.label, "enabled":self.enabled, "config":config, "saved_secrets":saved,
            "proxy_mode":self.proxy_mode,"proxy_url":proxy::redact(self.proxy_url.as_deref())})
    }
}

pub(super) struct Accounts {
    path: PathBuf,
    previous: Option<Vec<u8>>,
    pub entries: Vec<Account>,
    pub readings: HashMap<String, Reading>,
}

impl Accounts {
    pub fn open(dir: &Path) -> Result<Self> {
        let path = dir.join("providers.json");
        let mut entries: Vec<Account> = Vec::new();
        let mut previous = None;
        let bad_file = || {
            Error::unavailable(
                "providers_file",
                "Cannot load providers.json. Check its format, owner and private permissions, then restart ccpd.",
            )
        };
        match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&path)
        {
            Ok(file) => {
                let meta = file.metadata()?;
                if !meta.is_file() || meta.uid() != paths::uid() || meta.mode() & 0o077 != 0 {
                    return Err(bad_file());
                }
                let mut bytes = vec![];
                file.take(MAX_FILE as u64 + 1).read_to_end(&mut bytes)?;
                if bytes.len() > MAX_FILE {
                    return Err(bad_file());
                }
                entries = serde_json::from_slice(&bytes).map_err(|_| bad_file())?;
                let mut ids = std::collections::HashSet::new();
                for a in &entries {
                    if Uuid::parse_str(&a.id).is_err() || !ids.insert(&a.id) {
                        return Err(bad_file());
                    }
                    let v = serde_json::to_value(a).map_err(|_| bad_file())?;
                    Account::parse(&v, None).map_err(|_| bad_file())?;
                }
                previous = Some(bytes);
            }
            Err(e) if e.kind() == ErrorKind::NotFound => (),
            Err(_) => return Err(bad_file()),
        }
        Ok(Self {
            path,
            previous,
            entries,
            readings: HashMap::new(),
        })
    }

    pub fn index(&self, id: &str) -> Result<usize> {
        self.entries
            .iter()
            .position(|a| a.id == id)
            .ok_or_else(|| Error::missing("unknown_account", "Monitoring account not found."))
    }

    fn save(&mut self, entries: Vec<Account>) -> Result<()> {
        let bytes = serde_json::to_vec_pretty(&entries).map_err(|_| invalid())?;
        if bytes.len() > MAX_FILE {
            return Err(Error::bad(
                "too_large",
                "Provider configuration exceeds 1 MiB.",
            ));
        }
        paths::replace(&self.path, &bytes, self.previous.as_deref())?;
        self.previous = Some(bytes);
        self.entries = entries;
        Ok(())
    }

    pub fn upsert(&mut self, id: Option<&str>, v: &Value) -> Result<Value> {
        let index = id.map(|id| self.index(id)).transpose()?;
        let account = Account::parse(v, index.map(|i| &self.entries[i]))?;
        if self.entries.iter().any(|a| {
            a.provider == account.provider && a.label == account.label && a.id != account.id
        }) {
            return Err(Error::conflict(
                "duplicate_provider",
                "Choose a distinct label for each account with this provider.",
            ));
        }
        let mut entries = self.entries.clone();
        let public = account.public();
        if let Some(i) = index {
            let old = &entries[i];
            let changed = old.config != account.config
                || old.proxy_mode != account.proxy_mode
                || old.proxy_url != account.proxy_url;
            entries[i] = account;
            self.save(entries)?;
            if let Some(reading) = self.readings.get_mut(&self.entries[i].id) {
                reading.invalidate(changed);
            }
        } else {
            entries.push(account);
            self.save(entries)?;
        }
        Ok(public)
    }

    pub fn remove(&mut self, id: &str, v: &Value) -> Result<()> {
        let i = self.index(id)?;
        self.entries[i].check_revision(v["revision"].as_u64())?;
        let mut entries = self.entries.clone();
        entries.remove(i);
        self.save(entries)?;
        self.readings.remove(id);
        Ok(())
    }
}
