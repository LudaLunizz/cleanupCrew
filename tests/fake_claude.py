#!/usr/bin/env python3
"""Stands in for `claude mcp remove/add-json` in the tests: edits $HOME/.claude.json."""

import json
import os
import sys
from pathlib import Path

path = Path(os.environ["HOME"]) / ".claude.json"
args = sys.argv[1:]
data = json.loads(path.read_text())
with open(Path(os.environ["HOME"]) / "fake-claude.log", "a") as f:
    f.write(json.dumps({"args": args, "cwd": os.getcwd()}) + "\n")
assert args[0] == "mcp", args
scope = args[args.index("-s") + 1]
rest = [a for i, a in enumerate(args[1:], 1) if a != "-s" and args[i - 1] != "-s"]
if scope == "user":
    servers = data.setdefault("mcpServers", {})
else:
    servers = data.setdefault("projects", {}).setdefault(os.getcwd(), {}).setdefault("mcpServers", {})
if rest[0] == "remove":
    if rest[1] not in servers:
        print(f"No MCP server named {rest[1]}", file=sys.stderr)
        sys.exit(1)
    del servers[rest[1]]
elif rest[0] == "add-json":
    servers[rest[1]] = json.loads(rest[2])
path.write_text(json.dumps(data))
