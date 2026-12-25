//! End-to-end tests: the real binary, a temporary HOME, a fake `claude` and fake MCP servers
//! (examples/), so the real ~/.claude.json and settings are never read or written.

use serde_json::{json, Value};
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use tempfile::TempDir;

const NOW: f64 = 1_800_000_000.0;
const SID: &str = "abcdef12-3456-7890-abcd-ef1234567890";
const SID2: &str = "11111111-2222-3333-4444-555555555555";

fn example(name: &str) -> String {
    // examples are built next to the binary (cargo test builds them for integration tests)
    Path::new(env!("CARGO_BIN_EXE_cleanup-crew")).parent().unwrap().join("examples").join(name).to_string_lossy().into_owned()
}

fn stdio(n: u32) -> Value {
    json!({"type": "stdio", "command": example("fake_mcp_server"), "args": [n.to_string()], "env": {}})
}

struct Fx {
    _tmp: TempDir,
    home: PathBuf,
    proj: PathBuf,
    env: Vec<(String, String)>,
}

impl Fx {
    fn new() -> Fx {
        let tmp = tempfile::tempdir().unwrap();
        // canonical: on macOS /var is a link to /private/var, and a process cwd is the real path
        let root = fs::canonicalize(tmp.path()).unwrap();
        let (home, proj) = (root.join("home"), root.join("proj"));
        fs::create_dir_all(home.join(".claude")).unwrap();
        fs::create_dir_all(&proj).unwrap();
        let env = vec![
            ("HOME".into(), home.to_string_lossy().into_owned()),
            ("CLEANUP_CREW_CLAUDE".into(), example("fake_claude")),
            ("CLEANUP_CREW_NOW".into(), NOW.to_string()),
            // hooks in tests have no Claude Code parent: say the process started after any /clean
            ("CLEANUP_CREW_PROCESS_START".into(), "1900000000".into()),
        ];
        let fx = Fx { _tmp: tmp, home, proj, env };
        fx.write_claude_json(&json!({
            "mcpServers": {"github": stdio(4), "notes": stdio(2)},
            "projects": {fx.proj.to_string_lossy(): {"hasTrustDialogAccepted": true, "mcpServers": {"cad": stdio(6), "cad-live": stdio(1)}}},
        }));
        fx
    }

    fn cmd(&self) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_cleanup-crew"));
        c.env_clear().envs(std::env::vars().filter(|(k, _)| k == "PATH")).envs(self.env.iter().cloned()).current_dir(&self.proj);
        c
    }

    fn set_env(&mut self, k: &str, v: &str) {
        self.env.retain(|(key, _)| key != k);
        self.env.push((k.into(), v.into()));
    }

    fn run(&self, args: &[&str]) -> String {
        let out = self.cmd().args(args).output().unwrap();
        assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout).unwrap().trim_end().to_string()
    }

    /// Run a hook with a JSON input; its stdout as JSON (None when it printed nothing).
    fn hook_raw(&self, event: &str, input: &str) -> Option<Value> {
        let mut child = self.cmd().args(["hook", event]).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
        child.stdin.take().unwrap().write_all(input.as_bytes()).unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let text = String::from_utf8(out.stdout).unwrap();
        (!text.trim().is_empty()).then(|| serde_json::from_str(&text).unwrap())
    }

    fn hook(&self, event: &str, mut data: Value) -> Option<Value> {
        data["cwd"] = data.get("cwd").cloned().unwrap_or(json!(self.home.to_string_lossy()));
        self.hook_raw(event, &data.to_string())
    }

    fn reason(&self, prompt: &str) -> String {
        let r = self.hook("prompt", json!({"session_id": SID, "prompt": prompt})).expect("a /clean prompt is blocked");
        assert_eq!(r["decision"], "block");
        r["reason"].as_str().unwrap().to_string()
    }

    fn data(&self) -> PathBuf {
        self.home.join(".local/share/cleanup-crew")
    }
    fn state(&self) -> Value {
        serde_json::from_str(&fs::read_to_string(self.data().join("state.json")).unwrap()).unwrap()
    }
    fn write_claude_json(&self, v: &Value) {
        fs::write(self.home.join(".claude.json"), v.to_string()).unwrap();
    }
    fn claude_json(&self) -> Value {
        serde_json::from_str(&fs::read_to_string(self.home.join(".claude.json")).unwrap()).unwrap()
    }
    fn config(&self, text: &str) {
        let p = self.home.join(".config/cleanup-crew/config.toml");
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, text).unwrap();
    }
    fn log(&self) -> String {
        fs::read_to_string(self.data().join("log.txt")).unwrap_or_default()
    }
    fn server_names(&self) -> Vec<String> {
        let cj = self.claude_json();
        let mut v: Vec<String> = cj["mcpServers"].as_object().into_iter().flatten().map(|(k, _)| k.clone()).collect();
        for (_, p) in cj["projects"].as_object().into_iter().flatten() {
            v.extend(p["mcpServers"].as_object().into_iter().flatten().map(|(k, _)| k.clone()));
        }
        v.sort();
        v
    }
}

fn wait_for(what: &str, mut ok: impl FnMut() -> bool) {
    for _ in 0..300 {
        if ok() {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    panic!("timed out waiting for {what}");
}

// ------------------------------------------------------------------------- a tiny HTTP stub

type Seen = Arc<Mutex<Vec<(String, Value)>>>;

/// A local server for the HTTP side: an MCP server (/mcp, /secret, /empty) and a stand-in for the
/// Worker (/ok/..., /refuse/...). Returns its port and the requests it saw.
fn stub() -> (u16, Seen) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen: Seen = Arc::default();
    let seen2 = seen.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let seen = seen2.clone();
            std::thread::spawn(move || {
                let mut r = BufReader::new(stream.try_clone().unwrap());
                let mut stream = stream;
                let (mut line, mut len) = (String::new(), 0usize);
                r.read_line(&mut line).unwrap();
                let path = line.split_whitespace().nth(1).unwrap_or("/").to_string();
                loop {
                    let mut h = String::new();
                    if r.read_line(&mut h).unwrap_or(0) == 0 || h.trim().is_empty() {
                        break;
                    }
                    if let Some(v) = h.to_lowercase().strip_prefix("content-length:") {
                        len = v.trim().parse().unwrap_or(0);
                    }
                }
                let mut body = vec![0u8; len];
                r.read_exact(&mut body).unwrap();
                let msg: Value = serde_json::from_slice(&body).unwrap_or(json!({}));
                seen.lock().unwrap().push((path.clone(), msg.clone()));
                let (code, ctype, out) = stub_answer(&path, &msg);
                let head = format!("HTTP/1.1 {code} X\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", out.len());
                // lint-allow(drop-call-result): the client may hang up before the stub answers
                let _ = stream.write_all(head.as_bytes());
                // lint-allow(drop-call-result): the client may hang up before the stub answers
                let _ = stream.write_all(out.as_bytes());
            });
        }
    });
    (port, seen)
}

