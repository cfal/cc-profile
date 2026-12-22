use ccpd::{
    invocation::{
        Intent, Invocation, classify, codex_external_endpoint, http_endpoint, native_update,
    },
    native::{PROXIES, native_executable, profile_home_env, version_probe_reply},
    paths,
    protocol::{
        DEFAULT_ACCOUNT_DECISION, Failure, PRIVATE_REQUEST_MAX_BYTES, Plan, Request, RoutingMode,
        VERSION, profile_login_args,
    },
    socket,
    types::{Error, Result},
};
use serde::{Deserialize, de::DeserializeOwned};
use std::{
    env,
    ffi::{CString, OsString},
    io,
    os::unix::ffi::OsStrExt,
    path::Path,
    process::ExitCode,
    time::Duration,
};
use tokio::time::{Instant, timeout_at};
use uuid::Uuid;

#[path = "ccp/acp.rs"]
mod acp;
#[path = "ccp/child.rs"]
mod child;
#[path = "ccp/codex.rs"]
mod codex;

const HELP: &str = "Usage: ccp <claude|codex|agy> [native arguments...]

  ccp claude --model opus
  ccp claude --model opus -p 'summarize' --output-format json
  ccp codex exec --json 'review these changes'
  ccp codex exec --ephemeral --sandbox read-only 'summarize'
  ccp claude --resume <session-uuid>
  ccp claude --print --verbose --input-format stream-json --output-format stream-json
    --resume <source-uuid> --fork-session [--resume-session-at <message-uuid>] --session-id <child-uuid>
  ccp codex resume <session-uuid>
  ccp codex app-server [--for-session <uuid>]
  ccp agy
  ccp agy --print --sandbox 'summarize'
  ccp agy models
  ccp agy --conversation <session-uuid>
  ccp agy --resume <session-uuid>       (or -r)
  ccp agy acp [--for-session <session-id>]
  ccp login <profile-id> [--status]
  ccp usage <antigravity-profile-id>
  ccp claude update                    (or upgrade)
  ccp codex update
  ccp agy update

Native updates use the tool's default account. Check Settings > Binary versions
before updating AgY. CCP requires an exact AgY version for managed launches.

