//! End-to-end: spawn the real binary as an MCP server, drive a full handshake
//! over stdio, and assert stream purity + framing + the no-leak contract. This
//! also exercises the production read-only-of-a-WAL-db path: the seed connection
//! is dropped before the server process opens the index read-only.

use rusqlite::params;
use std::io::Write;
use std::process::{Command, Stdio};

fn seed(dir: &std::path::Path) {
    std::env::set_var("SESSIONWIKI_DATA", dir);
    let conn = sessionwiki::index::open().unwrap();
    conn.execute_batch(
        "DELETE FROM files;
         INSERT INTO msgs(msgs,rowid,text) SELECT 'delete',id,text FROM messages;
         DELETE FROM messages; DELETE FROM touched;",
    )
    .unwrap();
    // A title carrying an ESC and a raw newline: both must be stripped and must
    // not add a physical line to the stdout stream.
    conn.execute(
        "INSERT INTO files(path,mtime,size,session_id,tool,project,title,started,ended,msg_count,kind)
         VALUES('/home/me/.claude/x.jsonl',0,0,'s1','claude-code','/proj/api','fix auth\u{1b}[31m
bug','2026-06-10T10:00:00+00:00','2026-06-10T10:00:00+00:00',1,'main')",
        [],
    ).unwrap();
    conn.execute(
        "INSERT INTO messages(session_id,role,text) VALUES('s1','user','preflight to /auth/login 403')",
        [],
    ).unwrap();
    let mid: i64 = conn
        .query_row("SELECT id FROM messages WHERE session_id='s1'", [], |r| {
            r.get(0)
        })
        .unwrap();
    conn.execute(
        "INSERT INTO msgs(rowid,text) VALUES(?1,'preflight to /auth/login 403')",
        params![mid],
    )
    .unwrap();
    // Flush WAL into the main db so the child's read-only handle reads cleanly.
    conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
        .unwrap();
}

#[test]
fn golden_handshake_search_and_stream_purity() {
    let dir = std::env::temp_dir().join("sessionwiki-test-mcp-e2e");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    seed(&dir);

    let requests = [
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}"#,
        r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
        r#"{"jsonrpc":"2.0","id":"two","method":"tools/list"}"#,
        r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"search_sessions","arguments":{"query":"preflight"}}}"#,
    ];

    let mut child = Command::new(env!("CARGO_BIN_EXE_sessionwiki"))
        .arg("mcp")
        .env("SESSIONWIKI_DATA", &dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    {
        let mut stdin = child.stdin.take().unwrap();
        for r in requests {
            writeln!(stdin, "{r}").unwrap();
        }
    } // drop stdin -> EOF -> server drains and exits 0
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "EOF must exit 0");
    let stdout = String::from_utf8(out.stdout).unwrap();

    // Stream purity: every non-empty line parses as one JSON-RPC message, and
    // there are exactly 3 (the notification gets none; the seeded raw newline
    // does not add a line).
    let lines: Vec<serde_json::Value> = stdout
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).expect("every stdout line is valid JSON"))
        .collect();
    assert_eq!(
        lines.len(),
        3,
        "one reply per request, none for the notification"
    );
    assert_eq!(lines[0]["id"], 1);
    assert_eq!(lines[0]["result"]["protocolVersion"], "2025-06-18");
    assert_eq!(lines[1]["id"], "two");
    assert_eq!(lines[1]["result"]["tools"].as_array().unwrap().len(), 6);
    assert_eq!(lines[2]["id"], 3);
    let text = lines[2]["result"]["content"][0]["text"].as_str().unwrap();
    assert!(
        text.contains("s1"),
        "search found the seeded session: {text}"
    );
    assert!(!text.contains("/home/me"), "no home-dir leak");
    assert!(
        !text.contains('\u{1b}'),
        "ESC in the seeded title is stripped"
    );
}

#[cfg(unix)]
fn is_all_there(home: &std::path::Path) -> bool {
    let only_look = rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY;
    let Ok(conn) = rusqlite::Connection::open_with_flags(home.join("index/index.db"), only_look)
    else {
        return false;
    };
    let state = "SELECT value FROM meta WHERE key = 'first_sync'";
    conn.query_row(state, [], |r| r.get::<_, String>(0))
        .is_ok_and(|state| state == "done")
}

