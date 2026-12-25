//! Leftover build files. A PostToolUse hook on Bash notes every build Claude runs (cargo, npm,
//! pnpm, yarn, bun, gradle, zig, cmake): the project folder and where its build files went. On
//! top of that every folder the user picked (`/clean builds folder PATH`) is searched for build
//! folders, so builds made outside Claude are found too. `/clean builds` only LISTS what is left
//! over; `/clean builds delete` deletes that list, after checking each entry again.

use crate::core::*;
use crate::counting::rm;
use regex::Regex;
use serde_json::{json, Value as J};
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const INCR_DAYS: f64 = 2.0; // cargo incremental/ entries unused this long
const OLD_COPY_DAYS: f64 = 3.0; // older copies of the same crate in a cargo target folder, unused this long
const GONE_SECS: f64 = 24.0 * 3600.0; // a folder whose project is gone is left over once unused this long
const ACTIVE_SECS: f64 = 600.0; // anything written in the last 10 minutes is a build in progress
const PLAN_TTL: f64 = 3600.0; // `/clean builds delete` only deletes a list shown in the last hour
const TRACK_MAX: usize = 500; // projects kept in builds.json (the oldest go first)
const SCAN_DEPTH: usize = 5; // how deep a picked folder is searched for build folders
const RESOLVE_EVERY: f64 = 24.0 * 3600.0; // cargo metadata is asked again for a project at most once a day
const LIST_MAX: usize = 40; // lines in the /clean builds list (the total always counts everything)
const NO_DESCEND: [&str; 13] = [".git", ".hg", ".svn", "rustup", ".rustup", ".cargo", "cargo-registry", "cargo-git", "registry", "toolchains", "jdk", "sdk", "Android"];
const WRAPPERS: [&str; 10] = ["time", "nice", "nohup", "env", "command", "exec", "sudo", "rtk", "ionice", "chrt"];
const CARGO_BUILDS: [&str; 16] = ["build", "b", "test", "t", "run", "r", "check", "c", "clippy", "bench", "doc", "rustc", "nextest", "llvm-cov", "tarpaulin", "miri"];
const JS_BUILDS: [&str; 11] = ["install", "i", "ci", "add", "run", "build", "test", "exec", "x", "dlx", "rebuild"];
const TOOLS: [&str; 8] = ["cargo", "npm", "pnpm", "yarn", "bun", "gradle", "zig", "cmake"];

/// A size: kB, MB or GB, moving up a unit when the value rounds up to 1024 of the one below.
pub fn gib(n: i64) -> String {
    let n = n.max(0) as f64;
    if n >= (1u64 << 30) as f64 - (1u64 << 19) as f64 {
        format!("{:.1} GB", n / (1u64 << 30) as f64)
    } else if n >= (1u64 << 20) as f64 - (1u64 << 9) as f64 {
        format!("{:.0} MB", n / (1u64 << 20) as f64)
    } else {
        format!("{:.0} kB", n / 1024.0)
    }
}

/// The wrapper options that take the next word as their value.
fn wrapper_value_opts(wrapper: &str) -> &'static [&'static str] {
    match wrapper {
        "timeout" => &["-s", "--signal", "-k", "--kill-after"],
        "sudo" => &["-u", "--user", "-g", "--group", "-C", "--close-from", "-D", "--chdir", "-h", "--host"],
        "nice" => &["-n", "--adjustment"],
        "ionice" => &["-c", "--class", "-n", "--classdata", "-p", "--pid"],
        "env" => &["-u", "--unset"],
        _ => &[],
    }
}

/// Options before the subcommand that take the next word as their value (`cargo --color always
/// build`, `npm --prefix app install`, `pnpm -C app install`): that word is not the subcommand.
fn value_opts(tool: &str) -> &'static [&'static str] {
    match tool {
        "cargo" => &["--color", "--config", "-Z"],
        "npm" | "pnpm" | "yarn" | "bun" => &["--prefix", "--dir", "-C", "--cwd", "--workspace", "-w", "--filter", "-F"],
        _ => &[],
    }
}

/// shlex.split(s, comments=True) of Python: quotes, backslashes, `#` comments. None when a quote
/// is left open.
pub fn shlex_split(text: &str) -> Option<Vec<String>> {
    let mut words: Vec<String> = vec![];
    let mut cur = String::new();
    let mut in_word = false;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            c if c.is_whitespace() => {
                if in_word {
                    words.push(std::mem::take(&mut cur));
                    in_word = false;
                }
            }
            '#' => {
                // a comment runs to the end of the line
                for n in chars.by_ref() {
                    if n == '\n' {
                        break;
                    }
                }
                if in_word {
                    words.push(std::mem::take(&mut cur));
                    in_word = false;
                }
            }
            '\'' => {
                in_word = true;
                loop {
                    match chars.next() {
                        Some('\'') => break,
                        Some(x) => cur.push(x),
                        None => return None,
                    }
                }
            }
            '"' => {
                in_word = true;
                loop {
                    match chars.next() {
                        Some('"') => break,
                        Some('\\') => match chars.next() {
                            Some(x @ ('"' | '\\')) => cur.push(x),
                            Some(x) => {
                                cur.push('\\');
                                cur.push(x);
                            }
                            None => return None,
                        },
                        Some(x) => cur.push(x),
                        None => return None,
                    }
                }
            }
            '\\' => {
                in_word = true;
                cur.push(chars.next()?);
            }
            x => {
                in_word = true;
                cur.push(x);
            }
        }
    }
    if in_word {
        words.push(cur);
    }
    Some(words)
}

