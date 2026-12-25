// node --test test/   (Node 22.13+; the D1 stand-in is node:sqlite running the real schema.sql)
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { DatabaseSync } from "node:sqlite";
import { test } from "node:test";

import worker, { badgeSvg, rateKey, short } from "../src/index.js";
import {
  CLEAR_TOKENS_MAX, DAY_CLEARS_MAX, DAY_SESSIONS_MAX, DAY_TOTAL_MAX, MAX_SESSIONS, clearError, parseClears, parsePayload, recordError,
} from "../src/validate.js";

const NOW = Date.UTC(2026, 10, 25, 12);
const TODAY = new Date().toISOString().slice(0, 10); // for posts through the Worker (real clock)
const ID = "7d75b3c23f2e4970";
const record = (over = {}) => ({
  v: 1,
  id: ID,
  seq: 1,
  day: "2026-11-25",
  cycle: 1,
  servers: 3,
  tools: 42,
  tokens: 1200,
  full_tokens: 18000,
  basis: "deferred",
  exact: 1,
  ...over,
});
/** A request body; records without their own seq are numbered 1, 2, 3 ... */
const body = (...sessions) => ({
  schema: 1,
  sessions: (sessions.length ? sessions : [record()]).map((r, i) => ({ day: TODAY, ...r, seq: r.seq ?? i + 1 })),
});
const rec = (over = {}) => {
  const r = record(over);
  if (!("seq" in over)) delete r.seq; // let body() number it
  if (!("day" in over)) delete r.day; // and date it today: record()'s fixed day goes stale
  return r;
};

/** The few D1 calls the Worker uses, on an in-memory SQLite with the real schema. */
function fakeD1() {
  const db = new DatabaseSync(":memory:");
  db.exec(readFileSync(new URL("../schema.sql", import.meta.url), "utf8"));
  const make = (sql) => ({
    sql,
    args: [],
    bind(...a) {
      this.args = a;
      return this;
    },
    async first() {
      return db.prepare(sql).get(...this.args) ?? null;
    },
    async all() {
      return { results: db.prepare(sql).all(...this.args) };
    },
  });
  return {
    db,
    prepare: make,
    async batch(stmts) {
      return stmts.map((s) => ({ meta: { changes: Number(db.prepare(s.sql).run(...s.args).changes) } }));
    },
  };
}
const count = (env) => env.DB.db.prepare("SELECT COUNT(*) AS n FROM sessions").get().n;

const post = (b, env, headers = {}) =>
  worker.fetch(
    new Request("https://x.test/v1/usage", {
      method: "POST",
      headers: { "content-type": "application/json", ...headers },
      body: typeof b === "string" ? b : JSON.stringify(b),
    }),
    env,
  );
/** A /v1/clears body; records without their own seq are numbered 1, 2, 3 ... */
const clears = (...recs) => ({
  schema: 1,
  clears: (recs.length ? recs : [{}]).map((r, i) => ({ v: 1, id: ID, day: TODAY, tokens: 85_000, ...r, seq: r.seq ?? i + 1 })),
});
const postClears = (b, env, headers = {}) =>
  worker.fetch(
    new Request("https://x.test/v1/clears", {
      method: "POST",
      headers: { "content-type": "application/json", ...headers },
      body: typeof b === "string" ? b : JSON.stringify(b),
    }),
    env,
  );
const countClears = (env) => env.DB.db.prepare("SELECT COUNT(*) AS n FROM clears").get().n;
const get = (path, env) => worker.fetch(new Request("https://x.test" + path), env);

