"""Run real launcher and daemon processes with a Claude fixture and two private homes."""
from concurrent.futures import ThreadPoolExecutor
import json
from pathlib import Path
import subprocess
import sys
from threading import Barrier
import unittest

import test_service as svc


SOURCE = "11111111-1111-4111-8111-111111111111"
MESSAGE = "22222222-2222-4222-8222-222222222222"
CHILD = "33333333-3333-4333-8333-333333333333"
OTHER = "44444444-4444-4444-8444-444444444444"
STREAM = ["--print", "--output-format", "stream-json", "--input-format", "stream-json",
          "--replay-user-messages", "--verbose", "--model", "sonnet",
          "--permission-mode", "default", "--permission-prompt-tool", "stdio"]


def fork(source=SOURCE, child=CHILD, message=None):
    at = ["--resume-session-at=" + message] if message else []
    return [*STREAM, "--resume=" + source, "--fork-session", *at, "--session-id=" + child, "-p", ""]


NATIVE = r'''
import json, os, pathlib, sys
args = sys.argv[1:]
if args == ["--version"]:
    print("2.1.329 (Claude Code)")
    sys.exit()
with open(os.environ["FIXTURE_CALLS"], "a") as calls:
    print(json.dumps([os.getenv("CLAUDE_CONFIG_DIR"), args]), file=calls)

def option(name):
    for index, arg in enumerate(args):
        if arg == name:
            return args[index + 1]
        if arg.startswith(name + "="):
            return arg.split("=", 1)[1]

session = option("--session-id")
source = option("--resume")
message = option("--resume-session-at")
assert "--no-session-persistence" not in args
assert ("--fork-session" in args) == bool(session and source)
sessions = pathlib.Path(os.environ["CLAUDE_CONFIG_DIR"]) / "sessions"
sessions.mkdir(exist_ok=True)
if source:
    copied = sessions.parent.glob("projects/*/" + source + ".jsonl")
    assert (sessions / source).is_file() or any(copied), "source resumed in the wrong account"
if message and message != "22222222-2222-4222-8222-222222222222":
    print('{"type":"error"}')
    print("unknown checkpoint", file=sys.stderr)
    sys.exit(41)
if session:
    (sessions / session).touch(exist_ok=False)
sys.stdout.buffer.write(sys.stdin.buffer.read())
print("native stderr", file=sys.stderr)
'''


