//! Sending the queued usage counts to the Worker (opt-in, anonymous).

use crate::core::*;
use crate::counting::detach;
use regex::Regex;
use serde_json::{json, Value as J};
use std::io::Read;
use std::time::Duration;

fn install_id() -> Res<String> {
    let p = data_dir().join("usage-id");
    if let Ok(v) = std::fs::read_to_string(&p) {
        let v = v.trim();
        if v.len() == 16 && v.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f')) {
            return Ok(v.to_string());
        }
    }
    let mut b = [0u8; 8];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut b)?;
    let v: String = b.iter().map(|x| format!("{x:02x}")).collect();
    if let Some(d) = p.parent() {
        std::fs::create_dir_all(d)?;
    }
    std::fs::write(&p, format!("{v}\n"))?;
    Ok(v)
}

/// The Worker's limits (worker/src/validate.js). A value above one makes it refuse the whole
/// request, so the records are capped to them before they go out (as /clear records are).
const RECORD_MAX: [(&str, i64); 4] = [("servers", 200), ("tools", 5000), ("tokens", 500_000), ("full_tokens", 2_000_000)];

fn payload(records: &[J]) -> Res<J> {
    let iid = install_id()?;
    let keys = ["seq", "day", "cycle", "servers", "tools", "tokens", "full_tokens", "basis", "exact"];
    let mut out = vec![];
    for r in records {
        let mut rec = json!({"v": 1, "id": iid});
        for k in keys {
            rec[k] = r.get(k).cloned().ok_or_else(|| Error(format!("record without {k}")))?;
        }
        for (k, cap) in RECORD_MAX {
            rec[k] = json!(rec.gi(k).clamp(0, cap));
        }
        rec["servers"] = json!(rec.gi("servers").max(1));
        rec["tokens"] = json!(rec.gi("tokens").min(rec.gi("full_tokens")));
        out.push(rec);
    }
    Ok(json!({"schema": 1, "sessions": out}))
}

fn clears_payload(records: &[J]) -> Res<J> {
    let iid = install_id()?;
    let list: Vec<J> = records.iter().map(|r| json!({"v": 1, "id": iid, "seq": r["seq"], "day": r["day"], "tokens": r["tokens"]})).collect();
    Ok(json!({"schema": 1, "clears": list}))
}

/// The Worker's answer. A 400 is a refusal with a reason ("record 3: bad day"): its body is the
/// answer. Any other failure is Err(text).
fn post(url: &str, body: &J) -> Result<J, String> {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .timeout_global(Some(Duration::from_secs(15)))
        .build()
        .into();
    let resp = agent
        .post(url)
        .header("Content-Type", "application/json")
        .header("User-Agent", format!("cleanup-crew/{VERSION}"))
        .send(body.to_string())
        .map_err(|e| match e {
            ureq::Error::Io(io) => io.to_string().split(" (os error").next().unwrap_or("").to_string(),
            other => other.to_string(),
        })?;
    let code = resp.status();
    let mut bytes = Vec::new();
    let _ = resp.into_body().as_reader().read_to_end(&mut bytes);
    if code.as_u16() >= 400 && code.as_u16() != 400 {
        return Err(format!("HTTP Error {}: {}", code.as_u16(), code.canonical_reason().unwrap_or("")));
    }
    let parsed: Result<J, _> = if bytes.iter().all(u8::is_ascii_whitespace) { Ok(json!({})) } else { serde_json::from_slice(&bytes) };
    match parsed {
        Ok(r) if r.is_object() => Ok(r),
        Ok(_) if code.as_u16() == 400 => Ok(json!({"ok": false, "error": "HTTP 400"})),
        Ok(r) => Ok(r),
        Err(e) if code.as_u16() == 400 => Err(format!("HTTP Error 400: {e}")),
        Err(e) => Err(e.to_string()),
    }
}

