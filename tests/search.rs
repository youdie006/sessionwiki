//! Search semantics and tokenizer configuration against a disposable index.

use rusqlite::{params, Connection};
use sessionwiki::adapters::{Adapter, Discovered};
use sessionwiki::index;
use sessionwiki::model::{Message, Role, Session};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

static LOCK: Mutex<()> = Mutex::new(());

fn fresh_index() -> (Connection, PathBuf) {
    let dir = std::env::temp_dir().join(format!("sessionwiki-test-search-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::env::set_var("SESSIONWIKI_DATA", &dir);
    let conn = index::open().unwrap();
    (conn, dir)
}

fn seed_message(conn: &Connection, id: &str, text: &str) {
    seed_role_message(conn, id, Role::User, text);
}

fn seed_role_message(conn: &Connection, id: &str, role: Role, text: &str) {
    conn.execute(
        "INSERT OR REPLACE INTO files
         (path, mtime, size, session_id, tool, project, title, started, ended, msg_count, kind)
         VALUES (?1, 0, 0, ?2, 'codex', '/search', ?2, '2026-06-10T10:00:00+00:00',
                 '2026-06-10T10:00:00+00:00', 1, 'main')",
        params![format!("/fake/{id}.jsonl"), id],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO messages(session_id, role, text) VALUES (?1, ?2, ?3)",
        params![id, role.label(), text],
    )
    .unwrap();
    let message_id = conn.last_insert_rowid();
    conn.execute(
        "INSERT INTO msgs(rowid, text) VALUES (?1, ?2)",
        params![message_id, text],
    )
    .unwrap();
}

#[test]
fn role_filter_excludes_tool_only_matches_and_leaves_default_search_unchanged() {
    let _guard = LOCK.lock().unwrap();
    let (conn, _) = fresh_index();
    seed_role_message(
        &conn,
        "tool-only",
        Role::Tool,
        "unique needle from command output",
    );

    let hits = index::search(&conn, "unique needle", 10, None, None).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].role, "tool");

    let conversation = [Role::User, Role::Assistant];
    assert!(
        index::search_with_roles(&conn, "unique needle", 10, None, None, Some(&conversation),)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn role_filter_returns_the_best_allowed_message_for_each_session() {
    let _guard = LOCK.lock().unwrap();
    let (conn, _) = fresh_index();
    seed_role_message(&conn, "mixed-roles", Role::Tool, "beacon");
    seed_role_message(&conn, "mixed-roles", Role::Assistant, "assistant beacon");

    let unfiltered = index::search(&conn, "beacon", 10, None, None).unwrap();
    assert_eq!(unfiltered[0].role, "tool");

    let conversation = [Role::User, Role::Assistant];
    let hits =
        index::search_with_roles(&conn, "beacon", 10, None, None, Some(&conversation)).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].row.session_id, "mixed-roles");
    assert_eq!(hits[0].role, "assistant");
    assert!(
        hits[0].snippet.contains("assistant"),
        "{:?}",
        hits[0].snippet
    );
}

#[test]
fn role_filter_runs_before_the_fts_candidate_cap() {
    let _guard = LOCK.lock().unwrap();
    let (mut conn, _) = fresh_index();
    let tx = conn.transaction().unwrap();
    let mut insert_file = tx
        .prepare_cached(
            "INSERT INTO files
             (path, mtime, size, session_id, tool, project, title, started, ended, msg_count, kind)
             VALUES (?1, 0, 0, ?2, 'codex', '/search', ?2, '2026-06-10T10:00:00+00:00',
                     '2026-06-10T10:00:00+00:00', 1, 'main')",
        )
        .unwrap();
    let mut insert_message = tx
        .prepare_cached(
            "INSERT INTO messages(session_id, role, text) VALUES (?1, 'tool', 'rankneedle')",
        )
        .unwrap();
    let mut insert_fts = tx
        .prepare_cached("INSERT INTO msgs(rowid, text) VALUES (?1, 'rankneedle')")
        .unwrap();
    for n in 0..4_001 {
        let id = format!("tool-overflow-{n:04}");
        insert_file
            .execute(params![format!("/fake/{id}.jsonl"), id])
            .unwrap();
        insert_message.execute(params![id]).unwrap();
        insert_fts.execute(params![tx.last_insert_rowid()]).unwrap();
    }
    drop(insert_fts);
    drop(insert_message);
    drop(insert_file);
    tx.commit().unwrap();

    let long_context = format!("{}rankneedle", "background ".repeat(500));
    seed_role_message(&conn, "assistant-after-cap", Role::Assistant, &long_context);

    let unfiltered = index::search(&conn, "rankneedle", 10, None, None).unwrap();
    assert!(unfiltered
        .iter()
        .all(|hit| hit.row.session_id != "assistant-after-cap"));

    let assistant = [Role::Assistant];
    let filtered =
        index::search_with_roles(&conn, "rankneedle", 10, None, None, Some(&assistant)).unwrap();
    assert_eq!(filtered.len(), 1);
    assert_eq!(filtered[0].row.session_id, "assistant-after-cap");
}