New chats follow the routing policy; exact resumes use their original config. No transfers,
pickers or --last. Choose each provider's default account for maintenance commands in
the ccpd web panel (default http://127.0.0.1:8743). If using CC_PROFILE_RUNTIME_PATH,
set it for both launcher and daemon so they use the same ccpd.sock.
Claude base URLs and explicit Codex provider definitions use the caller's native home.";
const CLAUDE_OVERRIDES: &[&str] = &[
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "ANTHROPIC_BASE_URL",
    "CLAUDE_CODE_OAUTH_TOKEN",
    "CLAUDE_CODE_OAUTH_TOKEN_FD",
    "CLAUDE_CODE_SIMPLE",
    "CLAUDE_CODE_USE_BEDROCK",
    "CLAUDE_CODE_USE_VERTEX",
    "CLAUDE_CODE_USE_FOUNDRY",
    "CLAUDE_CODE_USE_GATEWAY",
    "CLAUDE_CODE_SESSION_ACCESS_TOKEN",
];
const CODEX_OVERRIDES: &[&str] = &[
    "OPENAI_API_KEY",
    "CODEX_API_KEY",
    "CODEX_ACCESS_TOKEN",
    "OPENAI_BASE_URL",
    "CODEX_SQLITE_HOME",
    "CODEX_MANAGED_CONFIG_PATH",
    "CODEX_CHATGPT_BASE_URL",
    "CODEX_APP_SERVER_CHATGPT_BASE_URL",
    "CODEX_EXEC_SERVER_URL",
    "CODEX_EXEC_SERVER_NOISE_REGISTRY_URL",
    "CODEX_OSS_BASE_URL",
    "CODEX_OSS_PORT",
    "CODEX_AUTHAPI_BASE_URL",
    "CODEX_APP_SERVER_LOGIN_ISSUER",
    "CODEX_APP_SERVER_LOGIN_CLIENT_ID",
    "CODEX_AGENT_IDENTITY_AUTHAPI_BASE_URL",
    "CODEX_AGENT_IDENTITY_JWKS_BASE_URL",
    "CODEX_REFRESH_TOKEN_URL_OVERRIDE",
    "CODEX_REVOKE_TOKEN_URL_OVERRIDE",
];

fn invalid() -> Error {
    Error::bad("invalid_plan", "Invalid launch plan; refusing to execute.")
}
fn utf8() -> Error {
    Error::bad("encoding", "Arguments and working directory must be UTF-8.")
}
fn validate_patch<'a>(plan: &'a Plan, req: &Request) -> Result<&'a str> {
    let home = profile_home_env(&req.tool);
    let allowed = |k: &str| k == home || PROXIES.contains(&k);
    let path = plan.env_set.get(home).ok_or_else(invalid)?;
    if plan.v != VERSION
        || plan.request_id != req.request_id
        || plan.tool != req.tool
        || req.login_profile.is_some_and(|id| {
            id != plan.config_id || plan.argv != req.argv || plan.decision != "profile_login"
        })
        || !Path::new(path).is_absolute()
        || path.chars().any(char::is_control)
        || plan.label.chars().any(char::is_control)
        || plan.argv.iter().any(|s| s.contains('\0'))
        || plan
            .env_set
            .iter()
            .any(|(k, v)| !allowed(k) || v.contains('\0'))
        || plan
            .env_unset
            .iter()
            .any(|k| !allowed(k) || plan.env_set.contains_key(k))
    {
        return Err(invalid());
    }
    Ok(path)
}
fn debug_route(plan: &Plan, home: &str) {
    if env::var_os("CC_PROFILE_DEBUG").as_deref() == Some("1".as_ref()) {
        eprintln!("ccp: {}/{} -> {home}", plan.tool, plan.label);
    }
}
fn validate<'a>(plan: &'a Plan, req: &Request) -> Result<(&'a str, Option<Invocation>)> {
    let path = validate_patch(plan, req)?;
    let mut managed = None;
    if native_update(&plan.tool, &plan.argv) && plan.argv != req.argv {
        return Err(invalid());
    }
    if req.login_profile.is_none()
        && (req.tool != "claude"
            || native_update(&req.tool, &req.argv)
            || plan.argv != req.argv
            || req
                .argv
                .iter()
                .any(|a| matches!(a.as_str(), "-p" | "--print" | "--fork-session")))
    {
        let i = classify(&req.tool, &req.argv, &req.cwd)?;
        if req.tool == "claude" && i.intent == Intent::New {
            // A literal flag after "--" can be chat text. The daemon may only
            // prepend a session ID to a new chat, never turn it into a fork.
            if plan.argv != req.argv
                && !matches!(plan.argv.as_slice(), [flag, id, rest @ ..]
                    if flag == "--session-id" && Uuid::parse_str(id).is_ok() && rest == req.argv)
            {
                return Err(invalid());
            }
            return Ok((path, None));
        }
        let valid_decision = match i.intent {
            Intent::New | Intent::ClaudeStreamNew(_) | Intent::Print(_) => {
                RoutingMode::parse(&plan.decision).is_some()
            }
            Intent::Resume(_) | Intent::ClaudeStreamFork { .. } => plan.decision == "sticky",
            Intent::Misc => plan.decision == DEFAULT_ACCOUNT_DECISION,
        };
        if plan.argv != i.intent.argv(&req.argv) || !valid_decision || plan.config_id <= 0 {
            return Err(invalid());
        }
        let stdio = req.tool == "codex" && req.argv.first().is_some_and(|s| s == "app-server");
        if i.codex_mcp.is_some()
            || i.agy_text_stdin
            || ((req.tool == "agy" || stdio)
                && !matches!(i.intent, Intent::Misc | Intent::Print(_)))
        {
            managed = Some(i);
        }
    }
    Ok((path, managed))
}

#[derive(Deserialize)]
struct Denial {
    message: String,
}

