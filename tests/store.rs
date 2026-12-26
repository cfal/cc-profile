mod common;
use ccpd::store::{Page, config};
use common::Fixture;
use serde_json::json;

const V18_SETTINGS: &str = include_str!("fixtures/v18_settings.sql");

#[test]
fn each_agent_inherits_the_previous_mode_without_moving_its_cursor() {
    use ccpd::{
        protocol::RoutingMode::*,
        store::{Store, routing_mode},
        types::TOOLS,
    };
    for mode in [
        RoundRobin,
        Priority,
        MostRemaining,
        LeastRemaining,
        EarliestExpiryMostRemaining,
        EarliestExpiryLeastRemaining,
    ] {
        let f = Fixture::new();
        let path = f.root.join("state/router.sqlite3");
        {
            let db = f.store.db().unwrap();
            db.execute_batch(V18_SETTINGS).unwrap();
            db.execute("UPDATE settings SET routing_mode=?", [mode.name()])
                .unwrap();
            for (index, agent) in TOOLS.iter().enumerate() {
                db.execute(
                    "UPDATE tools SET cursor=? WHERE tool=?",
                    (index + 91, agent),
                )
                .unwrap();
            }
            db.execute_batch("PRAGMA user_version=18").unwrap();
        }
        let upgraded = Store::open(&path).unwrap();
        let db = upgraded.db().unwrap();
        for (index, agent) in TOOLS.iter().enumerate() {
            assert_eq!(routing_mode(&db, agent).unwrap(), mode);
            let cursor: usize = db
                .query_row("SELECT cursor FROM tools WHERE tool=?", [agent], |r| {
                    r.get(0)
                })
                .unwrap();
            assert_eq!(cursor, index + 91);
        }
        let settings = ccpd::store::panel_settings(&db).unwrap();
        assert_eq!(settings["hide_agy_claude_gpt_limits"], true);
        assert_eq!(settings["hide_names_in_dashboard"], false);
    }
}

#[test]
fn v18_preserves_all_session_evidence_and_allows_only_codex_threads_to_be_codex_listed() {
    let f = Fixture::new();
    {
        let db = f.store.db().unwrap();
        db.execute_batch(include_str!("../src/acp_listed_sessions.sql"))
            .unwrap();
        db.execute_batch(V18_SETTINGS).unwrap();
        db.execute_batch("PRAGMA user_version=17;
            INSERT INTO configs(id,tool,label,home,dev,ino,birth_ns) VALUES
              (1,'claude','c','/c',1,1,1),(2,'codex','x','/x',2,2,2),(3,'agy','a','/a',3,3,3);
            INSERT INTO sessions(tool,native_id,owner,evidence,workspace,bound_ms,last_routed_ms,tui_workspace,saved_file_seen_ms) VALUES
              ('claude','assigned',1,'assigned','/c',1,2,NULL,NULL),
              ('codex','observed',2,'observed','/x',3,4,NULL,5),
              ('codex','rollout',2,'saved_file',NULL,6,NULL,NULL,7),
              ('agy','dual',3,'observed','/acp',8,9,'/tui',10),
              ('agy','listed',3,'acp_listed','/list',11,NULL,NULL,NULL);
            UPDATE sqlite_sequence SET seq=98 WHERE name='sessions';").unwrap();
        assert!(
            db.execute(
                "INSERT INTO sessions(tool,native_id,owner,evidence,workspace,bound_ms)
            VALUES('codex','new',2,'codex_listed','/list',12)",
                []
            )
            .is_err()
        );
    }
    let before = f.store.page(true, &Page::default()).unwrap();
    let upgraded = ccpd::store::Store::open(&f.root.join("state/router.sqlite3")).unwrap();
    assert_eq!(upgraded.page(true, &Page::default()).unwrap(), before);
    let db = upgraded.db().unwrap();
    assert_eq!(
        db.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        22
    );
    let add = "INSERT INTO sessions(tool,native_id,owner,evidence,workspace,bound_ms) VALUES(?,'new',?,'codex_listed','/list',12)";
    for (tool, owner) in [("agy", 3), ("claude", 1), ("codex", 3)] {
        assert!(db.execute(add, rusqlite::params![tool, owner]).is_err());
    }
    db.execute(add, rusqlite::params!["codex", 2]).unwrap();
    assert_eq!(db.last_insert_rowid(), 99);
    let matched = "INSERT INTO sessions(tool,native_id,owner,evidence,workspace,bound_ms)
                   VALUES(?,'external',?,'name_match','/workspace',13)";
    assert!(db.execute(matched, rusqlite::params!["agy", 3]).is_err());
    for (tool, owner) in [("claude", 1), ("codex", 2)] {
        db.execute(matched, rusqlite::params![tool, owner]).unwrap();
    }
    assert!(db.execute("UPDATE sessions SET owner=owner", []).is_err());
    assert!(
        !db.prepare("PRAGMA foreign_key_check")
            .unwrap()
            .exists([])
            .unwrap()
    );
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM pragma_index_list('sessions')
        WHERE name IN ('sessions_page','sessions_tool','sessions_config')",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        3
    );
}

