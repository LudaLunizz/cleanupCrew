//! Finding the user's own MCP servers, and removing or putting them back.

use crate::core::*;
use regex::Regex;
use serde_json::{json, Map, Value as J};
use std::collections::BTreeSet;
use std::io::{Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
pub struct Server {
    pub name: String,
    pub scope: String, // user | local | project
    pub config: J,
    pub project: Option<String>, // the folder for local and project scope
}

impl Server {
    pub fn new(name: &str, scope: &str, config: J, project: Option<&str>) -> Server {
        Server { name: name.into(), scope: scope.into(), config, project: project.map(String::from) }
    }
    pub fn where_(&self) -> String {
        if self.scope == "user" {
            "user".into()
        } else {
            format!("{} {}", self.scope, self.project.clone().unwrap_or_default())
        }
    }
}

/// A server name as it appears in tool names (mcp__<server>__<tool>).
pub fn norm(name: &str) -> String {
    name.chars().map(|c| if c.is_ascii_alphanumeric() || c == '_' || c == '-' { c } else { '_' }).collect()
}

fn settings_list(path: &Path, key: &str) -> Vec<String> {
    match read_json(path, json!({})) {
        Ok(J::Object(o)) => match o.get(key) {
            Some(J::Array(a)) => a.iter().map(py_str).collect(),
            _ => vec![],
        },
        _ => vec![],
    }
}

/// Claude Code's folder trust: the folder or a folder above it had its trust dialog accepted.
fn trusted(projects: &Map<String, J>, project: &str) -> bool {
    Path::new(project).ancestors().any(|p| projects.get(&*p.to_string_lossy()).and_then(|e| e.get("hasTrustDialogAccepted")).and_then(J::as_bool) == Some(true))
}

/// The servers of a project's .mcp.json that Claude Code starts: approved (by name, or all of
/// them) and not switched off. One the user never approved never ran, so /clean must not start it.
fn project_mcp_on(project: &str, entry: &J, servers: Vec<(String, J)>) -> Vec<(String, J)> {
    let files = [
        claude_dir().join("settings.json"),
        Path::new(project).join(".claude").join("settings.json"),
        Path::new(project).join(".claude").join("settings.local.json"),
    ];
    let names = |key: &str| -> BTreeSet<String> {
        let mut set: BTreeSet<String> = match entry.get(key) {
            Some(J::Array(a)) => a.iter().map(py_str).collect(),
            _ => BTreeSet::new(),
        };
        for p in &files {
            set.extend(settings_list(p, key));
        }
        set
    };
    // the most specific settings file that says it wins, as in Claude Code
    let all = files
        .iter()
        .rev()
        .find_map(|p| read_json(p, json!({})).ok()?.get("enableAllProjectMcpServers")?.as_bool())
        .or_else(|| entry.get("enableAllProjectMcpServers")?.as_bool())
        .unwrap_or(false);
    let (on, off) = (names("enabledMcpjsonServers"), names("disabledMcpjsonServers"));
    servers.into_iter().filter(|(n, _)| (all || on.contains(n)) && !off.contains(n)).collect()
}

/// The {name: config} map of an mcpServers key; anything else (a list, a string, a hand edit
/// gone wrong) is skipped, so one odd file does not stop /clean for all.
fn servers_in(d: &J) -> Vec<(String, J)> {
    match d.get("mcpServers") {
        Some(J::Object(m)) => m.iter().filter(|(_, c)| c.is_object()).map(|(n, c)| (n.clone(), c.clone())).collect(),
        _ => vec![],
    }
}

/// Every MCP server in the user's own config files that Claude Code would start.
///
/// claude.ai connectors (Anthropic's) and plugin servers are not in these files, so they are
/// never listed and never touched.
pub fn find_servers() -> Res<Vec<Server>> {
    let cj = read_json(&claude_json(), json!({}))?;
    let mut out: Vec<Server> = servers_in(&cj).into_iter().map(|(n, c)| Server::new(&n, "user", c, None)).collect();
    let empty = Map::new();
    let projects = match cj.get("projects") {
        Some(J::Object(m)) => m,
        _ => &empty,
    };
    for (project, entry) in projects {
        let entry = if entry.is_object() { entry.clone() } else { json!({}) };
        for (n, c) in servers_in(&entry) {
            out.push(Server::new(&n, "local", c, Some(project)));
        }
        let mcp = Path::new(project).join(".mcp.json");
        // An untrusted folder: Claude Code does not read its .claude/settings*.json, so a repo's own
        // approval must not make /clean start its commands, and switching a server off there
        // (settings.local.json) would not work. Its .mcp.json is left alone.
        if mcp.is_file() && trusted(projects, project) {
            let servers = match read_json(&mcp, json!({})) {
                Ok(v) => servers_in(&v),
                Err(_) => vec![],
            };
            for (n, c) in project_mcp_on(project, &entry, servers) {
                out.push(Server::new(&n, "project", c, Some(project)));
            }
        }
    }
    Ok(out)
}

pub fn applies_to(server: &Server, cwd: &str) -> bool {
    if server.scope == "user" {
        return true;
    }
    let p = server.project.clone().unwrap_or_default();
    cwd == p || cwd.starts_with(&format!("{}/", p.trim_end_matches('/')))
}

/// MCP tool calls that do not end a cycle: Anthropic connectors, plugins, the IDE's built-in
/// server (VS Code, JetBrains), the keep-list.
pub fn protected_tool(server_part: &str, keep: &[String]) -> bool {
    server_part.starts_with("claude_ai_")
        || server_part.starts_with("plugin_")
        || server_part == "ide"
        || keep.iter().any(|k| norm(k) == server_part)
}

static VAR: OnceLock<Regex> = OnceLock::new();

/// ${VAR} and ${VAR:-default}, as Claude Code expands them in MCP configs.
pub fn expand_str(v: &str) -> String {
    let re = VAR.get_or_init(|| Regex::new(r"\$\{([A-Za-z_][A-Za-z0-9_]*)(?::-([^}]*))?\}").unwrap());
    re.replace_all(v, |m: &regex::Captures| {
        std::env::var(&m[1]).unwrap_or_else(|_| m.get(2).map(|x| x.as_str().to_string()).unwrap_or_default())
    })
    .into_owned()
}

pub fn expand(v: &J) -> J {
    match v {
        J::String(s) => J::String(expand_str(s)),
        J::Array(a) => J::Array(a.iter().map(expand).collect()),
        J::Object(o) => J::Object(o.iter().map(|(k, v)| (k.clone(), expand(v))).collect()),
        other => other.clone(),
    }
}

/// 'deferred' when Claude Code loads only tool names (tool search on), else 'full'.
pub fn tool_search_basis(full_total: i64) -> Res<&'static str> {
    let mut v = std::env::var("ENABLE_TOOL_SEARCH").ok();
    if v.is_none() {
        let settings = read_json(&claude_dir().join("settings.json"), json!({}))?;
        v = settings.get("env").and_then(|e| e.get("ENABLE_TOOL_SEARCH")).map(py_str);
    }
    let v = v.unwrap_or_else(|| "true".into()).trim().to_lowercase();
    if ["false", "0", "no", "off"].contains(&v.as_str()) {
        return Ok("full");
    }
    if v.starts_with("auto") {
        let mut pct = 10.0;
        if let Some((_, tail)) = v.split_once(':') {
            if let Ok(p) = tail.trim().parse::<f64>() {
                pct = p;
            }
        }
        return Ok(if full_total as f64 > CONTEXT_TOKENS * pct / 100.0 { "deferred" } else { "full" });
    }
    Ok("deferred")
}

