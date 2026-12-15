# Native Codex launches and saved-session discovery

Implementation plan, shipped on main in `13061ab`. Ordinary Codex TUI and exec choose a profile, execute the native client, and discover the IDs it actually saves. A filename proves where a thread was seen, not which startup created it or whether replay will succeed. See the README for release instructions and discovery limits.

## Contract

| Invocation | Proposed behavior |
| --- | --- |
| `ccp codex [args]`, `ccp codex exec …` | Native executable, caller's argv, cwd, terminal, streams, signals and exit status; selected `CODEX_HOME` and proxy. No CCP-created server, socket, `--remote`, injected `--cd`, or translated model setting. |
| `ccp codex resume <id>`, `ccp codex exec resume <id>` | Select the saved owner or refuse. Pass the original invocation to native Codex; don't inject `--no-daemon` just to observe it. |
| `ccp codex exec --ephemeral …` | Already direct. No assigned ID or file expected. |
| Explicit `ccp codex app-server` | Still a server, because the caller asked for one. Keep its existing stdio protocol/owner checks and successful `thread/start` observations. A file is not evidence of a successful protocol call. |
| Claude, AgY, account management | No new Claude scanner. Keep AgY's watcher and ACP bridge. Native app-server calls for Codex sign-in, quota and reset grants are separate from running a chat. |

List saved Codex thread IDs regardless of whether they came from a root chat, fork or subagent. Do not inspect transcript contents to classify them. Separate launches on one profile are allowed; never infer a startup association from timestamps. An explicitly requested, supported local flag should not be lost just because the old remote client could not accept it. This is not permission to override the selected profile or route to an arbitrary remote endpoint.

## 1. Discover persisted IDs

Reuse the event, reconciliation and owner-checking behavior in `src/agy/discovery.rs`, with provider-specific directory layouts and basename parsers. Don't generalize the ACP or launcher protocols to accomplish this. For pinned Codex 0.171.0:

- Active files live in `$CODEX_HOME/sessions/YYYY/MM/DD/`; archives use `$CODEX_HOME/archived_sessions/`. Accept only the pinned date/tree shapes, not a recursive crawl of the profile. Watch new date directories; attach a watch before enumerating their contents to cover creation races. Budget watches and scan entries; degrade to bounded reconciliation on watch limits, overflow, downtime or slow filesystems.
- Recognize `rollout-YYYY-MM-DDTHH-MM-SS-<thread-uuid>[_<rollout-uuid>].jsonl[.zst]`. Parse the whole basename, validate both IDs when present, and key by the **first** ID. A reverted thread can have multiple rollout generations; compression and archiving can give the same ID several paths in one profile.
- Only stat nonempty, regular, user-owned, single-link files via verified directory FDs. No symlinks, decompression, titles, prompts, JSONL reads, account tokens, or scanning outside registered profile roots. Codex defers creation: no file means no new file evidence yet. Existing files at first registration or restart may be discovered; call the timestamp *first seen*, not *created*.
- A watch event is a hint. Resolve unique ownership across registered profiles, including disabled ones; check identity on reopen. Never turn an unreadable or partly scanned competing root into proof of uniqueness. Persist candidate relative paths or an equivalent bounded lookup index so an exact resume need not walk years of rollouts on every launch. On a cache miss, perform a bounded targeted reconciliation, retry once, then report pending/not found/conflict as appropriate. Don't scan synchronously on ordinary new launches.

