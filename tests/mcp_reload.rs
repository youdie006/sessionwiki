//! End-to-end: a running `sessionwiki mcp` server picks up a replaced binary
//! between requests without the client reconnecting. The replacement here is a
//! shell script that records its pid and then execs a real copy of the binary,
//! so the marker file proves both that the new file ran and that it ran in the
//! same process (same pid, same stdin/stdout) the client started.
#![cfg(unix)]

use serde_json::Value;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{channel, Receiver};
use std::time::{Duration, SystemTime};

struct Server {
    child: Child,
    stdin: ChildStdin,
    lines: Receiver<String>,
}

impl Server {
    fn start(bin: &Path, data: &Path, mark: &Path, extra_env: &[(&str, &str)]) -> Server {
        let mut cmd = Command::new(bin);
        cmd.arg("mcp")
            .env("SESSIONWIKI_DATA", data)
            .env("SESSIONWIKI_TEST_NO_SYNC", "1")
            .env("RELOAD_MARK", mark)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        let mut child = cmd.spawn().unwrap();
        let stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let (tx, lines) = channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        Server {
            child,
            stdin,
            lines,
        }
    }

    fn send(&mut self, line: &str) {
        writeln!(self.stdin, "{line}").unwrap();
        self.stdin.flush().unwrap();
    }

    /// Several lines in one write, so the server reads them in one go.
    fn send_together(&mut self, lines: &[String]) {
        let mut bytes = lines.join("\n");
        bytes.push('\n');
        self.stdin.write_all(bytes.as_bytes()).unwrap();
        self.stdin.flush().unwrap();
    }

    fn next(&self) -> Value {
        let line = self
            .lines
            .recv_timeout(Duration::from_secs(20))
            .expect("the server answers within 20 s");
        serde_json::from_str(&line).expect("every stdout line is one JSON message")
    }

    /// Messages up to and including the response with `id`.
    fn until_response(&self, id: i64) -> Vec<Value> {
        let mut seen = Vec::new();
        loop {
            let msg = self.next();
            let done = msg["id"] == id;
            seen.push(msg);
            if done {
                return seen;
            }
        }
    }

    fn finish(mut self) {
        drop(self.stdin);
        let status = self.child.wait().unwrap();
        assert!(status.success(), "EOF must still exit 0 after a reload");
    }
}

struct Fixture {
    _dir: tempfile::TempDir,
    bin: PathBuf,
    real: PathBuf,
    data: PathBuf,
    mark: PathBuf,
}

fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    for sub in ["bin", "real", "data"] {
        fs::create_dir_all(root.join(sub)).unwrap();
    }
    let bin = root.join("bin/sessionwiki");
    let real = root.join("real/sessionwiki");
    fs::copy(env!("CARGO_BIN_EXE_sessionwiki"), &bin).unwrap();
    fs::copy(env!("CARGO_BIN_EXE_sessionwiki"), &real).unwrap();
    Fixture {
        bin,
        real,
        data: root.join("data"),
        mark: root.join("mark"),
        _dir: dir,
    }
}

/// Install the "new version" the way package managers do: write it beside the
/// target, then rename it over the target. `age` back-dates its mtime.
fn replace_binary(fx: &Fixture, age: Duration) {
    let staged = fx.bin.with_extension("new");
    fs::write(
        &staged,
        format!(
            "#!/bin/sh\necho \"$$\" > \"$RELOAD_MARK\"\nexec \"{}\" \"$@\"\n",
            fx.real.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&staged, fs::Permissions::from_mode(0o755)).unwrap();
    let file = fs::File::options().write(true).open(&staged).unwrap();
    file.set_modified(SystemTime::now() - age).unwrap();
    drop(file);
    fs::rename(&staged, &fx.bin).unwrap();
}

const INIT: &str =
    r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}"#;

fn tools_list(id: i64) -> String {
    format!(r#"{{"jsonrpc":"2.0","id":{id},"method":"tools/list"}}"#)
}

fn tool_count(msg: &Value) -> usize {
    msg["result"]["tools"].as_array().map_or(0, Vec::len)
}

#[test]
fn replaced_binary_takes_over_the_same_process_and_answers_the_pending_request() {
    let fx = fixture();
    let mut server = Server::start(&fx.bin, &fx.data, &fx.mark, &[]);
    server.send(INIT);
    let init = server.next();
    assert_eq!(
        init["result"]["capabilities"]["tools"]["listChanged"], true,
        "the server must advertise tools/list_changed so clients re-read tools after a reload"
    );
    server.send(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#);

    replace_binary(&fx, Duration::from_secs(30));
    server.send(&tools_list(2));
    let msgs = server.until_response(2);

    let pid = fs::read_to_string(&fx.mark).expect("the replaced binary ran");
    assert_eq!(
        pid.trim(),
        server.child.id().to_string(),
        "the new binary runs in the process the client started"
    );
    assert!(
        msgs.iter()
            .any(|m| m["method"] == "notifications/tools/list_changed"),
        "the client is told to re-read tools: {msgs:?}"
    );
    let reply = msgs.last().unwrap();
    assert_eq!(tool_count(reply), 6, "the handed-over request is answered");
    assert_eq!(
        msgs.iter().filter(|m| m.get("id").is_some()).count(),
        1,
        "the handed-over request is answered exactly once: {msgs:?}"
    );

    // The reloaded server keeps serving the same stream.
    server.send(&tools_list(3));
    assert_eq!(tool_count(server.until_response(3).last().unwrap()), 6);
    server.finish();
}

#[test]
fn a_binary_still_being_written_is_not_executed_yet() {
    let fx = fixture();
    let mut server = Server::start(&fx.bin, &fx.data, &fx.mark, &[]);
    server.send(INIT);
    server.next();

    replace_binary(&fx, Duration::ZERO);
    server.send(&tools_list(2));
    assert_eq!(tool_count(server.until_response(2).last().unwrap()), 6);
    assert!(
        !fx.mark.exists(),
        "a file modified just now may be mid-install; the running version answers"
    );
    server.finish();
}

#[test]
fn reload_can_be_turned_off() {
    let fx = fixture();
    let mut server = Server::start(
        &fx.bin,
        &fx.data,
        &fx.mark,
        &[("SESSIONWIKI_MCP_NO_RELOAD", "1")],
    );
    server.send(INIT);
    server.next();

    replace_binary(&fx, Duration::from_secs(30));
    server.send(&tools_list(2));
    assert_eq!(tool_count(server.until_response(2).last().unwrap()), 6);
    assert!(
        !fx.mark.exists(),
        "SESSIONWIKI_MCP_NO_RELOAD=1 keeps the running version"
    );
    server.finish();
}

#[test]
fn requests_read_together_are_all_answered_across_a_reload() {
    let fx = fixture();
    let mut server = Server::start(&fx.bin, &fx.data, &fx.mark, &[]);
    server.send(INIT);
    server.next();

    replace_binary(&fx, Duration::from_secs(30));
    // Request 3 is read ahead with request 2; reloading while answering 2
    // would drop it with the old process image.
    server.send_together(&[tools_list(2), tools_list(3)]);
    let msgs = server.until_response(3);
    let ids: Vec<&Value> = msgs.iter().filter_map(|m| m.get("id")).collect();
    assert_eq!(
        ids,
        [2, 3],
        "each request answered once, in order: {msgs:?}"
    );
    assert!(
        fx.mark.exists(),
        "the reload still happens once nothing is read ahead"
    );
    server.finish();
}
