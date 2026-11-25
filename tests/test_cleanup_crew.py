"""Tests for bin/cleanup-crew. Run: python3 -m unittest discover -s tests

Every test gets its own temporary HOME, a fake `claude` command and fake MCP servers, so the
real ~/.claude.json and settings are never read or written.
"""

import http.server
import importlib.machinery
import importlib.util
import json
import os
import shutil
import subprocess
import sys
import tempfile
import threading
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
SCRIPT = ROOT / "bin" / "cleanup-crew"
FAKE_CLAUDE = ROOT / "tests" / "fake_claude.py"
FAKE_SERVER = ROOT / "tests" / "fake_mcp_server.py"

loader = importlib.machinery.SourceFileLoader("cleanup_crew", str(SCRIPT))
spec = importlib.util.spec_from_loader("cleanup_crew", loader)
cc = importlib.util.module_from_spec(spec)
sys.modules["cleanup_crew"] = cc
loader.exec_module(cc)

ENV_KEYS = ("HOME", "XDG_CONFIG_HOME", "XDG_DATA_HOME", "CLAUDE_CONFIG_DIR", "CLEANUP_CREW_CLAUDE",
            "CLEANUP_CREW_NOW", "CLEANUP_CREW_PROCESS_START", "ENABLE_TOOL_SEARCH")


def stdio(n=3):
    return {"type": "stdio", "command": sys.executable, "args": [str(FAKE_SERVER), str(n)], "env": {}}


class Base(unittest.TestCase):
    def setUp(self):
        self.saved = {k: os.environ.get(k) for k in ENV_KEYS}
        # resolve(): on macOS /var is a link to /private/var, and a process cwd is the real path
        self.tmp = Path(tempfile.mkdtemp(prefix="cleanup-crew-test-")).resolve()
        self.home = self.tmp / "home"
        (self.home / ".claude").mkdir(parents=True)
        self.proj = self.tmp / "proj"
        self.proj.mkdir()
        fake = self.tmp / "claude"
        fake.write_text(f"#!/bin/sh\nexec '{sys.executable}' '{FAKE_CLAUDE}' \"$@\"\n")
        fake.chmod(0o755)
        for k in ENV_KEYS:
            os.environ.pop(k, None)
        os.environ.update({
            "HOME": str(self.home),
            "CLEANUP_CREW_CLAUDE": str(fake),
            "CLEANUP_CREW_NOW": "1800000000",
            # hooks in tests have no Claude Code parent: say the process started after any /clean
            "CLEANUP_CREW_PROCESS_START": "1900000000",
        })
        self.write_claude_json({
            "mcpServers": {"github": stdio(4), "notes": stdio(2)},
            "projects": {
                str(self.proj): {"mcpServers": {"cad": stdio(6), "cad-live": stdio(1)}},
            },
        })

    def tearDown(self):
        for k, v in self.saved.items():
            if v is None:
                os.environ.pop(k, None)
            else:
                os.environ[k] = v
        shutil.rmtree(self.tmp, ignore_errors=True)

    def write_claude_json(self, data):
        (self.home / ".claude.json").write_text(json.dumps(data))

    def claude_json(self):
        return json.loads((self.home / ".claude.json").read_text())

    def state(self):
        return json.loads((self.home / ".local/share/cleanup-crew/state.json").read_text())

    def hook(self, event, **data):
        data.setdefault("cwd", str(self.home))
        r = subprocess.run([sys.executable, str(SCRIPT), "hook", event], input=json.dumps(data),
                           capture_output=True, text=True, env=os.environ, timeout=120)
        self.assertEqual(r.returncode, 0, r.stderr)
        return json.loads(r.stdout) if r.stdout.strip() else None


