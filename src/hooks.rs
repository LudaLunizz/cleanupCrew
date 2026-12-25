//! Claude Code hook entry points, the /clean command dispatcher and install/uninstall.

use crate::builds::{do_builds, track_builds};
use crate::clean::*;
use crate::core::*;
use crate::counting::*;
use crate::servers::*;
use crate::usage::{do_send, send_in_background};
use regex::Regex;
use serde_json::{json, Value as J};
use std::io::Read;
use std::path::PathBuf;

pub fn handle_command(args: &[String], session_id: &str) -> Res<String> {
    let cmd = args.first().map(String::as_str).unwrap_or("");
    let rest = if args.is_empty() { &[] } else { &args[1..] };
    let first = rest.first().cloned().unwrap_or_default();
    match cmd {
        "" | "now" | "run" => do_clean(session_id, /* dry_run = */ false),
        "dry" | "dry-run" | "--dry-run" | "preview" => do_clean(session_id, /* dry_run = */ true),
        "stats" | "status" => do_stats(),
        "restore" | "undo" => do_restore(if rest.is_empty() { "all" } else { &first }),
        "keep" => do_keep(rest, /* add = */ true),
        "unkeep" => do_keep(rest, /* add = */ false),
        "share" => do_share(&first),
        "files" => do_files(&first),
        "folder" => do_folder(&rest.join(" ")),
        "send" => do_send(rest.iter().any(|a| a == "--dry-run")),
        "builds" => do_builds(rest, session_id),
        _ => Ok("cleanupCrew commands: /clean, /clean dry, /clean stats, /clean restore [NAME|all], /clean keep [NAME...], /clean unkeep NAME..., /clean files off|move|delete, /clean folder PATH, /clean share on|off, /clean send, /clean builds [delete | folder PATH | unfolder PATH | days N | tracked]".into()),
    }
}

/// Never fails: a hook error must not get in the way of the user's session.
pub fn hook(event: &str) -> i32 {
    let r = std::panic::catch_unwind(|| run_hook(event));
    match r {
        Ok(Ok(())) => {}
        Ok(Err(e)) => log(&format!("hook {event} failed: {e}")),
        Err(_) => log(&format!("hook {event} failed: panic")),
    }
    0
}

