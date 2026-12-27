use super::{child_command, command, failed, report, status, stdio};
use crate::{
    bind_session,
    child::{self, Incoming, Signals},
    debug_route, record_failure, request, validate, validate_patch,
};
use ccpd::{
    invocation::{codex_stdio_command, native_id},
    paths,
    protocol::{
        CODEX_BROWSE, CODEX_BROWSE_MAX_PROFILES, CODEX_BROWSE_MAX_THREADS, CODEX_CHECK,
        CODEX_LISTED, CODEX_OWNER, CodexListed, Plan, Request,
    },
    types::{Error, Result},
};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    env,
    ffi::{OsStr, OsString},
    fs,
    os::unix::fs::DirBuilderExt,
    path::{Path, PathBuf},
    process::{ExitCode, Stdio},
    time::Duration,
};
use tokio::{io::Stdout, sync::Mutex, time::Instant};
use uuid::Uuid;

#[path = "browse.rs"]
mod browse;
#[path = "frames.rs"]
mod frames;
#[path = "pending.rs"]
mod pending;
#[path = "wire.rs"]
mod wire;
use wire::{Server, bad, bytes, error, value, write};

fn deadline() -> Instant {
    Instant::now() + Duration::from_secs(5)
}
fn reject(msg: &'static str) -> Error {
    Error::bad("codex_routing", msg)
}
type Out = Mutex<Stdout>;
async fn send(out: &Out, v: &Value) -> Result<()> {
    write(&mut *out.lock().await, &bytes(v)?).await
}

const NEUTRAL_UNSET: [&str; 10] = [
    "CCP_LAUNCH_ID",
    "CCP_OBSERVE_TICKET",
    "DBUS_SESSION_BUS_ADDRESS",
    "XDG_CONFIG_HOME",
    "XDG_STATE_HOME",
    "XDG_CACHE_HOME",
    "XDG_DATA_HOME",
    "XDG_RUNTIME_DIR",
    "NO_PROXY",
    "no_proxy",
];
const NEUTRAL_PROXIES: [&str; 6] = [
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "ALL_PROXY",
    "http_proxy",
    "https_proxy",
    "all_proxy",
];
const NEUTRAL_PROXY_URL: &str = "http://127.0.0.1:1";

fn neutral_env(
    inherited: impl IntoIterator<Item = (OsString, OsString)>,
    scratch: &Path,
) -> BTreeMap<OsString, OsString> {
    let mut env: BTreeMap<_, _> = inherited.into_iter().collect();
    for key in NEUTRAL_UNSET {
        env.remove(OsStr::new(key));
    }
    for key in ["HOME", "CODEX_HOME"] {
        env.insert(OsString::from(key), scratch.as_os_str().to_os_string());
    }
    for key in NEUTRAL_PROXIES {
        env.insert(OsString::from(key), OsString::from(NEUTRAL_PROXY_URL));
    }
    env
}

fn mismatch_keys(expected: Option<&Value>, actual: Option<&Value>) -> Vec<String> {
    match (
        expected.and_then(Value::as_object),
        actual.and_then(Value::as_object),
    ) {
        (Some(a), Some(b)) => {
            let mut keys = a
                .keys()
                .chain(b.keys())
                .filter(|k| a.get(*k) != b.get(*k))
                .cloned()
                .collect::<Vec<_>>();
            keys.sort_unstable();
            keys.dedup();
            keys
        }
        _ => vec!["<result>".into()],
    }
}

struct Scratch(PathBuf);
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
async fn neutral_server(req: &Request, argv: &[String]) -> Result<(Scratch, Server)> {
    let base = paths::scratch_dir()?;
    paths::private_dir(&base)?;
    let path = base.join(format!("codex-init-{}", Uuid::new_v4()));
    fs::DirBuilder::new().mode(0o700).create(&path)?;
    let scratch = Scratch(path);
    let binary = req.binary.as_ref().ok_or_else(bad)?;
    request::<()>(CODEX_CHECK, &bytes(&json!(binary))?, deadline()).await?;
    let mut cmd = child_command(binary);
    cmd.args(argv)
        .current_dir(&scratch.0)
        .env_clear()
        .envs(neutral_env(env::vars_os(), &scratch.0))
        .stderr(Stdio::null());
    Ok((scratch, Server::spawn(cmd)?))
}

