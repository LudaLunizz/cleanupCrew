//! Paths, time, JSON files, the config and the locked state file: what every other part uses.

use chrono::{DateTime, Local, NaiveDate, SecondsFormat, TimeZone};
use serde_json::{json, Value as J};
use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

// Characters per token for tool definitions (JSON with English descriptions) and tool names.
// An estimate: Claude's tokenizer is not public. README "How the count works" explains it.
pub const CHARS_PER_TOKEN: f64 = 3.0;
pub const CONTEXT_TOKENS: f64 = 200_000.0; // for ENABLE_TOOL_SEARCH=auto:N
pub const MEASURE_TIMEOUT: f64 = 30.0; // seconds per server
pub const DAY_RECORDS_MAX: usize = 200; // the Worker keeps at most this many sessions per install per day
pub const DAY_BACK: i64 = 30; // the Worker refuses records of days longer ago than this
pub const SEND_AFTER: f64 = 24.0 * 3600.0; // a record of a session that never ended is sent after a day
pub const SEND_EVERY: f64 = 24.0 * 3600.0; // with [usage] every = "day": the background send runs at most this often
pub const SEND_MODES: [&str; 2] = ["day", "change"];
pub const PROTOCOL: &str = "2025-06-18";
pub const CLEAR_TOKENS_MAX: i64 = 2_000_000; // the Worker refuses a /clear record above this
pub const CLEAR_MODES: [&str; 3] = ["off", "move", "delete"];
pub const SWEEP_DELAY: f64 = 2.0; // seconds the background sweep waits, so Claude Code has let go of the files

// ---------------------------------------------------------------------------------- errors

/// Any failure with a message to show. Hooks log it; /clean prints it.
#[derive(Debug)]
pub struct Error(pub String);
pub type Res<T> = Result<T, Error>;

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        Error(e.to_string())
    }
}
impl From<serde_json::Error> for Error {
    fn from(e: serde_json::Error) -> Self {
        Error(e.to_string())
    }
}
impl From<String> for Error {
    fn from(e: String) -> Self {
        Error(e)
    }
}
impl From<&str> for Error {
    fn from(e: &str) -> Self {
        Error(e.to_string())
    }
}

pub fn err<T>(msg: impl Into<String>) -> Res<T> {
    Err(Error(msg.into()))
}

// ------------------------------------------------------------------------------ JSON helpers

/// Reading fields of a loose JSON value the way the state file needs: a missing or odd field is
/// 0, "" or empty, never a panic.
pub trait JX {
    fn gs(&self, k: &str) -> String;
    fn gi(&self, k: &str) -> i64;
    fn gf(&self, k: &str) -> f64;
    fn ga(&self, k: &str) -> Vec<J>;
    fn truthy(&self) -> bool;
}

impl JX for J {
    fn gs(&self, k: &str) -> String {
        match self.get(k) {
            Some(J::String(s)) => s.clone(),
            _ => String::new(),
        }
    }
    fn gi(&self, k: &str) -> i64 {
        match self.get(k) {
            Some(J::Number(n)) => n.as_i64().unwrap_or_else(|| n.as_f64().unwrap_or(0.0) as i64),
            _ => 0,
        }
    }
    fn gf(&self, k: &str) -> f64 {
        self.get(k).and_then(J::as_f64).unwrap_or(0.0)
    }
    fn ga(&self, k: &str) -> Vec<J> {
        match self.get(k) {
            Some(J::Array(a)) => a.clone(),
            _ => vec![],
        }
    }
    /// Python truthiness: null, false, 0, "", [] and {} are all false.
    fn truthy(&self) -> bool {
        match self {
            J::Null => false,
            J::Bool(b) => *b,
            J::Number(n) => n.as_f64().map(|f| f != 0.0).unwrap_or(true),
            J::String(s) => !s.is_empty(),
            J::Array(a) => !a.is_empty(),
            J::Object(o) => !o.is_empty(),
        }
    }
}

