//! A tiny stdio MCP server for the tests. argv[1] = number of tools; prints a log line first.
use serde_json::{json, Value};
use std::io::{BufRead, Write};

fn main() {
    let n: usize = std::env::args().nth(1).and_then(|a| a.parse().ok()).unwrap_or(3);
    println!("starting fake server (a log line on stdout, as some servers do)");
    let tools: Vec<Value> = (0..n)
        .map(|i| {
            json!({
                "name": format!("tool_{i}"),
                "description": format!("Does thing number {i} with a fairly long description to count."),
                "inputSchema": {"type": "object", "properties": {"path": {"type": "string"}}, "required": ["path"]},
            })
        })
        .collect();
    let mut out = std::io::stdout();
    for line in std::io::stdin().lock().lines() {
        let msg: Value = serde_json::from_str(&line.unwrap()).unwrap();
        let Some(id) = msg.get("id") else { continue };
        let result = match msg["method"].as_str().unwrap() {
            "initialize" => json!({"protocolVersion": "2025-06-18", "capabilities": {"tools": {}},
                                    "serverInfo": {"name": "fake", "version": "1"}, "instructions": "Use these tools well."}),
            "tools/list" => {
                // two pages, to test nextCursor
                let half = tools.len() / 2;
                if msg["params"]["cursor"].is_string() {
                    json!({"tools": tools[half..]})
                } else {
                    json!({"tools": tools[..half], "nextCursor": "p2"})
                }
            }
            _ => json!({}),
        };
        writeln!(out, "{}", json!({"jsonrpc": "2.0", "id": id, "result": result})).unwrap();
        out.flush().unwrap();
    }
}