async fn neutral(req: &Request, argv: &[String], init: &Value) -> Result<Value> {
    let (scratch, mut server) = neutral_server(req, argv).await?;
    let reply = server.handshake(init, &scratch.0).await;
    let _ = server.child.kill().await;
    let mut reply = reply?;
    if let Some(result) = reply.get_mut("result") {
        let public_home = paths::scratch_dir()?.join("codex-router-home");
        paths::private_dir(&public_home)?;
        result["codexHome"] = json!(public_home);
    }
    Ok(reply)
}

// Only the launcher knows the caller's native home. A directly created or
// legacy thread there is outside the daemon's registry. Never route to it.
async fn missing_thread(denial: &Error, id: &str) -> bool {
    if denial.1 != "unknown_session" {
        return false;
    }
    let Ok(id) = Uuid::parse_str(id) else {
        return false;
    };
    tokio::task::spawn_blocking(move || {
        let home = env::var_os("CODEX_HOME")
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .or_else(|| env::home_dir().map(|dir| dir.join(".codex")));
        home.and_then(|p| std::path::absolute(p).ok())
            .is_some_and(|p| ccpd::session_search::codex_home_missing(&p, id))
    })
    .await
    .unwrap_or(false)
}

fn pinned(base: &Request, id: &str) -> Request {
    let mut req = base.clone();
    req.argv.extend(["--for-session".into(), id.into()]);
    req
}
fn source(call: &mut Value) -> Result<Option<String>> {
    let method = call["method"].as_str().unwrap_or("");
    if !matches!(
        method,
        "thread/resume"
            | "thread/fork"
            | "thread/read"
            | "thread/turns/list"
            | "thread/items/list"
            | "thread/turns/items/list"
    ) {
        return Ok(None);
    }
    let params = call["params"].as_object_mut().ok_or_else(bad)?;
    let id = native_id(params.get("threadId").and_then(Value::as_str).unwrap_or(""))?;
    if params.get("history").is_some_and(|v| !v.is_null()) {
        return Err(reject(
            "Managed Codex restore requires a thread ID, not inline history.",
        ));
    }
    // In native Codex a path takes precedence over the ID. A client-supplied
    // path must never turn a sticky admission into a read from a different home.
    params.remove("path");
    params.insert("threadId".into(), Value::String(id.clone()));
    Ok(Some(id))
}

