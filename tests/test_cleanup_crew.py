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

    def test_odd_answers_are_an_error_for_that_server_not_a_crash(self):
        # a server that answers with a string, a list or odd tool entries must not stop /clean
        script = self.tmp / "odd_server.py"
        script.write_text(
            "import sys, json\n"
            "mode = sys.argv[1]\n"
            "for line in sys.stdin:\n"
            "    m = json.loads(line)\n"
            "    if 'id' not in m:\n"
            "        continue\n"
            "    if m['method'] == 'initialize':\n"
            "        r = {'error': 'boom'} if mode == 'errstr' else {'result': [1]} if mode == 'reslist' else {'result': {}}\n"
            "    else:\n"
            "        r = {'result': {'tools': ['x']}}\n"
            "    r.update(jsonrpc='2.0', id=m['id'])\n"
            "    print(json.dumps(r), flush=True)\n"
        )
        for mode in ("errstr", "reslist", "toolstr"):
            c = cc.measure(cc.Server("odd", "user", {"command": sys.executable, "args": [str(script), mode]}))
            self.assertTrue(c.error, mode)
            self.assertEqual(c.tools, 0, mode)
        # and /clean --dry-run still lists the others
        self.write_claude_json({"mcpServers": {
            "odd": {"command": sys.executable, "args": [str(script), "reslist"]}, "github": stdio(4)}})
        out = cc.do_clean(str(self.proj), dry_run=True)
        self.assertIn("github", out)
        self.assertIn("not measured", out)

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

    def test_local_server_of_a_missing_project_folder_is_not_touched_in_the_home_folder(self):
        # `claude mcp` works on the folder it runs in; with the project gone it would run in the
        # home folder and remove/add the server there
        self.write_claude_json({"projects": {
            str(self.proj): {"mcpServers": {"cad": stdio(6)}},
            str(self.home): {"mcpServers": {"cad": stdio(2)}},
        }})
        out = cc.do_clean(str(self.home), "s0")
        self.assertIn("removed 2 MCP server(s)", out)
        cj = self.claude_json()
        self.assertEqual(cj["projects"][str(self.proj)]["mcpServers"], {})
        self.assertEqual(cj["projects"][str(self.home)]["mcpServers"], {})
        shutil.rmtree(self.proj)
        out = cc.do_restore("all")
        self.assertIn("the project folder is not there", out)
        # the home folder's own server came back, the gone project's server did not join it
        home_servers = self.claude_json()["projects"][str(self.home)]["mcpServers"]
        self.assertEqual(home_servers, {"cad": stdio(2)})
        # removing: the stale entry stays, the home folder's own server is not the one removed
        self.write_claude_json({"projects": {
            str(self.proj): {"mcpServers": {"cad": stdio(6)}},
            str(self.home): {"mcpServers": {"cad": stdio(2)}},
        }})
        why = cc.remove(cc.Server("cad", "local", stdio(6), str(self.proj)))
        self.assertIn("not there", why)
        self.assertEqual(list(self.claude_json()["projects"][str(self.home)]["mcpServers"]), ["cad"])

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
        self.hook("prompt", prompt="more", session_id="s1")
        self.assertEqual(self.state()["cycle"]["sessions"], [])
        # looked up and logged once, not at every prompt of that session
        log = (self.home / ".local/share/cleanup-crew/log.txt").read_text()
        self.assertEqual(log.count("session s1 not counted"), 1)
        self.assertEqual(self.state()["cycle"]["skipped"], ["s1"])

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

    def test_server_that_could_not_be_removed_does_not_end_the_cycle(self):
        # `claude mcp remove` fails for notes: it stays configured, but it never went away
        real = os.environ["CLEANUP_CREW_CLAUDE"]
        wrap = self.tmp / "claude-fails-notes"
        wrap.write_text(f'#!/bin/sh\ncase "$*" in *remove*notes*) echo nope >&2; exit 1;; esac\nexec \'{real}\' "$@"\n')
        wrap.chmod(0o755)
        os.environ["CLEANUP_CREW_CLAUDE"] = str(wrap)
        r = self.hook("prompt", prompt="/clean", session_id="s0")
        self.assertIn("Not removed:", r["reason"])
        self.assertIn("notes", self.claude_json()["mcpServers"])
        self.hook("session-start", session_id="s1", source="startup")
        self.assertIsNotNone(self.state()["cycle"])
        self.hook("tool-use", session_id="s1", tool_name="mcp__notes__read")
        self.assertIsNotNone(self.state()["cycle"])
        # a server that was removed and comes back still ends it
        cj = self.claude_json()
        cj["mcpServers"]["github"] = stdio(4)
        self.write_claude_json(cj)
        self.hook("session-start", session_id="s2", source="startup")
        self.assertIsNone(self.state()["cycle"])
        self.assertNotIn("notes", self.state()["history"][-1]["end_reason"])

    def test_a_failing_clean_command_is_still_answered_by_the_hook(self):
        cfg = self.home / ".config/cleanup-crew/config.toml"
        cfg.parent.mkdir(parents=True)
        cfg.write_text('keep = ["github"\n')  # broken TOML: the keep-list cannot be read
        r = self.hook("prompt", prompt="/clean", session_id="s0")
        self.assertEqual(r["decision"], "block")  # the prompt never reaches the model
        self.assertIn("/clean failed", r["reason"])
        self.assertIn("not valid TOML", r["reason"])
        self.assertIn("github", self.claude_json()["mcpServers"])  # nothing removed with a lost keep-list
        cfg.write_text('keep = ["github"]\n')
        cc.do_keep(["notes"], True)
        self.assertEqual(list(cfg.parent.glob(".*.tmp")), [])
        self.assertEqual(cc.Config.load().keep, ["github", "notes"])

    def test_bad_hook_input_is_ignored(self):
        r = subprocess.run([sys.executable, str(SCRIPT), "hook", "prompt"], input="not json",
                           capture_output=True, text=True, env=os.environ)
        self.assertEqual((r.returncode, r.stdout), (0, ""))

    def test_not_a_clean_command(self):
        self.assertIsNone(self.hook("prompt", prompt="/cleanup the docs", session_id="s1"))
        self.assertIsNone(self.hook("prompt", prompt="please /clean", session_id="s1"))


