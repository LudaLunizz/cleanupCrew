//! The cycle (sessions counted without the removed servers), /clear counting, and the sweep of a
//! cleared session's files.

use crate::core::*;
use regex::Regex;
use serde_json::{json, Value as J};
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

pub fn end_cycle(state: &mut J, reason: &str) {
    let c = state["cycle"].clone();
    if !c.truthy() || c.get("ended").is_some_and(J::truthy) {
        return;
    }
    let mut c = c;
    c["ended"] = json!(iso(now()));
    c["end_reason"] = json!(reason);
    let mut summary = serde_json::Map::new();
    for (k, v) in c.as_object().into_iter().flatten() {
        if k != "sessions" && k != "skipped" {
            summary.insert(k.clone(), v.clone());
        }
    }
    let n_sessions = c.ga("sessions").len();
    summary.insert("sessions".into(), json!(n_sessions));
    if let Some(h) = state["history"].as_array_mut() {
        h.push(J::Object(summary));
    }
    state["cycle"] = J::Null;
    log(&format!("cycle {} ended: {reason} ({n_sessions} sessions, {} tokens)", c.gi("n"), c.gi("saved")));
}

/// One ps field per -o, each with an empty header: `-o a=,b=` still prints a header in some ps.
fn ps(pid: u32, fields: &[&str]) -> String {
    let mut cmd = Command::new("ps");
    for f in fields {
        cmd.arg("-o").arg(format!("{f}="));
    }
    let Ok(out) = cmd.arg("-p").arg(pid.to_string()).stderr(Stdio::null()).output() else { return String::new() };
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    text.lines().rfind(|l| !l.trim().is_empty()).map(|l| l.trim().to_string()).unwrap_or_default()
}

/// ps etime: [[dd-]hh:]mm:ss.
pub fn etime_seconds(text: &str) -> Option<i64> {
    let re = Regex::new(r"^(?:(\d+)-)?(?:(\d+):)?(\d+):(\d+)$").unwrap();
    let m = re.captures(text.trim())?;
    // lint-allow(result-to-default): the regex only matches digits so the parse cannot really fail
    let g = |i: usize| m.get(i).map(|x| x.as_str().parse::<i64>().unwrap_or(0)).unwrap_or(0);
    Some(((g(1) * 24 + g(2)) * 60 + g(3)) * 60 + g(4))
}

/// When the Claude Code process that runs this hook started (None if not found).
///
/// A process keeps the MCP servers it started with, also after /clear, so a session only counts
/// when its process started after the /clean.
pub fn claude_started() -> Option<f64> {
    if let Some(v) = env("CLEANUP_CREW_PROCESS_START") {
        return v.trim().parse().ok();
    }
    let claude_args = Regex::new(r"(^|[/ ])claude(\s|$)|claude-code").unwrap();
    let mut pid = std::os::unix::process::parent_id();
    for _ in 0..12 {
        if pid <= 1 {
            return None;
        }
        let line = ps(pid, &["ppid", "etime", "comm"]);
        let (ppid, rest) = line.split_once(char::is_whitespace)?;
        let (etime, comm) = rest.trim_start().split_once(char::is_whitespace)?;
        let comm = comm.trim();
        let ppid: u32 = ppid.parse().ok()?;
        let args = ps(pid, &["args"]);
        let base = Path::new(comm).file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
        if base.contains("claude") || claude_args.is_match(&args) {
            return etime_seconds(etime).map(|secs| now() - secs as f64);
        }
        pid = ppid;
    }
    None
}

/// Queue one record for the badges. Records the server would refuse (older than DAY_BACK days)
/// go at the same time: with sharing off nothing is ever sent, and the queue would grow in
/// state.json without end (every hook reads and writes all of it).
pub fn queue_add(state: &mut J, rec: J) {
    let oldest = days_ago(DAY_BACK - 1);
    let mut q: Vec<J> = state.ga("queue").into_iter().filter(|r| r.gs("day") >= oldest).collect();
    q.push(rec);
    state["queue"] = J::Array(q);
}