/// str() of a loose JSON value, as Python prints it.
pub fn py_str(v: &J) -> String {
    match v {
        J::String(s) => s.clone(),
        J::Null => "None".into(),
        J::Bool(true) => "True".into(),
        J::Bool(false) => "False".into(),
        other => other.to_string(),
    }
}

// ---------------------------------------------------------------------------------- paths

pub fn env(k: &str) -> Option<String> {
    std::env::var(k).ok().filter(|v| !v.is_empty())
}

pub fn home() -> PathBuf {
    env("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/"))
}

pub fn claude_dir() -> PathBuf {
    env("CLAUDE_CONFIG_DIR").map(PathBuf::from).unwrap_or_else(|| home().join(".claude"))
}

pub fn claude_json() -> PathBuf {
    match env("CLAUDE_CONFIG_DIR") {
        Some(d) => PathBuf::from(d).join(".claude.json"),
        None => home().join(".claude.json"),
    }
}

pub fn config_dir() -> PathBuf {
    env("XDG_CONFIG_HOME").map(PathBuf::from).unwrap_or_else(|| home().join(".config")).join("cleanup-crew")
}

pub fn data_dir() -> PathBuf {
    env("XDG_DATA_HOME").map(PathBuf::from).unwrap_or_else(|| home().join(".local").join("share")).join("cleanup-crew")
}

pub fn claude_bin() -> Option<String> {
    env("CLEANUP_CREW_CLAUDE").or_else(|| which("claude"))
}

pub fn which(name: &str) -> Option<String> {
    use std::os::unix::fs::PermissionsExt;
    for dir in std::env::split_paths(&std::env::var_os("PATH")?) {
        let p = dir.join(name);
        // lint-allow(result-to-default): an unreadable candidate simply is not the executable we look for
        if fs::metadata(&p).map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0).unwrap_or(false) {
            return Some(p.to_string_lossy().into_owned());
        }
    }
    None
}

/// The folder of a path as a string for messages and JSON.
pub fn s(p: &Path) -> String {
    p.to_string_lossy().into_owned()
}

/// os.path.normpath: collapse `//`, `.` and `x/..` without touching the disk.
pub fn normpath(p: &str) -> String {
    if p.is_empty() {
        return ".".into();
    }
    let abs = p.starts_with('/');
    let mut out: Vec<&str> = vec![];
    for part in p.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                if out.last().is_some_and(|l| *l != "..") {
                    out.pop();
                } else if !abs {
                    out.push("..");
                }
            }
            x => out.push(x),
        }
    }
    let j = out.join("/");
    match (abs, j.is_empty()) {
        (true, _) => format!("/{j}"),
        (false, true) => ".".into(),
        (false, false) => j,
    }
}

/// Path.resolve(): the real path when it exists, else the path made absolute and normalised.
pub fn resolve(p: &Path) -> PathBuf {
    // lint-allow(result-to-default): a missing path falls back to the normalised absolute path by design
    fs::canonicalize(p).unwrap_or_else(|_| {
        let abs = if p.is_absolute() { p.to_path_buf() } else { std::env::current_dir().unwrap_or_default().join(p) };
        PathBuf::from(normpath(&s(&abs)))
    })
}

/// os.path.join + normpath, with a leading ~ expanded.
pub fn abs_in(p: &str, cwd: &str) -> String {
    normpath(&Path::new(cwd).join(expanduser(p)).to_string_lossy())
}

pub fn expanduser(p: &str) -> PathBuf {
    if p == "~" {
        home()
    } else if let Some(rest) = p.strip_prefix("~/") {
        home().join(rest)
    } else {
        PathBuf::from(p)
    }
}

pub fn is_dir(p: impl AsRef<Path>) -> bool {
    p.as_ref().is_dir()
}

// ----------------------------------------------------------------------------------- time