test("a good record is accepted", () => {
  assert.equal(recordError(record(), NOW), null);
  assert.equal(recordError(record({ basis: "full", exact: 0, tools: 0, tokens: 0, full_tokens: 0 }), NOW), null);
  assert.equal(recordError(record({ day: "2026-10-26" }), NOW), null); // today - DAY_BACK
  assert.equal(recordError(record({ day: "2026-11-26" }), NOW), null); // today + 1
  const { rows, error } = parsePayload({ schema: 1, sessions: [record()] }, NOW);
  assert.equal(error, undefined);
  assert.deepEqual(rows[0], {
    id: ID, seq: 1, day: "2026-11-25", cycle: 1, servers: 3, tools: 42, tokens: 1200, full_tokens: 18000, basis: "deferred", exact: 1,
  });
});

test("every field out of shape or range is refused", () => {
  const bad = {
    v: [0, 2, "1", null],
    id: ["7D75B3C23F2E4970", "7d75b3c23f2e497", "7d75b3c23f2e49701", "not-an-id-at-all", 1234567890123456, null],
    seq: [0, -1, 1.5, "3", null, 1_000_000_001],
    day: ["2026-13-40", "2026-02-30", "2025-12-31", "2026-10-25", "2026-01-01", "2026-11-27", "2027-06-01", "26-11-25", "2026-11-25T00:00:00Z", 20261125, null],
    cycle: [0, -1, 1.5, "1", 1_000_001],
    servers: [0, -1, 201, 2.5, "3"],
    tools: [-1, 5001, 1.5, "42"],
    tokens: [-1, 500_001, 1.5, "1200", null],
    full_tokens: [-1, 2_000_001, 1.5, "18000"],
    basis: ["Deferred", "partial", "", 1, null],
    exact: [2, -1, true, false, "1", 0.5, null],
  };
  for (const [k, values] of Object.entries(bad)) {
    for (const v of values) assert.notEqual(recordError(record({ [k]: v }), NOW), null, `${k}=${JSON.stringify(v)}`);
  }
  for (const k of Object.keys(record())) {
    const r = record();
    delete r[k];
    assert.equal(recordError(r, NOW), "unexpected fields", `missing ${k}`);
  }
});

test("an extra field is refused", () => {
  for (const extra of [{ name: "github" }, { path: "/home/me/.claude.json" }, { login: "someone" }, { ip: "1.2.3.4" }]) {
    assert.equal(recordError(record(extra), NOW), "unexpected fields", JSON.stringify(extra));
  }
  assert.ok(parsePayload({ schema: 1, sessions: [record()], extra: 1 }, NOW).error);
  assert.ok(parsePayload({ schema: 1 }, NOW).error);
  assert.ok(parsePayload([record()], NOW).error);
  assert.ok(parsePayload(null, NOW).error);
});

test("tokens may not be more than full_tokens", () => {
  assert.equal(recordError(record({ tokens: 18001, full_tokens: 18000 }), NOW), "tokens more than full_tokens");
  assert.equal(recordError(record({ tokens: 18000, full_tokens: 18000 }), NOW), null);
});

test("one install id per request", () => {
  const { error } = parsePayload({ schema: 1, sessions: [record(), record({ id: "0123456789abcdef", seq: 2 })] }, NOW);
  assert.equal(error, "one install id per request");
});

test("request shape: schema, empty and too many records", () => {
  assert.ok(parsePayload({ schema: 2, sessions: [record()] }, NOW).error);
  assert.ok(parsePayload({ schema: "1", sessions: [record()] }, NOW).error);
  assert.ok(parsePayload({ schema: 1, sessions: [] }, NOW).error);
  assert.ok(parsePayload({ schema: 1, sessions: {} }, NOW).error);
  const many = Array.from({ length: MAX_SESSIONS + 1 }, (_, i) => record({ seq: i + 1 }));
  assert.match(parsePayload({ schema: 1, sessions: many }, NOW).error, /more than 200 records/);
  assert.equal(parsePayload({ schema: 1, sessions: many.slice(0, MAX_SESSIONS) }, NOW).error, undefined);
});

