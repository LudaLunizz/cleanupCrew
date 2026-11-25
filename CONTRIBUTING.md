# Contributing

Issues and pull requests are welcome. This file is the setup and the exact
commands; the [README](README.md) says what cleanupCrew does.

## Setup

| Path | What |
|---|---|
| `bin/cleanup-crew` | the whole program: /clean, the hooks, install (Python 3.11+, standard library only) |
| `tests/` | unittest suite with a fake `claude` CLI and fake MCP servers; never touches your real config |
| `worker/` | the opt-in usage receiver (Cloudflare Worker + D1, plain JavaScript) |

Needed: Python 3.11+, Node 22.13+ for the Worker tests. Nothing to install.

## Before you open a pull request

These are what CI runs (`.github/workflows/`):

```sh
python3 -W error::ResourceWarning -m unittest discover -s tests -v
cd worker && npm test
```

## Conventions

- **GitHub Actions are pinned to a full commit SHA** with the version in a
  comment; Dependabot proposes updates.

## Issues and pull requests

Open an issue first for anything beyond a typo, saying what you want and why.
Work on a branch named `<issue number>-short-name`, and start the pull request
description with `Closes #<number>`. Wait for CI to be green; the maintainer
merges with a rebase (linear history).