fn usage_log(line: &J) {
    let _ = append_line(&data_dir().join("usage.jsonl"), &py_dumps(line));
}

fn without(rec: &J, keys: &[&str]) -> J {
    J::Object(rec.as_object().into_iter().flatten().filter(|(k, _)| !keys.contains(&k.as_str())).map(|(k, v)| (k.clone(), v.clone())).collect())
}

pub fn count_session(state: &mut J, session_id: &str) -> Res<bool> {
    let c = state["cycle"].clone();
    if !c.truthy() || session_id.is_empty() || c.get("start_session").and_then(J::as_str) == Some(session_id) {
        return Ok(false);
    }
    let has = |k: &str| c.ga(k).iter().any(|x| x.as_str() == Some(session_id));
    if has("sessions") || has("skipped") {
        return Ok(false);
    }
    if let Some(started) = claude_started() {
        if started < from_iso(&c.gs("started"))? {
            // this process still has the old servers loaded; remembered, so the ps walk and this
            // line happen once per session, not at every prompt
            let mut skipped = c.ga("skipped");
            skipped.push(json!(session_id));
            let keep = skipped.len().saturating_sub(200);
            state["cycle"]["skipped"] = J::Array(skipped.split_off(keep));
            let short: String = session_id.chars().take(8).collect();
            log(&format!("session {short} not counted: its Claude Code started {}, before the /clean", iso(started)));
            return Ok(false);
        }
    }
    let per = c.gi("per_session");
    if let Some(a) = state["cycle"]["sessions"].as_array_mut() {
        a.push(json!(session_id));
    }
    state["cycle"]["saved"] = json!(c.gi("saved") + per);
    state["seq"] = json!(state.gi("seq") + 1);
    let rec = json!({
        "seq": state.gi("seq"), "sid": session_id, "day": today(), "at": now(), "ended": false,
        "cycle": c.gi("n"), "servers": c.ga("servers").len(), "tools": c.gi("tools"),
        "tokens": per, "full_tokens": c.gi("full"), "basis": c.gs("basis"), "exact": 0,
    });
    queue_add(state, rec.clone());
    usage_log(&without(&rec, &["sid", "at", "ended"]));
    Ok(true)
}

pub fn uncount_session(state: &mut J, session_id: &str) {
    let c = state["cycle"].clone();
    if !c.truthy() || !c.ga("sessions").iter().any(|x| x.as_str() == Some(session_id)) {
        return;
    }
    let per = c.gi("per_session");
    let rest: Vec<J> = c.ga("sessions").into_iter().filter(|x| x.as_str() != Some(session_id)).collect();
    state["cycle"]["sessions"] = J::Array(rest);
    state["cycle"]["saved"] = json!(c.gi("saved") - per);
    // its /clear record stays: the /clear did happen
    let q: Vec<J> = state.ga("queue").into_iter().filter(|r| r.gs("sid") != session_id || r.gs("kind") == "clear").collect();
    state["queue"] = J::Array(q);
    usage_log(&json!({"revoked_session_of_cycle": c.gi("n"), "tokens": -per}));
}

// --------------------------------------------------------------------------------- /clear

/// A session id as Claude Code writes it. Anything else is refused, so an odd id can never point
/// outside the session's own files.
pub fn valid_sid(sid: &str) -> bool {
    sid.chars().count() >= 8 && sid.chars().all(|c| c.is_ascii_hexdigit() || c == '-')
}

fn glob_projects(base: &Path, file: &str) -> Option<PathBuf> {
    // lint-allow(swallowed-error): a missing projects folder means no transcript was found
    for d in fs::read_dir(base.join("projects")).ok()?.flatten() {
        let p = d.path().join(file);
        if p.exists() {
            return Some(p);
        }
    }
    None
}

pub fn transcript_of(sid: &str) -> Option<PathBuf> {
    glob_projects(&claude_dir(), &format!("{sid}.jsonl"))
}