#[test]
fn v16_allows_native_agy_list_evidence_without_inventing_a_launch() {
    let f = Fixture::new();
    use std::os::unix::fs::DirBuilderExt;
    let home = f.root.join("agy-list");
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&home)
        .unwrap();
    let agy = f
        .store
        .register(&json!({"tool":"agy","label":"listed","home":home}))
        .unwrap();
    let codex = f.add("codex", "other");
    {
        let db = f.store.db().unwrap();
        db.execute_batch(V18_SETTINGS).unwrap();
        db.execute_batch(include_str!("../src/rollout_sessions.sql"))
            .unwrap();
        db.execute(
            "INSERT INTO sessions(tool,native_id,owner,evidence,workspace,bound_ms,last_routed_ms)
            VALUES('agy','old',?,'observed','/old',1,2)",
            [agy.id],
        )
        .unwrap();
        db.execute(
            "UPDATE sqlite_sequence SET seq=70 WHERE name='sessions'",
            [],
        )
        .unwrap();
    }
    let upgraded = ccpd::store::Store::open(&f.root.join("state/router.sqlite3")).unwrap();
    let db = upgraded.db().unwrap();
    let add = "INSERT INTO sessions(tool,native_id,owner,evidence,workspace,bound_ms) VALUES(?,'found',?,'acp_listed','/listed',3)";
    assert!(
        db.execute(add, rusqlite::params!["codex", codex.id])
            .is_err()
    );
    db.execute(add, rusqlite::params!["agy", agy.id]).unwrap();
    assert_eq!(db.last_insert_rowid(), 71);
    assert!(
        db.prepare("SELECT 1 FROM sessions WHERE native_id='found' AND last_routed_ms IS NULL")
            .unwrap()
            .exists([])
            .unwrap()
    );
    assert!(db.prepare("SELECT 1 FROM sessions WHERE native_id='old' AND last_routed_ms=2 AND evidence='observed'").unwrap().exists([]).unwrap());
    assert!(db.execute("UPDATE sessions SET owner=owner", []).is_err());
    assert!(
        !db.prepare("PRAGMA foreign_key_check")
            .unwrap()
            .exists([])
            .unwrap()
    );
}

