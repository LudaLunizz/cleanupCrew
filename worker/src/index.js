// cleanupCrew's opt-in, anonymous usage receiver (Cloudflare Worker + D1).
//
//   POST /v1/usage   body = {"schema": 1, "sessions": [...]}, one record per counted session
//   POST /v1/clears  body = {"schema": 1, "clears": [...]}, one record per /clear
//   GET  /v1/stats   public totals: installs, sessions, cycles, tokens saved, clears, context cleared
//   GET  /v1/badge/saved.svg, /v1/badge/sessions.svg, /v1/badge/cleared.svg   the totals as badge images
//   GET  /v1/badge/saved, /v1/badge/sessions, /v1/badge/cleared   the same as shields.io endpoint JSON
//
// Nothing here reads, logs or stores an IP address, a header or a GitHub login. The
// only data kept is what validate.js lets through: a random install id, a log number,
// a day and counts.

import { DAY_CLEARS_MAX, DAY_SESSIONS_MAX, MAX_BODY, parseClears, parsePayload } from "./validate.js";

// What each POST stores: the table, its columns (in insert order), the parser and the day cap.
// Table and column names are fixed here, never taken from a request.
const KINDS = {
  sessions: {
    table: "sessions",
    cols: ["id", "seq", "day", "cycle", "servers", "tools", "tokens", "full_tokens", "basis", "exact"],
    parse: parsePayload,
    dayMax: DAY_SESSIONS_MAX,
  },
  clears: { table: "clears", cols: ["id", "seq", "day", "tokens"], parse: parseClears, dayMax: DAY_CLEARS_MAX },
};
const insertSql = (k) =>
  `INSERT OR IGNORE INTO ${k.table} (${k.cols.join(", ")}) VALUES (${k.cols.map((_, i) => `?${i + 1}`).join(", ")})`;
const STATS =
  // TOTAL, not SUM: an integer SUM that overflows is an error, and the stats would fail for good
  "SELECT COUNT(DISTINCT id) AS installs, COUNT(*) AS sessions, COUNT(DISTINCT id || ':' || cycle) AS cycles, " +
  "TOTAL(tokens) AS tokens_saved, TOTAL(full_tokens) AS full_tokens_saved, TOTAL(exact) AS exact_sessions FROM sessions";
const CLEAR_STATS = "SELECT COUNT(*) AS clears, TOTAL(tokens) AS context_cleared FROM clears";
const INSTALLS = "SELECT COUNT(*) AS installs FROM (SELECT id FROM sessions UNION SELECT id FROM clears)";
const BADGES = {
  saved: { label: "est. tokens saved", key: "tokens_saved", color: "brightgreen", hex: "#4c1" },
  sessions: { label: "clean sessions", key: "sessions", color: "blue", hex: "#007ec6" },
  cleared: { label: "context cleared", key: "context_cleared", color: "blueviolet", hex: "#8a2be2" },
};

// Rough Verdana 11px widths; textLength makes the text fit its box exactly either way.
function textWidth(s) {
  let w = 0;
  for (const c of s) w += c === " " || c === "." ? 3.6 : /[0-9]/.test(c) ? 7 : /[A-Z]/.test(c) ? 7.5 : /[ijlt]/.test(c) ? 3.8 : /[mw]/.test(c) ? 9.7 : 6.6;
  return Math.round(w);
}

const esc = (s) => s.replace(/[&<>"]/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;" })[c]);

/** A flat badge like shields.io draws, so GitHub's image proxy needs no third site. */
export function badgeSvg(label, message, hex) {
  const lw = textWidth(label) + 10, mw = textWidth(message) + 10, w = lw + mw;
  const [l, m] = [esc(label), esc(message)];
  const text = (x, len, t) =>
    `<text x="${x * 10}" y="150" fill="#010101" fill-opacity=".3" transform="scale(.1)" textLength="${len * 10}">${t}</text>` +
    `<text x="${x * 10}" y="140" transform="scale(.1)" fill="#fff" textLength="${len * 10}">${t}</text>`;
  return (
    `<svg xmlns="http://www.w3.org/2000/svg" width="${w}" height="20" role="img" aria-label="${l}: ${m}">` +
    `<title>${l}: ${m}</title>` +
    `<linearGradient id="s" x2="0" y2="100%"><stop offset="0" stop-color="#bbb" stop-opacity=".1"/><stop offset="1" stop-opacity=".1"/></linearGradient>` +
    `<clipPath id="r"><rect width="${w}" height="20" rx="3" fill="#fff"/></clipPath>` +
    `<g clip-path="url(#r)"><rect width="${lw}" height="20" fill="#555"/><rect x="${lw}" width="${mw}" height="20" fill="${hex}"/>` +
    `<rect width="${w}" height="20" fill="url(#s)"/></g>` +
    `<g fill="#fff" text-anchor="middle" font-family="Verdana,Geneva,DejaVu Sans,sans-serif" text-rendering="geometricPrecision" font-size="110">` +
    text(lw / 2, lw - 10, l) + text(lw + mw / 2, mw - 10, m) +
    `</g></svg>`
  );
}