/// Context size after one main-thread turn (None if the line is not one).
fn usage_size(line: &[u8]) -> Option<i64> {
    let d: J = serde_json::from_slice(line).ok()?;
    if d.get("type").and_then(J::as_str) != Some("assistant") || d.get("isSidechain").is_some_and(J::truthy) {
        return None;
    }
    // any shape can turn up in a transcript; one odd line must not stop the hook that reads it
    let u = d.get("message")?.get("usage")?;
    if !u.is_object() {
        return None;
    }
    let mut n = 0i64;
    for k in ["input_tokens", "cache_creation_input_tokens", "cache_read_input_tokens", "output_tokens"] {
        if let Some(v) = u.get(k).and_then(J::as_i64) {
            n = n.saturating_add(v.max(0));
        }
    }
    (n > 0).then_some(n) // a turn without counts (an error message) says nothing
}

/// A /compact with no turn after it: the context is what the compaction left, not the turn before it.
fn compact_size(line: &[u8]) -> Option<i64> {
    if !line.windows(16).any(|w| w == b"compact_boundary") {
        return None;
    }
    let d: J = serde_json::from_slice(line).ok()?;
    if d.get("type").and_then(J::as_str) != Some("system") || d.get("subtype").and_then(J::as_str) != Some("compact_boundary") {
        return None;
    }
    Some(d.get("compactMetadata").and_then(|m| m.get("postTokens")).and_then(J::as_i64).unwrap_or(0).max(0))
}

/// The context a conversation had at its end: input + cache read + cache write + output of its
/// last main-thread turn, as Claude Code logged them. Read from the end of the file, so a long
/// transcript costs no more than a short one. 0 when there was no turn.
pub fn context_size(transcript: &Path) -> i64 {
    let Ok(mut f) = fs::File::open(transcript) else { return 0 };
    let Ok(mut pos) = f.seek(SeekFrom::End(0)) else { return 0 };
    let mut rest: Vec<u8> = vec![];
    while pos > 0 {
        let step = (1u64 << 20).min(pos);
        pos -= step;
        let mut buf = vec![0u8; step as usize];
        if f.seek(SeekFrom::Start(pos)).is_err() || f.read_exact(&mut buf).is_err() {
            return 0;
        }
        buf.extend_from_slice(&rest);
        let lines: Vec<&[u8]> = buf.split(|b| *b == b'\n').collect();
        let (first, tail) = if pos > 0 { (lines[0].to_vec(), &lines[1..]) } else { (vec![], &lines[..]) };
        for line in tail.iter().rev() {
            if line.iter().any(|b| !b.is_ascii_whitespace()) {
                if let Some(n) = usage_size(line).or_else(|| compact_size(line)) {
                    return n;
                }
            }
        }
        rest = first;
    }
    0
}

fn noname_dir() -> PathBuf {
    env("XDG_CONFIG_HOME").map(PathBuf::from).unwrap_or_else(|| home().join(".config")).join("noname")
}

/// The folder noname's /clear moves the session it leaves to, or None when noname is not set to
/// `move` (with `off` or `delete` nothing is left to read, so those clears cannot be counted).
pub fn noname_clear_folder() -> Option<PathBuf> {
    let base = noname_dir();
    // lint-allow(swallowed-error): a missing clear-files file means moving is off
    let mode = fs::read_to_string(base.join("clear-files")).ok()?;
    if mode.trim() != "move" {
        return None;
    }
    // lint-allow(result-to-default): a missing clear-folder file means the default folder
    let f = fs::read_to_string(base.join("clear-folder")).map(|t| t.trim().to_string()).unwrap_or_default();
    let p = if f.is_empty() { base.join("cleared-sessions") } else { PathBuf::from(f) };
    p.is_absolute().then_some(p)
}

pub fn noname_known() -> bool {
    noname_dir().is_dir()
}