class StatusLine(unittest.TestCase):
    def test_same_name_in_two_scopes_shows_once(self):
        c = {"n": 1, "started": "2026-11-26T20:34:18", "sessions": ["a", "b"],
             "servers": ["solidcraft", "solidcraft", "solidcraft-live"], "saved": 100, "per_session": 50}
        line = cc.status_line(c)
        self.assertIn("without solidcraft, solidcraft-live,", line)
        self.assertEqual(line.count("solidcraft,"), 1)


class Usage(Base):
    def test_payload_matches_the_worker(self):
        self.hook("prompt", prompt="/clean", session_id="s0")
        self.hook("prompt", prompt="hi", session_id="s1")
        self.hook("prompt", prompt="hi", session_id="s2")
        self.assertIn("nothing to send", cc.do_send(dry_run=True))  # sessions still open
        self.hook("session-end", session_id="s1", reason="exit")
        body = json.loads(cc.do_send(dry_run=True))["/v1/usage"]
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

    def test_values_over_the_worker_limits_are_capped(self):
        rec = {"seq": 1, "day": "2027-01-15", "cycle": 1, "servers": 3, "tools": 9000, "tokens": 900_000,
               "full_tokens": 3_000_000, "basis": "full", "exact": 0}
        out = cc.payload([rec])["sessions"][0]
        self.assertEqual((out["tools"], out["tokens"], out["full_tokens"]), (5000, 500_000, 2_000_000))

    def test_a_refused_record_is_dropped_and_the_rest_still_goes(self):
        got = []

        class H(http.server.BaseHTTPRequestHandler):
            def log_message(self, *a):
                pass

            def do_POST(self):
                body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
                got.append([r["seq"] for r in body["sessions"]])
                bad = [i for i, r in enumerate(body["sessions"]) if r["seq"] == 2]
                code, reply = (400, {"ok": False, "error": f"record {bad[0]}: bad day"}) if bad else \
                    (200, {"ok": True, "new": len(body["sessions"])})
                data = json.dumps(reply).encode()
                self.send_response(code)
                self.end_headers()
                self.wfile.write(data)

        srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), H)
        threading.Thread(target=srv.serve_forever, daemon=True).start()
        self.addCleanup(srv.server_close)
        self.addCleanup(srv.shutdown)
        cfg = cc.Config.load()
        cfg.share, cfg.url = True, f"http://127.0.0.1:{srv.server_address[1]}"
        cfg.save()
        base = {"cycle": 1, "servers": 1, "tools": 1, "tokens": 5, "full_tokens": 9, "basis": "full",
                "exact": 0, "ended": True, "at": cc.now(), "sid": "x"}
        with cc.locked_state() as st:
            st["queue"] = [{**base, "seq": 1, "day": "2027-01-15"}, {**base, "seq": 2, "day": "2027-01-14"},
                           {**base, "seq": 3, "day": "2027-01-15"}]
        out = cc.do_send()
        self.assertIn("refused 1 session record(s); dropped", out)
        self.assertIn("sent 2 session record(s)", out)
        self.assertEqual(got, [[1, 2, 3], [1, 3]])
        self.assertEqual(self.state()["queue"], [])
        srv.shutdown()
        srv.server_close()
        # a server that is down keeps everything for next time
        with cc.locked_state() as st:
            st["queue"] = [{**base, "seq": 4, "day": "2027-01-15"}]
        self.assertIn("kept for next time", cc.do_send())
        self.assertEqual(len(self.state()["queue"]), 1)
        # records older than the Worker's window are dropped before they go out
        with cc.locked_state() as st:
            st["queue"] = [{**base, "seq": 5, "day": "2026-11-01"}]
        self.assertIn("nothing to send", cc.do_send())
        self.assertEqual(self.state()["queue"], [])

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
        # once a day by default: the clock starts at the send that went through
        cfg = cc.Config.load()
        self.assertEqual(cfg.every, "day")
        self.assertEqual(self.state()["last_send"], 1800000000)
        self.assertFalse(cc.send_due(cfg))
        os.environ["CLEANUP_CREW_NOW"] = str(1800000000 + 24 * 3600)
        self.assertTrue(cc.send_due(cfg))
        os.environ["CLEANUP_CREW_NOW"] = "1800000000"
        cfg.every = "change"
        cfg.save()
        cfg = cc.Config.load()
        self.assertEqual(cfg.every, "change")
        self.assertTrue(cc.send_due(cfg))
        self.assertIn("every session start", cc.do_stats())

    def test_send_every_defaults_to_day(self):
        self.assertTrue(cc.send_due(cc.Config.load()))  # never sent: due
        cfg = cc.Config.load()
        cfg.every = "hourly"
        cfg.save()
        self.assertEqual(cc.Config.load().every, "day")


SID = "0123abcd-0000-4000-8000-00000000beef"
OTHER = "99999999-0000-4000-8000-000000000000"


def turn(inp, cread, cwrite, out, sidechain=False, typ="assistant"):
    return json.dumps({"type": typ, "isSidechain": sidechain, "message": {"usage": {
        "input_tokens": inp, "cache_read_input_tokens": cread, "cache_creation_input_tokens": cwrite,
        "output_tokens": out, "service_tier": "standard"}}})


