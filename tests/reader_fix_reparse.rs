//! A reader fix reaches sessions already indexed only if their rows are parsed
//! again, and a session that never changes is never parsed again. 0.34.9 read
//! Codex history calls declined at approval as failures and applied Gemini
//! `/rewind` records; the first open after upgrading marks exactly the rows
//! those readers produce - Codex history threads and Gemini chats - until
//! this version has parsed them.

use rusqlite::{params, Connection};
use sessionwiki::adapters::{Adapter, ClaudeCode};
use sessionwiki::index;
use std::sync::Mutex;

// SESSIONWIKI_DATA is process-global; each test holds this for its whole run.
static INDEX_ENV: Mutex<()> = Mutex::new(());

fn mtime(conn: &Connection, path: &str) -> i64 {
    conn.query_row("SELECT mtime FROM files WHERE path = ?1", [path], |r| {
        r.get(0)
    })
    .unwrap()
}

#[test]
fn rows_of_a_fixed_reader_are_reparsed_once_after_upgrading() {
    let _env = INDEX_ENV.lock().unwrap_or_else(|e| e.into_inner());
    let dir = std::env::temp_dir().join("sessionwiki-test-reader-fix-reparse");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::env::set_var("SESSIONWIKI_DATA", &dir);

    let conn = index::open().unwrap();
    let history = "/h/thread_history_1.sqlite\u{1f}019a0000";
    for (path, tool, archived) in [
        (history, "codex", false),
        ("/s/rollout.jsonl", "codex", false),
        ("/g/chats/session-a.jsonl", "gemini", false),
        ("/g/chats/session-gone.json", "gemini", true),
        ("/c/claude.jsonl", "claude-code", false),
    ] {
        conn.execute(
            "INSERT INTO files(path, mtime, size, session_id, tool, project, title, started, ended, msg_count, kind, archived_at)
             VALUES (?1, 5, 5, ?1, ?2, '/p', 't', '2026-10-01T00:00:00+00:00', NULL, 1, 'main', ?3)",
            params![path, tool, archived.then_some("2026-10-02T00:00:00+00:00")],
        )
        .unwrap();
    }
    // An archived session keeps its messages; one without any is dropped on open.
    conn.execute(
        "INSERT INTO messages(session_id, role, text) VALUES ('/g/chats/session-gone.json', 'user', 'hi')",
        [],
    )
    .unwrap();
    drop(conn);

    let conn = index::open().unwrap();
    assert_eq!(
        mtime(&conn, history),
        -1,
        "a Codex history thread is re-read"
    );
    assert_eq!(
        mtime(&conn, "/g/chats/session-a.jsonl"),
        -1,
        "a Gemini chat is re-read"
    );
    assert_eq!(
        mtime(&conn, "/s/rollout.jsonl"),
        -1,
        "a rollout is re-read for its patches that did not apply"
    );
    assert_eq!(
        mtime(&conn, "/g/chats/session-gone.json"),
        5,
        "archived rows stay"
    );
    assert_eq!(
        mtime(&conn, "/c/claude.jsonl"),
        -1,
        "a Claude session is re-read for its unapplied edits"
    );

    conn.execute(
        "UPDATE files SET mtime = 7, reader = ?2
         WHERE path IN (?1, '/g/chats/session-a.jsonl', '/c/claude.jsonl', '/s/rollout.jsonl')",
        params![history, index::READER],
    )
    .unwrap();
    drop(conn);
    let conn = index::open().unwrap();
    assert_eq!(mtime(&conn, history), 7, "only once");
    assert_eq!(mtime(&conn, "/g/chats/session-a.jsonl"), 7, "only once");
    assert_eq!(mtime(&conn, "/c/claude.jsonl"), 7, "only once");
    assert_eq!(mtime(&conn, "/s/rollout.jsonl"), 7, "only once");
}

