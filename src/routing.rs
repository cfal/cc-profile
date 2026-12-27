use crate::{
    invocation::{Intent, Invocation, classify, exact_id_required, native_id},
    native::{Build, env_patch, profile_home_env, validate_binary},
    protocol::{
        CODEX_BROWSE_MAX_PROFILES, DEFAULT_ACCOUNT_DECISION, ENDPOINT_DECISION, EndpointRequest,
        Plan, RoutingMode, VERSION, profile_login_args,
    },
    quota::{Allowance, WindowExpiry, cached_allowance},
    session_search::{self, Outcome},
    store::{Config, Store, config, configs, routing_mode, session_binding},
    types::{Error, Result, now, tool},
};
use rusqlite::{Connection, OptionalExtension, params};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use uuid::Uuid;

pub use crate::protocol::{Failure, Request};
fn digest(v: impl AsRef<[u8]>) -> Vec<u8> {
    Sha256::digest(v.as_ref()).to_vec()
}
fn check_req(r: &Request) -> Result<()> {
    tool(&r.tool)?;
    if let Some(id) = r.login_profile
        && (id <= 0
            || !(r.tool == "agy" && r.argv == crate::agy::PROFILE_USAGE)
                && ![false, true].into_iter().any(|status| {
                    profile_login_args(&r.tool, status)
                        .is_some_and(|args| r.argv.as_slice() == args)
                }))
    {
        return Err(Error::bad(
            "bad_request",
            "Unsupported profile setup command.",
        ));
    }
    if Uuid::parse_str(&r.request_id).is_err()
        || r.ticket.len() != 64
        || !r.ticket.bytes().all(|b| b.is_ascii_hexdigit())
        || !r.cwd.is_absolute()
        || r.cwd.to_str().is_none_or(|s| s.contains('\0'))
        || r.argv.len() > 4096
        || r.argv.iter().any(|s| s.contains('\0'))
        || r.override_names.len() > 64
        || r.override_names.iter().any(|s| {
            s.is_empty()
                || s.len() > 80
                || !s
                    .bytes()
                    .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
        })
    {
        return Err(Error::bad("bad_request", "Invalid launch envelope."));
    }
    Ok(())
}
fn denial(code: &str, c: Option<&Config>, id: Option<&str>) -> Error {
    match code {
        "session_id_in_use" => Error::conflict(
            "session_id_in_use",
            "Claude session ID is already assigned. Resume the existing session or start with a new ID.",
        ),
        "unknown_session" => Error::missing(
            "unknown_session",
            "No managed mapping for this session ID. See Sessions; ccp never guesses its owner.",
        ),
        "session_search_unavailable" => Error::unavailable(
            "session_search_unavailable",
            "Cannot read a registered profile while looking for the session. Check its directory and permissions.",
        ),
        "session_search_changed" => Error::unavailable(
            "session_search_changed",
            "The registered profiles changed during session lookup. Retry the resume.",
        ),
        "session_search_limit" => Error::unavailable(
            "session_search_limit",
            "Session lookup exceeded its time or depth limit. No profile was selected.",
        ),
        "conversation_missing" => Error::missing(
            "conversation_missing",
            "No registered Antigravity profile has this saved conversation.",
        ),
        "conversation_pruned" => Error::missing(
            "conversation_pruned",
            format!(
                "The saved conversation is missing or was pruned from its recorded profile ({}). No other profile was selected.",
                c.map_or("unknown", |c| &c.label)
            ),
        ),
        "conversation_ambiguous" => Error::conflict(
            "conversation_ambiguous",
            "Conflicting Antigravity conversation owners. No profile was selected.",
        ),
        "rollout_pruned" => Error::missing(
            "rollout_pruned",
            "The saved Codex thread is missing from its recorded profile. No other profile was selected.",
        ),
        "rollout_conflict" => Error::conflict(
            "rollout_conflict",
            "Conflicting Codex thread owners. No profile was selected.",
        ),
        "rollout_pending" => Error::unavailable(
            "rollout_pending",
            "Codex could not verify this thread within the lookup budget. Retry after indexing; no other profile was selected.",
        ),
        "rollout_limit" => Error::conflict(
            "rollout_limit",
            "The registered Codex history exceeds the supported discovery limits. No profile was selected.",
        ),
        "rollout_unavailable" => Error::conflict(
            "rollout_unavailable",
            "Cannot verify the saved threads in a registered Codex profile. No owner was assumed.",
        ),
        "unsafe_conversation" => Error::bad(
            "unsafe_conversation",
            "Cannot verify the native conversation path.",
        ),
        "owner_disabled" | "owner_missing" => {
            let name = c
                .map(|c| format!("{}/{}", c.tool, c.label))
                .unwrap_or_default();
            if code == "owner_disabled" {
                Error::conflict(
                    "owner_disabled",
                    format!(
                        "{name} owns {} and is disabled. Re-enable it in Accounts to resume.",
                        id.unwrap_or("")
                    ),
                )
            } else {
                Error::conflict(
                    "owner_missing",
                    format!(
                        "{name}'s config directory is missing or replaced. Restore it before resuming."
                    ),
                )
            }
        }
        "no_current" => Error::conflict(
            "no_current",
            "Set a default account for this tool in Accounts.",
        ),
        "login_profile" => Error::conflict(
            "login_profile",
            "This profile is missing, replaced, or belongs to another provider.",
        ),
        "current_missing" => Error::conflict(
            "current_missing",
            "The default account directory is missing or replaced. Restore it or choose a different default account in Accounts.",
        ),
        "no_enabled_config" => Error::conflict(
            "no_enabled_config",
            "Enable a config for this tool in Accounts.",
        ),
        "no_ready_config" => Error::conflict(
            "no_ready_config",
            "No enabled config is ready. Check the profile directories in Accounts.",
        ),
        "quota_exhausted" => Error::conflict(
            "quota_exhausted",
            "All eligible accounts report exhausted quota for this request. Wait for a reset or refresh quotas in the Dashboard.",
        ),
        "unsupported_build" => crate::native::unsupported_build(),
        "identity_override" => Error::bad(
            "identity_override",
            "Unset inherited authentication or storage overrides before launching.",
        ),
        "exact_id_required" => exact_id_required(),
        "git_required" => crate::invocation::git_required(),
        "bad_cwd" => Error::bad("bad_cwd", "Working directory is unavailable."),
        _ => Error::bad(
            "unsupported_invocation",
            "Unsupported or ambiguous invocation. See ccp --help.",
        ),
    }
}
fn plan(r: &Request, c: &Config, i: &Invocation, session: Option<&str>, reason: &str) -> Plan {
    let (set, unset) = env_patch(c);
    let mut args = i.intent.argv(&r.argv).to_vec();
    if i.intent == Intent::New && r.tool == "claude" {
        args.splice(0..0, ["--session-id".into(), session.unwrap().into()]);
    }
    Plan {
        v: VERSION,
        request_id: r.request_id.clone(),
        tool: r.tool.clone(),
        config_id: c.id,
        label: c.label.clone(),
        decision: reason.into(),
        env_set: set,
        env_unset: unset,
        argv: args,
    }
}
fn insert_binding(
    db: &Connection,
    t: &str,
    id: &str,
    c: i64,
    ws: &str,
    e: &str,
    ms: i64,
) -> Result<()> {
    db.execute("INSERT INTO sessions(tool,native_id,owner,evidence,workspace,bound_ms,last_routed_ms) VALUES(?,?,?,?,?,?,?)",params![t,id,c,e,ws,ms,ms])?;
    Ok(())
}
enum Selection {
    Allow(Config, &'static str),
    Refuse(Option<Config>, Error),
}

fn default_account(db: &Connection, tool: &str) -> Result<Selection> {
    Ok(
        match configs(db, tool)?
            .into_iter()
            .find(|c| c.is_default_account && c.enabled)
        {
            Some(c) if c.present() => Selection::Allow(c, DEFAULT_ACCOUNT_DECISION),
            Some(c) => Selection::Refuse(Some(c), denial("current_missing", None, None)),
            None => Selection::Refuse(None, denial("no_current", None, None)),
        },
    )
}

pub fn endpoint_home(store: &Store, build: &Build, req: EndpointRequest) -> Result<Plan> {
    if Uuid::parse_str(&req.request_id).is_err() {
        return Err(Error::bad("bad_request", "Invalid endpoint request ID."));
    }
    if req.tool == "agy" {
        crate::agy::require_version(&build.version)?;
    }
    validate_binary(build, Some(&req.binary))?;
    let c = match default_account(&*store.db()?, &req.tool)? {
        Selection::Allow(c, _) => c,
        Selection::Refuse(_, err) => return Err(err),
    };
    // Keep the caller's proxy even when the subscription uses a different one.
    let key = profile_home_env(&req.tool);
    Ok(Plan {
        v: VERSION,
        request_id: req.request_id,
        tool: req.tool,
        config_id: c.id,
        label: c.label,
        decision: ENDPOINT_DECISION.into(),
        env_set: [(key.into(), c.home.to_string_lossy().into_owned())].into(),
        env_unset: vec![],
        argv: vec![],
    })
}

fn eligible_accounts(accounts: Vec<Config>) -> impl Iterator<Item = Config> {
    accounts.into_iter().filter(|c| c.enabled && c.present())
}

// Lower keys win. In expiry modes an unknown expiry rotates without a quota tie-break.
fn routing_rank(
    mode: RoutingMode,
    priority: i64,
    allowance: Option<Allowance>,
) -> (WindowExpiry, f64) {
    use WindowExpiry::Unknown;
    match mode {
        RoutingMode::RoundRobin => (Unknown, 0.),
        RoutingMode::Priority => (Unknown, -(priority as f64)),
        RoutingMode::MostRemaining => (Unknown, allowance.map_or(f64::INFINITY, |q| -q.remaining)),
        RoutingMode::LeastRemaining => (Unknown, allowance.map_or(f64::INFINITY, |q| q.remaining)),
        RoutingMode::EarliestExpiryMostRemaining | RoutingMode::EarliestExpiryLeastRemaining => {
            let Some(q) = allowance.filter(|q| q.expiry != Unknown) else {
                return (Unknown, 0.);
            };
            let score = if mode == RoutingMode::EarliestExpiryMostRemaining {
                -q.remaining
            } else {
                q.remaining
            };
            (q.expiry, score)
        }
    }
}

#[derive(Default)]
struct Lookup {
    rollout: Option<crate::rollout::Proof>,
    names: Option<session_search::Proof>,
}

// Do filesystem traversal without holding the database mutex. The transaction
// rechecks both the session binding and the profiles before using any match.
fn lookup(store: &Store, build: &Build, req: &Request, i: &Invocation) -> Result<Lookup> {
    let mut lookup = Lookup::default();
    let source = match &i.intent {
        Intent::Resume(id) | Intent::ClaudeStreamFork { source: id, .. } => id,
        _ => return Ok(lookup),
    };
    if !matches!(req.tool.as_str(), "claude" | "codex")
        || !req.override_names.is_empty()
        || validate_binary(build, req.binary.as_deref()).is_err()
    {
        return Ok(lookup);
    }
    let id = Uuid::parse_str(source).map_err(|_| exact_id_required())?;
    if req.tool == "codex" {
        let proof = crate::rollout::probe(store, id)?;
        let missing = proof.unmapped_and_missing();
        lookup.rollout = Some(proof);
        if !missing {
            return Ok(lookup);
        }
    }
    let registry = {
        let db = store.db()?;
        if session_binding(&db, &req.tool, source)?.is_some()
            || Prior::find(&db, &req.request_id)?.is_some()
            || matches!(&i.intent, Intent::ClaudeStreamFork { child, .. } if claude_bound(&db, child)?)
        {
            return Ok(lookup);
        }
        session_search::Registry::read(&db, &req.tool)?
    };
    lookup.names = Some(registry.search(id));
    // A large walk can outlast the rollout proof or race a new native file.
    if req.tool == "codex" {
        lookup.rollout = Some(crate::rollout::probe(store, id)?);
    }
    Ok(lookup)
}

fn choose(
    db: &Connection,
    build: &Build,
    req: &Request,
    i: &Invocation,
    mode: RoutingMode,
    lookup: &Lookup,
) -> Result<Selection> {
    let reject = |code| Selection::Refuse(None, denial(code, None, i.intent.id()));
    if !req.override_names.is_empty() {
        return Ok(Selection::Refuse(None, override_error(req)));
    }
    if req.tool == "agy"
        && let Err(e) = crate::agy::require_version(&build.version)
    {
        return Ok(Selection::Refuse(None, e));
    }
    if let Err(e) = validate_binary(build, req.binary.as_deref()) {
        return Ok(Selection::Refuse(None, e));
    }
    if let Some(id) = req.login_profile {
        return Ok(
            match configs(db, &req.tool)?
                .into_iter()
                .find(|c| c.id == id && c.present())
            {
                Some(c) if i.intent == Intent::Misc => Selection::Allow(c, "profile_login"),
                _ => reject("login_profile"),
            },
        );
    }
    // Check and reserve caller-supplied IDs in the same write transaction.
    if let Intent::ClaudeStreamNew(child) | Intent::ClaudeStreamFork { child, .. } = &i.intent
        && claude_bound(db, child)?
    {
        return Ok(reject("session_id_in_use"));
    }
    match &i.intent {
        Intent::New | Intent::ClaudeStreamNew(_) | Intent::Print(_) => {
            let all = configs(db, &req.tool)?;
            if !all.iter().any(|c| c.enabled) {
                return Ok(reject("no_enabled_config"));
            }
            let mut eligible = eligible_accounts(all).peekable();
            let Some(first) = eligible.next() else {
                return Ok(reject("no_ready_config"));
            };
            if eligible.peek().is_none() {
                return Ok(Selection::Allow(first, mode.name()));
            }
            let cursor: i64 =
                db.query_row("SELECT cursor FROM tools WHERE tool=?", [&req.tool], |r| {
                    r.get(0)
                })?;
            let ms = now();
            let check_quota = if req.tool == "codex" {
                crate::quota::no_codex_project_config(&i.workspace)
            } else {
                mode.uses_remaining()
            };
            let next = std::iter::once(first)
                .chain(eligible)
                .filter_map(|c| {
                    let allowance = if check_quota {
                        cached_allowance(db, &c, ms, i.agy_pool)
                    } else {
                        None
                    };
                    if allowance.is_some_and(|q| q.remaining == 0.) {
                        return None;
                    }
                    let (expiry, rank) = routing_rank(mode, c.priority, allowance);
                    Some((c, expiry, rank))
                })
                .min_by(|(a, ta, x), (b, tb, y)| {
                    ta.cmp(tb)
                        .then_with(|| x.total_cmp(y))
                        .then_with(|| (a.id <= cursor, a.id).cmp(&(b.id <= cursor, b.id)))
                });
            Ok(match next {
                Some((c, _, _)) => Selection::Allow(c, mode.name()),
                None => reject("quota_exhausted"),
            })
        }
        Intent::Resume(uid) | Intent::ClaudeStreamFork { source: uid, .. } => {
            let binding = session_binding(db, &req.tool, uid)?;
            let owner = binding.as_ref().map(|(id, _)| *id);
            let owner = if i.agy_tui {
                let uuid =
                    Uuid::parse_str(uid).map_err(|_| denial("exact_id_required", None, None))?;
                let mut found = None;
                for c in configs(db, "agy")?
                    .into_iter()
                    .filter(Config::directory_matches)
                {
                    match crate::agy::has_conversation(&c.home, uuid) {
                        Ok(true) if found.is_some() || owner.is_some_and(|id| id != c.id) => {
                            return Ok(reject("conversation_ambiguous"));
                        }
                        Ok(true) => found = Some(c.id),
                        Ok(false) => {}
                        Err(_) => return Ok(reject("unsafe_conversation")),
                    }
                }
                if found.is_none() {
                    if let Some(owner) = owner {
                        let c = config(db, owner)?;
                        let err = denial("conversation_pruned", Some(&c), None);
                        return Ok(Selection::Refuse(Some(c), err));
                    }
                    return Ok(reject("conversation_missing"));
                }
                found
            } else if req.tool == "codex" {
                use crate::rollout::Owner;
                let Some(proof) = &lookup.rollout else {
                    return Ok(reject("rollout_pending"));
                };
                match proof.resolve(db)? {
                    Owner::Unique(id) if owner.is_none_or(|old| old == id) => Some(id),
                    Owner::Unique(_) | Owner::Conflict => return Ok(reject("rollout_conflict")),
                    Owner::Pending => return Ok(reject("rollout_pending")),
                    Owner::Limit => return Ok(reject("rollout_limit")),
                    Owner::Unavailable(id) => {
                        let c = config(db, id)?;
                        let code = if Some(id) == owner && !c.present() {
                            "owner_missing"
                        } else {
                            "rollout_unavailable"
                        };
                        let err = denial(code, Some(&c), Some(uid));
                        return Ok(Selection::Refuse(Some(c), err));
                    }
                    Owner::Missing => match binding {
                        Some((id, evidence)) if evidence == "saved_file" => {
                            let c = config(db, id)?;
                            let code = if !c.present() {
                                "owner_missing"
                            } else {
                                "rollout_pruned"
                            };
                            let err = denial(code, Some(&c), Some(uid));
                            return Ok(Selection::Refuse(Some(c), err));
                        }
                        _ => owner, // Existing protocol evidence survives file-layout changes.
                    },
                }
            } else if binding.is_some_and(|(_, e)| e == "saved_file") {
                None // AgY ACP requires an actual protocol observation.
            } else {
                owner
            };
            // A binding created during the walk or a positive native rollout
            // check wins. Never recover from a conflict or a failed probe here.
            let (owner, discovered) = match (owner, &lookup.names) {
                (Some(owner), _) => (owner, false),
                (None, Some(proof)) => match proof.resolve(db, &req.tool)? {
                    Outcome::Found(owner) => (owner, true),
                    Outcome::Missing => return Ok(reject("unknown_session")),
                    Outcome::Unavailable => return Ok(reject("session_search_unavailable")),
                    Outcome::Changed => return Ok(reject("session_search_changed")),
                    Outcome::Limit => return Ok(reject("session_search_limit")),
                },
                (None, None) => return Ok(reject("unknown_session")),
            };
            let c = config(db, owner)?;
            let problem = if !c.enabled {
                Some("owner_disabled")
            } else if !c.present() {
                Some("owner_missing")
            } else {
                None
            };
            if let Some(code) = problem {
                let error = denial(code, Some(&c), Some(uid));
                return Ok(Selection::Refuse(Some(c), error));
            }
            if discovered {
                // Record the source even for a fork. The child reservation
                // and launch audit share this transaction.
                db.execute(
                    "INSERT INTO sessions(tool,native_id,owner,evidence,workspace,bound_ms)
                     VALUES(?,?,?,'name_match',?,?)",
                    params![req.tool, uid, c.id, i.workspace.to_string_lossy(), now()],
                )?;
            }
            Ok(Selection::Allow(c, "sticky"))
        }
        Intent::Misc => default_account(db, &req.tool),
    }
}

fn override_error(req: &Request) -> Error {
    Error::bad(
        "identity_override",
        format!(
            "Unset inherited authentication or storage overrides: {}.",
            req.override_names.join(", ")
        ),
    )
}

fn claude_bound(db: &Connection, id: &str) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sessions WHERE tool='claude' AND native_id=?)",
        [id],
        |r| r.get(0),
    )?)
}
fn assign_claude(db: &Connection, c: &Config, workspace: &str, ms: i64) -> Result<String> {
    loop {
        let id = Uuid::new_v4().to_string();
        if !claude_bound(db, &id)? {
            insert_binding(db, "claude", &id, c.id, workspace, "assigned", ms)?;
            return Ok(id);
        }
    }
}