class FindServers(Base):
    def test_all_scopes_and_switched_off_project_servers(self):
        (self.proj / ".mcp.json").write_text(json.dumps({"mcpServers": {"shared": stdio(), "off": stdio()}}))
        (self.proj / ".claude").mkdir()
        (self.proj / ".claude/settings.local.json").write_text(json.dumps({"disabledMcpjsonServers": ["off"]}))
        got = {(s.scope, s.name) for s in cc.find_servers()}
        self.assertEqual(got, {("user", "github"), ("user", "notes"), ("local", "cad"),
                               ("local", "cad-live"), ("project", "shared")})

    def test_applies_to(self):
        s = cc.Server("x", "local", {}, str(self.proj))
        self.assertTrue(cc.applies_to(s, str(self.proj)))
        self.assertTrue(cc.applies_to(s, str(self.proj / "sub")))
        self.assertFalse(cc.applies_to(s, str(self.proj) + "-other"))
        self.assertTrue(cc.applies_to(cc.Server("y", "user", {}), "/anywhere"))

    def test_protected_tools(self):
        self.assertTrue(cc.protected_tool("claude_ai_Gmail", []))
        self.assertTrue(cc.protected_tool("plugin_foo_bar", []))
        self.assertTrue(cc.protected_tool("cad-live", ["cad-live"]))
        self.assertTrue(cc.protected_tool("my_srv", ["my.srv"]))
        self.assertFalse(cc.protected_tool("github", ["cad"]))


class Measure(Base):
    def test_stdio_pages_and_log_lines(self):
        c = cc.measure(cc.Server("github", "user", stdio(5)))
        self.assertEqual(c.error, "")
        self.assertEqual(c.tools, 5)
        self.assertGreater(c.full, c.names)
        self.assertGreater(c.names, 0)

    def test_missing_command(self):
        c = cc.measure(cc.Server("x", "user", {"command": "/no/such/thing"}))
        self.assertIn("cannot start", c.error)
        self.assertEqual(c.tools, 0)

    def test_server_that_exits(self):
        c = cc.measure(cc.Server("x", "user", {"command": "true"}))
        self.assertTrue(c.error)

    def test_env_expansion(self):
        os.environ["CC_TEST_N"] = "7"
        try:
            cfg = {"command": sys.executable, "args": [str(FAKE_SERVER), "${CC_TEST_N}"]}
            self.assertEqual(cc.measure(cc.Server("x", "user", cfg)).tools, 7)
            self.assertEqual(cc.expand("${NOPE_NOT_SET:-dflt}"), "dflt")
        finally:
            del os.environ["CC_TEST_N"]

    def test_cost_math(self):
        tools = [{"name": "a", "description": "d" * 300, "inputSchema": {"type": "object"}}]
        c = cc.cost_of("srv", tools, "")
        self.assertEqual(c.names, round(len("mcp__srv__a\n") / cc.CHARS_PER_TOKEN))
        self.assertGreater(c.full, 100)

    def _serve(self, handler):
        srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), handler)
        threading.Thread(target=srv.serve_forever, daemon=True).start()
        self.addCleanup(srv.server_close)
        self.addCleanup(srv.shutdown)
        return f"http://127.0.0.1:{srv.server_address[1]}/mcp"

    def test_http_json_and_sse_answers(self):
        tools = [{"name": "t1", "inputSchema": {"type": "object"}}, {"name": "t2"}]

        class H(http.server.BaseHTTPRequestHandler):
            def log_message(self, *a):
                pass

            def do_POST(self):
                msg = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
                if "id" not in msg:
                    self.send_response(202)
                    self.end_headers()
                    return
                if msg["method"] == "initialize":
                    body = json.dumps({"jsonrpc": "2.0", "id": msg["id"], "result": {"capabilities": {}}})
                    self.send_response(200)
                    self.send_header("Content-Type", "application/json")
                    self.send_header("Mcp-Session-Id", "abc")
                    self.end_headers()
                    self.wfile.write(body.encode())
                    return
                assert self.headers["Mcp-Session-Id"] == "abc"
                body = json.dumps({"jsonrpc": "2.0", "id": msg["id"], "result": {"tools": tools}})
                self.send_response(200)
                self.send_header("Content-Type", "text/event-stream")
                self.end_headers()
                self.wfile.write(f"event: message\ndata: {body}\n\n".encode())

        url = self._serve(H)
        c = cc.measure(cc.Server("remote", "user", {"type": "http", "url": url}))
        self.assertEqual((c.error, c.tools), ("", 2))

    def test_http_login_needed(self):
        class H(http.server.BaseHTTPRequestHandler):
            def log_message(self, *a):
                pass

            def do_POST(self):
                self.send_response(401)
                self.end_headers()

        c = cc.measure(cc.Server("remote", "user", {"type": "http", "url": self._serve(H)}))
        self.assertIn("login", c.error)


