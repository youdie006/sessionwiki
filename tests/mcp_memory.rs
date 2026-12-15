//! An idle MCP server keeps only what it uses. Every open agent session runs
//! its own server, so memory a request freed and the server kept is paid once
//! per session.
#![cfg(all(target_os = "linux", target_env = "gnu"))]

use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

/// A home holding one Claude Code session of about 39 MB, and an index path.
/// With `edits`, every assistant turn also edits a file, which is what made the
/// background sync hold on to memory in #178.
fn large_session(edits: bool) -> (tempfile::TempDir, PathBuf, PathBuf, PathBuf) {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    let data = root.path().join("index");
    let project = home.join(".claude/projects/-proj");
    std::fs::create_dir_all(&project).unwrap();
    let session = project.join("0a000000-0000-4000-8000-0000000000aa.jsonl");
    let mut out = std::io::BufWriter::new(std::fs::File::create(&session).unwrap());
    let text = "index window budget token search trace resume session ".repeat(120);
    writeln!(
        out,
        r#"{{"type":"user","cwd":"/proj","sessionId":"big","timestamp":"2026-12-09T00:00:00.000Z","message":{{"role":"user","content":"Read the long session"}}}}"#
    )
    .unwrap();
    for i in 0..6000 {
        let edit = if edits {
            format!(
                r#",{{"type":"tool_use","id":"t{i}","name":"Edit","input":{{"file_path":"/proj/f{}.rs","old_string":"a","new_string":"b"}}}}"#,
                i % 50
            )
        } else {
            String::new()
        };
        writeln!(
            out,
            r#"{{"type":"assistant","cwd":"/proj","sessionId":"big","timestamp":"2026-12-09T00:00:01.000Z","message":{{"role":"assistant","content":[{{"type":"text","text":"step {i} {text}"}}{edit}]}}}}"#
        )
        .unwrap();
    }
    (root, home, data, session)
}

struct Server {
    child: Child,
    input: Option<ChildStdin>,
    output: BufReader<ChildStdout>,
    next_id: u64,
}

impl Server {
    fn start(home: &Path, data: &Path) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_sessionwiki"))
            .arg("mcp")
            .env("HOME", home)
            .env("SESSIONWIKI_DATA", data)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let input = child.stdin.take();
        let output = BufReader::new(child.stdout.take().unwrap());
        let mut server = Self {
            child,
            input,
            output,
            next_id: 0,
        };
        server.call("initialize", json!({"protocolVersion": "2025-06-18"}));
        server
    }

    fn call(&mut self, method: &str, params: Value) -> Value {
        self.next_id += 1;
        let request =
            json!({"jsonrpc": "2.0", "id": self.next_id, "method": method, "params": params});
        writeln!(self.input.as_mut().unwrap(), "{request}").unwrap();
        let mut line = String::new();
        self.output.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap()
    }

    fn tool(&mut self, name: &str, arguments: Value) -> Value {
        let reply = self.call("tools/call", json!({"name": name, "arguments": arguments}));
        assert_ne!(reply["result"]["isError"], true, "{name}: {reply}");
        reply
    }

    fn threads(&self) -> usize {
        std::fs::read_dir(format!("/proc/{}/task", self.child.id()))
            .unwrap()
            .count()
    }

    fn anonymous_mb(&self) -> u64 {
        let status = std::fs::read_to_string(format!("/proc/{}/status", self.child.id())).unwrap();
        let kb: u64 = status
            .lines()
            .find_map(|line| line.strip_prefix("RssAnon:"))
            .and_then(|rest| rest.split_whitespace().next())
            .and_then(|kb| kb.parse().ok())
            .unwrap();
        kb / 1024
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        drop(self.input.take());
        let _ = self.child.wait();
    }
}

#[test]
fn an_idle_server_gives_back_what_reading_a_large_session_freed() {
    let (_root, home, data, session) = large_session(false);
    std::env::set_var("SESSIONWIKI_DATA", &data);
    sessionwiki::index::open()
        .unwrap()
        .execute(
            "INSERT INTO files(path,mtime,size,session_id,tool,project,title,started,ended,msg_count,kind)
             VALUES(?1,0,0,'big1','claude-code','/proj','Read the long session',
                    '2026-12-09T00:00:00+00:00','2026-12-09T00:00:01+00:00',6001,'main')",
            [session.to_str().unwrap()],
        )
        .unwrap();

    let mut server = Server::start(&home, &data);
    server.tool(
        "session_window",
        json!({"id": "big1", "budget_tokens": 8000}),
    );
    server.tool(
        "get_session_brief",
        json!({"id": "big1", "max_chars": 20000}),
    );
    let held = server.anonymous_mb();
    assert!(
        held < 16,
        "an idle server held {held} MB after reading a 39 MB session"
    );
}

/// `recent_sessions` freshens the index on a thread of its own, so what that
/// sync allocates lives in the thread's malloc arena. The request's trim runs
/// before the sync finishes, and an idle server gets no next request: one held
/// 175 MB with nothing to do (#178).
#[test]
fn an_idle_server_gives_back_what_its_background_freshen_freed() {
    let (root, home, data, _session) = large_session(true);
    // An empty index, built from an empty home, so the first request finds its
    // tables and the session is left for the background freshen to read.
    let empty = root.path().join("empty");
    std::fs::create_dir_all(&empty).unwrap();
    let built = Command::new(env!("CARGO_BIN_EXE_sessionwiki"))
        .arg("sync")
        .env("HOME", &empty)
        .env("SESSIONWIKI_DATA", &data)
        .output()
        .unwrap();
    assert!(built.status.success(), "{built:?}");

    let mut server = Server::start(&home, &data);
    server.tool("recent_sessions", json!({}));

    // Ask the server nothing until the freshen thread is gone: a request would
    // trim on its own and hide what the thread left behind.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
    while server.threads() > 1 {
        assert!(
            std::time::Instant::now() < deadline,
            "the freshen never finished"
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let held = server.anonymous_mb();

    let reply = server.tool("recent_sessions", json!({}));
    assert!(
        reply.to_string().contains("Read the long session"),
        "the freshen indexed the session: {reply}"
    );
    assert!(
        held < 16,
        "an idle server held {held} MB after its freshen read a 39 MB session"
    );
}