struct Prior {
    digest: Vec<u8>,
    state: String,
    reason: String,
    native_id: Option<String>,
    config: Option<i64>,
    revision: Option<i64>,
    created: i64,
    workspace: std::path::PathBuf,
}
impl Prior {
    fn find(db: &Connection, request_id: &str) -> Result<Option<Self>> {
        Ok(db.query_row(
            "SELECT digest,state,reason,native_id,config_id,revision,created_ms,workspace FROM launches WHERE request_id=?",
            [request_id], |s| Ok(Self {
                digest:s.get(0)?, state:s.get(1)?, reason:s.get(2)?, native_id:s.get(3)?,
                config:s.get(4)?, revision:s.get(5)?, created:s.get(6)?, workspace:s.get::<_,String>(7)?.into(),
            })
        ).optional()?)
    }
    fn replay(
        self,
        db: &Connection,
        build: &Build,
        req: &Request,
        fingerprint: &[u8],
        parsed: Result<&Invocation>,
        lookup: &Lookup,
    ) -> Result<Plan> {
        if self.digest != fingerprint {
            return Err(Error::conflict(
                "request_conflict",
                "Request ID already used for different inputs.",
            ));
        }
        let c = self.config.map(|id| config(db, id)).transpose()?;
        if self.state == "denied" {
            if self.reason == "identity_override" {
                return Err(override_error(req));
            }
            // Fork startups record the child, but an owner refusal names the source.
            let id = match parsed.map(|i| &i.intent) {
                Ok(Intent::ClaudeStreamFork { source, .. }) => Some(source.as_str()),
                _ => self.native_id.as_deref(),
            };
            return Err(denial(&self.reason, c.as_ref(), id));
        }
        let i = parsed?;
        let valid = c.as_ref().is_some_and(|c| {
            c.present()
                && (c.enabled || req.login_profile == Some(c.id))
                && Some(c.revision) == self.revision
        });
        if !valid
            || self.state != "routed"
            || now() - self.created > 30_000
            || validate_binary(build, req.binary.as_deref()).is_err()
            || self.workspace != i.workspace
            || ((i.agy_conversation().is_some()
                || req.tool == "codex" && matches!(i.intent, Intent::Resume(_)))
                && !matches!(choose(db, build, req, i, RoutingMode::RoundRobin, lookup)?,
                    Selection::Allow(owner, _) if Some(owner.id) == self.config))
        {
            return Err(Error::conflict(
                "stale_plan",
                "Prior plan is no longer valid. No second config was chosen.",
            ));
        }
        Ok(plan(
            req,
            c.as_ref().unwrap(),
            i,
            self.native_id.as_deref(),
            &self.reason,
        ))
    }
}