/// Each fix names its own rows: a row already parsed by reader 1 is re-read
/// only if a later fix covers it.
#[test]
fn each_reader_fix_marks_only_its_rows() {
    let _env = INDEX_ENV.lock().unwrap_or_else(|e| e.into_inner());
    let dir = std::env::temp_dir().join("sessionwiki-test-reader-fix-scope");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::env::set_var("SESSIONWIKI_DATA", &dir);

    let conn = index::open().unwrap();
    let history = "/h/thread_history_1.sqlite\u{1f}019a0001";
    for (path, tool, reader) in [
        ("/c/one.jsonl", "claude-code", 1),
        ("/g/chats/one.jsonl", "gemini", 1),
        ("/s/rollout-one.jsonl", "codex", 1),
        ("/c/two.jsonl", "claude-code", 2),
        (history, "codex", 2),
        ("/s/rollout-two.jsonl", "codex", 2),
        ("/o/three.db", "opencode", 3),
        ("/k/three.json", "continue", 3),
        ("/j/three.jsonl", "gajae-code", 3),
        ("/s/rollout-three.jsonl", "codex", 3),
        ("/c/four.jsonl", "claude-code", 4),
        ("/g/chats/four.jsonl", "gemini", 4),
        ("/s/rollout-current.jsonl", "codex", index::READER),
        ("/c/current.jsonl", "claude-code", index::READER),
    ] {
        conn.execute(
            "INSERT INTO files(path, mtime, size, session_id, tool, project, title, msg_count, kind, reader)
             VALUES (?1, 5, 5, ?1, ?2, '/p', 't', 1, 'main', ?3)",
            params![path, tool, reader],
        )
        .unwrap();
    }
    conn.execute(
        "INSERT INTO files(path, mtime, size, session_id, tool, project, title, msg_count, kind, reader, archived_at)
         VALUES ('/c/archived.jsonl', 5, 5, '/c/archived.jsonl', 'claude-code', '/p', 't', 1, 'main', 4, '2026-10-02')",
        [],
    ).unwrap();
    conn.execute(
        "INSERT INTO messages(session_id, role, text) VALUES ('/c/archived.jsonl', 'user', 'hi')",
        [],
    )
    .unwrap();
    drop(conn);
    let conn = index::open().unwrap();
    assert_eq!(mtime(&conn, "/c/one.jsonl"), -1, "fix 2 covers Claude");
    assert_eq!(
        mtime(&conn, "/g/chats/one.jsonl"),
        5,
        "Gemini had fix 1 already"
    );
    assert_eq!(
        mtime(&conn, "/s/rollout-one.jsonl"),
        -1,
        "fix 3 covers rollouts"
    );
    assert_eq!(mtime(&conn, "/c/two.jsonl"), -1, "fix 5 covers Claude");
    assert_eq!(
        mtime(&conn, history),
        5,
        "history threads are not in fix 3 or 7"
    );
    assert_eq!(
        mtime(&conn, "/s/rollout-two.jsonl"),
        -1,
        "fix 3 covers rollouts"
    );
    for path in ["/o/three.db", "/k/three.json", "/j/three.jsonl"] {
        assert_eq!(mtime(&conn, path), -1, "fix 4 covers {path}");
    }
    assert_eq!(
        mtime(&conn, "/s/rollout-three.jsonl"),
        -1,
        "fix 7 covers rollouts"
    );
    assert_eq!(
        mtime(&conn, "/s/rollout-current.jsonl"),
        5,
        "a current rollout stays"
    );
    assert_eq!(mtime(&conn, "/c/four.jsonl"), -1, "fix 5 covers Claude");
    assert_eq!(
        mtime(&conn, "/g/chats/four.jsonl"),
        5,
        "fix 5 excludes Gemini"
    );
    assert_eq!(mtime(&conn, "/c/current.jsonl"), 5, "current Claude stays");
    assert_eq!(
        mtime(&conn, "/c/archived.jsonl"),
        5,
        "archived Claude stays"
    );
}

