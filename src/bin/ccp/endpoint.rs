use super::{NativeExec, acp, debug_route, exec_error, invalid, request, validate_patch};
use ccpd::{
    invocation::{codex_external_endpoint, http_endpoint},
    protocol::{ENDPOINT_DECISION, ENDPOINT_HOME, EndpointRequest, Plan, Request},
    types::{Error, Result},
};
use std::{env, fs::OpenOptions, io, os::unix::fs::OpenOptionsExt, path::Path, process::ExitCode};
use tokio::time::Instant;

pub(super) fn selected(req: &Request) -> Result<bool> {
    if req.login_profile.is_some() {
        return Ok(false);
    }
    let (url, allowed): (_, &[&str]) = match req.tool.as_str() {
        "claude" => (
            "ANTHROPIC_BASE_URL",
            &["ANTHROPIC_AUTH_TOKEN", "ANTHROPIC_API_KEY"],
        ),
        "codex" => ("OPENAI_BASE_URL", &["OPENAI_API_KEY", "CODEX_API_KEY"]),
        "agy" => ("GOOGLE_GEMINI_BASE_URL", &["GEMINI_API_KEY"]),
        _ => return Ok(false),
    };
    if req.override_names.iter().any(|k| k == url) {
        if !env::var(url).is_ok_and(|v| http_endpoint(&v)) {
            return Err(Error::bad(
                "invalid_endpoint",
                format!("Set {url} to a valid HTTP or HTTPS URL."),
            ));
        }
    } else if req.tool != "codex" || !codex_external_endpoint(&req.argv) {
        return Ok(false);
    }
    if let Some(key) = req
        .override_names
        .iter()
        .find(|k| *k != url && !allowed.contains(&k.as_str()))
    {
        return Err(Error::bad(
            "identity_override",
            format!("Unset {key} before using a custom endpoint."),
        ));
    }
    Ok(true)
}

fn check_claude_settings(home: &Path) -> Result<()> {
    let unreadable = || {
        Error::bad(
            "invalid_settings",
            "Cannot verify ANTHROPIC_BASE_URL in the default Claude profile's settings.json. Check the file and its permissions.",
        )
    };
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(home.join("settings.json"))
    {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(_) => return Err(unreadable()),
    };
    if !file.metadata().is_ok_and(|m| m.is_file()) {
        return Err(unreadable());
    }
    let settings: serde_json::Value =
        serde_json::from_reader(io::BufReader::new(file)).map_err(|_| unreadable())?;
    let Some(value) = settings.pointer("/env/ANTHROPIC_BASE_URL") else {
        return Ok(());
    };
    let requested = env::var("ANTHROPIC_BASE_URL").map_err(|_| unreadable())?;
    if value.as_str() != Some(&requested) {
        return Err(Error::conflict(
            "endpoint_conflict",
            "The default Claude profile's settings.json defines a different ANTHROPIC_BASE_URL. Remove the conflicting setting or use the same endpoint.",
        ));
    }
    Ok(())
}

pub(super) async fn run(req: Request, deadline: Instant) -> Result<ExitCode> {
    let binary = req
        .binary
        .as_deref()
        .ok_or_else(|| Error::bad("binary", "Native executable not found on PATH."))?;
    let lookup = EndpointRequest {
        tool: req.tool.clone(),
        request_id: req.request_id.clone(),
        binary: binary.into(),
    };
    let mut plan: Plan = request(
        ENDPOINT_HOME,
        &serde_json::to_vec(&lookup).map_err(|_| invalid())?,
        deadline,
    )
    .await?;
    let home = validate_patch(&plan, &req)?;
    if plan.decision != ENDPOINT_DECISION
        || plan.config_id <= 0
        || !plan.argv.is_empty()
        || plan.env_set.len() != 1
        || !plan.env_unset.is_empty()
    {
        return Err(invalid());
    }
    debug_route(&plan, home);
    match req.tool.as_str() {
        "claude" => check_claude_settings(Path::new(home))?,
        "agy" => {
            let home = Path::new(home).to_owned();
            plan.argv.clone_from(&req.argv);
            // Keep AgY's isolated runtime and storage flags, with raw native ACP stdio.
            return acp::run(binary, &home, &req, &plan, None, None).await;
        }
        _ => {}
    }
    Ok(exec_error(
        NativeExec::new(binary, &req.tool, &req.argv, &plan).exec(),
    ))
}