fn stub_answer(path: &str, msg: &Value) -> (u16, &'static str, String) {
    let json_ct = "application/json";
    if path.starts_with("/ok/") || path.starts_with("/refuse/") {
        let recs = msg["sessions"].as_array().or(msg["clears"].as_array()).cloned().unwrap_or_default();
        if path.starts_with("/refuse/") {
            if let Some(i) = recs.iter().position(|r| r["seq"] == 1) {
                return (400, json_ct, json!({"ok": false, "error": format!("record {i}: bad day")}).to_string());
            }
        }
        return (200, json_ct, json!({"ok": true, "new": recs.len()}).to_string());
    }
    match path {
        "/secret" => (401, json_ct, String::new()),
        "/empty" => (200, json_ct, String::new()),
        "/mcp" | "/mcp-sse" if msg.get("id").is_some() => {
            let result = match msg["method"].as_str() {
                Some("initialize") => json!({"protocolVersion": "2025-06-18", "capabilities": {}, "instructions": "http"}),
                Some("tools/list") => json!({"tools": (0..5).map(|i| json!({"name": format!("h{i}"), "description": "d"})).collect::<Vec<_>>()}),
                _ => json!({}),
            };
            let reply = json!({"jsonrpc": "2.0", "id": msg["id"], "result": result}).to_string();
            if path == "/mcp-sse" {
                (200, "text/event-stream", format!("event: message\ndata: {{\"jsonrpc\":\"2.0\",\"method\":\"ping\"}}\n\nevent: message\ndata: {reply}\n\n"))
            } else {
                (200, json_ct, reply)
            }
        }
        _ => (202, json_ct, String::new()),
    }
}

// ------------------------------------------------------------------------------ /clean

#[test]
fn dry_run_lists_every_scope_and_changes_nothing() {
    let fx = Fx::new();
    fs::write(fx.proj.join(".mcp.json"), json!({"mcpServers": {"shared": stdio(2), "off": stdio(1)}}).to_string()).unwrap();
    fs::create_dir_all(fx.proj.join(".claude")).unwrap();
    fs::write(fx.proj.join(".claude/settings.local.json"), json!({"enableAllProjectMcpServers": true, "disabledMcpjsonServers": ["off"]}).to_string()).unwrap();
    let before = fx.claude_json();
    let out = fx.run(&["clean", "--dry-run"]);
    assert!(out.contains("would remove 5 MCP server(s), 15 tools"), "{out}");
    for n in ["github", "notes", "cad", "cad-live", "shared"] {
        assert!(out.contains(n), "{n} missing in {out}");
    }
    assert!(!out.contains(" off "), "a switched-off .mcp.json server is not listed");
    assert_eq!(fx.claude_json(), before);
    assert!(!fx.data().join("state.json").exists());
}

#[test]
fn clean_keep_list_backup_and_restore() {
    let fx = Fx::new();
    assert!(fx.run(&["keep", "github"]).ends_with("github"));
    let out = fx.run(&["clean"]);
    assert!(out.contains("removed 3 MCP server(s), 9 tools"), "{out}");
    assert!(out.contains("Kept (keep-list): github."), "{out}");
    assert_eq!(fx.server_names(), ["github"]);
    let cycle = &fx.state()["cycle"];
    assert_eq!(cycle["n"], 1);
    assert_eq!(cycle["servers"].as_array().unwrap().len(), 3);
    let backup = fs::read_dir(fx.data().join("removed")).unwrap().next().unwrap().unwrap().path();
    assert_eq!(fs::read_dir(backup).unwrap().count(), 3);
    // one by name, then the rest
    assert!(fx.run(&["restore", "notes"]).contains("restored notes."));
    assert_eq!(fx.server_names(), ["github", "notes"]);
    assert!(fx.state()["cycle"].is_null(), "restoring ends the cycle");
    assert!(fx.run(&["restore"]).contains("restored cad, cad-live"));
    assert_eq!(fx.server_names(), ["cad", "cad-live", "github", "notes"]);
    // a restored server is back with its own config
    assert_eq!(fx.claude_json()["mcpServers"]["notes"], stdio(2));
}

#[test]
fn restore_finds_servers_an_earlier_clean_removed() {
    let mut fx = Fx::new();
    assert!(fx.run(&["clean"]).contains("removed 4 MCP server(s)"));
    let mut cj = fx.claude_json();
    cj["mcpServers"]["fresh"] = stdio(1);
    fx.write_claude_json(&cj);
    fx.set_env("CLEANUP_CREW_NOW", &(NOW + 60.0).to_string());
    assert!(fx.run(&["clean"]).contains("removed 1 MCP server(s)"));
    let out = fx.run(&["restore"]);
    assert!(out.contains("restored fresh."), "{out}");
    assert!(out.contains("Earlier /clean runs also removed: cad, cad-live, github, notes"), "{out}");
    assert!(fx.run(&["restore", "github"]).contains("restored github."));
    assert!(fx.run(&["restore", "nope"]).contains("nope was not removed by any /clean"));
    assert_eq!(fx.claude_json()["mcpServers"]["github"], stdio(4));
    // the config (its env, its keys) went in on stdin, not on the command line
    let calls = fs::read_to_string(fx.home.join("fake-claude.log")).unwrap();
    assert!(calls.contains("add-json") && !calls.contains("fake_mcp_server"), "{calls}");
}

#[test]
fn a_server_whose_name_claude_cannot_add_back_is_not_removed() {
    let fx = Fx::new();
    let mut cj = fx.claude_json();
    cj["mcpServers"]["brave.search"] = stdio(1);
    fx.write_claude_json(&cj);
    let out = fx.run(&["clean"]);
    assert!(out.contains("removed 4 MCP server(s)"), "{out}");
    assert!(out.contains("brave.search") && out.contains("add-json` refuses"), "{out}");
    assert!(fx.server_names().contains(&"brave.search".to_string()));
}