pub fn do_send(dry_run: bool) -> Res<String> {
    // sessions that start together each start a send: one sends, the others would post the same records
    let _sending = if dry_run { None } else { Lock::try_take(".send-lock")? };
    if !dry_run && _sending.is_none() {
        return Ok("cleanupCrew: a send is running already.".into());
    }
    let cfg = Config::load()?;
    install_id()?; // made at the first send, as it always was
    let oldest = days_ago(DAY_BACK - 1); // a day of slack
    let ready = with_state(|st| {
        let q = st.ga("queue");
        if !dry_run {
            let (fresh, stale): (Vec<J>, Vec<J>) = q.iter().cloned().partition(|r| r.gs("day") >= oldest);
            if !stale.is_empty() {
                // never accepted any more: they would only be refused
                st["queue"] = J::Array(fresh);
                log(&format!("send: dropped {} record(s) older than {DAY_BACK} days (the server refuses them)", stale.len()));
            }
        }
        let t = now();
        st.ga("queue").into_iter().filter(|r| (r.get("ended").is_some_and(J::truthy) || t - r.gf("at") > SEND_AFTER) && r.gs("day") >= oldest).collect::<Vec<_>>()
    })?;
    let kind = |r: &J| r.get("kind").and_then(J::as_str).unwrap_or("session").to_string();
    let sessions: Vec<J> = ready.iter().filter(|r| kind(r) == "session" && r.gi("servers") >= 1).take(DAY_RECORDS_MAX).cloned().collect();
    let clears: Vec<J> = ready.iter().filter(|r| kind(r) == "clear" && r.gi("tokens") > 0 && r.gi("tokens") <= CLEAR_TOKENS_MAX).take(DAY_RECORDS_MAX).cloned().collect();
    let mut batches: Vec<(Vec<J>, &str)> = vec![];
    if !sessions.is_empty() {
        batches.push((sessions, "/v1/usage"));
    }
    if !clears.is_empty() {
        batches.push((clears, "/v1/clears"));
    }
    if batches.is_empty() {
        return Ok("cleanupCrew: nothing to send.".into());
    }
    let make = |path: &str, b: &[J]| if path == "/v1/usage" { payload(b) } else { clears_payload(b) };
    if dry_run {
        let mut m = serde_json::Map::new();
        for (b, path) in &batches {
            m.insert(path.to_string(), make(path, b)?);
        }
        return Ok(serde_json::to_string_pretty(&J::Object(m))?);
    }
    if !cfg.share || cfg.url.is_empty() {
        return Ok("cleanupCrew: sharing is off (/clean share on, and a url in config.toml).".into());
    }
    let refused = Regex::new(r"^record (\d+): (.*)$").unwrap();
    let mut out = vec![];
    for (mut batch, path) in batches {
        let what = if path == "/v1/usage" { "session" } else { "/clear" };
        let url = format!("{}{path}", cfg.url.trim_end_matches('/'));
        let mut body = make(path, &batch)?;
        let mut dropped: Vec<i64> = vec![];
        let mut reply: J = json!({});
        for _ in 0..10 {
            match post(&url, &body) {
                Ok(r) => reply = r,
                Err(e) => {
                    reply = json!({"ok": false, "failed": e});
                    break;
                }
            }
            let err_text = reply.get("error").filter(|e| e.truthy()).map(py_str).unwrap_or_default();
            let Some(m) = refused.captures(&err_text) else { break };
            // lint-allow(result-to-default): an index that does not parse ends the retry loop below
            let idx: usize = m[1].parse().unwrap_or(usize::MAX);
            if reply.get("ok").is_some_and(J::truthy) || idx >= batch.len() {
                break;
            }
            // one record the Worker will never take (a day out of its window, say) would block
            // the whole queue for good: drop that one, send the rest again
            let bad = batch.remove(idx);
            dropped.push(bad.gi("seq"));
            log(&format!("send: the server refused {what} record {} ({}); dropped", bad.gi("seq"), &m[2]));
            if batch.is_empty() {
                break;
            }
            body = make(path, &batch)?;
        }
        if !dropped.is_empty() {
            with_state(|st| {
                let q: Vec<J> = st.ga("queue").into_iter().filter(|r| !dropped.contains(&r.gi("seq"))).collect();
                st["queue"] = J::Array(q);
            })?;
            out.push(format!("cleanupCrew: the server refused {} {what} record(s); dropped them.", dropped.len()));
        }
        if batch.is_empty() {
            continue;
        }
        if let Some(f) = reply.get("failed") {
            out.push(format!("cleanupCrew: sending {what} records failed ({}); kept for next time.", py_str(f)));
            continue;
        }
        if !reply.get("ok").is_some_and(J::truthy) {
            out.push(format!("cleanupCrew: the server refused the {what} records: {}", py_str(reply.get("error").unwrap_or(&J::Null))));
            continue;
        }
        let sent: Vec<i64> = batch.iter().map(|r| r.gi("seq")).collect();
        with_state(|st| {
            let q: Vec<J> = st.ga("queue").into_iter().filter(|r| !sent.contains(&r.gi("seq"))).collect();
            st["queue"] = J::Array(q);
            st["sent"] = json!(st.gi("sent") + sent.len() as i64);
            st["last_send"] = json!(now());
        })?;
        out.push(format!("cleanupCrew: sent {} {what} record(s) ({} new).", sent.len(), reply.get("new").map(py_str).unwrap_or_else(|| "0".into())));
    }
    Ok(out.join("\n"))
}

/// Always with every = "change"; once a day otherwise (a clock in the future counts as due).
fn send_due(cfg: &Config) -> bool {
    if cfg.every == "change" {
        return true;
    }
    match peek_own_json(&data_dir().join("state.json")).get("last_send") {
        None => true,
        Some(J::Number(n)) => {
            let last = n.as_f64().unwrap_or(0.0);
            last > now() || now() - last >= SEND_EVERY
        }
        Some(_) => true,
    }
}

/// Send without making Claude Code wait: a detached child does it.
pub fn send_in_background() -> Res<()> {
    let cfg = Config::load()?;
    if cfg.share && !cfg.url.is_empty() && send_due(&cfg) {
        detach(&["send", "--quiet"]);
    }
    Ok(())
}
