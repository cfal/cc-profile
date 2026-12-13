# Custom provider routing for Claude and Codex

**Decision record · 2026-12-13 · Linux**

Implemented and tested in the CCP working tree based on `7e2beb3`. The installed launchers were left unchanged during verification.

## Decision

Keep one provider-named launcher per CLI. When the caller supplies a supported external endpoint, `ccp` executes the native CLI directly in the caller's environment. For subscription chats, `ccpd` continues to select and validate the account. A failed launch on either path never retries on the other.

| Input to the launcher | Result |
|---|---|
| Claude with a recognized invocation and an HTTP(S) `ANTHROPIC_BASE_URL` | Direct, with optional `ANTHROPIC_AUTH_TOKEN` or `ANTHROPIC_API_KEY` |
| Codex stdio `app-server` or `exec --ephemeral` with a matching custom provider definition | Direct, including Garcon's background queries |
| Ordinary subscription launch | Existing managed route, including deferred Codex thread binding |
| Credential alone, or `OPENAI_BASE_URL` without a provider definition | Existing refusal for nonempty overrides |
| Catalog alone, incomplete provider pair, unsupported options or conflicting identity/storage override | No bypass. Existing managed validation rejects the unsupported request |
| `ccp login <profile-id>`, CCP-specific `--for-session` or Antigravity | Managed rules always apply |

This design does not implement inference, translate credentials, inspect transcripts, infer endpoints from home directories, or select a provider from a prompt. No Garcon change, account migration, new setting, daemon API, socket version, database field or background task is required.

## Failure that prompted the change

Garcon used the same executable for subscription and custom chats. With no binary override, the executor resolved `claude` and `codex` on PATH to CCP links. Host-only probes could succeed even while chat startup failed.

* Claude supplied its endpoint correctly. The launcher reported nonempty override **names** to the daemon. [`choose` in routing.rs](../src/routing.rs) returned `identity_override` before selecting an account. Startup metadata showed 15 new launches and two resumes denied with no account. A disposable two-account reproduction confirmed the child never started, even with the URL alone.
* Codex supplied nested provider settings as `--config` operands. [The managed argument parser](../src/invocation.rs) permits only specific feature and ephemeral query settings. It rejected provider definitions. Checking only environment variables would miss Garcon's named providers.

## Why Codex 0.177.4 ignored OPENAI_BASE_URL