/// A short term next to a longer one filters the FTS candidates before the
/// rank cap, as the role filter does. Filtering after it searched only the 4,000
/// best-ranked messages for the longer term: on a real index, "proxy" with
/// "버그" found 3 sessions instead of 30.
#[test]
fn short_terms_filter_before_the_fts_candidate_cap() {
    let _guard = LOCK.lock().unwrap();
    let (mut conn, _) = fresh_index();
    let tx = conn.transaction().unwrap();
    let mut insert_file = tx
        .prepare_cached(
            "INSERT INTO files
             (path, mtime, size, session_id, tool, project, title, started, ended, msg_count, kind)
             VALUES (?1, 0, 0, ?2, 'codex', '/search', ?2, '2026-06-10T10:00:00+00:00',
                     '2026-06-10T10:00:00+00:00', 1, 'main')",
        )
        .unwrap();
    let mut insert_message = tx
        .prepare_cached(
            "INSERT INTO messages(session_id, role, text) VALUES (?1, 'user', 'rankneedle')",
        )
        .unwrap();
    let mut insert_fts = tx
        .prepare_cached("INSERT INTO msgs(rowid, text) VALUES (?1, 'rankneedle')")
        .unwrap();
    for n in 0..4_001 {
        let id = format!("ranked-{n:04}");
        insert_file
            .execute(params![format!("/fake/{id}.jsonl"), id])
            .unwrap();
        insert_message.execute(params![id]).unwrap();
        insert_fts.execute(params![tx.last_insert_rowid()]).unwrap();
    }
    drop(insert_fts);
    drop(insert_message);
    drop(insert_file);
    tx.commit().unwrap();

    let long_context = format!("{}rankneedle with 버그", "background ".repeat(500));
    seed_message(&conn, "below-the-cap", &long_context);

    let hits = index::search(&conn, "rankneedle 버그", 10, None, None).unwrap();
    let ids: Vec<_> = hits.iter().map(|hit| hit.row.session_id.as_str()).collect();
    assert_eq!(ids, ["below-the-cap"]);
}

#[test]
fn role_filter_applies_to_the_short_term_like_path() {
    let _guard = LOCK.lock().unwrap();
    let (conn, _) = fresh_index();
    seed_role_message(
        &conn,
        "short-term",
        Role::Assistant,
        "xy in the assistant reply",
    );
    seed_role_message(&conn, "short-term", Role::Tool, "xy in newer tool output");

    let assistant = [Role::Assistant];
    let hits = index::search_with_roles(&conn, "xy", 10, None, None, Some(&assistant)).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].role, "assistant");
    assert!(hits[0].snippet.contains("assistant reply"));
}

#[test]
fn cli_rejects_roles_the_index_does_not_store() {
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_sessionwiki"))
        .args(["search", "needle", "--role", "system", "--no-sync"])
        .output()
        .unwrap();

    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("role must be user, assistant, or tool"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn cli_accepts_comma_separated_search_roles() {
    let data = tempfile::tempdir().unwrap();
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_sessionwiki"))
        .args(["search", "needle", "--role", "user,assistant", "--no-sync"])
        .env("SESSIONWIKI_DATA", data.path())
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn new_index_defaults_to_trigram_and_creates_external_content_fts() {
    let _guard = LOCK.lock().unwrap();
    let (conn, _) = fresh_index();

    assert_eq!(index::tokenizer_spec(&conn).unwrap(), "trigram");
    let ddl: String = conn
        .query_row(
            "SELECT sql FROM sqlite_master WHERE name = 'msgs'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(ddl.contains("content='messages'"), "{ddl}");
    assert!(ddl.contains("content_rowid='id'"), "{ddl}");
    assert!(ddl.contains("tokenize='trigram'"), "{ddl}");
    let version: i64 = conn
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .unwrap();
    assert_eq!(version, index::SCHEMA_VERSION);
}

#[test]
fn opening_current_index_succeeds_while_another_connection_holds_write_lock() {
    let _guard = LOCK.lock().unwrap();
    let (conn, _) = fresh_index();
    seed_message(&conn, "writer-lock", "searchable result");

    let blocker = Connection::open(index::db_path().unwrap()).unwrap();
    blocker
        .busy_timeout(std::time::Duration::from_millis(5_000))
        .unwrap();
    blocker.execute_batch("BEGIN IMMEDIATE").unwrap();

    let open_and_search = (|| -> anyhow::Result<Vec<index::Hit>> {
        let reopened = index::open()?;
        index::search(&reopened, "searchable result", 10, None, None)
    })();
    blocker.execute_batch("ROLLBACK").unwrap();

    let hits = open_and_search.expect("current index open and search should not need a write lock");
    assert!(hits.iter().any(|hit| hit.row.session_id == "writer-lock"));
}

#[test]
fn unquoted_terms_match_when_separated_in_one_message() {
    let _guard = LOCK.lock().unwrap();
    let (conn, _) = fresh_index();
    seed_message(
        &conn,
        "separated",
        "alpha appears early; the matching word comes much later: beta.",
    );

    let hits = index::search(&conn, "alpha beta", 10, None, None).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].row.session_id, "separated");
}

#[test]
fn trigram_phrases_preserve_whitespace_and_require_adjacency() {
    let _guard = LOCK.lock().unwrap();
    let (conn, _) = fresh_index();
    seed_message(&conn, "wrapped", "before alpha\n  beta after");
    seed_message(&conn, "adjacent", "before alpha beta after");
    seed_message(&conn, "apart", "before alpha elsewhere beta after");

    let hits = index::search(&conn, "\"alpha beta\"", 10, None, None).unwrap();
    let ids: Vec<_> = hits.iter().map(|hit| hit.row.session_id.as_str()).collect();
    assert_eq!(ids, ["adjacent"]);

    let hits = index::search(&conn, "\"alpha beta", 10, None, None).unwrap();
    let ids: Vec<_> = hits.iter().map(|hit| hit.row.session_id.as_str()).collect();
    assert_eq!(
        ids,
        ["adjacent"],
        "an unmatched quote opens a phrase to end"
    );

    let hits = index::search(&conn, "\"alpha\n  beta\"", 10, None, None).unwrap();
    let ids: Vec<_> = hits.iter().map(|hit| hit.row.session_id.as_str()).collect();
    assert_eq!(ids, ["wrapped"]);
}

#[test]
fn terms_in_different_messages_of_one_session_do_not_match() {
    let _guard = LOCK.lock().unwrap();
    let (conn, _) = fresh_index();
    seed_message(&conn, "split", "alpha is in this message");
    seed_message(&conn, "split", "beta is in another message");

    assert!(index::search(&conn, "alpha beta", 10, None, None)
        .unwrap()
        .is_empty());
}

#[test]
fn mixed_short_long_and_all_short_terms_are_anded() {
    let _guard = LOCK.lock().unwrap();
    let (conn, _) = fresh_index();
    seed_message(&conn, "mixed", "the DB reconnect can retry");
    let hits = index::search(&conn, "DB retry", 10, None, None).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].row.session_id, "mixed");

    seed_message(&conn, "all-short", "use db with id");
    seed_message(&conn, "split-short", "db in one message");
    seed_message(&conn, "split-short", "id in another message");
    let hits = index::search(&conn, "db id", 10, None, None).unwrap();
    let ids: Vec<_> = hits.iter().map(|hit| hit.row.session_id.as_str()).collect();
    assert_eq!(ids, ["all-short"]);
}