/// A cd argument as the shell sees it: $HOME and ${HOME} expanded; None when another variable is
/// left, because then the folder is not known.
fn cd_target(p: &str) -> Option<String> {
    let re = Regex::new(r"\$(?:\{HOME\}|HOME([^A-Za-z0-9_]|$))").unwrap();
    let h = s(&home());
    let p = re.replace_all(p, |m: &regex::Captures| format!("{h}{}", m.get(1).map(|x| x.as_str()).unwrap_or(""))).into_owned();
    if p.contains('$') || p.contains('`') {
        None
    } else {
        Some(p)
    }
}

/// The first word that is not an option or the value of one (`+nightly` too).
fn subcommand(tool: &str, args: &[String]) -> String {
    let skip = value_opts(tool);
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if skip.contains(&a.as_str()) {
            i += 2;
        } else if a.starts_with('-') || a.starts_with('+') {
            i += 1;
        } else {
            return a.clone();
        }
    }
    String::new()
}

#[derive(Debug, Clone)]
pub struct Build {
    pub tool: String,
    pub cwd: String,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
}

/// The builds in one Bash command. `cd X && cargo build` is followed; anything that does not
/// parse is skipped (a missed build only means a later folder scan finds it).
pub fn build_commands(command: &str, cwd: &str) -> Vec<Build> {
    let mut out = vec![];
    let word = Regex::new(r"(?:^|[\s/;&|(])(cargo|npm|pnpm|yarn|bun|gradlew?|zig|cmake)(?:\s|$)").unwrap();
    if !word.is_match(command) {
        return out;
    }
    let split = Regex::new(r"&&|\|\||[;|\n]").unwrap();
    let assign = Regex::new(r"^[A-Za-z_][A-Za-z0-9_]*=").unwrap();
    let duration = Regex::new(r"^\d+(?:\.\d+)?[smhd]?$").unwrap();
    let mut cwd = cwd.to_string();
    for seg in split.split(command) {
        let Some(mut words) = shlex_split(seg) else { continue };
        let mut env = vec![];
        let mut wrapper = String::new();
        while let Some(w0) = words.first() {
            let is_wrapper = WRAPPERS.contains(&w0.as_str()) || w0 == "timeout";
            if !(assign.is_match(w0) || is_wrapper || w0.starts_with('-') || w0 == "bypass" || duration.is_match(w0)) {
                break;
            }
            let w = words.remove(0);
            if is_wrapper {
                wrapper = w;
            } else if wrapper_value_opts(&wrapper).contains(&w.as_str()) && !words.is_empty() {
                words.remove(0); // `timeout -s KILL`, `sudo -u bob`: the value is not the command
            } else if w.contains('=') && !w.starts_with('-') {
                let (k, v) = w.split_once('=').unwrap();
                env.push((k.to_string(), v.to_string()));
            }
        }
        if words.is_empty() {
            continue;
        }
        if words[0] == "cd" || words[0] == "pushd" {
            if words.len() > 1 && words[1] != "-" {
                match cd_target(&words[1]) {
                    Some(t) => cwd = abs_in(&t, &cwd),
                    None => break, // where the rest runs is not known: note nothing from here on
                }
            }
            continue;
        }
        let mut tool = Path::new(&words[0]).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let args: Vec<String> = words[1..].to_vec();
        if tool == "gradlew" {
            tool = "gradle".into();
        }
        if !TOOLS.contains(&tool.as_str()) {
            continue;
        }
        let sub = subcommand(&tool, &args);
        let skip = match tool.as_str() {
            "cargo" => !CARGO_BUILDS.contains(&sub.as_str()),
            "npm" | "pnpm" | "bun" => !JS_BUILDS.contains(&sub.as_str()),
            "yarn" => !sub.is_empty() && !JS_BUILDS.contains(&sub.as_str()),
            "zig" => sub != "build",
            "cmake" => !args.iter().any(|a| a.starts_with("-B") || a.starts_with("--build")),
            _ => false,
        };
        if !skip {
            out.push(Build { tool, cwd: cwd.clone(), args, env });
        }
    }
    out
}

/// The value of --name VALUE, --name=VALUE or -XVALUE (for one-letter names).
pub fn opt(args: &[String], names: &[&str]) -> Option<String> {
    for (i, a) in args.iter().enumerate() {
        for n in names {
            if a == n && i + 1 < args.len() {
                return Some(args[i + 1].clone());
            }
            if n.starts_with("--") && a.starts_with(&format!("{n}=")) {
                return Some(a[n.len() + 1..].to_string());
            }
            if n.len() == 2 && a.starts_with(n) && a.len() > 2 {
                return Some(a[2..].to_string());
            }
        }
    }
    None
}

