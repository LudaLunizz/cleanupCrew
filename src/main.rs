//! cleanup-crew: /clean for Claude Code.
//!
//! /clean removes your own MCP servers (user and local scope; servers from a project's .mcp.json
//! are switched off, the file is not edited), except the names on your keep-list. Anthropic's
//! claude.ai connectors and servers that come with plugins are never touched. Every removed
//! definition is backed up first; `/clean restore` puts it back.
//!
//! See the README for how the count works.

mod builds;
mod clean;
mod core;
mod counting;
mod hooks;
mod mcp;
mod servers;
mod usage;

#[cfg(test)]
mod tests;

use crate::core::*;

const HELP: &str = "cleanup-crew: /clean for Claude Code.

/clean removes your own MCP servers (user and local scope; servers from a project's .mcp.json
are switched off, the file is not edited), except the names on your keep-list. Anthropic's
claude.ai connectors and servers that come with plugins are never touched. Every removed
definition is backed up first; `/clean restore` puts it back.

At /clean the removed servers are started once and asked for their tools (tools/list), so
the tool knows what they would have loaded into each session. From then on every session that
is used without them counts as saved. The count (a \"cycle\") ends when MCP comes back: a
removed or new server is configured again, or a session calls an MCP tool that is not on the
keep-list. The next /clean starts a new cycle from 0.

At every /clear it also reads how much context the conversation had (Claude Code's own token
counts in the transcript): that is what /clear drops. If you switch it on, it then moves or
deletes the files of the session /clear left (off by default). noname's own /clear restarts
claude, so Claude Code never reports it; with noname's clear-files on `move`, each session it
moves to its clear folder is counted instead (at the next prompt or session start).

Leftover build files: a hook notes every build Claude runs (cargo, npm, pnpm, yarn, bun, gradle,
zig, cmake) and where its files went, and the folders you pick are searched for build folders.
`/clean builds` lists what is left over (project folder gone, or unused for N days; inside cargo
folders that stay: old incremental data and older copies of a crate); nothing is deleted until
you confirm with `/clean builds delete`. Folders in use by a running build are never touched.

Commands (also as /clean <command> inside Claude Code, where they cost 0 tokens):
  clean [--dry-run]       remove the servers, start a new cycle
  stats                   the current cycle and the totals
  restore [NAME|all]      put the servers of the last /clean back (all, or one by name)
  keep [NAME...]          show the keep-list, or add names to it
  unkeep NAME...          take names off the keep-list
  files [off|move|delete] what /clear does with the files of the session it leaves
  folder [PATH]           where `files move` puts them
  share on|off            opt-in anonymous usage counts for the public badges
  send [--dry-run]        send the queued usage counts now
  builds [delete]         list leftover build files (delete: delete that list)
  builds folder [PATH]    pick a folder your build files are in (unfolder PATH: take it off)
  builds days [N]         build files unused N days count as left over (default 14)
  builds tracked          the builds the hook noted
  install | uninstall     set up / remove the /clean command and the hooks
  hook EVENT              hook entry point (prompt, session-start, session-end, tool-use, bash)
  sweep SESSION_ID        move or delete one session's files now (what /clear runs)

One static binary. Linux and macOS.";

fn run(argv: &[String]) -> Res<i32> {
    let Some(cmd) = argv.first().map(String::as_str) else {
        println!("{HELP}");
        return Ok(0);
    };
    let rest = &argv[1..];
    match cmd {
        "-h" | "--help" | "help" => println!("{HELP}"),
        "-V" | "--version" => println!("cleanup-crew {VERSION}"),
        "hook" => return Ok(hooks::hook(rest.first().map(String::as_str).unwrap_or(""))),
        "install" | "uninstall" => println!("{}", hooks::do_install(cmd == "uninstall")?),
        "sweep" => {
            if rest.first().is_none_or(|s| !counting::valid_sid(s)) {
                println!("cleanup-crew sweep SESSION_ID");
                return Ok(2);
            }
            println!("{}", clean::do_sweep(&rest[0], rest.iter().any(|a| a == "--wait"))?);
        }
        "send" if rest.iter().any(|a| a == "--quiet") => {
            usage::do_send(/* dry_run = */ false)?;
        }
        "clean" => println!("{}", clean::do_clean("", rest.iter().any(|a| a == "--dry-run" || a == "dry"))?),
        _ => println!("{}", hooks::handle_command(argv, "")?),
    }
    Ok(0)
}

fn main() {
    // lossy, not args(): that panics on a path that is not UTF-8
    let argv: Vec<String> = std::env::args_os().skip(1).map(|a| a.to_string_lossy().into_owned()).collect();
    match run(&argv) {
        Ok(code) => std::process::exit(code),
        Err(e) => {
            eprintln!("cleanup-crew: {e}");
            std::process::exit(1);
        }
    }
}