pub fn now() -> f64 {
    if let Some(v) = env("CLEANUP_CREW_NOW") {
        if let Ok(f) = v.trim().parse::<f64>() {
            return f;
        }
    }
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

pub fn local_dt(t: f64) -> DateTime<Local> {
    let secs = t.floor();
    let nanos = ((t - secs) * 1e9) as u32;
    Local.timestamp_opt(secs as i64, nanos.min(999_999_999)).single().unwrap_or_else(Local::now)
}

pub fn iso(t: f64) -> String {
    local_dt(t).to_rfc3339_opts(SecondsFormat::Secs, false)
}

pub fn from_iso(text: &str) -> Res<f64> {
    match DateTime::parse_from_rfc3339(text) {
        Ok(d) => Ok(d.timestamp() as f64 + d.timestamp_subsec_nanos() as f64 / 1e9),
        Err(e) => err(format!("bad time {text:?}: {e}")),
    }
}

pub fn day_of(t: f64) -> NaiveDate {
    local_dt(t).date_naive()
}

pub fn today() -> String {
    day_of(now()).format("%Y-%m-%d").to_string()
}

/// The day `n` days before today, as YYYY-MM-DD.
pub fn days_ago(n: i64) -> String {
    (day_of(now()) - chrono::Duration::days(n)).format("%Y-%m-%d").to_string()
}

pub fn stamp() -> String {
    local_dt(now()).format("%Y%m%d-%H%M%S").to_string()
}

// ------------------------------------------------------------------------------ JSON files

pub enum ReadErr {
    Decode,
    Io(io::Error),
}

/// Ok(None) when the file is not there.
pub fn read_json_raw(path: &Path) -> Result<Option<J>, ReadErr> {
    match fs::read(path) {
        Ok(b) => match String::from_utf8(b) {
            Ok(t) => serde_json::from_str(&t).map(Some).map_err(|_| ReadErr::Decode),
            Err(_) => Err(ReadErr::Decode),
        },
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(ReadErr::Io(e)),
    }
}

/// A JSON file that may be missing (the default then) but must be valid when it is there.
pub fn read_json(path: &Path, default: J) -> Res<J> {
    match read_json_raw(path) {
        Ok(Some(v)) => Ok(v),
        Ok(None) => Ok(default),
        Err(ReadErr::Decode) => err(format!("{} is not valid JSON", path.display())),
        Err(ReadErr::Io(e)) => Err(e.into()),
    }
}

/// One of cleanupCrew's own files (state.json, builds.json). When it cannot be read as an
/// object (a full disk cut it short, a hand edit went wrong), it is set aside next to itself and
/// a new one is started: otherwise every hook after it would fail on it, for good.
pub fn read_own_json(path: &Path) -> Res<J> {
    match read_json_raw(path) {
        Ok(None) => return Ok(json!({})),
        Ok(Some(v)) if v.is_object() => return Ok(v),
        Ok(Some(_)) | Err(ReadErr::Decode) => {}
        Err(ReadErr::Io(e)) => return Err(e.into()),
    }
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let aside_name = format!("{name}.broken-{}", stamp());
    if let Err(e) = fs::rename(path, path.with_file_name(&aside_name)) {
        log(&format!("could not set {name} aside: {e}"));
    }
    log(&format!("{name} could not be read: set aside as {aside_name}, started again"));
    Ok(json!({}))
}

/// Read one of cleanupCrew's own files without the lock: {} when it is not there or broken
/// (the next locked write sets a broken one aside).
pub fn peek_own_json(path: &Path) -> J {
    match read_json_raw(path) {
        Ok(Some(v)) if v.is_object() => v,
        _ => json!({}),
    }
}

/// A symlink (a dotfiles manager's ~/.claude/settings.json, say) stays a symlink: its target is
/// replaced, not the link.
fn real(path: &Path) -> PathBuf {
    if path.is_symlink() {
        resolve(path)
    } else {
        path.to_path_buf()
    }
}

/// Write atomically: a crash never leaves half a file.
pub fn write_text(path: &Path, text: &str) -> Res<()> {
    let path = real(path);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    // a file keeps its own mode; a new one is the user's only (the backups can hold API keys)
    // lint-allow(result-to-default): a file that cannot be read gets the strictest mode, 0600
    let mode = fs::metadata(&path).map_or(0o600, |m| m.permissions().mode() & 0o7777);
    // a new name only (O_EXCL): a link planted at the temp name is never followed
    let (tmp, mut f) = (0u32..)
        .map(|n| {
            let tmp = path.with_file_name(format!(".{name}.{}.{n}.tmp", std::process::id()));
            (fs::OpenOptions::new().write(true).create_new(true).mode(mode).open(&tmp), tmp)
        })
        .find_map(|(r, tmp)| match r {
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => None,
            r => Some(r.map(|f| (tmp, f))),
        })
        .expect("an endless range finds a free name")?;
    f.write_all(text.as_bytes())?;
    fs::set_permissions(&tmp, fs::Permissions::from_mode(mode))?;
    // on disk before the rename: a crash must not leave an empty backup of a removed server
    f.sync_all()?;
    fs::rename(&tmp, &path)?;
    Ok(())
}

pub fn write_json(path: &Path, data: &J) -> Res<()> {
    write_text(path, &(serde_json::to_string_pretty(data)? + "\n"))
}

/// json.dumps(v) as Python writes it (", " and ": " between items, non-ASCII as \\uXXXX): the
/// usage.jsonl lines and the hook answers keep the look they always had.
pub fn py_dumps(v: &J) -> String {
    struct Py;
    impl serde_json::ser::Formatter for Py {
        fn begin_array_value<W: ?Sized + Write>(&mut self, w: &mut W, first: bool) -> io::Result<()> {
            if first { Ok(()) } else { w.write_all(b", ") }
        }
        fn begin_object_key<W: ?Sized + Write>(&mut self, w: &mut W, first: bool) -> io::Result<()> {
            if first { Ok(()) } else { w.write_all(b", ") }
        }
        fn begin_object_value<W: ?Sized + Write>(&mut self, w: &mut W) -> io::Result<()> {
            w.write_all(b": ")
        }
        fn write_string_fragment<W: ?Sized + Write>(&mut self, w: &mut W, fragment: &str) -> io::Result<()> {
            for c in fragment.chars() {
                if c.is_ascii() {
                    w.write_all(&[c as u8])?;
                } else {
                    let mut b = [0u16; 2];
                    for u in c.encode_utf16(&mut b) {
                        write!(w, "\\u{u:04x}")?;
                    }
                }
            }
            Ok(())
        }
    }
    let mut out = Vec::new();
    let mut ser = serde_json::Serializer::with_formatter(&mut out, Py);
    serde::Serialize::serialize(v, &mut ser).ok();
    String::from_utf8(out).unwrap_or_default()
}

pub fn append_line(path: &Path, line: &str) -> Res<()> {
    let mut f = fs::OpenOptions::new().create(true).append(true).open(path)?;
    f.write_all(format!("{line}\n").as_bytes())?;
    Ok(())
}

/// Remove a file; a missing one is fine, any other failure goes to the log.
pub fn remove_noted(path: &Path) {
    if let Err(e) = fs::remove_file(path) {
        if e.kind() != std::io::ErrorKind::NotFound {
            log(&format!("could not remove {}: {e}", path.display()));
        }
    }
}

pub fn log(line: &str) {
    let d = data_dir();
    if fs::create_dir_all(&d).is_ok() {
        let _ = append_line(&d.join("log.txt"), &format!("{} {line}", iso(now())));
    }
}

// --------------------------------------------------------------------------------- config

#[derive(Debug, Clone)]
pub struct Config {
    pub keep: Vec<String>,
    pub share: bool,
    pub url: String,
    pub every: String,       // day | change: how often the background send runs
    pub clear_files: String, // off | move | delete
    pub clear_folder: String, // empty: <data dir>/cleared-sessions
    pub build_folders: Vec<String>,
    pub build_days: i64,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            keep: vec![],
            share: false,
            url: String::new(),
            every: "day".into(),
            clear_files: "off".into(),
            clear_folder: String::new(),
            build_folders: vec![],
            build_days: 14,
        }
    }
}