class Basis(Base):
    def test_tool_search_settings(self):
        self.assertEqual(cc.tool_search_basis(100), "deferred")  # default: on
        os.environ["ENABLE_TOOL_SEARCH"] = "false"
        self.assertEqual(cc.tool_search_basis(100), "full")
        os.environ["ENABLE_TOOL_SEARCH"] = "auto:5"
        self.assertEqual(cc.tool_search_basis(9_999), "full")
        self.assertEqual(cc.tool_search_basis(10_001), "deferred")
        del os.environ["ENABLE_TOOL_SEARCH"]
        (self.home / ".claude/settings.json").write_text(json.dumps({"env": {"ENABLE_TOOL_SEARCH": "0"}}))
        self.assertEqual(cc.tool_search_basis(100), "full")


class CleanCycle(Base):
    def test_dry_run_changes_nothing(self):
        before = self.claude_json()
        out = cc.do_clean(str(self.home), "s0", dry_run=True)
        self.assertIn("would remove 4 MCP server(s), 13 tools", out)
        self.assertEqual(self.claude_json(), before)

    def test_clean_keep_list_backup_and_restore(self):
        cc.do_keep(["cad-live"], True)
        out = cc.do_clean(str(self.home), "s0")
        self.assertIn("removed 3 MCP server(s), 12 tools", out)
        self.assertIn("Kept (keep-list): cad-live", out)
        cj = self.claude_json()
        self.assertEqual(cj["mcpServers"], {})
        self.assertEqual(list(cj["projects"][str(self.proj)]["mcpServers"]), ["cad-live"])
        # local scope was removed from inside the project folder
        log = [json.loads(x) for x in (self.home / "fake-claude.log").read_text().splitlines()]
        self.assertIn({"args": ["mcp", "remove", "-s", "local", "cad"], "cwd": str(self.proj)}, log)
        st = self.state()
        self.assertEqual(st["cycle"]["n"], 1)
        self.assertEqual(st["cycle"]["tools"], 12)
        self.assertEqual(st["cycle"]["basis"], "deferred")
        self.assertEqual(len(list(Path(st["cycle"]["backup"]).glob("*.json"))), 3)

        out = cc.do_restore("all")
        self.assertIn("restored", out)
        cj = self.claude_json()
        self.assertEqual(set(cj["mcpServers"]), {"github", "notes"})
        self.assertEqual(set(cj["projects"][str(self.proj)]["mcpServers"]), {"cad", "cad-live"})
        self.assertIsNone(self.state()["cycle"])
        self.assertIn("restored", self.state()["history"][-1]["end_reason"])

    def test_nothing_to_clean(self):
        self.write_claude_json({})
        self.assertIn("nothing to clean", cc.do_clean(str(self.home), "s0"))

    def test_project_mcp_json_switched_off_not_edited(self):
        self.write_claude_json({"projects": {str(self.proj): {}}})
        mcp = {"mcpServers": {"shared": stdio(2)}}
        (self.proj / ".mcp.json").write_text(json.dumps(mcp))
        out = cc.do_clean(str(self.proj), "s0")
        self.assertIn("removed 1 MCP server(s)", out)
        self.assertEqual(json.loads((self.proj / ".mcp.json").read_text()), mcp)
        local = json.loads((self.proj / ".claude/settings.local.json").read_text())
        self.assertEqual(local["disabledMcpjsonServers"], ["shared"])
        self.assertEqual(cc.find_servers(), [])
        cc.do_restore("shared")
        self.assertNotIn("disabledMcpjsonServers",
                         json.loads((self.proj / ".claude/settings.local.json").read_text()))