#[test]
fn claude_view_evidence_is_repaired_from_unchanged_source() {
    let _env = INDEX_ENV.lock().unwrap_or_else(|e| e.into_inner());
    let root = tempfile::tempdir().unwrap();
    std::env::set_var("SESSIONWIKI_DATA", root.path().join("data"));
    let home = root.path().join("claude");
    let project = home.join("projects/project");
    std::fs::create_dir_all(&project).unwrap();
    let path = project.join("session.jsonl");
    let transcript = concat!(
        "{\"type\":\"user\",\"message\":{\"content\":\"inspect and edit\"}}\n",
        "{\"type\":\"assistant\",\"message\":{\"content\":[{\"type\":\"tool_use\",\"id\":\"v\",\"name\":\"str_replace_based_edit_tool\",\"input\":{\"command\":\"view\",\"path\":\"/repo/view.rs\"}},{\"type\":\"tool_use\",\"id\":\"e\",\"name\":\"Edit\",\"input\":{\"file_path\":\"/repo/edit.rs\",\"new_string\":\"new\"}}]}}\n",
        "{\"type\":\"user\",\"message\":{\"content\":[{\"type\":\"tool_result\",\"tool_use_id\":\"v\",\"content\":\"contents\"},{\"type\":\"tool_result\",\"tool_use_id\":\"e\",\"content\":\"done\"}]}}\n"
    );
    std::fs::write(&path, transcript).unwrap();
    let adapters: Vec<Box<dyn Adapter>> = vec![Box::new(ClaudeCode::in_home(&home))];
    let mut conn = index::open().unwrap();
    index::sync_with(&mut conn, &adapters, None).unwrap();
    let path = path.to_str().unwrap();
    let (id, original_mtime, original_size): (String, i64, i64) = conn
        .query_row(
            "SELECT session_id, mtime, size FROM files WHERE path = ?1",
            [path],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(index::files_for(&conn, &id).unwrap(), ["/repo/edit.rs"]);

    // Simulate an older binary's cached false evidence and repeat after repair,
    // as an already-running older writer can put it back at any time.
    for _ in 0..2 {
        conn.execute("UPDATE files SET reader = 4 WHERE path = ?1", [path])
            .unwrap();
        conn.execute(
            "INSERT INTO touched(session_id, path) VALUES (?1, '/repo/view.rs')",
            [&id],
        )
        .unwrap();
        conn.execute("INSERT INTO edits(session_id, path, kind, snippet) VALUES (?1, '/repo/view.rs', 'edit', 'false')", [&id]).unwrap();
        drop(conn);
        conn = index::open().unwrap();
        assert_eq!(mtime(&conn, path), -1);
        let marked_size: i64 = conn
            .query_row("SELECT size FROM files WHERE path = ?1", [path], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(marked_size, -1);
        index::sync_with(&mut conn, &adapters, None).unwrap();
        let row: (i64, i64, i64) = conn
            .query_row(
                "SELECT mtime, size, reader FROM files WHERE path = ?1",
                [path],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(row, (original_mtime, original_size, index::READER));
        assert_eq!(index::files_for(&conn, &id).unwrap(), ["/repo/edit.rs"]);
        assert!(index::edits_for(&conn, "view.rs", 10).unwrap().is_empty());
        assert_eq!(index::edits_for(&conn, "edit.rs", 10).unwrap().len(), 1);
    }
    drop(conn);
    let conn = index::open().unwrap();
    assert_eq!(
        mtime(&conn, path),
        original_mtime,
        "current row stays unmarked"
    );
    assert_eq!(std::fs::read_to_string(path).unwrap(), transcript);
}

#[test]
fn openrig_seat_title_is_repaired_from_unchanged_source() {
    let _env = INDEX_ENV.lock().unwrap_or_else(|e| e.into_inner());
    let root = tempfile::tempdir().unwrap();
    std::env::set_var("SESSIONWIKI_DATA", root.path().join("data"));
    let project = root.path().join("claude/projects/project");
    std::fs::create_dir_all(&project).unwrap();
    let seat = project.join("seat.jsonl");
    std::fs::write(
        &seat,
        concat!(
            "{\"type\":\"user\",\"message\":{\"content\":\"OpenRig-generated identity context (not a project task):\\ndev@lab\\nEnd of generated identity context.\"}}\n",
            "{\"type\":\"user\",\"message\":{\"content\":\"From: lead@lab\\nTo: dev@lab\\n---\\nship the fix\\n---\\n\\u21a9 Reply: rig send lead@lab \\\"...\\\"\"}}\n"
        ),
    )
    .unwrap();
    let plain = project.join("plain.jsonl");
    std::fs::write(
        &plain,
        "{\"type\":\"user\",\"message\":{\"content\":\"plain task\"}}\n",
    )
    .unwrap();
    let adapters: Vec<Box<dyn Adapter>> =
        vec![Box::new(ClaudeCode::in_home(root.path().join("claude")))];
    let mut conn = index::open().unwrap();
    index::sync_with(&mut conn, &adapters, None).unwrap();
    let title = |conn: &Connection, path: &std::path::Path| -> String {
        conn.query_row(
            "SELECT title FROM files WHERE path = ?1",
            [path.to_str().unwrap()],
            |r| r.get(0),
        )
        .unwrap()
    };
    assert_eq!(title(&conn, &seat), "ship the fix");

    // The row an older reader wrote.
    let stale = "OpenRig-generated identity context (not a project task): dev@lab End of g\u{2026}";
    conn.execute(
        "UPDATE files SET reader = 5, title = ?1 WHERE path = ?2",
        params![stale, seat.to_str().unwrap()],
    )
    .unwrap();
    conn.execute(
        "UPDATE files SET reader = 5 WHERE path = ?1",
        [plain.to_str().unwrap()],
    )
    .unwrap();
    drop(conn);
    let mut conn = index::open().unwrap();
    assert_eq!(mtime(&conn, seat.to_str().unwrap()), -1);
    assert_ne!(
        mtime(&conn, plain.to_str().unwrap()),
        -1,
        "fix 6 leaves other titles alone"
    );
    index::sync_with(&mut conn, &adapters, None).unwrap();
    assert_eq!(title(&conn, &seat), "ship the fix");
}