/// str() of a TOML value, as Python would print it.
fn toml_str(v: &toml::Value) -> String {
    match v {
        toml::Value::String(s) => s.clone(),
        toml::Value::Boolean(true) => "True".into(),
        toml::Value::Boolean(false) => "False".into(),
        toml::Value::Integer(i) => i.to_string(),
        toml::Value::Float(f) => f.to_string(),
        other => other.to_string(),
    }
}

fn q(text: &str) -> String {
    // a TOML basic string is a JSON string
    serde_json::to_string(text).unwrap_or_else(|_| "\"\"".into())
}

impl Config {
    pub fn path() -> PathBuf {
        config_dir().join("config.toml")
    }

    pub fn load() -> Res<Config> {
        let path = Self::path();
        let text = match fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Config::default()),
            Err(e) => return Err(e.into()),
        };
        // never fall back to defaults: an empty keep-list would remove the servers it keeps
        // lint-allow(flattened-error): the parse error is only shown to the user as text
        let raw: toml::Table = text.parse().map_err(|e| Error(format!("{} is not valid TOML: {e}", path.display())))?;
        Self::from_table(&raw, &path)
    }

    fn from_table(raw: &toml::Table, path: &Path) -> Res<Config> {
        let keep = match raw.get("keep") {
            None => vec![],
            Some(toml::Value::Array(a)) => a.iter().map(toml_str).collect(),
            // `keep = "github"` would be read letter by letter: a keep-list that keeps nothing
            Some(_) => {
                return err(format!("{}: keep must be a list of names, like keep = [\"github\"]", path.display()))
            }
        };
        let table = |k: &str| match raw.get(k) {
            Some(toml::Value::Table(t)) => t.clone(),
            _ => toml::Table::new(),
        };
        let (usage, clear, builds) = (table("usage"), table("clear"), table("builds"));
        let get_s = |t: &toml::Table, k: &str, d: &str| t.get(k).map(toml_str).unwrap_or_else(|| d.to_string());
        let every = get_s(&usage, "every", "day");
        let files = get_s(&clear, "files", "off");
        let days = match builds.get("days") {
            Some(toml::Value::Integer(d)) if (1..=3650).contains(d) => *d,
            _ => 14,
        };
        Ok(Config {
            keep,
            // only a real true: share = "false" is a string
            share: matches!(usage.get("share"), Some(toml::Value::Boolean(true))),
            url: get_s(&usage, "url", ""),
            every: if SEND_MODES.contains(&every.as_str()) { every } else { "day".into() },
            clear_files: if CLEAR_MODES.contains(&files.as_str()) { files } else { "off".into() },
            clear_folder: get_s(&clear, "folder", ""),
            build_folders: match builds.get("folders") {
                Some(toml::Value::Array(a)) => a.iter().map(toml_str).collect(),
                _ => vec![],
            },
            build_days: days,
        })
    }

    pub fn sweep_folder(&self) -> PathBuf {
        if self.clear_folder.is_empty() {
            data_dir().join("cleared-sessions")
        } else {
            expanduser(&self.clear_folder)
        }
    }

    /// Load for a change that is saved afterwards: two sessions changing it at once would lose one change.
    pub fn load_locked() -> Res<(Config, Lock)> {
        let lock = Lock::take(".config-lock")?;
        Ok((Config::load()?, lock))
    }

    pub fn save(&self) -> Res<()> {
        let list = |v: &[String]| v.iter().map(|x| q(x)).collect::<Vec<_>>().join(", ");
        let text = format!(
            "# cleanup-crew settings. /clean never removes the MCP servers named here.\n\
             keep = [{}]\n\n\
             [usage]\n\
             # Opt-in: send anonymous counts (no names, no paths) for the public badge.\n\
             share = {}\n\
             url = {}\n\
             # How often the counts go out: day (at most once a day) or change (at every session start).\n\
             every = {}\n\n\
             [clear]\n\
             # What /clear does with the files of the session it leaves: off, move or delete.\n\
             files = {}\n\
             # Where `move` puts them (empty: ~/.local/share/cleanup-crew/cleared-sessions).\n\
             folder = {}\n\n\
             [builds]\n\
             # Folders searched for leftover build files (besides the builds the hook notes).\n\
             folders = [{}]\n\
             # Build files not built or read for this many days are left over.\n\
             days = {}\n",
            list(&self.keep),
            if self.share { "true" } else { "false" },
            q(&self.url),
            q(&self.every),
            q(&self.clear_files),
            q(&self.clear_folder),
            list(&self.build_folders),
            self.build_days,
        );
        write_text(&Self::path(), &text)
    }
}

