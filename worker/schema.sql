-- One row per counted session: a Claude Code session that ran without the MCP servers a
-- /clean removed. Kept: a random install id, the session's number in the user's local log,
-- the day, and counts (servers, tools, tokens). Not kept: server names, tool names, paths,
-- IP addresses, headers, user agent, GitHub login.
-- (id, seq) is the key, so a record that is sent twice is stored once.
CREATE TABLE IF NOT EXISTS sessions (
  id          TEXT NOT NULL,    -- random install id (16 hex)
  seq         INTEGER NOT NULL, -- the record's number in the user's local log
  day         TEXT NOT NULL,    -- YYYY-MM-DD, day of the session
  cycle       INTEGER NOT NULL, -- which /clean of this install the saving comes from
  servers     INTEGER NOT NULL, -- MCP servers removed in that cycle
  tools       INTEGER NOT NULL, -- tools those servers had
  tokens      INTEGER NOT NULL, -- tokens saved in this session (what Claude Code would have loaded)
  full_tokens INTEGER NOT NULL, -- the full tool-definition cost, >= tokens
  basis       TEXT NOT NULL,    -- 'deferred' or 'full': how Claude Code would have loaded the tools
  exact       INTEGER NOT NULL, -- 1 = measured with count_tokens, 0 = estimated from characters
  PRIMARY KEY (id, seq)
);
CREATE INDEX IF NOT EXISTS sessions_id_day ON sessions (id, day);
CREATE INDEX IF NOT EXISTS sessions_day ON sessions (day);

-- One row per /clear: the context (tokens) the conversation had when /clear dropped it, from
-- Claude Code's own counts in the transcript. Kept: install id, log number, day, tokens.
CREATE TABLE IF NOT EXISTS clears (
  id     TEXT NOT NULL,    -- random install id (16 hex), the same as in sessions
  seq    INTEGER NOT NULL, -- the record's number in the user's local log
  day    TEXT NOT NULL,    -- YYYY-MM-DD, day of the /clear
  tokens INTEGER NOT NULL, -- context cleared: input + cache read + cache write + output of the last turn
  PRIMARY KEY (id, seq)
);
CREATE INDEX IF NOT EXISTS clears_id_day ON clears (id, day);

-- New records per server day (UTC), per install (id) and for all installs together (id '*'),
-- so the Worker can refuse a request over the day's room. Rows of past days are deleted.
CREATE TABLE IF NOT EXISTS added_per_day (
  day  TEXT NOT NULL,    -- YYYY-MM-DD, the server's day the records came in
  id   TEXT NOT NULL,    -- random install id (16 hex), or '*' for all installs together
  kind TEXT NOT NULL,    -- 'sessions' or 'clears'
  n    INTEGER NOT NULL, -- records stored
  PRIMARY KEY (day, id, kind)
);

-- Running totals for GET /v1/stats and the badges: one row read, not three scans of every
-- row (those would use up D1's daily read quota once the tables grow). The triggers below keep
-- it right on every insert and delete (rows are never updated). installs = distinct ids over
-- both tables, cycles = distinct (id, cycle).
CREATE INDEX IF NOT EXISTS sessions_id_cycle ON sessions (id, cycle);
CREATE TABLE IF NOT EXISTS totals (
  k                 INTEGER PRIMARY KEY CHECK (k = 1),
  installs          INTEGER NOT NULL,
  sessions          INTEGER NOT NULL,
  cycles            INTEGER NOT NULL,
  tokens_saved      INTEGER NOT NULL,
  full_tokens_saved INTEGER NOT NULL,
  exact_sessions    INTEGER NOT NULL,
  clears            INTEGER NOT NULL,
  context_cleared   INTEGER NOT NULL
);
-- First run: count the rows there already. Once the row exists this does nothing.
INSERT OR IGNORE INTO totals SELECT 1,
  (SELECT COUNT(*) FROM (SELECT id FROM sessions UNION SELECT id FROM clears)),
  (SELECT COUNT(*) FROM sessions),
  (SELECT COUNT(*) FROM (SELECT DISTINCT id, cycle FROM sessions)),
  (SELECT COALESCE(SUM(tokens), 0) FROM sessions),
  (SELECT COALESCE(SUM(full_tokens), 0) FROM sessions),
  (SELECT COALESCE(SUM(exact), 0) FROM sessions),
  (SELECT COUNT(*) FROM clears),
  (SELECT COALESCE(SUM(tokens), 0) FROM clears);

CREATE TRIGGER IF NOT EXISTS sessions_add AFTER INSERT ON sessions BEGIN
  UPDATE totals SET
    installs = installs + (NOT EXISTS (SELECT 1 FROM sessions WHERE id = NEW.id AND seq <> NEW.seq)
                           AND NOT EXISTS (SELECT 1 FROM clears WHERE id = NEW.id)),
    sessions = sessions + 1,
    cycles = cycles + (NOT EXISTS (SELECT 1 FROM sessions WHERE id = NEW.id AND cycle = NEW.cycle AND seq <> NEW.seq)),
    tokens_saved = tokens_saved + NEW.tokens,
    full_tokens_saved = full_tokens_saved + NEW.full_tokens,
    exact_sessions = exact_sessions + NEW.exact
  WHERE k = 1;
END;
CREATE TRIGGER IF NOT EXISTS sessions_drop AFTER DELETE ON sessions BEGIN
  UPDATE totals SET
    installs = installs - (NOT EXISTS (SELECT 1 FROM sessions WHERE id = OLD.id)
                           AND NOT EXISTS (SELECT 1 FROM clears WHERE id = OLD.id)),
    sessions = sessions - 1,
    cycles = cycles - (NOT EXISTS (SELECT 1 FROM sessions WHERE id = OLD.id AND cycle = OLD.cycle)),
    tokens_saved = tokens_saved - OLD.tokens,
    full_tokens_saved = full_tokens_saved - OLD.full_tokens,
    exact_sessions = exact_sessions - OLD.exact
  WHERE k = 1;
END;
CREATE TRIGGER IF NOT EXISTS clears_add AFTER INSERT ON clears BEGIN
  UPDATE totals SET
    installs = installs + (NOT EXISTS (SELECT 1 FROM clears WHERE id = NEW.id AND seq <> NEW.seq)
                           AND NOT EXISTS (SELECT 1 FROM sessions WHERE id = NEW.id)),
    clears = clears + 1,
    context_cleared = context_cleared + NEW.tokens
  WHERE k = 1;
END;
CREATE TRIGGER IF NOT EXISTS clears_drop AFTER DELETE ON clears BEGIN
  UPDATE totals SET
    installs = installs - (NOT EXISTS (SELECT 1 FROM clears WHERE id = OLD.id)
                           AND NOT EXISTS (SELECT 1 FROM sessions WHERE id = OLD.id)),
    clears = clears - 1,
    context_cleared = context_cleared - OLD.tokens
  WHERE k = 1;
END;
