//! Unit tests of the parts that need no process, disk or network.

use crate::builds::*;
use crate::core::*;
use crate::counting::{context_size, etime_seconds, valid_sid};
use crate::mcp::{cost_of, origin, sse_events};
use crate::servers::{expand_str, norm, protected_tool};
use serde_json::json;
use std::io::Cursor;

#[test]
fn fmt_and_gib_move_up_a_unit_when_they_round_up() {
    let f: Vec<String> = [5, 999, 1234, 9_949, 9_990, 10_000, 12_345, 999_499, 999_500, 999_999, 2_500_000].into_iter().map(fmt).collect();
    assert_eq!(f, ["5", "999", "1.2k", "9.9k", "10k", "10k", "12k", "999k", "1.0M", "1.0M", "2.5M"]);
    let g: Vec<String> = [0, 1024, (1 << 20) - 1, 1 << 20, (1 << 30) - 1, 1 << 30, 3 << 30].into_iter().map(gib).collect();
    assert_eq!(g, ["0 kB", "1 kB", "1 MB", "1 MB", "1.0 GB", "1.0 GB", "3.0 GB"]);
}

#[test]
fn cost_math() {
    let tools = [json!({"name": "a", "description": "d".repeat(300), "inputSchema": {"type": "object"}})];
    let c = cost_of("srv", &tools, "");
    assert_eq!(c.names, round_i("mcp__srv__a\n".len() as f64 / CHARS_PER_TOKEN));
    assert!(c.full > 100);
    // an empty schema and a missing description are replaced as the full definition does
    let odd = cost_of("srv", &[json!({"name": "x", "inputSchema": {}})], "");
    assert_eq!(odd.tools, 1);
    // characters, not bytes: the same text in a multi-byte script costs the same
    assert_eq!(cost_of("s", &[], &"é".repeat(30)).names, 10);
}

#[test]
fn names_expansion_and_ids() {
    assert_eq!(norm("my server.v2"), "my_server_v2");
    assert!(protected_tool("claude_ai_Gmail", &[]) && protected_tool("plugin_foo_bar", &[]) && protected_tool("ide", &[]));
    assert!(protected_tool("my_server", &["my server".to_string()]) && !protected_tool("other", &["x".to_string()]));
    std::env::set_var("CC_TEST_SET", "v");
    assert_eq!(expand_str("${CC_TEST_SET}/${CC_TEST_UNSET:-dflt}/${CC_TEST_UNSET}/$x"), "v/dflt//$x");
    assert!(valid_sid("abcdef12-3456") && !valid_sid("../etc/passwd") && !valid_sid("abc"));
}

#[test]
fn ps_etime() {
    assert_eq!(etime_seconds("00:05"), Some(5));
    assert_eq!(etime_seconds("01:02:03"), Some(3723));
    assert_eq!(etime_seconds("2-03:04:05"), Some(((2 * 24 + 3) * 60 + 4) * 60 + 5));
    assert_eq!(etime_seconds("nonsense"), None);
}

#[test]
fn paths_are_normalised_like_os_path() {
    assert_eq!(normpath("/a//b/./c/../d/"), "/a/b/d");
    assert_eq!(normpath("a/../.."), "..");
    assert_eq!(normpath(""), ".");
    assert_eq!(normpath("/.."), "/");
}