/// One call, and the text blocks of its answer.
#[cfg(unix)]
fn ask(home: &std::path::Path, tool: &str, args: &str) -> (Vec<String>, bool) {
    use std::io::{BufRead, BufReader};
    let mut child = Command::new(env!("CARGO_BIN_EXE_sessionwiki"))
        .arg("mcp")
        .env_remove("CLAUDE_CONFIG_DIR")
        .env_remove("CODEX_HOME")
        .env("HOME", home)
        .env("SESSIONWIKI_DATA", home.join("index"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    writeln!(
        stdin,
        r#"{{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{{"name":"{tool}","arguments":{args}}}}}"#
    )
    .unwrap();
    let mut line = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    // The server of an agent stays: what it does behind its answer goes on.
    let end = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while std::time::Instant::now() < end && !is_all_there(home) {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    drop(stdin);
    child.wait().unwrap();
    let answer: serde_json::Value = serde_json::from_str(&line).unwrap();
    let result = &answer["result"];
    let blocks = result["content"].as_array().unwrap();
    let texts = blocks
        .iter()
        .map(|b| b["text"].as_str().unwrap().to_owned())
        .collect();
    (texts, result["isError"] == true)
}

/// An agent that asks before there is an index got `[]`, which reads as "there
/// have been no sessions", and what was made behind it held those of the last
/// 15 minutes only.
#[cfg(unix)]
#[test]
fn without_an_index_it_says_so_and_makes_all_of_it() {
    let home = tempfile::tempdir().unwrap();
    let project = home.path().join(".claude/projects/-work");
    std::fs::create_dir_all(&project).unwrap();
    let id = "11111111-2222-4333-8444-555555555555";
    let file = project.join(format!("{id}.jsonl"));
    let said = r#""cwd":"/work","timestamp":"2026-12-01T10:00:00Z","message":{"role":"user","content":"count the zebras"}"#;
    std::fs::write(
        &file,
        format!("{{\"type\":\"user\",\"sessionId\":\"{id}\",{said}}}\n"),
    )
    .unwrap();
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(30 * 86_400);
    std::fs::File::options()
        .write(true)
        .open(&file)
        .unwrap()
        .set_modified(old)
        .unwrap();

    let calls = [
        ("search_sessions", r#"{"query":"zebras"}"#),
        ("recent_sessions", "{}"),
        ("trace_file", r#"{"path":"a.rs"}"#),
        ("related_sessions", r#"{"id":"1111"}"#),
    ];
    for (tool, args) in calls {
        let _ = std::fs::remove_dir_all(home.path().join("index"));
        let (texts, error) = ask(home.path(), tool, args);
        assert!(!error, "{tool}: {texts:?}");
        assert_eq!(texts[0], "[]", "{tool}");
        assert!(texts[1].contains("being made"), "{tool}: {texts:?}");
        // It has been made behind that answer, with the session of a month ago.
        let (texts, _) = ask(home.path(), "search_sessions", r#"{"query":"zebras"}"#);
        assert!(texts[0].contains("zebras"), "{tool}: {texts:?}");
        assert_eq!(texts.len(), 1, "{tool}: {texts:?}");
    }
    for tool in ["session_window", "get_session_brief"] {
        let _ = std::fs::remove_dir_all(home.path().join("index"));
        let (texts, error) = ask(home.path(), tool, &format!(r#"{{"id":"{id}"}}"#));
        assert!(error, "{tool}: {texts:?}");
        assert!(texts[0].contains("being made"), "{tool}: {texts:?}");
    }

    // Another process has made the file, and nothing in it yet.
    std::fs::remove_dir_all(home.path().join("index")).unwrap();
    std::fs::create_dir(home.path().join("index")).unwrap();
    std::fs::write(home.path().join("index/index.db"), "").unwrap();
    let (texts, error) = ask(home.path(), "search_sessions", r#"{"query":"zebras"}"#);
    assert!(!error && texts[0] == "[]", "{texts:?}");
    assert!(texts[1].contains("being made"), "{texts:?}");

    // Whoever stopped the first run halfway has an index that is not all there.
    let index = home.path().join("index/index.db");
    let conn = rusqlite::Connection::open(index).unwrap();
    let begun = "INSERT OR REPLACE INTO meta(key, value) VALUES('first_sync', 'begun')";
    conn.execute(begun, []).unwrap();
    drop(conn);
    let (texts, _) = ask(home.path(), "search_sessions", r#"{"query":"zebras"}"#);
    assert!(texts[0].contains("zebras"), "{texts:?}");
    assert!(texts[1].contains("being made"), "{texts:?}");
    let (texts, _) = ask(home.path(), "search_sessions", r#"{"query":"zebras"}"#);
    assert_eq!(texts.len(), 1, "{texts:?}");

    // So has whoever asked for the sessions of one tool first.
    std::fs::remove_dir_all(home.path().join("index")).unwrap();
    let list = Command::new(env!("CARGO_BIN_EXE_sessionwiki"))
        .args(["list", "--tool", "claude-code"])
        .env_remove("CLAUDE_CONFIG_DIR")
        .env("HOME", home.path())
        .env("SESSIONWIKI_DATA", home.path().join("index"))
        .output()
        .unwrap();
    assert!(list.status.success());
    let (texts, _) = ask(home.path(), "recent_sessions", "{}");
    assert!(texts[0].contains("zebras"), "{texts:?}");
    assert!(texts[1].contains("being made"), "{texts:?}");

    // Nobody waits for the sessions of somebody who has none.
    std::fs::remove_dir_all(home.path().join("index")).unwrap();
    std::fs::remove_dir_all(home.path().join(".claude")).unwrap();
    ask(home.path(), "recent_sessions", "{}");
    let (texts, _) = ask(home.path(), "recent_sessions", "{}");
    assert_eq!(texts, ["[]"]);
}
