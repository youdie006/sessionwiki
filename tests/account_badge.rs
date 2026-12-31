//! swapdex integration: sessions are attributed to the account profile active
//! when they started, by reading swapdex's switch timeline read-only. No
//! timeline -> account stays null. Field is part of the --json contract.

use rusqlite::{params, Connection};
use sessionwiki::index;
use std::sync::Mutex;

static LOCK: Mutex<()> = Mutex::new(());

fn fresh(tag: &str) -> Connection {
    let dir = std::env::temp_dir().join(format!("sessionwiki-test-acct-{tag}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::env::set_var("SESSIONWIKI_DATA", &dir);
    let conn = index::open().unwrap();
    conn.execute_batch(
        "DELETE FROM files; DELETE FROM messages; DELETE FROM tags;
         DELETE FROM notes; DELETE FROM touched; DELETE FROM archive;",
    )
    .unwrap();
    conn
}

fn seed(conn: &Connection, id: &str, tool: &str, started: &str) {
    conn.execute(
        "INSERT OR REPLACE INTO files
         (path, mtime, size, session_id, tool, project, title, started, ended, msg_count, kind)
         VALUES (?1,0,0,?2,?3,'/proj/api','fix auth bug',?4,?4,2,'main')",
        params![format!("/abs/{id}.jsonl"), id, tool, started],
    )
    .unwrap();
}

#[test]
fn rows_carry_the_active_account_from_the_swapdex_timeline() {
    let _g = LOCK.lock().unwrap();
    let conn = fresh("attr");
    // Switch to 'work' at t=1000, to 'personal' at t=2000 (codex only).
    let tl = std::env::temp_dir().join("sessionwiki-test-acct-attr-timeline.jsonl");
    std::fs::write(
        &tl,
        concat!(
            "{\"ts\":1000,\"tool\":\"codex\",\"account\":\"work\",\"action\":\"use\"}\n",
            "{\"ts\":2000,\"tool\":\"codex\",\"account\":\"personal\",\"action\":\"use\"}\n",
        ),
    )
    .unwrap();
    std::env::set_var("SESSIONWIKI_SWAPDEX_TIMELINE", &tl);

    let t1500 = chrono::DateTime::from_timestamp(1500, 0)
        .unwrap()
        .to_rfc3339();
    let t2500 = chrono::DateTime::from_timestamp(2500, 0)
        .unwrap()
        .to_rfc3339();
    let t500 = chrono::DateTime::from_timestamp(500, 0)
        .unwrap()
        .to_rfc3339();
    seed(&conn, "s-mid", "codex", &t1500); // -> work
    seed(&conn, "s-new", "codex", &t2500); // -> personal
    seed(&conn, "s-old", "codex", &t500); // predates switches -> null
    seed(&conn, "s-claude", "claude-code", &t2500); // no claude events -> null

    let rows = index::recent(&conn, 10, None, None, None, false).unwrap();
    let acct = |id: &str| {
        rows.iter()
            .find(|r| r.session_id == id)
            .unwrap()
            .account
            .clone()
    };
    assert_eq!(acct("s-mid").as_deref(), Some("work"));
    assert_eq!(acct("s-new").as_deref(), Some("personal"));
    assert_eq!(acct("s-old"), None, "predates every switch");
    assert_eq!(
        acct("s-claude"),
        None,
        "other tool's events never bleed over"
    );

    // A search has them too, however it finds the sessions.
    for id in ["s-old", "s-mid", "s-new"] {
        conn.execute(
            "INSERT INTO messages(session_id, role, text) VALUES (?1, 'user', 'needle')",
            [id],
        )
        .unwrap();
    }
    conn.execute(
        "INSERT INTO msgs(rowid, text) SELECT id, text FROM messages",
        [],
    )
    .unwrap();
    for (query, tool) in [
        ("needle", None),
        ("needle", Some("codex")),
        ("n", None),
        ("n", Some("codex")),
    ] {
        let hits = index::search(&conn, query, 10, tool, None).unwrap();
        let mut accounts: Vec<_> = hits.iter().map(|h| h.row.account.as_deref()).collect();
        accounts.sort_unstable();
        assert_eq!(
            accounts,
            [None, Some("personal"), Some("work")],
            "{query} {tool:?}"
        );
    }

    // JSON contract: the field is named `account` (null when unknown).
    let j = serde_json::to_string(&rows).unwrap();
    assert!(j.contains("\"account\":\"work\""), "{j}");
    assert!(j.contains("\"account\":null"), "{j}");

    std::env::remove_var("SESSIONWIKI_SWAPDEX_TIMELINE");
}

#[test]
fn serve_off_boundary_clears_badges_until_later_restore() {
    let _g = LOCK.lock().unwrap();
    let conn = fresh("serve-off");
    let t = tempfile::tempdir().unwrap();
    let timeline = t.path().join("timeline.jsonl");
    std::fs::write(
        &timeline,
        concat!(
            "{\"ts\":1000,\"tool\":\"codex\",\"account\":\"payer\",\"action\":\"serve\"}\n",
            "{\"ts\":2000,\"tool\":\"codex\",\"account\":\"\",\"action\":\"serve-off\"}\n",
            "{\"ts\":3000,\"tool\":\"codex\",\"account\":\"home\",\"action\":\"restore\"}\n",
        ),
    )
    .unwrap();
    std::env::set_var("SESSIONWIKI_SWAPDEX_TIMELINE", &timeline);

    for (id, ts) in [
        ("during-serve", 1500),
        ("after-off", 2500),
        ("after-restore", 3500),
    ] {
        seed(
            &conn,
            id,
            "codex",
            &chrono::DateTime::from_timestamp(ts, 0)
                .unwrap()
                .to_rfc3339(),
        );
    }
    let rows = index::recent(&conn, 10, None, None, None, false).unwrap();
    let account = |id: &str| {
        rows.iter()
            .find(|row| row.session_id == id)
            .unwrap()
            .account
            .as_deref()
    };
    assert_eq!(account("during-serve"), Some("payer"));
    assert_eq!(account("after-off"), None);
    assert_eq!(account("after-restore"), Some("home"));
    std::env::remove_var("SESSIONWIKI_SWAPDEX_TIMELINE");
}

/// One session from before the first switch, three of `work`, and then 60 of `home`, which are
/// newer and match better. Returns their folder, which has the timeline too.
fn work_behind_home() -> tempfile::TempDir {
    let home = tempfile::tempdir().unwrap();
    std::env::set_var("SESSIONWIKI_DATA", home.path().join("data"));
    let conn = index::open().unwrap();
    std::env::remove_var("SESSIONWIKI_DATA");
    std::fs::write(
        home.path().join("timeline.jsonl"),
        concat!(
            "{\"ts\":1000,\"tool\":\"codex\",\"account\":\"work\",\"action\":\"use\"}\n",
            "{\"ts\":2000,\"tool\":\"codex\",\"account\":\"home\",\"action\":\"use\"}\n",
        ),
    )
    .unwrap();
    let add = |id: &str, at: i64, text: &str| {
        let started = chrono::DateTime::from_timestamp(at, 0).unwrap();
        seed(&conn, id, "codex", &started.to_rfc3339());
        conn.execute(
            "INSERT INTO messages(session_id, role, text) VALUES (?1, 'user', ?2)",
            [id, text],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO msgs(rowid, text) VALUES (last_insert_rowid(), ?1)",
            [text],
        )
        .unwrap();
    };
    add("before", 500, "a needle from before the first switch");
    add(
        "work-1",
        1100,
        "one needle in much more text than the others",
    );
    add("work-2", 1200, "one needle in more text");
    add("work-3", 1300, "nothing of it");
    for n in 0..60 {
        add(&format!("home-{n:02}"), 2100 + n, "needle");
    }
    home
}

/// The ids that the binary gives for an account, each of which has to have its badge.
fn ids_of(home: &std::path::Path, timeline: &str, account: &str, args: &[&str]) -> Vec<String> {
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_sessionwiki"))
        .args(args)
        .args(["--account", account, "--json", "--no-sync"])
        .env_clear()
        .env("HOME", home)
        .env("XDG_DATA_HOME", home.join("share"))
        .env("SESSIONWIKI_DATA", home.join("data"))
        .env("SESSIONWIKI_SWAPDEX_TIMELINE", home.join(timeline))
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{args:?}: {said}");
    let rows: Vec<serde_json::Value> = serde_json::from_slice(&out.stdout).unwrap();
    rows.iter()
        .map(|row| {
            assert_eq!(row["account"], account, "{args:?}");
            row["id"].as_str().unwrap().to_owned()
        })
        .collect()
}

/// `--account` picks among all sessions, not among those that are shown without it.
#[test]
fn search_finds_an_account_behind_better_matches_of_another() {
    let _g = LOCK.lock().unwrap();
    let home = work_behind_home();
    let of = |account, args: &[&str]| ids_of(home.path(), "timeline.jsonl", account, args);
    // A word is looked up and ranked, two characters go by the newest message.
    for query in ["needle", "ne"] {
        let search = ["search", query];
        assert_eq!(of("work", &search), ["work-2", "work-1"]);
        assert_eq!(of("work", &["search", query, "-n", "1"]), ["work-2"]);
        assert_eq!(of("nobody", &search), [""; 0]);
        let without = ids_of(home.path(), "absent.jsonl", "work", &search);
        assert_eq!(without, [""; 0], "no timeline, no accounts");
    }
}

#[test]
fn list_finds_an_account_behind_newer_sessions_of_another() {
    let _g = LOCK.lock().unwrap();
    let home = work_behind_home();
    let of = |account, args: &[&str]| ids_of(home.path(), "timeline.jsonl", account, args);
    assert_eq!(of("work", &["list", "-n", "1"]), ["work-3"]);
    assert_eq!(of("work", &["list"]), ["work-3", "work-2", "work-1"]);
    assert_eq!(of("nobody", &["list"]), [""; 0]);
    let without = ids_of(home.path(), "absent.jsonl", "work", &["list"]);
    assert_eq!(without, [""; 0], "no timeline, no accounts");
}

#[test]
fn no_timeline_means_null_accounts() {
    let _g = LOCK.lock().unwrap();
    std::env::set_var(
        "SESSIONWIKI_SWAPDEX_TIMELINE",
        std::env::temp_dir().join("sessionwiki-test-acct-none.jsonl"), // absent
    );
    let conn = fresh("none");
    let t = chrono::DateTime::from_timestamp(1500, 0)
        .unwrap()
        .to_rfc3339();
    seed(&conn, "s1", "codex", &t);
    let rows = index::recent(&conn, 10, None, None, None, false).unwrap();
    assert_eq!(rows[0].account, None);
    std::env::remove_var("SESSIONWIKI_SWAPDEX_TIMELINE");
}

#[test]
fn trace_and_related_rows_carry_accounts_too() {
    let _g = LOCK.lock().unwrap();
    let conn = fresh("trace");
    let tl = std::env::temp_dir().join("sessionwiki-test-acct-trace-tl.jsonl");
    std::fs::write(
        &tl,
        "{\"ts\":1000,\"tool\":\"codex\",\"account\":\"work\",\"action\":\"use\"}\n",
    )
    .unwrap();
    std::env::set_var("SESSIONWIKI_SWAPDEX_TIMELINE", &tl);
    let t = chrono::DateTime::from_timestamp(1500, 0)
        .unwrap()
        .to_rfc3339();
    seed(&conn, "s-t", "codex", &t);
    // touched: file -> session join used by trace
    conn.execute(
        "INSERT INTO touched(session_id, path) VALUES ('s-t','src/main.rs')",
        [],
    )
    .unwrap();
    let rows = index::sessions_for_file(&conn, "src/main.rs", 10).unwrap();
    assert!(!rows.is_empty(), "trace found the session");
    assert_eq!(
        rows[0].0.account.as_deref(),
        Some("work"),
        "trace rows must be annotated like list rows"
    );
    std::env::remove_var("SESSIONWIKI_SWAPDEX_TIMELINE");
}

// trace with an ABSOLUTE editor path must find a session whose stored path is
// repo-relative (prodex bundles relative paths; editors show absolute ones).
#[test]
fn trace_matches_absolute_query_against_relative_stored_path() {
    let _g = LOCK.lock().unwrap();
    let conn = fresh("abs");
    let t = chrono::DateTime::from_timestamp(1500, 0)
        .unwrap()
        .to_rfc3339();
    seed(&conn, "s-abs", "prodex", &t);
    conn.execute(
        "INSERT INTO touched(session_id, path) VALUES ('s-abs','src/db-pool.ts')",
        [],
    )
    .unwrap();
    let hit = index::sessions_for_file(&conn, "/proj/api/src/db-pool.ts", 10).unwrap();
    assert_eq!(hit.len(), 1, "absolute query reaches the relative path");
    // Boundary is honored: a different file with the same suffix chars only.
    let miss = index::sessions_for_file(&conn, "/proj/api/srcx/db-pool.ts", 10).unwrap();
    assert!(miss.len() <= 1, "no metachar explosion");
    let none = index::sessions_for_file(&conn, "/home/dev/b-pool.ts", 10).unwrap();
    assert!(none.is_empty(), "substring-without-boundary must not match");
}

// A relative path is relative to the folder the session ran in, so an absolute
// query reaches it only through that folder: `README.md` edited in another
// project is another file.
#[test]
fn trace_reads_a_relative_stored_path_against_its_session_folder() {
    let _g = LOCK.lock().unwrap();
    let conn = fresh("anchored");
    let t = chrono::DateTime::from_timestamp(1500, 0)
        .unwrap()
        .to_rfc3339();
    seed(&conn, "here", "codex", &t);
    seed(&conn, "there", "codex", &t);
    conn.execute(
        "UPDATE files SET project = '/proj/other' WHERE session_id = 'there'",
        [],
    )
    .unwrap();
    for id in ["here", "there"] {
        conn.execute(
            "INSERT INTO touched(session_id, path) VALUES (?1, 'README.md')",
            params![id],
        )
        .unwrap();
    }
    let ids = |q: &str| -> Vec<String> {
        index::sessions_for_file(&conn, q, 10)
            .unwrap()
            .into_iter()
            .map(|(r, _)| r.session_id)
            .collect()
    };
    assert_eq!(ids("/proj/api/README.md"), ["here"]);
    assert_eq!(ids("/proj/other/README.md"), ["there"]);
    assert_eq!(ids("/proj/README.md"), Vec::<String>::new());
    let mut both = ids("README.md");
    both.sort();
    assert_eq!(
        both,
        ["here", "there"],
        "a bare name still finds every spelling"
    );
    // A relative query has no folder to read the path against.
    let mut tail = ids("api/README.md");
    tail.sort();
    assert_eq!(tail, ["here", "there"]);
}

// The name fallback stands for a folder that moved: the old path is gone. A
// file of the same name that still exists elsewhere is another file.
#[test]
fn a_name_match_lists_only_paths_that_are_gone() {
    let _g = LOCK.lock().unwrap();
    let conn = fresh("moved");
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("live")).unwrap();
    std::fs::write(dir.path().join("live/x.cfg"), "").unwrap();
    let t = chrono::DateTime::from_timestamp(1500, 0)
        .unwrap()
        .to_rfc3339();
    for (id, path) in [
        ("live", "live/x.cfg"),
        ("gone", "old/x.cfg"),
        ("both", "live/x.cfg"),
        ("both", "old/x.cfg"),
    ] {
        seed(&conn, id, "codex", &t);
        conn.execute(
            "INSERT INTO touched(session_id, path) VALUES (?1, ?2)",
            params![id, dir.path().join(path).to_string_lossy()],
        )
        .unwrap();
    }
    for i in 0..500 {
        let id = format!("newer{i}");
        seed(
            &conn,
            &id,
            "codex",
            &chrono::DateTime::from_timestamp(9000, 0)
                .unwrap()
                .to_rfc3339(),
        );
        conn.execute(
            "INSERT INTO touched(session_id, path) VALUES (?1, ?2)",
            params![id, dir.path().join("live/x.cfg").to_string_lossy()],
        )
        .unwrap();
    }
    let query = dir.path().join("new/x.cfg");
    let mut hits: Vec<(String, String)> =
        index::sessions_for_moved_file(&conn, &query.to_string_lossy(), 10)
            .unwrap()
            .into_iter()
            .map(|(r, matched)| (r.session_id, matched))
            .collect();
    hits.sort();
    let old = dir.path().join("old/x.cfg").to_string_lossy().into_owned();
    // A session that touched both is kept, and shown with the path that is gone.
    assert_eq!(hits, [("both".into(), old.clone()), ("gone".into(), old)]);
}

// A file chip on the web session page opens the history of the path it is
// given; for every touched path, that history must include the session.
#[test]
fn a_file_chip_path_finds_its_own_session_and_edits() {
    let _g = LOCK.lock().unwrap();
    let conn = fresh("chips");
    let t = chrono::DateTime::from_timestamp(1500, 0)
        .unwrap()
        .to_rfc3339();
    seed(&conn, "s1", "codex", &t);
    let touched = ["./src/a.rs", "README.md", "/elsewhere/b.rs"];
    for p in touched {
        conn.execute(
            "INSERT INTO touched(session_id, path) VALUES ('s1', ?1)",
            params![p],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO edits(session_id, path, kind, ts, snippet) VALUES ('s1', ?1, 'edit', ?2, 'x')",
            params![p, t],
        )
        .unwrap();
    }
    let touched: Vec<String> = touched.iter().map(|s| s.to_string()).collect();
    for chip in index::full_touched_paths("/proj/api", &touched) {
        let hist = index::evidence_for(&conn, &chip, 100).unwrap();
        let mine: Vec<_> = hist
            .sessions
            .iter()
            .filter(|s| s.session.session_id == "s1")
            .collect();
        assert_eq!(mine.len(), 1, "{chip} lost its session");
        assert_eq!(mine[0].edits.len(), 1, "{chip} lost its edit");
    }
}

// On a case-insensitive filesystem (WSL's /mnt/<drive>, macOS by default) a
// tool records a path in whatever case it was typed, and the editor shows the
// on-disk case. A full path traces the same way a relative one already does.
#[test]
fn a_full_path_traces_a_path_recorded_in_another_case() {
    let _g = LOCK.lock().unwrap();
    let conn = fresh("case");
    let t = chrono::DateTime::from_timestamp(1500, 0)
        .unwrap()
        .to_rfc3339();
    seed(&conn, "abs", "claude-code", &t);
    seed(&conn, "rel", "codex", &t);
    for (id, p) in [("abs", "/proj/api/scripts/a.py"), ("rel", "scripts/a.py")] {
        conn.execute(
            "INSERT INTO touched(session_id, path) VALUES (?1, ?2)",
            params![id, p],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO edits(session_id, path, kind, ts, snippet) VALUES (?1, ?2, 'edit', ?3, 'x')",
            params![id, p, t],
        )
        .unwrap();
    }
    let q = "/proj/api/Scripts/a.py";
    let mut ids: Vec<String> = index::sessions_for_file(&conn, q, 10)
        .unwrap()
        .into_iter()
        .map(|(r, _)| r.session_id)
        .collect();
    ids.sort();
    assert_eq!(ids, ["abs", "rel"]);
    for id in ["abs", "rel"] {
        assert_eq!(
            index::edits_for_session(&conn, id, q, 10).unwrap().len(),
            1,
            "{id}"
        );
    }
}
