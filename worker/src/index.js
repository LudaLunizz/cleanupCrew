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

import { DAY_CLEARS_MAX, DAY_SESSIONS_MAX, DAY_TOTAL_MAX, MAX_BODY, parseClears, parsePayload } from "./validate.js";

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
// One row, kept up to date by the triggers in schema.sql.
const TOTALS =
  "SELECT installs, sessions, cycles, tokens_saved, full_tokens_saved, exact_sessions, clears, context_cleared FROM totals WHERE k = 1";
// Takes n records of room, or nothing when they do not fit under max. One statement, so two
// requests at the same moment cannot both pass the cap.
const RESERVE =
  "INSERT INTO added_per_day (day, id, kind, n) SELECT ?1, ?2, ?3, ?4 WHERE ?4 <= ?5 " +
  "ON CONFLICT (day, id, kind) DO UPDATE SET n = n + ?4 WHERE n + ?4 <= ?5";
const GIVE_BACK = "UPDATE added_per_day SET n = n - ?4 WHERE day = ?1 AND id = ?2 AND kind = ?3";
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

  // Which of these seqs are stored already: a resent record is not new and uses no room.
  // (validate.js allows one install id per request.)
  const id = rows[0].id;
  const seqs = rows.map((r) => r.seq);
  const stored = await env.DB.prepare(`SELECT seq FROM ${kind.table} WHERE id = ?1 AND seq BETWEEN ?2 AND ?3`)
    .bind(id, Math.min(...seqs), Math.max(...seqs)).all();
  const seen = new Set((stored.results ?? []).map((x) => x.seq));
  const fresh = [];
  for (const r of rows) {
    if (seen.has(r.seq)) continue; // stored already, or twice in this request
    seen.add(r.seq);
    fresh.push(r);
  }

  // Room by the server's day, not the record's: one install adds at most kind.dayMax records a
  // day, all installs together DAY_TOTAL_MAX. Anyone can post, so this keeps forged ids from
  // filling D1. The room is taken before the insert, so requests at the same moment cannot pass
  // it. A request over the room is refused whole with 429: the client keeps its queue and sends
  // it again later. (Forged ids can still fill the day's total room; a real record is only lost
  // when that goes on until it is DAY_BACK days old.)
  const today = new Date().toISOString().slice(0, 10);
  if (!fresh.length) return json({ ok: true, received: rows.length, new: 0 }, 200, { "cache-control": "no-store" });
  const room = (who, n, max) => env.DB.prepare(RESERVE).bind(today, who, kind.table, n, max);
  const giveBack = (who, n) => env.DB.prepare(GIVE_BACK).bind(today, who, kind.table, n);
  const [own, all] = await env.DB.batch([
    room(id, fresh.length, kind.dayMax),
    room("*", fresh.length, DAY_TOTAL_MAX),
    env.DB.prepare("DELETE FROM added_per_day WHERE day < ?1").bind(today),
  ]);
  const ownOk = own.meta?.changes > 0, allOk = all.meta?.changes > 0;
  if (!ownOk || !allOk) {
    await env.DB.batch([ownOk && giveBack(id, fresh.length), allOk && giveBack("*", fresh.length)].filter(Boolean));
    const tomorrow = 86_400 - (Math.floor(Date.now() / 1000) % 86_400);
    return json({ ok: false, error: `${ownOk ? "all installs'" : "this install's"} room for today is used up: send again tomorrow` }, 429, {
      "retry-after": String(tomorrow),
      "cache-control": "no-store",
    });
  }

  const insert = insertSql(kind);
  const statements = fresh.map((r) => env.DB.prepare(insert).bind(...kind.cols.map((c) => r[c])));
  let added = 0;
  try {
    // each batch is one transaction: a chunk is stored whole or not at all
    for (let i = 0; i < statements.length; i += CHUNK) {
      const results = await env.DB.batch(statements.slice(i, i + CHUNK));
      for (const res of results) added += res.meta?.changes ?? 0;
    }
  } finally {
    // room taken for records that were not stored (stored by a request at the same moment, or an error)
    const unused = fresh.length - added;
    if (unused) await env.DB.batch([giveBack(id, unused), giveBack("*", unused)]);
  }
  if (added && kept) kept = { ...kept, at: 0, pending: undefined }; // read again at once; the old totals stay as the fallback
  return json({ ok: true, received: rows.length, new: added }, 200, { "cache-control": "no-store" });
}

// Every GET (stats and 6 badges) needs the totals (one row). Kept per isolate for
// CACHE_SECONDS, so a burst of badge hits costs one read, not one per hit.
// (The Cache API does nothing on workers.dev, so it is kept in memory.)
// A burst that arrives while the read runs waits for that one read (`pending`).
let kept = null; // { at, env, db, value, pending }

async function totals(env) {
  const at = Date.now();
  const same = kept && (kept.env === env || kept.db === env.DB); // one database: one set of totals
  if (same && (kept.pending || at - kept.at < CACHE_SECONDS * 1000)) return kept.pending ?? kept.value;
  const old = same ? kept.value : undefined;
  const settle = (value) => {
    if (kept?.pending === pending) kept = { at, env, db: env.DB, value }; // a POST in between reset it: leave it
    return value;
  };
  const pending = readTotals(env).then(settle, (err) => {
    // D1 down or out of quota: the last totals (read again after CACHE_SECONDS) beat a broken badge
    if (old === undefined) {
      if (kept?.pending === pending) kept = null;
      throw err;
    }
    return settle(old);
  });
  kept = { at, env, db: env.DB, value: old, pending };
  return pending;
}

async function readTotals(env) {
  const row = await env.DB.prepare(TOTALS).first();
  if (!row) throw new Error("no totals row: run schema.sql before deploying");
  return row;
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

/** The rate limiter's key: an IPv4 address as is, an IPv6 address by its /64 (one client usually has the whole /64). */
export function rateKey(ip) {
  if (!ip) return "unknown";
  if (!ip.includes(":") || ip.includes(".")) return ip;
  const [head, tail] = ip.toLowerCase().split("::");
  const h = head ? head.split(":") : [];
  const t = tail ? tail.split(":") : [];
  const groups = tail === undefined ? h : [...h, ...Array(Math.max(8 - h.length - t.length, 0)).fill("0"), ...t];
  return groups.slice(0, 4).map((g) => g.replace(/^0+(?=.)/, "")).join(":") + "::/64";
}

export default {
  async fetch(request, env) {
    const { pathname } = new URL(request.url);
    if (pathname === "/v1/usage" || pathname === "/v1/clears") {
      if (request.method !== "POST") return json({ ok: false, error: "POST only" }, 405, { allow: "POST" });
      // Rate limit (see wrangler.toml). The IP is only the key of the limiter; it is never stored here.
      if (env.RATE) {
        const { success } = await env.RATE.limit({ key: rateKey(request.headers.get("cf-connecting-ip")) });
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