/** 1234 -> "1.2k", 2712345 -> "2.7M": short enough for a badge. */
export function short(n) {
  const v = Math.round(n);
  for (const [d, unit] of [[1e9, "B"], [1e6, "M"], [1e3, "k"]]) {
    if (v >= d - d / 2000) {
      const x = Math.max(v / d, 1); // 999.5k rounds up: "1M", not "1000k"
      return `${x >= 100 ? Math.round(x) : Number(x.toFixed(1))}${unit}`;
    }
  }
  return String(v);
}
const CHUNK = 50; // statements per D1 batch

const HEADERS = { "x-content-type-options": "nosniff" };

function json(body, status = 200, extra = {}) {
  return new Response(JSON.stringify(body), {
    status,
    headers: { ...HEADERS, "content-type": "application/json; charset=utf-8", ...extra },
  });
}

/** The request body as text, or null when it is bigger than the limit. */
async function readLimited(request, limit) {
  const declared = Number(request.headers.get("content-length"));
  if (Number.isFinite(declared) && declared > limit) return null;
  if (!request.body) return "";
  const reader = request.body.getReader();
  const parts = [];
  let size = 0;
  for (;;) {
    const { done, value } = await reader.read();
    if (done) break;
    size += value.byteLength;
    if (size > limit) {
      await reader.cancel();
      return null;
    }
    parts.push(value);
  }
  const all = new Uint8Array(size);
  let at = 0;
  for (const p of parts) {
    all.set(p, at);
    at += p.byteLength;
  }
  return new TextDecoder().decode(all);
}

async function receive(request, env, kind) {
  if (!(request.headers.get("content-type") || "").toLowerCase().startsWith("application/json")) {
    return json({ ok: false, error: "send application/json" }, 415);
  }
  const text = await readLimited(request, MAX_BODY);
  if (text === null) return json({ ok: false, error: "body too large" }, 413);
  let body;
  try {
    body = JSON.parse(text);
  } catch {
    return json({ ok: false, error: "not JSON" }, 400);
  }
  const { rows, error } = kind.parse(body);
  if (error) return json({ ok: false, error }, 400);

  // Per install: which of these seqs are stored already, and how many sessions each day has.
  // A resent record does not use up the day's room, so a resend of an old queue plus new
  // records never pushes the new ones over the cap.
  const known = new Map(); // id -> Set of stored seqs (within this request's range)
  const room = new Map(); // `${id}|${day}` -> sessions this install may still add that day
  const byId = new Map();
  for (const r of rows) {
    if (!byId.has(r.id)) byId.set(r.id, []);
    byId.get(r.id).push(r);
  }
  for (const [id, list] of byId) {
    const seqs = list.map((r) => r.seq);
    const days = list.map((r) => r.day).sort();
    const stored = await env.DB.prepare(`SELECT seq FROM ${kind.table} WHERE id = ?1 AND seq BETWEEN ?2 AND ?3`)
      .bind(id, Math.min(...seqs), Math.max(...seqs)).all();
    known.set(id, new Set((stored.results ?? []).map((x) => x.seq)));
    const counts = await env.DB.prepare(
      `SELECT day, COUNT(*) AS n FROM ${kind.table} WHERE id = ?1 AND day BETWEEN ?2 AND ?3 GROUP BY day`,
    ).bind(id, days[0], days[days.length - 1]).all();
    const have = new Map((counts.results ?? []).map((x) => [x.day, x.n]));
    for (const d of new Set(days)) room.set(`${id}|${d}`, Math.max(kind.dayMax - (have.get(d) ?? 0), 0));
  }

  // One install adds at most kind.dayMax records a day: anyone can post, so this keeps a
  // forged id from adding without limit. Records over the limit are dropped, not refused: a
  // real user who sends a long queue never gets an error for it.
  const statements = [];
  const insert = insertSql(kind);
  let capped = 0;
  for (const r of rows) {
    const seen = known.get(r.id);
    if (seen.has(r.seq)) continue; // stored already (or twice in this request): INSERT OR IGNORE, no room used
    const key = `${r.id}|${r.day}`;
    if (room.get(key) <= 0) {
      capped += 1;
      continue;
    }
    room.set(key, room.get(key) - 1);
    seen.add(r.seq);
    statements.push(env.DB.prepare(insert).bind(...kind.cols.map((c) => r[c])));
  }
  let added = 0;
  for (let i = 0; i < statements.length; i += CHUNK) {
    const results = await env.DB.batch(statements.slice(i, i + CHUNK));
    for (const res of results) added += res.meta?.changes ?? 0;
  }
  if (added) kept = null; // this isolate shows the new rows at once
  return json({ ok: true, received: rows.length, new: added, capped }, 200, { "cache-control": "no-store" });
}