async fn request<T: DeserializeOwned>(
    route: &'static str,
    body: &[u8],
    deadline: Instant,
) -> Result<T> {
    if body.len() > PRIVATE_REQUEST_MAX_BYTES {
        return Err(Error::bad(
            "request_size",
            "Launch request too large; use stdin for a long prompt.",
        ));
    }
    for attempt in 0..2 {
        // Retry transport failures only, with identical bytes and the original deadline.
        let (status, reply) = match timeout_at(deadline, socket::post(route, body)).await {
            Ok(Err(e)) if e.1 == "transport" && attempt == 0 => continue,
            Ok(result) => result?,
            Err(_) => {
                return Err(Error::unavailable(
                    "timeout",
                    "Timed out waiting for a routing decision. Nothing was executed.",
                ));
            }
        };
        if status != axum::http::StatusCode::OK {
            let msg = serde_json::from_slice::<Denial>(&reply)
                .map(|v| v.message)
                .unwrap_or_else(|_| format!("Router refused the request ({status}). Check that ccp and ccpd are up to date."));
            return Err(Error(status, "refused", msg));
        }
        return serde_json::from_slice(&reply).map_err(|_| invalid());
    }
    Err(socket::unreachable())
}

struct Strings {
    _values: Vec<CString>,
    pointers: Vec<*const libc::c_char>,
}
// Pointers refer only to immutable CString allocations owned by this list.
unsafe impl Send for Strings {}
unsafe impl Sync for Strings {}
impl Strings {
    fn new(values: Vec<CString>) -> Self {
        let pointers = values
            .iter()
            .map(|v| v.as_ptr())
            .chain(std::iter::once(std::ptr::null()))
            .collect();
        Self {
            _values: values,
            pointers,
        }
    }
}

const DIRECT_EXEC_PID: &str = "CCP_DIRECT_EXEC_PID";

struct NativeExec {
    path: CString,
    args: Strings,
    vars: Strings,
}
impl NativeExec {
    fn new(binary: &Path, tool: &str, argv: &[String], plan: Option<&Plan>) -> Self {
        let mut env = env::vars_os().collect::<std::collections::BTreeMap<_, _>>();
        // A shell spawned by a pre-v2 chat can still carry the old hook ticket.
        for k in ["CCP_LAUNCH_ID", "CCP_OBSERVE_TICKET"] {
            env.remove(std::ffi::OsStr::new(k));
        }
        if let Some(p) = plan {
            for k in &p.env_unset {
                env.remove(std::ffi::OsStr::new(k));
            }
            for (k, v) in &p.env_set {
                env.insert(k.into(), v.into());
            }
            env.remove(std::ffi::OsStr::new(DIRECT_EXEC_PID));
        } else {
            env.insert(
                DIRECT_EXEC_PID.into(),
                std::process::id().to_string().into(),
            );
        }
        let vars: Vec<_> = env
            .into_iter()
            .map(|(mut k, v)| {
                k.push("=");
                k.push(v);
                CString::new(k.as_bytes()).unwrap()
            })
            .collect();
        let args: Vec<_> = std::iter::once(tool)
            .chain(argv.iter().map(String::as_str))
            .map(|s| CString::new(s.as_bytes()).unwrap())
            .collect();
        let path = CString::new(binary.as_os_str().as_bytes()).unwrap();
        Self {
            path,
            args: Strings::new(args),
            vars: Strings::new(vars),
        }
    }
    fn exec(&self) -> io::Error {
        // Also used after fork: no allocation, PATH lookup, or shell fallback.
        unsafe {
            libc::execve(
                self.path.as_ptr(),
                self.args.pointers.as_ptr(),
                self.vars.pointers.as_ptr(),
            );
        }
        io::Error::last_os_error()
    }
}
fn direct_endpoint(tool: &str, argv: &[String], cwd: &Path, overrides: &[String]) -> bool {
    // An update is installation maintenance even when a custom endpoint is set.
    if native_update(tool, argv) {
        return false;
    }
    match tool {
        "claude" => {
            overrides.iter().all(|k| {
                matches!(
                    k.as_str(),
                    "ANTHROPIC_BASE_URL" | "ANTHROPIC_AUTH_TOKEN" | "ANTHROPIC_API_KEY"
                )
            }) && env::var("ANTHROPIC_BASE_URL").is_ok_and(|url| http_endpoint(&url))
                && classify(tool, argv, cwd).is_ok()
        }
        "codex" => {
            overrides.iter().all(|k| {
                matches!(
                    k.as_str(),
                    "OPENAI_BASE_URL" | "OPENAI_API_KEY" | "CODEX_API_KEY"
                )
            }) && codex_external_endpoint(argv, cwd)
        }
        _ => false,
    }
}