class Clear(Base):
    """/clear: the context it drops is counted; the session files move only when switched on."""

    def session(self, sid=SID, lines=None):
        base = self.home / ".claude"
        proj = base / "projects" / "-home-a"
        files = {
            f"projects/-home-a/{sid}.jsonl": "\n".join(lines if lines is not None else [
                json.dumps({"type": "user", "message": {"content": "hi"}}),
                turn(2, 60_000, 1_000, 500),
                turn(1, 70_000, 2_000, 300, sidechain=True),  # a subagent: not the conversation
                json.dumps({"type": "assistant", "message": {"usage": {}}}),  # an error turn: no counts
                json.dumps({"type": "user", "message": {"content": "more"}}),
            ]) + "\n",
            f"projects/-home-a/{sid}/tool-results/t.txt": "x",
            f"file-history/{sid}/f@v1": "x",
            f"session-env/{sid}/e": "x",
            f"todos/{sid}-agent-{sid}.json": "[]",
            f"plans/a-plan-of-{sid}.md": "x",
        }
        for rel, text in files.items():
            (base / rel).parent.mkdir(parents=True, exist_ok=True)
            (base / rel).write_text(text)
        (proj / "memory").mkdir(exist_ok=True)
        (proj / "memory" / "MEMORY.md").write_text("keep")
        (base / "plans" / "keep.md").write_text("keep")
        return proj / f"{sid}.jsonl"

    def noname(self, files="move", folder=True):
        cfg = self.home / ".config" / "noname"
        cfg.mkdir(parents=True, exist_ok=True)
        (cfg / "clear-files").write_text(files + "\n")
        out = self.tmp / "noname-cleared"
        if folder:
            (cfg / "clear-folder").write_text(str(out) + "\n")
            out.mkdir(exist_ok=True)  # noname makes it at its first move
        return out if folder else cfg / "cleared-sessions"

    def noname_move(self, out, sid=SID, day=None, keep_source=False):
        """What noname's /clear leaves: the session moved to <out>/<day>_<sid>/ (same layout)."""
        t = self.session(sid)
        day = day or cc.dt.date.fromtimestamp(cc.now()).isoformat()
        dest = out / f"{day}_{sid}" / "projects" / "-home-a"
        dest.mkdir(parents=True)
        shutil.copy2(t, dest / t.name)
        if not keep_source:
            t.unlink()
        return dest / t.name

    def test_noname_clear_counted_from_its_clear_folder(self):
        out = self.noname()
        (out / "unrelated-folder").mkdir(parents=True)
        self.noname_move(out, OTHER)  # cleared before cleanupCrew looked: not counted
        self.hook("prompt", prompt="hi", session_id="s1")
        self.assertEqual(self.state()["clears"]["count"], 0)
        self.noname_move(out, SID)
        self.hook("session-start", session_id="s2")
        self.hook("prompt", prompt="hi", session_id="s2")  # seen once, counted once
        st = self.state()
        self.assertEqual((st["clears"]["count"], st["clears"]["tokens"]), (1, 61_502))
        self.assertEqual([r["kind"] for r in st["queue"]].count("clear"), 1)
        self.assertIn(f"noname /clear: counted from its clear folder ({out})", cc.do_stats())

    def test_noname_clear_waits_for_the_move_to_finish(self):
        out = self.noname()
        self.hook("prompt", prompt="hi", session_id="s1")
        self.noname_move(out, SID, keep_source=True)  # copy done, source not deleted yet
        self.hook("prompt", prompt="hi", session_id="s1")
        self.assertEqual(self.state()["clears"]["count"], 0)
        (self.home / ".claude/projects/-home-a" / f"{SID}.jsonl").unlink()
        self.hook("prompt", prompt="hi", session_id="s1")
        self.assertEqual(self.state()["clears"]["count"], 1)

    def test_noname_old_folders_and_other_modes_are_not_counted(self):
        out = self.noname()
        self.hook("prompt", prompt="hi", session_id="s1")
        self.noname_move(out, SID, day="2020-01-01")
        self.hook("prompt", prompt="hi", session_id="s1")
        self.assertEqual(self.state()["clears"]["count"], 0)
        self.noname(files="delete")
        self.assertIsNone(cc.noname_clear_folder())
        self.assertIn("noname /clear: not counted", cc.do_stats())

    def test_noname_default_folder_and_no_noname(self):
        self.assertIsNone(cc.noname_clear_folder())
        self.assertNotIn("noname", cc.do_stats())
        self.assertEqual(self.noname(folder=False), cc.noname_clear_folder())

    def test_noname_folder_missing_is_not_a_first_look(self):
        out = self.noname()
        out.rmdir()  # drive not mounted: nothing is remembered yet
        self.hook("prompt", prompt="hi", session_id="s1")
        self.assertNotIn("noname_seen", self.state()["clears"])

    def test_clear_seen_by_both_is_counted_once(self):
        out = self.noname()
        self.hook("prompt", prompt="hi", session_id="s1")
        t = self.session()
        self.hook("session-end", session_id=SID, reason="clear", transcript_path=str(t))
        t.unlink()
        self.noname_move(out, SID)
        self.hook("prompt", prompt="hi", session_id="s1")
        self.assertEqual(self.state()["clears"]["count"], 1)

    def test_context_size_is_the_last_main_turn(self):
        t = self.session()
        self.assertEqual(cc.context_size(t), 2 + 60_000 + 1_000 + 500)
        self.assertEqual(cc.context_size(self.tmp / "missing.jsonl"), 0)
        empty = self.session(OTHER, lines=[json.dumps({"type": "user", "message": {"content": "hi"}})])
        self.assertEqual(cc.context_size(empty), 0)

    def test_context_size_reads_from_the_end_across_blocks(self):
        # a long transcript: the last turn straddles the 1 MB blocks the reader steps back by
        pad = json.dumps({"type": "user", "message": {"content": "y" * 700_000}})
        t = self.session(lines=[turn(1, 1, 1, 1), pad, pad, turn(10, 20, 30, 40), pad[:400_000] + "\"}}"])
        self.assertEqual(cc.context_size(t), 100)

    def test_clear_counts_the_context_once_and_leaves_files_by_default(self):
        t = self.session()
        self.hook("session-end", session_id=SID, reason="clear", transcript_path=str(t))
        self.hook("session-end", session_id=SID, reason="clear", transcript_path=str(t))  # twice: once
        st = self.state()
        self.assertEqual((st["clears"]["count"], st["clears"]["tokens"]), (1, 61_502))
        [rec] = st["queue"]
        self.assertEqual((rec["kind"], rec["tokens"], rec["ended"]), ("clear", 61_502, True))
        self.assertTrue(t.is_file())  # files = off: nothing moves
        self.assertIn("1 time(s), 62k tokens of context cleared", cc.do_stats())
        self.assertIn("Session files on /clear: off.", cc.do_stats())

    def test_only_clear_counts(self):
        t = self.session()
        for reason in ("exit", "logout", "prompt_input_exit", "other", None):
            self.hook("session-end", session_id=SID, reason=reason, transcript_path=str(t))
        self.assertEqual(self.state()["clears"]["count"], 0)
        # an odd session id is refused, so it can never point anywhere else
        self.hook("session-end", session_id="../../x", reason="clear")
        self.assertEqual(self.state()["clears"]["count"], 0)

    def test_transcript_found_without_its_path(self):
        self.session()
        self.hook("session-end", session_id=SID, reason="clear")
        self.assertEqual(self.state()["clears"]["tokens"], 61_502)

    def test_session_files_are_only_that_sessions(self):
        self.session()
        self.session(OTHER)
        got = sorted(str(p) for p in cc.session_files(self.home / ".claude", SID))
        self.assertEqual(got, sorted([
            f"projects/-home-a/{SID}.jsonl", f"projects/-home-a/{SID}", f"file-history/{SID}",
            f"session-env/{SID}", f"todos/{SID}-agent-{SID}.json", f"plans/a-plan-of-{SID}.md",
        ]))

    def test_move_keeps_the_layout_and_leaves_the_rest(self):
        self.session()
        self.session(OTHER)
        dest = self.tmp / "moved"
        self.assertIn("cleared-sessions (when files = move; now off)", cc.handle_command(["folder"], "", ""))
        self.assertIn("full path", cc.do_folder("relative/dir"))
        cc.do_folder(str(dest))
        self.assertIn(f"move to {dest}", cc.do_files("move"))
        line = cc.sweep(SID, "move", dest)
        self.assertIn("moved 6 items", line)
        day = self.tmp / "moved" / f"2027-01-15_{SID}"  # CLEANUP_CREW_NOW = 1800000000
        self.assertTrue((day / f"projects/-home-a/{SID}.jsonl").is_file())
        self.assertTrue((day / f"projects/-home-a/{SID}/tool-results/t.txt").is_file())
        self.assertTrue((day / f"file-history/{SID}/f@v1").is_file())
        base = self.home / ".claude"
        self.assertEqual(cc.session_files(base, SID), [])
        self.assertEqual(len(cc.session_files(base, OTHER)), 6)
        self.assertTrue((base / "projects/-home-a/memory/MEMORY.md").is_file())
        self.assertTrue((base / "plans/keep.md").is_file())

    def test_move_to_another_drive_keeps_links(self):
        src, dst = self.tmp / "a", self.tmp / "b"
        src.mkdir()
        (src / "link").symlink_to("/somewhere/else")
        real = os.rename

        def cross_device(a, b):
            raise OSError(18, "Invalid cross-device link")
        os.rename = cross_device
        try:
            cc._mv(src / "link", dst / "link")
        finally:
            os.rename = real
        self.assertFalse((src / "link").is_symlink())
        self.assertEqual(os.readlink(dst / "link"), "/somewhere/else")

    def test_delete(self):
        self.session()
        self.assertIn("deleted 6 items", cc.sweep(SID, "delete", self.tmp / "unused"))
        self.assertEqual(cc.session_files(self.home / ".claude", SID), [])
        self.assertFalse((self.tmp / "unused").exists())
        self.assertEqual(cc.sweep(SID, "off", self.tmp), "")
        self.assertEqual(cc.sweep("not a session", "delete", self.tmp), "")

    def test_clear_hook_moves_in_the_background_when_on(self):
        t = self.session()
        cc.do_folder(str(self.tmp / "moved"))
        cc.do_files("move")
        self.hook("session-end", session_id=SID, reason="clear", transcript_path=str(t))
        self.assertEqual(self.state()["clears"]["tokens"], 61_502)  # measured before the move
        import time
        log = self.home / ".local/share/cleanup-crew/log.txt"

        def logged():
            return log.read_text() if log.exists() else ""

        # the background sweep moves the files first and writes its log line after: wait for both
        for _ in range(300):
            if not t.exists() and "/clear moved" in logged():
                break
            time.sleep(0.1)
        self.assertFalse(t.exists())
        self.assertTrue((self.tmp / "moved" / f"2027-01-15_{SID}" / f"projects/-home-a/{SID}.jsonl").is_file())
        self.assertIn("/clear moved 6 items", logged())

    def test_config_round_trip_and_bad_mode(self):
        cc.do_files("delete")
        cc.do_folder("~/x")
        cfg = cc.Config.load()
        self.assertEqual((cfg.clear_files, cfg.clear_folder), ("delete", str(self.home / "x")))
        self.assertIn("off|move|delete", cc.do_files("shred"))
        (self.home / ".config/cleanup-crew/config.toml").write_text('[clear]\nfiles = "shred"\n')
        self.assertEqual(cc.Config.load().clear_files, "off")
        self.assertEqual(cc.Config.load().sweep_folder(), self.home / ".local/share/cleanup-crew/cleared-sessions")

    def test_clear_records_go_to_their_own_endpoint(self):
        t = self.session()
        self.hook("prompt", prompt="/clean", session_id="s0")
        self.hook("prompt", prompt="hi", session_id="s1")
        self.hook("session-end", session_id="s1", reason="exit")
        self.hook("session-end", session_id=SID, reason="clear", transcript_path=str(t))
        out = json.loads(cc.do_send(dry_run=True))
        self.assertEqual(sorted(out), ["/v1/clears", "/v1/usage"])
        body = out["/v1/clears"]
        [rec] = body["clears"]
        self.assertEqual(sorted(rec), ["day", "id", "seq", "tokens", "v"])
        self.assertEqual(rec["tokens"], 61_502)
        self.assertNotEqual(rec["seq"], out["/v1/usage"]["sessions"][0]["seq"])
        node = shutil.which("node")
        if not node or not (ROOT / "worker/src/validate.js").is_file():
            self.skipTest("node or worker/ not found: worker validation not checked")
        import datetime
        rec["day"] = datetime.date.today().isoformat()
        check = (
            f"import {{ parseClears }} from '{ROOT / 'worker/src/validate.js'}';"
            f"const r = parseClears({json.dumps(body)}); console.log(JSON.stringify(r.error || 'ok'));"
        )
        r = subprocess.run([node, "--input-type=module", "-e", check], capture_output=True, text=True)
        self.assertEqual(r.stdout.strip(), '"ok"', r.stderr)

    def test_send_posts_both_kinds(self):
        got = []

        class H(http.server.BaseHTTPRequestHandler):
            def log_message(self, *a):
                pass

            def do_POST(self):
                got.append((self.path, json.loads(self.rfile.read(int(self.headers["Content-Length"])))))
                body = json.dumps({"ok": True, "new": 1}).encode()
                self.send_response(200)
                self.end_headers()
                self.wfile.write(body)

        srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), H)
        threading.Thread(target=srv.serve_forever, daemon=True).start()
        self.addCleanup(srv.server_close)
        self.addCleanup(srv.shutdown)
        cfg = cc.Config.load()
        cfg.share, cfg.url = True, f"http://127.0.0.1:{srv.server_address[1]}/"
        cfg.save()
        self.hook("prompt", prompt="/clean", session_id="s0")
        self.hook("prompt", prompt="hi", session_id="s1")
        self.hook("session-end", session_id="s1")
        self.hook("session-end", session_id=SID, reason="clear", transcript_path=str(self.session()))
        out = cc.do_send()
        self.assertIn("sent 1 session record", out)
        self.assertIn("sent 1 /clear record", out)
        self.assertEqual([p for p, _ in got], ["/v1/usage", "/v1/clears"])
        self.assertEqual(self.state()["queue"], [])
        self.assertEqual(self.state()["sent"], 2)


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


