"""One-shot contract across the panel daemon, launcher and disposable native executables."""
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
import json
import os
import select
import subprocess
import sys
import time
import unittest

import test_service as svc


NATIVE = r'''
import json, os, pathlib, sys
tool = pathlib.Path(sys.argv[0]).name
if sys.argv[1:] == ["--version"]:
    print({"claude":"2.1.329 (Claude Code)", "codex":"codex-cli 0.171.0", "agy":"1.6.1"}[tool])
    sys.exit()
args = sys.argv[1:]
if tool == "agy":
    assert args[0].startswith("--gemini_dir=") and args[1] == "--app_data_dir=antigravity-cli"
    gemini = pathlib.Path(args[0].removeprefix("--gemini_dir="))
    assert gemini.is_absolute() and gemini.name == ".gemini"
    home = gemini.parent
    args = args[2:]
    assert os.environ["HOME"] == os.environ["FIXTURE_CALLER_HOME"]
    assert os.environ["XDG_CONFIG_HOME"] == os.environ["FIXTURE_CALLER_CONFIG"]
    assert os.getenv("AGY_ACP_FORCE_FILE_STORAGE")=="1"
    assert not os.getenv("DBUS_SESSION_BUS_ADDRESS")
    runtime=pathlib.Path(os.environ["XDG_RUNTIME_DIR"])
    assert runtime.is_dir() and not (runtime/"bus").exists()
    if args == ["--print=fixture-save-history"]:
        directory = home
        for part in (".gemini", "antigravity-cli", "conversations"):
            directory = directory / part
            directory.mkdir(mode=0o700, exist_ok=True)
        (directory/"90000000-0000-4000-8000-000000000001.db").write_bytes(b"fixture")
else:
    key = {"claude":"CLAUDE_CONFIG_DIR", "codex":"CODEX_HOME"}[tool]
    home = pathlib.Path(os.environ[key])
if tool == "codex" and args[:3] == ["mcp","list","--json"]:
    assert not sys.stdin.buffer.read()
    (home/"mcp-list").write_text(json.dumps([args,os.getcwd(),os.getenv("HTTPS_PROXY")]))
    print((home/"servers").read_text())
    sys.exit()
print(json.dumps([args,str(home),os.getcwd(),os.getenv("HTTPS_PROXY")]),flush=True)
if not sys.stdin.isatty():
    sys.stdout.buffer.write(sys.stdin.buffer.read())
print("native diagnostic",file=sys.stderr)
sys.exit(23)
'''


