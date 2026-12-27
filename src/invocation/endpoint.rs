use std::cell::Cell;
use toml::{Table, Value};

pub fn http_endpoint(raw: &str) -> bool {
    // The URL parser silently removes an empty port.
    let Some((_, rest)) = raw.split_once("://") else {
        return false;
    };
    if rest
        .split(['/', '?', '#'])
        .next()
        .is_some_and(|authority| authority.ends_with(':'))
    {
        return false;
    }
    // URL parsing normally repairs inputs such as https:/host and strips newlines.
    let violation = Cell::new(false);
    url::Url::options()
        .syntax_violation_callback(Some(&|_| violation.set(true)))
        .parse(raw)
        .is_ok_and(|url| {
            !violation.get() && matches!(url.scheme(), "http" | "https") && url.has_host()
        })
}

// Inspect native configuration arguments independently of subscription routing.
// A valid provider pair can accompany a command CCP would not otherwise manage.
pub fn codex_external_endpoint(args: &[String]) -> bool {
    if !args.iter().any(|arg| arg.contains("model_providers")) {
        return false;
    }
    let mut endpoint = CodexEndpoint::default();
    let mut it = args.iter().map(String::as_str);
    let mut listen = false;
    while let Some(arg) = it.next() {
        let (flag, inline) = arg
            .split_once('=')
            .map_or((arg, None), |(k, v)| (k, Some(v)));
        match flag {
            "--" => break,
            "-c" | "--config" => {
                let Some(value) = inline.or_else(|| it.next()) else {
                    return false;
                };
                if !endpoint.insert(value) {
                    return false;
                }
            }
            "--listen" => {
                if listen || inline.or_else(|| it.next()) != Some("stdio://") {
                    return false;
                }
                listen = true;
            }
            "--stdio" | "--for-session" | "--profile" | "-p" => return false,
            "-m"
            | "--model"
            | "-C"
            | "--cd"
            | "-i"
            | "--image"
            | "-o"
            | "--output-last-message"
            | "--output-schema"
            | "--add-dir"
            | "--sandbox"
            | "-s"
            | "--ask-for-approval"
            | "-a"
            | "--enable"
            | "--disable"
            | "--env"
            | "--url"
                if inline.is_none() =>
            {
                it.next();
            }
            _ => {}
        }
    }
    endpoint.selected()
}

#[derive(Default)]
struct CodexEndpoint(Table);

impl CodexEndpoint {
    fn insert(&mut self, entry: &str) -> bool {
        let Some((key, raw)) = entry.split_once('=') else {
            return false;
        };
        let key = key.trim();
        if !matches!(
            key,
            "model_provider" | "model_providers" | "model_catalog_json"
        ) {
            return key != "profile" && !key.starts_with("model_providers.");
        }
        if self.0.contains_key(key) {
            return false;
        }
        let Ok(parsed) = raw.trim().parse::<Value>() else {
            return false;
        };
        self.0.insert(key.into(), parsed);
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
                if !id.is_empty() && id.trim() == id && id != "openai" && providers.len() == 1 =>
            {
                let Some(Value::Table(provider)) = providers.get(id) else {
                    return false;
                };
                !provider.keys().any(|key| key.trim().is_empty())
                    && provider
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
    use std::path::Path;

    const BASE: &str = "https://fixture.invalid";
    const SELECT: &str = r#"model_provider="garcon_x""#;
    const PROVIDERS: &str = r#"model_providers={garcon_x = {base_url = "https://fixture.invalid", requires_openai_auth = false}}"#;
    const CATALOG: &str = r#"model_catalog_json="/tmp/a file.json""#;

    #[test]
    fn endpoints_require_well_formed_http_urls() {
        for url in ["http://[::1]:8080/v1", "HTTPS://example.org/a%20b"] {
            assert!(http_endpoint(url), "{url:?}");
        }
        for url in [
            "https:host",
            "http:/host",
            "https:///host",
            "https://",
            "https://host/a b",
            "https://ho\nst",
            " https://host",
            r"https://host\path",
            "http://host:65536",
            "http://host:/v1",
            "https://host/%zz",
            "https://user@host",
        ] {
            assert!(!http_endpoint(url), "{url:?}");
        }
    }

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
        assert!(codex_external_endpoint(&valid));
        assert!(classify("codex", &valid, cwd).is_err());
        for entries in [
            vec![SELECT, &format!("{PROVIDERS}\nother=true")],
            vec![SELECT, &format!("{PROVIDERS}\n[extra]")],
            vec![
                SELECT,
                &PROVIDERS.replace("base_url", r#""" = 1, base_url"#),
            ],
            vec![SELECT, &PROVIDERS.replace("false", r#""false""#)],
            vec![SELECT, &PROVIDERS.replace(BASE, "https:/host")],
            vec![
                SELECT,
                &PROVIDERS.replace("garcon_x =", "other = {}, garcon_x ="),
            ],
            vec![
                r#"model_provider=" ""#,
                &PROVIDERS.replace("garcon_x", r#"" ""#),
            ],
            vec![
                r#"model_provider="openai""#,
                &PROVIDERS.replace("garcon_x", "openai"),
            ],
            vec![SELECT, PROVIDERS, PROVIDERS],
            vec![SELECT, PROVIDERS, CATALOG, CATALOG],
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
            assert!(!codex_external_endpoint(&args(&entries)), "{entries:?}");
        }
        for extra in [
            vec!["--listen", "stdio://", "--listen=stdio://"],
            vec!["--stdio"],
            vec!["--listen", "ws://remote"],
            vec!["--for-session", "12345678-1234-4234-9234-123456789abc"],
        ] {
            let mut argv = valid.clone();
            argv.extend(extra.into_iter().map(str::to_owned));
            assert!(!codex_external_endpoint(&argv));
        }
    }

    #[test]
    fn config_operands_are_not_endpoint_selectors() {
        let cwd = Path::new("/");
        let valid = vec![
            "exec".into(),
            "--ephemeral".into(),
            format!("--config={SELECT}"),
            format!("--config={PROVIDERS}"),
            "-".into(),
        ];
        assert!(codex_external_endpoint(&valid));
        assert!(classify("codex", &valid, cwd).is_err());
        for argv in [
            vec!["exec", "--config", SELECT, "--config", PROVIDERS, "-"],
            vec![
                "exec",
                "--ephemeral",
                "--config",
                SELECT,
                "--config",
                PROVIDERS,
                "--help",
            ],
            vec!["-c", PROVIDERS, "resume", "--last", "-c", SELECT],
            vec![
                "--config",
                SELECT,
                "--config",
                PROVIDERS,
                "review",
                "--uncommitted",
            ],
        ] {
            let args: Vec<_> = argv.into_iter().map(str::to_owned).collect();
            assert!(codex_external_endpoint(&args));
            assert!(classify("codex", &args, cwd).is_err());
        }
        for argv in [
            vec!["exec", "--model", "--config", SELECT, "--config", PROVIDERS],
            vec![
                "exec",
                "--ephemeral",
                "--config",
                SELECT,
                "--model",
                PROVIDERS,
            ],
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
        ] {
            let args: Vec<_> = argv.into_iter().map(str::to_owned).collect();
            assert!(!codex_external_endpoint(&args));
        }
    }
}
