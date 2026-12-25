//! Stands in for `claude mcp remove/add-json` in the tests: edits $HOME/.claude.json.
use serde_json::{json, Value};
use std::io::Write;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let home = std::env::var("HOME").unwrap();
    let path = format!("{home}/.claude.json");
    let mut data: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    let cwd = std::env::current_dir().unwrap().to_string_lossy().into_owned();
    let mut log = std::fs::OpenOptions::new().create(true).append(true).open(format!("{home}/fake-claude.log")).unwrap();
    writeln!(log, "{}", json!({"args": args, "cwd": cwd})).unwrap();
    assert_eq!(args[0], "mcp", "{args:?}");
    let at = args.iter().position(|a| a == "-s").unwrap();
    let scope = args[at + 1].clone();
    let rest: Vec<&String> = args.iter().enumerate().skip(1).filter(|(i, a)| *a != "-s" && args[*i - 1] != "-s").map(|(_, a)| a).collect();
    let servers = if scope == "user" {
        &mut data["mcpServers"]
    } else {
        &mut data["projects"][cwd.as_str()]["mcpServers"]
    };
    if servers.is_null() {
        *servers = json!({});
    }
    match rest[0].as_str() {
        "remove" => {
            if servers.as_object_mut().unwrap().remove(rest[1].as_str()).is_none() {
                eprintln!("No MCP server named {}", rest[1]);
                std::process::exit(1);
            }
        }
        "add-json" => {
            let mut text = rest[2].clone();
            if text == "-" {
                text.clear();
                std::io::Read::read_to_string(&mut std::io::stdin(), &mut text).unwrap();
            }
            servers[rest[1].as_str()] = serde_json::from_str(&text).unwrap();
        }
        _ => {}
    }
    std::fs::write(path, data.to_string()).unwrap();
}