pub fn should_refresh_quota(store: &Store, build: &Build, req: &Request) -> Result<bool> {
    check_req(req)?;
    let Some(i) = req.rotating_invocation() else {
        return Ok(false);
    };
    if validate_binary(build, req.binary.as_deref()).is_err() {
        return Ok(false);
    }
    let accounts = {
        let db = store.db()?;
        if !routing_mode(&db, &req.tool)?.uses_remaining()
            || Prior::find(&db, &req.request_id)?.is_some()
        {
            return Ok(false);
        }
        if let Intent::ClaudeStreamNew(id) = &i.intent
            && claude_bound(&db, id)?
        {
            return Ok(false);
        }
        configs(&db, &req.tool)?
    };
    if eligible_accounts(accounts).nth(1).is_none() {
        return Ok(false);
    }
    Ok(match req.tool.as_str() {
        "codex" => crate::quota::no_codex_project_config(&i.workspace),
        "agy" => i.agy_pool.is_some(),
        _ => true,
    })
}
pub fn codex_owner(store: &Store, build: &Build, req: &Request) -> Result<i64> {
    check_req(req)?;
    let i = classify(&req.tool, &req.argv, &req.cwd)?;
    if !matches!(i.intent, Intent::Resume(_)) || !req.managed_codex_stdio() {
        return Err(Error::denied());
    }
    let lookup = lookup(store, build, req, &i)?;
    store.write(
        |db| match choose(db, build, req, &i, RoutingMode::RoundRobin, &lookup)? {
            Selection::Allow(c, _) => Ok(c.id),
            Selection::Refuse(_, e) => Err(e),
        },
    )
}

