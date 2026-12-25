//! The /clean command and its small siblings: stats, restore, keep, share, files, folder.

use crate::core::*;
use crate::counting::*;
use crate::mcp::*;
use crate::servers::*;
use serde_json::{json, Value as J};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

pub fn unique_names(names: &[String]) -> String {
    // one name per server: the same name removed from two scopes is still one server to the reader
    let mut seen = BTreeSet::new();
    names.iter().filter(|n| seen.insert(n.as_str())).cloned().collect::<Vec<_>>().join(", ")
}

pub fn status_line(c: &J) -> String {
    let servers: Vec<String> = c.ga("servers").iter().map(py_str).collect();
    let started: String = c.gs("started").chars().take(16).collect::<String>().replace('T', " ");
    format!(
        "Cycle {} (since {started}): {} session(s) without {}, ~{} tokens saved (~{} per session).",
        c.gi("n"),
        c.ga("sessions").len(),
        unique_names(&servers),
        fmt(c.gi("saved")),
        fmt(c.gi("per_session")),
    )
}

/// Measure all servers, at most 8 at a time, in order.
fn measure_all(targets: &[Server]) -> Vec<Cost> {
    let slots: Vec<Mutex<Option<Cost>>> = targets.iter().map(|_| Mutex::new(None)).collect();
    let next = AtomicUsize::new(0);
    std::thread::scope(|sc| {
        for _ in 0..8.min(targets.len()) {
            sc.spawn(|| loop {
                let i = next.fetch_add(1, Ordering::SeqCst);
                if i >= targets.len() {
                    break;
                }
                *slots[i].lock().unwrap() = Some(measure(&targets[i]));
            });
        }
    });
    slots.into_iter().map(|m| m.into_inner().unwrap().unwrap_or_default()).collect()
}

