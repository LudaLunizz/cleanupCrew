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