pub fn codex_browse_plans(
    store: &Store,
    build: &Build,
    req: &Request,
    all: bool,
) -> Result<Vec<(Plan, i64)>> {
    check_req(req)?;
    let i = classify(&req.tool, &req.argv, &req.cwd)?;
    if !req.managed_codex_stdio() || i.intent != Intent::New || !req.override_names.is_empty() {
        return Err(Error::denied());
    }
    validate_binary(build, req.binary.as_deref())?;
    let profiles = {
        let db = store.db()?;
        if all {
            crate::store::enabled_configs(&db, "codex", CODEX_BROWSE_MAX_PROFILES + 1)?
        } else {
            let id = db
                .query_row(
                    "SELECT id FROM configs WHERE tool='codex' AND current=1 AND enabled=1",
                    [],
                    |r| r.get::<_, i64>(0),
                )
                .optional()?;
            id.map(|id| config(&db, id))
                .transpose()?
                .into_iter()
                .collect()
        }
    };
    if profiles.len() > CODEX_BROWSE_MAX_PROFILES {
        return Err(Error::bad("browse_limit", "Too many profiles to browse."));
    }
    let mut plans = Vec::new();
    for c in profiles {
        if !crate::saved_files::open_home(&c.home)
            .is_ok_and(|fd| c.matches_open_home(&fd) && crate::saved_files::entries(&fd).is_ok())
        {
            return Err(denial("owner_missing", Some(&c), None));
        }
        plans.push((plan(req, &c, &i, None, "browse"), c.revision));
    }
    if !all && plans.is_empty() {
        return Err(denial("no_current", None, None));
    }
    Ok(plans)
}
pub fn launch(store: &Store, build: &Build, req: &Request) -> Result<Plan> {
    check_req(req)?;
    let fingerprint =
        digest(serde_json::to_vec(req).map_err(|_| Error::bad("bad_request", "Invalid request."))?);
    let (parsed, rejected_option) = if req.login_profile.is_some() {
        (
            Ok(Invocation {
                intent: Intent::Misc,
                codex_mcp: None,
                agy_pool: None,
                agy_tui: false,
                agy_text_stdin: false,
                workspace: req.cwd.clone(),
            }),
            None,
        )
    } else {
        crate::invocation::classify_for_log(&req.tool, &req.argv, &req.cwd)
    };
    let lookup = match &parsed {
        Ok(i) => lookup(store, build, req, i)?,
        Err(_) => Lookup::default(),
    };
    store.write(|db| {
        if let Some(prior) = Prior::find(db, &req.request_id)? {
            return Ok(prior.replay(db, build, req, &fingerprint, parsed.as_ref().map_err(Clone::clone), &lookup));
        }
        let invocation = parsed.as_ref().ok();
        let workspace = invocation.map(|i| &i.workspace).unwrap_or(&req.cwd).to_string_lossy();
        let intent = invocation.map(|i| match (req.tool.as_str(), &i.intent) {
            ("agy", Intent::New) if i.agy_tui => "tui",
            ("agy", Intent::Resume(_)) if i.agy_tui => "tui_resume",
            ("agy", Intent::New | Intent::Resume(_)) => "acp",
            ("codex", Intent::New | Intent::Resume(_)) if req.argv.first().is_some_and(|s| s == "app-server") => "app_server",
            _ => i.intent.name(),
        }).unwrap_or("unsupported");
        let mut id = invocation.and_then(|i| i.intent.id()).map(str::to_owned);
        let mode = if invocation.is_some_and(|i| i.intent.rotates()) {
            routing_mode(db, &req.tool)?
        } else {
            RoutingMode::RoundRobin
        };
        let selection = match &parsed {
            Ok(i) => choose(db, build, req, i, mode, &lookup)?,
            Err(e) => Selection::Refuse(None, e.clone()),
        };
        let ms = now();
        // Refusals commit an audit row. SQL errors propagate out of the transaction.
        let (config_id, revision, state, reason, response) = match selection {
            Selection::Refuse(c, e) => (c.as_ref().map(|c| c.id), c.as_ref().map(|c| c.revision), "denied", e.1, Err(e)),
            Selection::Allow(c, reason) => {
                let i = invocation.unwrap();
                match &i.intent {
                    Intent::New => {
                        if req.tool == "claude" { id = Some(assign_claude(db, &c, &workspace, ms)?); }
                    }
                    Intent::ClaudeStreamNew(child) | Intent::ClaudeStreamFork { child, .. } => {
                        insert_binding(db, "claude", child, c.id, &workspace, "assigned", ms)?;
                    }
                    Intent::Print(_) => {}
                    Intent::Resume(uid) => {
                        if i.agy_tui {
                            db.execute("INSERT INTO sessions(tool,native_id,owner,evidence,workspace,tui_workspace,bound_ms,last_routed_ms,saved_file_seen_ms)
                                VALUES('agy',?1,?2,'saved_file',?3,?3,?4,?4,?4)
                                ON CONFLICT(tool,native_id) DO UPDATE SET last_routed_ms=excluded.last_routed_ms,tui_workspace=excluded.tui_workspace,
                                workspace=coalesce(sessions.workspace,excluded.workspace),saved_file_seen_ms=coalesce(sessions.saved_file_seen_ms,excluded.saved_file_seen_ms)
                                WHERE owner=excluded.owner", params![uid,c.id,workspace,ms])?;
                        } else {
                            db.execute("UPDATE sessions SET last_routed_ms=? WHERE tool=? AND native_id=?", params![ms, req.tool, uid])?;
                        }
                    }
                    Intent::Misc => {}
                }
                if i.intent.rotates() {
                    db.execute("UPDATE tools SET cursor=? WHERE tool=?", params![c.id, req.tool])?;
                }
                (Some(c.id), Some(c.revision), "routed", reason, Ok(plan(req, &c, i, id.as_deref(), reason)))
            }
        };
        db.execute(
            "INSERT INTO launches(request_id,tool,intent,state,reason,native_id,config_id,revision,workspace,digest,ticket_digest,created_ms,rejected_option)
             VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?)",
            params![req.request_id,req.tool,intent,state,reason,id,config_id,revision,workspace,fingerprint,digest(&req.ticket),ms,rejected_option],
        )?;
        Ok(response)
    })?
}
#[derive(Deserialize)]
pub struct Observation {
    pub request_id: String,
    pub ticket: String,
    pub event: String,
    pub source: String,
    pub native_id: String,
    pub workspace: Option<String>,
}
pub fn acp_owner(db: &Connection, request_id: &str, ticket: &str) -> Result<i64> {
    db.query_row(
        "SELECT config_id FROM launches WHERE tool='agy' AND intent='acp' AND state='routed'
             AND request_id=? AND ticket_digest=?",
        params![request_id, digest(ticket)],
        |r| r.get(0),
    )
    .optional()?
    .ok_or_else(Error::denied)
}
fn acp_event(store: &Store, o: &Observation) -> Result<()> {
    store.write(|db| {
        let owner = acp_owner(db, &o.request_id, &o.ticket)?;
        if o.event == "admit_new" {
            let c = config(db, owner)?;
            return if c.enabled && c.present() {
                Ok(())
            } else {
                Err(Error::denied())
            };
        }
        let id = crate::agy::session_id(&o.native_id)?;
        let existing = session_binding(db, "agy", id)?;
        match o.event.as_str() {
            "session/new" => {
                let ws = o
                    .workspace
                    .as_deref()
                    .filter(|w| crate::paths::workspace(w))
                    .ok_or_else(|| Error::bad("bad_cwd", "Expected an absolute ACP workspace."))?;
                match existing {
                    None => insert_binding(db, "agy", id, owner, ws, "observed", now()),
                    Some((n, evidence)) if n == owner => {
                        if evidence == "saved_file" || evidence == "acp_listed" {
                            db.execute("UPDATE sessions SET evidence='observed',workspace=?,last_routed_ms=? WHERE tool='agy' AND native_id=?",
                                params![ws,now(),id])?;
                        }
                        Ok(())
                    }
                    _ => Err(Error::conflict(
                        "observation_conflict",
                        "Session already belongs to another profile.",
                    )),
                }
            }
            "session/load" | "session/resume" => {
                let c = config(db, owner)?;
                let verified = existing.is_some_and(|(id, evidence)| {
                    id == owner && matches!(evidence.as_str(), "observed" | "acp_listed")
                });
                if !verified || !c.enabled || !c.present() {
                    return Err(Error::denied());
                }
                db.execute(
                    "UPDATE sessions SET last_routed_ms=? WHERE tool='agy' AND native_id=?",
                    params![now(), id],
                )?;
                Ok(())
            }
            _ => Err(Error::bad("wrong_event", "Unsupported ACP operation.")),
        }
    })
}
pub(crate) fn codex_admission(
    db: &Connection,
    request_id: &str,
    ticket: &str,
) -> Result<(i64, Option<i64>, String)> {
    db.query_row(
        "SELECT config_id,revision,workspace FROM launches WHERE tool='codex' AND state='routed'
         AND intent='app_server' AND request_id=? AND ticket_digest=?",
        params![request_id, digest(ticket)],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )
    .optional()?
    .ok_or_else(Error::denied)
}
pub fn observe(store: &Store, o: &Observation) -> Result<()> {
    if o.source == "acp" {
        return acp_event(store, o);
    }
    if o.source == "app-server" && o.event == "admit_new" && o.native_id.is_empty() {
        let c = {
            let db = store.db()?;
            let (owner, revision, _) = codex_admission(&db, &o.request_id, &o.ticket)?;
            let c = config(&db, owner)?;
            if !c.enabled || revision != Some(c.revision) {
                return Err(Error::denied());
            }
            c
        };
        if !c.present() || config(&*store.db()?, c.id)? != c {
            return Err(Error::denied());
        }
        return Ok(());
    }
    let uid = native_id(&o.native_id)?;
    if !matches!(o.event.as_str(), "thread/start" | "thread/fork") || o.source != "app-server" {
        return Err(Error::bad(
            "wrong_event",
            "Not a managed app-server start or fork reply.",
        ));
    }
    if o.workspace
        .as_deref()
        .is_some_and(|s| !crate::paths::workspace(s))
    {
        return Err(Error::bad("bad_cwd", "Invalid thread workspace."));
    }
    store.write(|db| {
        let (owner, _, ws) = codex_admission(db, &o.request_id, &o.ticket)?;
        let ws = o.workspace.as_deref().unwrap_or(&ws);
        let existing = session_binding(db, "codex", &uid)?;
        match existing {
            None => insert_binding(db, "codex", &uid, owner, ws, "observed", now()),
            Some((id, _)) if id != owner => Err(Error::conflict(
                "observation_conflict",
                "Thread already belongs to a different profile.",
            )),
            Some((_, e)) if matches!(e.as_str(), "saved_file" | "name_match" | "codex_listed") => {
                db.execute(
                    "UPDATE sessions SET evidence='observed',workspace=?,last_routed_ms=?
                            WHERE tool='codex' AND native_id=?",
                    params![ws, now(), uid],
                )?;
                Ok(())
            }
            _ => Ok(()),
        }
    })
}
pub fn exec_failure(store: &Store, x: &Failure) -> Result<()> {
    let reason = match x.errno {
        libc::ENOENT => "exec_not_found",
        libc::EACCES => "exec_permission",
        _ => "exec_failed",
    };
    store.write(|db|{
        if db.execute("UPDATE launches SET state='exec_failed',reason=? WHERE request_id=? AND ticket_digest=? AND state IN('pending','routed','exec_failed')",params![reason,x.request_id,digest(&x.ticket)])?==0{return Err(Error::denied())}Ok(())
    })
}
