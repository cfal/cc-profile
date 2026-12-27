use crate::saved_files::{dir_at, open_home};
use crate::{
    paths,
    types::{Error, Result},
};
use rustix::fs::{AtFlags, FileType, statat};
use std::{
    ffi::OsString,
    fs, io,
    os::fd::OwnedFd,
    os::unix::fs::{DirBuilderExt, MetadataExt},
    path::{Path, PathBuf},
};
use tokio::process::Command;
pub mod acp;
pub mod discovery;

pub const APP_DIR: &str = "antigravity-cli";
// The global storage flags are undocumented. Recheck docs/antigravity.md
// against a candidate build before changing the admitted version.
pub const VERIFIED_VERSION: &str = "1.6.4";

pub fn require_version(version: &str) -> Result<()> {
    if version != VERIFIED_VERSION {
        return Err(Error::conflict(
            "unsupported_build",
            format!(
                "CCP requires Antigravity CLI {VERIFIED_VERSION} exactly. Its undocumented storage flags must be rechecked before upgrading. Check Settings → Binary versions."
            ),
        ));
    }
    Ok(())
}

pub const GEMINI_POOL: &str = "Gemini Models";
pub const THIRD_PARTY_POOL: &str = "Claude and GPT models";
pub const ARGON_POOL: &str = "Gemini 4 Argon";

pub fn model_pool(model: &str) -> Option<&'static str> {
    let model = model.to_ascii_lowercase();
    if model == "gemini-4-argon" || model.starts_with("gemini-4-argon-") {
        Some(ARGON_POOL)
    } else if model.starts_with("gemini-") {
        Some(GEMINI_POOL)
    } else if model.starts_with("claude-") || model.starts_with("gpt-") {
        Some(THIRD_PARTY_POOL)
    } else {
        None
    }
}
pub const STATUS: &[&str] = &["profile-status"];
pub const PROFILE_USAGE: &[&str] = &["profile-usage"];
pub const OVERRIDES: &[&str] = &[
    "GEMINI_API_KEY",
    "GOOGLE_API_KEY",
    "GOOGLE_APPLICATION_CREDENTIALS",
    "GOOGLE_GEMINI_BASE_URL",
    "AGY_ADC_AUTH",
    "GOOGLE_CLOUD_PROJECT",
    "GOOGLE_CLOUD_QUOTA_PROJECT",
    "GOOGLE_GENAI_USE_VERTEXAI",
    "CLOUDSDK_CONFIG",
    "ANTIGRAVITY_CREDENTIAL_SCOPE",
];

pub fn usage_args(json: bool) -> Vec<String> {
    let mut args = Vec::new();
    if json {
        args.extend(["--output-format", "json"]);
    }
    args.extend([
        "--settings",
        r#"{"disableSlashCommands":false}"#,
        "-p",
        "/usage",
    ]);
    args.into_iter().map(String::from).collect()
}

pub fn session_id(id: &str) -> Result<&str> {
    if id.is_empty() || id.len() > 512 || id.trim() != id || id.chars().any(char::is_control) {
        return Err(Error::bad(
            "bad_acp_id",
            "Expected an exact ACP session ID (up to 512 bytes).",
        ));
    }
    Ok(id)
}

fn conversation_dir(home: &OwnedFd) -> io::Result<OwnedFd> {
    let gemini = dir_at(home, ".gemini")?;
    let app = dir_at(&gemini, APP_DIR)?;
    dir_at(&app, "conversations")
}
fn saved_in(dir: &OwnedFd, id: uuid::Uuid) -> io::Result<bool> {
    let mut found = false;
    for ext in ["db", "pb"] {
        match statat(dir, format!("{id}.{ext}"), AtFlags::SYMLINK_NOFOLLOW) {
            Ok(m)
                if FileType::from_raw_mode(m.st_mode) == FileType::RegularFile
                    && m.st_uid == paths::uid()
                    && m.st_nlink == 1 =>
            {
                found |= m.st_size > 0;
            }
            Err(rustix::io::Errno::NOENT) => {}
            _ => return Err(io::ErrorKind::InvalidData.into()),
        }
    }
    Ok(found)
}
/// Exact resumes recheck both native suffixes without opening either file.
pub fn has_conversation(home: &Path, id: uuid::Uuid) -> Result<bool> {
    match open_home(home)
        .and_then(|home| conversation_dir(&home))
        .and_then(|dir| saved_in(&dir, id))
    {
        Ok(found) => Ok(found),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(_) => Err(Error::bad(
            "unsafe_conversation",
            "Cannot verify the native conversation path.",
        )),
    }
}

pub fn has_login(home: &Path) -> Result<bool> {
    Ok(login_stamp(home)?.is_some())
}

#[derive(PartialEq, Eq, serde::Serialize)]
pub struct LoginStamp(u64, u64, u64, i64, i64);

