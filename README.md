# cleanupCrew

[![est. tokens saved](https://cleanup-crew-usage.ludalunizz.workers.dev/v1/badge/saved.svg)](#how-the-count-works)
[![clean sessions](https://cleanup-crew-usage.ludalunizz.workers.dev/v1/badge/sessions.svg)](#how-the-count-works)
[![context cleared](https://cleanup-crew-usage.ludalunizz.workers.dev/v1/badge/cleared.svg)](#clear)

The badges add up the counts of everyone who switched sharing on (`/clean share on`, see [Sharing](#sharing-opt-in)).

`/clean` for Claude Code. It removes the MCP servers you added yourself and counts the tokens
that saves in every session afterwards. It also counts the context every `/clear` drops, and
can move or delete the files of the session `/clear` leaves behind.

Every MCP server you set up puts its tools into every Claude Code session, also when you don't use
them. After a session that needed a few servers, `/clean` takes them all out again in one step and
keeps a record of what they would have cost.

## What /clean does

1. It lists your own MCP servers: user scope, local scope (every project folder), and the servers
   in a project's `.mcp.json`.
2. It skips the names on your keep-list.
3. It starts each remaining server once and asks for its tools (`tools/list`), to measure what the
   server loads into a session.
4. It backs up each definition, then removes it with `claude mcp remove`. Servers from a
   `.mcp.json` are switched off in that project's `.claude/settings.local.json`. The file itself,
   which the whole team shares, is not edited.
5. It starts a new count (a *cycle*) at 0.

`/clean` runs in a hook, so the command and its report cost **0 tokens**: the prompt never
reaches the model.

**Never touched:** Anthropic's claude.ai connectors (Gmail, Drive, Claude Docs and so on), servers
that come with a plugin, servers from `--mcp-config`, and anything an administrator manages. These
are not in your own config files, so `/clean` does not see them and does not count them.

The session you type `/clean` in keeps its servers until Claude Code restarts. That is how Claude
Code works: a running process keeps the servers it started with.

## Commands

| Command | What it does |
|---|---|
| `/clean` | Remove the servers and start a new cycle |
| `/clean dry` | Show what would go and what it costs, change nothing |
| `/clean stats` | The current cycle and the totals |
| `/clean restore` | Put back everything the last `/clean` removed (`/clean restore NAME` for one) |
| `/clean keep NAME` | Never remove this server (`/clean keep` shows the list) |
| `/clean unkeep NAME` | Take it off the keep-list |
| `/clean files off\|move\|delete` | What `/clear` does with the files of the session it leaves (default `off`) |
| `/clean folder PATH` | Where `files move` puts them |
| `/clean share on\|off` | Opt-in anonymous counts for the public badges |

The same commands work in a terminal: `cleanup-crew stats`, `cleanup-crew clean --dry-run`, and so on.

## How the count works

- At `/clean`, cleanupCrew adds up what the removed servers load into **one session**.
- Every later session you **use** (at least one prompt that reaches the model) without them adds
  that amount. Each session counts once, however long it is.
- A session counts only when its Claude Code process started after the `/clean`. An older process
  still has the servers loaded, also after `/clear`.
- The cycle **ends** when MCP comes back:
  - a removed server, or any new server of your own, is set up again for the folder a session
    starts in, or
  - a session calls an MCP tool of a server that is not on the keep-list. That session does not
    count.
- Calling a tool of an Anthropic connector, a plugin, or a keep-listed server does **not** end the
  cycle. Those servers were never removed, so nothing came back.
- The next `/clean` starts a new cycle at 0. `/clean stats` keeps the earlier cycles.

### What one session costs

Claude Code has *tool search*. When it is on (the default), a session loads only the **names** of
MCP tools, and a tool's full definition loads when the tool is used. When it is off, every session
loads every full definition.

cleanupCrew counts **what really loads**. It reads `ENABLE_TOOL_SEARCH` from the environment and
`~/.claude/settings.json`:

- unset or `true`: names only;
- `false`: full definitions;
- `auto:N`: full definitions until they would take more than N% of the context, names after that.

The report shows both numbers. Server instructions are counted in both cases.

The numbers are **estimates**. They are characters ÷ 3.0 (JSON with English text). Anthropic does
not publish the tokenizer, and cleanupCrew does not send your tool definitions anywhere to have them
counted. A count per session also leaves something out: the tools are sent again with every request
in a session, mostly from the prompt cache. So the real saving is larger than the counter shows.

A server that cannot be measured counts as 0, and the report says why. For example, a remote
server that needs a login.

## /clear

`/clear` starts a new conversation, so the next prompt no longer sends the old one along. At
every `/clear`, cleanupCrew reads how big that context was: the input, cache-read, cache-write
and output tokens of the conversation's last turn, as Claude Code logged them in the transcript.
Subagent turns are left out. These are Claude Code's own counts, not an estimate.
`/clean stats` shows how many times you cleared and how many tokens of context that dropped.

That number is called **context cleared**, not "saved": how many more turns the old
conversation would have had is unknown, and each of them would have sent it again.

### noname's /clear

noname starts a new `claude` process for its own `/clear` and stops the old one, so Claude Code
never reports that `/clear`. When noname's clear-files is set to `move`, each session it moves to
its clear folder (`<folder>/<date>_<id>/`) is counted instead, from the moved transcript, at the
next prompt or session start. With noname on `off` or `delete` nothing is left to read, and
`/clean stats` says those clears are not counted. The first look only remembers what is already in
the folder: clears from before cleanupCrew watched are not counted. Folders older than 7 days are
not looked at.

### The files of the session you leave

Claude Code keeps every session on disk: the transcript `projects/<folder>/<id>.jsonl`, its tool
results and subagents in `projects/<folder>/<id>/`, and `file-history/<id>`, `session-env/<id>`,
`tasks/<id>`, `todos/<id>*`, `debug/<id>*` and `plans/*<id>*`. With `/clean files move` they go to
one folder per session, `<folder>/<date>_<id>/`, with the same layout as under `~/.claude`, so a
session can be put back by copying it back. With `/clean files delete` they are removed. The
default is `off`: nothing moves until you switch it on. Memory files and other sessions are
never touched.

A moved or deleted session no longer shows in `/resume`. This saves disk space and keeps
`/resume` short; it does not save tokens, because old sessions never load into a new one.

The move runs in a separate process a moment after the `/clear`, so a slow or unplugged drive
never holds up Claude Code. What it did is in `log.txt`. Only a real `/clear` triggers it, not
quitting or `/exit`. Front ends that start a new `claude` process for their own `/clear` (such as
noname, which has the same option built in) do not trigger the move either; noname moves its own.

## Install

Needs Python 3.11+ (standard library only), Claude Code, Linux or macOS.

```sh
git clone https://github.com/LudaLunizz/cleanupCrew
cd cleanupCrew
./bin/cleanup-crew install
```

`install` copies the program to `~/.local/bin/cleanup-crew`. It writes the `/clean` command to
`~/.claude/commands/clean.md` and adds four hooks to `~/.claude/settings.json`: UserPromptSubmit,
SessionStart, SessionEnd (which also handles `/clear`), and PostToolUse for `mcp__*` tools. Your own hooks stay as they are.
Before the change, `settings.json` is backed up as `settings.json.bak-cleanup-crew`. Restart
Claude Code afterwards.

If you keep some servers for one project, put them on the keep-list first:

```sh
cleanup-crew keep my-cad-server my-cad-server-live
cleanup-crew clean --dry-run
```

`cleanup-crew uninstall` removes the hooks and the command. Your counts stay.

## Files

| Path | What |
|---|---|
| `~/.config/cleanup-crew/config.toml` | keep-list, sharing on/off, badge address, `/clear` files and folder |
| `~/.local/share/cleanup-crew/state.json` | the current cycle, earlier cycles, records waiting to be sent |
| `~/.local/share/cleanup-crew/removed/<time>/` | every definition `/clean` removed (what `restore` uses) |
| `~/.local/share/cleanup-crew/usage.jsonl` | one line per counted session and per `/clear` |
| `~/.local/share/cleanup-crew/cleared-sessions/` | where `/clean files move` puts sessions, unless you set a folder |
| `~/.local/share/cleanup-crew/log.txt` | what was removed, restored, and why a cycle ended |

`XDG_CONFIG_HOME`, `XDG_DATA_HOME` and `CLAUDE_CONFIG_DIR` are respected.

## Sharing (opt-in)

The public Worker is `https://cleanup-crew-usage.ludalunizz.workers.dev`; put it in `config.toml` (`[usage] url`) and run `/clean share on`. With sharing on and a Worker address in `config.toml`, cleanupCrew sends one anonymous
record per counted session to the Worker in [`worker/`](worker/README.md). A record holds a random
install id, the day, the cycle number, how many servers and tools were removed, and the token
numbers. A `/clear` sends one record too: the install id, a log number, the day and the tokens
of context cleared, to its own endpoint and badge (**context cleared**, next to **est. tokens
saved**). Records hold no server names, paths, session ids or logins. The Worker only accepts
exactly those fields.
Records are sent at the start of a later session, after their own session has ended, in a
background process, so Claude Code never waits for it. That send runs at most **once a day**; the
records in between wait in `state.json` and go together. To send at every session start instead,
set `every = "change"` under `[usage]` in `config.toml`. `/clean send` always sends at once. `cleanup-crew send --dry-run` prints the
exact body.

## Development

```sh
python3 -m unittest discover -s tests       # bin/cleanup-crew, with a fake claude and fake MCP servers
cd worker && npm test                       # the Worker, on node:sqlite
```

## License

MIT