test("POST stores records and replies with the counts", async () => {
  const env = { DB: fakeD1() };
  const res = await post(body(rec(), rec({ cycle: 2 })), env);
  assert.equal(res.status, 200);
  assert.equal(res.headers.get("cache-control"), "no-store");
  assert.deepEqual(await res.json(), { ok: true, received: 2, new: 2 });
  assert.equal(count(env), 2);
});

test("a bad record stores nothing, not even the good ones", async () => {
  const env = { DB: fakeD1() };
  const res = await post(body(rec(), rec({ tokens: 20000 })), env);
  assert.equal(res.status, 400);
  assert.match((await res.json()).error, /^record 1: tokens more than full_tokens/);
  assert.equal(count(env), 0);
});

test("a resend is stored once (id, seq)", async () => {
  const env = { DB: fakeD1() };
  let res = await post(body(rec(), rec()), env);
  assert.deepEqual(await res.json(), { ok: true, received: 2, new: 2 });
  res = await post(body(rec(), rec()), env);
  assert.deepEqual(await res.json(), { ok: true, received: 2, new: 0 });
  // same seq with other numbers is still the same record: the first one stays
  res = await post(body(rec({ seq: 1, tokens: 5 })), env);
  assert.deepEqual(await res.json(), { ok: true, received: 1, new: 0 });
  // the same seq twice in one request counts once
  res = await post(body(rec({ seq: 3 }), rec({ seq: 3 })), env);
  assert.deepEqual(await res.json(), { ok: true, received: 2, new: 1 });
  // another install may use the same seq
  res = await post(body(rec({ id: "0123456789abcdef", seq: 1 })), env);
  assert.deepEqual(await res.json(), { ok: true, received: 1, new: 1 });
  assert.equal(count(env), 4);
  assert.equal(env.DB.db.prepare("SELECT tokens FROM sessions WHERE id = ? AND seq = 1").get(ID).tokens, 1200);
});