const NONAME_DAYS: i64 = 7; // moved folders older than this are not looked at (nor remembered)

/// Count the /clears noname did since the last look: one `<day>_<session id>` folder each in its
/// clear folder (noname stops the old claude with a signal, so SessionEnd never says
/// reason=clear). A folder whose transcript is not fully moved yet (still in ~/.claude) is tried
/// again next time. The first look only remembers what is there: those clears came before.
pub fn scan_noname_clears(state: &mut J) -> usize {
    let Some(folder) = noname_clear_folder() else { return 0 };
    let Ok(names) = fs::read_dir(&folder) else { return 0 }; // drive not mounted, folder not made yet
    let cutoff = days_ago(NONAME_DAYS);
    let re = Regex::new(r"^(\d{4}-\d{2}-\d{2})_([0-9a-fA-F-]{8,})$").unwrap();
    let mut found: Vec<(String, String)> = vec![];
    for n in names.flatten() {
        let n = n.file_name().to_string_lossy().into_owned();
        if let Some(m) = re.captures(&n) {
            if m[1] >= *cutoff && valid_sid(&m[2]) {
                found.push((n.clone(), m[2].to_string()));
            }
        }
    }
    found.sort();
    if state["clears"].get("noname_seen").is_none() {
        state["clears"]["noname_seen"] = json!(found.iter().map(|(n, _)| n.clone()).collect::<Vec<_>>());
        return 0;
    }
    let head = |n: &str| n.chars().take(10).collect::<String>();
    let mut seen: Vec<String> = state["clears"].ga("noname_seen").iter().filter_map(|v| v.as_str().map(String::from)).filter(|n| head(n) >= cutoff).collect();
    let mut added = 0;
    for (n, sid) in found {
        if seen.contains(&n) {
            continue;
        }
        let moved = glob_projects(&folder.join(&n), &format!("{sid}.jsonl"));
        let Some(moved) = moved else { continue };
        if transcript_of(&sid).is_some() {
            continue; // noname is still moving it
        }
        if record_clear(state, &sid, context_size(&moved)) {
            added += 1;
            log(&format!("noname /clear {}: counted from {}", sid.chars().take(8).collect::<String>(), folder.join(&n).display()));
        }
        seen.push(n);
    }
    state["clears"]["noname_seen"] = json!(seen);
    added
}

/// Count one /clear that dropped `size` tokens of context. Once per session.
pub fn record_clear(state: &mut J, sid: &str, size: i64) -> bool {
    if size <= 0 || state["clears"].ga("recent").iter().any(|x| x.as_str() == Some(sid)) {
        return false;
    }
    let size = size.min(CLEAR_TOKENS_MAX);
    let c = state["clears"].clone();
    let mut recent = c.ga("recent");
    recent.push(json!(sid));
    let keep = recent.len().saturating_sub(200);
    state["clears"]["count"] = json!(c.gi("count") + 1);
    state["clears"]["tokens"] = json!(c.gi("tokens") + size);
    state["clears"]["recent"] = J::Array(recent.split_off(keep));
    state["seq"] = json!(state.gi("seq") + 1);
    let rec = json!({"kind": "clear", "seq": state.gi("seq"), "sid": sid, "day": today(), "at": now(), "ended": true, "tokens": size});
    queue_add(state, rec.clone());
    usage_log(&json!({"clear": true, "seq": rec["seq"], "day": rec["day"], "tokens": size}));
    true
}

