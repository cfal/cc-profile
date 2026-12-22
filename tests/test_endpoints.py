"""Garcon-style endpoint launches through CCP with disposable native homes."""
import json
import os
import shutil
import subprocess
import sys
import unittest
import uuid

import test_service as svc


NATIVE = r'''
import json, os, pathlib, sys
tool = pathlib.Path(sys.argv[0]).name
if sys.argv[1:] == ["--version"]:
    print("2.1.346 (Claude Code)" if tool == "claude" else "codex-cli 0.177.4")
    sys.exit()
if os.getenv("FIXTURE_STARTED"):
    pathlib.Path(os.environ["FIXTURE_STARTED"]).touch()
home = pathlib.Path(os.environ["CLAUDE_CONFIG_DIR" if tool == "claude" else "CODEX_HOME"])
assert "CCP_LAUNCH_ID" not in os.environ and "CCP_OBSERVE_TICKET" not in os.environ
assert os.environ["HTTP_PROXY"] == "http://caller.invalid:8080"
assert os.environ["NO_PROXY"] == os.environ["no_proxy"] == "localhost,127.0.0.1"
if os.getenv("ANTHROPIC_AUTH_TOKEN"):
    assert os.environ["ANTHROPIC_BASE_URL"] == "https://fixture.invalid"
    assert os.environ["ANTHROPIC_AUTH_TOKEN"] == "fixture-only"
    assert os.environ["ANTHROPIC_API_KEY"] == ""
    assert os.environ["CLAUDE_CODE_SUBAGENT_MODEL"] == "model-x"
if any(arg.startswith("model_providers=") for arg in sys.argv):
    assert os.environ["GARCON_CODEX_PROVIDER_API_KEY_X"] == "fixture-only"
    assert os.environ["GARCON_CODEX_PROVIDER_HEADER_0_X"] == "fixture-header"
    assert os.environ["OPENAI_BASE_URL"] == "https://fixture.invalid/v1"
    assert os.environ["CODEX_API_KEY"] == "fixture-only"
    assert os.environ["OPENAI_API_KEY"] == "fixture-only"
    if os.getenv("FIXTURE_FAIL"):
        assert home == pathlib.Path(os.environ["HOME"]) / "caller"
        sys.exit(37)
for arg in sys.argv[1:]:
    if arg.startswith("--session-id="):
        (home / arg.split("=")[1]).touch(exist_ok=False)
    if arg.startswith("--resume="):
        if not (home / arg.split("=")[1]).exists():
            sys.exit(31)
print(json.dumps([sys.argv[1:], str(home), os.getenv("HTTPS_PROXY"), sys.stdin.read()]))
'''

PROVIDER = ["--config", 'model_provider="garcon_x"', "--config",
            'model_providers={garcon_x = {name = "Fixture", base_url = "https://fixture.invalid/v1", '
            'wire_api = "responses", requires_openai_auth = false, supports_websockets = false, '
            'env_key = "GARCON_CODEX_PROVIDER_API_KEY_X", '
            'env_http_headers = {X-Test = "GARCON_CODEX_PROVIDER_HEADER_0_X"}}}']
CATALOG = ["--config", 'model_catalog_json="/tmp/models file.json"']
STREAM = ["--print", "--output-format", "stream-json", "--input-format", "stream-json",
          "--replay-user-messages", "--verbose", "--model", "model-x", "--permission-mode", "default",
          "--permission-prompt-tool", "stdio", "--append-system-prompt", "fixture", "--effort", "high"]