The [release tag](https://github.com/openai/codex/releases/tag/rust-v0.177.4) resolves to `50c90d2e9294930c2a5ee77eb106498f1e2a096e`. The following links pin that revision.

1. [The configuration loader][load] reads `cfg.openai_base_url`, drops an empty value, constructs the built-in providers, merges user definitions and resolves the selected provider. It defaults to `openai` in an unrestricted clean home.
2. [The provider][url] uses its configured base URL if present. Otherwise it chooses a default by authentication mode. The API-key default is `https://api.openai.com/v1`. [The network proxy][broker] uses uppercase `OPENAI_BASE_URL` as context for credential handling. That code does not set the model provider's inference URL. Changing `HTTP_PROXY` or `HTTPS_PROXY` changes how a connection travels, not the selected model endpoint.
3. For the **native binary** with the built-in `openai` provider, set lowercase `openai_base_url` at the top of `$CODEX_HOME/config.toml` or pass a process-local override. [Upstream's CLI test][upstream-test] verifies the resulting `/v1/responses` path. [Project-local config][project] cannot choose these routing keys. [Managed provider policy][policy] can remove local overrides.
4. The [built-in provider][builtin] retains OpenAI authentication and WebSocket support. Changing its address alone does not define independent credentials. [`exec`][exec-auth] enables `CODEX_API_KEY` for serving requests. [Standalone `app-server`][server-auth] initializes its auth manager with that option disabled. In a clean home, [`exec` can proceed without a login][preflight] when the base URL is overridden. A request reaching the right URL therefore proves nothing about successful authentication.

Equivalent **native-only** settings for a disposable test home follow. Use one form. The loopback address is illustrative. Use a trusted endpoint and an isolated home, since the built-in provider may use existing login material.

```toml
# $CODEX_HOME/config.toml, before any table headers
openai_base_url = "http://127.0.0.1:8080/v1"
```

```sh
"$NATIVE_CODEX" exec --ephemeral --skip-git-repo-check \
  -c 'openai_base_url="http://127.0.0.1:8080/v1"' 'fixture'
```

Neither form is a CCP bypass signal. **Do not automatically convert `OPENAI_BASE_URL` to `-c openai_base_url=…`.** That would redirect a built-in provider while retaining its authentication behavior. For Garcon, use a named Responses-compatible endpoint with credentials scoped to that provider.

## Garcon launch contract

Verified against executor revision `6005227c755bf3d08829458f872b4016593013e9` and the relevant adapter code in checkout `c9aef95e84`. Garcon resolves the selected endpoint and credential on each start or cold resume. The caller's home must be kept separate from managed account directories.

### Claude

[The adapter][claude] uses the Anthropic Messages URL, puts a nonempty provider credential in `ANTHROPIC_AUTH_TOKEN`, clears `ANTHROPIC_API_KEY` and sets the subagent model and force flag. [The spawn code][claude-launch] passes the main model via `--model`. A representative child environment and argv are shown below. Fixture values are synthetic.

```sh
ANTHROPIC_BASE_URL=http://127.0.0.1:8080/anthropic \
ANTHROPIC_AUTH_TOKEN=fixture-only ANTHROPIC_API_KEY='' \
CLAUDE_CODE_SUBAGENT_MODEL=model-x CLAUDE_CODE_SUBAGENT_MODEL_FORCE=1 \
ccp claude --print --verbose --input-format stream-json --output-format stream-json \
  --model model-x --session-id=12345678-1234-4234-9234-123456789abc -p ''
```

A cold reconnect replaces `--session-id` with `--resume` and the same UUID. A one-shot can explicitly request `--no-session-persistence`. Direct execution preserves the caller's flags. The managed path still inserts its own persistence controls where applicable.

### Codex

[Garcon's endpoint builder][codex] selects a provider for an OpenAI-compatible endpoint advertising Responses support. It supplies the credential through a generated variable named by `env_key` and nonempty header values through `env_http_headers`. [Native provider authentication][bearer] reads that [nonempty variable][key] for bearer auth. If `env_key` is declared but missing, the turn fails. For a gateway that needs no bearer token Garcon can omit `env_key`. [Provider auth resolution][resolution] then permits unauthenticated requests for this configuration.

```sh
GARCON_CODEX_PROVIDER_API_KEY_X=fixture-only \
ccp codex app-server --listen stdio:// \
  --config 'model_provider="garcon_x"' \
  --config 'model_providers={garcon_x = {name = "Fixture", base_url = "http://127.0.0.1:8080/v1", wire_api = "responses", requires_openai_auth = false, supports_websockets = false, env_key = "GARCON_CODEX_PROVIDER_API_KEY_X"}}'
```

[Interactive clients][client] also send feature flags and a model catalog path. [Single queries][single] use `exec --ephemeral` with the same provider pair, potentially in a different order relative to the catalog. Garcon's [host auth status][host] can label a host with `OPENAI_BASE_URL` as external even though native inference continues to use its default URL. Select a named endpoint in Garcon when using the CCP links.

## Implementation and invariants

1. **Classify the actual options.** [`parse_invocation` and `parse_stdio`](../src/invocation.rs) share the managed grammar with an optional collector. The daemon passes `None`. The launcher calls [`codex_external_endpoint`](../src/invocation/endpoint.rs). A quick scan skips full parsing when the provider table is absent. Only the option parser can accept a provider definition. The `toml` dependency in [Cargo.toml](../Cargo.toml) parses only the supplied entries. No config file reads or network lookups are needed to infer a provider.
2. **Require positive selection.** Each of `model_provider`, `model_providers` and optional string `model_catalog_json` may occur once. The nonempty selected ID must differ from `openai` and match the only table entry. Both CLIs require an explicit HTTP(S) URL with a host. Reject embedded credentials and syntax that the URL parser would silently repair. For Codex also require the Boolean `requires_openai_auth = false`. Native Codex validates the remaining provider details. An endpoint-like prompt or option value cannot opt in. CCP's `--stdio` shorthand and `--for-session` cannot pass through as native options.
3. **Dispatch before account selection.** [`run` and `direct_endpoint`](../src/bin/ccp.rs) resolve the real executable, skip launcher aliases and consider only ordinary launches. Among CCP's recognized overrides, Claude permits its base URL, API key and auth token. Codex permits `OPENAI_BASE_URL`, `OPENAI_API_KEY` and `CODEX_API_KEY` only alongside the validated provider pair. All other recognized overrides prevent the bypass. The essential dispatch is:

```rust
if login_profile.is_none() && direct_endpoint(tool, &argv, &cwd, &override_names) {
    let binary = binary.as_deref()
        .ok_or_else(|| Error::bad("binary", "Native executable not found on PATH."))?;
    return Ok(exec_error(NativeExec::new(binary, tool, &argv, None).exec()));
}
```

4. **Preserve the process boundary.** `NativeExec` with `None` keeps argv, cwd, PID, standard streams, caller home, endpoint variables and proxy environment, including bypass lists. Both paths strip stale `CCP_LAUNCH_ID` and `CCP_OBSERVE_TICKET`. Managed calls use `Some(plan)` after validation, including [Codex stdio](../src/bin/ccp/codex.rs). Direct Codex starts without the neutral handshake, replay or managed thread interception.
5. **Stop launcher loops.** Native lookup skips aliases of the running executable. A second installation can have a different inode. Direct execution sets `CCP_DIRECT_EXEC_PID` to the current process ID so a second launcher reached by `exec` can detect the same PID and stop with a PATH error. A child with a different PID can still launch CCP. Managed `NativeExec` removes this marker.
6. **Keep ownership separate.** Direct launches make no daemon request and consume no rotation slot, quota check, startup record or owner mapping. Native software resolves external resumes in the caller's home. CCP does not cross-check external IDs against its database. Reuse the same external home and provider for reconnects. A caller pointing its home at a managed directory defeats this separation. For managed resumes, remove external overrides and use the verified owner or fail.

A global native-only executable would also bypass subscription routing. Relaxing the daemon's override checks would mix provider state, profile proxies and quota accounting. Separate per-endpoint binaries would require a Garcon deployment. The launcher decision avoids all three changes.

## Verification and future upgrades

On 2026-12-13 we tested native Codex 0.177.4 with empty homes, synthetic values, an isolated network namespace and a loopback HTTP fixture. It recorded method, path and presence of an authorization header, never the value. The fixture rejected WebSocket upgrades and returned HTTP 400 on POST. These are routing observations, not successful model turns.

| Native mode and inputs | Observed result |
|---|---|
| `exec`, uppercase URL and `OPENAI_API_KEY` | Missing-login error |
| `exec`, uppercase URL and `CODEX_API_KEY` | Attempted connection to `api.openai.com`, no request to the configured fixture URL |
| `exec`, lowercase CLI override, no key or only `OPENAI_API_KEY` | POST to configured `/v1/responses` without authorization |
| `exec`, lowercase CLI or user-file override and `CODEX_API_KEY` | POST to configured `/v1/responses` with authorization |
| Standalone `app-server`, lowercase CLI override and `CODEX_API_KEY` | Correct POST path without authorization |
| Both modes through CCP, Garcon provider and its declared variable | Correct POST path with authorization. Thread reported `garcon_x` in the caller's home |
| Standalone `app-server`, same provider with declared variable absent | Thread started, turn failed before inference POST |

Native Claude 2.1.346 also reached the configured `/anthropic/v1/messages` path through a loopback proxy. Proxy tests observed ancillary connection attempts from Codex. Endpoint selection does not restrict all CLI network traffic. No live provider, real credential, token renewal or successful signed-in restore was tested.

Run from the repository root with cached dependencies. Use an absolute path to the installed native Linux package containing `bin/codex`. The optional native suite uses `bwrap` and `hty`.

```sh
export CARGO_BUILD_JOBS=1
unset XDG_RUNTIME_DIR
cargo test --locked --offline
cargo build --locked --offline --bins
export CCPD_TEST_BIN="$PWD/target/debug/ccpd"
python3 -B -m unittest discover -s tests -p test_endpoints.py -v
python3 -B -m unittest discover -s tests -v
CCP_TEST_CODEX_PACKAGE=/absolute/path/to/native-package tests/native/codex-offline.sh
```

* [Parser tests](../src/invocation/endpoint.rs) reject mismatches, duplicates, malformed TOML, unsupported combinations, prompt lookalikes and managed-only flags. A valid pair must still fail the ordinary managed parser.
* [Two-account fixtures](../tests/test_endpoints.py) expect managed A, direct start and resume, failed lookup of A in the separate caller home, sticky managed A and then managed B. Verify only the three managed Claude launches appear. For Codex, start a custom thread between managed A and B. Verify CCP records only A and B. A failed external query must return the native exit code without retrying. Also test offline dispatch, proxy preservation, login isolation and denied overrides.
* [Launcher fixtures](../tests/test_endpoints.py) put two distinct CCP copies on PATH and require a prompt error for both providers. A valid Codex provider combined with `CODEX_SQLITE_HOME` must be refused before starting a child.
* [Native Codex handshake test](../tests/native/test_native.py) reopens the external thread in a fresh server and checks the exact ID, home, provider, rollout path and empty CCP history. When a no-turn start only reserves a filename, the test creates a minimal session metadata fixture at that path. [Legacy Garcon fixture](../tests/native/test_garcon_claude.py) uses the older Bun adapter. Current Rust adapter behavior was checked from source and reproduced with equivalent arguments.
* For an upgrade, repeat the table with the exact native executable in a disposable sandbox. Use distinct URL prefixes for the environment, CLI and file cases. Exercise `initialize`, `initialized`, `thread/start` and `turn/start` on stdio. A successful initialize or a host auth status alone cannot establish the destination or authorization header. Clean up the temporary source checkout, homes and listeners.

## Rollout and rollback

Install the tested launcher using the normal release process. Keep both provider symlinks and genuine executables on PATH. Leave executor-wide base URLs unset for mixed routing. Preserve the executor's proxy settings. Use `CC_PROFILE_DEBUG=1` to distinguish `custom endpoint -> native (unmanaged)` from a selected account. Avoid logging raw argv, URLs, request bodies or environment values. Check both a new external connection and a managed resume. Existing processes retain their original environment.

Rollback restores the previous launcher and reopens affected connections. The previous launcher will refuse these custom launches. External history remains in the caller home. No database rollback or automatic session transfer is involved.

[load]: https://github.com/openai/codex/blob/50c90d2e9294930c2a5ee77eb106498f1e2a096e/codex-rs/core/src/config/mod.rs#L4295-L4336
[url]: https://github.com/openai/codex/blob/50c90d2e9294930c2a5ee77eb106498f1e2a096e/codex-rs/model-provider-info/src/lib.rs#L492-L510
[broker]: https://github.com/openai/codex/blob/50c90d2e9294930c2a5ee77eb106498f1e2a096e/codex-rs/network-proxy/src/credential_broker/providers/openai.rs#L14-L31
[upstream-test]: https://github.com/openai/codex/blob/50c90d2e9294930c2a5ee77eb106498f1e2a096e/codex-rs/core/tests/suite/cli_stream.rs#L259-L290
[project]: https://github.com/openai/codex/blob/50c90d2e9294930c2a5ee77eb106498f1e2a096e/codex-rs/config/src/loader/mod.rs#L129-L146
[policy]: https://github.com/openai/codex/blob/50c90d2e9294930c2a5ee77eb106498f1e2a096e/codex-rs/config/src/model_provider_requirements.rs#L76-L96
[builtin]: https://github.com/openai/codex/blob/50c90d2e9294930c2a5ee77eb106498f1e2a096e/codex-rs/model-provider-info/src/lib.rs#L591-L630
[exec-auth]: https://github.com/openai/codex/blob/50c90d2e9294930c2a5ee77eb106498f1e2a096e/codex-rs/exec/src/lib.rs#L871-L880
[server-auth]: https://github.com/openai/codex/blob/50c90d2e9294930c2a5ee77eb106498f1e2a096e/codex-rs/app-server/src/lib.rs#L600-L605
[preflight]: https://github.com/openai/codex/blob/50c90d2e9294930c2a5ee77eb106498f1e2a096e/codex-rs/exec/src/lib.rs#L1144-L1162
[bearer]: https://github.com/openai/codex/blob/50c90d2e9294930c2a5ee77eb106498f1e2a096e/codex-rs/model-provider/src/auth.rs#L448-L458
[key]: https://github.com/openai/codex/blob/50c90d2e9294930c2a5ee77eb106498f1e2a096e/codex-rs/model-provider-info/src/lib.rs#L542-L559
[resolution]: https://github.com/openai/codex/blob/50c90d2e9294930c2a5ee77eb106498f1e2a096e/codex-rs/model-provider/src/auth.rs#L353-L377
[claude]: https://github.com/cfal/garcon/blob/6005227c755bf3d08829458f872b4016593013e9/crates/garcon-agent-claude/src/endpoint_runtime.rs#L17-L41
[claude-launch]: https://github.com/cfal/garcon/blob/6005227c755bf3d08829458f872b4016593013e9/crates/garcon-agent-claude/src/claude_cli/launch.rs#L39-L78
[codex]: https://github.com/cfal/garcon/blob/6005227c755bf3d08829458f872b4016593013e9/crates/garcon-agent-codex/src/app_server/endpoint_runtime.rs#L40-L111
[client]: https://github.com/cfal/garcon/blob/6005227c755bf3d08829458f872b4016593013e9/crates/garcon-agent-codex/src/app_server/client.rs#L798-L818
[single]: https://github.com/cfal/garcon/blob/6005227c755bf3d08829458f872b4016593013e9/crates/garcon-agent-codex/src/app_server/run_single_query.rs#L97-L165
[host]: https://github.com/cfal/garcon/blob/6005227c755bf3d08829458f872b4016593013e9/crates/garcon-agent-codex/src/codex_auth.rs#L179-L190