struct Connection {
    base: Request,
    argv: Vec<String>,
    init: Value,
    ready: Option<Value>,
    hello: Value,
}
impl Connection {
    async fn confirm_page(&self, req: &Request, owner: i64, reply: &Value) -> Result<()> {
        let rows = reply["result"]["data"]
            .as_array()
            .filter(|a| a.len() <= CODEX_BROWSE_MAX_THREADS)
            .ok_or_else(bad)?;
        let threads = rows
            .iter()
            .map(|r| {
                Ok((
                    owner,
                    r["id"].as_str().ok_or_else(bad)?.into(),
                    r["cwd"].as_str().ok_or_else(bad)?.into(),
                ))
            })
            .collect::<Result<Vec<_>>>()?;
        let body = CodexListed {
            bound: Some((req.request_id.clone(), req.ticket.clone())),
            binary: req.binary.clone().ok_or_else(bad)?,
            profiles: Vec::new(),
            threads,
        };
        let count: usize = request(
            CODEX_LISTED,
            &serde_json::to_vec(&body).map_err(|_| bad())?,
            deadline(),
        )
        .await?;
        if count != rows.len() {
            return Err(bad());
        }
        Ok(())
    }
    async fn connected(&self, plan: &Plan) -> Result<Server> {
        let bin = self.base.binary.as_ref().ok_or_else(bad)?;
        let home = Path::new(plan.env_set.get("CODEX_HOME").ok_or_else(bad)?);
        let mut server = Server::spawn(command(bin, &self.argv, plan))?;
        self.replay(&mut server, home).await?;
        Ok(server)
    }
    async fn replay(&self, server: &mut Server, home: &Path) -> Result<()> {
        let mut reply = server.handshake(&self.init, home).await?;
        if let Some(result) = reply.get_mut("result") {
            result["codexHome"] = self.hello["result"]["codexHome"].clone();
        }
        if reply.get("result") != self.hello.get("result") {
            if env::var_os("CC_PROFILE_DEBUG").as_deref() == Some("1".as_ref()) {
                let keys = mismatch_keys(self.hello.get("result"), reply.get("result"));
                eprintln!(
                    "ccp: codex handshake replay mismatch on keys: {}",
                    keys.join(", ")
                );
            }
            return Err(failed(
                "The selected Codex server could not replay the client handshake.",
            ));
        }
        if let Some(ready) = &self.ready {
            write(&mut server.input, &bytes(ready)?).await?;
        }
        Ok(())
    }
    // Ask the installed CLI for its per-method error. A disposable process
    // must never appear to have opened or created a usable thread.
    async fn missing_reply(&self, call: &Value) -> Result<Value> {
        let (scratch, mut server) = neutral_server(&self.base, &self.argv).await?;
        let reply = async {
            self.replay(&mut server, &scratch.0).await?;
            server.exchange(call).await
        }
        .await;
        let _ = server.child.kill().await;
        let reply = reply?;
        if !reply["error"]["code"].is_i64() || !reply["error"]["message"].is_string() {
            return Err(bad());
        }
        Ok(reply)
    }
    async fn plans(&self, all: bool) -> Result<Vec<(Plan, i64)>> {
        let plans: Vec<(Plan, i64)> =
            request(CODEX_BROWSE, &bytes(&json!([self.base, all]))?, deadline()).await?;
        if plans.len() > CODEX_BROWSE_MAX_PROFILES || (!all && plans.len() != 1) {
            return Err(bad());
        }
        for (plan, revision) in &plans {
            validate_patch(plan, &self.base)?;
            if plan.config_id <= 0
                || *revision <= 0
                || plan.decision != "browse"
                || plan.argv != self.base.argv
            {
                return Err(bad());
            }
        }
        Ok(plans)
    }
    async fn utility(&self, call: &Value) -> Result<Value> {
        let plans = self.plans(false).await?;
        let reply = self.connected(&plans[0].0).await?.exchange(call).await?;
        if self.plans(false).await? != plans {
            return Err(reject(
                "The default Codex profile changed. Retry the request.",
            ));
        }
        Ok(reply)
    }
    async fn owner(&self, id: &str) -> Result<i64> {
        request(
            CODEX_OWNER,
            &serde_json::to_vec(&pinned(&self.base, id)).map_err(|_| bad())?,
            deadline(),
        )
        .await
    }
    async fn bind(&self, call: &Value, id: Option<&str>) -> Result<(Request, Plan, Server)> {
        let cwd = if let Some(cwd) = call["params"].get("cwd").filter(|v| !v.is_null()) {
            let cwd = cwd
                .as_str()
                .filter(|p| paths::workspace(p))
                .ok_or_else(bad)?;
            Some(Path::new(cwd))
        } else {
            None
        };
        let (req, plan) = bind_session(&self.base, id, cwd).await?;
        let (home, managed) = validate(&plan, &req)?;
        if managed.is_none() {
            return Err(bad());
        }
        debug_route(&plan, home);
        match self.connected(&plan).await {
            Ok(server) => Ok((req, plan, server)),
            Err(e) => {
                record_failure(&req, libc::EIO).await;
                Err(e)
            }
        }
    }
    async fn bound(
        &self,
        mut rx: Incoming,
        out: &Out,
        bound: Bound,
        sig: &mut Signals,
    ) -> Result<ExitCode> {
        let Bound {
            first,
            req,
            plan,
            server,
        } = bound;
        let Server {
            mut child,
            mut input,
            mut output,
        } = server;
        let pending = std::cell::RefCell::new(pending::Requests::default());
        // Ephemeral threads have no durable owner. They can be read only on
        // the connection on which native Codex actually started them.
        let ephemeral = std::cell::RefCell::new(std::collections::HashSet::new());
        let reader = async {
            while let Some(line) = frames::bound_output(&mut output, out, &pending).await? {
                let msg: pending::Envelope = serde_json::from_slice(&line).map_err(|_| bad())?;
                if msg.method.as_deref() == Some("thread/closed")
                    && msg.id.is_null()
                    && let Some(id) = value(&line)?["params"]["threadId"].as_str()
                {
                    ephemeral.borrow_mut().remove(id);
                }
                let kind = if msg.method.is_none() {
                    pending.borrow_mut().remove(&msg.id)
                } else {
                    None
                };
                match kind {
                    Some(pending::Kind::List) => {
                        let reply = value(&line)?;
                        if reply.get("error").is_some() == reply.get("result").is_some() {
                            return Err(bad());
                        }
                        if reply.get("error").is_none()
                            && let Err(e) = self.confirm_page(&req, plan.config_id, &reply).await
                        {
                            send(out, &error(&msg.id, &e.2)).await?;
                            continue;
                        }
                    }
                    Some(pending::Kind::Claim { source, .. }) => {
                        if let Some((event, thread)) = stdio::started_claim(&line, source) {
                            if thread.ephemeral {
                                if ephemeral.borrow().len() >= pending::CAP {
                                    send(out, &error(&msg.id, pending::EPHEMERAL_FULL)).await?;
                                    continue;
                                }
                                ephemeral.borrow_mut().insert(thread.id);
                            } else if report(&req, event, &thread).await.is_err() {
                                send(out, &error(&msg.id, "Native Codex created a thread but CCP could not confirm its owner. Do not automatically retry.")).await?;
                                continue;
                            }
                        }
                    }
                    _ => {}
                }
                write(&mut *out.lock().await, &line).await?;
            }
            Ok::<_, Error>(())
        };
        let writer = async {
            pending.borrow_mut().admit(&value(&first)?, 0)?;
            write(&mut input, &first).await?;
            while let Some(mut line) = frames::client(&mut rx, out).await? {
                let mut call = value(&line)?;
                if matches!(
                    call["method"].as_str(),
                    Some("thread/start" | "thread/fork" | "thread/resume")
                ) {
                    let check = json!({"request_id":req.request_id,"ticket":req.ticket,"event":"admit_new",
                        "source":"app-server","native_id":""});
                    if request::<Value>("/v2/observations", &bytes(&check)?, deadline())
                        .await
                        .is_err()
                    {
                        send(out,&error(pending::error_id(&call),"This Codex profile changed or is unavailable. Open a new connection.")).await?;
                        continue;
                    }
                }
                let source_id = match source(&mut call) {
                    Ok(id) => id,
                    Err(e) => {
                        send(out, &error(pending::error_id(&call), &e.2)).await?;
                        continue;
                    }
                };
                if let Some(id) = source_id {
                    let local = ephemeral.borrow().contains(&id);
                    let local_read = local
                        && !matches!(
                            call["method"].as_str(),
                            Some("thread/resume" | "thread/fork")
                        );
                    if !local_read {
                        let forward = match self.owner(&id).await {
                            Ok(owner) => owner == plan.config_id,
                            Err(e) => {
                                !local
                                    && pending::valid_id(&call["id"])
                                    && missing_thread(&e, &id).await
                            }
                        };
                        if !forward {
                            let msg = "Thread is not available on this connection. Open a new connection for its owner.";
                            send(out, &error(pending::error_id(&call), msg)).await?;
                            continue;
                        }
                    }
                    // source() stripped path selectors; forward the validated ID, not the original bytes.
                    line = bytes(&call)?;
                }
                let admission = pending.borrow_mut().admit(&call, ephemeral.borrow().len());
                if let Err(e) = admission {
                    send(out, &error(pending::error_id(&call), &e.2)).await?;
                    continue;
                }
                write(&mut input, &line).await?;
            }
            drop(input);
            Ok::<_, Error>(())
        };
        let pump = async {
            tokio::pin!(reader, writer);
            tokio::select! {
                r = &mut reader => r,
                w = &mut writer => { w?; reader.await }
            }
        };
        tokio::select! {
            r = pump => r?,
            s = sig.recv() => {
                child::stop(&mut child,s).await;
                return Ok(ExitCode::from((128+s) as u8));
            }
        }
        tokio::select! {
            r=child.wait()=>Ok(status(r?)),
            s=sig.recv()=>{child::stop(&mut child,s).await; Ok(ExitCode::from((128+s) as u8))}
        }
    }
}