class Symlinks(Base):
    def test_install_and_config_keep_a_symlinked_file_a_symlink(self):
        real = self.tmp / "dotfiles"
        real.mkdir()
        (real / "settings.json").write_text(json.dumps({"x": 1}))
        (self.home / ".claude/settings.json").symlink_to(real / "settings.json")
        cc.do_install()
        link = self.home / ".claude/settings.json"
        self.assertTrue(link.is_symlink())
        self.assertIn("hooks", json.loads((real / "settings.json").read_text()))
        self.assertEqual(json.loads((real / "settings.json").read_text())["x"], 1)
        cfg = self.home / ".config/cleanup-crew"
        cfg.mkdir(parents=True)
        (real / "config.toml").write_text("")
        (cfg / "config.toml").symlink_to(real / "config.toml")
        cc.do_keep(["notes"], True)
        self.assertTrue((cfg / "config.toml").is_symlink())
        self.assertIn('"notes"', (real / "config.toml").read_text())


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

    def test_fmt_and_gib_move_up_a_unit_when_they_round_up(self):
        self.assertEqual([cc.fmt(x) for x in (999, 9_949, 9_990, 10_000, 999_499, 999_500, 999_999)],
                         ["999", "9.9k", "10k", "10k", "999k", "1.0M", "1.0M"])
        self.assertEqual([cc.gib(x) for x in (0, 1024, 2**20 - 1, 2**20, 2**30 - 1, 2**30, 3 * 2**30)],
                         ["0 kB", "1 kB", "1 MB", "1 MB", "1.0 GB", "1.0 GB", "3.0 GB"])


