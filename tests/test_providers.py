"""Exercise dashboard-only accounts against the real daemon and local refusing proxies."""
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
from pathlib import Path
from queue import Queue
from threading import Event, Thread
import time
import unittest

import test_service


class Providers(unittest.TestCase):
    def setUp(self):
        self.s = test_service.Service("test_web_authenticates_reads_and_mutations")
        self.addCleanup(self.s.doCleanups)
        self.s.setUp()
        self.path = Path(self.s.env["CC_PROFILE_DATA_PATH"]) / "providers.json"

    def restart(self, **env):
        self.s.stop()
        self.s.env.update(env)
        self.s.start()
        self.s.session = self.s.api("POST", "login", {"password": self.s.password})[1]["session"]

    def api(self, method="GET", suffix="", body=None, status=200):
        code, data, _ = self.s.api(method, "providers" + suffix, body)
        self.assertEqual(code, status, data)
        self.assertNotIn("private-key", json.dumps(data))
        self.assertNotIn("private-password", json.dumps(data))
        return data

    def add(self, provider="zai", **kwargs):
        return self.api("POST", "", {"provider": provider, "config": {"api_key": "private-key"}, **kwargs}, 201)

    def test_config_and_proxy_secrets_are_write_only_and_independent_of_profiles(self):
        self.assertEqual(self.s.api("GET", "providers", extra={"X-CCP-Session": ""})[0], 403)
        catalog = self.api()["catalog"]
        self.assertEqual({d["id"] for d in catalog}, {"together", "fireworks", "zai", "bigmodel", "moonshot", "kimi", "deepinfra"})
        self.assertFalse(self.path.exists())
        self.api("POST", "", {"provider": "codex"}, 400)
        self.api("POST", "", {"provider": "together", "config": {"api_key": "bad\nkey"}}, 400)
        self.api("POST", "", {"provider": "fireworks", "config": {"api_key": "private-key", "other": "x"}}, 400)
        a = self.add("moonshot", proxy_mode="custom", proxy_url="http://me:private-password@localhost:3128",
                     config={"region": "global", "api_key": "private-key"})
        self.assertEqual(self.path.stat().st_mode & 0o777, 0o600)
        self.assertEqual(a["proxy_url"], {"url": "http://localhost:3128/", "credentials_saved": True})
        self.assertEqual(a["config"], {"region": "global"})
        self.assertEqual(a["saved_secrets"], ["api_key"])
        path = "/" + a["id"]
        self.api("PATCH", path, {"revision": 1, "provider": "zai"}, 400)
        self.api("PATCH", path, {"revision": 1, "config": {"region": "cn"}}, 400)
        self.api("PATCH", path, {"revision": 1, "proxy_url": "socks5://x"}, 400)
        self.api("PATCH", path, {"revision": 1, "label": "Work", "config": {"api_key": ""}})
        self.api("DELETE", path, {"revision": 1}, 409)
        self.add("moonshot", label="Other", enabled=False, config={"region":"cn","api_key":"private-key2"})
        self.restart()
        self.assertEqual(len(self.api()["items"]), 2)
        self.assertIn("private-password", self.path.read_text())
        self.assertIn('"private-key"', self.path.read_text())
        self.assertEqual(self.s.api("GET", "accounts?tool=codex")[1]["items"], [])
        self.api("PATCH", path, {"revision": 2, "proxy_mode": "direct", "enabled": False})
        self.assertNotIn("private-password", self.path.read_text())
        self.assertEqual(self.api("POST", "/refresh", {})["queued"], 0)
        self.api("DELETE", path, {"revision": 3})
        self.assertNotIn('"private-key"', self.path.read_text())
        self.assertEqual(len(self.api()["items"]), 1)

    def test_unsafe_file_isolated_from_router(self):
        self.path.write_text("[]")
        self.path.chmod(0o644)
        self.restart()
        self.api(status=503)
        self.assertEqual(self.s.api("GET", "accounts?tool=claude")[0], 200)
        self.assertEqual(self.path.read_text(), "[]")

    def proxy(self, gate):
        calls = Queue()

        class Refuse(BaseHTTPRequestHandler):
            def do_CONNECT(self):
                calls.put((self.path, self.headers.get("Proxy-Authorization")))
                gate.wait(6)
                self.send_error(502)

            def log_message(self, *args):
                pass

        server = ThreadingHTTPServer(("127.0.0.1", 0), Refuse)
        self.addCleanup(server.server_close)
        self.addCleanup(server.shutdown)
        self.addCleanup(gate.set)
        Thread(target=server.serve_forever, daemon=True).start()
        return "127.0.0.1:%d" % server.server_port, calls

    def test_proxy_selection_deduplication_and_obsolete_completions(self):
        gate = Event()
        inherited, first = self.proxy(gate)
        custom, second = self.proxy(gate)
        self.restart(HTTPS_PROXY="http://" + inherited)
        a = self.add()
        b = self.add("together", proxy_mode="custom", proxy_url="http://me:private-password@" + custom)
        self.assertEqual(self.api("POST", "/refresh", {})["queued"], 2)
        self.assertEqual(first.get(timeout=4), ("api.z.ai:443", None))
        dest, auth = second.get(timeout=4)
        self.assertEqual(dest, "api.together.ai:443")
        self.assertTrue(auth.startswith("Basic "))
        self.assertEqual(self.api("POST", "/refresh", {"stale_only": True})["queued"], 0)
        self.api("PATCH", "/" + a["id"], {"revision": 1, "enabled": False, "proxy_mode": "direct"})
        self.api("POST", "/refresh", {"id": a["id"], "revision": 1}, 409)
        gate.set()
        for _ in range(100):
            items = self.api()["items"]
            if not any(v["reading"]["loading"] for v in items):
                break
            time.sleep(0.05)
        self.assertIsNone(items[0]["reading"]["error"])
        self.assertIn("proxy", items[1]["reading"]["error"])
        self.assertGreater(items[1]["reading"]["retry_ms"], time.time() * 1000)
        self.assertEqual(self.api("POST", "/refresh", {"stale_only": True})["queued"], 0)
        gate.clear()
        self.assertEqual(self.api("POST", "/refresh", {"id": b["id"], "revision": 1})["queued"], 1)
        self.assertEqual(second.get(timeout=4)[0], "api.together.ai:443")
        self.assertEqual(self.api("POST", "/refresh", {})["queued"], 0)
        gate.set()
        for _ in range(100):
            if not self.api()["items"][1]["reading"]["loading"]:
                break
            time.sleep(0.05)
        self.assertEqual(self.api("POST", "/refresh", {})["queued"], 1)
        self.assertEqual(second.get(timeout=4)[0], "api.together.ai:443")
        self.assertTrue(first.empty() and second.empty())
