// Strict validation of the anonymous usage records cleanupCrew sends. Only these numbers
// are accepted; any other key, any string that is not the expected shape, and any
// out-of-range number makes the whole request fail, so free text (server names, paths,
// logins) can never be stored.
//
// One record = one Claude Code session that ran without the MCP servers a /clean removed.
// `tokens` is what that session would really have loaded for those servers' tools;
// `full_tokens` is the full tool-definition cost, never less than `tokens`.

export const SCHEMA = 1; // request version (`schema`)
export const VERSION = 1; // record version (`v`)
export const MAX_SESSIONS = 200; // records per request
export const MAX_BODY = 262144; // bytes per request
export const DAY_SESSIONS_MAX = 200; // sessions one install may add per day
export const DAY_CLEARS_MAX = 200; // /clear records one install may add per day
// Records of one kind all installs together may add per day. A new install id costs nothing,
// so this is what keeps D1's daily write quota (100,000 rows on the free plan) safe: a record
// writes 4 to 6 rows with its indexes and the running totals (10,000 records: at most 60,000).
export const DAY_TOTAL_MAX = 5000;
export const CLEAR_TOKENS_MAX = 2_000_000; // context of one conversation: no context window is bigger

const KEYS = ["basis", "cycle", "day", "exact", "full_tokens", "id", "seq", "servers", "tokens", "tools", "v"];
const SEQ_MAX = 1_000_000_000;
const CYCLE_MAX = 1_000_000;
const SERVERS_MAX = 200;
const TOOLS_MAX = 5000;
const TOKENS_MAX = 500_000; // tokens saved in one session: they feed the public totals
const FULL_TOKENS_MAX = 2_000_000;
const BASES = ["deferred", "full"];
const DAY_FIRST = Date.UTC(2026, 0, 1);
const DAY_SLACK = 86_400_000; // today + 1 (UTC): clocks and time zones
// Older records are refused: the totals are about recent use. The client drops them before it sends.
export const DAY_BACK = 30;

const isObject = (v) => v !== null && typeof v === "object" && !Array.isArray(v);
const isInt = (v, min, max) => Number.isSafeInteger(v) && v >= min && v <= max;
const sameKeys = (obj, keys) => {
  const have = Object.keys(obj).sort();
  return have.length === keys.length && have.every((k, i) => k === keys[i]);
};

function validDay(s, now) {
  if (typeof s !== "string" || !/^\d{4}-\d{2}-\d{2}$/.test(s)) return false;
  const t = Date.parse(`${s}T00:00:00Z`);
  if (Number.isNaN(t) || new Date(t).toISOString().slice(0, 10) !== s) return false;
  const today = Date.UTC(new Date(now).getUTCFullYear(), new Date(now).getUTCMonth(), new Date(now).getUTCDate());
  return t >= Math.max(DAY_FIRST, today - DAY_BACK * 86_400_000) && t <= today + DAY_SLACK;
}

/** One record -> error text, or null when it is fine. */
export function recordError(rec, now = Date.now()) {
  if (!isObject(rec) || !sameKeys(rec, KEYS)) return "unexpected fields";
  if (rec.v !== VERSION) return "unsupported record version";
  if (typeof rec.id !== "string" || !/^[0-9a-f]{16}$/.test(rec.id)) return "bad id";
  if (!isInt(rec.seq, 1, SEQ_MAX)) return "bad seq";
  if (!validDay(rec.day, now)) return "bad day";
  if (!isInt(rec.cycle, 1, CYCLE_MAX)) return "bad cycle";
  if (!isInt(rec.servers, 1, SERVERS_MAX)) return "bad servers";
  if (!isInt(rec.tools, 0, TOOLS_MAX)) return "bad tools";
  if (!isInt(rec.tokens, 0, TOKENS_MAX)) return "bad tokens";
  if (!isInt(rec.full_tokens, 0, FULL_TOKENS_MAX)) return "bad full_tokens";
  if (rec.tokens > rec.full_tokens) return "tokens more than full_tokens";
  if (!BASES.includes(rec.basis)) return "bad basis";
  if (rec.exact !== 0 && rec.exact !== 1) return "bad exact";
  return null;
}

// One /clear record = the context one conversation had when /clear dropped it.
const CLEAR_KEYS = ["day", "id", "seq", "tokens", "v"];

/** One /clear record -> error text, or null when it is fine. */
export function clearError(rec, now = Date.now()) {
  if (!isObject(rec) || !sameKeys(rec, CLEAR_KEYS)) return "unexpected fields";
  if (rec.v !== VERSION) return "unsupported record version";
  if (typeof rec.id !== "string" || !/^[0-9a-f]{16}$/.test(rec.id)) return "bad id";
  if (!isInt(rec.seq, 1, SEQ_MAX)) return "bad seq";
  if (!validDay(rec.day, now)) return "bad day";
  if (!isInt(rec.tokens, 1, CLEAR_TOKENS_MAX)) return "bad tokens";
  return null;
}

/** The /v1/clears request body (parsed JSON) -> {rows} or {error}. */
export function parseClears(body, now = Date.now()) {
  if (!isObject(body) || !sameKeys(body, ["clears", "schema"])) return { error: "unexpected fields" };
  if (body.schema !== SCHEMA) return { error: "unsupported schema" };
  if (!Array.isArray(body.clears) || body.clears.length === 0) return { error: "no records" };
  if (body.clears.length > MAX_SESSIONS) return { error: `more than ${MAX_SESSIONS} records` };
  const rows = [];
  for (const [i, rec] of body.clears.entries()) {
    const err = clearError(rec, now);
    if (err) return { error: `record ${i}: ${err}` };
    if (rec.id !== body.clears[0].id) return { error: "one install id per request" };
    rows.push({ id: rec.id, seq: rec.seq, day: rec.day, tokens: rec.tokens });
  }
  return { rows };
}

/** The request body (parsed JSON) -> {rows} or {error}. */
export function parsePayload(body, now = Date.now()) {
  if (!isObject(body) || !sameKeys(body, ["schema", "sessions"])) return { error: "unexpected fields" };
  if (body.schema !== SCHEMA) return { error: "unsupported schema" };
  if (!Array.isArray(body.sessions) || body.sessions.length === 0) return { error: "no records" };
  if (body.sessions.length > MAX_SESSIONS) return { error: `more than ${MAX_SESSIONS} records` };
  const rows = [];
  for (const [i, rec] of body.sessions.entries()) {
    const err = recordError(rec, now);
    if (err) return { error: `record ${i}: ${err}` };
    // The client only ever sends its own install id: one id per request keeps a forged request
    // from costing a D1 read per made-up id.
    if (rec.id !== body.sessions[0].id) return { error: "one install id per request" };
    rows.push({
      id: rec.id,
      seq: rec.seq,
      day: rec.day,
      cycle: rec.cycle,
      servers: rec.servers,
      tools: rec.tools,
      tokens: rec.tokens,
      full_tokens: rec.full_tokens,
      basis: rec.basis,
      exact: rec.exact,
    });
  }
  return { rows };
}
