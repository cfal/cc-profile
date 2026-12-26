mod common;
use ccpd::{
    native::{Build, stamp},
    protocol::RoutingMode::*,
    quota::{FRESH_MS, cached_remaining, inputs},
    routing::{Observation, Request, launch, observe, should_refresh_quota},
    store::{Config, Page, config},
    types::now,
};
use common::Fixture;
use serde_json::{Value, json};
use uuid::Uuid;
fn build() -> Build {
    let bin = std::env::current_exe().unwrap();
    Build {
        fingerprint: stamp(&bin),
        bin,
        version: "fixture".into(),
        supported: true,
    }
}
fn req(f: &Fixture, t: &str, args: &[&str], b: &Build) -> Request {
    Request {
        login_profile: None,
        request_id: Uuid::new_v4().to_string(),
        ticket: "c1".repeat(32),
        tool: t.into(),
        argv: args.iter().map(|s| s.to_string()).collect(),
        cwd: f.root.clone(),
        binary: Some(b.bin.clone()),
        override_names: vec![],
    }
}

fn cache(f: &Fixture, c: &Config, mut snapshot: Value, ms: i64) {
    if c.tool == "codex" {
        snapshot["file_auth_verified"] = true.into();
    }
    f.store.db().unwrap().execute(
        "INSERT OR REPLACE INTO quota_cache(config_id,revision,attempt_ms,success_ms,retry_ms,failures,status,stamp,snapshot)
        VALUES(?,?,?3,?3,0,0,'fresh',?,?)",
        rusqlite::params![c.id,c.revision,ms,inputs(c).unwrap(),snapshot.to_string()]
    ).unwrap();
}
fn window(used: f64) -> Value {
    json!({"windows":[{"kind":"account","used_pct":used}]})
}