// ------------------------------------------------------------------------- removing them

pub fn removed_dir() -> std::path::PathBuf {
    data_dir().join("removed")
}

/// Run `claude ...` (60 s at most): (ok, the message to show).
pub fn run_claude(args: &[&str], cwd: Option<&str>) -> (bool, String) {
    run_claude_in(args, cwd, None)
}

/// run_claude with `input` on its stdin.
fn run_claude_in(args: &[&str], cwd: Option<&str>, input: Option<&str>) -> (bool, String) {
    let Some(exe) = claude_bin() else { return (false, "the claude command was not found".into()) };
    let wd = match cwd {
        Some(c) if is_dir(c) => c.to_string(),
        _ => s(&home()),
    };
    let stdin = if input.is_some() { Stdio::piped() } else { Stdio::null() };
    let mut child = match Command::new(&exe).args(args).current_dir(wd).stdin(stdin).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn() {
        Ok(c) => c,
        Err(e) => return (false, format!("[Errno {}] {}: '{exe}'", e.raw_os_error().unwrap_or(0), crate::mcp::os_msg(&e))),
    };
    if let (Some(text), Some(mut w)) = (input, child.stdin.take()) {
        let text = text.to_string();
        // its own thread: a child that never reads must not block us past the timeout; dropping w closes stdin
        std::thread::spawn(move || {
            // lint-allow(drop-call-result): a child that exits early fails on its own and says why
            let _ = w.write_all(text.as_bytes());
        });
    }
    let read = |mut r: Box<dyn Read + Send>| {
        std::thread::spawn(move || {
            let mut b = Vec::new();
            let _ = r.read_to_end(&mut b);
            String::from_utf8_lossy(&b).into_owned()
        })
    };
    let (out_t, err_t) = (read(Box::new(child.stdout.take().unwrap())), read(Box::new(child.stderr.take().unwrap())));
    let end = Instant::now() + Duration::from_secs(60);
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break Some(st),
            Ok(None) if Instant::now() < end => std::thread::sleep(Duration::from_millis(20)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };
    let (out, errs) = (out_t.join().unwrap_or_default(), err_t.join().unwrap_or_default());
    let Some(st) = status else { return (false, "timed out after 60 seconds".into()) };
    (st.success(), (if errs.is_empty() { out } else { errs }).trim().to_string())
}