@unittest.skipUnless(svc.DAEMON.is_file() and svc.LAUNCHER.is_file(), "build ccp and ccpd first")
class ClaudeFork(unittest.TestCase):
    def setUp(self):
        s = self.s = svc.Service("test_web_authenticates_reads_and_mutations")
        self.addCleanup(s.doCleanups)
        s.setUp()
        native = s.root / "bin" / "claude"
        native.write_text("#!" + sys.executable + "\n" + NATIVE)
        native.chmod(0o700)
        self.log = s.root / "native-calls.jsonl"
        s.env["FIXTURE_CALLS"] = str(self.log)
        self.assertEqual(s.api("PUT", "settings", {"routing_mode": "round_robin"})[0], 200)
        self.first = s.account("claude", "first")
        self.second = s.account("claude", "second")
        self.launch(self.first, [*STREAM, "--session-id=" + SOURCE, "-p", ""])

    def calls(self):
        return [json.loads(line) for line in self.log.read_text().splitlines()]

    def owners(self):
        rows = self.s.api("GET", "sessions?tool=claude")[1]["items"]
        return {row["native_id"]: row["config_id"] for row in rows}

    def launch(self, account, args):
        data = b'{"type":"control_request"}\n{"type":"user","text":"hi"}\r\n'
        result = subprocess.run([svc.LAUNCHER, "claude", *args], input=data, capture_output=True,
                                cwd=self.s.root, env=self.s.env, timeout=8)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual((result.stdout, result.stderr), (data, b"native stderr\n"))
        self.assertEqual(self.calls()[-1], [account["home"], args])

    def refuse(self, args, reason):
        before = self.calls()
        result = self.s.cli("claude", *args)
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(result.stdout, "")
        self.assertEqual(self.calls(), before)
        row = self.s.api("GET", "startups?tool=claude")[1]["items"][0]
        self.assertEqual(row["reason"], reason, result.stderr)

    def test_copied_transcripts_route_both_resume_forms_and_fork_without_rotating(self):
        project = Path(self.first["home"]) / "projects" / "workspace"
        project.mkdir(parents=True)
        debug = Path(self.second["home"]) / "debug"
        debug.mkdir()
        for uid in (MESSAGE, OTHER):
            (debug / (uid + ".txt")).write_text("failed resume")
            (project / (uid + ".jsonl")).write_text(json.dumps({"sessionId": uid}))
        self.launch(self.first, ["--resume=" + MESSAGE])
        self.launch(self.first, ["--resume", MESSAGE])
        self.launch(self.first, fork(source=OTHER))
        self.launch(self.first, ["--resume", CHILD])
        rows = self.s.api("GET", "sessions?tool=claude")[1]["items"]
        self.assertEqual({r["native_id"]: r["evidence"] for r in rows},
                         {SOURCE: "assigned", MESSAGE: "name_match", OTHER: "name_match", CHILD: "assigned"})
        self.assertEqual({r["config_id"] for r in rows}, {self.first["id"]})
        self.launch(self.second, ["--session-id", "55555555-5555-4555-8555-555555555555", *STREAM])

    def test_checkpoint_and_both_resumes_stay_on_source_owner_without_rotating(self):
        self.assertEqual(self.s.api("PUT", "current/claude", {"config_id": self.second["id"]})[0], 200)
        self.launch(self.first, fork(message=MESSAGE))
        self.launch(self.first, ["--resume=" + SOURCE])
        self.launch(self.first, ["--resume=" + CHILD])
        self.launch(self.first, [*STREAM, "--resume", CHILD, "-p", ""])
        self.launch(self.second, [*STREAM, "--session-id", OTHER])
        self.assertEqual(self.owners(), {SOURCE: self.first["id"], CHILD: self.first["id"],
                                         OTHER: self.second["id"]})
        startups = self.s.api("GET", "startups?tool=claude")[1]["items"]
        self.assertEqual([(r["intent"], r["native_id"], r["reason"]) for r in reversed(startups)],
                         [("new", SOURCE, "round_robin"), ("fork", CHILD, "sticky"),
                          ("resume", SOURCE, "sticky"), ("resume", CHILD, "sticky"),
                          ("resume", CHILD, "sticky"), ("new", OTHER, "round_robin")])

    def test_whole_fork_then_another_fork_from_the_child(self):
        self.launch(self.first, fork())
        self.launch(self.first, ["--session-id", OTHER, "--resume-session-at", MESSAGE,
                                 *STREAM, "--fork-session", "--resume", CHILD])
        self.launch(self.first, ["--resume", OTHER])
        self.refuse(fork(), "session_id_in_use")

    def test_unavailable_owners_and_occupied_children_never_launch(self):
        self.launch(self.second, [*STREAM, "--session-id", OTHER])
        self.refuse(fork(child=OTHER), "session_id_in_use")
        self.refuse(fork(source=MESSAGE), "unknown_session")
        home = Path(self.first["home"])
        moved = home.rename(self.s.root / "moved")
        self.refuse(fork(), "owner_missing")
        moved.rename(home)
        self.assertEqual(self.s.api("PATCH", f"accounts/{self.first['id']}",
                                    {"enabled": False, "revision": self.first["revision"]})[0], 200)
        self.refuse(fork(), "owner_disabled")
        self.assertEqual(self.owners(), {SOURCE: self.first["id"], OTHER: self.second["id"]})

    def test_invalid_forks_cannot_fall_through_to_new_or_resume(self):
        for args in [
            fork(child=SOURCE), [*fork(), "--fork-session"], [*fork(), "-r", SOURCE],
            [*fork(), "--session-id", OTHER],
            [*fork(message=MESSAGE), "--resume-session-at", OTHER],
            [*STREAM, "--resume", SOURCE, "--session-id", CHILD],
            [*STREAM, "--resume", SOURCE, "--fork-session"],
            [*STREAM, "--session-id", CHILD, "--fork-session"],
            [*STREAM, "--resume", SOURCE, "--resume-session-at", MESSAGE],
            ["--resume", SOURCE, "--fork-session", "--session-id", CHILD],
            [*fork(), "--no-session-persistence"], [*fork()[:-1], "text"],
        ]:
            with self.subTest(args=args):
                self.refuse(args, "unsupported_invocation")
        self.refuse(fork(message="bad-uuid"), "exact_id_required")
        self.assertEqual(self.owners(), {SOURCE: self.first["id"]})
        self.launch(self.second, [*STREAM, "--session-id", CHILD])

    def test_native_checkpoint_failure_is_final_and_keeps_the_reservation(self):
        args = fork(message=OTHER)
        result = self.s.cli("claude", *args)
        self.assertEqual((result.returncode, result.stdout, result.stderr),
                         (41, '{"type":"error"}\n', "unknown checkpoint\n"))
        self.assertEqual(self.calls()[1:], [[self.first["home"], args]])
        self.assertFalse((Path(self.first["home"]) / "sessions" / CHILD).exists())
        self.assertEqual(self.owners(), {SOURCE: self.first["id"], CHILD: self.first["id"]})
        self.refuse(fork(), "session_id_in_use")
        self.launch(self.first, ["--resume", SOURCE])

    def test_concurrent_claims_from_different_accounts_launch_exactly_once(self):
        self.launch(self.second, [*STREAM, "--session-id", OTHER])
        barrier = Barrier(2)

        def claim(source):
            barrier.wait(timeout=5)
            return self.s.cli("claude", *fork(source=source))

        with ThreadPoolExecutor(max_workers=2) as pool:
            results = list(pool.map(claim, [SOURCE, OTHER]))
        winner, loser = sorted(range(2), key=lambda i: results[i].returncode)
        self.assertEqual(results[winner].returncode, 0, results[winner].stderr)
        self.assertNotEqual(results[loser].returncode, 0)
        self.assertIn("already assigned", results[loser].stderr)
        account = [self.first, self.second][winner]
        args = fork(source=[SOURCE, OTHER][winner])
        self.assertEqual(self.calls()[2:], [[account["home"], args]])
        self.assertEqual(self.owners()[CHILD], account["id"])
        self.launch(account, ["--resume=" + CHILD])
