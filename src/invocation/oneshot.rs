// Garcon Amp and Manager use the same isolation options for native one-shots.
// Check the operand of each option. An unsupported config must never become
// a managed provider override or a command hidden inside a list of values.
use std::{collections::BTreeSet, path::Path};
use toml::Value;

pub(super) fn claude_value(key: &str, value: &str) -> bool {
    match key {
        "--add-dir" | "--append-system-prompt-file" => Path::new(value).is_absolute(),
        "--mcp-config" => value == r#"{"mcpServers":{}}"#,
        "--tools" | "--allowed-tools" | "--disallowed-tools" => value.split(',').all(|name| {
            !name.is_empty() && name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
        }),
        _ => false,
    }
}

const DISABLED_FEATURES: &[&str] = &[
    "apps",
    "browser_use",
    "browser_use_external",
    "browser_use_full_cdp_access",
    "computer_use",
    "enable_mcp_apps",
    "external_agent_memory_import",
    "goals",
    "hooks",
    "in_app_browser",
    "memories",
    "multi_agent",
    "multi_agent_v2",
    "plugins",
    "recommended_plugins",
    "remote_plugin",
    "skill_mcp_dependency_install",
    "skill_search",
    "tool_suggest",
];

fn disabled(item: &Value, skill: bool) -> bool {
    item.as_table().is_some_and(|t| {
        t.get("enabled").and_then(Value::as_bool) == Some(false)
            && if skill {
                t.len() == 2
                    && t.get("path")
                        .and_then(Value::as_str)
                        .is_some_and(|p| Path::new(p).is_absolute())
            } else {
                t.len() == 1
            }
    })
}

fn codex_config(key: &str, raw: &str) -> bool {
    // Parse exactly one TOML value, never a document or a second assignment.
    match key {
        "model_reasoning_effort" => matches!(
            raw,
            r#""minimal""# | r#""low""# | r#""medium""# | r#""high""# | r#""xhigh""# | r#""max""#
        ),
        "skills.include_instructions" | "skills.bundled.enabled" => raw == "false",
        "model_instructions_file" => {
            matches!(raw.parse::<Value>(), Ok(Value::String(path)) if Path::new(&path).is_absolute())
        }
        "skills.config" => {
            matches!(raw.parse::<Value>(), Ok(Value::Array(skills)) if skills.iter().all(|s| disabled(s, true)))
        }
        "mcp_servers" => {
            matches!(raw.parse::<Value>(), Ok(Value::Table(servers)) if servers.iter().all(|(name, value)| !name.is_empty() && disabled(value, false)))
        }
        _ => false,
    }
}

// Both Garcon launchers enumerate the default profile before CCP has picked
// the one-shot account. Only their full isolation request needs a second list.
pub struct CodexMcp {
    pub value_index: usize,
    pub list_args: Vec<String>,
}

#[derive(Default)]
pub(super) struct CodexOptions<'a> {
    keys: BTreeSet<&'a str>,
    features: Vec<(&'a str, &'a str)>,
    mcp: Option<usize>,
}

impl<'a> CodexOptions<'a> {
    pub fn add_config(&mut self, entry: &'a str, index: usize) -> bool {
        let Some((key, raw)) = entry.split_once('=') else {
            return false;
        };
        if !self.keys.insert(key) || !codex_config(key, raw) {
            return false;
        }
        if key == "mcp_servers" {
            self.mcp = Some(index);
        }
        true
    }

    pub fn add_feature(&mut self, key: &'a str, name: &'a str) -> bool {
        let allowed = match key {
            "--enable" => name == "skip_host_skill_discovery",
            "--disable" => DISABLED_FEATURES.contains(&name),
            _ => false,
        };
        if !allowed || self.features.contains(&(key, name)) {
            return false;
        }
        self.features.push((key, name));
        true
    }

