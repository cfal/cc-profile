from contextlib import contextmanager
import json
from pathlib import Path
import select
import subprocess
import unittest
import uuid

import test_service as svc


@unittest.skipUnless(svc.DAEMON.is_file() and svc.LAUNCHER.is_file(), "build the CCP pair first")
class DeferredCodex(unittest.TestCase):
    def setUp(self):
        self.s = svc.Service("test_web_authenticates_reads_and_mutations")
        self.addCleanup(self.s.doCleanups)
        self.s.setUp()
        self.a, self.b = [self.s.account("codex", label) for label in ("account-A", "account-B")]
        self.s.api("PUT", "current/codex", {"config_id": self.b["id"]})

    def connection(self, *calls, env=None, hello_out=None, stderr_out=None):
        frames = [{"id":"hello","method":"initialize","params":{"clientInfo":{"name":"garcon","version":"1"},
                  "capabilities":{"experimentalApi":True,"requestAttestation":False}}}, {"method":"initialized"}]
        frames.extend({"id":n, "method":method, "params":params} for n,(method,params) in enumerate(calls))
        args = ["app-server","--listen","stdio://","--config","features.goals=false",
                "--config","features.wake_on_agent_messages=false",
                "--config","features.default_mode_request_user_input=true"]
        p = subprocess.run([svc.LAUNCHER,"codex",*args], env=self.s.env if env is None else env,
                           cwd=self.s.root, input="".join(json.dumps(f)+"\n" for f in frames),
                           text=True, capture_output=True, timeout=12)
        self.assertEqual(p.returncode,0,p.stderr)
        replies = [json.loads(line) for line in p.stdout.splitlines()]
        hello, *operations = replies
        self.assertEqual(hello["id"],"hello")
        if hello_out is not None:
            hello_out.append(hello)
        if stderr_out is not None:
            stderr_out.append(p.stderr)
        path = Path(hello["result"]["codexHome"])
        self.assertTrue(path.is_absolute() and path.is_dir())
        self.assertNotIn(str(path), (self.a["home"],self.b["home"],str(self.s.root)))
        self.assertEqual(list(path.iterdir()), [])
        self.assertCountEqual([r["id"] for r in operations], range(len(calls)))
        return sorted(operations,key=lambda r:r["id"])

    def test_hello_and_default_account_probe_are_not_admissions(self):
        account = Path(self.b["home"])
        (account/"fixture-identity.json").write_text('{"account":{"email":"fixture@example.test"}}')
        self.connection()
        result, = self.connection(("account/read",{"refreshToken":False}))
        self.assertEqual(result["result"]["account"]["email"],"fixture@example.test")
        self.assertFalse(self.s.api("GET","startups")[1]["items"])
        self.assertFalse(self.s.api("GET","sessions")[1]["items"])
        self.assertFalse(list(self.s.scratch.glob("codex-init-*")))
        self.assertTrue((self.s.scratch/"codex-router-home").is_dir())
        first, = self.connection(("thread/start",{}))
        self.assertEqual(first["result"]["home"],self.a["home"])

    def test_unknown_threads_use_native_errors_before_and_after_binding(self):
        s = self.s
        uid = str(uuid.uuid4())
        s.env["FIXTURE_MISSING_THREAD"] = uid
        s.api("PUT", "settings", {"routing_mode":"round_robin"})
        missing = (-32600, "no rollout found for thread id " + uid)
        unloaded = (-32600, "thread not loaded: " + uid)
        expected = {
            "thread/resume":missing, "thread/fork":missing,
            "thread/read":unloaded, "thread/turns/list":unloaded,
            "thread/items/list":(-32601, "thread/items/list is not supported yet"),
        }
        with self.live_connection() as rpc:
            for location in ("neutral", Path(self.a["home"]).name):
                for method, (code, message) in expected.items():
                    with self.subTest(location=location, method=method):
                        # An untrusted path must never reach either native process.
                        params = {"threadId":uid.upper(), "path":self.b["home"]+"/wrong.jsonl"}
                        result = rpc(method, params)
                        self.assertEqual(result, {"id":7, "error":{
                            "code":code, "message":message, "data":location}})
                if location == "neutral":
                    self.assertEqual(s.api("GET","sessions")[1]["items"], [])
                    rows = s.api("GET","startups")[1]["items"]
                    self.assertEqual([(r["reason"],r["config_id"]) for r in rows],
                                     [("unknown_session",None)] * len(expected))
                    self.assertFalse(list(s.scratch.glob("codex-init-*")))
                    started = rpc("thread/start", {})["result"]
                    self.assertEqual(started["home"],self.a["home"])
            thread = started["thread"]["id"]
            self.assertEqual(rpc("thread/read",{"threadId":thread})["result"]["home"], self.a["home"])
        self.assertEqual([r["native_id"] for r in s.api("GET","sessions")[1]["items"]], [thread])
        next_start, = self.connection(("thread/start",{}))
        self.assertEqual(next_start["result"]["home"],self.b["home"])

    def test_caller_home_evidence_or_incomplete_walk_vetoes_native_missing_reply(self):
        s = self.s
        uid = str(uuid.uuid4())
        s.env["FIXTURE_MISSING_THREAD"] = uid
        for name in (".codex", "legacy"):
            home = s.root / name
            home.mkdir(exist_ok=True)
            if name == "legacy":
                s.env["CODEX_HOME"] = str(home)
            marker = home / ("history-" + uid + ".saved")
            marker.write_bytes(b"fixture")
            with self.live_connection() as rpc:
                for bound in (False, True):
                    if bound:
                        self.assertIn("result",rpc("thread/start",{}))
                    self.assertEqual(rpc("thread/fork",{"threadId":uid})["error"]["code"],-32001)
            marker.unlink()
        # The root is now an invalid directory. Failure to walk it cannot prove absence.
        s.env["CODEX_HOME"] = str(home / "file")
        (home / "file").touch()
        denied, = self.connection(("thread/read",{"threadId":uid}))
        self.assertEqual(denied["error"]["code"],-32001)
        self.assertFalse(s.api("GET","sessions?native_id="+uid)[1]["items"])

    def test_unexpected_success_from_neutral_server_cannot_bind_or_create_a_session(self):
        # Without a missing-thread fixture the stand-in accepts any fork.
        failed, started = self.connection(("thread/fork",{"threadId":str(uuid.uuid4())}),("thread/start",{}))
        self.assertEqual(failed["error"]["code"], -32001)
        self.assertEqual(started["result"]["home"],self.a["home"])
        self.assertEqual(len(self.s.api("GET","sessions")[1]["items"]),1)

    def test_unknown_terminal_and_pinned_resumes_still_require_an_owner(self):
        uid = str(uuid.uuid4())
        for args in (["resume",uid], ["exec","resume",uid,"continue"], ["app-server","--for-session",uid]):
            with self.subTest(args=args):
                result = self.s.cli("codex",*args)
                self.assertEqual((result.returncode,result.stdout),(1,""))
                self.assertIn("No managed mapping", result.stderr)
        self.assertFalse(self.s.api("GET","sessions")[1]["items"])
        self.assertEqual([r["reason"] for r in self.s.api("GET","startups")[1]["items"]],
                         ["unknown_session"] * 3)

    def test_unmapped_thread_is_found_outside_rollout_directories_and_stays_bound(self):
        uid = str(uuid.uuid4())
        marker = Path(self.b["home"]) / ("thread-" + uid + ".bundle")
        marker.mkdir()
        (marker / "index").touch()
        resumed, = self.connection(("thread/resume", {"threadId": uid}))
        self.assertEqual(resumed["result"]["home"], self.b["home"])
        session = "sessions?tool=codex&native_id=" + uid
        self.assertEqual(self.s.api("GET", session)[1]["items"][0]["evidence"], "name_match")
        marker.rename(Path(self.a["home"]) / marker.name)
        listed = [{"id": uid, "cwd": "/fixture/work"}]
        (Path(self.b["home"]) / "listed-fixture.json").write_text(json.dumps(listed))
        fork, page = self.connection(("thread/fork", {"threadId": uid}), ("thread/list", {}))
        self.assertEqual(fork["result"]["home"], self.b["home"])
        self.assertEqual(page["result"]["data"], listed)
        self.assertEqual(self.s.api("GET", session)[1]["items"][0]["evidence"], "codex_listed")
        first, = self.connection(("thread/start", {}))
        self.assertEqual(first["result"]["home"], self.a["home"])

    def test_cold_resume_fork_and_denials_never_select_a_different_profile(self):
        (first,), (other,) = [self.connection(("thread/start",{})) for _ in range(2)]
        ua, ub = [row["result"]["thread"]["id"] for row in (first,other)]
        self.assertEqual([row["result"]["home"] for row in (first,other)], [self.a["home"],self.b["home"]])
        misleading = self.a["home"]+"/wrong-path.jsonl"
        failed, resumed, foreign = self.connection(("thread/resume",{"threadId":str(uuid.uuid4())}),
            ("thread/resume",{"threadId":ub,"path":misleading}),
            ("thread/fork",{"threadId":ua,"path":misleading}))
        self.assertIn("error",failed)
        self.assertEqual(resumed["result"]["home"],self.b["home"])
        self.assertEqual(foreign["error"]["code"],-32001)
        self.assertIn("Open a new connection", foreign["error"]["message"])
        bad, fork = self.connection(("thread/resume",{"threadId":ub,"history":[]}),
                                    ("thread/fork",{"threadId":ub,"path":misleading}))
        self.assertEqual(bad["error"]["code"],-32001)
        self.assertIn("inline history",bad["error"]["message"])
        child = fork["result"]["thread"]["id"]
        self.assertNotEqual(child,ub)
        result, = self.connection(("thread/resume",{"threadId":child}))
        self.assertEqual(result["result"]["home"],self.b["home"])
        accounts = self.s.api("GET","accounts?tool=codex")[1]["items"]
        revision = next(c["revision"] for c in accounts if c["id"] == self.b["id"])
        self.assertEqual(self.s.api("PATCH","accounts/"+str(self.b["id"]),
                                    {"enabled":False,"revision":revision})[0],200)
        result, = self.connection(("thread/read",{"threadId":ub}))
        self.assertEqual(result["error"]["code"],-32001)
        self.assertIn("disabled",result["error"]["message"])

    def test_private_replay_failure_does_not_dispatch_or_retry_the_activation(self):
        for c in (self.a,self.b):
            (Path(c["home"])/"wrong-capabilities").touch()
        result, = self.connection(("thread/start",{}))
        self.assertIn("error",result)
        self.assertFalse(self.s.api("GET","sessions")[1]["items"])
        rows = self.s.api("GET","startups")[1]["items"]
        self.assertEqual([row["state"] for row in rows],["exec_failed"])

    def test_bound_list_confirms_before_reply_and_does_not_expose_historical_conflicts(self):
        db_only = str(uuid.uuid4())
        listed = {"id":db_only, "cwd":"/fixture/work", "name":"private fixture"}
        (Path(self.a["home"])/"listed-fixture.json").write_text(json.dumps([listed]))
        _, page = self.connection(("thread/start",{}),("thread/list",{}))
        self.assertEqual(page["result"]["data"],[listed])
        sessions = self.s.api("GET","sessions?native_id="+db_only)[1]["items"]
        self.assertEqual([(s["evidence"],s["last_routed_ms"]) for s in sessions],[("codex_listed",None)])
        resumed, = self.connection(("thread/resume",{"threadId":db_only}))
        self.assertEqual(resumed["result"]["home"],self.a["home"])
        (Path(self.b["home"])/"listed-fixture.json").write_text(json.dumps([listed]))
        _, rejected = self.connection(("thread/start",{}),("thread/list",{}))
        self.assertIn("error",rejected)
        self.assertNotIn("result",rejected)

    @contextmanager
    def live_connection(self):
        with subprocess.Popen([svc.LAUNCHER,"codex","app-server"],env=self.s.env,cwd=self.s.root,
                              stdin=subprocess.PIPE,stdout=subprocess.PIPE,text=True) as child:
            try:
                def rpc(method,params):
                    child.stdin.write(json.dumps({"id":7,"method":method,"params":params})+"\n")
                    child.stdin.flush()
                    self.assertTrue(select.select([child.stdout],[],[],8)[0])
                    return json.loads(child.stdout.readline())
                self.assertIn("result",rpc("initialize",{}))
                child.stdin.write('{"method":"initialized"}\n')
                yield rpc
            finally:
                child.terminate()
                child.wait(timeout=4)

    def test_disabling_the_bound_profile_blocks_another_start_not_existing_turn_traffic(self):
        with self.live_connection() as rpc:
            first = rpc("thread/start",{})["result"]
            self.assertEqual(first["home"],self.a["home"])
            self.assertEqual(self.s.api("PATCH","accounts/"+str(self.a["id"]),
                                        {"enabled":False,"revision":self.a["revision"]})[0],200)
            self.assertIn("error",rpc("thread/start",{}))
            self.assertIn("result",rpc("turn/interrupt",{"threadId":first["thread"]["id"]}))
        self.assertEqual(len(self.s.api("GET","sessions")[1]["items"]),1)

    def test_caller_terminal_and_isolation_env_replays_handshake_cleanly(self):
        (Path(self.b["home"])/"fixture-identity.json").write_text('{"account":{"email":"fixture@example.test"}}')
        caller_env = dict(
            self.s.env,
            TERM="xterm-256color",
            TERM_PROGRAM="vscode",
            TERM_PROGRAM_VERSION="1.99.0",
            CODEX_INTERNAL_ORIGINATOR_OVERRIDE="custom_client",
            NO_PROXY="*",
            no_proxy="*",
            HTTP_PROXY="http://caller-proxy.invalid:3128",
            HTTPS_PROXY="http://caller-proxy.invalid:3128",
            DBUS_SESSION_BUS_ADDRESS="unix:path=/tmp/unused-dbus",
            XDG_CONFIG_HOME=str(self.s.root/"xdg-cfg"),
            XDG_STATE_HOME=str(self.s.root/"xdg-state"),
            XDG_CACHE_HOME=str(self.s.root/"xdg-cache"),
            XDG_DATA_HOME=str(self.s.root/"xdg-data"),
            CCP_LAUNCH_ID="stale-launch",
            CCP_OBSERVE_TICKET="stale-ticket",
        )
        hellos = []
        account, listed, started = self.connection(
            ("account/read", {"refreshToken": False}),
            ("thread/list", {}),
            ("thread/start", {}),
            env=caller_env,
            hello_out=hellos,
        )
        self.assertEqual(hellos[0]["result"]["userAgent"], "custom_client/0.171.0 vscode/1.99.0")
        self.assertEqual(account["result"]["account"]["email"], "fixture@example.test")
        self.assertEqual(listed["result"]["data"], [])
        self.assertEqual(started["result"]["home"], self.a["home"])
        uid = started["result"]["thread"]["id"]
        hellos.clear()
        resumed, = self.connection(
            ("thread/resume", {"threadId": uid}),
            env=dict(caller_env, KITTY_WINDOW_ID="7"),
            hello_out=hellos,
        )
        self.assertEqual(hellos[0]["result"]["userAgent"], "custom_client/0.171.0 kitty")
        self.assertEqual(resumed["result"]["home"], self.a["home"])

    def test_debug_logs_only_mismatch_keys_on_replay_failure(self):
        for c in (self.a, self.b):
            (Path(c["home"])/"wrong-capabilities").touch()
        stderr = []
        result, = self.connection(
            ("thread/start", {}),
            env=dict(self.s.env, CC_PROFILE_DEBUG="1"),
            stderr_out=stderr,
        )
        self.assertIn("error", result)
        lines = [l for l in stderr[0].splitlines() if "handshake replay mismatch on keys:" in l]
        self.assertEqual(lines, ["ccp: codex handshake replay mismatch on keys: changedProtocol"])

    def test_ephemeral_fork_can_be_read_on_its_live_connection_but_is_never_bound(self):
        with self.live_connection() as rpc:
            parent = rpc("thread/start",{})["result"]["thread"]["id"]
            fork = rpc("thread/fork",{"threadId":parent,"ephemeral":True})["result"]["thread"]
            self.assertEqual((fork["ephemeral"],fork["forkedFromId"]),(True,parent))
            self.assertEqual(rpc("thread/read",{"threadId":fork["id"]})["result"]["thread"]["id"],fork["id"])
        self.assertFalse(self.s.api("GET","sessions?native_id="+fork["id"])[1]["items"])
        denied, = self.connection(("thread/read",{"threadId":fork["id"]}))
        self.assertIn("error",denied)