#[test]
fn quotes_and_fts_operator_words_are_searched_as_text() {
    let _guard = LOCK.lock().unwrap();
    let (conn, _) = fresh_index();
    seed_message(
        &conn,
        "operators",
        "literal AND OR NEAR * marker; say \"hello\" here",
    );

    let hits = index::search(&conn, "AND \"OR\" NEAR *", 10, None, None).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].row.session_id, "operators");

    let hits = index::search(&conn, "\"say \"\"hello\"\"\"", 10, None, None).unwrap();
    assert_eq!(hits.len(), 1, "escaped quotes remain searchable text");
    assert_eq!(hits[0].row.session_id, "operators");
}

#[test]
fn snippets_highlight_all_short_terms_on_the_like_path() {
    let _guard = LOCK.lock().unwrap();
    let (conn, _) = fresh_index();
    seed_message(
        &conn,
        "snippet",
        "first words db among records and id near the end",
    );

    let hits = index::search(&conn, "db id", 10, None, None).unwrap();
    assert_eq!(hits.len(), 1);
    assert!(hits[0].snippet.contains("\u{2}db\u{3}"));
    assert!(hits[0].snippet.contains("\u{2}id\u{3}"));
}

#[test]
fn fts_snippets_highlight_terms_and_exact_phrase_whitespace() {
    let _guard = LOCK.lock().unwrap();
    let (conn, _) = fresh_index();
    seed_message(&conn, "snippet-fts", "first alpha\n  beta");

    let hits = index::search(&conn, "first \"alpha\n  beta\"", 10, None, None).unwrap();
    assert_eq!(hits.len(), 1);
    assert!(hits[0].snippet.contains("\u{2}first\u{3}"));
    assert!(hits[0].snippet.contains("\u{2}alpha\n  beta\u{3}"));
}

struct SearchAdapter {
    source: PathBuf,
    parses: Arc<AtomicUsize>,
}

impl Adapter for SearchAdapter {
    fn name(&self) -> &'static str {
        "search-fixture"
    }

    fn root(&self) -> Option<PathBuf> {
        self.source.parent().map(Path::to_path_buf)
    }

    fn discover(&self) -> Discovered {
        vec![self.source.clone()].into()
    }

    fn parse(&self, path: &Path) -> anyhow::Result<Session> {
        self.parses.fetch_add(1, Ordering::SeqCst);
        Ok(Session {
            id: "reindexed-session".into(),
            tool: self.name(),
            path: path.into(),
            project: "/search".into(),
            started: None,
            ended: None,
            title: "reindex fixture".into(),
            subagent: false,
            messages: vec![Message {
                role: Role::User,
                text: std::fs::read_to_string(path)?,
                ts: None,
                tool: None,
            }],
            touched: vec![],
            edits: vec![],
        })
    }
}

fn adapter(source: PathBuf, parses: Arc<AtomicUsize>) -> Vec<Box<dyn Adapter>> {
    vec![Box::new(SearchAdapter { source, parses })]
}

#[test]
fn unicode61_persists_rebuilds_fts_without_parsing_and_matches_wrapped_phrase() {
    let _guard = LOCK.lock().unwrap();
    let (mut conn, dir) = fresh_index();
    let source = dir.join("session.txt");
    std::fs::write(&source, "before alpha\n  beta after").unwrap();
    let parses = Arc::new(AtomicUsize::new(0));
    let adapters = adapter(source.clone(), parses.clone());

    index::sync_with(&mut conn, &adapters, None).unwrap();
    let parse_count = parses.load(Ordering::SeqCst);
    assert_eq!(parse_count, 1);
    assert!(index::set_tokenizer_spec(&conn, "unicode61").unwrap());
    assert!(!index::set_tokenizer_spec(&conn, "unicode61").unwrap());
    assert_eq!(parses.load(Ordering::SeqCst), parse_count);

    let raw: String = conn
        .query_row(
            "SELECT text FROM messages WHERE session_id = 'reindexed-session'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(raw, "before alpha\n  beta after");
    drop(conn);

    let conn = index::open().unwrap();
    assert_eq!(index::tokenizer_spec(&conn).unwrap(), "unicode61");
    let hits = index::search(&conn, "\"alpha beta\"", 10, None, None).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].row.session_id, "reindexed-session");
}

