//! An idle MCP server keeps only what it uses. Every open agent session runs
//! its own server, so memory a request freed and the server kept is paid once
//! per session.
#![cfg(all(target_os = "linux", target_env = "gnu"))]

use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

/// A home holding one Claude Code session of about 39 MB, and an index path.
fn large_session() -> (tempfile::TempDir, PathBuf, PathBuf, PathBuf) {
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
        writeln!(
            out,
            r#"{{"type":"assistant","cwd":"/proj","sessionId":"big","timestamp":"2026-12-09T00:00:01.000Z","message":{{"role":"assistant","content":[{{"type":"text","text":"step {i} {text}"}}]}}}}"#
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

    fn tool(&mut self, name: &str, arguments: Value) {
        let reply = self.call("tools/call", json!({"name": name, "arguments": arguments}));
        assert_ne!(reply["result"]["isError"], true, "{name}: {reply}");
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
    let (_root, home, data, session) = large_session();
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