pub fn login_stamp(home: &Path) -> Result<Option<LoginStamp>> {
    let unsafe_home = || {
        Error::bad(
            "unsafe_agy_home",
            "Antigravity requires a private, user-owned profile home and token file without symlinks.",
        )
    };
    for dir in [
        home.to_owned(),
        home.join(".config"),
        home.join(".gemini"),
        home.join(".gemini/config"),
        home.join(".gemini").join(APP_DIR),
    ] {
        match fs::symlink_metadata(&dir) {
            Ok(m)
                if m.is_dir()
                    && m.uid() == paths::uid()
                    && m.mode() & 0o077 == 0
                    && dir.canonicalize()? == dir => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && dir != home => continue,
            _ => return Err(unsafe_home()),
        }
    }
    match fs::symlink_metadata(
        home.join(".gemini")
            .join(APP_DIR)
            .join("antigravity-oauth-token"),
    ) {
        Ok(m)
            if m.is_file()
                && m.nlink() == 1
                && m.uid() == paths::uid()
                && m.mode() & 0o077 == 0 =>
        {
            Ok((m.len() != 0)
                .then(|| LoginStamp(m.dev(), m.ino(), m.len(), m.ctime(), m.ctime_nsec())))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        _ => Err(unsafe_home()),
    }
}

// Find the end of native options without mistaking an operand for a flag.
// Custom endpoints allow native options outside the managed chat grammar.
fn storage_option_boundary(args: &[String]) -> Result<usize> {
    let mut it = args.iter().map(String::as_str);
    while let Some(arg) = it.next() {
        if arg == "--" {
            return Ok(args.len() - it.len() - 1);
        }
        if !arg.starts_with('-') {
            continue;
        }
        let (key, inline) = arg.split_once('=').map_or((arg, false), |(k, _)| (k, true));
        match key.trim_start_matches('-') {
            "gemini-dir" | "gemini_dir" | "app-data-dir" | "app_data_dir" | "cli_dir_name" => {
                return Err(Error::bad(
                    "storage_override",
                    "Remove the AgY storage options. CCP supplies the profile directory.",
                ));
            }
            "add-dir"
            | "agent"
            | "model"
            | "mode"
            | "effort"
            | "settings"
            | "json-schema"
            | "log-file"
            | "input-format"
            | "output-format"
            | "print-timeout"
            | "conversation"
            | "resume"
            | "r"
            | "i"
            | "prompt-interactive"
            | "project"
            | "hub-port"
            | "cli_log_file"
            | "cloud_code_endpoint"
            | "ide-mcp-port"
            | "ide_mcp_port"
            | "override_user_agent_name"
                if !inline =>
            {
                it.next();
            }
            _ => {}
        }
    }
    Ok(args.len())
}

#[test]
fn storage_options_are_checked_only_in_option_positions() {
    let boundary = |args: &[&str]| {
        storage_option_boundary(&args.iter().map(|s| s.to_string()).collect::<Vec<_>>())
    };
    assert!(boundary(&["acp", "--gemini-dir", "/wrong"]).is_err());
    assert!(boundary(&["-app_data_dir=other"]).is_err());
    assert_eq!(boundary(&["acp", "--agent", "--", "--"]).unwrap(), 3);
    assert_eq!(boundary(&["-i", "--gemini_dir=prompt"]).unwrap(), 2);
    assert_eq!(boundary(&["-p", "--", "--app-data-dir"]).unwrap(), 1);
}

/// Each native child needs a bus-less runtime, not just a distinct Gemini root.
pub struct Runtime(PathBuf);
impl Runtime {
    pub fn new() -> Result<Self> {
        let base = paths::scratch_dir()?;
        paths::private_dir(&base)?;
        let path = base.join(format!("agy-{}", uuid::Uuid::new_v4().simple()));
        fs::DirBuilder::new().mode(0o700).create(&path)?;
        Ok(Self(path))
    }
    pub async fn configure(
        &self,
        cmd: &mut Command,
        profile: &Path,
        args: &[String],
    ) -> Result<()> {
        // Recheck at launch even with an older daemon or a stable wrapper
        // whose underlying CLI changed after admission.
        let bin = Path::new(cmd.as_std().get_program());
        crate::native::verify_agy(bin, &self.0).await?;
        for key in [
            "DBUS_SESSION_BUS_ADDRESS",
            "DBUS_STARTER_ADDRESS",
            "DBUS_STARTER_BUS_TYPE",
            "XDG_DATA_HOME",
            "XDG_STATE_HOME",
            "XDG_CACHE_HOME",
            "AGY_CLI_VERSION_OVERRIDE",
            "ANTIGRAVITY_GEMINI_DIR",
            "ANTIGRAVITY_APP_DATA_DIR",
            "ANTIGRAVITY_CONFIG_REL_DIR",
            "CCP_LAUNCH_ID",
            "CCP_OBSERVE_TICKET",
        ] {
            cmd.env_remove(key);
        }
        // The validated plan and clean_command carry the profile in HOME.
        // Native tools should see the spawning process's home, even if unset.
        match std::env::var_os("HOME") {
            Some(home) => cmd.env("HOME", home),
            None => cmd.env_remove("HOME"),
        };
        cmd.env("XDG_RUNTIME_DIR", &self.0)
            .env("AGY_CLI_DISABLE_AUTO_UPDATE", "true")
            .env("AGY_ACP_FORCE_FILE_STORAGE", "1")
            .env("AGY_CLI_FORCE_FILE_TOKEN_STORAGE", "1");
        let end = storage_option_boundary(args)?;
        let gemini = profile.join(".gemini");
        if args.first().is_some_and(|s| s == "acp") {
            // Keep the appended storage options on the option side of a native delimiter.
            cmd.args(&args[..end])
                .arg("--gemini-dir")
                .arg(gemini)
                .arg("--app-data-dir")
                .arg(APP_DIR)
                .args(&args[end..]);
        } else {
            // AgY 1.6.4 accepts these undocumented global flags only with
            // underscores. They must precede subcommands such as models.
            let mut root = OsString::from("--gemini_dir=");
            root.push(gemini);
            cmd.arg(root)
                .arg(format!("--app_data_dir={APP_DIR}"))
                .args(args);
        }
        let parent = std::process::id();
        unsafe {
            cmd.pre_exec(move || {
                libc::umask(0o077);
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::getppid() as u32 != parent {
                    return Err(std::io::Error::from_raw_os_error(libc::EINTR));
                }
                Ok(())
            });
        }
        cmd.kill_on_drop(true);
        Ok(())
    }
}
impl Drop for Runtime {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