class Hooks(Base):
    def start(self):
        r = self.hook("prompt", prompt="/clean", session_id="s0")
        self.assertEqual(r["decision"], "block")
        self.assertIn("removed 4 MCP server(s)", r["reason"])
        return self.state()["cycle"]["per_session"]

    def test_clean_prompt_is_blocked_and_counting_works(self):
        per = self.start()
        self.assertGreater(per, 0)
        # the /clean session itself never counts
        self.assertIsNone(self.hook("prompt", prompt="hello", session_id="s0"))
        # a new session counts once, however many prompts
        self.hook("prompt", prompt="hi", session_id="s1")
        self.hook("prompt", prompt="more", session_id="s1")
        self.hook("prompt", prompt="hi", session_id="s2")
        c = self.state()["cycle"]
        self.assertEqual(c["sessions"], ["s1", "s2"])
        self.assertEqual(c["saved"], 2 * per)
        # /clean stats is answered by the hook and does not count
        r = self.hook("prompt", prompt="/clean stats", session_id="s3")
        self.assertIn("2 session(s)", r["reason"])
        self.assertEqual(len(self.state()["cycle"]["sessions"]), 2)

    def test_process_started_before_clean_does_not_count(self):
        self.start()
        os.environ["CLEANUP_CREW_PROCESS_START"] = "1700000000"  # before the /clean
        self.hook("prompt", prompt="hi", session_id="s1")
        self.assertEqual(self.state()["cycle"]["sessions"], [])

    def test_server_back_ends_cycle_and_next_clean_starts_at_zero(self):
        per = self.start()
        self.hook("prompt", prompt="hi", session_id="s1")
        cj = self.claude_json()
        cj["mcpServers"]["github"] = stdio(4)
        self.write_claude_json(cj)
        self.hook("session-start", session_id="s2", source="startup")
        st = self.state()
        self.assertIsNone(st["cycle"])
        self.assertEqual(st["history"][-1]["saved"], per)
        self.assertIn("github", st["history"][-1]["end_reason"])
        self.hook("prompt", prompt="hi", session_id="s2")  # no cycle: nothing counted
        r = self.hook("prompt", prompt="/clean", session_id="s2")
        self.assertIn("Cycle 2 starts at 0", r["reason"])
        self.assertEqual(self.state()["cycle"]["saved"], 0)

    def test_local_server_elsewhere_does_not_end_cycle(self):
        self.start()
        cj = self.claude_json()
        cj["projects"]["/some/other"] = {"mcpServers": {"x": stdio()}}
        self.write_claude_json(cj)
        self.hook("session-start", session_id="s1", source="startup", cwd=str(self.home))
        self.assertIsNotNone(self.state()["cycle"])

    def test_mcp_tool_use_ends_cycle_and_uncounts_session(self):
        self.start()
        self.hook("prompt", prompt="hi", session_id="s1")
        self.hook("prompt", prompt="hi", session_id="s2")
        self.hook("tool-use", session_id="s2", tool_name="mcp__claude_ai_Gmail__search")
        self.hook("tool-use", session_id="s2", tool_name="mcp__plugin_x_y__z")
        self.assertIsNotNone(self.state()["cycle"])
        self.hook("tool-use", session_id="s2", tool_name="mcp__github__list_issues")
        st = self.state()
        self.assertIsNone(st["cycle"])
        self.assertEqual(st["history"][-1]["sessions"], 1)
        self.assertEqual([r["sid"] for r in st["queue"]], ["s1"])

    def test_keep_listed_tool_use_does_not_end_cycle(self):
        cc.do_keep(["cad-live"], True)
        self.hook("prompt", prompt="/clean", session_id="s0")
        self.hook("tool-use", session_id="s1", tool_name="mcp__cad-live__draw")
        self.assertIsNotNone(self.state()["cycle"])

    def test_bad_hook_input_is_ignored(self):
        r = subprocess.run([sys.executable, str(SCRIPT), "hook", "prompt"], input="not json",
                           capture_output=True, text=True, env=os.environ)
        self.assertEqual((r.returncode, r.stdout), (0, ""))

    def test_not_a_clean_command(self):
        self.assertIsNone(self.hook("prompt", prompt="/cleanup the docs", session_id="s1"))
        self.assertIsNone(self.hook("prompt", prompt="please /clean", session_id="s1"))