fn run_hook(event: &str) -> Res<()> {
    let mut input = String::new();
    let _ = std::io::stdin().read_to_string(&mut input);
    let data: J = match serde_json::from_str(if input.trim().is_empty() { "{}" } else { &input }) {
        Ok(d) => d,
        Err(_) => return Ok(()),
    };
    let field = |k: &str| match data.get(k) {
        Some(v) if v.truthy() => py_str(v),
        _ => String::new(),
    };
    let sid = field("session_id");
    match event {
        "prompt" => {
            let re = Regex::new(r"(?s)^\s*/clean(?:\s+(.*))?$").unwrap();
            if let Some(m) = re.captures(&field("prompt")) {
                let args: Vec<String> = m.get(1).map(|x| x.as_str()).unwrap_or("").split_whitespace().map(String::from).collect();
                let text = match handle_command(&args, &sid) {
                    Ok(t) => t,
                    Err(e) => {
                        // say it here; never let /clean reach the model
                        log(&format!("/clean failed: {e}"));
                        format!("cleanupCrew: /clean failed ({e}). Nothing else was done; see {}.", data_dir().join("log.txt").display())
                    }
                };
                // Blocking keeps the prompt from reaching the model: the report costs 0 tokens.
                println!("{}", py_dumps(&json!({"decision": "block", "reason": text})));
                return Ok(());
            }
            with_state(|st| -> Res<()> {
                scan_noname_clears(st);
                count_session(st, &sid)?;
                Ok(())
            })??;
        }
        "session-start" => {
            let cwd = if field("cwd").is_empty() { s(&std::env::current_dir().unwrap_or_default()) } else { field("cwd") };
            let keep = Config::load()?.keep;
            let servers: Vec<Server> = find_servers()?.into_iter().filter(|s| !keep.contains(&s.name) && applies_to(s, &cwd)).collect();
            with_state(|st| {
                scan_noname_clears(st);
                let left: Vec<(String, String, Option<String>)> = st["cycle"]
                    .ga("left")
                    .iter()
                    .map(|e| (e.gs("name"), e.gs("scope"), e.get("project").and_then(J::as_str).map(String::from)))
                    .collect();
                let mut back: Vec<String> = servers
                    .iter()
                    .filter(|s| !left.contains(&(s.name.clone(), s.scope.clone(), s.project.clone())))
                    .map(|s| s.name.clone())
                    .collect();
                back.sort();
                back.dedup();
                if !back.is_empty() && st["cycle"].truthy() {
                    end_cycle(st, &format!("MCP server(s) back: {}", back.join(", ")));
                }
            })?;
            send_in_background()?;
        }
        "session-end" => {
            let cleared = data.get("reason").and_then(J::as_str) == Some("clear") && valid_sid(&sid);
            let mut size = 0;
            if cleared {
                let tp = field("transcript_path");
                let path: Option<PathBuf> = if tp.is_empty() { transcript_of(&sid) } else { Some(PathBuf::from(tp)) };
                size = path.map(|p| context_size(&p)).unwrap_or(0);
            }
            with_state(|st| {
                if let Some(q) = st["queue"].as_array_mut() {
                    for r in q.iter_mut().filter(|r| r.gs("sid") == sid) {
                        r["ended"] = json!(true);
                    }
                }
                if cleared {
                    record_clear(st, &sid, size);
                }
            })?;
            if cleared && Config::load()?.clear_files != "off" {
                sweep_in_background(&sid);
            }
        }
        "bash" => {
            let cwd = if field("cwd").is_empty() { s(&std::env::current_dir().unwrap_or_default()) } else { field("cwd") };
            if let Some(cmd) = data.get("tool_input").and_then(|t| t.get("command")).and_then(J::as_str).filter(|c| !c.is_empty()) {
                track_builds(cmd, &cwd)?;
            }
        }
        "tool-use" => {
            let name = field("tool_name");
            if let Some(rest) = name.strip_prefix("mcp__") {
                let server = rest.split("__").next().unwrap_or("");
                if !protected_tool(server, &Config::load()?.keep) {
                    with_state(|st| {
                        let c = &st["cycle"];
                        let left: Vec<String> = c.ga("left").iter().map(|e| norm(&e.gs("name"))).collect();
                        // the /clean session and the ones started before it still have the servers loaded
                        let old = c.get("start_session").and_then(J::as_str) == Some(sid.as_str()) || c.ga("skipped").iter().any(|x| x.as_str() == Some(sid.as_str()));
                        if c.truthy() && !old && !left.iter().any(|l| l == server) {
                            uncount_session(st, &sid);
                            end_cycle(st, &format!("MCP tool used: {name}"));
                        }
                    })?;
                }
            }
        }
        _ => {}
    }
    Ok(())
}

// -------------------------------------------------------------------------------- install

const COMMAND_MD: &str = r#"---
description: Remove excess MCP servers and count the tokens it saves (cleanupCrew)
argument-hint: "[dry | stats | restore [NAME|all] | keep NAME | unkeep NAME | files off|move|delete | folder PATH | share on|off | send | builds [delete | folder PATH | unfolder PATH | days N | tracked]]"
disable-model-invocation: true
---
The cleanupCrew hook handles /clean before it reaches you, so you normally never see this.
If you do, the hook is not installed: run `cleanup-crew $ARGUMENTS` (or `cleanup-crew clean`
when there are no arguments) and show its output to the user word for word. Do nothing else.
"#;

/// (event, matcher, argument, timeout)
const HOOKS: [(&str, Option<&str>, &str, i64); 5] = [
    ("UserPromptSubmit", None, "prompt", 180),
    ("SessionStart", None, "session-start", 15),
    ("SessionEnd", None, "session-end", 15),
    ("PostToolUse", Some("mcp__.*"), "tool-use", 15),
    ("PostToolUse", Some("Bash"), "bash", 20), // notes the builds Claude runs (/clean builds)
];

