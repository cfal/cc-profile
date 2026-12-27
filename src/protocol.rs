use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, path::PathBuf};

pub const VERSION: u8 = 3;
pub const PRIVATE_REQUEST_MAX_BYTES: usize = 256 * 1024;
pub const QUOTA_WAIT: std::time::Duration = std::time::Duration::from_secs(120);
// Keep this value compatible with existing launchers and startup history.
pub const DEFAULT_ACCOUNT_DECISION: &str = "current";
pub const ENDPOINT_HOME: &str = "/v3/endpoint-home";
pub const ENDPOINT_DECISION: &str = "custom_endpoint";
pub const ACP_LAUNCH: &str = "/v4/agy-acp/launch";
pub const ACP_CHECK: &str = "/v4/agy-acp/check";
pub const ACP_LIST: &str = "/v4/agy-acp/list";
pub const ACP_LISTED: &str = "/v4/agy-acp/listed";
pub const CODEX_CHECK: &str = "/v4/codex-stdio/check";
pub const CODEX_LAUNCH: &str = "/v4/codex-stdio/launch";
pub const CODEX_OWNER: &str = "/v4/codex-stdio/owner";
pub const CODEX_BROWSE: &str = "/v4/codex-stdio/browse";
pub const CODEX_LISTED: &str = "/v4/codex-stdio/listed";
pub const CODEX_BROWSE_MAX_PROFILES: usize = 32;
pub const CODEX_BROWSE_MAX_THREADS: usize = 2048;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RoutingMode {
    RoundRobin,
    MostRemaining,
    LeastRemaining,
    EarliestExpiryMostRemaining,
    EarliestExpiryLeastRemaining,
    Priority,
}
impl RoutingMode {
    pub fn name(self) -> &'static str {
        match self {
            Self::RoundRobin => "round_robin",
            Self::MostRemaining => "most_remaining",
            Self::LeastRemaining => "least_remaining",
            Self::EarliestExpiryMostRemaining => "earliest_expiry_most_remaining",
            Self::EarliestExpiryLeastRemaining => "earliest_expiry_least_remaining",
            Self::Priority => "priority",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        [
            Self::RoundRobin,
            Self::MostRemaining,
            Self::LeastRemaining,
            Self::EarliestExpiryMostRemaining,
            Self::EarliestExpiryLeastRemaining,
            Self::Priority,
        ]
        .into_iter()
        .find(|m| m.name() == s)
    }
    pub fn uses_remaining(self) -> bool {
        matches!(
            self,
            Self::MostRemaining
                | Self::LeastRemaining
                | Self::EarliestExpiryMostRemaining
                | Self::EarliestExpiryLeastRemaining
        )
    }
}

pub fn profile_login_args(tool: &str, status: bool) -> Option<&'static [&'static str]> {
    match (tool, status) {
        ("claude", false) => Some(&["auth", "login"]),
        ("claude", true) => Some(&["auth", "status"]),
        ("codex", false) => Some(&["login"]),
        ("codex", true) => Some(&["login", "status"]),
        ("agy", false) => Some(&["acp", "--login"]),
        ("agy", true) => Some(crate::agy::STATUS),
        _ => None,
    }
}
// Endpoint credentials and arguments (including inline provider definitions)
// stay in the launcher. The daemon only supplies the default storage location.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EndpointRequest {
    pub request_id: String,
    pub tool: String,
    pub binary: PathBuf,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub request_id: String,
    pub ticket: String,
    pub tool: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub login_profile: Option<i64>,
    pub argv: Vec<String>,
    pub cwd: PathBuf,
    pub binary: Option<PathBuf>,
    pub override_names: Vec<String>,
}
impl Request {
    pub fn rotating_invocation(&self) -> Option<crate::invocation::Invocation> {
        if self.login_profile.is_some() || !self.override_names.is_empty() {
            return None;
        }
        crate::invocation::classify(&self.tool, &self.argv, &self.cwd)
            .ok()
            .filter(|i| i.intent.rotates())
    }
    pub fn managed_codex_stdio(&self) -> bool {
        self.tool == "codex"
            && self.login_profile.is_none()
            && self.argv.first().is_some_and(|a| a == "app-server")
            && !matches!(self.argv.get(1).map(String::as_str), Some("-h" | "--help"))
    }
    pub fn managed_agy_acp(&self) -> bool {
        self.tool == "agy"
            && self.login_profile.is_none()
            && self.argv.first().is_some_and(|a| a == "acp")
            && self.argv != ["acp", "--help"]
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ListedPage {
    pub request_id: String,
    pub ticket: String,
    // Only native IDs and workspaces cross the socket; titles stay on the ACP stream.
    pub sessions: Vec<(String, String)>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CodexListed {
    pub binary: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bound: Option<(String, String)>,
    pub profiles: Vec<(i64, i64)>,
    pub threads: Vec<(i64, String, String)>,
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub struct Plan {
    pub v: u8,
    pub request_id: String,
    pub tool: String,
    pub config_id: i64,
    pub label: String,
    pub decision: String,
    pub env_set: BTreeMap<String, String>,
    pub env_unset: Vec<String>,
    pub argv: Vec<String>,
}

#[derive(Serialize, Deserialize)]
pub struct Failure {
    pub request_id: String,
    pub ticket: String,
    pub errno: i32,
}
