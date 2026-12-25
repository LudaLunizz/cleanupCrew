//! Asking a server for its tools (stdio, streamable HTTP, the older HTTP+SSE) and counting what
//! they would load into every session.

use crate::core::*;
use crate::servers::*;
use serde_json::{json, Value as J};
use std::collections::HashSet;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::process::CommandExt;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

pub struct McpError(pub String);
type M<T> = Result<T, McpError>;

fn merr<T>(m: impl Into<String>) -> M<T> {
    Err(McpError(m.into()))
}

fn rpc(i: i64, method: &str, params: Option<J>) -> J {
    let mut m = json!({"jsonrpc": "2.0", "id": i, "method": method});
    if let Some(p) = params {
        m["params"] = p;
    }
    m
}

fn left(deadline: Instant) -> M<Duration> {
    let now = Instant::now();
    if now >= deadline {
        return merr("no answer in time");
    }
    Ok(deadline - now)
}

/// Ask one server for its tools. The transports carry the messages.
pub trait Session {
    fn request(&mut self, msg: &J, deadline: Instant) -> M<J>;
    fn notify(&mut self, msg: &J) -> M<()>;
    fn close(&mut self) {}

    fn tools(&mut self, deadline: Instant) -> M<(Vec<J>, String)> {
        let init_params = json!({
            "protocolVersion": PROTOCOL,
            "capabilities": {},
            "clientInfo": {"name": "cleanup-crew", "version": VERSION},
        });
        let r = self.request(&rpc(1, "initialize", Some(init_params)), deadline)?;
        let init = answer(r, "initialize")?;
        let instructions = match init.get("result").and_then(|r| r.get("instructions")) {
            Some(v) if v.truthy() => py_str(v),
            _ => String::new(),
        };
        self.notify(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))?;
        let mut tools: Vec<J> = vec![];
        let mut cursor: Option<String> = None;
        let mut seen: HashSet<String> = HashSet::new();
        for i in 2..102 {
            // at most 100 pages
            let params = match &cursor {
                Some(c) => json!({"cursor": c}),
                None => json!({}),
            };
            let reply = answer(self.request(&rpc(i, "tools/list", Some(params)), deadline)?, "tools/list")?;
            let result = reply.get("result").cloned().unwrap_or(J::Null);
            let page = match result.get("tools") {
                Some(J::Array(a)) => a.clone(),
                _ => vec![],
            };
            if !page.iter().all(J::is_object) {
                return merr("tools/list: odd tool entries");
            }
            tools.extend(page);
            let next = match result.get("nextCursor") {
                Some(v) if v.truthy() => Some(py_str(v)),
                _ => None,
            };
            // a server that hands out the same cursor again would send the same page up to 100
            // times, and each copy would be counted
            match next {
                Some(c) if !seen.contains(&c) => {
                    seen.insert(c.clone());
                    cursor = Some(c);
                }
                _ => break,
            }
        }
        Ok((tools, instructions))
    }
}

/// The reply when it is a normal JSON-RPC answer; an error for an error or an odd shape (a server
/// that answers with a string or a list must not stop /clean for the others).
fn answer(reply: J, what: &str) -> M<J> {
    if !reply.is_object() {
        return merr(format!("{what}: odd answer"));
    }
    if let Some(e) = reply.get("error").filter(|e| !e.is_null()) {
        let text = match e {
            J::Object(o) => o.get("message").map(py_str).unwrap_or_else(|| e.to_string()),
            other => py_str(other),
        };
        return merr(format!("{what}: {text}"));
    }
    match reply.get("result") {
        Some(r) if r.truthy() && !r.is_object() => merr(format!("{what}: odd answer")),
        _ => Ok(reply),
    }
}

fn same_id(reply: &J, id: &J) -> bool {
    reply.is_object() && reply.get("id") == Some(id)
}

// ------------------------------------------------------------------------------------ stdio