pub(crate) async fn run(req: Request) -> Result<ExitCode> {
    let mut sig = Signals::new()?;
    let out = Mutex::new(tokio::io::stdout());
    let result = tokio::select! {
        s=sig.recv()=>return Ok(ExitCode::from((128+s) as u8)),
        result=route(req,&out)=>result?,
    };
    match result {
        Some((conn, rx, bound)) => conn.bound(rx, &out, bound, &mut sig).await,
        None => Ok(ExitCode::SUCCESS),
    }
}
struct Bound {
    first: Vec<u8>,
    req: Request,
    plan: Plan,
    server: Server,
}
async fn route(req: Request, out: &Out) -> Result<Option<(Connection, Incoming, Bound)>> {
    let bin = req
        .binary
        .as_ref()
        .ok_or_else(ccpd::native::unsupported_build)?;
    request::<()>(CODEX_CHECK, &bytes(&json!(bin))?, deadline()).await?;
    let (_, argv) = codex_stdio_command(&req.argv)?;
    let mut rx = child::incoming("codex-stdin", wire::LIMIT)?;
    let mut conn: Option<Connection> = None;
    let mut browse = browse::Browse::default();
    while let Some(line) = frames::client(&mut rx, out).await? {
        let mut call = value(&line)?;
        let id = call["id"].clone();
        let method = call["method"].as_str().ok_or_else(bad)?;
        if id.is_null() {
            if method == "initialized"
                && let Some(c) = &mut conn
                && c.ready.is_none()
            {
                c.ready = Some(call);
            }
            continue;
        }
        if !pending::valid_id(&id) {
            return Err(bad());
        }
        if method == "initialize" && conn.is_none() {
            let reply = match neutral(&req, &argv, &call).await {
                Ok(reply) => reply,
                Err(e) => {
                    send(out, &error(&id, &e.2)).await?;
                    return Err(e);
                }
            };
            send(out, &reply).await?;
            if reply.get("result").is_some() {
                conn = Some(Connection {
                    base: req.clone(),
                    argv: argv.clone(),
                    init: call,
                    ready: None,
                    hello: reply,
                });
            }
            continue;
        }
        let Some(c) = conn.as_ref() else {
            send(out, &error(&id, "Initialize Codex first.")).await?;
            continue;
        };
        let is_new = method == "thread/start";
        if method == "thread/loaded/list" {
            let reply = if call["params"]["cursor"].is_null() {
                json!({"id":id,"result":{"data":[],"nextCursor":null}})
            } else {
                error(
                    &id,
                    "This unbound connection has no loaded threads or cursor.",
                )
            };
            send(out, &reply).await?;
            continue;
        }
        if method == "thread/list" {
            let reply = match browse.list(c, &call).await {
                Ok(result) => json!({"id": id, "result": result}),
                Err(e) => error(&id, &e.2),
            };
            send(out, &reply).await?;
            continue;
        }
        if matches!(
            method,
            "model/list"
                | "skills/list"
                | "account/read"
                | "account/rateLimits/read"
                | "config/read"
        ) {
            let reply = match c.utility(&call).await {
                Ok(v) => v,
                Err(e) => error(&id, &e.2),
            };
            send(out, &reply).await?;
            continue;
        }
        let sid = match source(&mut call) {
            Ok(s) if s.is_some() || is_new => s,
            Err(e) => {
                send(out, &error(&id, &e.2)).await?;
                continue;
            }
            _ => {
                send(
                    out,
                    &error(&id, "Start or select a Codex thread before this operation."),
                )
                .await?;
                continue;
            }
        };
        match c.bind(&call, sid.as_deref()).await {
            Ok((req, plan, server)) => {
                return Ok(Some((
                    conn.take().unwrap(),
                    rx,
                    Bound {
                        first: bytes(&call)?,
                        req,
                        plan,
                        server,
                    },
                )));
            }
            Err(e) => {
                // source() has already stripped path and rejected inline history.
                // If the private exchange fails, preserve the original refusal.
                let reply = if let Some(uid) = &sid
                    && missing_thread(&e, uid).await
                    && let Ok(reply) = c.missing_reply(&call).await
                {
                    reply
                } else {
                    error(&id, &e.2)
                };
                send(out, &reply).await?;
            }
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn neutral_env_preserves_caller_vars_and_isolates_home_and_proxies() {
        let inherited = [
            ("PATH", "/usr/bin:/bin"),
            ("TERM", "xterm-256color"),
            ("TERM_PROGRAM", "vscode"),
            ("TERM_PROGRAM_VERSION", "1.99.0"),
            ("KITTY_WINDOW_ID", "42"),
            ("CODEX_INTERNAL_ORIGINATOR_OVERRIDE", "garcon"),
            ("HOME", "/home/caller"),
            ("CODEX_HOME", "/home/caller/.codex"),
            ("HTTP_PROXY", "http://caller-proxy.invalid:3128"),
            ("HTTPS_PROXY", "http://caller-proxy.invalid:3128"),
            ("ALL_PROXY", "socks5://caller-proxy.invalid:1080"),
            ("http_proxy", "http://caller-proxy.invalid:3128"),
            ("https_proxy", "http://caller-proxy.invalid:3128"),
            ("all_proxy", "socks5://caller-proxy.invalid:1080"),
            ("NO_PROXY", "*"),
            ("no_proxy", "*"),
            ("CCP_LAUNCH_ID", "launch-1"),
            ("CCP_OBSERVE_TICKET", "ticket-1"),
            ("DBUS_SESSION_BUS_ADDRESS", "unix:path=/tmp/dbus"),
            ("XDG_CONFIG_HOME", "/tmp/xdg-config"),
            ("XDG_STATE_HOME", "/tmp/xdg-state"),
            ("XDG_CACHE_HOME", "/tmp/xdg-cache"),
            ("XDG_DATA_HOME", "/tmp/xdg-data"),
            ("XDG_RUNTIME_DIR", "/tmp/xdg-runtime"),
        ]
        .into_iter()
        .map(|(k, v)| (OsString::from(k), OsString::from(v)));

        let scratch = Path::new("/tmp/codex-init-test");
        let patched = neutral_env(inherited, scratch);
        let get = |k: &str| patched.get(OsStr::new(k)).and_then(|v| v.to_str());

        for (k, expected) in [
            ("PATH", "/usr/bin:/bin"),
            ("TERM", "xterm-256color"),
            ("TERM_PROGRAM", "vscode"),
            ("TERM_PROGRAM_VERSION", "1.99.0"),
            ("KITTY_WINDOW_ID", "42"),
            ("CODEX_INTERNAL_ORIGINATOR_OVERRIDE", "garcon"),
            ("HOME", "/tmp/codex-init-test"),
            ("CODEX_HOME", "/tmp/codex-init-test"),
        ] {
            assert_eq!(get(k), Some(expected), "{k}");
        }
        for key in NEUTRAL_PROXIES {
            assert_eq!(get(key), Some(NEUTRAL_PROXY_URL), "{key}");
        }
        for key in NEUTRAL_UNSET {
            assert!(!patched.contains_key(OsStr::new(key)), "{key}");
        }
    }

    #[test]
    fn mismatch_keys_reports_sorted_differing_keys() {
        let a = json!({"userAgent": "garcon/0.177.4", "platformOs": "linux", "removed": 1});
        let b =
            json!({"userAgent": "other/0.177.4", "platformOs": "linux", "changedProtocol": true});
        assert_eq!(
            mismatch_keys(Some(&a), Some(&b)),
            vec!["changedProtocol", "removed", "userAgent"]
        );
        assert_eq!(mismatch_keys(None, Some(&b)), vec!["<result>"]);
        assert_eq!(
            mismatch_keys(Some(&json!(true)), Some(&b)),
            vec!["<result>"]
        );
    }
}