class Usage(Base):
    def test_payload_matches_the_worker(self):
        self.hook("prompt", prompt="/clean", session_id="s0")
        self.hook("prompt", prompt="hi", session_id="s1")
        self.hook("prompt", prompt="hi", session_id="s2")
        self.assertIn("nothing to send", cc.do_send(dry_run=True))  # sessions still open
        self.hook("session-end", session_id="s1", reason="exit")
        body = json.loads(cc.do_send(dry_run=True))
        self.assertEqual(len(body["sessions"]), 1)
        rec = body["sessions"][0]
        self.assertEqual(sorted(rec), sorted(["v", "id", "seq", "day", "cycle", "servers", "tools", "tokens",
                                              "full_tokens", "basis", "exact"]))
        node = shutil.which("node")
        if not node or not (ROOT / "worker/src/validate.js").is_file():
            self.skipTest("node or worker/ not found: worker validation not checked")
        # the day must be plausible for the Worker: use today
        import datetime
        rec["day"] = datetime.date.today().isoformat()
        check = (
            f"import {{ parsePayload }} from '{ROOT / 'worker/src/validate.js'}';"
            f"const r = parsePayload({json.dumps(body)}); console.log(JSON.stringify(r.error || 'ok'));"
        )
        r = subprocess.run([node, "--input-type=module", "-e", check], capture_output=True, text=True)
        self.assertEqual(r.stdout.strip(), '"ok"', r.stderr)

    def test_send_off_by_default(self):
        self.hook("prompt", prompt="/clean", session_id="s0")
        self.hook("prompt", prompt="hi", session_id="s1")
        self.hook("session-end", session_id="s1")
        self.assertIn("sharing is off", cc.do_send())

    def test_send_posts_and_empties_queue(self):
        got = []

        class H(http.server.BaseHTTPRequestHandler):
            def log_message(self, *a):
                pass

            def do_POST(self):
                got.append(json.loads(self.rfile.read(int(self.headers["Content-Length"]))))
                body = json.dumps({"ok": True, "new": 1}).encode()
                self.send_response(200)
                self.end_headers()
                self.wfile.write(body)

        srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), H)
        threading.Thread(target=srv.serve_forever, daemon=True).start()
        self.addCleanup(srv.server_close)
        self.addCleanup(srv.shutdown)
        cfg = cc.Config.load()
        cfg.share, cfg.url = True, f"http://127.0.0.1:{srv.server_address[1]}"
        cfg.save()
        self.hook("prompt", prompt="/clean", session_id="s0")
        self.hook("prompt", prompt="hi", session_id="s1")
        self.hook("session-end", session_id="s1")
        self.assertIn("sent 1", cc.do_send())
        self.assertEqual(len(got[-1]["sessions"]), 1)
        self.assertEqual(self.state()["queue"], [])
        self.assertEqual(self.state()["sent"], 1)


class Install(Base):
    def test_install_twice_then_uninstall_keeps_other_hooks(self):
        other = {"hooks": {"SessionStart": [{"hooks": [{"type": "command", "command": "mine"}]}]}, "x": 1}
        (self.home / ".claude/settings.json").write_text(json.dumps(other))
        cc.do_install()
        cc.do_install()
        s = json.loads((self.home / ".claude/settings.json").read_text())
        self.assertEqual(len(s["hooks"]["SessionStart"]), 2)
        self.assertEqual(s["hooks"]["PostToolUse"][0]["matcher"], "mcp__.*")
        self.assertEqual(len(s["hooks"]["UserPromptSubmit"]), 1)
        self.assertTrue((self.home / ".claude/commands/clean.md").is_file())
        self.assertTrue(os.access(self.home / ".local/bin/cleanup-crew", os.X_OK))
        cc.do_install(uninstall=True)
        s = json.loads((self.home / ".claude/settings.json").read_text())
        self.assertEqual(s, other)
        self.assertFalse((self.home / ".claude/commands/clean.md").exists())


class Misc(unittest.TestCase):
    def test_etime(self):
        self.assertEqual(cc._etime_seconds("05:03"), 303)
        self.assertEqual(cc._etime_seconds("1:00:00"), 3600)
        self.assertEqual(cc._etime_seconds("2-01:00:00"), 2 * 86400 + 3600)
        self.assertIsNone(cc._etime_seconds("bogus"))

    def test_claude_started_real_ps(self):
        # no override: walks the real process tree with the real ps; must not raise
        os.environ.pop("CLEANUP_CREW_PROCESS_START", None)
        got = cc.claude_started()
        self.assertTrue(got is None or isinstance(got, float))
        self.assertTrue(cc._ps(os.getpid(), "ppid", "etime", "comm").split()[0].isdigit())

    def test_fmt(self):
        self.assertEqual([cc.fmt(x) for x in (5, 1234, 12345, 2_500_000)], ["5", "1.2k", "12k", "2.5M"])


if __name__ == "__main__":
    unittest.main()