pub fn do_clean(session_id: &str, dry_run: bool) -> Res<String> {
    let cfg = Config::load()?;
    let servers = find_servers()?;
    let targets: Vec<Server> = servers.iter().filter(|s| !cfg.keep.contains(&s.name)).cloned().collect();
    let kept: BTreeSet<&str> = servers.iter().filter(|s| cfg.keep.contains(&s.name)).map(|s| s.name.as_str()).collect();
    let keep_line = format!(
        "{}Anthropic's claude.ai connectors and plugin servers are never touched.",
        if kept.is_empty() { String::new() } else { format!("Kept (keep-list): {}. ", kept.into_iter().collect::<Vec<_>>().join(", ")) }
    );
    if targets.is_empty() {
        let mut out = vec!["cleanupCrew: nothing to clean, no MCP servers of your own are set up.".to_string(), keep_line];
        with_state(|st| {
            if st["cycle"].truthy() {
                out.push(status_line(&st["cycle"]));
            }
        })?;
        return Ok(out.join("\n"));
    }

    let costs = measure_all(&targets);
    let full_total: i64 = costs.iter().map(|c| c.full).sum();
    let basis = tool_search_basis(full_total)?;
    let per = |c: &Cost| if basis == "deferred" { c.names } else { c.full };

    let rows: Vec<String> = targets
        .iter()
        .zip(&costs)
        .map(|(s, c)| {
            let what = if c.measured() {
                format!("{} tools, ~{} tokens (full {})", c.tools, fmt(per(c)), fmt(c.full))
            } else {
                format!("not measured: {}", c.error)
            };
            format!("  {:<7} {:<24} {what}{}", s.scope, s.name, s.project.as_ref().map(|p| format!("  [{p}]")).unwrap_or_default())
        })
        .collect();
    let per_session: i64 = costs.iter().map(per).sum();
    let n_tools: i64 = costs.iter().map(|c| c.tools).sum();
    let basis_text = if basis == "deferred" {
        "tool search is on, so Claude Code loads only the tool names"
    } else {
        "tool search is off, so Claude Code loads the full definitions"
    };
    if dry_run {
        let mut out = vec![format!("cleanupCrew (dry run): /clean would remove {} MCP server(s), {n_tools} tools:", targets.len())];
        out.extend(rows);
        out.push(keep_line);
        out.push(format!("That is ~{} tokens per session ({basis_text}); {} with full definitions.", fmt(per_session), fmt(full_total)));
        return Ok(out.join("\n"));
    }

    let backup = removed_dir().join(stamp());
    // noted before the first removal: if the hook is stopped halfway (its timeout), restore still finds it
    with_state(|st| st["pending_backup"] = json!(s(&backup)))?;
    // (server, cost, why, row)
    let mut removed: Vec<(&Server, &Cost, &String)> = vec![];
    let mut failed: Vec<(&Server, String)> = vec![];
    for (i, (s, c)) in targets.iter().zip(&costs).enumerate() {
        let entry = json!({"name": s.name, "scope": s.scope, "project": s.project, "config": s.config,
                           "tools": c.tools, "full": c.full, "names": c.names, "error": c.error});
        if let Err(e) = write_json(&backup.join(format!("{i:02}-{}-{}.json", s.scope, norm(&s.name))), &entry) {
            // never remove a server whose way back was not written
            failed.push((s, format!("its backup could not be written ({e}): not touched")));
            continue;
        }
        // one server (a broken settings.local.json, say) must not stop /clean halfway: the ones
        // removed before it would be gone without a cycle
        let why = remove(s).unwrap_or_else(|e| e.to_string());
        log(&format!("remove {} {}: {}", s.where_(), s.name, if why.is_empty() { "ok" } else { &why }));
        if why.is_empty() {
            removed.push((s, c, &rows[i]));
        } else {
            failed.push((s, why));
        }
    }
    if removed.is_empty() {
        with_state(drop_pending)?;
        let lines: Vec<String> = failed.iter().map(|(s, why)| format!("  {}: {why}", s.name)).collect();
        return Ok(format!("cleanupCrew: could not remove anything:\n{}", lines.join("\n")));
    }

    let cyc = with_state(|st| {
        drop_pending(st);
        if st["cycle"].truthy() {
            end_cycle(st, "new /clean");
        }
        let n = 1 + st["history"].as_array().into_iter().flatten().map(|h| h.gi("n")).max().unwrap_or(0).max(0);
        let unmeasured: Vec<&str> = removed.iter().filter(|(_, c, _)| !c.measured()).map(|(s, _, _)| s.name.as_str()).collect();
        st["cycle"] = json!({
            "n": n, "started": iso(now()), "start_session": session_id,
            "per_session": removed.iter().map(|(_, c, _)| per(c)).sum::<i64>(),
            "full": removed.iter().map(|(_, c, _)| c.full).sum::<i64>(),
            "basis": basis, "servers": removed.iter().map(|(s, _, _)| s.name.as_str()).collect::<Vec<_>>(),
            "tools": removed.iter().map(|(_, c, _)| c.tools).sum::<i64>(), "backup": s(&backup),
            "unmeasured": unmeasured,
            // never removed, so still loading: seeing them is not MCP coming back
            "left": failed.iter().map(|(s, _)| json!({"name": s.name, "scope": s.scope, "project": s.project})).collect::<Vec<_>>(),
            "sessions": [], "saved": 0, "ended": null, "end_reason": null,
        });
        st["cycle"].clone()
    })?;

    let mut out = vec![format!("cleanupCrew: removed {} MCP server(s), {} tools:", removed.len(), cyc.gi("tools"))];
    out.extend(removed.iter().map(|(_, _, row)| (*row).clone()));
    if !failed.is_empty() {
        out.push("Not removed:".into());
        out.extend(failed.iter().map(|(s, why)| format!("  {}: {why}", s.name)));
    }
    out.push(keep_line);
    out.push(format!(
        "Cycle {} starts at 0: each new session without them saves ~{} tokens ({basis_text}; {} with full definitions).",
        cyc.gi("n"),
        fmt(cyc.gi("per_session")),
        fmt(cyc.gi("full"))
    ));
    let un: Vec<String> = cyc.ga("unmeasured").iter().map(py_str).collect();
    if !un.is_empty() {
        out.push(format!("Counted as 0 because they could not be measured: {}.", unique_names(&un)));
    }
    out.push("This session keeps them until Claude Code restarts. Undo: /clean restore".into());
    Ok(out.join("\n"))
}