class Builds(Base):
    """Leftover build files: the Bash hook notes builds, /clean builds lists, delete deletes."""

    def setUp(self):
        super().setUp()
        self.saved_path = os.environ.get("PATH", "")
        # a fake cargo: `cargo metadata` answers like cargo 1.91+ with a global build-dir
        bindir = self.tmp / "bin"
        bindir.mkdir()
        self.bdir = self.tmp / "cache" / "cargo" / "ab" / "0123456789abcd"
        fake = bindir / "cargo"
        fake.write_text(
            "#!/bin/sh\n"
            f"exec '{sys.executable}' -c 'import json,os;print(json.dumps({{"
            "\"workspace_root\": os.getcwd(), "
            "\"target_directory\": os.environ.get(\"CARGO_TARGET_DIR\") or os.path.join(os.getcwd(), \"target\"), "
            f"\"build_directory\": \"{self.bdir}\"}}))'\n")
        fake.chmod(0o755)
        os.environ["PATH"] = f"{bindir}{os.pathsep}{self.saved_path}"
        self.t = cc.now()

    def tearDown(self):
        os.environ["PATH"] = self.saved_path
        super().tearDown()

    def age(self, path, days):
        t = self.t - days * 86400
        for dirpath, _, files in os.walk(path):
            for n in files:
                os.utime(os.path.join(dirpath, n), (t, t))
        if Path(path).is_file():
            os.utime(path, (t, t))

    def cargo_dir(self, path, days=30):
        path = Path(path)
        (path / "debug" / ".fingerprint").mkdir(parents=True)
        (path / "CACHEDIR.TAG").write_text("Signature: 8a477f597d28d172789f06886806bc55\n")
        (path / "debug" / "app").write_bytes(b"x" * 5000)
        self.age(path, days)
        return path

    def test_build_commands_parsing(self):
        cwd = str(self.proj)
        tools = lambda c: [(b["tool"], b["cwd"]) for b in cc.build_commands(c, cwd)]  # noqa: E731
        self.assertEqual(tools("cd sub && cargo build --release"), [("cargo", f"{cwd}/sub")])
        self.assertEqual(tools("rtk bypass cargo clippy -- -D warnings"), [("cargo", cwd)])
        self.assertEqual(tools("timeout 60 cargo +nightly test"), [("cargo", cwd)])
        home = str(self.home)
        self.assertEqual(tools('cd "$HOME/p q" && cargo build'), [("cargo", f"{home}/p q")])
        self.assertEqual(tools("cd ${HOME}/x; cargo test"), [("cargo", f"{home}/x")])
        self.assertEqual(tools("cd $WORK/x && cargo build"), [])  # not known: nothing noted
        b = cc.build_commands("CARGO_TARGET_DIR=/tmp/t cargo b", cwd)[0]
        self.assertEqual(b["env"], {"CARGO_TARGET_DIR": "/tmp/t"})
        self.assertEqual(tools("npm ci; yarn; ./gradlew assembleDebug | tail; zig build"),
                         [("npm", cwd), ("yarn", cwd), ("gradle", cwd), ("zig", cwd)])
        self.assertEqual(tools("cmake --build build -j8"), [("cmake", cwd)])
        # options before the subcommand do not hide the build
        self.assertEqual(tools("cargo --color always build"), [("cargo", cwd)])
        self.assertEqual(tools("cargo -Z unstable-options --config x=y test"), [("cargo", cwd)])
        self.assertEqual(tools("npm --prefix app install"), [("npm", cwd)])
        self.assertEqual(tools("pnpm -C app run build"), [("pnpm", cwd)])
        self.assertEqual(tools("yarn --cwd app install"), [("yarn", cwd)])
        self.assertEqual(tools("cargo --color always fmt"), [])
        for none in ("git status", "cargo fmt", "cargo --version", "echo cargo build", "npm view x",
                     "zig fmt .", "cmake --version", "grep cargo Cargo.toml", "ls 'unclosed"):
            self.assertEqual(tools(none), [], none)

    def test_hook_notes_cargo_build_and_outputs(self):
        self.hook("bash", tool_name="Bash", tool_input={"command": "cargo build"}, cwd=str(self.proj))
        self.hook("bash", tool_name="Bash", tool_input={"command": "git status"}, cwd=str(self.proj))
        data = json.loads((self.home / ".local/share/cleanup-crew/builds.json").read_text())
        e = data["projects"][str(self.proj)]
        self.assertEqual(e["tool"], "cargo")
        self.assertEqual(e["builds"], 1)
        self.assertEqual(e["outputs"], sorted([str(self.proj / "target"), str(self.bdir)]))
        # a second build in a subfolder counts for the same project (metadata not asked again)
        (self.proj / "src").mkdir()
        cc.track_builds("cargo test", str(self.proj / "src"))
        data = json.loads((self.home / ".local/share/cleanup-crew/builds.json").read_text())
        self.assertEqual(list(data["projects"]), [str(self.proj)])
        self.assertEqual(data["projects"][str(self.proj)]["builds"], 2)

    def test_npm_gradle_zig_cmake_outputs(self):
        (self.proj / "app").mkdir()
        (self.proj / "app" / "build.gradle.kts").write_text("")
        out = lambda c: cc.build_outputs(cc.build_commands(c, str(self.proj))[0])  # noqa: E731
        self.assertEqual(out("npm install --prefix web"), (f"{self.proj}/web", [f"{self.proj}/web/node_modules"]))
        proj, outs = out("./gradlew build")
        self.assertIn(f"{self.proj}/app/build", outs)
        self.assertIn(f"{self.proj}/.gradle", outs)
        self.assertIn(f"{self.proj}/.zig-cache", out("zig build")[1])
        self.assertEqual(out("cmake -S . -B out")[1], [f"{self.proj}/out"])

    def test_orphan_idle_recent_and_picked_folder(self):
        # tracked project, then its folder is deleted: its global build folder is left over even if new
        gone = self.tmp / "gone"
        gone.mkdir()
        cc.track_builds("cargo build", str(gone))
        self.cargo_dir(self.bdir, days=1)
        shutil.rmtree(gone)
        # picked folder: an old target (left over), a new one (kept), node_modules (old), a registry
        picked = self.tmp / "work"
        old = self.cargo_dir(picked / "old" / "target", days=30)
        self.cargo_dir(picked / "new" / "target", days=1)
        nm = picked / "web" / "node_modules" / "x"
        nm.mkdir(parents=True)
        (nm / "i.js").write_text("1")
        self.age(nm.parent, 40)
        reg = picked / "cargo-home" / "registry"
        (reg / "cache").mkdir(parents=True)
        (reg / "CACHEDIR.TAG").write_text("x")
        (reg / "cache" / "crate.crate").write_text("x")
        self.age(reg, 90)
        self.assertIn("picked", cc.do_builds_folder(str(picked)))
        items, notes = cc.find_leftovers(cc.Config.load())
        paths = {i["path"]: i["why"] for i in items}
        self.assertIn("project folder is gone", paths[str(self.bdir)])
        self.assertIn("unused 30 days", paths[str(old)])
        self.assertIn(str(nm.parent), paths)
        self.assertNotIn(str(picked / "new" / "target"), paths)
        self.assertFalse([p for p in paths if "registry" in p])
        self.assertEqual(len(items), 3, paths)

    def test_shared_target_stays_while_one_project_still_uses_it(self):
        shared = self.tmp / "shared-target"
        a, b = self.tmp / "a", self.tmp / "b"
        a.mkdir()
        b.mkdir()
        cc.track_builds(f"CARGO_TARGET_DIR={shared} cargo build", str(a))
        cc.track_builds(f"CARGO_TARGET_DIR={shared} cargo build", str(b))
        self.cargo_dir(shared, days=1)
        shutil.rmtree(b)  # the project that built last is gone, a still uses the folder
        items, _ = cc.find_leftovers(cc.Config.load())
        self.assertNotIn(str(shared), [i["path"] for i in items])
        shutil.rmtree(a)
        items, _ = cc.find_leftovers(cc.Config.load())
        self.assertIn("project folder is gone", {i["path"]: i["why"] for i in items}[str(shared)])

    def test_in_source_cmake_build_is_not_a_build_folder(self):
        picked = self.tmp / "work"
        src = picked / "lib"
        src.mkdir(parents=True)
        for n in ("CMakeLists.txt", "CMakeCache.txt", "main.c"):
            (src / n).write_text("x")
        out = picked / "app" / "build"  # an out-of-source build is still one
        out.mkdir(parents=True)
        (out / "CMakeCache.txt").write_text("x")
        repo = picked / "tool" / "build"  # a repo that happens to look like one: never
        (repo / ".git").mkdir(parents=True)
        (repo / "CMakeCache.txt").write_text("x")
        self.age(picked, 60)
        cc.track_builds("cmake --build .", str(src))  # `cmake --build .` inside the source folder
        cc.do_builds_folder(str(picked))
        items, _ = cc.find_leftovers(cc.Config.load())
        self.assertEqual([i["path"] for i in items], [str(out)])

    def test_list_then_delete_and_used_since(self):
        picked = self.tmp / "work"
        a = self.cargo_dir(picked / "a" / "target", days=30)
        b = self.cargo_dir(picked / "b" / "target", days=30)
        cc.do_builds_folder(str(picked))
        self.assertIn("no list from the last hour", cc.do_builds_delete())
        listed = cc.do_builds_list()
        self.assertIn("2 leftover(s)", listed)
        self.assertIn("Nothing is deleted yet", listed)
        self.assertTrue(a.exists() and b.exists())
        (b / "debug" / "app").write_bytes(b"rebuilt")  # b is built again after the list
        self.age(b / "debug" / "app", 1)  # (tests run on a fixed clock: set the new time by hand)
        out = cc.do_builds_delete()
        self.assertIn("deleted 1", out)
        self.assertIn("used since the list was made", out)
        self.assertFalse(a.exists())
        self.assertTrue(b.exists())
        self.assertIn("no list from the last hour", cc.do_builds_delete())  # a list is used once

    def test_plan_expires(self):
        picked = self.tmp / "work"
        a = self.cargo_dir(picked / "a" / "target", days=30)
        cc.do_builds_folder(str(picked))
        cc.do_builds_list()
        os.environ["CLEANUP_CREW_NOW"] = str(self.t + cc.PLAN_TTL + 1)
        self.assertIn("no list from the last hour", cc.do_builds_delete())
        self.assertTrue(a.exists())

    def test_busy_and_active_are_skipped(self):
        import fcntl
        picked = self.tmp / "work"
        a = self.cargo_dir(picked / "a" / "target", days=30)
        lock = a / "debug" / ".cargo-lock"
        lock.write_text("")
        self.age(a, 30)
        self.cargo_dir(picked / "b" / "target", days=0)
        cc.do_builds_folder(str(picked))
        with open(lock, "a") as f:
            fcntl.flock(f, fcntl.LOCK_EX)
            items, notes = cc.find_leftovers(cc.Config.load())
        self.assertEqual(items, [])
        self.assertTrue(any("building right now" in n for n in notes))
        self.assertTrue(any("last 10 minutes" in n for n in notes))

    def test_inside_a_cargo_folder_that_stays(self):
        t = self.cargo_dir(self.proj / "target", days=1)
        prof = t / "debug"
        for sub in ("deps", "incremental", ".fingerprint"):
            (prof / sub).mkdir(exist_ok=True)
        old, new = "1111111111111111", "2222222222222222"
        for h, days in ((old, 10), (new, 1)):
            fp = prof / ".fingerprint" / f"serde-json-{h}"
            fp.mkdir()
            (fp / "dep").write_text("x")
            (prof / "deps" / f"libserde_json-{h}.rlib").write_bytes(b"x" * 100)
            self.age(fp, days)
            self.age(prof / "deps" / f"libserde_json-{h}.rlib", days)
        inc = prof / "incremental" / "app-abc"
        inc.mkdir()
        (inc / "s").write_text("x")
        self.age(inc, 5)
        cc.do_builds_folder(str(self.proj))  # a picked folder holding a project
        items, _ = cc.find_leftovers(cc.Config.load())
        paths = sorted(Path(i["path"]).name for i in items)
        self.assertEqual(paths, ["app-abc", f"libserde_json-{old}.rlib", f"serde-json-{old}"])
        # a picked folder that is itself a cargo folder is trimmed inside, never deleted whole
        cc.do_builds_folder(str(self.proj), add=False)
        self.age(t, 60)
        cc.do_builds_folder(str(t))
        items, _ = cc.find_leftovers(cc.Config.load())
        self.assertNotIn(str(t), [i["path"] for i in items])
        self.assertTrue(items)

    def test_folder_command_and_config(self):
        self.assertIn("full path", cc.do_builds_folder("relative/dir"))
        self.assertIn("not / or your home", cc.do_builds_folder(str(self.home)))
        self.assertIn("not / or your home", cc.do_builds_folder("/"))
        self.assertIn("not a folder", cc.do_builds_folder(str(self.tmp / "nope")))
        self.assertIn("picked", cc.do_builds_folder(str(self.proj)))
        self.assertIn("after 30 unused days", cc.do_builds_days("30"))
        self.assertIn("give a number", cc.do_builds_days("x"))
        cfg = cc.Config.load()
        self.assertEqual((cfg.build_folders, cfg.build_days), ([str(self.proj)], 30))
        self.assertIn("taken off", cc.do_builds_folder(str(self.proj), add=False))
        self.assertEqual(cc.Config.load().build_folders, [])

    def test_never_deletes_unsafe_records(self):
        # a hand-edited builds.json pointing at home or a source folder: never listed
        data = {"version": 1, "projects": {str(self.tmp / "gone"): {
            "tool": "cargo", "outputs": [str(self.home), str(self.proj), "/"]}}}
        (self.home / ".local/share/cleanup-crew").mkdir(parents=True)
        (self.home / ".local/share/cleanup-crew/builds.json").write_text(json.dumps(data))
        items, _ = cc.find_leftovers(cc.Config.load())
        self.assertEqual(items, [])

    def test_slash_clean_builds_through_the_prompt_hook(self):
        out = self.hook("prompt", prompt="/clean builds", session_id="s1", cwd=str(self.proj))
        self.assertEqual(out["decision"], "block")
        self.assertIn("no builds noted yet and no folder picked", out["reason"])

    def test_install_adds_the_bash_hook(self):
        cc.do_install()
        hooks = json.loads((self.home / ".claude/settings.json").read_text())["hooks"]
        matchers = [g.get("matcher") for g in hooks["PostToolUse"]]
        self.assertEqual(sorted(matchers), ["Bash", "mcp__.*"])
        cc.do_install()  # twice: still one of each
        hooks = json.loads((self.home / ".claude/settings.json").read_text())["hooks"]
        self.assertEqual(len(hooks["PostToolUse"]), 2)