#[test]
fn v15_keeps_protocol_history_and_retires_old_codex_tickets() {
    use ccpd::rollout::{Owner, probe};
    let f = Fixture::new();
    let a = f.add("codex", "original");
    let uid = uuid::Uuid::new_v4();
    {
        let db = f.store.db().unwrap();
        db.execute_batch(V18_SETTINGS).unwrap();
        db.execute_batch(include_str!("../src/discovered_sessions.sql"))
            .unwrap();
        db.execute_batch(
            "DROP TABLE rollout_paths; DROP TABLE rollout_dirs; PRAGMA user_version=14;",
        )
        .unwrap();
        db.execute(
            "INSERT INTO sessions(tool,native_id,owner,evidence,workspace,bound_ms,last_routed_ms)
            VALUES('codex',?,?,'observed','/verified',7,8)",
            rusqlite::params![uid.to_string(), a.id],
        )
        .unwrap();
        db.execute("INSERT INTO launches(request_id,tool,intent,state,reason,config_id,workspace,digest,ticket_digest,created_ms)
            VALUES('legacy','codex','new','pending','round_robin',?,'/never-associated',x'01',x'01',1)",[a.id]).unwrap();
        db.execute(
            "UPDATE sqlite_sequence SET seq=90 WHERE name='sessions'",
            [],
        )
        .unwrap();
    }
    let upgraded = ccpd::store::Store::open(&f.root.join("state/router.sqlite3")).unwrap();
    let archive = a.home.join("archived_sessions");
    let missing = probe(&upgraded, uid).unwrap();
    assert_eq!(
        upgraded.write(|db| missing.resolve(db)).unwrap(),
        Owner::Missing
    );
    std::fs::create_dir(&archive).unwrap();
    std::fs::write(
        archive.join(format!("rollout-2024-03-01T00-00-00-{uid}.jsonl.zst")),
        b"x",
    )
    .unwrap();
    let found = probe(&upgraded, uid).unwrap();
    assert_eq!(
        upgraded.write(|db| found.resolve(db)).unwrap(),
        Owner::Unique(a.id)
    );
    {
        let db = upgraded.db().unwrap();
        assert!(db.prepare("SELECT 1 FROM launches WHERE state='unobserved' AND reason='router_upgraded' AND native_id IS NULL").unwrap().exists([]).unwrap());
        assert!(db.execute("UPDATE sessions SET owner=owner", []).is_err());
        assert!(
            !db.prepare("PRAGMA foreign_key_check")
                .unwrap()
                .exists([])
                .unwrap()
        );
    }
    let page = upgraded.page(true, &Page::default()).unwrap();
    let r = &page["items"][0];
    assert_eq!(page["items"].as_array().unwrap().len(), 1);
    assert_eq!(
        (
            &r["evidence"],
            &r["workspace"],
            &r["last_routed_ms"],
            &r["bound_ms"]
        ),
        (
            &json!("observed"),
            &json!("/verified"),
            &json!(8),
            &json!(7)
        )
    );
    assert!(r["saved_file_seen_ms"].is_number());
    let db = upgraded.db().unwrap();
    db.execute("INSERT INTO sessions(tool,native_id,owner,evidence,bound_ms) VALUES('codex','new',?,'saved_file',9)",[a.id]).unwrap();
    assert!(db.last_insert_rowid() > 90);
}

#[test]
fn discovery_upgrade_preserves_verified_evidence_workspaces_and_sequence() {
    let f = Fixture::new();
    {
        let db = f.store.db().unwrap();
        db.execute_batch(include_str!("../src/saved_file_sessions.sql"))
            .unwrap();
        db.execute_batch(V18_SETTINGS).unwrap();
        db.execute_batch("
            ALTER TABLE sessions ADD COLUMN tui_workspace TEXT;
            INSERT INTO configs(id,tool,label,home,dev,ino,birth_ns) VALUES(42,'agy','old','/offline',1,2,3);
            INSERT INTO sessions(tool,native_id,owner,evidence,workspace,tui_workspace,bound_ms,last_routed_ms)
            VALUES('agy','dual',42,'observed','/acp','/tui',7,8),('agy','file',42,'saved_file','/first','/last',9,10);
            UPDATE sqlite_sequence SET seq=90 WHERE name='sessions'; PRAGMA user_version=12;").unwrap();
    }
    let upgraded = ccpd::store::Store::open(&f.root.join("state/router.sqlite3")).unwrap();
    let rows = upgraded.page(true, &Page::default()).unwrap();
    let (file, dual) = (&rows["items"][0], &rows["items"][1]);
    assert_eq!(file["saved_file_seen_ms"], 9);
    assert_eq!(file["workspace"], "/first");
    assert_eq!(file["tui_workspace"], "/last");
    assert_eq!(dual["workspace"], "/acp");
    assert_eq!(dual["tui_workspace"], "/tui");
    assert_eq!(dual["evidence"], "observed");
    assert_eq!(dual["last_routed_ms"], 8);
    let db = upgraded.db().unwrap();
    db.execute("INSERT INTO sessions(tool,native_id,owner,evidence,bound_ms) VALUES('agy','new',42,'saved_file',11)",[]).unwrap();
    assert_eq!(db.last_insert_rowid(), 91);
    assert!(db.execute("UPDATE sessions SET owner=42", []).is_err());
    assert!(
        db.execute(
            "UPDATE sessions SET evidence='observed' WHERE native_id='new'",
            []
        )
        .is_err()
    );
}

#[test]
fn reset_offers_upgrade_without_touching_profiles_and_keep_uncertain_attempts() {
    let f = Fixture::new();
    let c = f.add("codex", "work");
    f.store.db().unwrap().execute_batch(V18_SETTINGS).unwrap();
    f.store
        .db()
        .unwrap()
        .execute_batch("DROP TABLE reset_grants; PRAGMA user_version=11")
        .unwrap();
    let upgraded = ccpd::store::Store::open(&f.root.join("state/router.sqlite3")).unwrap();
    let db = upgraded.db().unwrap();
    assert_eq!(config(&db, c.id).unwrap().revision, c.revision);
    for (handle, key) in [("pending", Some("key")), ("unconfirmed", None)] {
        db.execute("INSERT INTO reset_grants(handle,config_id,profile,account,credit,details,seen_ms,attempt) VALUES(?,?,'p','a','c','d',0,?)",
            rusqlite::params![handle,c.id,key]).unwrap();
    }
    drop(db);
    upgraded.prune().unwrap();
    let db = upgraded.db().unwrap();
    assert_eq!(
        db.query_row("SELECT group_concat(handle) FROM reset_grants", [], |r| {
            r.get::<_, String>(0)
        })
        .unwrap(),
        "pending"
    );
}

#[test]
fn directory_identity_is_compatible_with_existing_native_databases() {
    use std::os::unix::fs::MetadataExt;
    let f = Fixture::new();
    let c = f.add("claude", "work");
    let metadata = std::fs::symlink_metadata(&c.home).unwrap();
    assert_eq!((c.dev, c.ino), (metadata.dev(), metadata.ino()));
    #[cfg(target_env = "gnu")]
    {
        let native_birth = metadata
            .created()
            .unwrap()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap();
        let stored: i64 = f
            .store
            .db()
            .unwrap()
            .query_row("SELECT birth_ns FROM configs WHERE id=?", [c.id], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(stored as u128, native_birth.as_nanos());
    }
}

#[test]
fn upgrades_pin_creation_time_without_rebinding_a_missing_home() {
    let f = Fixture::new();
    let c = f.add("claude", "present");
    let offline = f.add("codex", "offline");
    std::fs::rename(&offline.home, f.root.join("original")).unwrap();
    f.store
        .db()
        .unwrap()
        .execute_batch("ALTER TABLE launches DROP COLUMN rejected_option; DROP TABLE settings; ALTER TABLE configs DROP COLUMN priority;
            DROP INDEX config_identity; ALTER TABLE configs DROP COLUMN birth_ns; ALTER TABLE configs ADD COLUMN observer_stamp TEXT;
            PRAGMA user_version=2;")
        .unwrap();
    let open = || ccpd::store::Store::open(&f.root.join("state/router.sqlite3")).unwrap();
    let upgraded = open();
    assert!(config(&upgraded.db().unwrap(), c.id).unwrap().present());
    assert!(
        !config(&upgraded.db().unwrap(), offline.id)
            .unwrap()
            .present()
    );
    let registration = json!({"tool":"codex","label":"second","home":f.root.join("original")});
    assert_eq!(
        upgraded.register(&registration).unwrap_err().1,
        "legacy_home"
    );
    std::fs::rename(f.root.join("original"), &offline.home).unwrap();
    assert!(config(&open().db().unwrap(), offline.id).unwrap().present());
    // Deterministic even on filesystems that don't immediately recycle a deleted inode.
    upgraded
        .db()
        .unwrap()
        .execute("UPDATE configs SET birth_ns=birth_ns-1 WHERE id=?", [c.id])
        .unwrap();
    assert!(!config(&open().db().unwrap(), c.id).unwrap().present());
}

#[test]
fn a_conflicting_legacy_pin_never_prevents_opening_the_router() {
    let f = Fixture::new();
    let owner = f.add("codex", "owner");
    let db = f.store.db().unwrap();
    // An early v4 registration recorded this identity while the legacy home was offline.
    let birth: i64 = db
        .query_row("SELECT birth_ns FROM configs WHERE id=?", [owner.id], |r| {
            r.get(0)
        })
        .unwrap();
    db.execute("UPDATE configs SET birth_ns=NULL WHERE id=?", [owner.id])
        .unwrap();
    db.execute("INSERT INTO configs(tool,label,home,dev,ino,birth_ns) SELECT tool,'second',?,dev,ino,? FROM configs WHERE id=?",
        rusqlite::params![f.root.join("moved").to_str(),birth,owner.id]).unwrap();
    let second = db.last_insert_rowid();
    drop(db);
    let store = ccpd::store::Store::open(&f.root.join("state/router.sqlite3")).unwrap();
    assert!(!config(&store.db().unwrap(), owner.id).unwrap().present());
    std::fs::rename(&owner.home, f.root.join("moved")).unwrap();
    assert!(config(&store.db().unwrap(), second).unwrap().present());
}

#[test]
fn default_account_is_per_provider_and_disable_does_not_elect_a_replacement() {
    let f = Fixture::new();
    let a = f.add("claude", "a");
    let b = f.add("claude", "b");
    let c = f.add("codex", "c");
    f.store.set_default_account("claude", Some(a.id)).unwrap();
    f.store.set_default_account("codex", Some(c.id)).unwrap();
    assert!(
        f.store
            .edit(a.id, &json!({"revision":a.revision,"enabled":false}))
            .is_err()
    );
    let rev = config(&f.store.db().unwrap(), a.id).unwrap().revision;
    f.store
        .edit(a.id, &json!({"revision":rev,"enabled":false}))
        .unwrap();
    let db = f.store.db().unwrap();
    for id in [a.id, b.id] {
        assert!(!config(&db, id).unwrap().is_default_account);
    }
    assert!(config(&db, c.id).unwrap().is_default_account);
}
#[test]
fn a_reused_inode_at_a_new_path_can_be_registered_without_inheriting_the_owner() {
    let f = Fixture::new();
    let original = f.add("claude", "old");
    let next = f.root.join("replacement");
    std::fs::rename(&original.home, &next).unwrap();
    f.store
        .db()
        .unwrap()
        .execute(
            "UPDATE configs SET birth_ns=birth_ns-1 WHERE id=?",
            [original.id],
        )
        .unwrap();
    let new = f
        .store
        .register(&json!({"tool":"claude","label":"new","home":next}))
        .unwrap();
    assert_ne!(new.id, original.id);
    let reopened = ccpd::store::Store::open(&f.root.join("state/router.sqlite3")).unwrap();
    let db = reopened.db().unwrap();
    assert!(!config(&db, original.id).unwrap().present());
    assert!(config(&db, new.id).unwrap().present());
    assert_eq!(
        db.query_row("PRAGMA foreign_keys", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        1
    );
}

#[test]
fn adding_agy_preserves_existing_owners_cursors_and_quota_cache() {
    let f = Fixture::new();
    let path = f.root.join("state/v6.sqlite3");
    let db = rusqlite::Connection::open(&path).unwrap();
    db.execute_batch(include_str!("../src/schema.sql")).unwrap();
    db.execute_batch(include_str!("../src/panel_password.sql"))
        .unwrap();
    db.execute_batch("ALTER TABLE configs ADD COLUMN birth_ns INTEGER;")
        .unwrap();
    db.execute_batch(include_str!("../src/directory_identity.sql"))
        .unwrap();
    db.execute_batch("ALTER TABLE configs DROP COLUMN observer_stamp;
        PRAGMA user_version=6;
        INSERT INTO configs(id,tool,label,home,dev,ino,birth_ns,enabled,current,revision,proxy_mode,proxy_url)
            VALUES(42,'codex','existing','/offline/home',1,2,3,1,1,4,'custom','http://saved:3128/');
        UPDATE sqlite_sequence SET seq=50 WHERE name='configs';
        UPDATE tools SET cursor=42 WHERE tool='codex';
        INSERT INTO sessions(tool,native_id,owner,evidence,workspace,bound_ms,last_routed_ms)
            VALUES('codex','existing-id',42,'observed','/ws',1,1);
        UPDATE sqlite_sequence SET seq=90 WHERE name='sessions';
        INSERT INTO quota_cache(config_id,revision,attempt_ms,retry_ms,failures,status,stamp,snapshot)
            VALUES(42,4,1,0,0,'ok','original','{}');").unwrap();
    drop(db);
    let upgraded = ccpd::store::Store::open(&path).unwrap();
    let db = upgraded.db().unwrap();
    let c = config(&db, 42).unwrap();
    assert!(c.enabled && c.is_default_account);
    assert_eq!(c.revision, 4);
    assert_eq!(c.priority, 0);
    assert_eq!(
        ccpd::store::routing_mode(&db, "codex").unwrap().name(),
        "earliest_expiry_most_remaining"
    );
    assert_eq!(c.proxy_url.as_deref(), Some("http://saved:3128/"));
    assert!(
        db.prepare(
            "SELECT 1 FROM sessions s JOIN quota_cache q ON s.owner=q.config_id
        JOIN tools t ON t.tool=s.tool AND t.cursor=s.owner
        WHERE s.native_id='existing-id' AND s.owner=42 AND q.stamp='original'"
        )
        .unwrap()
        .exists([])
        .unwrap()
    );
    db.execute(
        "INSERT INTO configs(tool,label,home,dev,ino,birth_ns) VALUES('agy','new','/new',1,3,4)",
        [],
    )
    .unwrap();
    assert_eq!(db.last_insert_rowid(), 51);
    db.execute(
        "INSERT INTO sessions(tool,native_id,owner,evidence,workspace,bound_ms,last_routed_ms)
        VALUES('agy','new-uuid',51,'saved_file','/ws',2,2)",
        [],
    )
    .unwrap();
    assert_eq!(db.last_insert_rowid(), 91);
    assert!(
        !db.prepare("PRAGMA foreign_key_check")
            .unwrap()
            .exists([])
            .unwrap()
    );
}

#[test]
fn upgrading_an_old_tui_startup_does_not_create_a_mapping() {
    let f = Fixture::new();
    f.store.db().unwrap().execute_batch(V18_SETTINGS).unwrap();
    f.store.db().unwrap().execute_batch(
        "INSERT INTO configs(id,tool,label,home,dev,ino,birth_ns) VALUES(42,'agy','old','/offline',1,2,3);
         INSERT INTO launches(request_id,tool,intent,state,reason,native_id,config_id,workspace,digest,ticket_digest,created_ms)
           VALUES('old','agy','tui_resume','routed','sticky','legacy-id',42,'/work',x'01',x'01',1);
         PRAGMA user_version=9;",
    ).unwrap();
    let upgraded = ccpd::store::Store::open(&f.root.join("state/router.sqlite3")).unwrap();
    assert_eq!(
        upgraded.page(false, &Page::default()).unwrap()["items"][0]["mapped"],
        false
    );
    assert_eq!(
        upgraded.page(true, &Page::default()).unwrap()["items"],
        json!([])
    );
}

#[test]
fn unsupported_config_schema_is_not_rewritten() {
    let f = Fixture::new();
    let path = f.root.join("state/unsupported.sqlite3");
    let db = rusqlite::Connection::open(&path).unwrap();
    db.execute_batch(
        "CREATE TABLE configs(http_proxy TEXT, https_proxy TEXT);
        INSERT INTO configs VALUES('http://one','http://two'); PRAGMA user_version=5;",
    )
    .unwrap();
    assert_eq!(ccpd::store::Store::open(&path).err().unwrap().1, "schema");
    assert_eq!(
        db.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        5
    );
    assert!(
        db.prepare(
            "SELECT 1 FROM configs WHERE http_proxy='http://one' AND https_proxy='http://two'"
        )
        .unwrap()
        .exists([])
        .unwrap()
    );
}

#[test]
fn proxy_secrets_are_write_only_and_canonical_aliases_are_rejected() {
    let f = Fixture::new();
    let a = f.add("claude", "work");
    f.store
        .db()
        .unwrap()
        .execute("UPDATE configs SET home=home||'/' WHERE id=?", [a.id])
        .unwrap();
    let read = config(&f.store.db().unwrap(), a.id).unwrap();
    assert!(read.present());
    assert_eq!(
        ccpd::native::env_patch(&read).0["CLAUDE_CONFIG_DIR"],
        a.home.to_str().unwrap()
    );
    let v=f.store.edit(a.id,&json!({"revision":a.revision,"proxy_mode":"custom","proxy_url":"http://user:secret@proxy:8080"})).unwrap();
    let (set, unset) = ccpd::native::env_patch(&v);
    for name in ["HTTP_PROXY", "http_proxy", "HTTPS_PROXY", "https_proxy"] {
        assert_eq!(set[name], "http://user:secret@proxy:8080/");
    }
    assert!(unset.contains(&"ALL_PROXY".to_owned()));
    assert!(!v.public().to_string().contains("secret"));
    assert_eq!(v.public()["proxy_url"]["credentials_saved"], true);
    assert!(
        f.store
            .edit(
                a.id,
                &json!({"revision":v.revision,"proxy_url":"socks5://proxy"})
            )
            .is_err()
    );
    let alias = f.root.join("current");
    std::os::unix::fs::symlink(&a.home, &alias).unwrap();
    assert!(
        f.store
            .register(&json!({"tool":"codex","label":"alias","home":alias}))
            .is_err()
    );
}
#[test]
fn immutable_owners_and_keyset_pages_survive_new_insertions() {
    let f = Fixture::new();
    let a = f.add("claude", "a");
    let b = f.add("claude", "b");
    let insert = |i: i32| {
        f.store.write(|db|{db.execute("INSERT INTO sessions(tool,native_id,owner,evidence,workspace,bound_ms,last_routed_ms) VALUES('claude',?,?,'assigned','/ws',1,1)",rusqlite::params![format!("id-{i}"),a.id])?;Ok(())}).unwrap()
    };
    for i in 0..60 {
        insert(i);
    }
    let first = f.store.page(true, &Page::default()).unwrap();
    insert(60);
    let second = f
        .store
        .page(
            true,
            &Page {
                before: first["next_cursor"].as_i64(),
                ..Page::default()
            },
        )
        .unwrap();
    assert_eq!(first["items"][24]["seq"], 36);
    assert_eq!(second["items"][0]["seq"], 35);
    assert!(
        f.store
            .db()
            .unwrap()
            .execute("UPDATE sessions SET owner=?", [b.id])
            .is_err()
    );
}

#[test]
fn explicit_resume_and_filtered_pages_have_indexed_access_at_scale() {
    let f = Fixture::new();
    let a = f.add("claude", "many");
    let db = f.store.db().unwrap();
    db.execute(
        "WITH RECURSIVE nums(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM nums WHERE x<100000)
        INSERT INTO sessions(tool,native_id,owner,evidence,workspace,bound_ms,last_routed_ms)
        SELECT 'claude',printf('60000000-0000-4000-8000-%012d',x),?,'assigned','/ws',0,0 FROM nums",
        [a.id],
    )
    .unwrap();
    for q in [
        "SELECT owner FROM sessions WHERE tool='claude' AND native_id='60000000-0000-4000-8000-000000000002'",
        "SELECT seq FROM sessions WHERE tool='claude' AND owner=1 AND seq<99000 ORDER BY seq DESC LIMIT 26",
    ] {
        let plan: String = db
            .query_row(&format!("EXPLAIN QUERY PLAN {q}"), [], |r| r.get(3))
            .unwrap();
        assert!(plan.contains("SEARCH sessions USING"), "{plan}");
    }
}

#[test]
fn routing_state_cannot_be_registered_as_a_vendor_home() {
    let f = Fixture::new();
    assert!(
        f.store
            .register(&json!({"tool":"claude","label":"wrong","home":f.root.join("state")}))
            .is_err()
    );
}

#[test]
fn admission_settings_and_priority_are_constrained_in_sql() {
    let f = Fixture::new();
    let c = f.add("codex", "one");
    let db = f.store.db().unwrap();
    for priority in ["-1", "101", "0.5", "'bad'", "NULL"] {
        assert!(
            db.execute(
                &format!("UPDATE configs SET priority={priority} WHERE id=?"),
                [c.id]
            )
            .is_err()
        );
    }
    assert!(
        db.execute("UPDATE tools SET routing_mode='unsupported'", [])
            .is_err()
    );
    assert!(db.execute("INSERT INTO settings VALUES(2,1)", []).is_err());
    assert_eq!(config(&db, c.id).unwrap().priority, 0);
}

#[test]
fn v13_keeps_each_stored_routing_mode_and_accepts_split_expiry_after_upgrade() {
    use ccpd::{
        protocol::RoutingMode::*,
        store::{Store, routing_mode},
    };
    for choice in [RoundRobin, MostRemaining, LeastRemaining, Priority] {
        let f = Fixture::new();
        let path = f.root.join("state/router.sqlite3");
        {
            let db = f.store.db().unwrap();
            db.execute_batch("ALTER TABLE launches DROP COLUMN rejected_option; DROP TABLE settings;
                CREATE TABLE settings(id INTEGER PRIMARY KEY CHECK(id=1), routing_mode TEXT NOT NULL
                    CHECK(routing_mode IN ('round_robin','most_remaining','least_remaining','priority')));
                PRAGMA user_version=13;").unwrap();
            db.execute("INSERT INTO settings VALUES(1,?)", [choice.name()])
                .unwrap();
        }
        let upgraded = Store::open(&path).unwrap();
        assert_eq!(
            routing_mode(&upgraded.db().unwrap(), "codex").unwrap(),
            choice
        );
        upgraded
            .set_routing_mode(EarliestExpiryLeastRemaining)
            .unwrap();
        drop(upgraded);
        assert_eq!(
            routing_mode(&Store::open(&path).unwrap().db().unwrap(), "codex").unwrap(),
            EarliestExpiryLeastRemaining
        );
    }
}

#[test]
fn v17_maps_only_the_active_legacy_expiry_or_missing_setting_not_old_launches() {
    use ccpd::store::{Store, routing_mode};
    for old in [None, Some("earliest_expiry")] {
        let f = Fixture::new();
        let path = f.root.join("state/router.sqlite3");
        {
            let db = f.store.db().unwrap();
            db.execute_batch(V18_SETTINGS).unwrap();
            db.execute("DELETE FROM settings", []).unwrap();
            db.execute_batch(include_str!("../src/earliest_expiry.sql"))
                .unwrap();
            if let Some(old) = old {
                db.execute("INSERT INTO settings VALUES(1,?)", [old])
                    .unwrap();
            }
            db.execute_batch("INSERT INTO launches(request_id,tool,intent,state,reason,workspace,digest,ticket_digest,created_ms)
                VALUES('old','codex','new','routed','earliest_expiry','/ws',x'01',x'01',1);
                PRAGMA user_version=16;").unwrap();
        }
        let upgraded = Store::open(&path).unwrap();
        let db = upgraded.db().unwrap();
        assert_eq!(
            routing_mode(&db, "codex").unwrap().name(),
            "earliest_expiry_most_remaining"
        );
        assert_eq!(
            db.query_row(
                "SELECT reason FROM launches WHERE request_id='old'",
                [],
                |r| r.get::<_, String>(0)
            )
            .unwrap(),
            "earliest_expiry"
        );
        assert!(
            db.execute("UPDATE tools SET routing_mode='earliest_expiry'", [])
                .is_err()
        );
    }
}