/// (workspace root, [target folder, build folder]) from cargo metadata, so a global build-dir
/// (cargo's [build] build-dir) is followed too.
fn cargo_dirs(project: &str, b: &Build) -> (String, Vec<String>) {
    let mut cmd = Command::new("cargo");
    cmd.args(["metadata", "--format-version", "1", "--no-deps", "--offline"]);
    if let Some(mp) = opt(&b.args, &["--manifest-path"]) {
        cmd.args(["--manifest-path", &abs_in(&mp, &b.cwd)]);
    }
    for (k, v) in &b.env {
        cmd.env(k, v);
    }
    let mut target_env = b.env.iter().find(|(k, _)| k == "CARGO_TARGET_DIR").map(|(_, v)| v.clone()).or_else(|| env("CARGO_TARGET_DIR")).map(|v| abs_in(&v, &b.cwd));
    if let Some(td) = opt(&b.args, &["--target-dir"]) {
        let t = abs_in(&td, &b.cwd);
        cmd.env("CARGO_TARGET_DIR", &t);
        target_env = Some(t);
    }
    cmd.current_dir(project).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
    let meta: J = (|| {
        let mut child = cmd.spawn().ok()?;
        let mut out = child.stdout.take()?;
        let reader = std::thread::spawn(move || {
            let mut b = Vec::new();
            let _ = std::io::Read::read_to_end(&mut out, &mut b);
            b
        });
        let end = Instant::now() + Duration::from_secs(8);
        let status = loop {
            match child.try_wait().ok()? {
                Some(st) => break st,
                None if Instant::now() < end => std::thread::sleep(Duration::from_millis(10)),
                None => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
            }
        };
        let bytes = reader.join().ok()?;
        if status.success() { serde_json::from_slice(&bytes).ok() } else { None }
    })()
    .unwrap_or_else(|| json!({}));
    let root = meta.get("workspace_root").filter(|v| v.truthy()).map(py_str).unwrap_or_else(|| project.to_string());
    let mut dirs: Vec<String> = ["target_directory", "build_directory"].iter().filter_map(|k| meta.get(*k).filter(|v| v.truthy()).map(py_str)).collect();
    // a $VAR the hook cannot expand: where cargo wrote is not known, so nothing is noted
    if dirs.is_empty() && !target_env.as_ref().is_some_and(|t| t.contains('$')) {
        dirs = vec![target_env.unwrap_or_else(|| format!("{root}/target"))];
    }
    dirs.sort();
    dirs.dedup();
    (root, dirs)
}

/// (project folder, the folders this build writes to).
pub fn build_outputs(b: &Build) -> (String, Vec<String>) {
    let (tool, args, cwd) = (b.tool.as_str(), &b.args, b.cwd.as_str());
    let join = |p: &str, n: &str| format!("{}/{n}", p.trim_end_matches('/'));
    match tool {
        "cargo" => cargo_dirs(cwd, b),
        "npm" | "pnpm" | "yarn" | "bun" => {
            let p = abs_in(&opt(args, &["--prefix", "--dir", "-C", "--cwd"]).unwrap_or_else(|| cwd.to_string()), cwd);
            let nm = join(&p, "node_modules");
            (p, vec![nm])
        }
        "gradle" => {
            let p = abs_in(&opt(args, &["-p", "--project-dir"]).unwrap_or_else(|| cwd.to_string()), cwd);
            let mut outs = vec![join(&p, "build"), join(&p, ".gradle")];
            if let Ok(rd) = fs::read_dir(&p) {
                // subprojects: <sub>/build next to <sub>/build.gradle(.kts)
                for sub in rd.flatten() {
                    let sp = sub.path();
                    if sp.is_dir() && ["build.gradle", "build.gradle.kts"].iter().any(|f| sp.join(f).exists()) {
                        outs.push(join(&s(&sp), "build"));
                    }
                }
            }
            (p, outs)
        }
        "zig" => {
            let mut p = abs_in(&opt(args, &["--build-file"]).unwrap_or_else(|| cwd.to_string()), cwd);
            if Path::new(&p).is_file() {
                p = Path::new(&p).parent().map(s).unwrap_or(p);
            }
            let outs = [".zig-cache", "zig-cache", "zig-out"].iter().map(|n| join(&p, n)).collect();
            (p, outs)
        }
        _ => {
            // cmake -B DIR (configure) or --build DIR
            let bdir = opt(args, &["-B", "--build"]);
            let src = abs_in(&opt(args, &["-S"]).unwrap_or_else(|| cwd.to_string()), cwd);
            (src, bdir.map(|d| vec![abs_in(&d, cwd)]).unwrap_or_default())
        }
    }
}