#[test]
fn unicode61_finds_short_words_through_fts_not_substring_like() {
    let _guard = LOCK.lock().unwrap();
    let (conn, _) = fresh_index();
    seed_message(&conn, "word", "the id is here");
    seed_message(&conn, "substring", "identity is here");
    index::set_tokenizer_spec(&conn, "unicode61").unwrap();

    let hits = index::search(&conn, "id", 10, None, None).unwrap();
    let ids: Vec<_> = hits.iter().map(|hit| hit.row.session_id.as_str()).collect();
    assert_eq!(ids, ["word"]);
}

#[test]
fn unicode61_tokenless_punctuation_term_returns_no_hits_without_sql_error() {
    let _guard = LOCK.lock().unwrap();
    let (conn, _) = fresh_index();
    seed_message(&conn, "punctuation", "ordinary searchable words");
    index::set_tokenizer_spec(&conn, "unicode61").unwrap();

    assert!(index::search(&conn, "***", 10, None, None)
        .unwrap()
        .is_empty());
}

#[test]
fn invalid_tokenizer_leaves_existing_index_and_setting_unchanged() {
    let _guard = LOCK.lock().unwrap();
    let (conn, _) = fresh_index();
    seed_message(&conn, "preserved", "searchable words remain");
    let ddl: String = conn
        .query_row(
            "SELECT sql FROM sqlite_master WHERE name = 'msgs'",
            [],
            |row| row.get(0),
        )
        .unwrap();

    assert!(index::set_tokenizer_spec(&conn, "unicode61 unknown_option").is_err());
    assert_eq!(index::tokenizer_spec(&conn).unwrap(), "trigram");
    let after: String = conn
        .query_row(
            "SELECT sql FROM sqlite_master WHERE name = 'msgs'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(after, ddl);
    assert_eq!(
        index::search(&conn, "searchable words", 10, None, None)
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn tokenizer_spec_with_quotes_cannot_inject_sql() {
    let _guard = LOCK.lock().unwrap();
    let (conn, _) = fresh_index();
    seed_message(&conn, "preserved", "searchable words remain");

    let malicious = "trigram'); DROP TABLE messages; --";
    assert!(index::set_tokenizer_spec(&conn, malicious).is_err());
    assert_eq!(index::tokenizer_spec(&conn).unwrap(), "trigram");
    let messages: i64 = conn
        .query_row("SELECT count(*) FROM messages", [], |row| row.get(0))
        .unwrap();
    assert_eq!(messages, 1);

    let quoted = "unicode61 tokenchars '._-'";
    assert!(index::set_tokenizer_spec(&conn, quoted).unwrap());
    assert_eq!(index::tokenizer_spec(&conn).unwrap(), quoted);
    let messages: i64 = conn
        .query_row("SELECT count(*) FROM messages", [], |row| row.get(0))
        .unwrap();
    assert_eq!(messages, 1);
}

#[test]
fn cache_rebuild_uses_the_stored_tokenizer() {
    let _guard = LOCK.lock().unwrap();
    let (conn, _) = fresh_index();
    index::set_tokenizer_spec(&conn, "unicode61").unwrap();
    conn.pragma_update(None, "user_version", 0i64).unwrap();
    drop(conn);

    let conn = index::open().unwrap();
    assert_eq!(index::tokenizer_spec(&conn).unwrap(), "unicode61");
    let ddl: String = conn
        .query_row(
            "SELECT sql FROM sqlite_master WHERE name = 'msgs'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(ddl.contains("tokenize='unicode61'"), "{ddl}");
}

/// Short terms are not refused: most Korean nouns have two syllables, and a
/// query of them alone is reasonable. Only an empty query is.
#[test]
fn mcp_guard_refuses_only_an_empty_query() {
    let _guard = LOCK.lock().unwrap();
    let (conn, _) = fresh_index();
    assert!(index::mcp_search_guard(&conn, "xy").unwrap().is_none());
    assert!(index::mcp_search_guard(&conn, "계정").unwrap().is_none());
    assert!(index::mcp_search_guard(&conn, "xyz").unwrap().is_none());
    assert!(index::mcp_search_guard(&conn, "   ").unwrap().is_some());

    index::set_tokenizer_spec(&conn, "unicode61").unwrap();
    assert!(index::mcp_search_guard(&conn, "xy").unwrap().is_none());
    assert!(index::mcp_search_guard(&conn, "   ").unwrap().is_some());
}

fn found_ids(hits: &[index::Hit]) -> Vec<&str> {
    hits.iter().map(|h| h.row.session_id.as_str()).collect()
}

/// Terms of two characters are found in every session, however few messages the caller lets
/// a search read. Only terms that the index cannot look up are bounded, and say so.
#[test]
fn a_bounded_search_reaches_the_oldest_message_for_two_characters() {
    let _guard = LOCK.lock().unwrap();
    let (conn, _) = fresh_index();
    seed_message(&conn, "oldest", "계정 전환 in the oldest session");
    seed_message(&conn, "middle", "계정 전환 in the middle session");
    seed_message(&conn, "newest", "계정 전환 in the newest session");
    let bounded = |query: &str, limit: usize, rows: usize| {
        index::search_bounded(&conn, query, limit, None, None, None, rows).unwrap()
    };

    let found = bounded("계정 전환", 10, 1);
    assert_eq!(found_ids(&found.hits), ["newest", "middle", "oldest"]);
    assert_eq!(found.newest_only, None);
    assert_eq!(found.terms, 2);
    // One of them is enough.
    let found = bounded("계정 in 전", 10, 1);
    assert_eq!(found_ids(&found.hits), ["newest", "middle", "oldest"]);
    assert_eq!(found.newest_only, None);

    // A single character needs the index of how messages end, which an older index has not.
    let found = bounded("계", 10, 1);
    assert_eq!(found_ids(&found.hits), ["newest", "middle", "oldest"]);
    assert_eq!(found.newest_only, None);
    without_ends(&conn);
    let found = bounded("계", 10, 2);
    assert_eq!(found_ids(&found.hits), ["newest", "middle"]);
    assert_eq!(found.newest_only, Some(2));
    // Everything fits in the window: nothing was left unread.
    assert_eq!(bounded("계", 10, 3).newest_only, None);
    // Nor is there anything to say if there are as many as were asked for.
    let found = bounded("계", 2, 2);
    assert_eq!(found_ids(&found.hits), ["newest", "middle"]);
    assert_eq!(found.newest_only, None);

    // A term of three or more characters goes through the index, unbounded.
    let found = bounded("계정 session", 10, 1);
    assert_eq!(found.hits.len(), 3);
    assert_eq!(found.newest_only, None);

    // The bound only applies under trigram; a word tokenizer indexes short words.
    index::set_tokenizer_spec(&conn, "unicode61").unwrap();
    let found = bounded("계정", 10, 1);
    assert_eq!(found.hits.len(), 3);
    assert_eq!(found.newest_only, None);
}

/// As an earlier version has made it.
fn without_ends(conn: &Connection) {
    conn.execute_batch("DROP INDEX IF EXISTS idx_messages_end")
        .unwrap();
}

fn has_ends(conn: &Connection) -> bool {
    conn.prepare("SELECT 1 FROM sqlite_master WHERE name = 'idx_messages_end'")
        .unwrap()
        .exists([])
        .unwrap()
}

/// Wherever it is in the message, in either case.
#[test]
fn a_single_character_is_found_in_every_session() {
    let _guard = LOCK.lock().unwrap();
    let (conn, _) = fresh_index();
    for (id, text) in [
        ("first", "뷁이다"),
        ("next-to-last", "그 뷁!"),
        ("last", "이건 뷁"),
        ("last-of-two", "a뷁"),
        ("first-of-two", "뷁b"),
        ("alone", "뷁"),
        ("other", "이건 북"),
        ("empty", ""),
        ("upper", "vitamin Q"),
        ("lower", "q&a"),
    ] {
        seed_message(&conn, id, text);
    }
    let bounded = |query: &str| {
        let found = index::search_bounded(&conn, query, 10, None, None, None, 1).unwrap();
        assert_eq!(found.newest_only, None, "{query}");
        found_ids(&found.hits)
            .into_iter()
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    let all = [
        "alone",
        "first-of-two",
        "last-of-two",
        "last",
        "next-to-last",
        "first",
    ];
    assert_eq!(bounded("뷁"), all);
    assert_eq!(bounded("Q"), ["lower", "upper"]);
    assert_eq!(bounded("이 뷁"), ["last", "first"]);
    assert_eq!(bounded("뷁 없"), [""; 0]);
}

/// A search that would have to read every message makes the index of how they end, once. One
/// that cannot, as somebody else is writing or it may only read, finds the same without.
#[test]
fn a_search_for_a_single_character_makes_its_index_if_it_can() {
    let _guard = LOCK.lock().unwrap();
    let (conn, _) = fresh_index();
    seed_message(&conn, "oldest", "이건 뷁");
    seed_message(&conn, "newest", "다른 말");
    let ids = |conn: &Connection, query: &str| -> Vec<String> {
        let hits = index::search(conn, query, 10, None, None).unwrap();
        found_ids(&hits).into_iter().map(str::to_owned).collect()
    };

    // Nothing is made for what is found without it.
    without_ends(&conn);
    let one = index::search(&conn, "말", 1, None, None).unwrap();
    assert_eq!(found_ids(&one), ["newest"]);
    assert_eq!(ids(&conn, "건 뷁이 이건"), [""; 0]);
    assert_eq!(ids(&conn, "이건"), ["oldest"]);
    assert!(!has_ends(&conn));

    let writer = index::open().unwrap();
    writer.execute_batch("BEGIN IMMEDIATE").unwrap();
    let began = std::time::Instant::now();
    assert_eq!(ids(&conn, "뷁"), ["oldest"]);
    assert!(began.elapsed().as_secs() < 3, "it waited for the writer");
    assert!(!has_ends(&conn));
    writer.execute_batch("ROLLBACK").unwrap();

    let reader = index::open_readonly().unwrap();
    assert_eq!(ids(&reader, "뷁"), ["oldest"]);
    assert!(!has_ends(&conn));

    // One that may read a part only does not make it either, and says that it would help.
    let found = index::search_bounded(&conn, "뷁", 10, None, None, None, 1).unwrap();
    assert!(found.hits.is_empty() && found.index_would_help);
    assert_eq!(found.newest_only, Some(1));
    assert!(!has_ends(&conn));

    assert_eq!(ids(&conn, "뷁"), ["oldest"]);
    assert!(has_ends(&conn));
    let found = index::search_bounded(&reader, "뷁", 10, None, None, None, 1).unwrap();
    assert_eq!(found_ids(&found.hits), ["oldest"]);
    assert!(!found.index_would_help);
}

/// The index has no entry for the end of a message, nor for a message of two characters.
#[test]
fn two_characters_are_found_at_the_end_of_a_message_and_as_all_of_it() {
    let _guard = LOCK.lock().unwrap();
    let (conn, _) = fresh_index();
    for (id, text) in [
        ("start", "계정 전환"),
        ("end", "나의 계정"),
        ("after-a-newline", "a\n계정"),
        ("after-an-emoji", "\u{1F642}계정"),
        ("whole", "계정"),
        ("three", "내계정"),
        ("other", "계좌 정지"),
        ("empty", ""),
    ] {
        seed_message(&conn, id, text);
    }
    let found = index::search_bounded(&conn, "계정", 10, None, None, None, 1).unwrap();
    assert_eq!(
        found_ids(&found.hits),
        [
            "three",
            "whole",
            "after-an-emoji",
            "after-a-newline",
            "end",
            "start"
        ]
    );
    // The newest one counts, also if the index has the older ones only.
    seed_message(&conn, "start", "계정");
    let found = index::search_bounded(&conn, "계정", 1, None, None, None, 1).unwrap();
    assert_eq!(found_ids(&found.hits), ["start"]);
    assert_eq!(found.hits[0].snippet, "\u{2}계정\u{3}");
    // The same without the index of how messages end.
    let with = index::search_bounded(&conn, "계정", 10, None, None, None, 1).unwrap();
    without_ends(&conn);
    let without = index::search_bounded(&conn, "계정", 10, None, None, None, 1).unwrap();
    assert_eq!(found_ids(&with.hits), found_ids(&without.hits));
    assert_eq!(with.hits.len(), 6);
}

/// Random messages and queries of short terms, against a plain walk over the messages: the
/// newest matching message of each session, the newest session first.
#[test]
fn short_terms_find_what_a_walk_over_every_message_finds() {
    // Letters with a case, one that folds to an ASCII letter, wildcards, and wide characters.
    const LETTERS: [char; 17] = [
        '계',
        '정',
        '전',
        'a',
        'A',
        'b',
        'k',
        '\u{212A}',
        'é',
        'É',
        '%',
        '_',
        '語',
        '\u{1F642}',
        '\\',
        ' ',
        '\n',
    ];
    let _guard = LOCK.lock().unwrap();
    let timeline = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(
        timeline.path(),
        concat!(
            "{\"ts\":1000,\"tool\":\"codex\",\"account\":\"work\",\"action\":\"use\"}\n",
            "{\"ts\":1000,\"tool\":\"other\",\"account\":\"work\",\"action\":\"use\"}\n",
            "{\"ts\":2000,\"tool\":\"codex\",\"account\":\"home\",\"action\":\"use\"}\n",
        ),
    )
    .unwrap();
    std::env::set_var("SESSIONWIKI_SWAPDEX_TIMELINE", timeline.path());
    let mut state = 0x9E37_79B9_7F4A_7C15_u64;
    let mut below = move |n: usize| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        (state % n as u64) as usize
    };
    fn plain(hits: &[index::Hit]) -> Vec<(&str, &str, String)> {
        let of = |h: &index::Hit| h.snippet.replace(['\u{2}', '\u{3}'], "");
        hits.iter()
            .map(|h| (h.row.session_id.as_str(), h.role.as_str(), of(h)))
            .collect()
    }
    let roles = [Role::User, Role::Assistant, Role::Tool];
    let mut compared = 0;
    for round in 0..4 {
        let (conn, _) = fresh_index();
        if round == 3 {
            // Not every index folds the case.
            index::set_tokenizer_spec(&conn, "trigram case_sensitive 1").unwrap();
        }
        let mut messages: Vec<(String, Role, String)> = Vec::new();
        for _ in 0..500 {
            let id = format!("s{:02}", below(40));
            let role = roles[below(3)];
            let length = below(9);
            let text: String = (0..length).map(|_| LETTERS[below(LETTERS.len())]).collect();
            seed_role_message(&conn, &id, role, &text);
            messages.push((id, role, text));
        }
        conn.execute(
            "UPDATE files SET tool = 'other', project = '/else' WHERE session_id < 's10'",
            [],
        )
        .unwrap();
        conn.execute(
            "UPDATE files SET started = '1970-01-01T00:20:00+00:00' WHERE session_id < 's15'",
            [],
        )
        .unwrap();
        for _ in 0..120 {
            let terms: Vec<String> = (0..1 + below(3))
                .map(|_| {
                    let length = 1 + usize::from(below(4) > 0);
                    (0..length)
                        .map(|_| LETTERS[below(LETTERS.len() - 2)])
                        .collect()
                })
                .collect();
            let limit = 1 + below(12);
            let role = (below(3) == 0).then(|| [roles[below(3)]]);
            let (tool, project, account) = match below(7) {
                0 => (Some("other"), None, None),
                1 => (None, Some("sear"), None),
                2 => (None, None, Some("work")),
                3 => (None, None, Some("home")),
                4 => (None, Some("sear"), Some("work")),
                _ => (None, None, None),
            };
            let has = |text: &str, term: &str| {
                // A query is composed first, which makes a K of the Kelvin sign.
                let term = term.replace('\u{212A}', "k").to_ascii_lowercase();
                text.to_ascii_lowercase().contains(&term)
            };
            let mut expected: Vec<(&str, &str, String)> = Vec::new();
            for (id, said_by, text) in messages.iter().rev() {
                let other = id.as_str() < "s10";
                let badge = if id.as_str() < "s15" { "work" } else { "home" };
                if expected.len() < limit
                    && !expected.iter().any(|(seen, ..)| seen == id)
                    && role.is_none_or(|role| role[0] == *said_by)
                    && (tool.is_none() || other)
                    && (project.is_none() || !other)
                    && account.is_none_or(|account| account == badge)
                    && terms.iter().all(|term| has(text, term))
                {
                    expected.push((id, said_by.label(), text.replace('\n', " ")));
                }
            }
            let query = terms.join(" ");
            if round == 1 {
                without_ends(&conn);
            }
            let roles = role.as_ref().map(|role| role.as_slice());
            let filters = index::SearchFilters {
                tool,
                project,
                account,
                roles,
            };
            let search = |most| index::search_filtered(&conn, &query, limit, filters, most);
            let hits = search(None).unwrap().hits;
            assert_eq!(
                plain(&hits),
                expected,
                "{query:?} limit {limit} {filters:?}"
            );
            assert!(account.is_none() || hits.iter().all(|h| h.row.account.as_deref() == account));
            compared += usize::from(!expected.is_empty());

            if round == 1 {
                without_ends(&conn);
            }
            let found = search(Some(20)).unwrap();
            if found.newest_only.is_none() {
                assert_eq!(
                    plain(&found.hits),
                    expected,
                    "{query:?}: it says that is all"
                );
            } else {
                assert!(expected.starts_with(&plain(&found.hits)), "{query:?}");
            }
        }
    }
    assert!(compared > 150, "{compared} queries had anything to find");
    std::env::remove_var("SESSIONWIKI_SWAPDEX_TIMELINE");
}

#[test]
fn reindexing_a_session_removes_its_old_external_content_rows() {
    let _guard = LOCK.lock().unwrap();
    let (mut conn, dir) = fresh_index();
    let source = dir.join("session.txt");
    std::fs::write(&source, "old material phrase").unwrap();
    let adapters = adapter(source.clone(), Arc::new(AtomicUsize::new(0)));

    index::sync_with(&mut conn, &adapters, None).unwrap();
    assert_eq!(
        index::search(&conn, "old phrase", 10, None, None)
            .unwrap()
            .len(),
        1
    );
    std::fs::write(&source, "new material now").unwrap();
    index::sync_with(&mut conn, &adapters, None).unwrap();

    assert!(index::search(&conn, "old phrase", 10, None, None)
        .unwrap()
        .is_empty());
    assert_eq!(
        index::search(&conn, "new material", 10, None, None)
            .unwrap()
            .len(),
        1
    );
}

/// `--project` is a substring of the folder, taken literally: `_` in a name
/// such as `my_app` is an underscore, not any character, and `%` is a percent
/// sign rather than "every project".
#[test]
fn the_project_filter_matches_its_text_literally() {
    let _g = LOCK.lock().unwrap();
    let (conn, _dir) = fresh_index();
    for (id, project) in [("under", "/w/my_app"), ("dash", "/w/my-app")] {
        conn.execute(
            "INSERT OR REPLACE INTO files
             (path, mtime, size, session_id, tool, project, title, started, ended, msg_count, kind)
             VALUES (?1, 0, 0, ?2, 'codex', ?3, ?2, '2026-06-10T10:00:00+00:00',
                     '2026-06-10T10:00:00+00:00', 1, 'main')",
            params![format!("/fake/{id}.jsonl"), id, project],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO messages(session_id, role, text) VALUES (?1, 'user', 'deploy ab')",
            params![id],
        )
        .unwrap();
        let mid = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO msgs(rowid, text) VALUES (?1, 'deploy ab')",
            params![mid],
        )
        .unwrap();
    }
    let recent = |p: &str| -> Vec<String> {
        index::recent(&conn, 10, None, Some(p), None, false)
            .unwrap()
            .into_iter()
            .map(|r| r.session_id)
            .collect()
    };
    let search = |q: &str, p: &str| -> Vec<String> {
        index::search(&conn, q, 10, None, Some(p))
            .unwrap()
            .into_iter()
            .map(|h| h.row.session_id)
            .collect()
    };
    assert_eq!(recent("my_app"), ["under"]);
    assert_eq!(recent("%"), Vec::<String>::new());
    assert_eq!(search("deploy", "my_app"), ["under"], "full-text path");
    assert_eq!(search("ab", "my_app"), ["under"], "short-term path");
}

/// `count` messages of one session at once, as many as a search looks at before it stops.
fn seed_many(conn: &Connection, id: &str, count: usize, text: &str) {
    seed_message(conn, id, text);
    let first = conn.last_insert_rowid() + 1;
    conn.execute(
        "WITH RECURSIVE n(i) AS (SELECT 2 UNION ALL SELECT i + 1 FROM n WHERE i < ?1)
         INSERT INTO messages(session_id, role, text) SELECT ?2, 'user', ?3 FROM n",
        params![count as i64, id, text],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO msgs(rowid, text) SELECT id, text FROM messages WHERE id >= ?1",
        [first],
    )
    .unwrap();
    conn.execute(
        "UPDATE files SET msg_count = ?1 WHERE session_id = ?2",
        params![count as i64, id],
    )
    .unwrap();
}

fn move_to(conn: &Connection, id: &str, tool: &str, project: &str) {
    conn.execute(
        "UPDATE files SET tool = ?2, project = ?3 WHERE session_id = ?1",
        params![id, tool, project],
    )
    .unwrap();
}

/// However many newer messages of other sessions have the term. `é` has a case that the index
/// folds in another way than `LIKE`, so it is not looked up.
#[test]
fn a_filter_finds_a_short_term_behind_fifty_thousand_others() {
    let _guard = LOCK.lock().unwrap();
    let (conn, _) = fresh_index();
    seed_role_message(&conn, "tool", Role::Tool, "café 1");
    seed_message(&conn, "user", "café 2");
    seed_message(&conn, "user", "no match");
    move_to(&conn, "tool", "other", "/work/100%/a");
    move_to(&conn, "user", "other", "/else");
    seed_many(&conn, "busy", 50_001, "é");

    let search = |tool, project, roles: Option<&[Role]>, rows| {
        let found = index::search_bounded(&conn, "é", 10, tool, project, roles, rows).unwrap();
        let ids: Vec<_> = found_ids(&found.hits)
            .into_iter()
            .map(str::to_owned)
            .collect();
        (ids, found.newest_only)
    };
    let both = (vec!["user".to_string(), "tool".to_string()], None);
    let of = |id: &str| (vec![id.to_string()], None);
    // For a caller that reads a part only as well, as the filter leaves less than that.
    for rows in [10, usize::MAX >> 1] {
        assert_eq!(search(Some("other"), None, None, rows), both);
        assert_eq!(search(None, Some("100%"), None, rows), of("tool"));
        assert_eq!(search(None, Some("else"), None, rows), of("user"));
        assert_eq!(
            search(Some("other"), None, Some(&[Role::Tool]), rows),
            of("tool")
        );
    }
    let hits = index::search(&conn, "é", 10, Some("other"), None).unwrap();
    assert_eq!(found_ids(&hits), ["user", "tool"]);
    assert_eq!(hits[0].snippet, "caf\u{2}é\u{3} 2");
    // Nor does one session hide the others without a filter. A caller that reads a part only gets
    // what that has, however many it asks for, and is told.
    let hits = index::search(&conn, "é", 10, None, None).unwrap();
    assert_eq!(found_ids(&hits), ["busy", "user", "tool"]);
    for (rows, limit, ids, newest_only) in [
        (1, 1, vec!["busy"], None),
        (1, 10, vec!["busy"], Some(1)),
        // The other message of `user` is read before the one with the term.
        (2, 10, vec!["busy"], Some(2)),
        (3, 10, vec!["busy", "user"], Some(3)),
        (3, 2, vec!["busy", "user"], None),
        (4, 10, vec!["busy", "user", "tool"], None),
    ] {
        let found = index::search_bounded(&conn, "é", limit, None, None, None, rows).unwrap();
        assert_eq!(found_ids(&found.hits), ids, "{rows} {limit}");
        assert_eq!(found.newest_only, newest_only, "{rows} {limit}");
    }
}

/// A sync that writes at the same time replaces messages. The search sees one state of them.
#[test]
fn a_session_is_found_while_its_messages_are_replaced() {
    let _guard = LOCK.lock().unwrap();
    let (conn, _) = fresh_index();
    seed_message(&conn, "written", "é");
    seed_message(&conn, "other", "spare");
    seed_many(&conn, "long", 4_000, "nothing of it");
    conn.execute("DELETE FROM messages WHERE session_id = 'other'", [])
        .unwrap();
    let writer = index::open().unwrap();
    let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let until = done.clone();
    let writing = std::thread::spawn(move || {
        let mut replaced = 0;
        while !until.load(Ordering::SeqCst) {
            // The same message under another id, still older than those of the other session.
            replaced += writer
                .execute(
                    "UPDATE messages SET id = 3 - id WHERE session_id = 'written'",
                    [],
                )
                .unwrap();
            std::thread::sleep(std::time::Duration::from_micros(500));
        }
        replaced
    });
    let missed = (0..40)
        .filter(|_| {
            index::search(&conn, "é", 10, None, None)
                .unwrap()
                .is_empty()
        })
        .count();
    done.store(true, Ordering::SeqCst);
    assert!(writing.join().unwrap() > 1);
    assert_eq!(missed, 0);
}

/// A filter that leaves more messages than the caller reads still has the index asked.
#[test]
fn a_filter_does_not_keep_a_bounded_search_from_the_index() {
    let _guard = LOCK.lock().unwrap();
    let (conn, _) = fresh_index();
    seed_message(&conn, "oldest", "계정 전환");
    seed_many(&conn, "newest", 60, "다른 말");
    let found = index::search_bounded(&conn, "계정", 10, Some("codex"), None, None, 50).unwrap();
    assert_eq!(found_ids(&found.hits), ["oldest"]);
    assert_eq!(found.newest_only, None);
}

/// The same for words, of which the best ranked messages are looked at. A session that the
/// filter lets through does not hide another one either.
#[test]
fn a_filter_finds_a_word_behind_four_thousand_better_ones() {
    let _guard = LOCK.lock().unwrap();
    let (conn, _) = fresh_index();
    seed_role_message(
        &conn,
        "long",
        Role::Tool,
        "one needle in much more text than the others have",
    );
    seed_message(&conn, "short", "one needle in more text");
    seed_message(&conn, "none", "nothing of it");
    seed_many(&conn, "same-tool", 4_001, "needle 1");
    for id in ["long", "short", "none", "same-tool"] {
        move_to(&conn, id, "other", "/else");
    }
    move_to(&conn, "short", "other", "/else/100%");
    seed_many(&conn, "busy", 4_001, "needle");

    let ids = |query: &str, limit, tool, project, roles: Option<&[Role]>| -> Vec<String> {
        let hits = index::search_with_roles(&conn, query, limit, tool, project, roles).unwrap();
        found_ids(&hits).into_iter().map(str::to_owned).collect()
    };
    let other = Some("other");
    assert_eq!(
        ids("needle", 10, other, None, None),
        ["same-tool", "short", "long"]
    );
    assert_eq!(ids("needle", 2, other, None, None), ["same-tool", "short"]);
    assert_eq!(ids("needle", 10, None, Some("0%"), None), ["short"]);
    assert_eq!(
        ids("needle", 10, other, None, Some(&[Role::Tool])),
        ["long"]
    );
    assert_eq!(ids("needle in", 10, other, None, None), ["short", "long"]);
    assert_eq!(ids("needle", 10, Some("nobody"), None, None), [""; 0]);
    let hits = index::search(&conn, "needle", 10, None, Some("0%")).unwrap();
    assert!(hits[0].snippet.starts_with("one \u{2}needle\u{3} in more"));
}