pub struct StdioSession {
    child: Child,
    stdin: Option<ChildStdin>,
    lines: Receiver<Option<Vec<u8>>>,
}

impl StdioSession {
    pub fn new(cfg: &J, cwd: Option<&str>) -> M<StdioSession> {
        let command = match cfg.get("command").map(expand) {
            Some(J::String(c)) => c,
            Some(_) => return merr("odd config or answer (TypeError)"),
            None => return merr("odd config or answer (KeyError)"),
        };
        let args: Vec<String> = match cfg.get("args").filter(|a| a.truthy()).map(expand) {
            Some(J::Array(a)) => a.iter().map(py_str).collect(),
            Some(_) => return merr("odd config or answer (TypeError)"),
            None => vec![],
        };
        let wd = match cwd {
            Some(c) if is_dir(c) => c.to_string(),
            _ => s(&home()),
        };
        let mut cmd = Command::new(&command);
        cmd.args(&args).current_dir(wd).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null());
        if let Some(J::Object(env)) = cfg.get("env").filter(|e| e.truthy()).map(expand) {
            for (k, v) in env {
                cmd.env(k, py_str(&v));
            }
        }
        // a session of its own, so closing can stop the server and what it started
        unsafe {
            cmd.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
        let mut child = cmd.spawn().map_err(|e| McpError(format!("cannot start {command}: {}", os_msg(&e))))?;
        let stdin = child.stdin.take();
        let out = child.stdout.take().expect("stdout piped");
        let (tx, lines) = channel();
        std::thread::spawn(move || {
            let mut r = BufReader::new(out);
            loop {
                let mut buf = Vec::new();
                match r.read_until(b'\n', &mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        if tx.send(Some(buf)).is_err() {
                            return;
                        }
                    }
                }
            }
            let _ = tx.send(None);
        });
        Ok(StdioSession { child, stdin, lines })
    }
}

/// The text of an OS error without Rust's " (os error N)".
pub fn os_msg(e: &std::io::Error) -> String {
    let t = e.to_string();
    match t.find(" (os error") {
        Some(i) => t[..i].to_string(),
        None => t,
    }
}

impl Session for StdioSession {
    fn notify(&mut self, msg: &J) -> M<()> {
        let Some(stdin) = self.stdin.as_mut() else { return merr("server closed its input") };
        let line = format!("{}\n", msg);
        match stdin.write_all(line.as_bytes()).and_then(|_| stdin.flush()) {
            Ok(()) => Ok(()),
            Err(_) => merr("server closed its input"),
        }
    }

    fn request(&mut self, msg: &J, deadline: Instant) -> M<J> {
        self.notify(msg)?;
        let id = msg["id"].clone();
        loop {
            let raw = match self.lines.recv_timeout(left(deadline)?) {
                Ok(Some(r)) => r,
                Ok(None) => return merr("server exited"),
                Err(RecvTimeoutError::Timeout) => return merr("no answer in time"),
                Err(RecvTimeoutError::Disconnected) => return merr("server exited"),
            };
            // a log line on stdout is skipped
            if let Ok(reply) = serde_json::from_slice::<J>(&raw) {
                if same_id(&reply, &id) {
                    return Ok(reply);
                }
            }
        }
    }

