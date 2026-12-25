# Usage receiver (Cloudflare Worker)

The receiving end for cleanupCrew's **opt-in, anonymous** usage counts (sessions after a
`/clean`, and the context each `/clear` dropped). The client only
sends here after the user said yes. No dependencies: plain JavaScript, a D1 database,
nothing else.

After a `/clean`, every following Claude Code session that runs without the removed MCP
servers counts as one saved session. The client sends one record per counted session.

## What it accepts

`POST /v1/usage` with `Content-Type: application/json`, at most 256 KB and 200 records:

```json
{"schema": 1, "sessions": [
  {"v": 1, "id": "7d75b3c23f2e4970", "seq": 12, "day": "2026-11-25", "cycle": 1,
   "servers": 3, "tools": 42, "tokens": 1200, "full_tokens": 18000,
   "basis": "deferred", "exact": 1}
]}
```

- `id`: random install id, 16 lowercase hex characters.
- `seq`: the record's number in the user's local log (1 to 10^9), unique per install.
- `day`: the day of the session, from 30 days ago to tomorrow (UTC). Older days are refused;
  the client drops them before it sends.
- `cycle`: which `/clean` of this install the saving comes from (1 to 10^6).
- `servers`: MCP servers removed in that cycle (1 to 200); `tools`: their tools (0 to 5000).
- `tokens`: tokens saved in this session, what Claude Code would really have loaded (0 to 500,000).
- `full_tokens`: the full tool-definition cost (0 to 2,000,000), never less than `tokens`.
- `basis`: `"deferred"` or `"full"`, how Claude Code would have loaded those tools.
- `exact`: 1 when the tokens were measured with Anthropic's `count_tokens`, 0 when estimated
  from characters.

Validation is a strict whitelist (`src/validate.js`): any other field, a missing field, a
wrong type or an out-of-range number rejects the **whole** request (400) and stores
nothing. Free text (server names, paths, logins) cannot get in.

A record is stored once per (`id`, `seq`), so the client can resend its queue safely. A
resent record changes nothing, also when its numbers differ.

The Worker cannot tell a real record from a made-up one, so the totals are **estimates**.
To keep forged install ids from filling the database, it counts new records per day of its
own clock (UTC), whatever `day` the records carry: one install adds at most 200 sessions a
day, all installs together at most 5,000. A request that would go over is refused whole with
429 and a `retry-after` until midnight UTC; the client keeps its queue and sends it again
later. Resent records do not count. Made-up ids can still fill the day's total room, so a
record is lost only if that goes on every day until the record is 30 days old. The reply:

```json
{"ok": true, "received": 2, "new": 2}
```

### /clear records

`POST /v1/clears`, same limits, one record per `/clear`:

```json
{"schema": 1, "clears": [
  {"v": 1, "id": "7d75b3c23f2e4970", "seq": 13, "day": "2026-11-25", "tokens": 85000}
]}
```

- `id`, `seq`, `day`: as above (`seq` comes from the same local log, so it never repeats).
- `tokens`: the context the conversation had when `/clear` dropped it (1 to 2,000,000): input,
  cache-read, cache-write and output tokens of its last turn, from Claude Code's transcript.

The same strict whitelist, the same (`id`, `seq`) rule and separate caps (200 clears per
install, 5,000 in total, per day) apply. These rows go to their own table, `clears`.

`GET /v1/stats` returns public totals only: `installs` (distinct ids over both tables), `sessions`
(rows), `cycles` (distinct id and cycle), `tokens_saved`, `full_tokens_saved`, `exact_sessions`,
`clears` and `context_cleared`.

`GET /v1/badge/saved.svg` ("est. tokens saved"), `GET /v1/badge/sessions.svg` ("clean
sessions") and `GET /v1/badge/cleared.svg` ("context cleared") draw three of these numbers as
badge images. `GET /v1/badge/saved`, `GET /v1/badge/sessions` and `GET /v1/badge/cleared` give
them in the shields.io endpoint format
(`https://img.shields.io/endpoint?url=<worker>/v1/badge/saved`). Stats and badges are
cached for 300 seconds. Anything else is 404.

## What it keeps and does not keep

Kept: the random install id, the log number, the day, and the counts above. For the caps,
the table `added_per_day` keeps today's number of new records per install id; rows of past
days are deleted.
The table `totals` keeps the running sums behind `/v1/stats` (no ids in it).

Not kept: IP address, headers, user agent, server or tool names, paths, GitHub login. The
code never reads them (the rate limiter uses the IP only as its key), and `observability`
is off in `wrangler.toml`, so Cloudflare keeps no request logs for this Worker. Cloudflare
itself still sees connections as any host does.

## Deploy

```sh
cd worker
npx wrangler login
npx wrangler d1 create cleanup-crew-usage      # prints database_id -> put it in wrangler.toml
npx wrangler d1 execute cleanup-crew-usage --remote --file schema.sql
npx wrangler deploy                            # prints https://cleanup-crew-usage.<you>.workers.dev
```

To keep your account's ids out of git, put the id in `wrangler.local.toml` instead (listed
in the repo's `.gitignore`) and add `--config wrangler.local.toml` to every wrangler command.

Read the numbers yourself:

```sh
npx wrangler d1 execute cleanup-crew-usage --remote --command \
  "SELECT day, COUNT(DISTINCT id) AS installs, COUNT(*) AS sessions, SUM(tokens) AS tokens FROM sessions GROUP BY day ORDER BY day DESC LIMIT 14"
```

Delete one install's data on request. The id is in all three tables (sessions, /clear
records and today's counts), so delete from all three:

```sh
npx wrangler d1 execute cleanup-crew-usage --remote --command \
  "DELETE FROM sessions WHERE id = '<their id>'; DELETE FROM clears WHERE id = '<their id>'; DELETE FROM added_per_day WHERE id = '<their id>'"
```

After an update of the Worker, run `schema.sql` again (the `d1 execute ... --file` line
above) before `wrangler deploy`: it only adds the tables, index and triggers that are missing.
The first run that adds the `totals` table counts the rows already there; from then on the
triggers keep it up to date, also when you delete an install's rows.

The totals are kept for up to 5 minutes per Worker instance, so the badges show it after that.

Rate limit: `wrangler.toml` binds Cloudflare's rate limiter as `RATE`, 30 posts a minute
per IP to `/v1/usage` and `/v1/clears` together and Cloudflare location (the count is approximate). A refused post gets 429, and
the client keeps its queue for the next send. Copy the `[[ratelimits]]` block into your
own deploy config too; without the binding the Worker runs without a limit.

## Test

Node 22.13 or newer (the D1 stand-in is `node:sqlite` running the real `schema.sql`):

```sh
cd worker
npm test
```
