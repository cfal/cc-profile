# Working on cc-profile

CCP routes installed native CLIs; it does not implement their login or inference APIs. Keep launcher and daemon changes in agreement: `src/invocation.rs` classifies argv, the daemon selects an account, and the launcher validates the plan before starting the child. A new chat may rotate. A resume must use its verified owner or fail, never silently become a new chat. The Default account is for unscoped maintenance, not for guessing ownership.

## Antigravity references

- Start with Google's [CLI changelog](https://antigravity.google/docs/changelog?tab=cli) for new flags and behavior. Check it whenever changing AgY integration or testing a native upgrade. Compare the installed native binary's root, `acp`, and `models` help separately; an `agy` on PATH may be CCP's launcher symlink. Require exactly AgY 1.6.1 for managed launches because the global storage flags are undocumented. Check the local executable with `--version`. Never fetch release metadata on the launch path. Follow the [upgrade checks](docs/antigravity.md#verifying-an-agy-upgrade) before changing `agy::VERIFIED_VERSION`. Claude and Codex have no exact version requirement.
- The [Python SDK](https://github.com/google-antigravity/antigravity-sdk-python) is useful for understanding persistence, **not** as an argv or credential contract for `agy`. Its [local connection](https://github.com/google-antigravity/antigravity-sdk-python/blob/97c5c53d0741c601ea8c2401497cad3b5ee8dc98/google/antigravity/connections/local/local_connection.py) starts a different executable, `localharness`. Its [app data example](https://github.com/google-antigravity/antigravity-sdk-python/blob/97c5c53d0741c601ea8c2401497cad3b5ee8dc98/examples/getting_started/app_data_dir_override.py) uses an absolute directory for artifacts; its [persistence example](https://github.com/google-antigravity/antigravity-sdk-python/blob/97c5c53d0741c601ea8c2401497cad3b5ee8dc98/examples/getting_started/persistence.py) reuses both the trajectory `save_dir` and the assigned conversation ID. Neither example redirects CLI OAuth or defines ACP's `--app-data-dir`.
- [Antigravity on Linux](docs/antigravity.md) records CCP's verified behavior and limits. Keep it in sync with native evidence. Record the version, command, and whether a result came from a fixture, a signed-out native run, or a signed-in test.

## Integration rules

- Select storage by native command in `agy::Runtime::configure`. For ACP, including login and browse workers, append `--gemini-dir <profile>/.gemini --app-data-dir antigravity-cli`. For the TUI, exact resume, print, models and quota, prepend `--gemini_dir=<profile>/.gemini --app_data_dir=antigravity-cli`. These global options work on Linux 1.6.1 despite being absent from root help. Keep the Gemini root absolute and the app directory relative.
- Preserve the spawning process's `HOME` and `XDG_CONFIG_HOME` (including unset) for all AgY tools. The plan's `HOME` identifies the selected profile only. Profiles can share the plugin secret file while keeping separate Google logins. Keep the bus-less runtime. Do not globally switch symlinks, inherit a desktop keyring, or retry without storage flags.
- Parse aliases as options, not by searching argv strings: a prompt or an option operand can contain a flag name. AgY terminal `--conversation`, `--resume` and `-r` select an exact saved UUID; ACP session IDs are opaque. A saved file establishes account ownership, not which startup created it. Never read transcript or credential contents to infer ownership.

## Verification

Use disposable caller and account homes. Test at least two accounts, including an exact resume when the other account is next to rotate. Check the native child actually used the intended paths, not merely that it accepted a flag. Keep provider calls, real credentials and the desktop bus out of automated tests. A signed-out smoke cannot prove authenticated restore or token renewal.

```sh
export CARGO_BUILD_JOBS=1
cargo test --locked --offline
cargo build --locked --offline --bins
export CCPD_TEST_BIN="$PWD/target/debug/ccpd"
python3 -m unittest discover -s tests -p test_agy.py
CCP_TEST_AGY=/absolute/path/to/native/agy python3 tests/native/test_agy.py
```

The optional Linux native suite requires `bwrap`; its TUI test also uses `hty`. Use `$HOME/tmp` for temporary checkouts on this VM and clean them up. Do not replace installed launchers, restart the user's daemon, or touch live accounts during fixture testing.