/// Run `f` on builds.json, locked; written back afterwards.
fn with_builds<T>(f: impl FnOnce(&mut J) -> T) -> Res<T> {
    let _lock = Lock::take(".builds-lock")?;
    let path = data_dir().join("builds.json");
    let mut data = read_own_json(&path)?;
    let o = data.as_object_mut().expect("object");
    o.entry("version").or_insert(json!(1));
    o.entry("projects").or_insert(json!({}));
    o.entry("deleted").or_insert(json!({"count": 0, "bytes": 0}));
    let out = f(&mut data);
    write_json(&path, &data)?;
    Ok(out)
}

/// Note the builds in one Bash command. Returns how many were noted.
pub fn track_builds(command: &str, cwd: &str) -> Res<usize> {
    let found = build_commands(command, cwd);
    if found.is_empty() {
        return Ok(0);
    }
    let t = now();
    // resolved before the lock: cargo metadata can take seconds, and other sessions' hooks wait on it
    let seen = peek_own_json(&data_dir().join("builds.json"));
    let resolved: Vec<(Option<String>, String, Vec<String>)> = found
        .iter()
        .map(|b| {
            // cargo metadata takes a moment: ask it once a day per project, unless the command
            // points cargo somewhere else (--target-dir, --manifest-path, CARGO_TARGET_DIR=)
            let mut known: Option<String> = None;
            if b.tool == "cargo" && opt(&b.args, &["--target-dir", "--manifest-path"]).is_none() && !b.env.iter().any(|(k, _)| k == "CARGO_TARGET_DIR") {
                known = seen["projects"].as_object().into_iter().flatten().find(|(k, v)| {
                    v.gs("tool") == "cargo" && t - v.gf("resolved") < RESOLVE_EVERY && (b.cwd == **k || b.cwd.starts_with(&format!("{k}/")))
                }).map(|(k, _)| k.clone());
            }
            let (project, outs) = match &known {
                Some(k) => (k.clone(), seen["projects"][k].ga("outputs").iter().map(py_str).collect()),
                None => build_outputs(b),
            };
            (known, project, outs)
        })
        .collect();
    with_builds(|data| {
        for (b, (known, project, outs)) in found.iter().zip(resolved) {
            // a folder that is not there is a misread command (the hook's cwd is already where a
            // `cd` went, so a relative cd is applied twice): noted, it would look "gone" at once
            if !Path::new(&project).is_dir() {
                continue;
            }
            let projects = data["projects"].as_object_mut().unwrap();
            let e = projects.entry(project).or_insert_with(|| json!({"tool": b.tool, "first": t, "builds": 0, "outputs": []}));
            e["last"] = json!(t);
            e["builds"] = json!(e.gi("builds") + 1);
            let mut all: Vec<String> = e.ga("outputs").iter().map(py_str).chain(outs).collect();
            all.sort();
            all.dedup();
            e["outputs"] = json!(all);
            if b.tool == "cargo" && known.is_none() {
                e["resolved"] = json!(t);
            }
        }
        let projects = data["projects"].as_object_mut().unwrap();
        if projects.len() > TRACK_MAX {
            let mut keys: Vec<(f64, String)> = projects.iter().map(|(k, v)| (v.gf("last"), k.clone())).collect();
            keys.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
            for (_, k) in keys.into_iter().take(projects.len() - TRACK_MAX) {
                projects.shift_remove(&k);
            }
        }
    })?;
    Ok(found.len())
}

fn ftime(m: &fs::Metadata) -> f64 {
    let mt = m.mtime() as f64 + m.mtime_nsec() as f64 / 1e9;
    let at = m.atime() as f64 + m.atime_nsec() as f64 / 1e9;
    mt.max(at)
}

/// os.walk, top down: `visit(dir, dirs, files)` may remove names from `dirs` to prune. Symlinks
/// to folders are listed in `dirs` but not entered.
/// Names stay OsString: a lossy name that is not UTF-8 would point at another path.
type Visit<'a> = dyn FnMut(&Path, &mut Vec<OsString>, &[OsString]) + 'a;

pub fn walk(top: &Path, visit: &mut Visit) {
    // lint-allow(swallowed-error): an unreadable folder is skipped like a missing one so the walk goes on
    let Ok(rd) = fs::read_dir(top) else { return };
    let (mut dirs, mut files) = (vec![], vec![]);
    for e in rd.flatten() {
        let name = e.file_name();
        if e.path().is_dir() {
            dirs.push(name);
        } else {
            files.push(name);
        }
    }
    visit(top, &mut dirs, &files);
    for d in dirs {
        let p = top.join(&d);
        if !p.is_symlink() {
            walk(&p, visit);
        }
    }
}

/// (newest file use, total size) under p. Folder times are left out: listing a folder or deleting
/// in it bumps them. Use = the later of mtime and atime (relatime moves atime once a day).
pub fn walk_stats(p: &Path) -> (f64, i64) {
    let Ok(st) = fs::symlink_metadata(p) else { return (0.0, 0) };
    if !p.is_dir() || p.is_symlink() {
        return (ftime(&st), st.len() as i64);
    }
    let (mut best, mut total) = (0.0f64, 0i64);
    let mut seen: HashSet<(u64, u64)> = HashSet::new();
    walk(p, &mut |dir, _, files| {
        for n in files {
            // lint-allow(swallowed-error): a file that vanished or is unreadable adds no size to the total
            let Ok(m) = fs::symlink_metadata(dir.join(n)) else { continue };
            // cargo hard-links each binary (target/debug/app is deps/app-<hash>): one file on
            // disk, freed once
            if m.nlink() > 1 && !seen.insert((m.dev(), m.ino())) {
                best = best.max(ftime(&m));
                continue;
            }
            total += m.len() as i64;
            best = best.max(ftime(&m));
        }
    });
    (if best > 0.0 { best } else { st.mtime() as f64 }, total)
}