@unittest.skipUnless(svc.DAEMON.is_file() and svc.LAUNCHER.is_file(),"build ccp and ccpd first")
class OneShot(unittest.TestCase):
    def setUp(self):
        s = svc.Service("test_web_authenticates_reads_and_mutations")
        self.addCleanup(s.doCleanups)
        s.setUp()
        s.stop()
        aliases = s.root / "aliases"
        aliases.mkdir()
        for tool in ("claude", "codex", "agy"):
            (s.root / "bin" / tool).write_text("#!" + sys.executable + "\n" + NATIVE)
            (aliases / tool).symlink_to(svc.LAUNCHER)
        s.start()
        s.session = s.api("POST", "login", {"password": s.password})[1]["session"]
        s.env["XDG_CONFIG_HOME"] = str(s.root/"caller config")
        s.env.update(FIXTURE_CALLER_HOME=s.env["HOME"], FIXTURE_CALLER_CONFIG=s.env["XDG_CONFIG_HOME"])
        self.s, self.aliases = s, aliases

    def test_cli_and_executable_alias_preserve_pipes_and_rotate_without_sessions(self):
        s, aliases = self.s, self.aliases
        env = dict(s.env, PATH=str(aliases) + os.pathsep + s.env["PATH"],
                   DBUS_SESSION_BUS_ADDRESS="unix:path=/foreign")
        prompt = "private multiword prompt"
        payload = b"original stdin\x00\xff\n"
        cases = {
            "claude": [["--model=opus", "-p", prompt, "--permission-mode", "plan"],
                       ["--output-format", "text", "--print"]],
            "codex": [["-m", "fixture", "exec", prompt, "--ephemeral", "--sandbox=read-only"],
                      ["e", "--json", "--ephemeral"]],
            "agy": [["--output-format=json", "--print", "--sandbox", prompt],
                    ["-p", "--model", "fixture"]],
        }
        for tool, requests in cases.items():
            expected = requests
            if tool == "claude":
                expected = [["--no-session-persistence", *args] for args in requests]
            elif tool == "agy":
                expected = [["--output-format=json", "--sandbox", "--print=" + prompt],
                            ["--model", "fixture"]]
            profiles = {}
            for label in ("one", "two"):
                proxy = f"http://{label}.invalid:8080"
                status, c, _ = s.api("POST", "accounts", dict(tool=tool, label=label, create=True,
                                                             proxy_mode="custom", proxy_url=proxy))
                self.assertEqual(status, 201, c)
                edit = dict(enabled=True, revision=c["revision"])
                self.assertEqual(s.api("PATCH", f"accounts/{c['id']}", edit)[0], 200)
                profiles[c["home"]] = proxy + "/"

            def launch(index):
                prefix = [svc.LAUNCHER, tool] if index == 0 else [aliases/tool]
                p = subprocess.run([*prefix, *requests[index]], cwd=s.root, env=env,
                                   input=payload, capture_output=True, timeout=8)
                self.assertEqual(p.returncode, 23, p.stderr)
                line, stdout = p.stdout.split(b"\n", 1)
                argv, home, cwd, proxy = json.loads(line)
                self.assertEqual((argv, cwd, proxy, stdout), (expected[index], str(s.root), profiles[home], payload))
                self.assertIn(b"native diagnostic\n", p.stderr)
                return home

            with ThreadPoolExecutor(max_workers=2) as pool:
                homes = set(pool.map(launch, range(2)))
            self.assertEqual(homes, set(profiles))
            rows = s.api("GET", f"startups?tool={tool}")[1]["items"]
            self.assertEqual([(x["intent"], x["state"], x["native_id"]) for x in rows], [("print", "routed", None)] * 2)
            self.assertNotIn(prompt, str(rows))
            self.assertEqual(s.api("GET", f"sessions?tool={tool}")[1]["items"], [])

        # A native print can leave a file. Discover its profile without assigning it to the launch.
        p = subprocess.run([aliases/"agy", "-p", "fixture-save-history"], cwd=s.root, env=env,
                           input=b"", capture_output=True, timeout=8)
        self.assertEqual(p.returncode, 23, p.stderr)
        launch = s.api("GET", "startups?tool=agy")[1]["items"][0]
        self.assertEqual((launch["intent"], launch["native_id"]), ("print", None))
        deadline = time.monotonic() + 6
        while not (rows := s.api("GET", "sessions?tool=agy")[1]["items"]):
            self.assertLess(time.monotonic(), deadline, "Saved file was not discovered")
            time.sleep(.05)
        row, = rows
        self.assertEqual((row["config_id"], row["native_id"], row["evidence"], row["workspace"]),
                         (launch["config_id"], "90000000-0000-4000-8000-000000000001", "saved_file", None))
        self.assertEqual(s.api("GET", "startups?tool=agy")[1]["items"][0], launch)

    def test_garcon_amp_and_manager_native_one_shots(self):
        s = self.s
        work = s.root/"specialist work"
        work.mkdir()
        policy = work/"policy.md"
        policy.write_text("fixture")
        s.api("PUT", "settings", {"routing_mode":"round_robin"})
        prompt = b"private fixture stdin\n"
        def launch(tool, args, expected, home):
            result = subprocess.run([self.aliases/tool, *args], env=s.env, cwd=work,
                                    input=prompt, capture_output=True, timeout=12)
            self.assertEqual(result.returncode, 23, result.stderr)
            header, forwarded = result.stdout.split(b"\n", 1)
            self.assertEqual(json.loads(header)[:3], [expected, home, str(work)])
            self.assertEqual(forwarded, prompt)

        # Amp's Finder uses a smaller tool list. Manager and the other roles use the full list.
        for label, tools, effort in [("finder", "Glob,Grep,Read", []),
                ("manager", "Bash,Edit,Glob,Grep,Read,Write", ["--effort", "high"])]:
            c = s.account("claude", label)
            args = ["-p", "--safe-mode", "--model", "fixture", "--permission-mode", "dontAsk",
                    "--permission-prompts", "none", "--no-session-persistence", "--strict-mcp-config",
                    "--mcp-config", '{"mcpServers":{}}', "--disable-slash-commands", "--disallowed-tools",
                    "Agent,Task", "--no-chrome", "--append-system-prompt-file", str(policy),
                    "--add-dir", "/", "--tools", tools, "--allowed-tools", tools, *effort]
            launch("claude", args, args, c["home"])

        features = "apps browser_use browser_use_external browser_use_full_cdp_access computer_use " \
                   "enable_mcp_apps external_agent_memory_import goals hooks in_app_browser memories " \
                   "multi_agent multi_agent_v2 plugins recommended_plugins remote_plugin " \
                   "skill_mcp_dependency_install skill_search tool_suggest"
        isolation = [arg for name in features.split() for arg in ("--disable", name)]
        isolation.extend(["--enable", "skip_host_skill_discovery"])
        listing = ["mcp", "list", "--json", *isolation]
        first, second = [s.account("codex", label) for label in ("alpha", "beta")]
        for c, name in [(first, "default.mcp"), (second, 'local "mcp"')]:
            (Path(c["home"])/"servers").write_text(json.dumps([{"name":name, "transport":"private"}]))
        self.assertEqual(s.api("PUT", "current/codex", {"config_id":first["id"]})[0], 200)
        for c, sandbox, effort in [(first, "read-only", []),
                (second, "danger-full-access", ["-c", 'model_reasoning_effort="minimal"'])]:
            preflight = s.cli("codex", *listing)
            self.assertEqual(preflight.returncode, 0, preflight.stderr)
            self.assertEqual(json.loads(preflight.stdout)[0]["name"], "default.mcp")
            args = [*effort, "-c", "model_instructions_file="+json.dumps(str(policy)),
                    "-c", 'skills.config=[{path="/work/a b/SKILL.md",enabled=false}]',
                    "-c", "skills.include_instructions=false", "-c", "skills.bundled.enabled=false",
                    "-c", 'mcp_servers={"default.mcp"={enabled=false}}', *isolation,
                    "--ask-for-approval", "never", "--sandbox", sandbox, "--cd", str(work), "exec",
                    "--skip-git-repo-check", "--ephemeral", "--model", "fixture", "--json",
                    "--output-last-message", str(work/"response"), "-"]
            expected = args.copy()
            if c == second:
                expected[args.index(isolation[0])-1] = r'mcp_servers={"local \"mcp\""={enabled=false}}'
            launch("codex", args, expected, c["home"])
            check = json.loads((Path(c["home"])/"mcp-list").read_text())
            self.assertEqual(check[:2], [listing, str(work)])

        self.assertFalse(s.api("GET", "sessions")[1]["items"])
        logs = s.api("GET", "startups")[1]["items"]
        self.assertEqual([r["intent"] for r in reversed(logs)],
                         ["print","print","misc","print","misc","print"])
        self.assertNotIn("private", json.dumps(logs))
        # Failure to list on the selected profile must not run exec or fall back to Default.
        (Path(first["home"])/"servers").write_text('{"private":"bad reply"}')
        failed = s.cli("codex", *args)
        self.assertNotEqual(failed.returncode, 0)
        self.assertIn("MCP server list", failed.stderr)
        self.assertNotIn("private", failed.stderr)
        self.assertFalse(failed.stdout)

    def test_rejected_options_exclude_values_and_untrusted_names_from_startups(self):
        for tool, args, hint in [
            ("claude", ["-p", "--settings=private"], "--settings"),
            ("claude", ["--model", "private", "-p", "--private-flag=private"], "argument 4"),
            ("codex", ["-c", 'model_provider="private"', "exec", "--ephemeral"], "-c"),
            ("codex", ["mcp","list","--json","--enable","private"], "--enable"),
            ("codex", ["app-server","--config","private"], "--config"),
        ]:
            self.assertNotEqual(self.s.cli(tool, *args).returncode, 0)
            row = self.s.api("GET","startups")[1]["items"][0]
            self.assertEqual((row["reason"],row["rejected_option"]), ("unsupported_invocation",hint))
            self.assertNotIn("private", json.dumps(row))

    def test_codex_background_query_preserves_stdin_arguments_and_profile_home(self):
        s = self.s
        profile = s.account("codex", "background")
        args = ["exec", "--ephemeral", "--skip-git-repo-check", "--sandbox", "read-only",
                "--cd", str(s.root), "--output-last-message", str(s.root/"last-message"),
                "--model", "fixture", "--config", 'model_reasoning_effort="high"',
                "--config", 'approval_policy="never"', "--config", 'service_tier="default"', "-"]
        p = subprocess.run([self.aliases/"codex", *args], cwd=s.root,
                           env=dict(s.env, CODEX_HOME=str(s.root/"external-home")),
                           input=b"fixture stdin", capture_output=True, timeout=8)
        self.assertEqual(p.returncode, 23, p.stderr)
        header, payload = p.stdout.split(b"\n", 1)
        self.assertEqual(json.loads(header)[:2], [args, profile["home"]])
        self.assertEqual(payload, b"fixture stdin")
        self.assertEqual(s.api("GET", "sessions?tool=codex")[1]["items"], [])

    def agy_profile(self, label):
        s = self.s
        code, c, _ = s.api("POST", "accounts", dict(tool="agy", label=label, create=True))
        self.assertEqual(code, 201, c)
        self.assertEqual(s.api("PATCH", f"accounts/{c['id']}", dict(enabled=True, revision=c["revision"]))[0], 200)
        return c

    def test_agy_finder_settings_are_one_native_operand(self):
        s = self.s
        profile = self.agy_profile("finder")
        finder = '{"permissions":{"allow":["read_file(*)"]}}'
        spaced = '{ "permissions": { "allow": ["read_file(src dir/*.rs)"] } }'
        schema = ["--json-schema", '{"type":"object"}']
        env = dict(s.env, CC_PROFILE_DEBUG="1")
        for exe, args, stdin, expected in [
            ([self.aliases/"agy"], ["--settings", finder, "-p", "find sources", *schema, "--output-format=json"],
             b"", ["--settings", finder, *schema, "--output-format=json", "--print=find sources"]),
            ([svc.LAUNCHER, "agy"], [*schema, "--print", "--settings=" + spaced], b"find sources\n",
             [*schema, "--settings=" + spaced]),
        ]:
            with self.subTest(exe=exe[0].name):
                p = subprocess.run([*exe, *args], env=env, cwd=s.root, input=stdin, capture_output=True, timeout=8)
                self.assertEqual(p.returncode, 23, p.stderr)
                header, forwarded = p.stdout.split(b"\n", 1)
                argv, home, cwd, _ = json.loads(header)
                self.assertEqual((argv, home, cwd, forwarded), (expected, profile["home"], str(s.root), stdin))
                self.assertNotIn(b"read_file", p.stderr)
        rows = s.api("GET", "startups?tool=agy")[1]["items"]
        self.assertEqual([(r["intent"], r["state"]) for r in rows], [("print", "routed")] * 2)
        self.assertNotIn("read_file", str(rows))

    def test_agy_settings_require_a_value_and_explicit_print(self):
        s = self.s
        self.agy_profile("settings")
        overlay = '--settings={"disableSlashCommands":true}'
        for args in [
            ["-p", "--settings"], ["--settings", "-p"], ["-p", "--settings", "--sandbox"],
            ["-p", "--settings", ""], ["--settings=", "-p"],
            [overlay], ["-i", "chat", overlay], ["acp", overlay], ["models", overlay],
            ["-p", "/usage", overlay],
        ]:
            p = s.cli("agy", *args)
            self.assertEqual((p.returncode, p.stdout), (1, ""))
            self.assertNotIn("disableSlashCommands", p.stderr)
        s.env["GEMINI_API_KEY"] = "inert-test-value"
        p = s.cli("agy", "-p", "hello", overlay)
        self.assertEqual((p.returncode, p.stdout), (1, ""))
        self.assertIn("GEMINI_API_KEY", p.stderr)

    def test_agy_input_modes_keep_bytes_and_never_select_tui_on_eof(self):
        s = self.s
        self.agy_profile("stdin")
        exe = [svc.LAUNCHER, "agy"]
        large = bytes(range(256)) * 8192
        for args, data, want in [
            (["-p", "--", "--gemini_dir=literal"], b"", ["--print=--gemini_dir=literal"]),
            (["-p", "--input-format", "text"], large, ["--input-format", "text"]),
            (["--input-format=text", "--print"], b"", ["--input-format=text", "--print="]),
            (["--print="], b"explicitly empty prompt", ["--print="]),
        ]:
            result = subprocess.run([*exe, *args], env=s.env, cwd=s.root, input=data,
                                    capture_output=True, timeout=8)
            self.assertEqual(result.returncode, 23, result.stderr)
            header, forwarded = result.stdout.split(b"\n", 1)
            self.assertEqual((json.loads(header)[0], forwarded), (want, data))

        master, slave = os.openpty()
        try:
            result = subprocess.run([*exe, "--print"], env=s.env, cwd=s.root, stdin=slave,
                                    capture_output=True, timeout=8)
            self.assertEqual(result.returncode, 23, result.stderr)
            self.assertEqual(json.loads(result.stdout)[0], ["--print="])
        finally:
            os.close(slave)
            os.close(master)

        bad_stdin = os.open(s.root, os.O_RDONLY | os.O_DIRECTORY)
        try:
            result = subprocess.run([*exe, "-p"], env=s.env, cwd=s.root, stdin=bad_stdin,
                                    capture_output=True, timeout=8)
            self.assertNotEqual(result.returncode, 0)
            self.assertEqual(result.stdout, b"")
        finally:
            os.close(bad_stdin)

        for fmt in [["--input-format", "stream-json"], ["--input-format=stream-json"]]:
            args = [*fmt, "--output-format=stream-json"]
            with subprocess.Popen([*exe, *args, "-p"], env=s.env, cwd=s.root,
                                  stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE) as p:
                try:
                    # A streaming client may wait for native output before sending a message.
                    self.assertTrue(select.select([p.stdout], [], [], 4)[0])
                    self.assertEqual(json.loads(p.stdout.readline())[0], [*args, "--print="])
                    data = b'{"type":"user","message":{"role":"user","content":"/clear"}}\n'
                    out, err = p.communicate(data, timeout=8)
                    self.assertEqual((p.returncode, out), (23, data), err)
                finally:
                    p.kill()