#[test]
fn claude_stream_id_is_claimed_once_and_exact_replay_does_not_rotate() {
    let f = Fixture::new();
    let exe = build();
    let a = f.add("claude", "first");
    let b = f.add("claude", "next");
    let id = "9e230000-0000-4000-8000-000000000001";
    let mut r = req(
        &f,
        "claude",
        &[
            "--print",
            "--output-format",
            "stream-json",
            "--input-format",
            "stream-json",
            "--replay-user-messages",
            "--verbose",
            "--permission-mode",
            "default",
            "--permission-prompt-tool",
            "stdio",
            "--append-system-prompt",
            "fixture",
            &format!("--session-id={id}"),
            "-p",
            "",
        ],
        &exe,
    );
    let p = launch(&f.store, &exe, &r).unwrap();
    assert_eq!((p.config_id, &p.argv), (a.id, &r.argv));
    assert_eq!(launch(&f.store, &exe, &r).unwrap(), p);
    r.ticket = "f0".repeat(32);
    assert_eq!(
        launch(&f.store, &exe, &r).unwrap_err().1,
        "request_conflict"
    );
    r.request_id = Uuid::new_v4().to_string();
    for _ in 0..2 {
        assert_eq!(
            launch(&f.store, &exe, &r).unwrap_err().1,
            "session_id_in_use"
        );
    }
    let mut resume = req(&f, "claude", &[], &exe);
    resume.argv = r
        .argv
        .iter()
        .map(|s| s.replace("--session-id=", "--resume="))
        .collect();
    assert_eq!(launch(&f.store, &exe, &resume).unwrap().config_id, a.id);
    let one_shot = req(&f, "claude", &["-p", "one shot"], &exe);
    assert_eq!(launch(&f.store, &exe, &one_shot).unwrap().config_id, b.id);
    f.store
        .edit(a.id, &json!({"revision":a.revision,"enabled":false}))
        .unwrap();
    assert_eq!(launch(&f.store, &exe, &resume).unwrap_err().1, "stale_plan");
    resume.request_id = Uuid::new_v4().to_string();
    assert_eq!(
        launch(&f.store, &exe, &resume).unwrap_err().1,
        "owner_disabled"
    );
    r.request_id = Uuid::new_v4().to_string();
    assert_eq!(
        launch(&f.store, &exe, &r).unwrap_err().1,
        "session_id_in_use"
    );
    assert_eq!(
        f.store.page(true, &Page::default()).unwrap()["items"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn claude_stream_fork_stays_on_source_owner_and_claims_child_once() {
    let f = Fixture::new();
    let exe = build();
    let a = f.add("claude", "source-owner");
    let b = f.add("claude", "other");
    f.store.set_default_account("claude", Some(b.id)).unwrap();
    let source = "9e230000-0000-4000-8000-000000000001";
    let child = "9e230000-0000-4000-8000-000000000002";
    let stream = |args: &[&str]| {
        let mut r = req(
            &f,
            "claude",
            &[
                "--print",
                "--input-format=stream-json",
                "--output-format=stream-json",
            ],
            &exe,
        );
        r.argv.extend(args.iter().map(|s| s.to_string()));
        r
    };
    let fork = |id: &str| stream(&["--resume", source, "--fork-session", "--session-id", id]);
    let route = |r: &Request| launch(&f.store, &exe, r);
    assert_eq!(
        route(&stream(&["--session-id", source])).unwrap().config_id,
        a.id
    );
    let sessions = || f.store.page(true, &Page::default()).unwrap()["items"].clone();
    let original = sessions();
    let request = fork(child);
    assert!(should_refresh_quota(&f.store, &exe, &stream(&[])).unwrap());
    assert!(!should_refresh_quota(&f.store, &exe, &request).unwrap());
    let plan = route(&request).unwrap();
    assert_eq!(
        (plan.config_id, plan.decision.as_str(), &plan.argv),
        (a.id, "sticky", &request.argv)
    );
    assert_eq!(route(&request).unwrap(), plan);
    assert_eq!(route(&fork(child)).unwrap_err().1, "session_id_in_use");
    assert_eq!(
        route(&stream(&["--session-id", child])).unwrap_err().1,
        "session_id_in_use"
    );
    let rows = sessions();
    assert_eq!(rows.as_array().unwrap().len(), 2);
    assert_eq!(rows[1], original[0]);
    assert_eq!(rows[0]["native_id"], child);
    assert_eq!(rows[0]["config_id"], a.id);
    assert_eq!(rows[0]["evidence"], "assigned");

    let other = "9e230000-0000-4000-8000-000000000003";
    assert_eq!(
        route(&stream(&["--session-id", other])).unwrap().config_id,
        b.id
    );
    assert_eq!(route(&fork(other)).unwrap_err().1, "session_id_in_use");
    let another = "9e230000-0000-4000-8000-000000000004";
    assert_eq!(route(&fork(another)).unwrap().config_id, a.id);
    // The cursor was on B. Even a successful fork onto A must leave it there.
    assert_eq!(route(&stream(&[])).unwrap().config_id, a.id);

    f.store
        .edit(a.id, &json!({"revision":a.revision,"enabled":false}))
        .unwrap();
    assert_eq!(route(&request).unwrap_err().1, "stale_plan");
    let denied = fork("9e230000-0000-4000-8000-000000000005");
    for _ in 0..2 {
        let err = route(&denied).unwrap_err();
        assert_eq!(err.1, "owner_disabled");
        assert!(err.2.contains(source));
    }
}

#[test]
fn claude_fork_reservation_is_atomic_and_survives_exec_failure() {
    use ccpd::routing::{Failure, exec_failure};
    let f = Fixture::new();
    let exe = build();
    let owner = f.add("claude", "first");
    f.add("claude", "second");
    let route = |r: &Request| launch(&f.store, &exe, r);
    let source = &route(&req(&f, "claude", &[], &exe)).unwrap().argv[1];
    let child = "9e230000-0000-4000-8000-000000000006";
    let mut fork = req(
        &f,
        "claude",
        &[
            "-p",
            "--input-format=stream-json",
            "--output-format=stream-json",
            "--resume",
            source,
            "--fork-session",
            "--session-id",
            child,
        ],
        &exe,
    );
    f.store
        .db()
        .unwrap()
        .execute_batch(
            "CREATE TEMP TRIGGER fail_fork BEFORE INSERT ON launches
         WHEN NEW.intent = 'fork' BEGIN SELECT RAISE(ABORT,'failed audit insert'); END;",
        )
        .unwrap();
    assert_eq!(route(&fork).unwrap_err().1, "conflict");
    f.store
        .db()
        .unwrap()
        .execute_batch("DROP TRIGGER fail_fork")
        .unwrap();
    // The failed transaction rolled back the child. A delivered plan retains it.
    assert_eq!(route(&fork).unwrap().config_id, owner.id);
    exec_failure(
        &f.store,
        &Failure {
            request_id: fork.request_id.clone(),
            ticket: fork.ticket.clone(),
            errno: libc::ENOENT,
        },
    )
    .unwrap();
    assert_eq!(route(&fork).unwrap_err().1, "stale_plan");
    fork.request_id = Uuid::new_v4().to_string();
    assert_eq!(route(&fork).unwrap_err().1, "session_id_in_use");
    for id in [source.as_str(), child] {
        assert_eq!(
            route(&req(&f, "claude", &["--resume", id], &exe))
                .unwrap()
                .config_id,
            owner.id
        );
    }
}

#[test]
fn agy_tui_resume_replay_rechecks_the_saved_conversation_with_native_options() {
    use std::os::unix::fs::DirBuilderExt;

    let f = Fixture::new();
    let b = Build {
        version: ccpd::agy::VERIFIED_VERSION.into(),
        ..build()
    };
    let home = f.root.join("agy-owner");
    let dir = home.join(".gemini/antigravity-cli/conversations");
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)
        .unwrap();
    let c = f
        .store
        .register(&json!({"tool":"agy","label":"owner","home":home}))
        .unwrap();
    f.store
        .edit(c.id, &json!({"enabled":true,"revision":c.revision}))
        .unwrap();
    let id = Uuid::new_v4();
    let saved = dir.join(format!("{id}.db"));
    std::fs::write(&saved, "fixture").unwrap();
    let r = req(
        &f,
        "agy",
        &["--conversation", &id.to_string(), "--sandbox"],
        &b,
    );
    assert_eq!(launch(&f.store, &b, &r).unwrap().config_id, c.id);
    assert_eq!(launch(&f.store, &b, &r).unwrap().config_id, c.id);
    let first = &f.store.page(true, &Page::default()).unwrap()["items"][0];
    assert_eq!(first["evidence"], "saved_file");
    let reopened = ccpd::store::Store::open(&f.root.join("state/router.sqlite3")).unwrap();
    assert_eq!(
        reopened.page(true, &Page::default()).unwrap()["items"],
        json!([first])
    );
    let again = req(&f, "agy", &["--conversation", &id.to_string()], &b);
    reopened
        .db()
        .unwrap()
        .execute("UPDATE sessions SET last_routed_ms=1", [])
        .unwrap();
    launch(&reopened, &b, &again).unwrap();
    assert_eq!(
        reopened.page(true, &Page::default()).unwrap()["items"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let row = &reopened.page(true, &Page::default()).unwrap()["items"][0];
    assert_eq!(row["seq"], first["seq"]);
    assert_eq!(row["bound_ms"], first["bound_ms"]);
    assert!(row["last_routed_ms"].as_i64().unwrap() > 1);
    std::fs::remove_file(saved).unwrap();
    assert_eq!(launch(&f.store, &b, &r).unwrap_err().1, "stale_plan");
    let acp = req(&f, "agy", &["acp"], &b);
    launch(&f.store, &b, &acp).unwrap();
    let mut event = Observation {
        request_id: acp.request_id,
        ticket: acp.ticket,
        event: "session/load".into(),
        source: "acp".into(),
        native_id: id.to_string(),
        workspace: Some("/acp".into()),
    };
    assert!(observe(&f.store, &event).is_err());
    event.event = "session/new".into();
    observe(&f.store, &event).unwrap();
    event.event = "session/load".into();
    observe(&f.store, &event).unwrap();
    let confirmed = &f.store.page(true, &Page::default()).unwrap()["items"][0];
    assert_eq!(confirmed["seq"], first["seq"]);
    assert_eq!(confirmed["evidence"], "observed");
    assert_eq!(confirmed["workspace"], "/acp");
    assert_eq!(confirmed["tui_workspace"], f.root.to_str().unwrap());
}

#[test]
fn an_empty_nested_git_directory_does_not_hide_outer_codex_settings() {
    use ccpd::quota::no_codex_project_config;
    use std::fs;
    let f = Fixture::new();
    fs::create_dir(f.root.join(".git")).unwrap();
    fs::write(f.root.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
    fs::create_dir(f.root.join(".codex")).unwrap();
    fs::write(
        f.root.join(".codex/config.toml"),
        "cli_auth_credentials_store='keyring'\n",
    )
    .unwrap();
    let nested = f.root.join("nested");
    fs::create_dir_all(nested.join(".git")).unwrap();
    assert!(!no_codex_project_config(&nested));
    fs::write(nested.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
    assert!(no_codex_project_config(&nested));
    let worktree = f.root.join("worktree");
    fs::create_dir(&worktree).unwrap();
    fs::write(
        worktree.join(".git"),
        "gitdir: ../.git/worktrees/worktree\n",
    )
    .unwrap();
    assert!(no_codex_project_config(&worktree));
}
#[test]
fn modes_skip_exhaustion_and_round_robin_among_equal_ranks() {
    let f = Fixture::new();
    let exe = build();
    let cs =
        ["empty", "unknown", "nearly-empty", "roomy-a", "roomy-b"].map(|name| f.add("codex", name));
    for (c, s) in cs.iter().zip([
        window(100.),
        json!({"windows":[{"kind":"model","used_pct":100}]}),
        json!({"windows":[{"kind":"account","used_pct":10},{"kind":"account","used_pct":99.9}]}),
        window(25.),
        window(25.),
    ]) {
        std::fs::write(c.home.join("auth.json"), "{}").unwrap();
        cache(&f, c, s, now());
    }
    for (mode, picks) in [
        (RoundRobin, vec![1, 2, 3, 4, 1]),
        (MostRemaining, vec![3, 4, 3]),
        (LeastRemaining, vec![2, 2]),
    ] {
        f.store.set_routing_mode(mode).unwrap();
        for n in picks {
            let p = launch(&f.store, &exe, &req(&f, "codex", &[], &exe)).unwrap();
            assert_eq!((p.config_id, p.decision.as_str()), (cs[n].id, mode.name()));
        }
    }
    f.store.set_routing_mode(Priority).unwrap();
    for c in &cs[..=2] {
        f.store
            .edit(c.id, &json!({"priority":100,"revision":c.revision}))
            .unwrap();
    }
    for n in [1, 2, 1] {
        let p = launch(&f.store, &exe, &req(&f, "codex", &[], &exe)).unwrap();
        assert_eq!((p.config_id, p.decision.as_str()), (cs[n].id, "priority"));
    }
    for c in &cs[2..] {
        cache(&f, c, window(100.), now());
    }
    for mode in [MostRemaining, LeastRemaining] {
        f.store.set_routing_mode(mode).unwrap();
        assert_eq!(
            launch(&f.store, &exe, &req(&f, "codex", &[], &exe))
                .unwrap()
                .config_id,
            cs[1].id
        );
    }
}

#[test]
fn split_expiry_prefers_the_earliest_window_then_capacity_then_rotation() {
    let f = Fixture::new();
    let exe = build();
    let ms = now();
    let early = ms + 60_000;
    let late = ms + 120_000;
    let w = |used, reset| json!({"kind":"account","used_pct":used,"reset_at_ms":reset});
    let add = |label, snapshot, at| {
        let c = f.add("codex", label);
        std::fs::write(c.home.join("auth.json"), "{}").unwrap();
        cache(&f, &c, snapshot, at);
        c
    };
    let unknown = add(
        "unknown",
        json!({"windows":[
        {"kind":"model","used_pct":50,"reset_at_ms":early-1}, w(2, ms),
        {"kind":"account","reset_at_ms":early-1}],"credits":{"balance":"100"}}),
        ms,
    );
    let undated = add(
        "undated",
        json!({"windows":[{"kind":"account","used_pct":20}],
        "spend_control":{"remaining_pct":10,"reset_at_ms":early-1}}),
        ms,
    );
    let undated_roomy = add("undated-roomy", window(60.), ms);
    let roomy = add("roomy", json!({"windows":[w(5, late)]}), ms);
    let scarce = add("scarce", json!({"windows":[w(99, late)]}), ms);
    let soon = add("soon", json!({"windows":[w(90, late+1), w(20, early)]}), ms);
    let soon_capped = add(
        "soon-capped",
        json!({"windows":[w(5, early)],
        "spend_control":{"remaining_pct":10}}),
        ms,
    );
    let tied_a = add("tie-a", json!({"windows":[w(30, early)]}), ms);
    let tied_b = add("tie-b", json!({"windows":[w(30, early)]}), ms);
    add(
        "capped",
        json!({"windows":[w(1, early-1)],"spend_control":{"reached":true}}),
        ms,
    );
    add(
        "exhausted",
        json!({"windows":[w(1, early-1), w(100, late)]}),
        ms,
    );
    let stale = add("stale", json!({"windows":[w(0, early-1)]}), ms - FRESH_MS);
    let cap_only = add(
        "cap-only",
        json!({"spend_control":{"remaining_pct":50,"reset_at_ms":early-1}}),
        ms,
    );
    let unverified = add("changed-login", json!({"windows":[w(0, early-1)]}), ms);
    std::fs::write(unverified.home.join("auth.json"), "different fixture").unwrap();
    let pick = |mode: ccpd::protocol::RoutingMode| {
        let p = launch(&f.store, &exe, &req(&f, "codex", &[], &exe)).unwrap();
        assert_eq!(p.decision, mode.name());
        p.config_id
    };
    let most = EarliestExpiryMostRemaining;
    let least = EarliestExpiryLeastRemaining;
    // Fresh default: both 70%-left profiles tie. The profile with 80% left
    // in its earliest window is actually limited to 10% by its other window.
    for c in [&tied_a, &tied_b, &tied_a] {
        assert_eq!(pick(most), c.id);
    }
    f.store.set_routing_mode(least).unwrap();
    for c in [&soon, &soon_capped, &soon] {
        assert_eq!(pick(least), c.id);
    }
    f.store.set_routing_mode(MostRemaining).unwrap();
    assert_eq!(pick(MostRemaining), roomy.id);
    for c in [&roomy, &scarce, &soon, &soon_capped, &tied_a, &tied_b] {
        cache(&f, c, window(100.), ms);
    }
    for (mode, c) in [(most, &undated_roomy), (least, &undated)] {
        f.store.set_routing_mode(mode).unwrap();
        assert_eq!(pick(mode), c.id);
    }
    for c in [&undated, &undated_roomy] {
        cache(&f, c, window(100.), ms);
    }
    for mode in [most, least] {
        f.store.set_routing_mode(mode).unwrap();
        for c in [&stale, &cap_only, &unverified, &unknown] {
            assert_eq!(pick(mode), c.id);
        }
    }
    assert_eq!(
        f.store.page(false, &Page::default()).unwrap()["items"][0]["reason"],
        least.name()
    );
    for mode in [MostRemaining, LeastRemaining] {
        f.store.set_routing_mode(mode).unwrap();
        assert_eq!(pick(mode), cap_only.id);
    }
}

#[test]
fn sole_eligible_account_skips_quota_in_every_mode() {
    let f = Fixture::new();
    let exe = build();
    let only = f.add("codex", "only");
    let disabled = f.add("codex", "disabled");
    f.store
        .edit(
            disabled.id,
            &json!({"enabled":false,"revision":disabled.revision}),
        )
        .unwrap();
    let missing = f.add("codex", "missing");
    // Keep its inode allocated while making the registered path unavailable.
    std::fs::rename(missing.home, f.root.join("moved-account")).unwrap();
    f.add("claude", "other-provider");
    std::fs::write(only.home.join("auth.json"), "{}").unwrap();
    cache(&f, &only, window(100.), now());
    for mode in [
        RoundRobin,
        Priority,
        MostRemaining,
        LeastRemaining,
        EarliestExpiryMostRemaining,
        EarliestExpiryLeastRemaining,
    ] {
        f.store.set_routing_mode(mode).unwrap();
        let request = req(&f, "codex", &[], &exe);
        assert!(!should_refresh_quota(&f.store, &exe, &request).unwrap());
        let plan = launch(&f.store, &exe, &request).unwrap();
        assert_eq!(
            (plan.config_id, plan.decision.as_str()),
            (only.id, mode.name())
        );
    }
    f.store
        .edit(only.id, &json!({"enabled":false,"revision":only.revision}))
        .unwrap();
    assert_eq!(
        launch(&f.store, &exe, &req(&f, "codex", &[], &exe))
            .unwrap_err()
            .1,
        "no_ready_config"
    );
}

#[test]
fn only_unreplayed_rotating_quota_admissions_request_refresh() {
    let f = Fixture::new();
    let exe = build();
    let c = f.add("codex", "one");
    let other = f.add("codex", "exhausted");
    std::fs::write(other.home.join("auth.json"), "{}").unwrap();
    cache(&f, &other, window(100.), now());
    f.store.set_default_account("codex", Some(c.id)).unwrap();
    std::fs::write(c.home.join("auth.json"), "{}").unwrap();
    f.store
        .set_routing_mode(EarliestExpiryLeastRemaining)
        .unwrap();
    let print = req(
        &f,
        "codex",
        &["exec", "--ephemeral", "private question"],
        &exe,
    );
    assert!(should_refresh_quota(&f.store, &exe, &print).unwrap());
    assert_eq!(
        launch(&f.store, &exe, &print).unwrap().decision,
        "earliest_expiry_least_remaining"
    );
    assert!(!should_refresh_quota(&f.store, &exe, &print).unwrap());
    assert!(
        observe(
            &f.store,
            &Observation {
                request_id: print.request_id,
                ticket: print.ticket,
                event: "thread/started".into(),
                source: "app-server".into(),
                native_id: Uuid::new_v4().to_string(),
                workspace: None,
            }
        )
        .is_err()
    );
    assert_eq!(
        f.store.page(true, &Page::default()).unwrap()["items"],
        json!([])
    );
    let new = req(&f, "codex", &[], &exe);
    assert!(should_refresh_quota(&f.store, &exe, &new).unwrap());
    let plan = launch(&f.store, &exe, &new).unwrap();
    let server = req(&f, "codex", &["app-server"], &exe);
    launch(&f.store, &exe, &server).unwrap();
    cache(&f, &c, window(100.), now());
    assert_eq!(
        launch(
            &f.store,
            &exe,
            &req(&f, "codex", &["exec", "--ephemeral"], &exe)
        )
        .unwrap_err()
        .1,
        "quota_exhausted"
    );
    assert!(!should_refresh_quota(&f.store, &exe, &new).unwrap());
    assert_eq!(launch(&f.store, &exe, &new).unwrap(), plan);
    let uid = Uuid::new_v4().to_string();
    observe(
        &f.store,
        &Observation {
            request_id: server.request_id,
            ticket: server.ticket,
            event: "thread/start".into(),
            source: "app-server".into(),
            native_id: uid.clone(),
            workspace: None,
        },
    )
    .unwrap();
    let mut setup = req(&f, "codex", &["login"], &exe);
    setup.login_profile = Some(c.id);
    for (request, reason) in [
        (req(&f, "codex", &["resume", &uid], &exe), "sticky"),
        (req(&f, "codex", &["--version"], &exe), "current"),
        (setup, "profile_login"),
    ] {
        assert!(!should_refresh_quota(&f.store, &exe, &request).unwrap());
        assert_eq!(launch(&f.store, &exe, &request).unwrap().decision, reason);
    }
    for mode in [
        RoundRobin,
        Priority,
        MostRemaining,
        LeastRemaining,
        EarliestExpiryMostRemaining,
        EarliestExpiryLeastRemaining,
    ] {
        f.store.set_routing_mode(mode).unwrap();
        let request = req(&f, "codex", &[], &exe);
        for refresh in [mode.uses_remaining(), false] {
            assert_eq!(
                should_refresh_quota(&f.store, &exe, &request).unwrap(),
                refresh
            );
            assert_eq!(
                launch(&f.store, &exe, &request).unwrap_err().1,
                "quota_exhausted"
            );
        }
        let row = &f.store.page(false, &Page::default()).unwrap()["items"][0];
        assert_eq!(row["state"], "denied");
        assert_eq!(row["reason"], "quota_exhausted");
    }
}

#[test]
fn only_recent_successful_identifiable_quota_is_trusted() {
    let f = Fixture::new();
    let c = f.add("codex", "one");
    let auth = c.home.join("auth.json");
    let ms = 999_999;
    let score = |at| cached_remaining(&f.store.db().unwrap(), &c, at);
    cache(&f, &c, window(100.), ms);
    assert_eq!(score(ms), None); // No local login identity.
    std::fs::write(&auth, "{}").unwrap();
    cache(&f, &c, window(100.), ms);
    assert_eq!(score(ms - 1), None);
    assert_eq!(score(ms + 119_999), Some(0.));
    assert_eq!(score(ms + 120_000), None);
    for change in [
        "status='rate_limited'",
        "failures=1",
        "attempt_ms=1",
        "success_ms=NULL",
        "success_ms='invalid'",
        "snapshot='not JSON'",
        "snapshot=NULL",
        "stamp='different'",
    ] {
        f.store
            .db()
            .unwrap()
            .execute(&format!("UPDATE quota_cache SET {change}"), [])
            .unwrap();
        assert_eq!(score(ms), None, "{change}");
        cache(&f, &c, window(100.), ms);
    }
    std::fs::write(&auth, "changed login").unwrap();
    assert_eq!(score(ms), None);
    cache(&f, &c, window(100.), ms);
    let edited = f
        .store
        .edit(c.id, &json!({"revision":c.revision,"proxy_mode":"direct"}))
        .unwrap();
    assert_eq!(cached_remaining(&f.store.db().unwrap(), &edited, ms), None);
}

#[test]
fn unknown_claude_uuid_requires_a_credible_entry_in_the_right_profile() {
    use std::{
        fs,
        os::unix::fs::{PermissionsExt, symlink},
    };

    let f = Fixture::new();
    let exe = build();
    let a = f.add("claude", "a");
    let b = f.add("claude", "b");
    let other = f.add("codex", "other");
    let uid = Uuid::new_v4().to_string();
    let resume = || req(&f, "claude", &["--resume", &uid], &exe);
    fs::write(other.home.join(&uid), b"other tool").unwrap();
    let foreign = f.root.join("outside");
    fs::write(&foreign, b"unrelated").unwrap();
    symlink(&other.home, a.home.join("alias")).unwrap();
    symlink(&foreign, a.home.join(format!("link-{uid}"))).unwrap();
    fs::hard_link(&foreign, a.home.join(format!("hard-{uid}"))).unwrap();
    fs::create_dir_all(a.home.join("cache/debug/data")).unwrap();
    fs::write(a.home.join(format!("cache/debug/data/{uid}")), b"log").unwrap();
    fs::write(a.home.join(format!("{}.jsonl", &uid[..35])), b"partial").unwrap();
    fs::write(a.home.join("notes"), &uid).unwrap();
    fs::write(a.home.join(&uid), b"").unwrap();
    fs::create_dir(a.home.join(format!("empty-{uid}"))).unwrap();
    let refused = resume();
    assert!(!should_refresh_quota(&f.store, &exe, &refused).unwrap());
    assert_eq!(
        launch(&f.store, &exe, &refused).unwrap_err().1,
        "unknown_session"
    );

    let found = b.home.join(format!("copy-{}.data", uid.to_uppercase()));
    fs::write(&found, b"x").unwrap();
    fs::set_permissions(&found, fs::Permissions::from_mode(0o000)).unwrap();
    // Request replay preserves the original refusal. A new request can find the copy.
    assert_eq!(
        launch(&f.store, &exe, &refused).unwrap_err().1,
        "unknown_session"
    );
    let request = resume();
    let plan = launch(&f.store, &exe, &request).unwrap();
    assert_eq!(plan.config_id, b.id);
    fs::rename(found, a.home.join(format!("now-{uid}"))).unwrap();
    assert_eq!(launch(&f.store, &exe, &request).unwrap(), plan);
    assert_eq!(launch(&f.store, &exe, &resume()).unwrap().config_id, b.id);
    assert_eq!(
        launch(&f.store, &exe, &req(&f, "claude", &[], &exe))
            .unwrap()
            .config_id,
        a.id
    );
}

#[test]
fn concurrent_resumes_keep_the_first_match_and_skip_nested_profiles() {
    use std::fs;
    let f = Fixture::new();
    let exe = build();
    let a = f.add("claude", "outer");
    let b = f.add("claude", "another");
    let uid = Uuid::new_v4().to_string();
    let nested = a.home.join("nested");
    fs::create_dir(&nested).unwrap();
    f.store
        .register(&json!({"tool":"codex","label":"nested","home":nested}))
        .unwrap();
    fs::write(nested.join(&uid), b"x").unwrap();
    let resume = || {
        launch(
            &f.store,
            &exe,
            &req(&f, "claude", &["--resume", &uid], &exe),
        )
    };
    assert_eq!(resume().unwrap_err().1, "unknown_session");
    for profile in [&a, &b] {
        fs::write(profile.home.join(&uid), b"x").unwrap();
    }
    std::thread::scope(|scope| {
        let other = scope.spawn(resume);
        let winner = resume().unwrap().config_id;
        assert!([a.id, b.id].contains(&winner));
        assert_eq!(other.join().unwrap().unwrap().config_id, winner);
    });
    assert_eq!(
        f.store.page(true, &Page::default()).unwrap()["items"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn incomplete_lookups_and_disabled_owners_never_create_a_binding() {
    use std::{fs, os::unix::fs::PermissionsExt};
    let f = Fixture::new();
    let exe = build();
    let c = f.add("claude", "only");
    let uid = Uuid::new_v4().to_string();
    let resume = || {
        launch(
            &f.store,
            &exe,
            &req(&f, "claude", &["--resume", &uid], &exe),
        )
    };
    let moved = f.root.join("moved");
    fs::rename(&c.home, &moved).unwrap();
    fs::create_dir(&c.home).unwrap();
    fs::write(c.home.join(&uid), "replacement").unwrap();
    assert_eq!(resume().unwrap_err().1, "session_search_unavailable");
    fs::remove_dir_all(&c.home).unwrap();
    fs::rename(moved, &c.home).unwrap();
    if ccpd::paths::uid() != 0 {
        let unreadable = c.home.join("private");
        fs::create_dir(&unreadable).unwrap();
        fs::set_permissions(&unreadable, fs::Permissions::from_mode(0o000)).unwrap();
        let refused = resume();
        fs::set_permissions(&unreadable, fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(refused.unwrap_err().1, "session_search_unavailable");
    }
    let deep = c.home.join("deep");
    fs::create_dir_all(deep.join("d/".repeat(70))).unwrap();
    assert_eq!(resume().unwrap_err().1, "session_search_limit");
    fs::remove_dir_all(deep).unwrap();
    fs::write(c.home.join(&uid), b"x").unwrap();
    f.store
        .edit(c.id, &json!({"enabled":false,"revision":c.revision}))
        .unwrap();
    assert_eq!(resume().unwrap_err().1, "owner_disabled");
    assert_eq!(
        f.store.page(true, &Page::default()).unwrap()["items"],
        json!([])
    );
}

#[test]
fn codex_native_evidence_has_priority_over_name_matches() {
    use std::fs;
    let f = Fixture::new();
    let exe = build();
    let a = f.add("codex", "a");
    let b = f.add("codex", "b");
    let uid = Uuid::new_v4().to_string();
    let generation = Uuid::new_v4().to_string();
    let archive = b.home.join("archived_sessions");
    fs::create_dir(&archive).unwrap();
    let file = archive.join(format!(
        "rollout-2026-10-11T09-08-07-{uid}_{generation}.jsonl.zst"
    ));
    fs::write(&file, b"x").unwrap();
    fs::write(a.home.join(&uid), b"unrelated").unwrap();
    let resume = |id: &str| launch(&f.store, &exe, &req(&f, "codex", &["resume", id], &exe));
    assert_eq!(resume(&generation).unwrap_err().1, "unknown_session");
    assert_eq!(resume(&uid).unwrap().config_id, b.id);
    fs::remove_file(&file).unwrap();
    assert_eq!(resume(&uid).unwrap_err().1, "rollout_pruned");

    let other = Uuid::new_v4().to_string();
    fs::write(a.home.join(format!("export-{other}")), b"x").unwrap();
    assert_eq!(resume(&other).unwrap().config_id, a.id);
    let evidence = || f.store.page(true, &Page::default()).unwrap()["items"][0]["evidence"].clone();
    assert_eq!(evidence(), "name_match");
    let rollout = format!("rollout-2026-10-11T09-08-07-{other}.jsonl");
    let conflict = archive.join(&rollout);
    fs::write(&conflict, b"x").unwrap();
    assert_eq!(resume(&other).unwrap_err().1, "rollout_conflict");
    let local = a.home.join("archived_sessions");
    fs::create_dir(&local).unwrap();
    fs::rename(conflict, local.join(rollout)).unwrap();
    assert_eq!(resume(&other).unwrap().config_id, a.id);
    assert_eq!(evidence(), "saved_file");
}

#[test]
fn codex_file_resume_is_revalidated_and_explicit_start_can_confirm_its_owner() {
    let f = Fixture::new();
    let exe = build();
    let profile = f.add("codex", "only");
    let uid = Uuid::new_v4().to_string();
    let archive = profile.home.join("archived_sessions");
    std::fs::create_dir(&archive).unwrap();
    let file = archive.join(format!("rollout-2026-10-11T09-08-07-{uid}.jsonl"));
    std::fs::write(&file, b"metadata only").unwrap();
    let resume = req(&f, "codex", &["resume", &uid], &exe);
    let plan = launch(&f.store, &exe, &resume).unwrap();
    assert_eq!(plan.config_id, profile.id);
    assert_eq!(plan, launch(&f.store, &exe, &resume).unwrap());
    let before = &f.store.page(true, &Page::default()).unwrap()["items"][0];
    assert_eq!(before["evidence"], "saved_file");
    assert!(before["workspace"].is_null());
    std::fs::remove_file(&file).unwrap();
    assert_eq!(launch(&f.store, &exe, &resume).unwrap_err().1, "stale_plan");
    let server = req(&f, "codex", &["app-server"], &exe);
    launch(&f.store, &exe, &server).unwrap();
    observe(
        &f.store,
        &Observation {
            request_id: server.request_id,
            ticket: server.ticket,
            event: "thread/start".into(),
            source: "app-server".into(),
            native_id: uid.clone(),
            workspace: Some("/confirmed".into()),
        },
    )
    .unwrap();
    let confirmed = &f.store.page(true, &Page::default()).unwrap()["items"][0];
    assert_eq!(confirmed["seq"], before["seq"]);
    assert_eq!(
        confirmed["saved_file_seen_ms"],
        before["saved_file_seen_ms"]
    );
    assert_eq!(confirmed["evidence"], "observed");
    assert_eq!(confirmed["workspace"], "/confirmed");
    let again = req(&f, "codex", &["resume", &uid], &exe);
    assert_eq!(
        launch(&f.store, &exe, &again).unwrap().config_id,
        profile.id
    );
}

#[test]
fn codex_admission_and_tickets_are_scoped_to_the_launch_mode() {
    let f = Fixture::new();
    let exe = build();
    let a = f.add("codex", "a");
    let b = f.add("codex", "b");
    let r = req(&f, "codex", &[], &exe);
    let start = |r: &Request| launch(&f.store, &exe, r);
    let p = start(&r).unwrap();
    assert_eq!(p, start(&r).unwrap());
    assert!(p.argv.is_empty() && p.config_id == a.id);
    assert!(!p.env_set.contains_key("CCP_OBSERVE_TICKET"));
    let mut o = Observation {
        request_id: r.request_id.clone(),
        ticket: r.ticket.clone(),
        event: "SessionStart".into(),
        source: "startup".into(),
        native_id: Uuid::new_v4().to_string(),
        workspace: None,
    };
    assert!(observe(&f.store, &o).is_err());
    o.event = "thread/started".into();
    o.source = "app-server".into();
    assert!(observe(&f.store, &o).is_err());
    o.event = "thread/start".into();
    assert!(observe(&f.store, &o).is_err());
    let server = req(&f, "codex", &["app-server", "--listen", "stdio://"], &exe);
    assert_eq!(start(&server).unwrap().config_id, b.id);
    o.request_id = server.request_id;
    o.ticket = server.ticket;
    observe(&f.store, &o).unwrap();
    observe(&f.store, &o).unwrap();
    let mut resume = req(
        &f,
        "codex",
        &["app-server", "--for-session", &o.native_id],
        &exe,
    );
    assert_eq!(start(&resume).unwrap().config_id, b.id);
    f.store
        .edit(b.id, &json!({"revision":b.revision,"enabled":false}))
        .unwrap();
    resume.request_id = Uuid::new_v4().to_string();
    assert_eq!(start(&resume).unwrap_err().1, "owner_disabled");
    resume.argv = vec!["--remote".into(), "unix:///wrong".into()];
    resume.request_id = Uuid::new_v4().to_string();
    assert!(start(&resume).is_err());
}

#[test]
fn upgrading_v4_keeps_the_codex_owner_and_cursor_without_touching_native_hooks() {
    let f = Fixture::new();
    let exe = build();
    let first = f.add("codex", "one");
    let second = f.add("codex", "two");
    let uid = Uuid::new_v4().to_string();
    let pending = req(&f, "codex", &[], &exe);
    launch(&f.store, &exe, &pending).unwrap();
    let path = first.home.join("hooks.json");
    let hooks = r#"{"hooks":{"SessionStart":[{"matcher":"startup","hooks":[{"type":"command","command":"my-other-hook"}]}]}}"#;
    std::fs::write(&path, hooks).unwrap();
    {
        let db = f.store.db().unwrap();
        db.execute(
            "UPDATE launches SET state='pending' WHERE request_id=?",
            [&pending.request_id],
        )
        .unwrap();
        db.execute_batch(
            "ALTER TABLE launches DROP COLUMN rejected_option; DROP TABLE settings; ALTER TABLE configs DROP COLUMN priority;
            ALTER TABLE configs ADD COLUMN observer_stamp TEXT;
            CREATE TABLE installed_observers(config_id INTEGER PRIMARY KEY, command TEXT);
            PRAGMA user_version=4;",
        )
        .unwrap();
        db.execute(
            "INSERT INTO installed_observers VALUES(?,?)",
            rusqlite::params![first.id, "'/old/bin/ccpd' observe"],
        )
        .unwrap();
        db.execute("INSERT INTO sessions(tool,native_id,owner,evidence,workspace,bound_ms,last_routed_ms) VALUES('codex',?,?,'observed','/work',1,1)",rusqlite::params![uid,first.id]).unwrap();
    }
    let upgraded = ccpd::store::Store::open(&f.root.join("state/router.sqlite3")).unwrap();
    assert_eq!(std::fs::read_to_string(path).unwrap(), hooks);
    assert_eq!(
        launch(&upgraded, &exe, &req(&f, "codex", &["resume", &uid], &exe))
            .unwrap()
            .config_id,
        first.id
    );
    assert_eq!(
        launch(&upgraded, &exe, &req(&f, "codex", &[], &exe))
            .unwrap()
            .config_id,
        second.id
    );
    assert_eq!(
        upgraded
            .db()
            .unwrap()
            .query_row(
                "SELECT state FROM launches WHERE request_id=?",
                [&pending.request_id],
                |r| r.get::<_, String>(0)
            )
            .unwrap(),
        "unobserved"
    );
}

#[test]
fn login_plan_targets_only_the_named_claude_profile_even_on_retry() {
    let f = Fixture::new();
    let exe = build();
    let work = f.add("claude", "work");
    f.store
        .set_default_account("claude", Some(work.id))
        .unwrap();
    let other = f.add("codex", "other");
    let personal = f.add("claude", "personal");
    f.store
        .edit(
            personal.id,
            &json!({"revision":personal.revision, "enabled":false}),
        )
        .unwrap();
    let mut r = req(&f, "claude", &["auth", "login"], &exe);
    r.login_profile = Some(personal.id);
    let p = launch(&f.store, &exe, &r).unwrap();
    assert_eq!(p.config_id, personal.id);
    assert_eq!(p.argv, ["auth", "login"]);
    assert_eq!(launch(&f.store, &exe, &r).unwrap(), p);
    r.request_id = Uuid::new_v4().to_string();
    r.login_profile = Some(other.id);
    assert_eq!(launch(&f.store, &exe, &r).unwrap_err().1, "login_profile");
    r.argv = vec!["chat".into()];
    assert_eq!(launch(&f.store, &exe, &r).unwrap_err().1, "bad_request");
    let db = f.store.db().unwrap();
    assert!(config(&db, work.id).unwrap().is_default_account);
    assert_eq!(
        db.query_row("SELECT count(*) FROM sessions", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        0
    );
}
#[test]
fn codex_profile_setup_is_maintenance_only_for_exact_setup_argv() {
    let f = Fixture::new();
    let exe = build();
    let c = f.add("codex", "work");
    f.store
        .edit(c.id, &json!({"revision":c.revision, "enabled":false}))
        .unwrap();
    let mut r = req(&f, "codex", &["login"], &exe);
    assert_eq!(launch(&f.store, &exe, &r).unwrap_err().1, "no_current");
    r.request_id = Uuid::new_v4().to_string();
    r.login_profile = Some(c.id);
    let p = launch(&f.store, &exe, &r).unwrap();
    assert_eq!(p, launch(&f.store, &exe, &r).unwrap());
    assert_eq!(p.decision, "profile_login");
    assert_eq!(p.argv, ["login"]);
    assert!(!p.env_set.contains_key("CCP_LAUNCH_ID"));
    assert_eq!(
        f.store
            .db()
            .unwrap()
            .query_row("SELECT cursor FROM tools WHERE tool='codex'", [], |row| row
                .get::<_, i64>(0))
            .unwrap(),
        0
    );
    r.argv.push("chat".into());
    assert_eq!(launch(&f.store, &exe, &r).unwrap_err().1, "bad_request");
}
#[test]
fn retries_disabled_resumes_and_redacted_log() {
    let f = Fixture::new();
    let a = f.add("claude", "a");
    let b = f.add("claude", "b");
    let exe = build();
    let mut x = req(&f, "claude", &["private prompt"], &exe);
    let p = launch(&f.store, &exe, &x).unwrap();
    assert_eq!(p.config_id, a.id);
    assert_eq!(p, launch(&f.store, &exe, &x).unwrap());
    x.argv.clear();
    assert_eq!(
        launch(&f.store, &exe, &x).unwrap_err().1,
        "request_conflict"
    );
    let id = p.argv[1].as_str();
    f.store.set_default_account("claude", Some(b.id)).unwrap();
    let r = req(&f, "claude", &["--resume", id], &exe);
    assert_eq!(launch(&f.store, &exe, &r).unwrap().config_id, a.id);
    f.store
        .edit(a.id, &json!({"enabled":false,"revision":a.revision}))
        .unwrap();
    assert_eq!(
        launch(&f.store, &exe, &req(&f, "claude", &["--resume", id], &exe))
            .unwrap_err()
            .1,
        "owner_disabled"
    );
    let rows = f.store.page(false, &Page::default()).unwrap();
    assert_eq!(rows["items"][0]["reason"], "owner_disabled");
    assert!(!rows.to_string().contains("private prompt"));
}
#[test]
fn restart_revalidates_the_native_executable_on_replay() {
    let f = Fixture::new();
    let original = build();
    f.add("claude", "a");
    let r = req(&f, "claude", &[], &original);
    let first = launch(&f.store, &original, &r).unwrap();
    let resume = req(&f, "claude", &["--resume", &first.argv[1]], &original);
    launch(&f.store, &original, &resume).unwrap();
    let mut changed = original.clone();
    changed.bin = f.root.join("other-version");
    std::fs::write(&changed.bin, "new native installation").unwrap();
    changed.fingerprint = stamp(&changed.bin);
    let reopened =
        ccpd::store::Store::open(&ccpd::store::Store::user_db_path(&f.root.join("state"))).unwrap();
    for request in [&r, &resume] {
        assert_eq!(
            launch(&reopened, &changed, request).unwrap_err().1,
            "stale_plan"
        );
    }
    let unverified = Build {
        supported: false,
        ..original
    };
    assert_eq!(
        launch(&reopened, &unverified, &resume).unwrap_err().1,
        "stale_plan"
    );
}

#[test]
fn replay_preserves_a_denied_workspace_error() {
    let f = Fixture::new();
    let b = build();
    let request = req(&f, "codex", &["-C", "missing"], &b);
    for _ in 0..2 {
        assert_eq!(launch(&f.store, &b, &request).unwrap_err().1, "bad_cwd");
    }
}

#[test]
fn replay_does_not_follow_a_redirected_workspace() {
    let f = Fixture::new();
    let b = build();
    let c = f.add("codex", "a");
    let alias = f.root.join("work");
    std::os::unix::fs::symlink(&f.root, &alias).unwrap();
    let request = req(
        &f,
        "codex",
        &["-C", "work", "exec", "--skip-git-repo-check"],
        &b,
    );
    launch(&f.store, &b, &request).unwrap();
    std::fs::remove_file(&alias).unwrap();
    std::os::unix::fs::symlink(&c.home, alias).unwrap();
    assert_eq!(launch(&f.store, &b, &request).unwrap_err().1, "stale_plan");
}

#[test]
fn simultaneous_new_chats_split_evenly_and_survive_reopen() {
    let f = Fixture::new();
    let a = f.add("claude", "a");
    f.add("claude", "b");
    let exe = build();
    std::thread::scope(|s| {
        let jobs = (0..20)
            .map(|_| s.spawn(|| launch(&f.store, &exe, &req(&f, "claude", &[], &exe)).unwrap()))
            .collect::<Vec<_>>();
        assert_eq!(
            jobs.into_iter()
                .map(|h| h.join().unwrap())
                .filter(|p| p.config_id == a.id)
                .count(),
            10
        );
    });
    let reopened = ccpd::store::Store::open(&f.root.join("state/router.sqlite3")).unwrap();
    assert_eq!(
        launch(&reopened, &exe, &req(&f, "claude", &[], &exe))
            .unwrap()
            .config_id,
        a.id
    );
}

#[test]
fn failed_audit_insert_rolls_back_the_assignment_and_cursor() {
    let f = Fixture::new();
    let b = build();
    let a = f.add("claude", "a");
    f.store.db().unwrap().execute_batch(
        "CREATE TRIGGER broken_log BEFORE INSERT ON launches BEGIN SELECT RAISE(ABORT,'fixture'); END;"
    ).unwrap();
    let r = req(&f, "claude", &[], &b);
    assert!(launch(&f.store, &b, &r).is_err());
    assert!(
        f.store.page(true, &Page::default()).unwrap()["items"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    let db = f.store.db().unwrap();
    assert_eq!(
        db.query_row("SELECT cursor FROM tools WHERE tool='claude'", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        0
    );
    db.execute_batch("DROP TRIGGER broken_log").unwrap();
    drop(db);
    assert_eq!(launch(&f.store, &b, &r).unwrap().config_id, a.id);
}

#[test]
fn a_retry_cannot_resurrect_a_disabled_plan_or_change_the_native_arguments() {
    let f = Fixture::new();
    let b = build();
    let c = f.add("codex", "x");
    let r = req(&f, "codex", &["--", "--no-daemon"], &b);
    assert_eq!(launch(&f.store, &b, &r).unwrap().argv, r.argv);
    f.store
        .edit(c.id, &json!({"enabled":false,"revision":c.revision}))
        .unwrap();
    assert_eq!(launch(&f.store, &b, &r).unwrap_err().1, "stale_plan");
    let mut denied = req(&f, "codex", &[], &b);
    denied.override_names.push("CODEX_API_KEY".into());
    assert!(
        launch(&f.store, &b, &denied)
            .unwrap_err()
            .2
            .contains("CODEX_API_KEY")
    );
}
#[test]
fn direct_launches_cannot_claim_a_session_even_with_a_valid_ticket() {
    let f = Fixture::new();
    let exe = build();
    let a = f.add("codex", "a");
    f.add("codex", "b");
    let x = req(&f, "codex", &[], &exe);
    let y = req(
        &f,
        "codex",
        &["exec", "--json", "--skip-git-repo-check"],
        &exe,
    );
    assert!(launch(&f.store, &exe, &x).unwrap().argv.is_empty());
    assert_eq!(launch(&f.store, &exe, &y).unwrap().argv, y.argv);
    f.store
        .edit(a.id, &json!({"enabled":false,"revision":a.revision}))
        .unwrap();
    for r in [&y, &x] {
        let mut o = Observation {
            workspace: None,
            request_id: r.request_id.clone(),
            ticket: r.ticket.clone(),
            native_id: Uuid::new_v4().to_string(),
            event: "thread/started".into(),
            source: "app-server".into(),
        };
        assert!(observe(&f.store, &o).is_err());
        o.event = "thread/start".into();
        assert!(observe(&f.store, &o).is_err());
    }
    let log = f.store.page(false, &Page::default()).unwrap();
    for row in log["items"].as_array().unwrap() {
        assert_eq!(row["state"], "routed");
        assert!(row["native_id"].is_null());
    }
    assert_eq!(
        f.store.page(true, &Page::default()).unwrap()["items"],
        json!([])
    );
    assert!(!config(&f.store.db().unwrap(), a.id).unwrap().enabled);
}

#[test]
fn a_second_config_observing_an_owned_uuid_is_always_a_conflict() {
    let f = Fixture::new();
    let exe = build();
    let first = f.add("codex", "first");
    let other = f.add("codex", "other");
    let uid = Uuid::new_v4().to_string();
    for c in [&first, &other] {
        let r = req(&f, "codex", &["app-server"], &exe);
        assert_eq!(launch(&f.store, &exe, &r).unwrap().config_id, c.id);
        let o = Observation {
            workspace: None,
            request_id: r.request_id,
            ticket: r.ticket,
            native_id: uid.clone(),
            event: "thread/start".into(),
            source: "app-server".into(),
        };
        if c.id == first.id {
            observe(&f.store, &o).unwrap();
        } else {
            for _ in 0..2 {
                assert_eq!(observe(&f.store, &o).unwrap_err().1, "observation_conflict");
            }
        }
    }
    assert_eq!(
        f.store.page(true, &Page::default()).unwrap()["items"][0]["config_id"],
        first.id
    );
}

#[test]
fn a_replaced_default_account_directory_is_not_an_unset_default_or_a_new_registration() {
    let f = Fixture::new();
    let exe = build();
    let c = f.add("claude", "original");
    assert_eq!(
        launch(&f.store, &exe, &req(&f, "claude", &["--version"], &exe))
            .unwrap_err()
            .1,
        "no_current"
    );
    f.store.set_default_account("claude", Some(c.id)).unwrap();
    std::fs::rename(&c.home, f.root.join("backup")).unwrap();
    std::fs::create_dir(&c.home).unwrap();
    let op = req(&f, "claude", &["auth", "status"], &exe);
    for _ in 0..2 {
        assert_eq!(
            launch(&f.store, &exe, &op).unwrap_err().1,
            "current_missing"
        );
    }
    let log = f.store.page(false, &Page::default()).unwrap();
    assert_eq!(log["items"][0]["config_id"], c.id);
    let err = f
        .store
        .register(&json!({"tool":"claude","label":"replacement","home":c.home}))
        .unwrap_err();
    assert_eq!(err.1, "home_replaced");
    assert!(err.2.contains("new path"));
    for suffix in ["/", "//", "/./"] {
        let alias = format!("{}{suffix}", c.home.display());
        assert_eq!(
            f.store
                .register(&json!({"tool":"codex","label":"new","home":alias}))
                .unwrap_err()
                .1,
            "home_replaced"
        );
    }
}