class ReviewTen(Base):
    """The fixes of the third review round."""

    def write_config(self, text):
        p = self.home / ".config/cleanup-crew/config.toml"
        p.parent.mkdir(parents=True, exist_ok=True)
        p.write_text(text)

    def test_config_values_of_the_wrong_type(self):
        self.write_config('keep = "github"\n')  # a string, not a list: never read letter by letter
        with self.assertRaises(ValueError):
            cc.Config.load()
        self.write_config('keep = []\nusage = "x"\n[builds]\ndays = true\nfolders = "/x"\n')
        cfg = cc.Config.load()
        self.assertEqual((cfg.build_days, cfg.build_folders, cfg.share), (14, [], False))
        self.write_config('[usage]\nshare = "false"\n')  # opt-in: only a real true turns it on
        self.assertFalse(cc.Config.load().share)
        self.write_config('[usage]\nshare = true\n')
        self.assertTrue(cc.Config.load().share)

    def test_a_broken_state_file_is_set_aside_not_fatal_for_every_hook(self):
        d = self.home / ".local/share/cleanup-crew"
        d.mkdir(parents=True)
        (d / "state.json").write_text('{"cycle": nul')  # cut short
        (d / "builds.json").write_text("[]")  # not an object
        r = self.hook("prompt", prompt="/clean", session_id="s0")
        self.assertIn("removed 4 MCP server(s)", r["reason"])
        self.assertIsNotNone(self.state()["cycle"])
        self.assertEqual(len(list(d.glob("state.json.broken-*"))), 1)
        self.assertIn("could not be read", (d / "log.txt").read_text())
        self.assertIn("no builds noted yet", cc.do_builds_tracked())
        self.assertEqual(cc.track_builds("cargo build", str(self.proj)), 1)
        self.assertEqual(len(list(d.glob("builds.json.broken-*"))), 1)

    def test_odd_transcript_lines_are_skipped_not_a_crash(self):
        t = self.tmp / "t.jsonl"
        good = {"type": "assistant", "message": {"usage": {"input_tokens": 10, "output_tokens": 5}}}
        odd = [{"type": "assistant", "message": "text"}, {"type": "assistant", "message": {"usage": [1]}},
               {"type": "assistant", "message": None}]
        t.write_text("\n".join(json.dumps(x) for x in [good, *odd]) + "\n")
        self.assertEqual(cc.context_size(t), 15)

    def test_a_repeated_cursor_does_not_count_the_same_tools_again(self):
        script = self.tmp / "loop_server.py"
        script.write_text(
            "import sys, json\n"
            "for line in sys.stdin:\n"
            "    m = json.loads(line)\n"
            "    if 'id' not in m:\n"
            "        continue\n"
            "    r = {'result': {}} if m['method'] == 'initialize' else \\\n"
            "        {'result': {'tools': [{'name': 'a'}, {'name': 'b'}], 'nextCursor': 'same'}}\n"
            "    r.update(jsonrpc='2.0', id=m['id'])\n"
            "    print(json.dumps(r), flush=True)\n"
        )
        c = cc.measure(cc.Server("loop", "user", {"command": sys.executable, "args": [str(script)]}))
        self.assertEqual((c.error, c.tools), ("", 4))  # first page + the page of the cursor, then stop

    def test_one_failing_server_does_not_stop_clean_halfway(self):
        self.write_claude_json({"mcpServers": {"github": stdio(2)}, "projects": {str(self.proj): {}}})
        (self.proj / ".mcp.json").write_text(json.dumps({"mcpServers": {"shared": stdio(2)}}))
        (self.proj / ".claude").mkdir()
        (self.proj / ".claude/settings.local.json").write_text("{broken")
        out = cc.do_clean(str(self.proj), "s0")
        self.assertIn("removed 1 MCP server(s)", out)
        self.assertIn("Not removed:", out)
        self.assertIn("shared: JSONDecodeError", out)
        with cc.locked_state() as st:
            self.assertEqual(st["cycle"]["servers"], ["github"])
        # a broken backup file is skipped, the others are restored
        backup = Path(st["cycle"]["backup"])
        (backup / "99-bad.json").write_text("{")
        self.assertIn("restored github", cc.do_restore("all"))

    def test_the_queue_does_not_grow_without_end_while_sharing_is_off(self):
        cc.do_clean(str(self.proj), "s0")
        day = 86400
        for i in range(40):  # one session a day for 40 days, never sent (sharing is off)
            os.environ["CLEANUP_CREW_NOW"] = str(1800000000 + i * day)
            with cc.locked_state() as st:
                self.assertTrue(cc.count_session(st, f"sess-{i}"))
                cc.record_clear(st, f"abcdef{i:04d}", 1000)
        with cc.locked_state() as st:
            days = sorted({r["day"] for r in st["queue"]})
        self.assertEqual(len(days), cc.DAY_BACK)  # only what the server would still take
        self.assertEqual(len(st["queue"]), 2 * cc.DAY_BACK)

    def test_hard_links_are_counted_once(self):
        t = self.tmp / "target"
        (t / "debug/deps").mkdir(parents=True)
        (t / "debug/deps/app-0123456789abcdef").write_bytes(b"x" * 5000)
        os.link(t / "debug/deps/app-0123456789abcdef", t / "debug/app")
        (t / "debug/other").write_bytes(b"y" * 100)
        self.assertEqual(cc._walk_stats(t)[1], 5100)

    def test_wrappers_with_a_duration_or_an_option_value(self):
        for cmd in ("timeout 5m cargo build", "timeout 1.5h cargo test", "timeout -s KILL 60 cargo build",
                    "sudo -u bob npm install", "env -u X cargo build"):
            self.assertEqual([b["tool"] for b in cc.build_commands(cmd, str(self.proj))],
                             [cmd.split()[-2]], cmd)

    def test_http_empty_or_non_json_answer_is_not_zero_tools(self):
        class H(http.server.BaseHTTPRequestHandler):
            body = b""

            def log_message(self, *a):
                pass

            def do_POST(self):
                self.rfile.read(int(self.headers["Content-Length"]))
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(self.body)))
                self.end_headers()
                self.wfile.write(self.body)

        url = Measure._serve(self, H)
        c = cc.measure(cc.Server("remote", "user", {"type": "http", "url": url}))
        self.assertEqual((c.error, c.tools), ("empty answer (HTTP 200)", 0))
        H.body = b"<html>login</html>"
        c = cc.measure(cc.Server("remote", "user", {"type": "http", "url": url}))
        self.assertEqual(c.error, "answer is not JSON")

    def test_odd_shapes_in_the_config_files_are_skipped(self):
        other = self.tmp / "other"
        other.mkdir()
        (other / ".mcp.json").write_text(json.dumps({"mcpServers": ["x"]}))
        (self.proj / ".mcp.json").write_text(json.dumps({"mcpServers": {"shared": stdio(1), "bad": "x"}}))
        self.write_claude_json({
            "mcpServers": {"github": stdio(1)},
            "projects": {str(self.proj): {"mcpServers": [1], "disabledMcpjsonServers": "shared"},
                         str(other): "odd"},
        })
        found = sorted((s.name, s.scope) for s in cc.find_servers())
        self.assertEqual(found, [("github", "user"), ("shared", "project")])
        self.write_claude_json({"mcpServers": "x", "projects": []})
        self.assertEqual(cc.find_servers(), [])
        self.assertIsNone(self.hook("session-start", session_id="s1", cwd=str(self.proj)))
        self.assertFalse((self.home / ".local/share/cleanup-crew/log.txt").exists())  # no hook error


if __name__ == "__main__":
    unittest.main()