#[test]
fn shlex_matches_python() {
    let s = |t: &str| shlex_split(t);
    assert_eq!(s(r#"a "b c" 'd e' f\ g"#), Some(vec!["a".into(), "b c".into(), "d e".into(), "f g".into()]));
    assert_eq!(s("cargo build # a comment"), Some(vec!["cargo".into(), "build".into()]));
    assert_eq!(s(r#""a\"b" "c\d""#), Some(vec!["a\"b".into(), "c\\d".into()]));
    assert_eq!(s(r#"x '' y"#), Some(vec!["x".into(), "".into(), "y".into()]));
    assert_eq!(s("ls 'unclosed"), None);
}

fn tools(c: &str, cwd: &str) -> Vec<(String, String)> {
    build_commands(c, cwd).into_iter().map(|b| (b.tool, b.cwd)).collect()
}

#[test]
fn build_commands_parsing() {
    std::env::set_var("HOME", "/h");
    let cwd = "/p";
    let one = |t: &str, c: &str| vec![(t.to_string(), c.to_string())];
    assert_eq!(tools("cd sub && cargo build --release", cwd), one("cargo", "/p/sub"));
    assert_eq!(tools("rtk bypass cargo clippy -- -D warnings", cwd), one("cargo", cwd));
    assert_eq!(tools("timeout 60 cargo +nightly test", cwd), one("cargo", cwd));
    assert_eq!(tools("cd \"$HOME/p q\" && cargo build", cwd), one("cargo", "/h/p q"));
    assert_eq!(tools("cd ${HOME}/x; cargo test", cwd), one("cargo", "/h/x"));
    assert_eq!(tools("cd $WORK/x && cargo build", cwd), vec![], "an unknown folder notes nothing");
    let b = &build_commands("CARGO_TARGET_DIR=/tmp/t cargo b", cwd)[0];
    assert_eq!(b.env, [("CARGO_TARGET_DIR".to_string(), "/tmp/t".to_string())]);
    let names: Vec<String> = tools("npm ci; yarn; ./gradlew assembleDebug | tail; zig build", cwd).into_iter().map(|t| t.0).collect();
    assert_eq!(names, ["npm", "yarn", "gradle", "zig"]);
    assert_eq!(tools("cmake --build build -j8", cwd), one("cmake", cwd));
    // options before the subcommand do not hide the build
    for c in ["cargo --color always build", "cargo -Z unstable-options --config x=y test", "npm --prefix app install", "pnpm -C app run build", "yarn --cwd app install"] {
        assert_eq!(tools(c, cwd).len(), 1, "{c}");
    }
    for none in ["git status", "cargo fmt", "cargo --version", "echo cargo build", "npm view x", "zig fmt .", "cmake --version", "grep cargo Cargo.toml", "ls 'unclosed", "cargo --color always fmt"] {
        assert!(tools(none, cwd).is_empty(), "{none}");
    }
    for (cmd, tool) in [("timeout 5m cargo build", "cargo"), ("timeout 1.5h cargo test", "cargo"), ("timeout -s KILL 60 cargo build", "cargo"), ("sudo -u bob npm install", "npm"), ("env -u X cargo build", "cargo")] {
        assert_eq!(tools(cmd, cwd).iter().map(|t| t.0.as_str()).collect::<Vec<_>>(), [tool], "{cmd}");
    }
}

#[test]
fn build_options_are_read_in_all_three_forms() {
    let a = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
    assert_eq!(opt(&a(&["--prefix", "web"]), &["--prefix"]), Some("web".into()));
    assert_eq!(opt(&a(&["--prefix=web"]), &["--prefix"]), Some("web".into()));
    assert_eq!(opt(&a(&["-Bbuild"]), &["-B", "--build"]), Some("build".into()));
    assert_eq!(opt(&a(&["-B"]), &["-B"]), None);
}

#[test]
fn sse_streams_are_read_event_by_event() {
    let text = "event: endpoint\ndata: /m?x=1\n\n: comment\ndata: a\ndata: b\n\nevent: message\r\ndata: last";
    let got: Vec<(String, String)> = sse_events(Cursor::new(text)).collect();
    assert_eq!(got, [("endpoint".into(), "/m?x=1".into()), ("message".into(), "a\nb".into()), ("message".into(), "last".into())]);
}

#[test]
fn python_style_json() {
    let v = json!({"a": [1, 2], "b": "é\u{1F600}", "c": {"d": null}});
    let want = "{\"a\": [1, 2], \"b\": \"\\u00e9\\ud83d\\ude00\", \"c\": {\"d\": null}}";
    assert_eq!(py_dumps(&v), want);
}

#[test]
fn write_text_keeps_a_files_mode_and_makes_new_files_private() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let (new, old) = (dir.path().join("backup.json"), dir.path().join("settings.json"));
    write_text(&new, "{}").unwrap();
    std::fs::write(&old, "{}").unwrap();
    std::fs::set_permissions(&old, std::fs::Permissions::from_mode(0o644)).unwrap();
    write_text(&old, "{\"a\": 1}").unwrap();
    let mode = |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!((mode(&new), mode(&old)), (0o600, 0o644));
}

#[test]
fn the_units_of_one_build_are_not_older_copies_of_each_other() {
    let dir = tempfile::tempdir().unwrap();
    let prof = dir.path().join("target/debug");
    let day = 86_400.0;
    let t0 = 1_900_000_000.0;
    // lib, build script and its run from one build; one copy from a build 10 days before
    let units = [("aaaaaaaaaaaaaaaa", t0), ("bbbbbbbbbbbbbbbb", t0 - 60.0), ("cccccccccccccccc", t0 - 10.0 * day)];
    for (h, t) in units {
        for f in [prof.join(format!(".fingerprint/foo-{h}/lib-foo")), prof.join(format!("deps/libfoo-{h}.rlib"))] {
            std::fs::create_dir_all(f.parent().unwrap()).unwrap();
            std::fs::write(&f, "x").unwrap();
            let at = std::time::UNIX_EPOCH + std::time::Duration::from_secs_f64(t);
            let times = std::fs::FileTimes::new().set_accessed(at).set_modified(at);
            std::fs::File::options().write(true).open(&f).unwrap().set_times(times).unwrap();
        }
    }
    // 5 days later: past the 3 days for an older copy, but b is from the same build as a
    let paths: Vec<String> = cargo_inside(&dir.path().join("target"), t0 + 5.0 * day).iter().map(|i| i.gs("path")).collect();
    assert_eq!(paths.len(), 2, "{paths:?}");
    assert!(paths.iter().all(|p| p.contains("cccccccccccccccc")), "{paths:?}");
}

#[test]
fn an_sse_endpoint_counts_as_the_same_host_only_by_scheme_host_and_port() {
    assert_eq!(origin("https://Api.Example.com:8443/sse?x=1"), origin("https://api.example.com:8443/messages/"));
    assert_ne!(origin("https://api.example.com/sse"), origin("https://evil.example/messages"));
    assert_ne!(origin("https://api.example.com/sse"), origin("http://api.example.com/messages"));
    assert_ne!(origin("https://api.example.com/sse"), origin("https://api.example.com:444/messages"));
}

#[test]
fn write_text_never_follows_a_link_at_its_temp_name() {
    use std::os::unix::fs::symlink;
    let dir = tempfile::tempdir().unwrap();
    let victim = dir.path().join("victim");
    std::fs::write(&victim, "keep me").unwrap();
    for n in 0..3 {
        symlink(&victim, dir.path().join(format!(".out.json.{}.{n}.tmp", std::process::id()))).unwrap();
    }
    write_text(&dir.path().join("out.json"), "{}").unwrap();
    assert_eq!(std::fs::read_to_string(&victim).unwrap(), "keep me");
    assert_eq!(std::fs::read_to_string(dir.path().join("out.json")).unwrap(), "{}");
}

#[test]
fn a_clear_right_after_compact_counts_what_the_compaction_left() {
    let dir = tempfile::tempdir().unwrap();
    let t = dir.path().join("t.jsonl");
    let turn = json!({"type": "assistant", "message": {"usage": {"input_tokens": 165_000, "output_tokens": 728}}});
    let compact = json!({"type": "system", "subtype": "compact_boundary", "compactMetadata": {"preTokens": 165_728, "postTokens": 8_986}});
    let user = json!({"type": "user", "message": {"content": "hi"}});
    std::fs::write(&t, format!("{turn}\n{compact}\n{user}\n")).unwrap();
    assert_eq!(context_size(&t), 8_986);
    // a turn after the compaction is what counts again
    let after = json!({"type": "assistant", "message": {"usage": {"input_tokens": 9_000, "output_tokens": 100}}});
    std::fs::write(&t, format!("{turn}\n{compact}\n{user}\n{after}\n")).unwrap();
    assert_eq!(context_size(&t), 9_100);
}