/// A running cargo holds the .cargo-lock in this folder.
fn lock_held(dir: &Path) -> bool {
    let Ok(f) = fs::OpenOptions::new().append(true).open(dir.join(".cargo-lock")) else { return false };
    match f.try_lock() {
        Ok(()) => {
            let _ = f.unlock();
            false
        }
        Err(fs::TryLockError::WouldBlock) => true,
        Err(_) => false,
    }
}

/// True while a cargo build holds a .cargo-lock somewhere in p.
pub fn cargo_busy(p: &Path) -> bool {
    let mut busy = false;
    walk(p, &mut |dir, dirs, files| {
        if busy {
            dirs.clear();
            return;
        }
        if files.iter().any(|f| f == ".cargo-lock") && lock_held(dir) {
            busy = true;
        }
        // locks sit in profile folders (debug/, <triple>/release/), never deep
        let depth = dir.strip_prefix(p).map(|r| r.components().count()).unwrap_or(0);
        if depth >= 3 {
            dirs.clear();
        } else {
            dirs.retain(|d| !in_list(d, &["deps", "build", ".fingerprint", "incremental"]));
        }
    });
    busy
}

/// What kind of build folder p is, or None. Only these are ever deleted.
pub fn build_kind(p: &Path) -> Option<&'static str> {
    let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let parent_has = |files: &[&str]| p.parent().is_some_and(|d| files.iter().any(|f| d.join(f).exists()));
    if p.join(".rustc_info.json").exists() || (p.join("CACHEDIR.TAG").exists() && ["debug", "release"].iter().any(|d| p.join(d).is_dir())) {
        return Some("cargo");
    }
    if name == "node_modules" {
        return Some("node");
    }
    if name == ".zig-cache" || name == "zig-cache" {
        return Some("zig");
    }
    if name == "zig-out" && parent_has(&["build.zig", "build.zig.zon"]) {
        return Some("zig");
    }
    if name == "build" && parent_has(&["build.gradle", "build.gradle.kts"]) {
        return Some("gradle");
    }
    if name == ".gradle" && parent_has(&["settings.gradle", "settings.gradle.kts", "build.gradle", "build.gradle.kts"]) {
        return Some("gradle");
    }
    // an in-source build (`cmake .`) puts CMakeCache.txt next to CMakeLists.txt: that folder is
    // the source, not a build folder
    if p.join("CMakeCache.txt").exists() && !p.join("CMakeLists.txt").exists() {
        return Some("cmake");
    }
    None
}

/// Folders that are never deleted, whatever a record says.
pub fn unsafe_target(p: &Path) -> bool {
    let r = resolve(p);
    let h = resolve(&home());
    r.parent().is_none() || r == h || h.starts_with(&r) || r == resolve(&claude_dir()) || r.components().count() < 3 || p.is_symlink() || r.join(".git").exists() // a repo is never a build folder
}

fn in_list(name: &OsString, list: &[&str]) -> bool {
    name.to_str().is_some_and(|n| list.contains(&n))
}

/// Build folders under a picked folder (the picked folder itself is never one of them).
fn scan_folder(base: &Path) -> Vec<PathBuf> {
    let mut found = vec![];
    walk(base, &mut |here, dirs, _| {
        let depth = here.strip_prefix(base).map(|r| r.components().count()).unwrap_or(0);
        dirs.sort();
        let mut keep = vec![];
        for d in dirs.iter() {
            let p = here.join(d);
            if p.is_symlink() {
                continue;
            }
            if build_kind(&p).is_some() {
                found.push(p);
            } else if p.join("CACHEDIR.TAG").exists() || in_list(d, &NO_DESCEND) {
                continue; // a tool's own cache (cargo registry, Gradle caches, toolchains): not ours
            } else if depth + 1 < SCAN_DEPTH {
                keep.push(d.clone());
            }
        }
        *dirs = keep;
    });
    found
}

/// cargo profile folders (debug/, release/, <triple>/debug/ ...): the parents of .fingerprint.
fn profiles(target: &Path) -> Vec<PathBuf> {
    let mut out = vec![];
    walk(target, &mut |dir, dirs, _| {
        let rel = dir.strip_prefix(target).map(|r| r.components().count()).unwrap_or(0);
        if dirs.iter().any(|d| d == ".fingerprint") {
            out.push(dir.to_path_buf());
        }
        dirs.retain(|d| rel < 3 && !in_list(d, &["deps", "build", ".fingerprint", "incremental"]));
    });
    out
}