test("one install adds at most DAY_SESSIONS_MAX sessions per server day; a request over it is refused whole", async () => {
  const env = { DB: fakeD1() };
  const many = (from, n, over = {}) => Array.from({ length: n }, (_, i) => rec({ seq: from + i, ...over }));
  assert.deepEqual(await (await post(body(...many(1, 150)), env)).json(), { ok: true, received: 150, new: 150 });
  // the old 150 again plus 100 new: the old ones use no room, but 100 do not fit in 50
  const over = await post(body(...many(1, 100), ...many(151, 100)), env);
  assert.equal(over.status, 429);
  assert.match((await over.json()).error, /^this install's room for today is used up/);
  const wait = Number(over.headers.get("retry-after"));
  assert.ok(wait > 0 && wait <= 86_400, `retry-after ${wait}`);
  assert.equal(count(env), 150);
  // 50 new fit
  assert.deepEqual(await (await post(body(...many(1, 100), ...many(151, 50)), env)).json(), { ok: true, received: 150, new: 50 });
  assert.equal(count(env), DAY_SESSIONS_MAX);
  // a resend only still answers ok; records of an earlier day open no new room
  assert.equal((await post(body(...many(1, 10)), env)).status, 200);
  const yesterday = new Date(Date.now() - 86_400_000).toISOString().slice(0, 10);
  assert.equal((await post(body(...many(500, 10, { day: yesterday })), env)).status, 429);
  // another install has its own room
  assert.deepEqual(await (await post(body(rec({ id: "0123456789abcdef", seq: 1 })), env)).json(), { ok: true, received: 1, new: 1 });
  assert.equal(count(env), DAY_SESSIONS_MAX + 1);
  const room = env.DB.db.prepare("SELECT id, n FROM added_per_day WHERE kind = 'sessions' ORDER BY id").all();
  assert.deepEqual(room.map((r) => [r.id, r.n]), [["*", DAY_SESSIONS_MAX + 1], ["0123456789abcdef", 1], [ID, DAY_SESSIONS_MAX]]);
});

test("all installs together add at most DAY_TOTAL_MAX records a day; past days are forgotten", async () => {
  const env = { DB: fakeD1() };
  const day = new Date().toISOString().slice(0, 10);
  const set = env.DB.db.prepare("INSERT INTO added_per_day (day, id, kind, n) VALUES (?, ?, ?, ?)");
  set.run(day, "*", "sessions", DAY_TOTAL_MAX - 1);
  set.run("2026-01-01", "*", "sessions", 7);
  const full = await post(body(rec({ seq: 1 }), rec({ seq: 2 })), env);
  assert.equal(full.status, 429);
  assert.match((await full.json()).error, /^all installs' room for today is used up/);
  assert.equal(count(env), 0);
  // the /clear records have a total of their own
  assert.equal((await postClears(clears(), env)).status, 200);
  assert.equal((await post(body(rec({ seq: 1 })), env)).status, 200);
  assert.equal((await post(body(rec({ seq: 2, id: "0123456789abcdef" })), env)).status, 429);
  assert.equal(count(env), 1);
  assert.equal(env.DB.db.prepare("SELECT COUNT(*) AS n FROM added_per_day WHERE day < ?").get(day).n, 0);
});

test("requests at the same moment cannot pass the day's room together", async () => {
  const env = { DB: fakeD1() };
  const many = (from, n) => Array.from({ length: n }, (_, i) => rec({ seq: from + i }));
  // 30 requests of 200 new records each, all at once: one install's room is 200
  const res = await Promise.all(Array.from({ length: 30 }, (_, k) => post(body(...many(1 + k * 200, 200)), env)));
  assert.equal(res.filter((r) => r.status === 200).length, 1);
  assert.equal(count(env), DAY_SESSIONS_MAX);
  // the same 200 records from 5 requests at once: stored once, and the room counts them once
  const env2 = { DB: fakeD1() };
  await Promise.all(Array.from({ length: 5 }, () => post(body(...many(1, 100)), env2)));
  assert.equal(count(env2), 100);
  const n = env2.DB.db.prepare("SELECT n FROM added_per_day WHERE id = ? AND kind = 'sessions'").get(ID).n;
  assert.ok(n <= 100, `room taken ${n}`);
});

test("a failed insert gives its room back", async () => {
  const env = { DB: fakeD1() };
  const batch = env.DB.batch.bind(env.DB);
  env.DB.batch = async (stmts) => {
    if (stmts.some((s) => /^INSERT OR IGNORE INTO sessions/.test(s.sql))) throw new Error("D1 over quota");
    return batch(stmts);
  };
  await assert.rejects(post(body(rec({ seq: 1 }), rec({ seq: 2 })), env));
  assert.equal(env.DB.db.prepare("SELECT COALESCE(SUM(n), 0) AS n FROM added_per_day").get().n, 0);
});

test("the running totals match a full count after inserts and deletes", async () => {
  const env = { DB: fakeD1() };
  const ids = ["0123456789abcdef", "fedcba9876543210", ID];
  let seq = 1;
  for (let k = 0; k < 40; k++) {
    const id = ids[k % 3];
    if (k % 2) await post(body(rec({ id, seq: seq++, cycle: k % 4, tokens: k, full_tokens: 2 * k, exact: k % 2 })), env);
    else await postClears(clears({ id, seq: seq++, tokens: 10 + k }), env);
  }
  const db = env.DB.db;
  const scan = () => ({
    installs: db.prepare("SELECT COUNT(*) AS n FROM (SELECT id FROM sessions UNION SELECT id FROM clears)").get().n,
    sessions: db.prepare("SELECT COUNT(*) AS n FROM sessions").get().n,
    cycles: db.prepare("SELECT COUNT(*) AS n FROM (SELECT DISTINCT id, cycle FROM sessions)").get().n,
    tokens_saved: db.prepare("SELECT COALESCE(SUM(tokens), 0) AS n FROM sessions").get().n,
    full_tokens_saved: db.prepare("SELECT COALESCE(SUM(full_tokens), 0) AS n FROM sessions").get().n,
    exact_sessions: db.prepare("SELECT COALESCE(SUM(exact), 0) AS n FROM sessions").get().n,
    clears: db.prepare("SELECT COUNT(*) AS n FROM clears").get().n,
    context_cleared: db.prepare("SELECT COALESCE(SUM(tokens), 0) AS n FROM clears").get().n,
  });
  const kept = () => {
    const { k, ...t } = db.prepare("SELECT * FROM totals").get();
    return t;
  };
  assert.deepEqual(kept(), scan());
  db.exec("DELETE FROM sessions WHERE id = '0123456789abcdef' AND cycle = 1");
  assert.deepEqual(kept(), scan());
  db.exec("DELETE FROM sessions WHERE id = 'fedcba9876543210'; DELETE FROM clears WHERE id = 'fedcba9876543210'");
  assert.deepEqual(kept(), scan());
  // running schema.sql again (after an update) changes nothing, and a first run counts what is there
  db.exec(readFileSync(new URL("../schema.sql", import.meta.url), "utf8"));
  assert.deepEqual(kept(), scan());
  db.exec("DELETE FROM totals");
  db.exec(readFileSync(new URL("../schema.sql", import.meta.url), "utf8"));
  assert.deepEqual(kept(), scan());
});

test("wrong method, content type, JSON and size", async () => {
  const env = { DB: fakeD1() };
  assert.equal((await get("/v1/usage", env)).status, 405);
  assert.equal((await post(body(), env, { "content-type": "text/plain" })).status, 415);
  assert.equal((await post("{not json", env)).status, 400);
  assert.equal((await post("x".repeat(300_000), env)).status, 413);
  assert.equal(count(env), 0);
});

test("rate limit answers 429 and stores nothing", async () => {
  const env = { DB: fakeD1(), RATE: { limit: async () => ({ success: false }) } };
  const res = await post(body(), env);
  assert.equal(res.status, 429);
  assert.equal(count(env), 0);
});

test("the rate limit keys IPv6 on its /64, IPv4 as is", async () => {
  assert.equal(rateKey("203.0.113.7"), "203.0.113.7");
  assert.equal(rateKey(null), "unknown");
  for (const ip of ["2001:db8:a:b:1:2:3:4", "2001:0DB8:a:b::9", "2001:db8:a:b::"]) assert.equal(rateKey(ip), "2001:db8:a:b::/64", ip);
  assert.equal(rateKey("2001:db8::1"), "2001:db8:0:0::/64");
  assert.equal(rateKey("1::2:3:4:5:6:7"), "1:0:2:3::/64");
  const keys = [];
  const env = { DB: fakeD1(), RATE: { limit: async ({ key }) => (keys.push(key), { success: true }) } };
  await post(body(), env, { "cf-connecting-ip": "2001:db8:a:b:ffff::1" });
  assert.deepEqual(keys, ["2001:db8:a:b::/64"]);
});

test("GETs at the same moment share one read; a failing read falls back to the last totals", async () => {
  const env = { DB: fakeD1() };
  let reads = 0;
  let fail = false;
  const prepare = env.DB.prepare.bind(env.DB);
  env.DB.prepare = (sql) => {
    const s = prepare(sql);
    if (!/FROM totals/.test(sql)) return s;
    reads += 1;
    return { ...s, first: async () => { if (fail) throw new Error("D1 over quota"); return s.first(); } };
  };
  await post(body(rec({ tokens: 1000, full_tokens: 9000 })), env);
  const all = await Promise.all(["/v1/stats", "/v1/badge/saved.svg", "/v1/stats"].map((p) => get(p, env)));
  assert.deepEqual(all.map((r) => r.status), [200, 200, 200]);
  assert.equal(reads, 1); // once for the three
  fail = true;
  await post(body(rec({ seq: 2, tokens: 1000, full_tokens: 9000 })), env); // new row: the cache is dropped
  const res = await get("/v1/stats", env);
  assert.equal(res.status, 200);
  assert.equal((await res.json()).sessions, 1); // the last totals, not an error page
});

test("a burst of GETs reads the totals once; a POST with new rows shows at once", async () => {
  const env = { DB: fakeD1() };
  let reads = 0;
  const prepare = env.DB.prepare.bind(env.DB);
  env.DB.prepare = (sql) => {
    if (/FROM totals/.test(sql)) reads += 1;
    return prepare(sql);
  };
  for (const p of ["/v1/stats", "/v1/badge/saved", "/v1/badge/sessions.svg", "/v1/stats"]) {
    assert.equal((await get(p, env)).status, 200, p);
  }
  assert.equal(reads, 1);
  await post(body(rec({ tokens: 1000, full_tokens: 9000 })), env);
  assert.equal((await (await get("/v1/stats", env)).json()).sessions, 1);
  assert.equal(reads, 2);
});

test("stats are totals only", async () => {
  const env = { DB: fakeD1() };
  let res = await get("/v1/stats", env);
  assert.deepEqual(await res.json(), {
    installs: 0, sessions: 0, cycles: 0, tokens_saved: 0, full_tokens_saved: 0, exact_sessions: 0,
    clears: 0, context_cleared: 0,
  });
  const other = "0123456789abcdef";
  await post(body(
    rec({ cycle: 1, tokens: 1000, full_tokens: 9000, exact: 1 }),
    rec({ cycle: 1, tokens: 1000, full_tokens: 9000, exact: 1 }),
    rec({ cycle: 2, tokens: 500, full_tokens: 500, basis: "full", exact: 0 }),
  ), env);
  await post(body(rec({ id: other, cycle: 1, tokens: 300, full_tokens: 4000, exact: 0 })), env);
  res = await get("/v1/stats", env);
  assert.equal(res.status, 200);
  assert.equal(res.headers.get("cache-control"), "public, max-age=300");
  // a third install that only ever sent /clear records still counts as an install
  await postClears(clears({ tokens: 100_000 }, { tokens: 50_000 }), env);
  await postClears(clears({ id: "fedcba9876543210", tokens: 1 }), env);
  res = await get("/v1/stats", env);
  assert.deepEqual(await res.json(), {
    installs: 3,
    sessions: 4,
    cycles: 3, // (ID, 1), (ID, 2), (other, 1)
    tokens_saved: 2800,
    full_tokens_saved: 22500,
    exact_sessions: 2,
    clears: 3,
    context_cleared: 150_001,
  });
  assert.equal((await worker.fetch(new Request("https://x.test/v1/stats", { method: "POST" }), env)).status, 405);
});

test("badges: shields.io endpoint JSON", async () => {
  const env = { DB: fakeD1() };
  await post(body(rec({ tokens: 400_000, full_tokens: 400_000 }), rec({ tokens: 300_000, full_tokens: 300_000 })), env);
  let res = await get("/v1/badge/saved", env);
  assert.equal(res.status, 200);
  assert.equal(res.headers.get("cache-control"), "public, max-age=300");
  assert.deepEqual(await res.json(), {
    schemaVersion: 1, label: "est. tokens saved", message: "700k", color: "brightgreen", cacheSeconds: 300,
  });
  res = await get("/v1/badge/sessions", env);
  assert.deepEqual(await res.json(), {
    schemaVersion: 1, label: "clean sessions", message: "2", color: "blue", cacheSeconds: 300,
  });
  for (const p of ["/v1/badge/", "/v1/badge/toString", "/v1/badge/__proto__", "/v1/badge/saved/x"]) {
    assert.equal((await get(p, env)).status, 404, p);
  }
  res = await worker.fetch(new Request("https://x.test/v1/badge/saved", { method: "POST" }), env);
  assert.equal(res.status, 405);
});

test("badges: SVG images drawn by the Worker itself", async () => {
  const env = { DB: fakeD1() };
  await post(body(rec({ tokens: 1234, full_tokens: 5000 })), env);
  let res = await get("/v1/badge/saved.svg", env);
  assert.equal(res.status, 200);
  assert.equal(res.headers.get("content-type"), "image/svg+xml; charset=utf-8");
  assert.equal(res.headers.get("cache-control"), "public, max-age=300");
  let svg = await res.text();
  assert.match(svg, /^<svg xmlns="http:\/\/www.w3.org\/2000\/svg" width="\d+" height="20"/);
  assert.match(svg, /<title>est. tokens saved: 1.2k<\/title>/);
  assert.match(svg, /fill="#4c1"/);
  svg = await (await get("/v1/badge/sessions.svg", env)).text();
  assert.match(svg, /<title>clean sessions: 1<\/title>/);
  assert.match(svg, /fill="#007ec6"/);
  for (const p of ["/v1/badge/.svg", "/v1/badge/toString.svg", "/v1/badge/saved.svg/x", "/v1/badge/saved.png"]) {
    assert.equal((await get(p, env)).status, 404, p);
  }
  res = await worker.fetch(new Request("https://x.test/v1/badge/saved.svg", { method: "POST" }), env);
  assert.equal(res.status, 405);
  assert.match(badgeSvg("a<b", "&", "#fff"), /<title>a&lt;b: &amp;<\/title>/);
});

test("a good /clear record is accepted; anything else is refused", () => {
  const good = { v: 1, id: ID, seq: 1, day: "2026-11-25", tokens: 85_000 };
  assert.equal(clearError(good, NOW), null);
  for (const [over, err] of [
    [{ v: 2 }, "unsupported record version"],
    [{ id: "ABC" }, "bad id"],
    [{ seq: 0 }, "bad seq"],
    [{ day: "2025-12-31" }, "bad day"],
    [{ day: "2026-10-25" }, "bad day"], // older than DAY_BACK days: would get around the day cap
    [{ tokens: 0 }, "bad tokens"],
    [{ tokens: CLEAR_TOKENS_MAX + 1 }, "bad tokens"],
    [{ tokens: 1.5 }, "bad tokens"],
    [{ tokens: "85000" }, "bad tokens"],
    [{ path: "/home/x" }, "unexpected fields"],
  ]) {
    assert.equal(clearError({ ...good, ...over }, NOW), err, JSON.stringify(over));
  }
  const { tokens, ...noTokens } = good;
  assert.equal(clearError(noTokens, NOW), "unexpected fields");
  // a session record is not a /clear record, and the other way round
  assert.equal(clearError(record(), NOW), "unexpected fields");
  assert.equal(recordError(good, NOW), "unexpected fields");
  assert.equal(parseClears({ schema: 1, clears: [] }).error, "no records");
  assert.equal(parseClears({ schema: 1, sessions: [good] }).error, "unexpected fields");
  assert.equal(parseClears({ schema: 1, clears: [good, { ...good, id: "0123456789abcdef", seq: 2 }] }, NOW).error,
    "one install id per request");
  assert.equal(parseClears({ schema: 1, clears: Array(MAX_SESSIONS + 1).fill(good) }, NOW).error,
    `more than ${MAX_SESSIONS} records`);
});

test("POST /v1/clears stores, resends once, and caps a day", async () => {
  const env = { DB: fakeD1() };
  let res = await postClears(clears({}, { tokens: 120_000 }), env);
  assert.deepEqual(await res.json(), { ok: true, received: 2, new: 2 });
  assert.equal(countClears(env), 2);
  assert.equal(count(env), 0); // nothing lands in sessions
  res = await postClears(clears({}, { tokens: 1 }), env); // resend: stored once, first numbers stay
  assert.deepEqual(await res.json(), { ok: true, received: 2, new: 0 });
  assert.equal(env.DB.db.prepare("SELECT tokens FROM clears WHERE seq = 2").get().tokens, 120_000);
  // a bad record stores nothing
  res = await postClears(clears({ seq: 10 }, { seq: 11, tokens: -1 }), env);
  assert.equal(res.status, 400);
  assert.equal(countClears(env), 2);
  // a session body on the clears endpoint is refused, and the other way round
  assert.equal((await postClears(body(), env)).status, 400);
  assert.equal((await post(clears(), env)).status, 400);
  // the day cap: 2 stored + 200 new is over, 198 new fit
  const many = Array.from({ length: 200 }, (_, i) => ({ seq: 100 + i }));
  assert.equal((await postClears(clears(...many), env)).status, 429);
  assert.equal(countClears(env), 2);
  res = await postClears(clears(...many.slice(2)), env);
  assert.deepEqual(await res.json(), { ok: true, received: 198, new: DAY_CLEARS_MAX - 2 });
  assert.equal(countClears(env), DAY_CLEARS_MAX);
  // method, content type, rate limit
  assert.equal((await get("/v1/clears", env)).status, 405);
  assert.equal((await postClears(clears(), env, { "content-type": "text/plain" })).status, 415);
  const limited = { DB: fakeD1(), RATE: { limit: async () => ({ success: false }) } };
  assert.equal((await postClears(clears(), limited)).status, 429);
  assert.equal(countClears(limited), 0);
});

test("badge: context cleared", async () => {
  const env = { DB: fakeD1() };
  await postClears(clears({ tokens: 1_500_000 }, { tokens: 900_000 }), env);
  let res = await get("/v1/badge/cleared", env);
  assert.deepEqual(await res.json(), {
    schemaVersion: 1, label: "context cleared", message: "2.4M", color: "blueviolet", cacheSeconds: 300,
  });
  res = await get("/v1/badge/cleared.svg", env);
  assert.equal(res.headers.get("content-type"), "image/svg+xml; charset=utf-8");
  const svg = await res.text();
  assert.match(svg, /<title>context cleared: 2.4M<\/title>/);
  assert.match(svg, /fill="#8a2be2"/);
  // the other badges do not count clears
  assert.equal((await (await get("/v1/badge/saved", env)).json()).message, "0");
});

test("short numbers for badges", () => {
  assert.deepEqual([0, 999, 1000, 1234, 99_960, 123_456, 2_712_345, 3e9].map(short),
    ["0", "999", "1k", "1.2k", "100k", "123k", "2.7M", "3B"]);
  assert.equal(short(999_499), "999k");
  assert.equal(short(999_500), "1M");
  assert.equal(short(999_500_000), "1B");
});

test("nothing else is served", async () => {
  const env = { DB: fakeD1() };
  assert.equal((await get("/", env)).status, 200);
  for (const p of ["/admin", "/v1", "/v1/usage/x", "/v2/usage", "/v1/stats/", "/v1/clears/x"]) {
    const res = await get(p, env);
    assert.equal(res.status, 404, p);
    assert.deepEqual(await res.json(), { ok: false, error: "not found" });
  }
});

test("wrangler.toml: rate limiter bound, observability off, the right D1 database", async () => {
  const toml = readFileSync(new URL("../wrangler.toml", import.meta.url), "utf8");
  const block = toml.split("\n").filter((l) => !l.trimStart().startsWith("#")).join("\n");
  assert.match(block, /^name = "cleanup-crew-usage"/m);
  assert.match(block, /\[\[ratelimits\]\]\s*\nname = "RATE"/);
  assert.match(block, /limit = 30\n/);
  assert.match(block, /period = 60\n/);
  assert.match(block, /\[observability\]\s*\nenabled = false/);
  assert.match(block, /binding = "DB"\s*\ndatabase_name = "cleanup-crew-usage"/);
});