@unittest.skipUnless(svc.DAEMON.is_file() and svc.LAUNCHER.is_file(), "build ccp and ccpd first")
class Endpoints(unittest.TestCase):
    def setUp(self):
        s = self.s = svc.Service("test_web_authenticates_reads_and_mutations")
        self.addCleanup(s.doCleanups)
        s.setUp()
        self.caller = s.root / "caller"
        self.caller.mkdir()
        for tool in ("claude", "codex"):
            (s.root / "bin" / tool).write_text("#!" + sys.executable + "\n" + NATIVE)
            (s.root / tool).symlink_to(svc.LAUNCHER)
        self.env = dict(s.env, PATH=str(s.root) + os.pathsep + s.env["PATH"],
                        CLAUDE_CONFIG_DIR=str(self.caller), CODEX_HOME=str(self.caller),
                        HTTP_PROXY="http://caller.invalid:8080", HTTPS_PROXY="http://caller.invalid",
                        NO_PROXY="localhost,127.0.0.1", no_proxy="localhost,127.0.0.1",
                        CCP_OBSERVE_TICKET="stale", CCP_LAUNCH_ID="old")
        self.claude = dict(ANTHROPIC_BASE_URL="https://fixture.invalid", ANTHROPIC_AUTH_TOKEN="fixture-only",
                           ANTHROPIC_API_KEY="", CLAUDE_CODE_SUBAGENT_MODEL="model-x",
                           CLAUDE_CODE_SUBAGENT_MODEL_FORCE="1")
        self.provider_env = dict(GARCON_CODEX_PROVIDER_API_KEY_X="fixture-only",
                                 GARCON_CODEX_PROVIDER_HEADER_0_X="fixture-header")
        self.codex = dict(self.provider_env,
                          OPENAI_BASE_URL="https://fixture.invalid/v1",
                          CODEX_API_KEY="fixture-only", OPENAI_API_KEY="fixture-only")

    def invoke(self, tool, args, env, home=None, code=0):
        p = subprocess.run([tool, *args], cwd=self.s.root, env=self.env | env,
                           input="fixture input", capture_output=True, text=True, timeout=8)
        self.assertEqual(p.returncode, code, p.stderr)
        self.assertNotIn("fixture-only", p.stderr)
        if code == 0:
            self.assertEqual(json.loads(p.stdout), [args, str(home or self.caller), self.env["HTTPS_PROXY"], "fixture input"])

    def test_claude_external_sessions_stay_outside_rotation_and_ownership(self):
        s = self.s
        self.assertEqual(s.api("PUT", "settings", {"routing_mode":"round_robin"})[0], 200)
        first, second = [s.account("claude", name) for name in ("first", "second")]
        managed, external = str(uuid.uuid4()), str(uuid.uuid4())
        start = lambda uid: [*STREAM, "--session-id=" + uid, "-p", ""]
        resume = lambda uid: [*STREAM, "--resume=" + uid, "-p", ""]
        self.invoke("claude", start(managed), {}, first["home"])
        self.invoke("claude", start(external), self.claude)
        self.invoke("claude", resume(external), self.claude)
        child = str(uuid.uuid4())
        self.invoke("claude", [*STREAM, "--resume=" + external, "--fork-session",
                               "--session-id=" + child, "-p", ""], self.claude)
        self.invoke("claude", resume(child), self.claude)
        self.invoke("claude", resume(managed), self.claude, code=31)
        self.invoke("claude", resume(managed), {}, first["home"])
        self.invoke("claude", start(str(uuid.uuid4())), {}, second["home"])
        rows = s.api("GET", "startups?tool=claude")[1]["items"]
        self.assertEqual([(r["intent"],r["config_id"]) for r in reversed(rows)],
                         [("new",first["id"]), ("resume",first["id"]), ("new",second["id"])])
        sessions = s.api("GET", "sessions?tool=claude")[1]["items"]
        self.assertNotIn(external, [r["native_id"] for r in sessions])
        self.assertNotIn(child, [r["native_id"] for r in sessions])

    def test_codex_custom_launches_leave_managed_threads_and_rotation_alone(self):
        s = self.s
        self.assertEqual(s.api("PUT", "settings", {"routing_mode": "round_robin"})[0], 200)
        first, second = [s.account("codex", name) for name in ("first", "second")]
        query = ["exec", "--ephemeral", *PROVIDER, "-"]
        self.invoke("codex", query, self.codex)
        self.invoke("codex", query, dict(self.codex, FIXTURE_FAIL="1"), code=37)
        self.assertEqual(s.api("GET", "startups")[1]["items"], [])
        self.assertEqual(s.api("GET", "sessions")[1]["items"], [])

        # Use the shared stdio fixture to return actual thread IDs for ownership checks.
        (s.root / "bin/codex").write_text("#!" + sys.executable + "\n" + svc.FAKE)

        def start(provider, env, home):
            wire = ('{"id":1,"method":"initialize","params":{}}\n{"method":"initialized"}\n'
                    '{"id":2,"method":"thread/start","params":{}}\n')
            p = subprocess.run(["codex", "app-server", "--listen", "stdio://", *provider],
                               cwd=s.root, env=self.env | env, input=wire,
                               capture_output=True, text=True, timeout=8)
            self.assertEqual(p.returncode, 0, p.stderr)
            hello, reply = [json.loads(line)["result"] for line in p.stdout.splitlines()]
            self.assertEqual(reply["home"], str(home))
            if provider:
                self.assertEqual(hello["codexHome"], str(home))
                self.assertEqual(reply["proxy"], self.env["HTTPS_PROXY"])
            return reply["thread"]["id"]

        managed = start([], {}, first["home"])
        external = start(PROVIDER, self.provider_env, self.caller)
        other = start([], {}, second["home"])
        rows = s.api("GET", "startups")[1]["items"]
        self.assertEqual([r["config_id"] for r in reversed(rows)], [first["id"], second["id"]])
        sessions = s.api("GET", "sessions")[1]["items"]
        self.assertCountEqual([(r["native_id"], r["config_id"]) for r in sessions],
                              [(managed, first["id"]), (other, second["id"])])
        self.assertNotIn(external, [r["native_id"] for r in sessions])

    def test_endpoints_run_without_router_and_keep_native_arguments(self):
        offline = dict(CC_PROFILE_RUNTIME_PATH=str(self.s.root / "absent"),
                       CCP_DIRECT_EXEC_PID=str(os.getpid()))
        self.invoke("claude", ["-p", "hello"], offline | {"ANTHROPIC_BASE_URL":"http://localhost:8080"})
        self.invoke("claude", ["--print", "--no-session-persistence", "-p", "hello"], offline | self.claude)
        codex = offline | self.codex
        server = ["app-server", "--listen", "stdio://"]
        flags = ["--config", "features.goals=false", "--config", "features.wake_on_agent_messages=false",
                 "--config", "features.default_mode_request_user_input=true"]
        self.invoke("codex", [*server, *PROVIDER, *flags, *CATALOG], codex)
        self.invoke("codex", ["exec", "--ephemeral", "--skip-git-repo-check", "--sandbox", "read-only",
                              "--cd", str(self.s.root), "--output-last-message", str(self.s.root / "message"),
                              "--model", "model-x", *CATALOG, *PROVIDER, "--config", 'approval_policy="never"',
                              "--config", 'service_tier="default"', "-"], codex)
        self.invoke("codex", [*server, *flags, *CATALOG], dict(offline, OPENAI_BASE_URL="https://fixture.invalid/v1"), code=1)

    def test_claude_updates_cannot_use_unmanaged_endpoint_dispatch(self):
        started = self.s.root / "native-started"
        env = dict(self.claude, FIXTURE_STARTED=str(started))
        for verb in ("update", "upgrade"):
            self.invoke("claude", [verb], env, code=1)
        self.assertFalse(started.exists())
        rows = self.s.api("GET", "startups")[1]["items"]
        self.assertEqual([r["reason"] for r in rows], ["identity_override"] * 2)

    def test_direct_dispatch_stops_at_second_launcher(self):
        root = self.s.root
        aliases = root / "aliases"
        aliases.mkdir()
        copy = shutil.copy2(svc.LAUNCHER, aliases / "ccp")
        started = root / "native-started"
        offline = dict(self.env, PATH=os.pathsep.join([str(root), str(aliases), self.s.env["PATH"]]),
                       CC_PROFILE_RUNTIME_PATH=str(root / "absent"), FIXTURE_STARTED=str(started))
        for tool, args, env in [
            ("claude", ["-p", "hello"], self.claude),
            ("codex", ["app-server", "--listen", "stdio://", *PROVIDER], self.codex),
        ]:
            with self.subTest(tool=tool):
                (aliases / tool).symlink_to(copy)
                p = subprocess.run([tool, *args], cwd=root, env=offline | env, input="",
                                   capture_output=True, text=True, timeout=2)
                self.assertNotEqual(p.returncode, 0)
                self.assertIn("launcher", p.stderr.lower())
                self.assertFalse(started.exists())

    def test_codex_storage_override_blocks_valid_custom_provider(self):
        started = self.s.root / "native-started"
        env = dict(self.codex, CODEX_SQLITE_HOME=str(self.s.root / "other"),
                   FIXTURE_STARTED=str(started))
        self.invoke("codex", ["app-server", "--listen", "stdio://", *PROVIDER], env, code=1)
        self.assertFalse(started.exists())
        rows = self.s.api("GET", "startups?tool=codex")[1]["items"]
        self.assertEqual([r["reason"] for r in rows], ["unsupported_invocation"])

    def test_unrelated_overrides_and_profile_login_remain_managed(self):
        account = self.s.account("claude", "login")
        for tool, env in [
            ("claude", dict(ANTHROPIC_BASE_URL="", ANTHROPIC_API_KEY="fixture-only")),
            ("claude", dict(ANTHROPIC_BASE_URL="invalid")),
            ("claude", dict(self.claude, CLAUDE_CODE_OAUTH_TOKEN="fixture-only")),
            ("codex", dict(OPENAI_API_KEY="fixture-only")),
            ("codex", dict(OPENAI_BASE_URL="https://fixture.invalid/v1")),
            ("codex", dict(OPENAI_BASE_URL="https://fixture.invalid", CODEX_SQLITE_HOME="/other")),
        ]:
            self.invoke(tool, [], env, code=1)
        p = subprocess.run([svc.LAUNCHER, "login", str(account["id"]), "--status"],
                           cwd=self.s.root, env=self.env | self.claude, capture_output=True, text=True, timeout=8)
        self.assertIn("ANTHROPIC_BASE_URL", p.stderr)
        self.assertNotIn("fixture-only", p.stderr)
        rows = self.s.api("GET", "startups")[1]["items"]
        self.assertEqual([r["reason"] for r in rows], ["identity_override"] * 7)