fn item(path: &Path, size: i64, used: f64, why: &str) -> J {
    json!({"path": s(path), "size": size, "used": used, "why": why})
}

/// Inside a cargo folder that stays: unused incremental/ entries and older copies of a crate.
pub fn cargo_inside(target: &Path, t: f64) -> Vec<J> {
    let unit = Regex::new(r"^(.+)-([0-9a-f]{16})$").unwrap();
    let mut items = vec![];
    for prof in profiles(target) {
        if let Ok(rd) = fs::read_dir(prof.join("incremental")) {
            for e in rd.flatten() {
                let (used, size) = walk_stats(&e.path());
                if t - used > INCR_DAYS * 86400.0 {
                    items.push(item(&e.path(), size, used, &format!("cargo incremental, unused {}+ days", INCR_DAYS as i64)));
                }
            }
        }
        let mut groups: Vec<(String, Vec<(f64, String)>)> = vec![];
        if let Ok(rd) = fs::read_dir(prof.join(".fingerprint")) {
            for e in rd.flatten() {
                let n = e.file_name().to_string_lossy().into_owned();
                if let Some(m) = unit.captures(&n) {
                    let used = walk_stats(&e.path()).0;
                    match groups.iter_mut().find(|(g, _)| *g == m[1]) {
                        Some((_, v)) => v.push((used, m[2].to_string())),
                        None => groups.push((m[1].to_string(), vec![(used, m[2].to_string())])),
                    }
                }
            }
        }
        for (name, mut units) in groups {
            if units.len() < 2 {
                continue;
            }
            units.sort_by(|a, b| b.partial_cmp(a).unwrap_or(std::cmp::Ordering::Equal));
            let krate = name.replace('-', "_");
            let newest = units[0].0;
            for (used, h) in units.iter().skip(1) {
                // the newest copy always stays; one build makes several units of a crate (lib, build
                // script, its run), so a copy is old only when it is this much older than the newest
                if newest - used <= OLD_COPY_DAYS * 86400.0 {
                    continue;
                }
                for sub in ["deps", "build", ".fingerprint"] {
                    // lint-allow(swallowed-error): an unreadable cache folder is skipped like a missing one
                    let Ok(rd) = fs::read_dir(prof.join(sub)) else { continue };
                    for f in rd.flatten() {
                        let fname = f.file_name().to_string_lossy().into_owned();
                        if fname.contains(h.as_str()) && (fname.starts_with(&name) || fname.starts_with(&krate) || fname.starts_with(&format!("lib{krate}"))) {
                            let (u, size) = walk_stats(&f.path());
                            items.push(item(&f.path(), size, u.max(*used), &format!("older copy of crate {name}")));
                        }
                    }
                }
            }
        }
    }
    items
}

/// (leftover build files, notes). Every entry: path, size, used, why.
pub fn find_leftovers(cfg: &Config) -> (Vec<J>, Vec<String>) {
    let t = now();
    let days = cfg.build_days as f64;
    let mut notes = vec![];
    let projects = peek_own_json(&data_dir().join("builds.json")).get("projects").cloned().unwrap_or(json!({}));
    // build folder -> the tracked projects that build into it (one shared CARGO_TARGET_DIR serves
    // many projects)
    let mut owner: HashMap<String, Vec<String>> = HashMap::new();
    let mut candidates: Vec<String> = vec![];
    for (proj, e) in projects.as_object().into_iter().flatten() {
        for o in e.ga("outputs") {
            let o = normpath(&py_str(&o));
            owner.entry(o.clone()).or_default().push(proj.clone());
            if !candidates.contains(&o) {
                candidates.push(o);
            }
        }
    }
    let mut inside: Vec<PathBuf> = vec![];
    for f in &cfg.build_folders {
        let base = Path::new(f);
        if !base.is_dir() {
            notes.push(format!("picked folder not there (drive not mounted?): {f}"));
            continue;
        }
        if build_kind(base) == Some("cargo") {
            inside.push(base.to_path_buf()); // the picked folder itself is never deleted, only trimmed
            continue;
        }
        for p in scan_folder(base) {
            let c = normpath(&s(&p));
            if !candidates.contains(&c) {
                candidates.push(c);
            }
        }
    }
    let picked: Vec<String> = cfg.build_folders.iter().map(|f| normpath(f)).collect();
    let mut items: Vec<J> = vec![];
    for c in &candidates {
        let p = Path::new(c);
        // relative: it would point wherever this runs; a picked folder is only ever trimmed
        if !p.is_absolute() || picked.contains(c) || !p.is_dir() || unsafe_target(p) {
            continue;
        }
        let Some(kind) = build_kind(p) else { continue }; // a recorded folder that no longer looks like a build folder: leave it
        let owners = owner.get(c).cloned().unwrap_or_default();
        if kind == "cargo" && cargo_busy(p) {
            notes.push(format!("building right now, skipped: {c}"));
            continue;
        }
        let (used, size) = walk_stats(p);
        if t - used < ACTIVE_SECS {
            notes.push(format!("written in the last {} minutes, skipped: {c}", ACTIVE_SECS as i64 / 60));
            continue;
        }
        // left over only when every project that builds into it is gone, and it was not used for a
        // day (a project built from a terminal is not noted). An empty parent may be an unmounted drive.
        let parent_there = |o: &Path| o.parent().is_some_and(|d| fs::read_dir(d).is_ok_and(|mut e| e.next().is_some()));
        let gone = t - used > GONE_SECS && !owners.is_empty() && owners.iter().all(|o| !Path::new(o).exists() && parent_there(Path::new(o)));
        let why = if gone {
            format!("its project folder is gone ({})", owners.join(", "))
        } else if t - used > days * 86400.0 {
            format!("{kind} build files, unused {} days", ((t - used) / 86400.0).floor() as i64)
        } else {
            if kind == "cargo" {
                items.extend(cargo_inside(p, t));
            }
            continue;
        };
        items.push(item(p, size, used, &why));
    }
    for base in inside {
        if cargo_busy(&base) {
            notes.push(format!("building right now, skipped: {}", base.display()));
        } else {
            items.extend(cargo_inside(&base, t));
        }
    }
    items.sort_by_key(|i| std::cmp::Reverse(i.gi("size")));
    (items, notes)
}