pub fn do_stats() -> Res<String> {
    let cfg = Config::load()?;
    let (c, hist, queued, sent, clears) = with_state(|st| {
        (st["cycle"].clone(), st.ga("history"), st.ga("queue").len(), st.gi("sent"), st["clears"].clone())
    })?;
    let running = c.truthy();
    let mut out = vec!["cleanupCrew".to_string()];
    out.push(if running { status_line(&c) } else { "No cycle running: the next /clean starts one.".into() });
    let done_saved: i64 = hist.iter().map(|h| h.gi("saved")).sum();
    let done_sessions: i64 = hist.iter().map(|h| h.gi("sessions")).sum();
    let total = done_saved + if running { c.gi("saved") } else { 0 };
    let sessions = done_sessions + if running { c.ga("sessions").len() as i64 } else { 0 };
    out.push(format!("All cycles: {}, {sessions} session(s), ~{} tokens saved.", hist.len() + running as usize, fmt(total)));
    for h in hist.iter().skip(hist.len().saturating_sub(5)) {
        out.push(format!("  cycle {}: {} session(s), ~{} tokens, ended: {}", h.gi("n"), h.gi("sessions"), fmt(h.gi("saved")), py_str(&h["end_reason"])));
    }
    out.push(format!(
        "/clear: {} time(s), {} tokens of context cleared. Session files on /clear: {}{}",
        clears.gi("count"),
        fmt(clears.gi("tokens")),
        cfg.clear_files,
        if cfg.clear_files == "move" { format!(" (to {}).", cfg.sweep_folder().display()) } else { ".".into() }
    ));
    if let Some(nf) = noname_clear_folder() {
        out.push(format!("noname /clear: counted from its clear folder ({}).", nf.display()));
    } else if noname_known() {
        out.push("noname /clear: not counted (set noname's clear-files to move to count it).".into());
    }
    let keep = if cfg.keep.is_empty() { "(empty)".to_string() } else { cfg.keep.join(", ") };
    out.push(format!(
        "Keep-list: {keep}. Sharing for the badges: {}",
        if cfg.share {
            format!("on, {} ({sent} sent, {queued} queued).", if cfg.every == "day" { "once a day" } else { "every session start" })
        } else {
            "off (/clean share on).".into()
        }
    ));
    Ok(out.join("\n"))
}

/// The backup of a /clean that is done: its cycle has it now.
fn drop_pending(st: &mut J) {
    if let Some(o) = st.as_object_mut() {
        o.remove("pending_backup");
    }
}

pub fn do_restore(which: &str) -> Res<String> {
    let backup = with_state(|st| {
        let mut b = st.get("pending_backup").or_else(|| st["cycle"].get("backup")).and_then(J::as_str).map(String::from);
        if b.is_none() {
            b = st["history"].as_array().and_then(|h| h.last()).and_then(|h| h.get("backup")).and_then(J::as_str).map(String::from);
        }
        b
    })?;
    let backup = backup.filter(|b| is_dir(b));
    let one = !which.is_empty() && which != "all";
    if backup.is_none() && !one {
        return Ok("cleanupCrew: no /clean to undo.".into());
    }
    let mut entries = backup.as_deref().map(|b| backup_entries(Path::new(b))).unwrap_or_default();
    // every backup, newest first: a later /clean that removed other servers hides the older ones
    let mut older: Vec<PathBuf> = std::fs::read_dir(removed_dir()).into_iter().flatten().flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect();
    older.sort();
    older.reverse();
    older.retain(|d| backup.as_deref() != Some(&*d.to_string_lossy()));
    if one {
        entries.retain(|e| e.gs("name") == which);
        if entries.is_empty() {
            entries = older.iter().map(|d| backup_entries(d).into_iter().filter(|e| e.gs("name") == which).collect::<Vec<_>>()).find(|e| !e.is_empty()).unwrap_or_default();
        }
        if entries.is_empty() {
            return Ok(format!("cleanupCrew: {which} was not removed by any /clean."));
        }
    }
    let present: Vec<(String, String, Option<String>)> = find_servers()?.into_iter().map(|s| (s.name, s.scope, s.project)).collect();
    let (mut done, mut failed): (Vec<String>, Vec<(String, String)>) = (vec![], vec![]);
    for e in &entries {
        let key = (e.gs("name"), e.gs("scope"), e.get("project").and_then(J::as_str).map(String::from));
        if present.contains(&key) {
            continue;
        }
        let why = restore_one(e).unwrap_or_else(|ex| ex.to_string()); // the others are still put back
        log(&format!("restore {} {}: {}", key.1, key.0, if why.is_empty() { "ok" } else { &why }));
        if why.is_empty() {
            done.push(key.0);
        } else {
            failed.push((key.0, why));
        }
    }
    if !done.is_empty() {
        with_state(|st| end_cycle(st, &format!("restored {}", done.join(", "))))?;
    }
    let mut out = vec![if done.is_empty() { "cleanupCrew: nothing to restore.".to_string() } else { format!("cleanupCrew: restored {}.", done.join(", ")) }];
    out.extend(failed.iter().map(|(n, why)| format!("  {n}: {why}")));
    if !done.is_empty() {
        out.push("They load again from the next session; the count stopped (the next /clean starts at 0).".into());
    }
    if !one {
        let names: BTreeSet<String> = entries.iter().map(|e| e.gs("name")).collect();
        let present_names: BTreeSet<&str> = present.iter().map(|k| k.0.as_str()).collect();
        let hidden: BTreeSet<String> = older.iter().flat_map(|d| backup_entries(d)).map(|e| e.gs("name")).filter(|n| !names.contains(n) && !present_names.contains(n.as_str())).collect();
        if !hidden.is_empty() {
            out.push(format!("Earlier /clean runs also removed: {} (/clean restore NAME puts one back).", hidden.into_iter().collect::<Vec<_>>().join(", ")));
        }
    }
    Ok(out.join("\n"))
}