// ---------------------------------------------------------------------------------- state

/// An exclusive lock on one of the lock files: hooks of sessions running side by side write the
/// state too. Released when dropped.
pub struct Lock {
    _file: fs::File,
}

impl Lock {
    pub fn take(name: &str) -> Res<Lock> {
        let d = data_dir();
        fs::create_dir_all(&d)?;
        let f = fs::OpenOptions::new().create(true).write(true).truncate(true).open(d.join(name))?;
        f.lock()?;
        Ok(Lock { _file: f })
    }

    /// The lock, or None at once when another process holds it.
    pub fn try_take(name: &str) -> Res<Option<Lock>> {
        let d = data_dir();
        fs::create_dir_all(&d)?;
        let f = fs::OpenOptions::new().create(true).write(true).truncate(true).open(d.join(name))?;
        match f.try_lock() {
            Ok(()) => Ok(Some(Lock { _file: f })),
            Err(fs::TryLockError::WouldBlock) => Ok(None),
            Err(fs::TryLockError::Error(e)) => Err(e.into()),
        }
    }
}

/// Run `f` on the state file, locked; the state is written back afterwards.
pub fn with_state<T>(f: impl FnOnce(&mut J) -> T) -> Res<T> {
    let _lock = Lock::take(".lock")?;
    let path = data_dir().join("state.json");
    let mut state = read_own_json(&path)?;
    let o = state.as_object_mut().expect("read_own_json returns an object");
    o.entry("version").or_insert(json!(1));
    o.entry("cycle").or_insert(J::Null);
    o.entry("history").or_insert(json!([]));
    o.entry("queue").or_insert(json!([]));
    if !o.contains_key("seq") {
        // seq starts again at 0: under the old install id the Worker already has those (id, seq), and drops them
        remove_noted(&data_dir().join("usage-id"));
        o.insert("seq".into(), json!(0));
    }
    o.entry("sent").or_insert(json!(0));
    o.entry("clears").or_insert(json!({"count": 0, "tokens": 0, "recent": []}));
    let out = f(&mut state);
    write_json(&path, &state)?;
    Ok(out)
}

/// Python's round(): halves go to the even number.
pub fn round_i(x: f64) -> i64 {
    x.round_ties_even() as i64
}

/// A token count for the reports: 950, 1.2k, 12k, 2.5M. A value that rounds up to the next
/// unit moves to it (999,600 is 1.0M, not 1000k; 9,990 is 10k, not 10.0k).
pub fn fmt(n: i64) -> String {
    if n < 1000 {
        return n.to_string();
    }
    if n < 999_500 {
        let k = n as f64 / 1000.0;
        return if (k * 10.0).round_ties_even() / 10.0 < 10.0 { format!("{k:.1}k") } else { format!("{}k", round_i(k)) };
    }
    format!("{:.1}M", n as f64 / 1_000_000.0)
}