// Every GET (stats and 6 badges) needs the totals, three full-table scans. Kept per isolate for
// CACHE_SECONDS, so a burst of badge hits costs one read, not one per hit: the D1 read quota is
// shared with the POSTs. (The Cache API does nothing on workers.dev, so it is kept in memory.)
let kept = null; // { at, env, db, value }

async function totals(env) {
  const at = Date.now();
  const same = kept && (kept.env === env || kept.db === env.DB); // one database: one set of totals
  if (same && at - kept.at < CACHE_SECONDS * 1000) return kept.value;
  const value = await readTotals(env);
  kept = { at, env, db: env.DB, value };
  return value;
}

async function readTotals(env) {
  const row = await env.DB.prepare(STATS).first();
  const cl = await env.DB.prepare(CLEAR_STATS).first();
  const all = await env.DB.prepare(INSTALLS).first();
  return {
    installs: all.installs,
    sessions: row.sessions,
    cycles: row.cycles,
    tokens_saved: Math.round(row.tokens_saved),
    full_tokens_saved: Math.round(row.full_tokens_saved),
    exact_sessions: Math.round(row.exact_sessions),
    clears: cl.clears,
    context_cleared: Math.round(cl.context_cleared),
  };
}

// 300 s is the shortest cache shields.io accepts; the stats and .svg badges use the same.
const CACHE_SECONDS = 300;

async function stats(env) {
  return json(await totals(env), 200, { "cache-control": `public, max-age=${CACHE_SECONDS}` });
}

/** shields.io "endpoint" JSON: https://img.shields.io/endpoint?url=<this URL> */
async function badge(env, which) {
  const b = BADGES[which];
  const t = await totals(env);
  return json(
    { schemaVersion: 1, label: b.label, message: short(t[b.key]), color: b.color, cacheSeconds: CACHE_SECONDS },
    200,
    { "cache-control": `public, max-age=${CACHE_SECONDS}` },
  );
}

/** The badge image itself, so the README needs no third site. */
async function badgeImage(env, which) {
  const b = BADGES[which];
  const t = await totals(env);
  return new Response(badgeSvg(b.label, short(t[b.key]), b.hex), {
    headers: {
      ...HEADERS,
      "content-type": "image/svg+xml; charset=utf-8",
      "cache-control": `public, max-age=${CACHE_SECONDS}`,
    },
  });
}

export default {
  async fetch(request, env) {
    const { pathname } = new URL(request.url);
    if (pathname === "/v1/usage" || pathname === "/v1/clears") {
      if (request.method !== "POST") return json({ ok: false, error: "POST only" }, 405, { allow: "POST" });
      // Rate limit (see wrangler.toml). The IP is only the key of the limiter; it is never stored here.
      if (env.RATE) {
        const { success } = await env.RATE.limit({ key: request.headers.get("cf-connecting-ip") || "unknown" });
        if (!success) return json({ ok: false, error: "slow down" }, 429, { "retry-after": "60" });
      }
      return receive(request, env, pathname === "/v1/usage" ? KINDS.sessions : KINDS.clears);
    }
    if (pathname === "/v1/stats") {
      if (request.method !== "GET") return json({ ok: false, error: "GET only" }, 405, { allow: "GET" });
      return stats(env);
    }
    if (pathname.startsWith("/v1/badge/") && pathname.endsWith(".svg") && Object.hasOwn(BADGES, pathname.slice(10, -4))) {
      if (request.method !== "GET") return json({ ok: false, error: "GET only" }, 405, { allow: "GET" });
      return badgeImage(env, pathname.slice(10, -4));
    }
    if (pathname.startsWith("/v1/badge/") && Object.hasOwn(BADGES, pathname.slice(10))) {
      if (request.method !== "GET") return json({ ok: false, error: "GET only" }, 405, { allow: "GET" });
      return badge(env, pathname.slice(10));
    }
    if (pathname === "/") {
      return new Response("cleanupCrew usage receiver: anonymous counts only. https://github.com/LudaLunizz/cleanupCrew\n", {
        headers: { ...HEADERS, "content-type": "text/plain; charset=utf-8" },
      });
    }
    return json({ ok: false, error: "not found" }, 404);
  },
};