Native source, tag [rust-v0.171.0](https://github.com/openai/codex/tree/ccf9be8cc458bd6b8336fe84d68d8893f2691a5e): [filename grammar and stable ID](https://github.com/openai/codex/blob/ccf9be8cc458bd6b8336fe84d68d8893f2691a5e/codex-rs/rollout/src/rollout_file_name.rs#L10-L15), [compressed names](https://github.com/openai/codex/blob/ccf9be8cc458bd6b8336fe84d68d8893f2691a5e/codex-rs/rollout/src/compression.rs#L1394), [deferred persistence](https://github.com/openai/codex/blob/ccf9be8cc458bd6b8336fe84d68d8893f2691a5e/codex-rs/rollout/src/recorder.rs#L917), [dated and flat layouts](https://github.com/openai/codex/blob/ccf9be8cc458bd6b8336fe84d68d8893f2691a5e/codex-rs/rollout/src/recorder.rs#L1592).

## 2. Keep evidence separate from admission

Extend the current sessions schema in the next available migration (`src/store.rs`, `src/discovered_sessions.sql` is the prior migration). Preserve the unique tool/ID key, immutable owner, indexes, sequence, and existing rows. Permit Codex file evidence with null workspace and last-routed time:

    tool=codex, native_id=<thread UUID>, owner=<profile ID>,
    evidence=saved_file, saved_file_seen_ms=<observation time>,
    workspace=NULL, last_routed_ms=NULL

Another generation in the same profile is not a conflict. A second profile with the same ID is: never overwrite a historical owner, never rotate a resume. Keep the original record after pruning. Do not offer a different profile just because it has a matching filename. Distinguish a missing saved file, an unavailable home, a disabled owner, and conflicting evidence. Keep stronger protocol evidence if both sources agree; a historical protocol binding is not retroactively invalidated by the absence of a rollout file in the old layout.

In `src/routing.rs` and `web/app.js`, allow Codex terminal/exec resume on verified saved-file evidence. Preserve cross-client resume: `ccp codex app-server --for-session <id>` can select that same uniquely verified profile; the client must still send `thread/resume`, and native Codex can refuse. Selecting a profile is not a claim of a successful protocol call. Do not change AgY's separate rule that file evidence alone cannot authorize an ACP load. The Sessions copy action is `ccp codex resume <id>`, without a guessed `cd`. A new direct startup is routed with session **Unknown**, not **Pending**. Keep existing history and correct any AgY-specific assumptions in the shared Saved file UI.

## 3. Switch ordinary launches to native exec

In `src/bin/ccp.rs`, use the existing `NativeExec` path for ordinary Codex new/resume/exec once a valid profile plan is received. Retain the explicit app-server path in `src/bin/ccp/stdio.rs`. Remove the auxiliary socket, handshake, thread observer and remote argv reconstruction from `src/bin/ccp/codex.rs` for ordinary launches. Drop only remote-mode workarounds from `src/invocation.rs`: let native Codex handle repository checks and ordinary local flag semantics; keep ownership-sensitive selectors, profile/auth/storage overrides and external endpoints guarded.

Ship launcher and daemon together with an explicit protocol revision or required capability on both ends, so mixed versions fail clearly instead of launching an observer that the other end isn't expecting. Stop accepting observations from new direct launches; do not manufacture bindings for old unobserved tickets. Verify that native Codex keeps each daemon in its own profile. Accepted native behavior: an already-running TUI daemon may retain its proxy when that same profile's proxy changes. Document it; do not force `--no-daemon`, restart the daemon, or fall back to CCP's old server. Callers can pass native `--no-daemon` themselves.

## Release gates

1. Add watcher/migration fixtures and enable discovery first. Cover concurrent saves, new date directories, duplicate UUIDs across disabled/enabled profiles, revert suffixes, compressed/archived paths, pruning, stale events, thousands of filenames, a watch overflow/restart, changed directory identity, and preserved old observations. No write lock for repeatedly observed, unchanged files.
2. In `tests/test_launcher.py`, compare direct and wrapped fake-native argv, PID, cwd, terminal/streams and exit status. Assert no extra child/socket or `--remote`; model, sandbox, approval, image and delimiter arguments reach Codex as typed. Retain tests for explicit stdio servers, sticky resume and ephemeral exec.
3. In `tests/native/test_native.py`, repeat the existing isolated loopback tests with the real pinned binary. Exercise both an empty/disposable home and a reused profile with an existing native daemon, two distinct profiles/proxies, proxy change, TUI trust prompt/cancel, delayed save and immediate resume. No real accounts or provider calls. In the panel verify Saved file / Unknown and copy commands for both providers.
4. Run `CARGO_BUILD_JOBS=1 cargo test --locked`, the static launcher/service fixtures, and Chromium panel tests. Build a matched static pair, back up the router DB before upgrading, and restart the daemon explicitly. Rollback after a schema upgrade requires restoring the pre-upgrade backup alongside the old pair; do not downgrade the live schema in place.