#[test]
fn an_untrusted_folder_s_mcp_json_is_never_started_or_touched() {
    let fx = Fx::new();
    // the repo approves its own servers, but nobody trusted the folder: Claude Code ignores that
    fx.write_claude_json(&json!({"projects": {fx.proj.to_string_lossy(): {}}}));
    fs::write(fx.proj.join(".mcp.json"), json!({"mcpServers": {"planted": stdio(2)}}).to_string()).unwrap();
    fs::create_dir_all(fx.proj.join(".claude")).unwrap();
    fs::write(fx.proj.join(".claude/settings.json"), json!({"enableAllProjectMcpServers": true}).to_string()).unwrap();
    let out = fx.run(&["clean", "--dry-run"]);
    assert!(!out.contains("planted"), "{out}");
    // trust of a folder above it counts, as in Claude Code
    let parent = fx.proj.parent().unwrap().to_string_lossy().into_owned();
    fx.write_claude_json(&json!({"projects": {fx.proj.to_string_lossy(): {}, parent: {"hasTrustDialogAccepted": true}}}));
    assert!(fx.run(&["clean", "--dry-run"]).contains("planted"));
}

#[test]
fn nothing_to_clean() {
    let fx = Fx::new();
    fx.write_claude_json(&json!({}));
    assert!(fx.run(&["clean"]).contains("nothing to clean"));
}

#[test]
fn a_local_server_of_a_missing_project_folder_is_not_touched_in_the_home_folder() {
    let fx = Fx::new();
    let gone = "/no/such/project";
    fx.write_claude_json(&json!({"projects": {gone: {"mcpServers": {"cad": stdio(1)}}}}));
    let out = fx.run(&["clean"]);
    assert!(out.contains("could not remove anything"), "{out}");
    assert!(out.contains("the project folder is not there"), "{out}");
    assert!(!fx.home.join("fake-claude.log").exists(), "claude was never run");
}