/// Every file and folder of session `sid` under `base`, relative to `base` (as noname's
/// src/sweep.rs finds them).
pub fn session_files(base: &Path, sid: &str) -> Vec<PathBuf> {
    let mut out = vec![];
    let sorted_dir = |p: PathBuf| -> Vec<fs::DirEntry> {
        // lint-allow(result-to-default): a missing or unreadable folder lists as empty for the sweep
        let mut v: Vec<_> = fs::read_dir(p).map(|d| d.flatten().collect()).unwrap_or_default();
        v.sort_by_key(|e| e.file_name());
        v
    };
    for d in sorted_dir(base.join("projects")) {
        if !d.path().is_dir() {
            continue;
        }
        for n in [format!("{sid}.jsonl"), sid.to_string()] {
            if d.path().join(&n).exists() {
                out.push(Path::new("projects").join(d.file_name()).join(n));
            }
        }
    }
    for d in ["file-history", "session-env", "tasks"] {
        if base.join(d).join(sid).exists() {
            out.push(Path::new(d).join(sid));
        }
    }
    for (d, starts) in [("todos", true), ("debug", true), ("plans", false)] {
        for e in sorted_dir(base.join(d)) {
            let name = e.file_name().to_string_lossy().into_owned();
            if (starts && name.starts_with(sid)) || (!starts && name.contains(sid)) {
                out.push(Path::new(d).join(name));
            }
        }
    }
    out
}

pub fn rm(p: &Path) -> std::io::Result<()> {
    if p.is_dir() && !p.is_symlink() {
        fs::remove_dir_all(p)
    } else {
        fs::remove_file(p)
    }
}

fn copy_tree(src: &Path, dst: &Path) -> std::io::Result<()> {
    let meta = fs::symlink_metadata(src)?;
    if meta.file_type().is_symlink() {
        remove_noted(dst);
        std::os::unix::fs::symlink(fs::read_link(src)?, dst)
    } else if meta.is_dir() {
        fs::create_dir_all(dst)?;
        for e in fs::read_dir(src)? {
            let e = e?;
            copy_tree(&e.path(), &dst.join(e.file_name()))?;
        }
        fs::set_permissions(dst, meta.permissions())
    } else {
        fs::copy(src, dst)?;
        let times = fs::FileTimes::new().set_accessed(meta.accessed()?).set_modified(meta.modified()?);
        fs::OpenOptions::new().write(true).open(dst)?.set_times(times)
    }
}

/// A rename on one drive, else copy and delete (links are not followed).
pub fn mv(src: &Path, dst: &Path) -> std::io::Result<()> {
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)?;
    }
    if fs::rename(src, dst).is_ok() {
        return Ok(());
    }
    copy_tree(src, dst)?;
    rm(src)
}

/// Move or delete the files of session `sid`. Returns one line for the log.
pub fn sweep(sid: &str, mode: &str, folder: &Path, base: Option<&Path>) -> String {
    if (mode != "move" && mode != "delete") || !valid_sid(sid) {
        return String::new();
    }
    let base = base.map(Path::to_path_buf).unwrap_or_else(claude_dir);
    let short: String = sid.chars().take(8).collect();
    let items = session_files(&base, sid);
    if items.is_empty() {
        return format!("/clear {short}: no session files");
    }
    let dest = (mode == "move").then(|| folder.join(format!("{}_{sid}", today())));
    let mut bad = 0;
    for rel in &items {
        let r = match &dest {
            Some(d) => mv(&base.join(rel), &d.join(rel)),
            None => rm(&base.join(rel)),
        };
        if r.is_err() {
            bad += 1;
        }
    }
    let what = match &dest {
        Some(d) => format!("moved {} items of {short} to {}", items.len() - bad, d.display()),
        None => format!("deleted {} items of {short}", items.len() - bad),
    };
    format!("/clear {what}{}", if bad > 0 { format!(", {bad} failed and left in place") } else { String::new() })
}

/// Run this program again with `args`, detached: Claude Code does not wait for it.
pub fn detach(args: &[&str]) {
    // lint-allow(swallowed-error): without a current exe there is nothing to start and the caller carries on
    let Ok(exe) = std::env::current_exe() else { return };
    let mut cmd = Command::new(exe);
    cmd.args(args).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    let _ = cmd.spawn();
}

/// The move can be slow (another drive): a detached child does it, Claude Code goes on.
pub fn sweep_in_background(sid: &str) {
    detach(&["sweep", sid, "--wait"]);
}