fn plan_path() -> PathBuf {
    data_dir().join("builds-plan.json")
}

fn do_builds_list(session_id: &str) -> Res<String> {
    let cfg = Config::load()?;
    let (items, notes) = find_leftovers(&cfg);
    let total: i64 = items.iter().map(|i| i.gi("size")).sum();
    write_json(&plan_path(), &json!({"made": now(), "session": session_id, "items": items}))?;
    let tracked = peek_own_json(&data_dir().join("builds.json")).get("projects").is_some_and(J::truthy);
    if cfg.build_folders.is_empty() && !tracked {
        return Ok("cleanupCrew builds: no builds noted yet and no folder picked. Pick the folder your build files are in: /clean builds folder PATH".into());
    }
    let mut lines = vec![];
    if items.is_empty() {
        lines.push(format!("cleanupCrew builds: nothing left over (rule: unused {}+ days, or the project folder is gone).", cfg.build_days));
    } else {
        lines.push(format!("cleanupCrew builds: {} leftover(s), {} would be freed:", items.len(), gib(total)));
        for i in items.iter().take(LIST_MAX) {
            lines.push(format!("  {:>8}  {}  ({})", gib(i.gi("size")), i.gs("path"), i.gs("why")));
        }
        if items.len() > LIST_MAX {
            let rest = &items[LIST_MAX..];
            lines.push(format!("  ... and {} more ({})", rest.len(), gib(rest.iter().map(|i| i.gi("size")).sum())));
        }
        lines.push(format!(
            "Nothing is deleted yet. To delete this list: /clean builds delete (within {} minutes). Build files are rebuilt by the next build.",
            PLAN_TTL as i64 / 60
        ));
    }
    lines.extend(notes.iter().take(10).map(|n| format!("note: {n}")));
    Ok(lines.join("\n"))
}

fn do_builds_delete(session_id: &str) -> Res<String> {
    let plan = read_json(&plan_path(), json!({}))?;
    if !plan.truthy() || now() - plan.gf("made") > PLAN_TTL {
        return Ok("cleanupCrew builds: no list from the last hour. Run /clean builds first, check it, then delete.".into());
    }
    // one plan file for all sessions: delete only the list this session showed
    if plan.gs("session") != session_id {
        return Ok("cleanupCrew builds: the last list was made in another session. Run /clean builds here first, check it, then delete.".into());
    }
    let (mut freed, mut done, mut skipped) = (0i64, 0i64, vec![]);
    for i in plan.ga("items") {
        let p = PathBuf::from(i.gs("path"));
        if !p.exists() {
            continue;
        }
        if !p.is_absolute() || unsafe_target(&p) {
            skipped.push(format!("{} (not a folder cleanupCrew deletes)", p.display()));
            continue;
        }
        // the lock sits in the profile folder: also above incremental/, deps/ and build/ entries
        if (p.is_dir() && cargo_busy(&p)) || p.ancestors().skip(1).take(3).any(lock_held) {
            skipped.push(format!("{} (building right now)", p.display()));
            continue;
        }
        let (used, size) = walk_stats(&p);
        if used > i.gf("used") + 1.0 {
            skipped.push(format!("{} (used since the list was made)", p.display()));
            continue;
        }
        if let Err(e) = rm(&p) {
            log(&format!("could not delete {}: {e}", p.display()));
        }
        if !p.exists() {
            freed += size;
            done += 1;
            log(&format!("builds: deleted {} {} ({})", gib(size), p.display(), i.gs("why")));
        } else {
            skipped.push(format!("{} (could not delete all of it)", p.display()));
        }
    }
    remove_noted(&plan_path());
    with_builds(|data| {
        data["deleted"]["count"] = json!(data["deleted"].gi("count") + done);
        data["deleted"]["bytes"] = json!(data["deleted"].gi("bytes") + freed);
    })?;
    let mut out = vec![format!("cleanupCrew builds: deleted {done}, freed {}.", gib(freed))];
    out.extend(skipped.iter().take(10).map(|x| format!("skipped: {x}")));
    if skipped.len() > 10 {
        out.push(format!("... and {} more skipped", skipped.len() - 10));
    }
    Ok(out.join("\n"))
}

