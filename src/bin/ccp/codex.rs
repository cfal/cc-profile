use super::{
    NativeExec,
    child::{Signals, status, stop},
};
use ccpd::{
    invocation::native_id,
    protocol::{Plan, Request},
    socket,
    types::{Error, Result},
};
use serde::Deserialize;
use serde_json::json;
use std::{io, path::Path, process::ExitCode, time::Duration};
use tokio::{process::Command, time::timeout};

#[path = "codex/lazy.rs"]
pub(super) mod lazy;
#[path = "stdio.rs"]
mod stdio;

const SECOND: Duration = Duration::from_secs(1);
fn failed(msg: &'static str) -> Error {
    Error::unavailable("codex_app_server", msg)
}

fn child_command(binary: &Path) -> Command {
    let parent = std::process::id();
    let mut cmd = Command::new(binary);
    cmd.kill_on_drop(true);
    // A killed launcher must not leave a credentialed app-server running.
    unsafe {
        cmd.pre_exec(move || {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) == -1 {
                return Err(io::Error::last_os_error());
            }
            if libc::getppid() as u32 != parent {
                return Err(io::Error::from_raw_os_error(libc::EINTR));
            }
            Ok(())
        });
    }
    cmd
}
fn command(binary: &Path, argv: &[String], plan: &Plan) -> Command {
    let exec = NativeExec::new(binary, "codex", argv, Some(plan));
    let mut cmd = child_command(binary);
    unsafe {
        cmd.pre_exec(move || Err(exec.exec()));
    }
    cmd
}

// Codex merges mcp_servers into the selected home. A name that exists only
// on Default would have no transport, and any names unique to this profile
// would stay enabled. Rebuild just the disable list for isolated one-shots.
pub(super) async fn disabled_servers(
    binary: &Path,
    plan: &Plan,
    cwd: &Path,
    list_args: &[String],
) -> Result<String> {
    use std::{collections::BTreeSet, process::Stdio};
    use tokio::io::AsyncReadExt;

    #[derive(Deserialize)]
    struct Server {
        name: String,
    }
    let unavailable = || {
        Error::unavailable(
            "codex_mcp_list",
            "Could not verify the selected Codex account's MCP server list. No one-shot was started.",
        )
    };
    // Keep the prompt on stdin and all server details out of logs.
    const LIMIT: u64 = 4 * 1024 * 1024;
    let mut child = command(binary, list_args, plan)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|_| unavailable())?;
    let mut bytes = Vec::new();
    timeout(10 * SECOND, async {
        let mut stdout = child.stdout.take().ok_or_else(unavailable)?.take(LIMIT + 1);
        stdout
            .read_to_end(&mut bytes)
            .await
            .map_err(|_| unavailable())?;
        if bytes.len() as u64 > LIMIT || !child.wait().await.map_err(|_| unavailable())?.success() {
            return Err(unavailable());
        }
        Ok(())
    })
    .await
    .map_err(|_| unavailable())??;
    let servers: Vec<Server> = serde_json::from_slice(&bytes).map_err(|_| unavailable())?;
    let mut disabled = BTreeSet::new();
    for Server { name } in servers {
        if name.is_empty() || name.chars().any(char::is_control) {
            return Err(unavailable());
        }
        disabled.insert(serde_json::to_string(&name).map_err(|_| unavailable())?);
    }
    let items = disabled
        .into_iter()
        .map(|s| format!("{s}={{enabled=false}}"))
        .collect::<Vec<_>>();
    Ok(format!("mcp_servers={{{}}}", items.join(",")))
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Thread {
    id: String,
    session_id: String,
    ephemeral: bool,
    cwd: String,
    forked_from_id: Option<String>,
    parent_thread_id: Option<String>,
}
impl Thread {
    fn root(&self) -> bool {
        self.id == self.session_id
            && self.forked_from_id.is_none()
            && self.parent_thread_id.is_none()
            && native_id(&self.id).is_ok()
    }
}
async fn report(req: &Request, event: &str, thread: &Thread) -> Result<()> {
    let body = json!({"request_id":req.request_id,"ticket":req.ticket,"event":event,
        "source":"app-server","native_id":thread.id,"workspace":thread.cwd})
    .to_string();
    for _ in 0..2 {
        if let Ok(Ok((status, _))) = timeout(
            2 * SECOND,
            socket::post("/v2/observations", body.as_bytes()),
        )
        .await
        {
            if status.is_success() {
                return Ok(());
            }
            if status.is_client_error() {
                break;
            }
        }
    }
    Err(failed(
        "Could not record the Codex thread owner; managed resume is not guaranteed.",
    ))
}

pub(super) async fn run_stdio(binary: &Path, req: &Request, plan: &Plan) -> Result<ExitCode> {
    stdio::run(binary, req, plan, &mut Signals::new()?).await
}