    fn close(&mut self) {
        self.stdin = None;
        let wait = |c: &mut Child, secs: u64| {
            let end = Instant::now() + Duration::from_secs(secs);
            while Instant::now() < end {
                if matches!(c.try_wait(), Ok(Some(_))) {
                    return true;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            false
        };
        if !wait(&mut self.child, 2) {
            unsafe { libc::killpg(self.child.id() as i32, libc::SIGTERM) };
            if !wait(&mut self.child, 2) {
                unsafe { libc::killpg(self.child.id() as i32, libc::SIGKILL) };
                let _ = self.child.wait();
            }
        }
    }
}

// ------------------------------------------------------------------------------------- SSE

/// (event, data) pairs from a stream of SSE lines.
pub fn sse_events(reader: impl BufRead) -> impl Iterator<Item = (String, String)> {
    let mut lines = reader.split(b'\n');
    let (mut event, mut data): (String, Vec<String>) = ("message".into(), vec![]);
    let mut done = false;
    std::iter::from_fn(move || {
        if done {
            return None;
        }
        loop {
            match lines.next() {
                Some(Ok(raw)) => {
                    let line = String::from_utf8_lossy(&raw).trim_end_matches(['\r', '\n']).to_string();
                    if line.is_empty() {
                        if !data.is_empty() {
                            let out = (event.clone(), data.join("\n"));
                            event = "message".into();
                            data.clear();
                            return Some(out);
                        }
                        event = "message".into();
                    } else if let Some(v) = line.strip_prefix("event:") {
                        event = v.trim().to_string();
                    } else if let Some(v) = line.strip_prefix("data:") {
                        data.push(v.trim_start_matches(' ').to_string());
                    }
                }
                _ => {
                    done = true;
                    return if data.is_empty() { None } else { Some((event.clone(), data.join("\n"))) };
                }
            }
        }
    })
}

/// host[:port] of a URL, for messages.
fn netloc(url: &str) -> String {
    let rest = url.split_once("://").map(|(_, r)| r).unwrap_or(url);
    rest.split(['/', '?', '#']).next().unwrap_or("").to_string()
}

fn http_agent(timeout: Duration) -> ureq::Agent {
    ureq::Agent::config_builder()
        .http_status_as_error(false)
        .timeout_global(Some(timeout.max(Duration::from_millis(100))))
        .build()
        .into()
}

fn http_error(code: u16) -> McpError {
    if code == 401 || code == 403 {
        McpError(format!("needs a login (HTTP {code})"))
    } else {
        McpError(format!("HTTP {code}"))
    }
}

fn header_pairs(cfg: &J) -> Vec<(String, String)> {
    match cfg.get("headers").filter(|h| h.truthy()).map(expand) {
        Some(J::Object(o)) => o.iter().map(|(k, v)| (k.clone(), py_str(v))).collect(),
        _ => vec![],
    }
}

fn url_of(cfg: &J) -> M<String> {
    match cfg.get("url").map(expand) {
        Some(J::String(u)) => Ok(u),
        Some(_) => merr("odd config or answer (TypeError)"),
        None => merr("odd config or answer (KeyError)"),
    }
}

/// Streamable HTTP: every message is a POST; the answer is JSON or an SSE stream.
pub struct HttpSession {
    url: String,
    headers: Vec<(String, String)>,
    sid: Option<String>,
}

impl HttpSession {
    pub fn new(cfg: &J) -> M<HttpSession> {
        Ok(HttpSession { url: url_of(cfg)?, headers: header_pairs(cfg), sid: None })
    }

    fn post(&self, msg: &J, deadline: Instant) -> M<ureq::http::Response<ureq::Body>> {
        let agent = http_agent(deadline.saturating_duration_since(Instant::now()));
        let mut req = agent
            .post(&self.url)
            .header("Content-Type", "application/json")
            .header("Accept", "application/json, text/event-stream")
            .header("MCP-Protocol-Version", PROTOCOL);
        for (k, v) in &self.headers {
            req = req.header(k, v);
        }
        if let Some(sid) = &self.sid {
            req = req.header("Mcp-Session-Id", sid);
        }
        match req.send(msg.to_string()) {
            Ok(r) if r.status().as_u16() >= 400 => Err(http_error(r.status().as_u16())),
            Ok(r) => Ok(r),
            Err(_) => merr(format!("cannot reach {}", netloc(&self.url))),
        }
    }
}

impl Session for HttpSession {
    fn notify(&mut self, msg: &J) -> M<()> {
        let _ = self.post(msg, Instant::now() + Duration::from_secs(10)); // a refusal here is not an error
        Ok(())
    }

    fn request(&mut self, msg: &J, deadline: Instant) -> M<J> {
        let resp = self.post(msg, deadline)?;
        if let Some(sid) = resp.headers().get("Mcp-Session-Id").and_then(|v| v.to_str().ok()).filter(|v| !v.is_empty()) {
            self.sid = Some(sid.to_string());
        }
        let ctype = resp.headers().get("Content-Type").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
        let status = resp.status().as_u16();
        let id = msg["id"].clone();
        let mut body = resp.into_body();
        if ctype.contains("text/event-stream") {
            for (_, data) in sse_events(BufReader::new(body.as_reader())) {
                if let Ok(reply) = serde_json::from_str::<J>(&data) {
                    if same_id(&reply, &id) {
                        return Ok(reply);
                    }
                }
            }
            return merr("stream ended without an answer");
        }
        let mut bytes = Vec::new();
        let _ = body.as_reader().read_to_end(&mut bytes);
        if bytes.iter().all(u8::is_ascii_whitespace) {
            // an empty 200/202 is no answer: read as {} it looked like a server with 0 tools
            return merr(format!("empty answer (HTTP {status})"));
        }
        serde_json::from_slice(&bytes).or_else(|_| merr("answer is not JSON"))
    }
}

/// The older HTTP+SSE transport: answers come on a GET stream, messages go to its endpoint.
pub struct SseSession {
    endpoint: String,
    headers: Vec<(String, String)>,
    events: Receiver<Option<(String, String)>>,
}

impl SseSession {
    pub fn new(cfg: &J) -> M<SseSession> {
        let url = url_of(cfg)?;
        let headers = header_pairs(cfg);
        let agent = http_agent(Duration::from_secs_f64(MEASURE_TIMEOUT));
        let mut req = agent.get(&url).header("Accept", "text/event-stream");
        for (k, v) in &headers {
            req = req.header(k, v);
        }
        let resp = match req.call() {
            Ok(r) if r.status().as_u16() >= 400 => return Err(http_error(r.status().as_u16())),
            Ok(r) => r,
            Err(_) => return merr(format!("cannot reach {}", netloc(&url))),
        };
        let (tx, events) = channel();
        std::thread::spawn(move || {
            let mut body = resp.into_body();
            for ev in sse_events(BufReader::new(body.as_reader())) {
                if tx.send(Some(ev)).is_err() {
                    return;
                }
            }
            let _ = tx.send(None);
        });
        let mut me = SseSession { endpoint: String::new(), headers, events };
        let deadline = Instant::now() + Duration::from_secs_f64(MEASURE_TIMEOUT);
        loop {
            let (event, data) = me.next(deadline)?;
            if event == "endpoint" {
                me.endpoint = join_url(&url, data.trim());
                // the config's headers (API keys) go to the endpoint: only on the server's own host
                if origin(&me.endpoint) != origin(&url) {
                    return merr(format!("its endpoint is on another host ({}): not followed", netloc(&me.endpoint)));
                }
                return Ok(me);
            }
        }
    }

    fn next(&mut self, deadline: Instant) -> M<(String, String)> {
        let wait = deadline.saturating_duration_since(Instant::now()).max(Duration::from_millis(10));
        match self.events.recv_timeout(wait) {
            Ok(Some(ev)) => Ok(ev),
            Ok(None) | Err(RecvTimeoutError::Disconnected) => merr("stream closed"),
            Err(RecvTimeoutError::Timeout) => merr("no answer in time"),
        }
    }
}

/// scheme://host[:port], lower case.
pub fn origin(url: &str) -> String {
    let (scheme, rest) = url.split_once("://").unwrap_or(("", url));
    format!("{scheme}://{}", rest.split(['/', '?', '#']).next().unwrap_or("")).to_lowercase()
}

/// urllib.parse.urljoin for the endpoint an SSE server announces.
fn join_url(base: &str, reference: &str) -> String {
    if reference.contains("://") {
        return reference.to_string();
    }
    let (scheme, rest) = base.split_once("://").unwrap_or(("http", base));
    let host = rest.split('/').next().unwrap_or("");
    if reference.starts_with('/') {
        return format!("{scheme}://{host}{reference}");
    }
    let path = &rest[host.len()..];
    let dir = path.rsplit_once('/').map(|(d, _)| d).unwrap_or("");
    format!("{scheme}://{host}{dir}/{reference}")
}

impl Session for SseSession {
    fn notify(&mut self, msg: &J) -> M<()> {
        let agent = http_agent(Duration::from_secs(10));
        let mut req = agent.post(&self.endpoint).header("Content-Type", "application/json");
        for (k, v) in &self.headers {
            req = req.header(k, v);
        }
        match req.send(msg.to_string()) {
            Ok(r) if r.status().as_u16() >= 400 => Err(http_error(r.status().as_u16())),
            Ok(_) => Ok(()),
            Err(_) => merr("cannot post to the server"),
        }
    }

    fn request(&mut self, msg: &J, deadline: Instant) -> M<J> {
        self.notify(msg)?;
        let id = msg["id"].clone();
        loop {
            let (_, data) = self.next(deadline)?;
            if let Ok(reply) = serde_json::from_str::<J>(&data) {
                if same_id(&reply, &id) {
                    return Ok(reply);
                }
            }
        }
    }
}

// ----------------------------------------------------------------------------- measuring

#[derive(Debug, Clone, Default)]
pub struct Cost {
    pub tools: i64,
    pub full: i64,  // name + description + input schema of every tool, plus server instructions
    pub names: i64, // what a deferred list holds: the tool names, plus server instructions
    pub error: String,
}

impl Cost {
    pub fn measured(&self) -> bool {
        self.error.is_empty()
    }
}

pub fn tokens(chars: usize) -> i64 {
    round_i(chars as f64 / CHARS_PER_TOKEN)
}

pub fn cost_of(server_name: &str, tools: &[J], instructions: &str) -> Cost {
    let mut full = instructions.chars().count();
    let mut names = full;
    for t in tools {
        let tname = match t.get("name") {
            Some(v) => py_str(v),
            None => String::new(),
        };
        let name = format!("mcp__{}__{}", norm(server_name), tname);
        let description = match t.get("description") {
            Some(d) if d.truthy() => d.clone(),
            _ => json!(""),
        };
        let schema = match t.get("inputSchema") {
            Some(s) if s.truthy() => s.clone(),
            _ => json!({"type": "object"}),
        };
        let definition = json!({"name": name, "description": description, "input_schema": schema});
        full += definition.to_string().chars().count();
        names += name.chars().count() + 1;
    }
    Cost { tools: tools.len() as i64, full: tokens(full), names: tokens(names), error: String::new() }
}

pub fn measure(server: &Server) -> Cost {
    let cfg = &server.config;
    let kind = match cfg.get("type") {
        Some(t) if t.truthy() => py_str(t),
        _ if cfg.get("command").is_some() => "stdio".into(),
        _ => "http".into(),
    };
    let deadline = Instant::now() + Duration::from_secs_f64(MEASURE_TIMEOUT);
    let session: M<Box<dyn Session>> = match kind.as_str() {
        "stdio" => StdioSession::new(cfg, server.project.as_deref()).map(|s| Box::new(s) as Box<dyn Session>),
        "http" => HttpSession::new(cfg).map(|s| Box::new(s) as Box<dyn Session>),
        "sse" => SseSession::new(cfg).map(|s| Box::new(s) as Box<dyn Session>),
        other => return Cost { error: format!("unknown type {other}"), ..Cost::default() },
    };
    let result = session.and_then(|mut s| {
        let r = s.tools(deadline);
        s.close();
        r
    });
    match result {
        Ok((tools, instructions)) => cost_of(&server.name, &tools, &instructions),
        Err(McpError(e)) => Cost { error: e, ..Cost::default() },
    }
}
