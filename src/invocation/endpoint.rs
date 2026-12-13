use super::parse_invocation;
use std::path::Path;
use toml::{Table, Value};

pub fn http_endpoint(raw: &str) -> bool {
    url::Url::parse(raw).is_ok_and(|url| matches!(url.scheme(), "http" | "https") && url.has_host())
}

// Endpoint configuration is accepted only for direct native execution. The daemon's
// managed grammar must never accept it as part of a subscription launch.
pub fn codex_external_endpoint(args: &[String], cwd: &Path) -> bool {
    let mut endpoint = CodexEndpoint::default();
    parse_invocation("codex", args, cwd, Some(&mut endpoint)).is_ok() && endpoint.selected()
}

#[derive(Default)]
pub(super) struct CodexEndpoint(Table);

impl CodexEndpoint {
    pub(super) fn insert(&mut self, entry: &str) -> bool {
        let Some((key, _)) = entry.split_once('=') else {
            return false;
        };
        if !matches!(
            key,
            "model_provider" | "model_providers" | "model_catalog_json"
        ) || self.0.contains_key(key)
        {
            return false;
        }
        let Ok(parsed) = entry.parse::<Table>() else {
            return false;
        };
        if parsed.len() != 1 || !parsed.contains_key(key) {
            return false;
        }
        self.0.extend(parsed);
        true
    }

    fn selected(&self) -> bool {
        if self
            .0
            .get("model_catalog_json")
            .is_some_and(|v| !v.is_str())
        {
            return false;
        }
        match (self.0.get("model_provider"), self.0.get("model_providers")) {
            (Some(Value::String(id)), Some(Value::Table(providers)))
                if !id.is_empty() && id != "openai" && providers.len() == 1 =>
            {
                let Some(Value::Table(provider)) = providers.get(id) else {
                    return false;
                };
                provider
                    .get("requires_openai_auth")
                    .and_then(Value::as_bool)
                    == Some(false)
                    && provider
                        .get("base_url")
                        .and_then(Value::as_str)
                        .is_some_and(http_endpoint)
            }
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::invocation::classify;

    const BASE: &str = "https://fixture.invalid";
    const SELECT: &str = r#"model_provider="garcon_x""#;
    const PROVIDERS: &str = r#"model_providers={garcon_x = {base_url = "https://fixture.invalid", requires_openai_auth = false}}"#;
    const CATALOG: &str = r#"model_catalog_json="/tmp/a file.json""#;

    #[test]
    fn codex_needs_an_explicit_matching_endpoint() {
        let cwd = Path::new("/");
        let args = |entries: &[&str]| {
            let mut args = vec![String::from("app-server")];
            for entry in entries {
                args.extend(["--config".into(), (*entry).into()]);
            }
            args
        };
        let valid = args(&[CATALOG, PROVIDERS, SELECT]);
        assert!(codex_external_endpoint(&valid, cwd));
        assert!(classify("codex", &valid, cwd).is_err());
        for entries in [
            vec![SELECT],
            vec![PROVIDERS],
            vec![CATALOG],
            vec![SELECT, PROVIDERS, SELECT],
            vec![SELECT, PROVIDERS, "profile=\"unknown\""],
            vec![SELECT, "model_providers={}"],
            vec![SELECT, "model_providers={invalid"],
            vec![r#"model_provider="other""#, PROVIDERS],
            vec![SELECT, &PROVIDERS.replace("false", "true")],
            vec![SELECT, &PROVIDERS.replace(BASE, "")],
            vec![SELECT, &PROVIDERS.replace(BASE, "file:///tmp/local")],
        ] {
            assert!(
                !codex_external_endpoint(&args(&entries), cwd),
                "{entries:?}"
            );
        }
        for extra in [
            vec!["--stdio"],
            vec!["--listen", "ws://remote"],
            vec!["--for-session", "12345678-1234-4234-9234-123456789abc"],
        ] {
            let mut argv = valid.clone();
            argv.extend(extra.into_iter().map(str::to_owned));
            assert!(!codex_external_endpoint(&argv, cwd));
        }
    }

    #[test]
    fn config_operands_are_not_endpoint_selectors() {
        let cwd = Path::new("/");
        for argv in [
            vec![
                "exec",
                "--ephemeral",
                "--",
                "--config",
                SELECT,
                "--config",
                PROVIDERS,
            ],
            vec![
                "exec",
                "--ephemeral",
                "--model",
                SELECT,
                "--config",
                PROVIDERS,
            ],
            vec!["exec", "--ephemeral", "--config", PROVIDERS, SELECT],
            vec!["exec", "--config", SELECT, "--config", PROVIDERS, "-"],
        ] {
            let args: Vec<_> = argv.into_iter().map(str::to_owned).collect();
            assert!(!codex_external_endpoint(&args, cwd));
        }
    }
}
