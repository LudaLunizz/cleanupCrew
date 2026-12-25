# Contributing

Issues and pull requests are welcome. This file is the setup and the exact
commands; the [README](README.md) says what cleanupCrew does.

## Setup

| Path | What |
|---|---|
| `src/` | the whole program: /clean, the hooks, install (Rust; unit tests in `src/tests.rs`) |
| `tests/cli.rs`, `examples/` | end-to-end tests of the real binary with a fake `claude` CLI and fake MCP servers (`examples/`); never touches your real config |
| `worker/` | the opt-in usage receiver (Cloudflare Worker + D1, plain JavaScript) |

Needed: Rust 1.89+ (`cargo`), Node 22.13+ for the Worker tests and for the check of the usage payload against `worker/src/validate.js` (that test fails without `node`).

## Before you open a pull request

These are what CI runs (`.github/workflows/`):

```sh
cargo test --locked
cargo clippy --all-targets --locked -- -D warnings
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
