# Security policy

## Reporting a vulnerability

Please report it **privately**, not in a public issue.

Go to the **Security** tab of this repository, choose **Report a vulnerability**, and fill in the form. Only you and the maintainer can see the report.

Can't use the form (for example in a private repository)? Write to hello@ludalunizz.com instead, with "Security" in the subject.

Please include:

- what happens and why you think it is a security problem,
- the steps to reproduce it,
- the cleanupCrew version (the commit or release) and your system.

You will get an acknowledgement as soon as I see the report. For a verified problem I aim to have a fix released within about 90 days, and I will tell you if it will take longer. If you want to be credited in the release notes, say so.

## Supported versions

Only the latest release (or the latest `main`, while there is no release) gets security fixes.

## What is in scope

- `cleanup-crew` (the Rust binary, `src/`) reads `~/.claude.json` and the Claude Code settings files, and changes them through `claude mcp remove` / `claude mcp add-json`, `settings.local.json` of a project (`disabledMcpjsonServers`) and, on `install`, `~/.claude/settings.json` (hooks).
- It starts every MCP server it removes once, with that server's own command, arguments, environment and headers from your config, to ask for its tools. A project `.mcp.json` server is only started when you approved it in Claude Code.
- It keeps backups of removed server definitions in `~/.local/share/cleanup-crew/removed/`. These can hold the same secrets as your config (API keys in `env` or `headers`); they are readable only by you (mode 600).
- With sharing on, it posts anonymous records to the Worker address in `config.toml`.
- `worker/`: input validation, the daily cap and anything that would let a request store more than the documented numbers.

## What is not a vulnerability by itself

- Starting a removed server runs whatever command your config names: that is the same command Claude Code runs every session.
- The Worker cannot tell a real record from a made-up one, so the public totals are estimates.
- The token numbers are estimates (characters / 3.0), not counted by Anthropic.

## Disclosure

Please give me the time above before you publish details. When a fix is released I will publish a GitHub security advisory that names the affected versions.