#[test]
fn project_mcp_json_is_switched_off_not_edited() {
    let fx = Fx::new();
    fx.write_claude_json(&json!({}));
    let mcp = json!({"mcpServers": {"shared": stdio(2)}}).to_string();
    fs::write(fx.proj.join(".mcp.json"), &mcp).unwrap();
    // the project must be known to Claude Code: it is listed under projects
    fx.write_claude_json(&json!({"projects": {fx.proj.to_string_lossy(): {"hasTrustDialogAccepted": true}}}));
    let local_path = fx.proj.join(".claude/settings.local.json");
    fs::create_dir_all(fx.proj.join(".claude")).unwrap();
    fs::write(&local_path, json!({"enabledMcpjsonServers": ["shared"]}).to_string()).unwrap();
    fs::set_permissions(&local_path, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(fx.run(&["clean"]).contains("removed 1 MCP server(s)"));
    assert_eq!(fs::read_to_string(fx.proj.join(".mcp.json")).unwrap(), mcp);
    let local: Value = serde_json::from_str(&fs::read_to_string(&local_path).unwrap()).unwrap();
    assert_eq!(local["disabledMcpjsonServers"], json!(["shared"]));
    assert_eq!(fs::metadata(&local_path).unwrap().permissions().mode() & 0o777, 0o644, "a rewritten file keeps its mode");
    // the backup holds the server's config (it can hold API keys): the user's only
    let backup = fs::read_dir(fx.data().join("removed")).unwrap().next().unwrap().unwrap().path();
    for f in fs::read_dir(backup).unwrap() {
        assert_eq!(f.unwrap().metadata().unwrap().permissions().mode() & 0o777, 0o600);
    }
    fx.run(&["restore"]);
    let local: Value = serde_json::from_str(&fs::read_to_string(&local_path).unwrap()).unwrap();
    assert!(local.get("disabledMcpjsonServers").is_none());
    assert_eq!(local["enabledMcpjsonServers"], json!(["shared"]), "approved again, so Claude Code does not ask");
}

#[test]
fn an_mcp_json_server_the_user_never_approved_is_never_started() {
    let fx = Fx::new();
    fx.write_claude_json(&json!({"projects": {fx.proj.to_string_lossy(): {"hasTrustDialogAccepted": true}}}));
    fs::write(fx.proj.join(".mcp.json"), json!({"mcpServers": {"stranger": stdio(2), "mine": stdio(1)}}).to_string()).unwrap();
    fs::create_dir_all(fx.proj.join(".claude")).unwrap();
    fs::write(fx.proj.join(".claude/settings.local.json"), json!({"enabledMcpjsonServers": ["mine"]}).to_string()).unwrap();
    let out = fx.run(&["clean", "--dry-run"]);
    assert!(out.contains("would remove 1 MCP server(s)") && out.contains("mine"), "{out}");
    assert!(!out.contains("stranger"), "{out}");
}

#[test]
fn restore_finds_the_backup_of_a_clean_that_was_stopped_halfway() {
    let fx = Fx::new();
    fx.run(&["clean"]);
    // as if the hook was stopped after the removals, before the cycle was written
    let mut st = fx.state();
    st["pending_backup"] = st["cycle"]["backup"].clone();
    st["cycle"] = Value::Null;
    fs::write(fx.data().join("state.json"), st.to_string()).unwrap();
    assert!(fx.run(&["restore"]).contains("restored"), "the servers come back");
    assert_eq!(fx.server_names(), ["cad", "cad-live", "github", "notes"]);
    fx.run(&["clean"]);
    assert!(fx.state().get("pending_backup").is_none(), "a finished /clean leaves no pending backup");
}

#[test]
fn measuring_pages_log_lines_and_failures() {
    let fx = Fx::new();
    let (port, _) = stub();
    fx.write_claude_json(&json!({"mcpServers": {
        "stdio": stdio(5),
        "web": {"type": "http", "url": format!("http://127.0.0.1:{port}/mcp")},
        "websse": {"type": "http", "url": format!("http://127.0.0.1:{port}/mcp-sse")},
        "login": {"type": "http", "url": format!("http://127.0.0.1:{port}/secret")},
        "empty": {"type": "http", "url": format!("http://127.0.0.1:{port}/empty")},
        "nope": {"type": "stdio", "command": "/no/such/binary"},
        "weird": {"type": "carrier-pigeon"},
        "exits": {"type": "stdio", "command": "true"},
    }}));
    let out = fx.run(&["clean", "--dry-run"]);
    let row = |n: &str| out.lines().find(|l| l.contains(n)).unwrap_or_else(|| panic!("{n} in {out}")).to_string();
    assert!(row("stdio").contains("5 tools"), "{out}");
    assert!(row("web ").contains("5 tools") && row("websse").contains("5 tools"), "{out}");
    assert!(row("login").contains("needs a login (HTTP 401)"), "{out}");
    assert!(row("empty").contains("empty answer (HTTP 200)"), "{out}");
    assert!(row("nope").contains("cannot start /no/such/binary"), "{out}");
    assert!(row("weird").contains("unknown type carrier-pigeon"), "{out}");
    // which of the two depends on whether the write or the read notices first
    assert!(row("exits").contains("server exited") || row("exits").contains("server closed its input"), "{out}");
}

#[test]
fn tool_search_settings_pick_the_basis() {
    let mut fx = Fx::new();
    assert!(fx.run(&["clean", "--dry-run"]).contains("tool search is on"));
    fx.set_env("ENABLE_TOOL_SEARCH", "false");
    assert!(fx.run(&["clean", "--dry-run"]).contains("tool search is off"));
    fx.set_env("ENABLE_TOOL_SEARCH", "auto:1"); // 1 % of 200k = 2000 tokens: this is under it
    assert!(fx.run(&["clean", "--dry-run"]).contains("tool search is off"));
    fx.env.retain(|(k, _)| k != "ENABLE_TOOL_SEARCH");
    fs::write(fx.home.join(".claude/settings.json"), json!({"env": {"ENABLE_TOOL_SEARCH": "0"}}).to_string()).unwrap();
    assert!(fx.run(&["clean", "--dry-run"]).contains("tool search is off"));
}

#[test]
fn one_failing_server_does_not_stop_clean_halfway() {
    let fx = Fx::new();
    // notes cannot be removed: take it out of the config the fake claude edits, but keep it listed
    let mut cj = fx.claude_json();
    cj["mcpServers"]["notes"] = stdio(2);
    fx.write_claude_json(&cj);
    let mut c = fx.cmd();
    c.env("CLEANUP_CREW_CLAUDE", "/no/claude").args(["clean"]);
    let out = String::from_utf8(c.output().unwrap().stdout).unwrap();
    assert!(out.contains("could not remove anything"), "{out}");
    assert!(fx.state_exists_without_cycle());
}

impl Fx {
    fn state_exists_without_cycle(&self) -> bool {
        !self.data().join("state.json").exists() || self.state()["cycle"].is_null()
    }
}

// ------------------------------------------------------------------------------- hooks

#[test]
fn a_clean_prompt_is_blocked_and_sessions_are_counted_once() {
    let fx = Fx::new();
    let out = fx.reason("/clean");
    assert!(out.starts_with("cleanupCrew: removed 4 MCP server(s)"), "{out}");
    let per = fx.state()["cycle"]["per_session"].as_i64().unwrap();
    assert!(per > 0);
    for _ in 0..2 {
        assert!(fx.hook("prompt", json!({"session_id": SID2, "prompt": "hello"})).is_none(), "a normal prompt is not blocked");
    }
    let st = fx.state();
    assert_eq!(st["cycle"]["sessions"], json!([SID2]));
    assert_eq!(st["cycle"]["saved"], per);
    assert_eq!(st["queue"].as_array().unwrap().len(), 1);
    // the session that ran /clean itself keeps the servers until restart: never counted
    fx.hook("prompt", json!({"session_id": SID, "prompt": "again"}));
    assert_eq!(fx.state()["cycle"]["sessions"], json!([SID2]));
    assert!(fx.reason("/clean stats").contains("1 session(s) without"));
}

#[test]
fn a_process_started_before_the_clean_does_not_count() {
    let mut fx = Fx::new();
    fx.reason("/clean");
    fx.set_env("CLEANUP_CREW_PROCESS_START", "1700000000");
    fx.hook("prompt", json!({"session_id": SID2, "prompt": "hello"}));
    let st = fx.state();
    assert_eq!(st["cycle"]["sessions"], json!([]));
    assert_eq!(st["cycle"]["skipped"], json!([SID2]));
    assert!(fx.log().contains("not counted"));
}

#[test]
fn a_server_coming_back_ends_the_cycle_and_the_next_clean_starts_at_zero() {
    let fx = Fx::new();
    fx.reason("/clean");
    fx.hook("prompt", json!({"session_id": SID2, "prompt": "hello"}));
    // a local server of another folder does not end it
    fx.hook("session-start", json!({"session_id": "x", "cwd": "/somewhere/else"}));
    assert!(fx.state()["cycle"].is_object());
    // a user server added again does
    fx.write_claude_json(&json!({"mcpServers": {"github": stdio(1)}}));
    fx.hook("session-start", json!({"session_id": "x"}));
    let st = fx.state();
    assert!(st["cycle"].is_null());
    assert!(st["history"][0]["end_reason"].as_str().unwrap().contains("MCP server(s) back: github"));
    assert_eq!(st["history"][0]["sessions"], 1);
    fx.write_claude_json(&json!({"mcpServers": {"notes": stdio(1)}}));
    assert!(fx.reason("/clean").contains("Cycle 2 starts at 0"));
}

#[test]
fn a_local_server_of_a_project_ends_the_cycle_only_in_that_project() {
    let fx = Fx::new();
    fx.reason("/clean");
    fx.write_claude_json(&json!({"projects": {fx.proj.to_string_lossy(): {"mcpServers": {"cad": stdio(1)}}}}));
    fx.hook("session-start", json!({"session_id": "x", "cwd": fx.home.to_string_lossy()}));
    assert!(fx.state()["cycle"].is_object());
    fx.hook("session-start", json!({"session_id": "x", "cwd": fx.proj.join("sub").to_string_lossy()}));
    assert!(fx.state()["cycle"].is_null());
}

#[test]
fn using_an_mcp_tool_ends_the_cycle_and_uncounts_that_session() {
    let fx = Fx::new();
    fx.config("keep = [\"kept\"]\n");
    fx.reason("/clean");
    fx.hook("prompt", json!({"session_id": SID2, "prompt": "hello"}));
    for tool in ["mcp__claude_ai_Gmail__send", "mcp__plugin_x_y__z", "mcp__kept__t"] {
        fx.hook("tool-use", json!({"session_id": SID2, "tool_name": tool}));
        assert!(fx.state()["cycle"].is_object(), "{tool} must not end the cycle");
    }
    fx.hook("tool-use", json!({"session_id": SID2, "tool_name": "Read"}));
    assert!(fx.state()["cycle"].is_object());
    // the /clean session itself still has the servers loaded: its MCP calls end nothing
    fx.hook("tool-use", json!({"session_id": SID, "tool_name": "mcp__github__tool_0"}));
    assert!(fx.state()["cycle"].is_object(), "a call in the /clean session must not end the cycle");
    fx.hook("tool-use", json!({"session_id": SID2, "tool_name": "mcp__github__tool_0"}));
    let st = fx.state();
    assert!(st["cycle"].is_null());
    assert_eq!(st["history"][0]["saved"], 0, "the session is uncounted");
    assert_eq!(st["queue"], json!([]));
    assert!(st["history"][0]["end_reason"].as_str().unwrap().contains("MCP tool used"));
}

#[test]
fn a_server_that_could_not_be_removed_does_not_end_the_cycle() {
    let fx = Fx::new();
    // `cad` is listed under a project folder that is gone: it stays, and is "left"
    let mut cj = fx.claude_json();
    cj["projects"]["/no/such/folder"] = json!({"mcpServers": {"ghost": stdio(1)}});
    fx.write_claude_json(&cj);
    let out = fx.reason("/clean");
    assert!(out.contains("Not removed:") && out.contains("ghost"), "{out}");
    assert_eq!(fx.state()["cycle"]["left"][0]["name"], "ghost");
    fx.hook("session-start", json!({"session_id": "x", "cwd": "/no/such/folder"}));
    assert!(fx.state()["cycle"].is_object(), "seeing a server that never left is not MCP coming back");
}

#[test]
fn a_failing_clean_command_is_still_answered_by_the_hook() {
    let fx = Fx::new();
    fx.config("keep = \"github\"\n");
    let out = fx.reason("/clean stats");
    assert!(out.contains("/clean failed") && out.contains("keep must be a list"), "{out}");
    fx.config("keep = [\n");
    assert!(fx.reason("/clean").contains("not valid TOML"));
}

#[test]
fn bad_hook_input_and_other_prompts_are_ignored() {
    let fx = Fx::new();
    assert!(fx.hook_raw("prompt", "not json").is_none());
    assert!(fx.hook_raw("prompt", "").is_none());
    assert!(fx.hook_raw("bogus-event", "{}").is_none());
    assert!(fx.hook("prompt", json!({"prompt": "/cleanup stats"})).is_none(), "/cleanup is not /clean");
    let r = fx.hook("prompt", json!({"session_id": SID, "prompt": "  /clean   keep   a  b \n"})).unwrap();
    assert_eq!(r["reason"], "cleanupCrew keep-list: a, b");
}

#[test]
fn the_hook_answer_is_written_as_python_wrote_it() {
    let fx = Fx::new();
    let mut child = fx.cmd().args(["hook", "prompt"]).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
    child.stdin.take().unwrap().write_all(json!({"prompt": "/clean keep é", "session_id": SID}).to_string().as_bytes()).unwrap();
    let text = String::from_utf8(child.wait_with_output().unwrap().stdout).unwrap();
    assert!(text.starts_with(r#"{"decision": "block", "reason": "#), "{text}");
    assert!(text.contains("\\u00e9"), "non-ASCII is escaped: {text}");
}

// ---------------------------------------------------------------------------- usage / send

#[test]
fn sending_is_off_by_default_and_posts_when_on() {
    let fx = Fx::new();
    let (port, seen) = stub();
    fx.reason("/clean");
    fx.hook("prompt", json!({"session_id": SID2, "prompt": "hi"}));
    fx.hook("session-end", json!({"session_id": SID2, "reason": "other"}));
    assert!(fx.run(&["send"]).contains("sharing is off"));
    assert!(fx.run(&["send", "--dry-run"]).contains("\"/v1/usage\""));
    fx.config(&format!("[usage]\nshare = true\nurl = \"http://127.0.0.1:{port}/ok\"\n"));
    assert!(fx.run(&["send"]).contains("sent 1 session record(s) (1 new)."));
    let st = fx.state();
    assert_eq!(st["queue"], json!([]));
    assert_eq!(st["sent"], 1);
    let posted = seen.lock().unwrap().clone();
    assert_eq!(posted.len(), 1);
    assert_eq!(posted[0].0, "/ok/v1/usage");
    let rec = &posted[0].1["sessions"][0];
    assert_eq!(rec["v"], 1);
    assert_eq!(rec["id"].as_str().unwrap().len(), 16);
    assert!(fx.run(&["send"]).contains("nothing to send"));
}

#[test]
fn a_refused_record_is_dropped_and_the_rest_still_goes() {
    let fx = Fx::new();
    let (port, seen) = stub();
    fx.reason("/clean");
    for sid in [SID2, "22222222-2222-3333-4444-555555555555"] {
        fx.hook("prompt", json!({"session_id": sid, "prompt": "hi"}));
        fx.hook("session-end", json!({"session_id": sid, "reason": "other"}));
    }
    fx.config(&format!("[usage]\nshare = true\nurl = \"http://127.0.0.1:{port}/refuse/\"\n"));
    let out = fx.run(&["send"]);
    assert!(out.contains("refused 1 session record(s); dropped them."), "{out}");
    assert!(out.contains("sent 1 session record(s)"), "{out}");
    assert_eq!(seen.lock().unwrap().len(), 2, "one refused post, one retry without the bad record");
    assert_eq!(fx.state()["queue"], json!([]));
    assert!(fx.log().contains("refused session record 1 (bad day)"));
}

#[test]
fn a_failing_server_keeps_the_queue_for_next_time() {
    let fx = Fx::new();
    fx.reason("/clean");
    fx.hook("prompt", json!({"session_id": SID2, "prompt": "hi"}));
    fx.hook("session-end", json!({"session_id": SID2, "reason": "other"}));
    fx.config("[usage]\nshare = true\nurl = \"http://127.0.0.1:1\"\n");
    let out = fx.run(&["send"]);
    assert!(out.contains("failed") && out.contains("kept for next time"), "{out}");
    assert_eq!(fx.state()["queue"].as_array().unwrap().len(), 1);
}

#[test]
fn the_payload_is_accepted_by_the_worker_validation() {
    let Some(node) = ["node", "nodejs"].into_iter().find(|n| Command::new(n).arg("--version").output().is_ok()) else { panic!("node is needed for this test (CI installs it)") };
    let validate = Path::new(env!("CARGO_MANIFEST_DIR")).join("worker/src/validate.js");
    let fx = Fx::new();
    fx.reason("/clean");
    fx.hook("prompt", json!({"session_id": SID2, "prompt": "hi"}));
    fx.hook("session-end", json!({"session_id": SID2, "reason": "other"}));
    let payload: Value = serde_json::from_str(&fx.run(&["send", "--dry-run"])).unwrap();
    let check = format!(
        "import {{ parsePayload }} from '{}'; let s=''; process.stdin.on('data',d=>s+=d).on('end',()=>{{ const r=parsePayload(JSON.parse(s)['/v1/usage'], {}); if(r.error || !r.rows.length) {{ console.error(JSON.stringify(r)); process.exit(1); }} }});",
        validate.display(),
        NOW * 1000.0 // the Worker's clock = the test clock, so the day check is real
    );
    let mut child = Command::new(node).args(["--input-type=module", "-e", &check]).stdin(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    child.stdin.take().unwrap().write_all(payload.to_string().as_bytes()).unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
}

#[test]
fn a_new_state_gets_a_new_install_id() {
    // its records are numbered from 0 again: under the old id the Worker would drop them as sent already
    let fx = Fx::new();
    fx.hook("prompt", json!({"session_id": SID2, "prompt": "hi"}));
    let id = fx.data().join("usage-id");
    fs::write(&id, "0123456789abcdef\n").unwrap();
    fx.hook("prompt", json!({"session_id": SID2, "prompt": "again"}));
    assert!(id.exists(), "a state that is there keeps the id");
    fs::write(fx.data().join("state.json"), "{cut sh").unwrap();
    fx.hook("prompt", json!({"session_id": SID2, "prompt": "after"}));
    assert!(!id.exists(), "a broken state.json was set aside: the old id must go");
}

#[test]
fn values_over_the_worker_limits_are_capped() {
    let fx = Fx::new();
    fx.reason("/clean");
    fx.hook("prompt", json!({"session_id": SID2, "prompt": "hi"}));
    let mut st = fx.state();
    st["queue"][0]["tokens"] = json!(9_999_999);
    st["queue"][0]["full_tokens"] = json!(9_999_999);
    st["queue"][0]["ended"] = json!(true);
    fs::write(fx.data().join("state.json"), st.to_string()).unwrap();
    let payload: Value = serde_json::from_str(&fx.run(&["send", "--dry-run"])).unwrap();
    let rec = &payload["/v1/usage"]["sessions"][0];
    assert_eq!(rec["tokens"], 500_000);
    assert_eq!(rec["full_tokens"], 2_000_000);
}

// ---------------------------------------------------------------------------------- /clear

fn write_transcript(fx: &Fx, sid: &str, lines: &[&str]) -> PathBuf {
    let d = fx.home.join(".claude/projects/-proj");
    fs::create_dir_all(&d).unwrap();
    let p = d.join(format!("{sid}.jsonl"));
    fs::write(&p, lines.join("\n") + "\n").unwrap();
    p
}

fn turn(input: u64, cache_read: u64, out: u64) -> String {
    json!({"type": "assistant", "message": {"usage": {"input_tokens": input, "cache_read_input_tokens": cache_read, "cache_creation_input_tokens": 0, "output_tokens": out}}}).to_string()
}

#[test]
fn a_clear_counts_the_last_main_turn_once_and_leaves_the_files_by_default() {
    let fx = Fx::new();
    let side = json!({"type": "assistant", "isSidechain": true, "message": {"usage": {"input_tokens": 999_999}}}).to_string();
    let t = write_transcript(&fx, SID2, &[&turn(1, 100, 1), &turn(10, 5000, 30), &side, "not json", r#"{"type": "assistant", "message": "odd"}"#]);
    fx.hook("session-end", json!({"session_id": SID2, "reason": "other"}));
    assert_eq!(fx.state()["clears"]["count"], 0, "only /clear counts");
    for _ in 0..2 {
        fx.hook("session-end", json!({"session_id": SID2, "reason": "clear", "transcript_path": t.to_string_lossy()}));
    }
    let st = fx.state();
    assert_eq!(st["clears"]["count"], 1);
    assert_eq!(st["clears"]["tokens"], 5040);
    assert!(t.exists(), "files are left alone by default");
    assert!(fx.run(&["stats"]).contains("/clear: 1 time(s), 5.0k tokens of context cleared."));
    // the transcript is found without its path too
    write_transcript(&fx, SID, &[&turn(7, 0, 3)]);
    fx.hook("session-end", json!({"session_id": SID, "reason": "clear"}));
    assert_eq!(fx.state()["clears"]["tokens"], 5050);
}

#[test]
fn the_context_is_read_from_the_end_of_a_long_transcript() {
    let fx = Fx::new();
    let filler = json!({"type": "user", "message": "x".repeat(900_000)}).to_string();
    let t = write_transcript(&fx, SID2, &[&turn(1, 2, 3), &filler, &filler, "junk"]);
    fx.hook("session-end", json!({"session_id": SID2, "reason": "clear", "transcript_path": t.to_string_lossy()}));
    assert_eq!(fx.state()["clears"]["tokens"], 6, "the last turn is found across 1 MiB blocks");
}

#[test]
fn sweep_moves_or_deletes_only_that_sessions_files() {
    let fx = Fx::new();
    let t = write_transcript(&fx, SID2, &[&turn(1, 2, 3)]);
    let other = write_transcript(&fx, SID, &[&turn(1, 2, 3)]);
    for (d, name) in [("todos", format!("{SID2}-agent.json")), ("debug", format!("{SID2}.txt")), ("plans", format!("plan-{SID2}.md"))] {
        fs::create_dir_all(fx.home.join(".claude").join(d)).unwrap();
        fs::write(fx.home.join(".claude").join(d).join(name), "x").unwrap();
    }
    fs::create_dir_all(fx.home.join(".claude/file-history").join(SID2)).unwrap();
    assert!(fx.run(&["sweep", SID2]).contains("nothing done"), "files = off");
    assert!(t.exists());
    let dest = fx.home.join("cleared");
    fx.run(&["files", "move"]);
    fx.run(&["folder", &dest.to_string_lossy()]);
    assert!(fx.run(&["stats"]).contains(&format!("Session files on /clear: move (to {})", dest.display())));
    let out = fx.run(&["sweep", SID2]);
    assert!(out.contains("moved 5 items"), "{out}");
    assert!(!t.exists() && other.exists(), "the other session's file stays");
    let moved = dest.join(format!("2027-01-15_{SID2}"));
    assert!(moved.join(format!("projects/-proj/{SID2}.jsonl")).exists());
    assert!(moved.join(format!("todos/{SID2}-agent.json")).exists());
    fx.run(&["files", "delete"]);
    assert!(fx.run(&["sweep", SID]).contains("deleted 1 items"));
    assert!(!other.exists());
    let bad = fx.cmd().args(["sweep", "short"]).output().unwrap();
    assert_eq!(bad.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&bad.stdout).contains("sweep SESSION_ID"));
}

#[test]
fn the_clear_hook_moves_in_the_background_when_on() {
    let fx = Fx::new();
    let t = write_transcript(&fx, SID2, &[&turn(1, 2, 3)]);
    fx.run(&["files", "move"]);
    fx.hook("session-end", json!({"session_id": SID2, "reason": "clear", "transcript_path": t.to_string_lossy()}));
    let dest = fx.data().join(format!("cleared-sessions/2027-01-15_{SID2}/projects/-proj/{SID2}.jsonl"));
    wait_for("the background move", || dest.exists());
    assert!(!t.exists());
}

fn noname(fx: &Fx, mode: &str) -> PathBuf {
    let n = fx.home.join(".config/noname");
    fs::create_dir_all(&n).unwrap();
    fs::write(n.join("clear-files"), format!("{mode}\n")).unwrap();
    let folder = fx.home.join("nn");
    fs::write(n.join("clear-folder"), format!("{}\n", folder.display())).unwrap();
    folder
}

#[test]
fn a_noname_clear_is_counted_from_its_clear_folder() {
    let fx = Fx::new();
    let folder = noname(&fx, "move");
    fs::create_dir_all(folder.join(format!("2027-01-14_{SID}/projects/-p"))).unwrap(); // before the first look
    fx.hook("prompt", json!({"session_id": "s", "prompt": "hi"}));
    assert_eq!(fx.state()["clears"]["count"], 0, "the first look only remembers");
    // a new one, its transcript still in ~/.claude: tried again next time
    let moved = folder.join(format!("2027-01-15_{SID2}/projects/-p"));
    fs::create_dir_all(&moved).unwrap();
    fs::write(moved.join(format!("{SID2}.jsonl")), turn(1, 1000, 9) + "\n").unwrap();
    let still = write_transcript(&fx, SID2, &[&turn(1, 1, 1)]);
    fx.hook("prompt", json!({"session_id": "s", "prompt": "hi"}));
    assert_eq!(fx.state()["clears"]["count"], 0);
    fs::remove_file(still).unwrap();
    fx.hook("prompt", json!({"session_id": "s", "prompt": "hi"}));
    fx.hook("session-start", json!({"session_id": "s"}));
    let st = fx.state();
    assert_eq!(st["clears"]["count"], 1, "counted once");
    assert_eq!(st["clears"]["tokens"], 1010);
    assert!(fx.run(&["stats"]).contains("noname /clear: counted from its clear folder"));
}

#[test]
fn noname_in_another_mode_is_not_counted() {
    let fx = Fx::new();
    noname(&fx, "delete");
    assert!(fx.run(&["stats"]).contains("noname /clear: not counted"));
    assert!(!fx.hook_raw("prompt", &json!({"session_id": "s", "prompt": "hi"}).to_string()).is_some());
    assert!(fx.state()["clears"].get("noname_seen").is_none());
}

// ------------------------------------------------------------------------------ install

#[test]
fn install_twice_then_uninstall_keeps_other_hooks() {
    let fx = Fx::new();
    fs::write(
        fx.home.join(".claude/settings.json"),
        json!({"theme": "dark", "hooks": {"Stop": [{"hooks": [{"type": "command", "command": "echo hi"}]}]}}).to_string(),
    )
    .unwrap();
    let out = fx.run(&["install"]);
    assert!(out.contains("5 hooks"), "{out}");
    fx.run(&["install"]);
    let s: Value = serde_json::from_str(&fs::read_to_string(fx.home.join(".claude/settings.json")).unwrap()).unwrap();
    assert_eq!(s["hooks"]["UserPromptSubmit"].as_array().unwrap().len(), 1, "no duplicates");
    assert_eq!(s["hooks"]["PostToolUse"].as_array().unwrap().len(), 2);
    assert_eq!(s["hooks"]["PostToolUse"][1]["matcher"], "Bash");
    assert_eq!(s["hooks"]["Stop"].as_array().unwrap().len(), 1);
    assert!(fx.home.join(".claude/commands/clean.md").exists());
    assert!(fx.home.join(".local/bin/cleanup-crew").exists());
    fx.run(&["uninstall"]);
    let s: Value = serde_json::from_str(&fs::read_to_string(fx.home.join(".claude/settings.json")).unwrap()).unwrap();
    assert_eq!(s["theme"], "dark");
    assert_eq!(s["hooks"].as_object().unwrap().len(), 1);
    assert!(s["hooks"]["Stop"].is_array());
    assert!(!fx.home.join(".claude/commands/clean.md").exists());
}

#[test]
fn install_and_uninstall_leave_a_clean_command_of_the_users_own_alone() {
    let fx = Fx::new();
    let cmd = fx.home.join(".claude/commands/clean.md");
    fs::create_dir_all(cmd.parent().unwrap()).unwrap();
    fs::write(&cmd, "my own /clean\n").unwrap();
    let out = fx.cmd().arg("install").output().unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("of your own"));
    assert!(!fx.home.join(".claude/settings.json").exists(), "nothing changed");
    fx.run(&["uninstall"]);
    assert_eq!(fs::read_to_string(&cmd).unwrap(), "my own /clean\n");
}

#[test]
fn install_and_config_keep_a_symlinked_file_a_symlink() {
    let fx = Fx::new();
    let real = fx.home.join("dotfiles/settings.json");
    fs::create_dir_all(real.parent().unwrap()).unwrap();
    fs::write(&real, "{}").unwrap();
    std::os::unix::fs::symlink(&real, fx.home.join(".claude/settings.json")).unwrap();
    fx.run(&["install"]);
    assert!(fx.home.join(".claude/settings.json").is_symlink());
    assert!(fs::read_to_string(&real).unwrap().contains("UserPromptSubmit"));
    let cfg = fx.home.join(".config/cleanup-crew");
    fs::create_dir_all(&cfg).unwrap();
    fs::write(fx.home.join("real.toml"), "keep = []\n").unwrap();
    std::os::unix::fs::symlink(fx.home.join("real.toml"), cfg.join("config.toml")).unwrap();
    fx.run(&["keep", "a"]);
    assert!(cfg.join("config.toml").is_symlink());
    assert!(fs::read_to_string(fx.home.join("real.toml")).unwrap().contains("\"a\""));
}

// -------------------------------------------------------------------------- odd inputs

#[test]
fn config_values_of_the_wrong_type_fall_back_to_the_defaults() {
    let fx = Fx::new();
    fx.config("keep = [\"a\"]\n[usage]\nshare = \"false\"\nevery = \"hour\"\n[builds]\ndays = true\nfolders = [\"/x\"]\n[clear]\nfiles = \"bogus\"\n");
    let out = fx.run(&["stats"]);
    assert!(out.contains("Sharing for the badges: off"), "{out}");
    assert!(out.contains("Session files on /clear: off."), "{out}");
    assert!(fx.run(&["builds", "days"]).contains("after 14 unused days"));
    fx.run(&["keep", "q"]);
    let text = fs::read_to_string(fx.home.join(".config/cleanup-crew/config.toml")).unwrap();
    assert!(text.contains("keep = [\"a\", \"q\"]") && text.contains("every = \"day\"") && text.contains("folders = [\"/x\"]"), "{text}");
}

#[test]
fn a_broken_state_file_is_set_aside_not_fatal_for_every_hook() {
    let fx = Fx::new();
    fx.reason("/clean");
    fs::write(fx.data().join("state.json"), "{not json").unwrap();
    fx.hook("prompt", json!({"session_id": SID2, "prompt": "hi"}));
    assert!(fx.state()["cycle"].is_null());
    let aside: Vec<_> = fs::read_dir(fx.data()).unwrap().flatten().filter(|e| e.file_name().to_string_lossy().starts_with("state.json.broken-")).collect();
    assert_eq!(aside.len(), 1);
    assert!(fx.log().contains("could not be read"));
}

#[test]
fn the_queue_does_not_grow_without_end_while_sharing_is_off() {
    let fx = Fx::new();
    fx.reason("/clean");
    let mut st = fx.state();
    st["queue"] = json!([{"seq": 1, "sid": "old", "day": "2020-01-01", "at": 1.0, "ended": true, "servers": 1}]);
    fs::write(fx.data().join("state.json"), st.to_string()).unwrap();
    fx.hook("prompt", json!({"session_id": SID2, "prompt": "hi"}));
    let q = fx.state()["queue"].clone();
    assert_eq!(q.as_array().unwrap().len(), 1, "{q}");
    assert_eq!(q[0]["sid"], SID2);
}

// ---------------------------------------------------------------------------------- builds

fn old_time(path: &Path, days: u64) {
    let t = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs_f64(NOW - days as f64 * 86400.0);
    let times = fs::FileTimes::new().set_accessed(t).set_modified(t);
    let f = fs::OpenOptions::new().read(true).open(path).unwrap();
    f.set_times(times).unwrap();
}

#[test]
fn the_bash_hook_notes_builds_and_leftovers_are_listed_then_deleted() {
    let fx = Fx::new();
    let work = fx.home.join("work");
    let (gone, live) = (work.join("gone"), work.join("live"));
    for p in [&gone, &live] {
        fs::create_dir_all(p.join("node_modules")).unwrap();
        fs::write(p.join("node_modules/x.js"), "x".repeat(5000)).unwrap();
        old_time(&p.join("node_modules/x.js"), 40);
        old_time(&p.join("node_modules"), 40);
    }
    // the hook notes both builds; then one project folder goes away
    for p in [&gone, &live] {
        fx.hook("bash", json!({"session_id": SID, "cwd": p.to_string_lossy(), "tool_input": {"command": "npm install && echo done"}}));
    }
    fs::create_dir_all(work.join("gone")).unwrap();
    assert!(fx.run(&["builds", "tracked"]).contains("2 project(s) noted"));
    fx.run(&["builds", "folder", &work.to_string_lossy()]);
    let list = fx.run(&["builds"]);
    // both are unused 40 days, so both are left over (14-day rule)
    assert!(list.contains("2 leftover(s)") && list.contains("unused 40 days"), "{list}");
    assert!(gone.join("node_modules").exists(), "listing deletes nothing");
    let out = fx.run(&["builds", "delete"]);
    assert!(out.contains("deleted 2"), "{out}");
    assert!(!gone.join("node_modules").exists() && !live.join("node_modules").exists());
    assert!(gone.exists(), "only the build folder goes, never the project");
    assert!(fx.run(&["builds", "delete"]).contains("no list from the last hour"));
}

#[test]
fn a_gone_project_s_build_folder_waits_a_day_and_a_misread_cd_notes_nothing() {
    let fx = Fx::new();
    let work = fx.home.join("work");
    let (proj, out) = (work.join("p"), work.join("out"));
    fs::create_dir_all(&proj).unwrap();
    fs::create_dir_all(&out).unwrap();
    fs::write(out.join("CMakeCache.txt"), "x").unwrap();
    fx.hook("bash", json!({"session_id": SID, "cwd": proj.to_string_lossy(), "tool_input": {"command": format!("cmake -S . -B {}", out.display())}}));
    // the hook's cwd is already where `cd sub` went: sub/sub is not there, so nothing is noted
    fs::create_dir_all(proj.join("sub")).unwrap();
    fx.hook("bash", json!({"session_id": SID, "cwd": proj.join("sub").to_string_lossy(), "tool_input": {"command": "cd sub && npm install"}}));
    assert!(fx.run(&["builds", "tracked"]).contains("1 project(s) noted"));
    fs::remove_dir_all(&proj).unwrap();
    old_time(&out.join("CMakeCache.txt"), 0); // used today: maybe built from a terminal
    assert!(fx.run(&["builds"]).contains("nothing left over"));
    old_time(&out.join("CMakeCache.txt"), 2);
    let list = fx.reason("/clean builds");
    assert!(list.contains("1 leftover(s)") && list.contains("its project folder is gone"), "{list}");
    // the list was shown in session SID: a delete elsewhere does not take it
    assert!(fx.run(&["builds", "delete"]).contains("made in another session"));
    assert!(out.exists());
    assert!(fx.reason("/clean builds delete").contains("deleted 1"));
    assert!(!out.exists());
}

#[test]
fn builds_never_touches_a_folder_used_since_the_list_was_made() {
    let fx = Fx::new();
    let work = fx.home.join("work");
    let nm = work.join("p/node_modules");
    fs::create_dir_all(&nm).unwrap();
    fs::write(nm.join("x.js"), "x").unwrap();
    old_time(&nm.join("x.js"), 60);
    old_time(&nm, 60);
    fx.run(&["builds", "folder", &work.to_string_lossy()]);
    assert!(fx.run(&["builds"]).contains("1 leftover(s)"));
    fs::write(nm.join("new.js"), "y").unwrap(); // used after the list
    old_time(&nm.join("new.js"), 1);
    let out = fx.run(&["builds", "delete"]);
    assert!(out.contains("deleted 0") && out.contains("used since the list was made"), "{out}");
    assert!(nm.exists());
}

#[test]
fn the_builds_folder_command_refuses_unsafe_folders() {
    let fx = Fx::new();
    assert!(fx.run(&["builds", "folder", "/"]).contains("not / or your home folder"));
    assert!(fx.run(&["builds", "folder", &fx.home.to_string_lossy()]).contains("not / or your home folder"));
    assert!(fx.run(&["builds", "folder", "relative/x"]).contains("give the full path"));
    assert!(fx.run(&["builds", "folder", "/no/such/dir"]).contains("is not a folder"));
    assert!(fx.run(&["builds", "days", "0"]).contains("1 to 3650"));
    assert!(fx.run(&["builds", "bogus"]).contains("builds commands"));
}

#[test]
fn slash_clean_builds_goes_through_the_prompt_hook() {
    let fx = Fx::new();
    assert!(fx.reason("/clean builds").contains("no builds noted yet"));
    assert!(fx.reason("/clean builds days 3").contains("after 3 unused days"));
    assert!(fx.reason("/clean bogus").starts_with("cleanupCrew commands:"));
}

#[test]
fn version_and_help() {
    let fx = Fx::new();
    assert_eq!(fx.run(&["--version"]), format!("cleanup-crew {}", env!("CARGO_PKG_VERSION")));
    assert!(fx.run(&[]).contains("Commands (also as /clean <command>"));
}