/// The server definitions in one /clean backup folder, in the order they were removed.
fn backup_entries(dir: &Path) -> Vec<J> {
    let mut files: Vec<_> = std::fs::read_dir(dir).into_iter().flatten().flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x == "json")).collect();
    files.sort();
    files
        .iter()
        .map(|p| peek_own_json(p))
        .filter(|e| e.get("name").is_some_and(J::is_string) && matches!(e.gs("scope").as_str(), "user" | "local" | "project") && e.get("config").is_some_and(J::is_object))
        .collect()
}

pub fn do_keep(names: &[String], add: bool) -> Res<String> {
    let (mut cfg, _lock) = Config::load_locked()?;
    if add {
        for n in names {
            if !cfg.keep.contains(n) {
                cfg.keep.push(n.clone());
            }
        }
    } else {
        cfg.keep.retain(|k| !names.contains(k));
    }
    if !names.is_empty() {
        cfg.save()?;
    }
    Ok(format!("cleanupCrew keep-list: {}", if cfg.keep.is_empty() { "(empty)".to_string() } else { cfg.keep.join(", ") }))
}

pub fn do_share(arg: &str) -> Res<String> {
    let (mut cfg, _lock) = Config::load_locked()?;
    if arg == "on" || arg == "off" {
        cfg.share = arg == "on";
        cfg.save()?;
    }
    let url = if cfg.url.is_empty() { "(no url set: put the Worker address in config.toml, [usage] url)".to_string() } else { cfg.url.clone() };
    Ok(format!("cleanupCrew sharing: {}, {url}", if cfg.share { "on" } else { "off" }))
}

pub fn do_files(arg: &str) -> Res<String> {
    let (mut cfg, _lock) = Config::load_locked()?;
    if CLEAR_MODES.contains(&arg) {
        cfg.clear_files = arg.to_string();
        cfg.save()?;
    } else if !arg.is_empty() {
        return Ok("cleanupCrew: /clean files off|move|delete".into());
    }
    let where_ = if cfg.clear_files == "move" { format!(" to {}", cfg.sweep_folder().display()) } else { String::new() };
    Ok(format!("cleanupCrew: /clear session files: {}{where_}.", cfg.clear_files))
}

pub fn do_folder(arg: &str) -> Res<String> {
    let (mut cfg, _lock) = Config::load_locked()?;
    if !arg.is_empty() {
        let p = expanduser(arg);
        if !p.is_absolute() {
            return Ok("cleanupCrew: give a full path (or ~/...).".into());
        }
        cfg.clear_folder = s(&p);
        cfg.save()?;
    }
    Ok(format!("cleanupCrew: /clear moves session files to {} (when files = move; now {}).", cfg.sweep_folder().display(), cfg.clear_files))
}

/// `cleanup-crew sweep SESSION_ID [--wait]`
pub fn do_sweep(sid: &str, wait: bool) -> Res<String> {
    let cfg = Config::load()?;
    if wait {
        std::thread::sleep(std::time::Duration::from_secs_f64(SWEEP_DELAY));
    }
    let line = sweep(sid, &cfg.clear_files, &cfg.sweep_folder(), None);
    if !line.is_empty() {
        log(&line);
        return Ok(line);
    }
    Ok(format!("cleanupCrew: session files on /clear are {}: nothing done.", cfg.clear_files))
}