fn do_builds_folder(arg: &str, add: bool) -> Res<String> {
    let (mut cfg, _lock) = Config::load_locked()?;
    if arg.is_empty() {
        if cfg.build_folders.is_empty() {
            return Ok("cleanupCrew builds: no folder picked. Add one: /clean builds folder PATH".into());
        }
        let list: Vec<String> = cfg.build_folders.iter().map(|f| format!("  {f}")).collect();
        return Ok(format!("cleanupCrew builds: picked folders:\n{}", list.join("\n")));
    }
    let p = expanduser(arg);
    if !p.is_absolute() {
        return Ok("cleanupCrew builds: give the full path (starting with / or ~).".into());
    }
    let p = PathBuf::from(normpath(&s(&p)));
    let ps = s(&p);
    if !add {
        if !cfg.build_folders.contains(&ps) {
            return Ok(format!("cleanupCrew builds: {ps} was not picked."));
        }
        cfg.build_folders.retain(|f| *f != ps);
        cfg.save()?;
        return Ok(format!("cleanupCrew builds: {ps} taken off. Its build files are no longer searched."));
    }
    if !p.is_dir() {
        return Ok(format!("cleanupCrew builds: {ps} is not a folder."));
    }
    if p.parent().is_none() || p == home() || home().starts_with(&p) {
        return Ok("cleanupCrew builds: pick the folder your build files are in, not / or your home folder.".into());
    }
    if !cfg.build_folders.contains(&ps) {
        cfg.build_folders.push(ps.clone());
        cfg.save()?;
    }
    Ok(format!("cleanupCrew builds: {ps} picked. /clean builds lists what is left over in it (nothing is deleted without /clean builds delete)."))
}

fn do_builds_days(arg: &str) -> Res<String> {
    let (mut cfg, _lock) = Config::load_locked()?;
    if arg.is_empty() {
        return Ok(format!("cleanupCrew builds: build files count as left over after {} unused days.", cfg.build_days));
    }
    match arg.parse::<i64>() {
        Ok(n) if arg.chars().all(|c| c.is_ascii_digit()) && (1..=3650).contains(&n) => {
            cfg.build_days = n;
            cfg.save()?;
            Ok(format!("cleanupCrew builds: build files count as left over after {} unused days.", cfg.build_days))
        }
        _ => Ok("cleanupCrew builds: give a number of days (1 to 3650).".into()),
    }
}

fn do_builds_tracked() -> Res<String> {
    let data = peek_own_json(&data_dir().join("builds.json"));
    let projects: Vec<(String, J)> = data.get("projects").and_then(J::as_object).map(|o| o.iter().map(|(k, v)| (k.clone(), v.clone())).collect()).unwrap_or_default();
    if projects.is_empty() {
        return Ok("cleanupCrew builds: no builds noted yet (the hook notes every build Claude runs).".into());
    }
    let mut lines = vec![format!("cleanupCrew builds: {} project(s) noted:", projects.len())];
    let mut sorted = projects.clone();
    sorted.sort_by(|a, b| b.1.gf("last").partial_cmp(&a.1.gf("last")).unwrap_or(std::cmp::Ordering::Equal));
    for (proj, e) in sorted.iter().take(LIST_MAX) {
        let mark = if Path::new(proj).exists() { "" } else { "  [folder gone]" };
        let when: String = iso(e.gf("last")).chars().take(16).collect();
        lines.push(format!("  {}  {proj}  last {when}, {} build(s){mark}", e.gs("tool"), e.gi("builds")));
        for o in e.ga("outputs") {
            lines.push(format!("      -> {}", py_str(&o)));
        }
    }
    let d = data.get("deleted").cloned().unwrap_or(json!({}));
    if d.gi("count") > 0 {
        lines.push(format!("Deleted so far: {} leftover(s), {}.", d.gi("count"), gib(d.gi("bytes"))));
    }
    Ok(lines.join("\n"))
}

pub fn do_builds(rest: &[String], session_id: &str) -> Res<String> {
    let sub = rest.first().map(String::as_str).unwrap_or("");
    let arg = rest.iter().skip(1).cloned().collect::<Vec<_>>().join(" ");
    match sub {
        "" | "list" | "dry" => do_builds_list(session_id),
        "delete" => do_builds_delete(session_id),
        "folder" => do_builds_folder(&arg, /* add = */ true),
        "unfolder" | "forget" => do_builds_folder(&arg, /* add = */ false),
        "days" => do_builds_days(&arg),
        "tracked" | "noted" => do_builds_tracked(),
        _ => Ok("cleanupCrew builds commands: /clean builds (list leftovers), /clean builds delete, /clean builds folder [PATH], /clean builds unfolder PATH, /clean builds days [N], /clean builds tracked".into()),
    }
}