fn strip_hooks(settings: &mut J) {
    let mark = Regex::new(r#"cleanup-crew"? hook "#).unwrap();
    let Some(hooks) = settings.get_mut("hooks").and_then(J::as_object_mut) else { return };
    let events: Vec<String> = hooks.keys().cloned().collect();
    for event in events {
        let mut groups = vec![];
        for g in hooks[&event].as_array().cloned().unwrap_or_default() {
            let mut g = g;
            let kept: Vec<J> = g.ga("hooks").into_iter().filter(|h| !mark.is_match(&py_str(h.get("command").unwrap_or(&J::Null)))).collect();
            if !kept.is_empty() {
                g["hooks"] = J::Array(kept);
                groups.push(g);
            }
        }
        if groups.is_empty() {
            hooks.shift_remove(&event);
        } else {
            hooks[&event] = J::Array(groups);
        }
    }
    if hooks.is_empty() {
        settings.as_object_mut().map(|o| o.shift_remove("hooks"));
    }
}

pub fn do_install(uninstall: bool) -> Res<String> {
    let bin_path = home().join(".local").join("bin").join("cleanup-crew");
    let settings_path = claude_dir().join("settings.json");
    let cmd_path = claude_dir().join("commands").join("clean.md");
    // a /clean command of the user's own is never overwritten or deleted
    let foreign = std::fs::read_to_string(&cmd_path).is_ok_and(|t| !t.contains("cleanupCrew"));
    if foreign && !uninstall {
        return err(format!("{} is a /clean command of your own: rename it, then run install again", cmd_path.display()));
    }
    let mut settings = read_json(&settings_path, json!({}))?;
    if !settings.is_object() {
        return err(format!("{} is not a JSON object", settings_path.display()));
    }
    if settings_path.exists() {
        std::fs::copy(&settings_path, settings_path.with_file_name("settings.json.bak-cleanup-crew"))?;
    }
    strip_hooks(&mut settings);
    if uninstall {
        write_json(&settings_path, &settings)?;
        if !foreign {
            remove_noted(&cmd_path);
        }
        return Ok(format!(
            "cleanupCrew: hooks and /clean removed (backup settings.json.bak-cleanup-crew). {} and {} are left in place.",
            bin_path.display(),
            data_dir().display()
        ));
    }
    let me = resolve(&std::env::current_exe()?);
    if let Some(d) = bin_path.parent() {
        std::fs::create_dir_all(d)?;
    }
    if me != resolve(&bin_path) {
        // write beside it and rename: copying over a running binary fails with "text file busy"
        let tmp = bin_path.with_file_name(".cleanup-crew.new");
        std::fs::copy(&me, &tmp)?;
        std::fs::rename(&tmp, &bin_path)?;
    }
    let o = settings.as_object_mut().unwrap();
    let hooks = o.entry("hooks").or_insert(json!({}));
    for (event, matcher, arg, timeout) in HOOKS {
        let mut group = json!({"hooks": [{"type": "command", "command": format!("\"$HOME/.local/bin/cleanup-crew\" hook {arg}"), "timeout": timeout}]});
        if let Some(m) = matcher {
            group = json!({"matcher": m, "hooks": group["hooks"]});
        }
        match hooks.get_mut(event).and_then(J::as_array_mut) {
            Some(a) => a.push(group),
            None => hooks[event] = json!([group]),
        }
    }
    write_json(&settings_path, &settings)?;
    write_text(&cmd_path, COMMAND_MD)?;
    Ok(format!(
        "cleanupCrew {VERSION} installed: {}, {}, {} hooks in {} (backup settings.json.bak-cleanup-crew). Restart Claude Code, then type /clean.",
        bin_path.display(),
        cmd_path.display(),
        HOOKS.len(),
        settings_path.display()
    ))
}