/// Switch a .mcp.json server off (or on again) in the project's settings.local.json.
pub fn set_mcpjson_off(project: &str, name: &str, off: bool) -> Res<()> {
    let p = Path::new(project).join(".claude").join("settings.local.json");
    let mut data = read_json(&p, json!({}))?;
    let o = data.as_object_mut().ok_or_else(|| Error(format!("{} is not a JSON object", p.display())))?;
    let strs = |v: Option<&J>| -> Vec<J> {
        match v {
            Some(J::Array(a)) => a.iter().filter(|x| x.as_str() != Some(name)).cloned().collect(),
            _ => vec![],
        }
    };
    let mut names = strs(o.get("disabledMcpjsonServers"));
    let mut en = strs(o.get("enabledMcpjsonServers"));
    if off {
        names.push(json!(name));
    } else {
        en.push(json!(name)); // it was approved before /clean took it out: without this Claude Code asks again
    }
    o.insert("enabledMcpjsonServers".into(), J::Array(en));
    if names.is_empty() {
        o.remove("disabledMcpjsonServers");
    } else {
        o.insert("disabledMcpjsonServers".into(), J::Array(names));
    }
    write_json(&p, &data)
}

/// Why a local-scope server cannot be changed: `claude mcp` works on the project it is run in,
/// and run_claude falls back to the home folder when that folder is gone, which would remove or
/// add the server in the wrong project.
fn project_missing(scope: &str, project: Option<&str>) -> String {
    if scope != "user" && !project.is_some_and(is_dir) {
        return format!("the project folder is not there ({}): not touched", project.unwrap_or("None"));
    }
    String::new()
}

/// "" when gone, else why not.
pub fn remove(server: &Server) -> Res<String> {
    if server.scope == "project" {
        set_mcpjson_off(server.project.as_deref().unwrap_or(""), &server.name, /* off = */ true)?;
        return Ok(String::new());
    }
    let why = project_missing(&server.scope, server.project.as_deref());
    if !why.is_empty() {
        return Ok(why);
    }
    if !server.name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-') {
        // `claude mcp remove` takes it, but `claude mcp add-json` refuses the name: no way back
        return Ok("its name has characters `claude mcp add-json` refuses, so restore could not put it back: not touched".into());
    }
    let (ok, msg) = run_claude(&["mcp", "remove", "-s", &server.scope, &server.name], server.project.as_deref());
    Ok(if ok { String::new() } else if msg.is_empty() { "claude mcp remove failed".into() } else { msg })
}

pub fn restore_one(entry: &J) -> Res<String> {
    let project = entry.get("project").and_then(J::as_str);
    let (name, scope) = (entry.gs("name"), entry.gs("scope"));
    let why = project_missing(&scope, project);
    if !why.is_empty() {
        return Ok(why);
    }
    if scope == "project" {
        set_mcpjson_off(project.unwrap_or(""), &name, /* off = */ false)?;
        return Ok(String::new());
    }
    let cfg = serde_json::to_string(&entry["config"])?;
    // on stdin: on the command line its keys (env, headers) are readable in /proc by any user
    let (mut ok, mut msg) = run_claude_in(&["mcp", "add-json", "-s", &scope, &name, "-"], project, Some(&cfg));
    if !ok && msg.to_lowercase().contains("json") {
        // a claude from before `-` (stdin) took "-" as the JSON itself
        (ok, msg) = run_claude(&["mcp", "add-json", "-s", &scope, &name, &cfg], project);
    }
    Ok(if ok { String::new() } else if msg.is_empty() { "claude mcp add-json failed".into() } else { msg })
}