    pub fn isolation(self) -> Option<CodexMcp> {
        let value_index = self.mcp?;
        if ![
            "model_instructions_file",
            "skills.config",
            "skills.include_instructions",
            "skills.bundled.enabled",
        ]
        .iter()
        .all(|key| self.keys.contains(key))
            // add_feature accepts each of the allowed switches at most once.
            || self.features.len() != DISABLED_FEATURES.len() + 1
        {
            return None;
        }
        let mut list_args = vec!["mcp".into(), "list".into(), "--json".into()];
        for (key, value) in self.features {
            list_args.extend([key.to_owned(), value.to_owned()]);
        }
        Some(CodexMcp {
            value_index,
            list_args,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::invocation::{Intent, classify};

    fn check(tool: &str, args: &[&str]) -> Option<Intent> {
        let args: Vec<_> = args.iter().map(|s| s.to_string()).collect();
        classify(tool, &args, Path::new("/")).ok().map(|i| i.intent)
    }

    #[test]
    fn claude_isolation_needs_one_shot_and_unambiguous_operands() {
        for arg in ["--safe-mode", "--strict-mcp-config"] {
            assert!(matches!(
                check("claude", &["-p", arg]),
                Some(Intent::Print(_))
            ));
            for args in [
                vec![arg],
                vec![arg, "--help"],
                vec![
                    "-p",
                    arg,
                    "--resume",
                    "a0000000-0000-4000-8000-000000000001",
                ],
            ] {
                assert_eq!(check("claude", &args), None, "{args:?}");
            }
        }
        for (key, value) in [
            ("--mcp-config", r#"{"mcpServers":{}}"#),
            ("--tools", "Glob,Grep,Read"),
            ("--disallowed-tools", "Agent,Task"),
            ("--allowed-tools", "Bash,Read"),
            ("--add-dir", "/work"),
            ("--append-system-prompt-file", "/work/my policy"),
        ] {
            assert!(matches!(
                check("claude", &["-p", key, value]),
                Some(Intent::Print(_))
            ));
            assert_eq!(check("claude", &[key, value]), None);
            assert_eq!(check("claude", &["-p", key]), None);
            assert_eq!(
                check("claude", &["-p", key, "--no-session-persistence"]),
                None
            );
        }
        for args in [
            vec!["-p", "--mcp-config", "/work/servers.json"],
            vec!["-p", "--mcp-config", r#"{"mcpServers":{"other":{}}}"#],
            vec!["-p", "--tools", "Read", "doctor"],
            vec!["-p", "--add-dir", "/work", "/other"],
            vec!["-p", "--safe-mode", "--settings", "{}"],
            vec![
                "-p",
                "--safe-mode",
                "--input-format",
                "stream-json",
                "--output-format",
                "stream-json",
            ],
        ] {
            assert_eq!(check("claude", &args), None, "{args:?}");
        }
    }

    #[test]
    fn codex_isolation_never_reclassifies_a_resume_or_allows_an_identity_override() {
        for args in [
            vec!["--disable", "plugins"],
            vec![
                "--disable",
                "plugins",
                "resume",
                "a0000000-0000-4000-8000-000000000001",
            ],
            vec!["mcp", "add", "--disable", "apps"],
            vec!["mcp", "list", "--json", "--enable", "plugins"],
            vec!["mcp", "list", "--json", "--disable", "unrecognized"],
            vec!["-c", "skills.config=[]", "exec", "--", "--ephemeral"],
            vec![
                "-c",
                "skills.config=[]",
                "-c",
                "skills.config=[]",
                "exec",
                "--ephemeral",
            ],
            vec![
                "-c",
                "skills.config=[]",
                "exec",
                "--ephemeral",
                "resume",
                "a0000000-0000-4000-8000-000000000001",
            ],
            vec!["--disable", "--enable", "exec", "--ephemeral"],
            vec!["--enable", "plugins", "exec", "--ephemeral"],
            vec!["exec", "--ephemeral", "--ask-for-approval", "never"],
            vec!["--ask-for-approval", "on-request", "exec", "--ephemeral"],
        ] {
            assert_eq!(check("codex", &args), None, "{args:?}");
        }
        for value in [
            r#"model_provider="other""#,
            "model_providers={}",
            r#"cli_auth_credentials_store="file""#,
            "skills.include_instructions=true",
            "skills.bundled.enabled=true",
            "skills.config=[]\nprofile='other'",
            "skills.config=[{path='/work/a',enabled=true}]",
            "skills.config=[{path='/work/a',enabled=false,extra=true}]",
            "model_instructions_file='relative'",
            "model_instructions_file='/a'\nmodel_provider='other'",
            "mcp_servers={x={enabled=true}}",
            "mcp_servers={x={enabled=false,command='other'}}",
            "mcp_servers={x={enabled='false'}}",
            "mcp_servers=[]",
        ] {
            assert_eq!(
                check("codex", &["-c", value, "exec", "--ephemeral", "-"]),
                None,
                "{value}"
            );
        }
    }
}