fn exec_error(error: io::Error) -> ExitCode {
    eprintln!("ccp: exec failed: {error}");
    ExitCode::from(if error.raw_os_error() == Some(libc::ENOENT) {
        127
    } else {
        126
    })
}

async fn run() -> Result<ExitCode> {
    let mut args = env::args_os();
    let invoked = args.next();
    let alias = invoked
        .as_deref()
        .and_then(|p| Path::new(p).file_name())
        .filter(|name| matches!(name.to_str(), Some("codex" | "claude" | "agy")));
    let first = alias.map(OsString::from).or_else(|| args.next());
    let mut login_profile = None;
    let login_tool: String;
    let deadline = Instant::now() + Duration::from_secs(5);
    let (tool, argv) = match first
        .as_deref()
        .map(|s| s.to_str().ok_or_else(utf8))
        .transpose()?
    {
        None | Some("-h" | "--help") => {
            println!("{HELP}");
            return Ok(ExitCode::SUCCESS);
        }
        Some("--version" | "-V") => {
            println!(
                "{}",
                version_probe_reply()
                    .as_deref()
                    .unwrap_or(concat!("ccp ", env!("CARGO_PKG_VERSION")))
            );
            return Ok(ExitCode::SUCCESS);
        }
        Some(t @ ("claude" | "codex" | "agy")) => (
            t,
            args.map(OsString::into_string)
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(|_| utf8())?,
        ),
        Some(op @ ("login" | "usage")) => {
            let syntax = if op == "login" {
                "Usage: ccp login <profile-id> [--status]"
            } else {
                "Usage: ccp usage <antigravity-profile-id>"
            };
            login_profile = args
                .next()
                .and_then(|s| s.to_str()?.parse::<i64>().ok())
                .filter(|id| *id > 0);
            let Some(id) = login_profile else {
                eprintln!("{syntax}");
                return Ok(ExitCode::from(2));
            };
            let status = match args.next() {
                None => false,
                Some(s) if op == "login" && s == "--status" && args.next().is_none() => true,
                _ => {
                    eprintln!("{syntax}");
                    return Ok(ExitCode::from(2));
                }
            };
            login_tool = request("/v2/profile-tool", id.to_string().as_bytes(), deadline).await?;
            let native = if op == "usage" {
                if login_tool != "agy" {
                    return Err(Error::bad(
                        "unsupported_tool",
                        "Use the Dashboard quota meters for Claude and Codex.",
                    ));
                }
                ccpd::agy::PROFILE_USAGE
            } else {
                profile_login_args(&login_tool, status).ok_or_else(invalid)?
            };
            (
                login_tool.as_str(),
                native.iter().map(|s| s.to_string()).collect(),
            )
        }
        _ => {
            eprintln!("{HELP}");
            return Ok(ExitCode::from(2));
        }
    };
    if argv == ["--version"]
        && let Some(reply) = version_probe_reply()
    {
        println!("{reply}");
        return Ok(ExitCode::SUCCESS);
    }
    // exec preserves the PID even when PATH selects a different copy of CCP.
    if env::var(DIRECT_EXEC_PID).is_ok_and(|pid| pid == std::process::id().to_string()) {
        return Err(Error::bad(
            "launcher_alias",
            "Direct execution reached another CCP launcher. Check PATH for launcher copies.",
        ));
    }
    let binary = match native_executable(tool) {
        Ok(path) => path,
        Err(e) => {
            eprintln!("ccp: {e}");
            return Ok(ExitCode::from(2));
        }
    };
    if let Some(path) = &binary {
        path.to_str().ok_or_else(utf8)?;
    }
    let cwd = env::current_dir()?;
    cwd.to_str().ok_or_else(utf8)?;
    let names = if tool == "agy" {
        ccpd::agy::OVERRIDES
    } else if tool == "claude" {
        CLAUDE_OVERRIDES
    } else {
        CODEX_OVERRIDES
    };
    let mut override_names: Vec<String> = names
        .iter()
        .filter(|k| env::var_os(k).is_some_and(|v| !v.is_empty()))
        .map(|k| (*k).into())
        .collect();
    override_names.sort_unstable();
    if login_profile.is_none() && direct_endpoint(tool, &argv, &cwd, &override_names) {
        let binary = binary
            .as_deref()
            .ok_or_else(|| Error::bad("binary", "Native executable not found on PATH."))?;
        if env::var_os("CC_PROFILE_DEBUG").as_deref() == Some("1".as_ref()) {
            eprintln!("ccp: {tool} custom endpoint -> native (unmanaged)");
        }
        return Ok(exec_error(
            NativeExec::new(binary, tool, &argv, None).exec(),
        ));
    }
    let req = Request {
        request_id: Uuid::new_v4().to_string(),
        ticket: paths::secret()?,
        tool: tool.into(),
        login_profile,
        argv,
        cwd,
        binary,
        override_names,
    };
    if req.managed_codex_stdio()
        && req.override_names.is_empty()
        && classify(tool, &req.argv, &req.cwd).is_ok_and(|i| i.intent == Intent::New)
    {
        return codex::lazy::run(req).await;
    }
    if tool == "agy"
        && req.login_profile.is_none()
        && req.override_names.is_empty()
        && req.argv.first().is_some_and(|a| a == "acp")
        && classify(tool, &req.argv, &req.cwd).is_ok_and(|i| i.intent == Intent::New)
    {
        return acp::lazy::run(req).await;
    }
    let mut plan = launch(&req, deadline).await?;
    let (home, managed) = validate(&plan, &req)?;
    let binary = req
        .binary
        .as_deref()
        .ok_or_else(|| Error::bad("binary", "Native executable not found on PATH."))?;
    debug_route(&plan, home);
    if tool == "agy" {
        let result = acp::run(binary, Path::new(home), &req, &plan, managed.as_ref(), None).await;
        if result.is_err() {
            record_failure(&req, libc::EIO).await;
        }
        return result;
    }
    if let Some(invocation) = managed {
        if let Some(mcp) = invocation.codex_mcp {
            match codex::disabled_servers(binary, &plan, &invocation.workspace, &mcp.list_args)
                .await
            {
                Ok(entry) => plan.argv[mcp.value_index] = entry,
                Err(e) => {
                    record_failure(&req, libc::EIO).await;
                    return Err(e);
                }
            }
        } else {
            match codex::run_stdio(binary, &req, &plan).await {
                Ok(code) => return Ok(code),
                Err(e) => {
                    record_failure(&req, libc::EIO).await;
                    return Err(e);
                }
            }
        }
    }
    let error = NativeExec::new(binary, tool, &plan.argv, Some(&plan)).exec();
    let errno = error.raw_os_error().unwrap_or(libc::EIO);
    record_failure(&req, errno).await;
    Ok(exec_error(error))
}
async fn launch(req: &Request, deadline: Instant) -> Result<Plan> {
    let deadline = if req.rotating_invocation().is_some() {
        deadline + ccpd::protocol::QUOTA_WAIT
    } else {
        deadline
    };
    request(
        if req.managed_agy_acp() {
            ccpd::protocol::ACP_LAUNCH
        } else if req.managed_codex_stdio() {
            ccpd::protocol::CODEX_LAUNCH
        } else {
            "/v3/launch"
        },
        &serde_json::to_vec(req).map_err(|_| utf8())?,
        deadline,
    )
    .await
}
// Each user request gets one admission ticket; transport retries reuse it.
async fn bind_session(
    base: &Request,
    owner_id: Option<&str>,
    workspace: Option<&Path>,
) -> Result<(Request, Plan)> {
    let mut req = base.clone();
    req.request_id = Uuid::new_v4().to_string();
    req.ticket = paths::secret()?;
    if let Some(id) = owner_id {
        req.argv.extend(["--for-session".into(), id.into()]);
    }
    if let Some(cwd) = workspace {
        req.cwd = cwd.to_owned();
    }
    let plan = launch(&req, Instant::now() + Duration::from_secs(5)).await?;
    Ok((req, plan))
}
async fn record_failure(req: &Request, errno: i32) {
    let failure = Failure {
        request_id: req.request_id.clone(),
        ticket: req.ticket.clone(),
        errno,
    };
    if let Ok(body) = serde_json::to_vec(&failure) {
        let _ = tokio::time::timeout(
            Duration::from_secs(2),
            socket::post("/v2/exec-failure", &body),
        )
        .await;
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    run().await.unwrap_or_else(|e| {
        eprintln!("ccp: {e}");
        ExitCode::FAILURE
    })
}
