#!/usr/bin/env python3
"""A tiny stdio MCP server for the tests. argv[1] = number of tools; prints a log line first."""

import json
import sys

N = int(sys.argv[1]) if len(sys.argv) > 1 else 3
print("starting fake server (a log line on stdout, as some servers do)", flush=True)
TOOLS = [
    {
        "name": f"tool_{i}",
        "description": f"Does thing number {i} with a fairly long description to count.",
        "inputSchema": {"type": "object", "properties": {"path": {"type": "string"}}, "required": ["path"]},
    }
    for i in range(N)
]
for line in sys.stdin:
    msg = json.loads(line)
    if "id" not in msg:
        continue
    if msg["method"] == "initialize":
        result = {"protocolVersion": "2025-06-18", "capabilities": {"tools": {}},
                  "serverInfo": {"name": "fake", "version": "1"}, "instructions": "Use these tools well."}
    elif msg["method"] == "tools/list":
        # two pages, to test nextCursor
        cursor = (msg.get("params") or {}).get("cursor")
        half = len(TOOLS) // 2
        result = {"tools": TOOLS[half:]} if cursor else {"tools": TOOLS[:half], "nextCursor": "p2"}
    else:
        result = {}
    print(json.dumps({"jsonrpc": "2.0", "id": msg["id"], "result": result}), flush=True)
