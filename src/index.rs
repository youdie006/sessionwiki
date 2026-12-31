use crate::adapters::{self, Adapter};
use crate::model::Role;
use crate::short_terms::LookUp;
use anyhow::{Context, Result};
use rusqlite::{params, types::ValueRef, Connection, OptionalExtension};
use serde::Serialize;
use std::collections::HashMap;
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Where a legacy index would sit, given where this one is going.
///
/// Beside the destination, not under `dirs::data_dir()`. The migration used to
/// ask the ambient data dir wherever the index was actually headed, and then
/// RENAME what it found into that destination - so a run with
/// `SESSIONWIKI_DATA` pointed at a temp dir would move the real
/// `~/.local/share/sessiondex` into it, and the tags, notes and summaries in
/// there are not rebuildable. Eight test files set that variable.
fn legacy_candidates(dir: &std::path::Path) -> Vec<PathBuf> {
    let Some(parent) = dir.parent() else {
        return Vec::new();
    };
    ["sessiondex", "session-atlas"]
        .iter()
        .map(|n| parent.join(n))
        .collect()
}

/// The index lives outside the session stores and never touches them.
/// Default: ~/.local/share/sessionwiki/index.db (platform equivalent).
pub fn db_path() -> Result<PathBuf> {
    let dir = std::env::var_os("SESSIONWIKI_DATA")
        .map(PathBuf::from)
        .or_else(|| dirs::data_dir().map(|d| d.join("sessionwiki")))
        .context("cannot determine a data directory")?;
    // One-time migration from earlier names, newest first. This carries over
    // the existing index AND the curated tags/notes/summaries, which are not
    // rebuildable. The project was session-atlas, then sessiondex.
    if !dir.exists() {
        {
            for old in legacy_candidates(&dir) {
                if old.exists() {
                    // A failed rename must not pass silently: the user would
                    // get a fresh empty index while their curation sits
                    // stranded in the old directory. Re-check after failure,
                    // though - a concurrent first run (hook + CLI) may have
                    // migrated it already, which is success, not failure.
                    if let Err(e) = std::fs::rename(&old, &dir) {
                        if !dir.exists() && old.exists() {
                            eprintln!(
                                "warning: could not migrate {} -> {} ({e}); \
                                 starting a fresh index. Move it manually to \
                                 keep your tags, notes, and archive.",
                                old.display(),
                                dir.display()
                            );
                        }
                    }
                    break;
                }
            }
        }
    }
    make_dir(&dir)?;
    Ok(dir.join("index.db"))
}

/// Creates the data directory, closed to other users. One that is there already
/// is left as it is: `SESSIONWIKI_DATA` can name a directory with other things in
/// it, and the files of the index are closed by themselves.
fn make_dir(dir: &Path) -> std::io::Result<()> {
    if dir.is_dir() {
        return Ok(());
    }
    if let Some(parent) = dir.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut make = std::fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut make, 0o700);
    // Another first run may have been quicker.
    make.recursive(true).create(dir)
}

/// The index path, with the index and what SQLite and the migrations keep beside
/// it readable by their owner only. The originals are (Claude Code and Codex
/// write theirs with mode 0600), and this copy holds the same words, even after
/// they are gone. An index made by an earlier version is closed here too. SQLite
/// gives `-wal` and `-shm` the mode of the database itself.
fn private_db_path(create: bool) -> Result<PathBuf> {
    let db = db_path()?;
    if create && !db.exists() {
        create_private(&db)?;
    }
    #[cfg(unix)]
    {
        for suffix in ["", "-wal", "-shm"] {
            let mut name = db.clone().into_os_string();
            name.push(suffix);
            close_to_others(Path::new(&name));
        }
        for version in BASELINE_DURABLE_VERSION..latest_durable_version() {
            close_to_others(&backup_path(&db, version));
        }
    }
    Ok(db)
}

fn latest_durable_version() -> i64 {
    DURABLE_MIGRATIONS
        .iter()
        .map(|m| m.version)
        .max()
        .unwrap_or(BASELINE_DURABLE_VERSION)
}

/// An empty file only its owner can read. SQLite takes an empty file for a new
/// database, also as the target of `VACUUM INTO`.
fn create_private(path: &Path) -> std::io::Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(false);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path).map(drop)
}

/// Takes the rights of everybody but the owner away. Where that is not allowed
/// (a file of somebody else, a file system without modes) the index still opens.
#[cfg(unix)]
fn close_to_others(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let Ok(meta) = std::fs::metadata(path) else {
        return;
    };
    let mode = meta.permissions().mode() & 0o7777;
    if mode & 0o077 != 0 {
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode & 0o700));
    }
}

fn backup_path(db: &Path, durable: i64) -> PathBuf {
    db.with_extension(format!("db.bak-v{durable}"))
}

/// The index path IF it already exists - with none of the directory creation or
/// legacy migration `db_path` performs. For strictly read-only callers (`doctor`)
/// that must not mutate the filesystem just to check for the index.
pub fn existing_db_path() -> Option<PathBuf> {
    let dir = std::env::var_os("SESSIONWIKI_DATA")
        .map(PathBuf::from)
        .or_else(|| dirs::data_dir().map(|d| d.join("sessionwiki")))?;
    let db = dir.join("index.db");
    db.exists().then_some(db)
}

/// `user_version` versions the disposable cache: a mismatch drops and rebuilds
/// the derived tables (files/messages/msgs/touched) instead of migrating. The
/// durable tables (summaries, tags, notes, archive) hold what cannot be
/// re-derived - LLM output, user curation, and sessions whose originals the tool
/// deleted - and are versioned separately by `meta.durable_version` via forward,
/// additive-only migrations that never drop, so they survive every upgrade. The
/// two counters are independent and must never gate each other.
pub const SCHEMA_VERSION: i64 = 9; // 9: compact tool lines + optional full outputs

const DEFAULT_FTS_TOKENIZER: &str = "trigram";
const FTS_TOKENIZER_META_KEY: &str = "fts_tokenizer";
const DEFAULT_TOOL_OUTPUT_MODE: ToolOutputMode = ToolOutputMode::Summary;
const TOOL_OUTPUT_MODE_META_KEY: &str = "tool_output_mode";

/// Whether full tool results are retained in the index and archive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolOutputMode {
    /// Retain bounded, redacted tool output separately from searchable text.
    Full,
    /// Keep compact tool summary lines in the index and archive. Failed calls
    /// include the first output line in their summary.
    Summary,
}

impl ToolOutputMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::Summary => "summary",
        }
    }
}

impl std::fmt::Display for ToolOutputMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for ToolOutputMode {
    type Err = &'static str;

    fn from_str(value: &str) -> std::result::Result<Self, Self::Err> {
        match value {
            "full" => Ok(Self::Full),
            "summary" => Ok(Self::Summary),
            _ => Err("tool output mode must be full or summary"),
        }
    }
}

/// Version of the durable schema this binary ships. The durable CREATE
/// statements are frozen at this shape; every later durable change is a
/// migration in DURABLE_MIGRATIONS. Independent of SCHEMA_VERSION (the cache).
const BASELINE_DURABLE_VERSION: i64 = 1;

/// Read meta.durable_version, seeding the baseline when absent. Absence covers
/// both a fresh DB (durables just created at baseline) and an existing
/// pre-feature index (durables already at baseline) - both correctly start at
/// BASELINE. The common path is read-only; INSERT OR IGNORE handles a concurrent
/// first-open after the initial read.
fn read_or_init_durable_version(conn: &Connection) -> Result<i64> {
    let read = || -> Result<Option<String>> {
        Ok(conn
            .query_row(
                "SELECT value FROM meta WHERE key = 'durable_version'",
                [],
                |r| r.get(0),
            )
            .optional()?)
    };
    if let Some(v) = read()? {
        return Ok(v.parse().unwrap_or(BASELINE_DURABLE_VERSION));
    }
    conn.execute(
        "INSERT OR IGNORE INTO meta(key, value) VALUES ('durable_version', ?1)",
        params![BASELINE_DURABLE_VERSION.to_string()],
    )?;
    let v = read()?.context("durable_version missing after initialization")?;
    Ok(v.parse().unwrap_or(BASELINE_DURABLE_VERSION))
}

/// One migration step: plain DDL, or Rust code for transformations SQL cannot
/// express (e.g. unicode normalization). Both run inside the same gated
/// transaction and must stay additive-and-repair-only - never drop durable data.
enum MigrationStep {
    // The natural shape for most future migrations (ALTER/CREATE); only data
    // repairs need `Fix`. Allowed while no registered migration uses it.
    #[allow(dead_code)]
    Sql(&'static str),
    Fix(fn(&Connection) -> Result<()>),
}

struct Migration {
    version: i64,
    step: MigrationStep,
}

/// Forward-only, additive-only durable migrations applied in order. ALTER ADD
/// COLUMN / CREATE / data repair only - never DROP/RENAME a durable column or
/// table.
const DURABLE_MIGRATIONS: &[Migration] = &[
    // v2: tags written by pre-0.17 binaries were lowercased but not
    // NFC-normalized, so a decomposed-form tag (macOS IME) is unreachable by
    // the normalized lookups. Re-normalize stored rows once.
    Migration {
        version: 2,
        step: MigrationStep::Fix(normalize_stored_tags),
    },
];

/// Durable migration v2: converge every stored tag on `norm_tag` form. An NFC
/// twin that already exists absorbs the row (INSERT OR IGNORE + DELETE).
fn normalize_stored_tags(conn: &Connection) -> Result<()> {
    let rows: Vec<(String, String)> = conn
        .prepare("SELECT session_id, tag FROM tags")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    for (sid, tag) in rows {
        let norm = norm_tag(&tag);
        if norm != tag {
            conn.execute(
                "INSERT OR IGNORE INTO tags(session_id, tag) VALUES (?1, ?2)",
                params![sid, norm],
            )?;
            conn.execute(
                "DELETE FROM tags WHERE session_id = ?1 AND tag = ?2",
                params![sid, tag],
            )?;
        }
    }
    Ok(())
}

/// Apply migrations whose version exceeds the stored durable_version, in one
/// IMMEDIATE transaction (re-reading the version inside it so a concurrent
/// process that already migrated makes this a no-op). DDL + version bump are
/// atomic. Version-gating is the only thing that makes re-running safe, since
/// SQLite ALTER ADD COLUMN is not idempotent.
fn run_durable_migrations(conn: &Connection, migrations: &[Migration]) -> Result<()> {
    conn.execute_batch("BEGIN IMMEDIATE")?;
    let outcome = (|| -> Result<()> {
        let current: i64 = conn
            .query_row(
                "SELECT value FROM meta WHERE key = 'durable_version'",
                [],
                |r| r.get::<_, String>(0),
            )?
            .parse()
            .unwrap_or(BASELINE_DURABLE_VERSION);
        for m in migrations.iter().filter(|m| m.version > current) {
            match m.step {
                MigrationStep::Sql(sql) => conn.execute_batch(sql)?,
                MigrationStep::Fix(f) => f(conn)?,
            }
            conn.execute(
                "UPDATE meta SET value = ?1 WHERE key = 'durable_version'",
                params![m.version.to_string()],
            )?;
        }
        Ok(())
    })();
    match outcome {
        Ok(()) => conn.execute_batch("COMMIT")?,
        Err(e) => {
            let _ = conn.execute_batch("ROLLBACK");
            return Err(e);
        }
    }
    Ok(())
}

/// Ensure durable settings exist before the cache schema reads them.
fn create_meta_schema(conn: &Connection) -> Result<()> {
    let exists: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'meta')",
        [],
        |row| row.get(0),
    )?;
    if !exists {
        // Durable key/value settings and versioning survive cache rebuilds.
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS meta(
                key   TEXT PRIMARY KEY,
                value TEXT NOT NULL
            );",
        )?;
    }
    Ok(())
}

/// The chosen FTS tokenizer is durable configuration. Indexes predating this
/// setting use the historical trigram tokenizer until a user changes it.
pub fn tokenizer_spec(conn: &Connection) -> Result<String> {
    Ok(conn
        .query_row(
            "SELECT value FROM meta WHERE key = ?1",
            [FTS_TOKENIZER_META_KEY],
            |row| row.get(0),
        )
        .optional()?
        .unwrap_or_else(|| DEFAULT_FTS_TOKENIZER.to_string()))
}

fn sql_string_literal(value: &str) -> String {
    value.replace('\'', "''")
}

fn validate_tokenizer_spec(conn: &Connection, spec: &str) -> Result<()> {
    let sql = format!(
        "CREATE VIRTUAL TABLE temp.sessionwiki_tokenizer_validation USING fts5(\
             text, tokenize='{}');\
         DROP TABLE temp.sessionwiki_tokenizer_validation;",
        sql_string_literal(spec)
    );
    conn.execute_batch(&sql)
        .map_err(anyhow::Error::from)
        .context("invalid FTS5 tokenizer specification")
}

fn create_msgs_table(conn: &Connection, spec: &str) -> Result<()> {
    let sql = format!(
        "CREATE VIRTUAL TABLE IF NOT EXISTS msgs USING fts5(\
             text, content='messages', content_rowid='id', tokenize='{}');",
        sql_string_literal(spec)
    );
    conn.execute_batch(&sql)?;
    Ok(())
}

/// Store a tokenizer choice and rebuild only the FTS index. Session files are
/// not parsed; the external-content table rebuilds from `messages` in SQLite.
/// Returns whether the setting changed.
pub fn set_tokenizer_spec(conn: &Connection, spec: &str) -> Result<bool> {
    validate_tokenizer_spec(conn, spec)?;
    let current = tokenizer_spec(conn)?;
    if current == spec {
        return Ok(false);
    }

    conn.execute_batch("BEGIN IMMEDIATE")?;
    let outcome = (|| -> Result<bool> {
        let current = tokenizer_spec(conn)?;
        if current == spec {
            return Ok(false);
        }
        conn.execute_batch("DROP TABLE msgs;")?;
        create_msgs_table(conn, spec)?;
        conn.execute_batch("INSERT INTO msgs(msgs) VALUES('rebuild');")?;
        conn.execute(
            "INSERT INTO meta(key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![FTS_TOKENIZER_META_KEY, spec],
        )?;
        Ok(true)
    })();
    match outcome {
        Ok(changed) => {
            conn.execute_batch("COMMIT")?;
            Ok(changed)
        }
        Err(error) => {
            let _ = conn.execute_batch("ROLLBACK");
            Err(error)
        }
    }
}

/// Read whether full tool results are retained. Indexes without an explicit
/// choice use `summary`, keeping compact tool lines in the archive.
pub fn tool_output_mode(conn: &Connection) -> Result<ToolOutputMode> {
    let value = conn
        .query_row(
            "SELECT value FROM meta WHERE key = ?1",
            [TOOL_OUTPUT_MODE_META_KEY],
            |row| row.get::<_, String>(0),
        )
        .optional()?;
    match value {
        None => Ok(DEFAULT_TOOL_OUTPUT_MODE),
        Some(value) => value.parse().map_err(anyhow::Error::msg),
    }
}

/// Change tool-output retention for this index. Switching to `summary` clears
/// full output from live sessions only; archived sessions keep the contents
/// already stored in both `messages` and `archive`. Switching back to `full`
/// marks live sessions stale so the next sync re-parses their source files.
pub fn set_tool_output_mode(conn: &Connection, mode: ToolOutputMode) -> Result<bool> {
    if tool_output_mode(conn)? == mode {
        return Ok(false);
    }

    conn.execute_batch("BEGIN IMMEDIATE")?;
    let outcome = (|| -> Result<bool> {
        if tool_output_mode(conn)? == mode {
            return Ok(false);
        }
        match mode {
            ToolOutputMode::Full => {
                // Negative change tokens cannot match filesystem metadata or
                // shared-store tokens, and sync treats them as forced work
                // even for a bounded recent-session refresh.
                conn.execute(
                    "UPDATE files SET mtime = -1, size = -1 WHERE archived_at IS NULL",
                    [],
                )?;
            }
            ToolOutputMode::Summary => {
                // Archived sessions have no source file to recover output from,
                // so preserve their durable copy in both messages and archive.
                conn.execute(
                    "UPDATE messages SET full_text = NULL
                     WHERE session_id IN (
                         SELECT session_id FROM files WHERE archived_at IS NULL
                     )",
                    [],
                )?;
            }
        }
        conn.execute(
            "INSERT INTO meta(key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![TOOL_OUTPUT_MODE_META_KEY, mode.as_str()],
        )?;
        Ok(true)
    })();
    match outcome {
        Ok(changed) => {
            conn.execute_batch("COMMIT")?;
            Ok(changed)
        }
        Err(error) => {
            let _ = conn.execute_batch("ROLLBACK");
            Err(error)
        }
    }
}

struct ArchiveMessage {
    role: String,
    text: String,
    full_text: Option<String>,
}

/// Read both the historical `[role, text]` archive rows and the newer
/// `[role, text, full_text]` rows. Legacy sessions naturally have no output.
fn decode_archive_transcript(transcript: &str) -> Result<Vec<ArchiveMessage>> {
    let rows: Vec<serde_json::Value> = serde_json::from_str(transcript)?;
    rows.into_iter()
        .map(|row| {
            let fields = row
                .as_array()
                .context("archive transcript message must be an array")?;
            anyhow::ensure!(
                fields.len() == 2 || fields.len() == 3,
                "archive transcript message must have two or three fields"
            );
            let role = fields[0]
                .as_str()
                .context("archive transcript role must be a string")?
                .to_owned();
            let text = fields[1]
                .as_str()
                .context("archive transcript text must be a string")?
                .to_owned();
            let full_text = match fields.get(2) {
                None | Some(serde_json::Value::Null) => None,
                Some(serde_json::Value::String(text)) => Some(text.clone()),
                Some(_) => anyhow::bail!("archive full tool output must be a string or null"),
            };
            Ok(ArchiveMessage {
                role,
                text,
                full_text,
            })
        })
        .collect()
}

#[cfg(test)]
fn create_cache_schema(conn: &Connection) -> Result<()> {
    create_meta_schema(conn)?;
    let spec = tokenizer_spec(conn)?;
    create_cache_schema_with_tokenizer(conn, &spec)
}

fn create_cache_schema_with_tokenizer(conn: &Connection, tokenizer: &str) -> Result<()> {
    let msgs_exists: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'msgs')",
        [],
        |row| row.get(0),
    )?;
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS files(
            path       TEXT PRIMARY KEY,
            mtime      INTEGER NOT NULL,
            size       INTEGER NOT NULL,
            session_id TEXT NOT NULL,
            tool       TEXT NOT NULL,
            project    TEXT NOT NULL DEFAULT '',
            title      TEXT NOT NULL DEFAULT '',
            started    TEXT,
            ended      TEXT,
            msg_count  INTEGER NOT NULL DEFAULT 0,
            kind       TEXT NOT NULL DEFAULT 'main',
            -- Set when the tool deleted the original session file but we kept
            -- the indexed copy (archive mode). NULL for live sessions.
            archived_at TEXT,
            -- The `READER` that parsed the row; 0 from a binary without it.
            reader     INTEGER NOT NULL DEFAULT 0
        );
        CREATE INDEX IF NOT EXISTS idx_files_session ON files(session_id);
        -- Plain transcript rows + external-content FTS. Deleting a session is
        -- an indexed lookup here; with session_id stored UNINDEXED inside the
        -- FTS table it was a full scan per file, which made re-index runs
        -- quadratic in practice.
        CREATE TABLE IF NOT EXISTS messages(
            id         INTEGER PRIMARY KEY,
            session_id TEXT NOT NULL,
            role       TEXT NOT NULL,
            text       TEXT NOT NULL,
            full_text  TEXT
        );
        CREATE INDEX IF NOT EXISTS idx_messages_session ON messages(session_id);
        CREATE TABLE IF NOT EXISTS summaries(
            session_id TEXT PRIMARY KEY,
            summary    TEXT NOT NULL,
            created    TEXT NOT NULL
        );
        -- Curation layer (the editable 'wiki' part). Like summaries, these
        -- are user-authored and survive index rebuilds: only files/messages/
        -- msgs are dropped on a schema bump, never these.
        CREATE TABLE IF NOT EXISTS tags(
            session_id TEXT NOT NULL,
            tag        TEXT NOT NULL,
            PRIMARY KEY (session_id, tag)
        );
        CREATE INDEX IF NOT EXISTS idx_tags_tag ON tags(tag);
        CREATE TABLE IF NOT EXISTS notes(
            session_id TEXT PRIMARY KEY,
            note       TEXT NOT NULL,
            updated    TEXT NOT NULL
        );
        -- Archive (durable, never dropped on a schema bump). When the tool
        -- deletes a session's original file, we keep a self-contained copy
        -- here - the distilled transcript and provenance plus the metadata
        -- needed to reconstruct the files row. This is the only table that is
        -- not re-derivable from disk, so on a schema bump the cache tables are
        -- rehydrated from it. Live sessions are NOT stored here.
        CREATE TABLE IF NOT EXISTS archive(
            session_id  TEXT PRIMARY KEY,
            path        TEXT NOT NULL,
            mtime       INTEGER NOT NULL,
            size        INTEGER NOT NULL,
            tool        TEXT NOT NULL,
            project     TEXT NOT NULL DEFAULT '',
            title       TEXT NOT NULL DEFAULT '',
            started     TEXT,
            ended       TEXT,
            msg_count   INTEGER NOT NULL DEFAULT 0,
            kind        TEXT NOT NULL DEFAULT 'main',
            transcript  TEXT NOT NULL,  -- JSON [[role,text,(full_text)],...] in order
            touched     TEXT NOT NULL,  -- JSON [path,...]
            archived_at TEXT NOT NULL
        );
        -- Provenance: which files each session edited or created, from its
        -- tool calls. Rebuilt from the sessions on sync, so it is dropped on a
        -- schema bump like messages - not curated. The path index powers
        -- `trace` (sessions for a file) and shared-file relatedness.
        CREATE TABLE IF NOT EXISTS touched(
            session_id TEXT NOT NULL,
            path       TEXT NOT NULL,
            PRIMARY KEY (session_id, path)
        );
        CREATE INDEX IF NOT EXISTS idx_touched_path ON touched(path);
        -- Evidence layer over `touched`: the concrete edits (kind + a bounded
        -- snippet of the change) behind each touched path. A log - multiple rows
        -- per (session, path) - so the whole change history of a file survives.
        -- Derived from the sessions on sync, dropped on a schema bump like
        -- touched. Powers `edits_for` and the file-history page.
        CREATE TABLE IF NOT EXISTS edits(
            session_id TEXT NOT NULL,
            path       TEXT NOT NULL,
            kind       TEXT NOT NULL,
            ts         TEXT,
            snippet    TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_edits_path ON edits(path);
        CREATE INDEX IF NOT EXISTS idx_edits_session ON edits(session_id);
        ",
    )?;
    if !files_has_reader(conn)? {
        conn.execute_batch("ALTER TABLE files ADD COLUMN reader INTEGER NOT NULL DEFAULT 0")?;
    }
    create_msgs_table(conn, tokenizer)?;
    if !msgs_exists {
        conn.execute_batch("INSERT INTO msgs(msgs) VALUES('rebuild');")?;
    }
    crate::short_terms::index_ends_of_none(conn)
}

fn cache_schema_needs_work(conn: &Connection) -> Result<bool> {
    let version: i64 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
    if version != SCHEMA_VERSION {
        return Ok(true);
    }
    for table in [
        "files",
        "messages",
        "summaries",
        "tags",
        "notes",
        "archive",
        "touched",
        "edits",
        "msgs",
    ] {
        let exists: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
            [table],
            |row| row.get(0),
        )?;
        if !exists {
            return Ok(true);
        }
    }
    Ok(!files_has_reader(conn)?)
}

fn files_has_reader(conn: &Connection) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('files') WHERE name = 'reader')",
        [],
        |row| row.get(0),
    )?)
}

#[cfg(test)]
mod migration_tests {
    use super::*;

    fn mem() -> Connection {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(
            "CREATE TABLE meta(key TEXT PRIMARY KEY, value TEXT NOT NULL);
             CREATE TABLE notes(session_id TEXT PRIMARY KEY, note TEXT NOT NULL, updated TEXT NOT NULL);
             INSERT INTO meta VALUES('durable_version','1');
             INSERT INTO notes VALUES('s1','keep me','t');",
        )
        .unwrap();
        c
    }

    #[test]
    fn runner_applies_gated_and_is_idempotent() {
        let c = mem();
        let migs = [Migration {
            version: 2,
            step: MigrationStep::Sql("ALTER TABLE notes ADD COLUMN pinned INTEGER"),
        }];
        run_durable_migrations(&c, &migs).unwrap();
        let cols: Vec<String> = c
            .prepare("SELECT name FROM pragma_table_info('notes')")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert!(cols.contains(&"pinned".to_string()), "column added");
        let v: String = c
            .query_row(
                "SELECT value FROM meta WHERE key='durable_version'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(v, "2", "version advanced");
        let note: String = c
            .query_row("SELECT note FROM notes WHERE session_id='s1'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(note, "keep me", "existing durable row preserved");
        // re-run is a clean no-op (ADD COLUMN would otherwise error duplicate column)
        run_durable_migrations(&c, &migs).unwrap();
    }
}

/// A read-only handle for serving processes (the MCP server): it can never
/// create the schema, migrate, VACUUM, or write durable data. Fails if no
/// index exists yet (unlike `open`, which creates one).
pub fn open_readonly() -> Result<Connection> {
    use rusqlite::OpenFlags;
    let conn = Connection::open_with_flags(
        private_db_path(false)?,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
    )?;
    conn.busy_timeout(std::time::Duration::from_millis(5000))?;
    // Another process has made the file and not yet what belongs in it.
    let begun: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name = 'files')",
        [],
        |r| r.get(0),
    )?;
    anyhow::ensure!(begun, "there is no index yet");
    Ok(conn)
}

/// Whether `open` has more to do than to look: an index that is new, was only
/// begun, or is of an earlier version. One that cannot be read right now counts.
fn needs_setup(conn: &Connection) -> bool {
    let ready = || -> Result<bool> {
        let journal: String = conn.pragma_query_value(None, "journal_mode", |r| r.get(0))?;
        if journal != "wal" || cache_schema_needs_work(conn)? {
            return Ok(false);
        }
        let version: String = conn.query_row(
            "SELECT value FROM meta WHERE key = 'durable_version'",
            [],
            |r| r.get(0),
        )?;
        Ok(version.parse::<i64>()? >= latest_durable_version())
    };
    !ready().unwrap_or(false)
}

/// A lock that this process holds until it is dropped. The number of the process is in the
/// file as long, for [`whose_turn`]. One that was killed leaves its number, until the next.
struct Turn(std::fs::File);

impl Turn {
    fn new(mut file: std::fs::File) -> Self {
        // It is only for a message.
        let _ = file.set_len(0);
        let _ = write!(file, "{}", std::process::id());
        Self(file)
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        // The next one can be of a version that does not write its own.
        let _ = self.0.set_len(0);
    }
}

/// The lock of this name beside the index, or `None` when another process still
/// holds it after `patience`. `wait` is called once if there is something to wait
/// for. On a file system without locks everybody goes at once, as all did before.
fn my_turn(name: &str, patience: Duration, wait: impl FnOnce()) -> Option<Option<Turn>> {
    let lock = || -> Result<std::fs::File> {
        let path = db_path()?.with_file_name(name);
        create_private(&path)?;
        Ok(std::fs::File::options().write(true).open(path)?)
    };
    let Ok(file) = lock() else {
        return Some(None);
    };
    let began = Instant::now();
    let mut wait = Some(wait);
    loop {
        match file.try_lock() {
            Ok(()) => return Some(Some(Turn::new(file))),
            Err(std::fs::TryLockError::Error(_)) => return Some(None),
            Err(std::fs::TryLockError::WouldBlock) => {}
        }
        if began.elapsed() >= patience {
            return None;
        }
        // Whoever has just got it needs a moment to write its number.
        std::thread::sleep(Duration::from_millis(50));
        if let Some(wait) = wait.take() {
            wait();
        }
    }
}

/// Which process holds the lock of this name and since when, to put behind "Another
/// sessionwiki". Nothing if it is one of a version that does not say, or on Windows, where
/// nobody else can read a locked file.
fn whose_turn(name: &str) -> String {
    let held = || -> Option<String> {
        let path = db_path().ok()?.with_file_name(name);
        let process: u32 = std::fs::read_to_string(&path).ok()?.parse().ok()?;
        let since = std::fs::metadata(&path).ok()?.modified().ok()?;
        let since = chrono::DateTime::<chrono::Local>::from(since).format("%Y-%m-%d %H:%M");
        Some(format!(" (process {process}, since {since})"))
    };
    held().unwrap_or_default()
}

/// Whether there is anything a migration could lose.
fn has_durable_rows(conn: &Connection) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM summaries) OR EXISTS (SELECT 1 FROM tags)
            OR EXISTS (SELECT 1 FROM notes) OR EXISTS (SELECT 1 FROM archive)",
        [],
        |r| r.get(0),
    )?)
}

pub fn open() -> Result<Connection> {
    let db = private_db_path(true)?;
    let conn = Connection::open(&db)?;
    conn.busy_timeout(std::time::Duration::from_millis(5000))?;
    // Two first runs at the same moment (a hook and a search, say) got in each
    // other's way in about half of the cases: SQLite waits for nobody while it
    // changes the journal mode, and both made and removed the same backup.
    let turn = needs_setup(&conn).then(|| my_turn("setup.lock", Duration::MAX, || ()));
    conn.pragma_update(None, "journal_mode", "WAL")?;
    conn.pragma_update(None, "synchronous", "NORMAL")?;
    create_meta_schema(&conn)?;
    if cache_schema_needs_work(&conn)? {
        conn.execute_batch("BEGIN IMMEDIATE")?;
        let cache_setup = (|| -> Result<()> {
            // Another opener may have repaired the schema while this one waited
            // for the lock, so avoid DDL if the cache is current now.
            if cache_schema_needs_work(&conn)? {
                let tokenizer = tokenizer_spec(&conn)?;
                let version: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
                // A newer binary built this cache. Rebuilding it in this
                // binary's format only makes that one rebuild it back - a
                // `sessionwiki mcp` left running across an upgrade did exactly
                // that on every call.
                if version > SCHEMA_VERSION {
                    anyhow::bail!(
                        "the index was written by a newer sessionwiki (schema {version}, this \
                         binary reads {SCHEMA_VERSION}); restart this process with the \
                         installed version"
                    );
                }
                if version != SCHEMA_VERSION {
                    // Drop only the derived cache. The durable tables (summaries, tags,
                    // notes, archive) are never dropped: rebuilding the index is cheap,
                    // re-running an LLM or recovering a session the tool already deleted is
                    // not. Archived sessions are rehydrated into the cache below.
                    conn.execute_batch(
                        "DROP TABLE IF EXISTS msgs;
                         DROP TABLE IF EXISTS messages;
                         DROP TABLE IF EXISTS touched;
                         DROP TABLE IF EXISTS files;
                         DROP TABLE IF EXISTS edits;",
                    )?;
                    conn.pragma_update(None, "user_version", SCHEMA_VERSION)?;
                    // Rebuilt rows restart at rowid 1; the fix-ups start over.
                    for key in FIXUP_MARKS.iter().chain([&FIRST_SYNC]) {
                        conn.execute("DELETE FROM meta WHERE key = ?1", [key])?;
                    }
                }
                create_cache_schema_with_tokenizer(&conn, &tokenizer)?;
            }
            Ok(())
        })();
        match cache_setup {
            Ok(()) => conn.execute_batch("COMMIT")?,
            Err(error) => {
                let _ = conn.execute_batch("ROLLBACK");
                return Err(error);
            }
        }
    }
    // Durable-table versioning, independent of user_version (the cache). `meta`
    // was opened before any cache schema changes above.
    let durable = read_or_init_durable_version(&conn)?;
    let latest = latest_durable_version();
    if durable < latest {
        if has_durable_rows(&conn)? {
            // Back up the irreplaceable durable data before the first migration runs.
            let bak = backup_path(&db, durable);
            let _ = std::fs::remove_file(&bak);
            create_private(&bak)?;
            conn.execute("VACUUM INTO ?1", params![bak.to_string_lossy()])?;
        }
        run_durable_migrations(&conn, DURABLE_MIGRATIONS)?;
    }
    drop(turn);
    // Replay archived sessions into the cache whenever any are missing from it
    // - after a schema bump (which dropped the cache) or if the cache was
    // cleared some other way. Gated on a count so a normal open does nothing.
    let arch_total: i64 = conn.query_row("SELECT count(*) FROM archive", [], |r| r.get(0))?;
    let arch_live: i64 = conn.query_row(
        "SELECT count(*) FROM files WHERE archived_at IS NOT NULL",
        [],
        |r| r.get(0),
    )?;
    if arch_total > arch_live {
        rehydrate_archive(&conn)?;
    }
    respell_projects(&conn)?;
    reclassify_codex_subagents(&conn)?;
    resolve_gemini_projects(&conn)?;
    drop_empty_archives(&conn)?;
    reparse_codex_for_mcp_errors(&conn)?;
    reparse_large_for_provenance(&conn)?;
    reparse_after_reader_fixes(&conn)?;
    Ok(conn)
}

/// Meta keys holding how far each index fix-up has checked `files`, by rowid.
/// A rebuild of the cache restarts rowids, so `open` clears these with it.
const FIXUP_MARKS: [&str; 4] = [
    "codex_subagent_upto",
    "project_case_upto",
    "gemini_project_upto",
    "empty_archive_upto",
];

/// The `files` rowids a fix-up has not yet checked: above its mark, up to the
/// current top. Not a once-only flag: a `sessionwiki mcp` started before an
/// upgrade keeps writing rows with the old code for weeks, and each such
/// write (INSERT OR REPLACE) lands above the mark, so the next open by this
/// version fixes it.
fn unchecked_rowids(conn: &Connection, key: &str) -> Result<(i64, i64)> {
    let mark: i64 = conn
        .query_row("SELECT value FROM meta WHERE key = ?1", [key], |r| {
            r.get::<_, String>(0)
        })
        .optional()?
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let top: i64 = conn.query_row("SELECT coalesce(max(rowid), 0) FROM files", [], |r| {
        r.get(0)
    })?;
    Ok((mark, top))
}

/// Apply a fix-up's writes and advance its mark, but only if the write lock is
/// free right now. Opening the index must never wait on a writer (a sync can
/// hold it for minutes); a busy index is fixed by a later open instead.
fn apply_without_waiting(
    conn: &Connection,
    key: &str,
    top: i64,
    updates: &[(&str, Vec<String>)],
) -> Result<()> {
    conn.busy_timeout(std::time::Duration::ZERO)?;
    let applied = (|| -> rusqlite::Result<()> {
        let tx =
            rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
        for (sql, args) in updates {
            tx.execute(sql, rusqlite::params_from_iter(args.iter()))?;
        }
        tx.execute(
            "INSERT OR REPLACE INTO meta(key, value) VALUES (?1, ?2)",
            params![key, top.to_string()],
        )?;
        tx.commit()
    })();
    conn.busy_timeout(std::time::Duration::from_millis(5000))?;
    match applied {
        Err(rusqlite::Error::SqliteFailure(e, _))
            if matches!(
                e.code,
                rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
            ) =>
        {
            Ok(())
        }
        other => Ok(other?),
    }
}

/// Mark Codex sub-agent rollouts indexed as main - by a version that did not
/// read the marker - as `sub`, as a fresh parse now does. Only each file's
/// first line is read; a schema bump would re-parse every session on disk.
fn reclassify_codex_subagents(conn: &Connection) -> Result<()> {
    const KEY: &str = "codex_subagent_upto";
    let (mark, top) = unchecked_rowids(conn, KEY)?;
    if top <= mark {
        return Ok(());
    }
    let rows: Vec<(String, String)> = conn
        .prepare(
            "SELECT session_id, path FROM files
             WHERE tool = 'codex' AND kind = 'main' AND rowid > ?1 AND rowid <= ?2",
        )?
        .query_map(params![mark, top], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let mut updates = Vec::new();
    for (session_id, path) in rows {
        let Ok(file) = std::fs::File::open(&path) else {
            continue;
        };
        let mut first = String::new();
        if std::io::BufRead::read_line(&mut std::io::BufReader::new(file), &mut first).is_err() {
            continue;
        }
        let is_sub = serde_json::from_str::<serde_json::Value>(&first).is_ok_and(|v| {
            v.get("type").and_then(serde_json::Value::as_str) == Some("session_meta")
                && crate::adapters::codex_is_subagent_meta(&v)
        });
        if is_sub {
            updates.push((
                "UPDATE files SET kind = 'sub' WHERE session_id = ?1 AND tool = 'codex'",
                vec![session_id],
            ));
        }
    }
    apply_without_waiting(conn, KEY, top, &updates)
}

/// Drop an archived session with no transcript, as `archive_or_prune` now does
/// when one disappears. A version before that archived them all, and they
/// stayed: every Claude Code workflow journal it took for a subagent, listed
/// with its `wf_*` folder as a project. A session the user tagged, noted or
/// summarized is kept.
fn drop_empty_archives(conn: &Connection) -> Result<()> {
    const KEY: &str = "empty_archive_upto";
    let (mark, top) = unchecked_rowids(conn, KEY)?;
    if top <= mark {
        return Ok(());
    }
    let sids = empty_archive_candidates(conn, mark, top)?;
    drop_still_empty(conn, KEY, top, &sids)
}

fn empty_archive_candidates(conn: &Connection, mark: i64, top: i64) -> Result<Vec<String>> {
    Ok(conn
        .prepare(
            "SELECT session_id FROM files f
             WHERE rowid > ?1 AND rowid <= ?2 AND archived_at IS NOT NULL
               AND NOT EXISTS (SELECT 1 FROM messages m WHERE m.session_id = f.session_id)
               AND NOT EXISTS (SELECT 1 FROM tags t WHERE t.session_id = f.session_id)
               AND NOT EXISTS (SELECT 1 FROM notes n WHERE n.session_id = f.session_id)
               AND NOT EXISTS (SELECT 1 FROM summaries s WHERE s.session_id = f.session_id)
             ORDER BY rowid",
        )?
        .query_map(params![mark, top], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?)
}

/// Delete the candidates, each only if it is still an empty archive: the
/// write lock is taken after the scan, and a sync may have restored one or the
/// user tagged it since. `files` goes last, as the others check it.
fn drop_still_empty(conn: &Connection, key: &str, top: i64, sids: &[String]) -> Result<()> {
    let still_empty =
        "EXISTS (SELECT 1 FROM files WHERE session_id = ?1 AND archived_at IS NOT NULL)
         AND NOT EXISTS (SELECT 1 FROM messages WHERE session_id = ?1)
         AND NOT EXISTS (SELECT 1 FROM tags WHERE session_id = ?1)
         AND NOT EXISTS (SELECT 1 FROM notes WHERE session_id = ?1)
         AND NOT EXISTS (SELECT 1 FROM summaries WHERE session_id = ?1)";
    let deletes: Vec<String> = ["archive", "touched", "edits", "files"]
        .iter()
        .map(|table| format!("DELETE FROM {table} WHERE session_id = ?1 AND {still_empty}"))
        .collect();
    let mut updates = Vec::new();
    for sid in sids {
        for sql in &deletes {
            updates.push((sql.as_str(), vec![sid.clone()]));
        }
    }
    apply_without_waiting(conn, key, top, &updates)
}

/// Replace the store-dir slug that Gemini rows indexed by an older version
/// carry as their project with the directory Gemini recorded for it, as a
/// fresh parse now does.
fn resolve_gemini_projects(conn: &Connection) -> Result<()> {
    const KEY: &str = "gemini_project_upto";
    let (mark, top) = unchecked_rowids(conn, KEY)?;
    if top <= mark {
        return Ok(());
    }
    let rows: Vec<(String, String)> = conn
        .prepare(
            "SELECT path, project FROM files
             WHERE tool = 'gemini' AND rowid > ?1 AND rowid <= ?2",
        )?
        .query_map(params![mark, top], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let mut updates = Vec::new();
    for (path, project) in rows {
        let Some(root) = crate::adapters::gemini_project_root(std::path::Path::new(&path)) else {
            continue;
        };
        let root = crate::util::project_key(&root);
        if root != project {
            updates.push((
                "UPDATE files SET project = ?1 WHERE path = ?2",
                vec![root, path],
            ));
        }
    }
    apply_without_waiting(conn, KEY, top, &updates)
}

/// Codex rows parsed by an older Codex reader stay as it left them, since a
/// rollout that never changes is never parsed again. Mark the live ones for
/// one re-parse whenever the reader has changed since; the key is not a
/// fix-up mark, so a cache rebuild - which re-parses everything anyway - does
/// not repeat it. 1: failed MCP calls (0.34.3). 2: MCP calls recorded only as
/// events.
fn reparse_codex_for_mcp_errors(conn: &Connection) -> Result<()> {
    const KEY: &str = "codex_mcp_reparsed";
    const READER: i64 = 2;
    let done: i64 = conn
        .query_row("SELECT value FROM meta WHERE key = ?1", [KEY], |r| {
            r.get::<_, String>(0)
        })
        .optional()?
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    if done >= READER {
        return Ok(());
    }
    apply_without_waiting(
        conn,
        KEY,
        READER,
        &[(
            "UPDATE files SET mtime = -1, size = -1 WHERE tool = 'codex' AND archived_at IS NULL",
            vec![],
        )],
    )
}

/// Stamped on every `files` row this version parses. Raise it with each reader
/// fix listed in `reparse_after_reader_fixes`.
pub const READER: i64 = 7;

/// Mark the live rows a fixed reader produces for a re-parse, so the fix
/// reaches sessions that never change again. Each fix names its rows and the
/// `READER` that introduced it; a row parsed by an older reader - including one
/// an older `sessionwiki mcp` rewrites after this ran - is marked again.
fn reparse_after_reader_fixes(conn: &Connection) -> Result<()> {
    // Codex history threads: their keys carry the store's \x1f separator.
    const HISTORY: &str = "(tool = 'codex' AND instr(path, char(31)) > 0)";
    let fixes = [
        // 1: a history call declined at approval is a failure; Gemini
        // `/rewind` is applied.
        (1, format!("(tool = 'gemini' OR {HISTORY})")),
        // 2: an edit that was rejected or failed is not a file the session
        // edited.
        (2, format!("(tool = 'claude-code' OR {HISTORY})")),
        // 3: a rollout's patch that did not apply is not a file it edited.
        (
            3,
            "(tool = 'codex' AND instr(path, char(31)) = 0)".to_owned(),
        ),
        // 4: an OpenCode, Continue or gajae-code edit that failed is not a file
        // the session edited.
        (
            4,
            "tool IN ('opencode', 'continue', 'gajae-code')".to_owned(),
        ),
        // 5: Claude's view command reads a file; it does not edit it.
        (5, "tool = 'claude-code'".to_owned()),
        // 6: an OpenRig seat is titled by its task, not by OpenRig's identity
        // prompt or message envelope.
        (
            6,
            "(instr(title, 'OpenRig-generated identity context') > 0 \
             OR title LIKE 'From: %' OR title LIKE '[large] From: %')"
                .to_owned(),
        ),
        // 7: a rollout's patch that did not apply and a call the user aborted
        // are shown as errors.
        (
            7,
            "(tool = 'codex' AND instr(path, char(31)) = 0)".to_owned(),
        ),
    ];
    let stale = fixes
        .iter()
        .map(|(reader, rows)| format!("(reader < {reader} AND {rows})"))
        .collect::<Vec<_>>()
        .join(" OR ");
    let filter = format!("archived_at IS NULL AND mtime != -1 AND ({stale})");
    let any: bool = conn.query_row(
        &format!("SELECT EXISTS(SELECT 1 FROM files WHERE {filter})"),
        [],
        |r| r.get(0),
    )?;
    if !any {
        return Ok(());
    }
    let mark = format!("UPDATE files SET mtime = -1, size = -1 WHERE {filter}");
    apply_without_waiting(conn, "reader_fixes_marked", READER, &[(&mark, vec![])])
}

/// Sessions over the byte cap were indexed without the files they edited
/// between their head and tail; an ended session never changes, so it is never
/// parsed again. Mark the live windowed rows for one re-parse whenever the
/// windowed reader has changed since. 1: provenance read from the whole file.
/// 2: the conversation between head and tail kept too. 3: Codex `compacted`
/// records no longer fill the middle's budget ahead of the conversation.
fn reparse_large_for_provenance(conn: &Connection) -> Result<()> {
    const KEY: &str = "large_provenance_reparsed";
    const READER: i64 = 3;
    let done: i64 = conn
        .query_row("SELECT value FROM meta WHERE key = ?1", [KEY], |r| {
            r.get::<_, String>(0)
        })
        .optional()?
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    if done >= READER {
        return Ok(());
    }
    apply_without_waiting(
        conn,
        KEY,
        READER,
        &[(
            "UPDATE files SET mtime = -1, size = -1
             WHERE tool IN ('claude-code', 'codex') AND title LIKE '[large]%'
               AND archived_at IS NULL",
            vec![],
        )],
    )
}

/// Respell stored project paths as on disk, so case variants written by a
/// version without `project_key` merge into one project. Only the paths in
/// rows not yet checked are looked at; a schema bump would re-parse every
/// session on disk to fix a handful of strings.
fn respell_projects(conn: &Connection) -> Result<()> {
    const KEY: &str = "project_case_upto";
    let (mark, top) = unchecked_rowids(conn, KEY)?;
    if top <= mark {
        return Ok(());
    }
    let projects: Vec<String> = conn
        .prepare(
            "SELECT DISTINCT project FROM files
             WHERE project != '' AND rowid > ?1 AND rowid <= ?2",
        )?
        .query_map(params![mark, top], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let mut updates = Vec::new();
    for project in projects {
        let key = crate::util::project_key(&project);
        if key != project {
            updates.push((
                "UPDATE files SET project = ?1 WHERE project = ?2",
                vec![key, project],
            ));
        }
    }
    apply_without_waiting(conn, KEY, top, &updates)
}

/// After a schema bump drops the cache tables, replay archived sessions back
/// into them from the durable `archive` table, so search, `trace`, and reading
/// keep working for sessions whose originals the tool deleted. This is what
/// makes archive survive a rebuild; without it a version bump would silently
/// lose exactly the data that cannot be re-derived from disk.
fn rehydrate_archive(conn: &Connection) -> Result<()> {
    let mut stmt = conn.prepare(
        "SELECT session_id, path, tool, project, title, started, ended,
                kind, transcript, touched, archived_at FROM archive",
    )?;
    let rows: Vec<ArchiveRow> = stmt
        .query_map([], |r| {
            Ok(ArchiveRow {
                session_id: r.get(0)?,
                path: r.get(1)?,
                tool: r.get(2)?,
                project: r.get(3)?,
                title: r.get(4)?,
                started: r.get(5)?,
                ended: r.get(6)?,
                kind: r.get(7)?,
                transcript: r.get(8)?,
                touched: r.get(9)?,
                archived_at: r.get(10)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;

    for a in rows {
        // The transcript is the durable backup; if it will not deserialize,
        // skip the session rather than rehydrate an empty shell that claims to
        // have content - that would be silent data loss disguised as success.
        let msgs = match decode_archive_transcript(&a.transcript) {
            Ok(m) => m,
            Err(e) => {
                eprintln!(
                    "archive: skipping {} - unreadable transcript ({e})",
                    a.session_id
                );
                continue;
            }
        };
        let paths: Vec<String> = serde_json::from_str(&a.touched).unwrap_or_else(|e| {
            eprintln!("archive: {} has unreadable provenance ({e})", a.session_id);
            Vec::new()
        });

        // Idempotent: clear any existing cache rows for this session first, so
        // re-running rehydrate never duplicates messages/FTS rows.
        delete_session_msgs(conn, &a.session_id)?;
        delete_session_provenance(conn, &a.session_id)?;
        conn.execute(
            "DELETE FROM files WHERE session_id = ?1",
            params![a.session_id],
        )?;

        // mtime/size are forced to 0 so that if this file ever reappears on
        // disk, the next sync always sees a mismatch and re-parses it, clearing
        // archived_at. msg_count comes from the actual transcript, never the
        // stored count, so the displayed count can never outrun the content.
        conn.execute(
            "INSERT INTO files
             (path, mtime, size, session_id, tool, project, title, started, ended,
              msg_count, kind, archived_at)
             VALUES (?1,0,0,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
            params![
                a.path,
                a.session_id,
                a.tool,
                crate::util::project_key(&a.project),
                a.title,
                a.started,
                a.ended,
                msgs.len() as i64,
                a.kind,
                a.archived_at,
            ],
        )?;
        {
            let mut ins_row = conn.prepare_cached(
                "INSERT INTO messages(session_id, role, text, full_text)
                     VALUES (?1,?2,?3,?4)",
            )?;
            let mut ins_fts =
                conn.prepare_cached("INSERT INTO msgs(rowid, text) VALUES (?1,?2)")?;
            for message in &msgs {
                // Re-normalize on rehydrate: pre-fix archives hold raw/NFD JSON,
                // so this is where archived Korean sessions become NFC again.
                // Also redact - a pre-redaction archive holds raw secrets.
                let text = crate::redact::redact(&crate::util::nfc(&message.text)).into_owned();
                let full_text = message
                    .full_text
                    .as_deref()
                    .map(|text| crate::redact::redact(&crate::util::nfc(text)).into_owned());
                // External-content FTS requires byte-identical message text.
                ins_row.execute(params![a.session_id, message.role, text, full_text])?;
                ins_fts.execute(params![conn.last_insert_rowid(), text])?;
            }
        }
        let mut ins_touched =
            conn.prepare_cached("INSERT OR IGNORE INTO touched(session_id, path) VALUES (?1,?2)")?;
        for p in &paths {
            ins_touched.execute(params![a.session_id, crate::util::nfc(p)])?;
        }
    }
    Ok(())
}

struct ArchiveRow {
    session_id: String,
    path: String,
    tool: String,
    project: String,
    title: String,
    started: Option<String>,
    ended: Option<String>,
    kind: String,
    transcript: String,
    touched: String,
    archived_at: String,
}

/// Bring the index up to date with what is on disk. Files whose (mtime, size)
/// changed since the last run are re-parsed; archived rows whose source has
/// returned unchanged are made live again without re-reading the transcript.
/// Insert one parsed session into the cache tables (files, messages, msgs,
/// touched) and tag it if an oh-my-* harness drove it. `key` is the stored
/// path/identity, `mtime` the change-token, `size` the byte size (0 for
/// shared-store sessions). Shared by the file-per-session and shared-store paths.
fn index_one(
    tx: &rusqlite::Transaction,
    session: &crate::model::Session,
    key: &str,
    mtime: i64,
    size: i64,
    output_mode: ToolOutputMode,
) -> Result<()> {
    delete_session_provenance(tx, &session.id)?;
    // A path that was archived (the tool deleted it, now it is back) is live
    // again: this INSERT clears archived_at, and the durable copy is dropped.
    tx.execute(
        "DELETE FROM archive WHERE session_id = ?1",
        params![session.id],
    )?;
    tx.execute(
        "INSERT OR REPLACE INTO files
         (path, mtime, size, session_id, tool, project, title, started, ended, msg_count, kind,
          reader)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)",
        params![
            key,
            mtime,
            size,
            session.id,
            session.tool,
            crate::util::project_key(&session.project),
            crate::redact::redact(&session.title).as_ref(),
            session.started.map(|t| t.to_rfc3339()),
            session.ended.map(|t| t.to_rfc3339()),
            session.messages.len() as i64,
            if session.subagent { "sub" } else { "main" },
            READER,
        ],
    )?;
    fold_moved_copy(tx, session, key)?;
    // Normalize once and reuse for the plain row and external-content FTS row:
    // they MUST be byte-identical or FTS delete/rebuild corrupts. Strip secrets
    // before they enter the index, which outlives the original session in
    // archive mode.
    let rows: Vec<MessageRow> = session
        .messages
        .iter()
        .map(|m| {
            let text = crate::redact::redact(&crate::util::nfc(&m.text)).into_owned();
            let full_text = if output_mode == ToolOutputMode::Full {
                match &m.tool {
                    Some(crate::model::ToolEvent::Summary(summary)) => {
                        summary.output.as_deref().map(|output| {
                            crate::redact::redact(&crate::util::nfc(output)).into_owned()
                        })
                    }
                    _ => None,
                }
            } else {
                None
            };
            (m.role.label(), text, full_text)
        })
        .collect();
    // A live session usually changed by appending, so most of its stored rows
    // are already right. Rewriting them all would make each sync cost the
    // whole session in FTS work (a trigram delete tokenizes the old text
    // again), so keep the rows that match the new parse and replace only those
    // after the first difference.
    let (kept, stale_from) = stored_prefix(tx, &session.id, &rows)?;
    if let Some(first_id) = stale_from {
        delete_session_msgs_from(tx, &session.id, first_id)?;
    }
    // Contract: messages are inserted in transcript order within one
    // transaction, so the autoincrement messages.id is a monotonic proxy for
    // order (preview + the web transcript rely on it). Keep this sequential.
    // The kept rows still exist, so every new id is larger than theirs.
    {
        let mut ins_row = tx.prepare_cached(
            "INSERT INTO messages(session_id, role, text, full_text)
             VALUES (?1,?2,?3,?4)",
        )?;
        let mut ins_fts = tx.prepare_cached("INSERT INTO msgs(rowid, text) VALUES (?1,?2)")?;
        for (role, text, full_text) in &rows[kept..] {
            ins_row.execute(params![session.id, role, text, full_text])?;
            ins_fts.execute(params![tx.last_insert_rowid(), text])?;
        }
        let mut ins_touched =
            tx.prepare_cached("INSERT OR IGNORE INTO touched(session_id, path) VALUES (?1,?2)")?;
        for p in &session.touched {
            ins_touched.execute(params![session.id, crate::util::nfc(p)])?;
        }
        // Evidence layer (a log, not a set - the same file edited twice keeps
        // both rows). Prior rows were cleared with `touched` above.
        let mut ins_edit = tx.prepare_cached(
            "INSERT INTO edits(session_id, path, kind, ts, snippet) VALUES (?1,?2,?3,?4,?5)",
        )?;
        for e in &session.edits {
            ins_edit.execute(params![
                session.id,
                crate::util::nfc(&e.path),
                e.kind.as_str(),
                e.ts.map(|t| t.to_rfc3339()),
                crate::redact::redact(&e.snippet).as_ref(),
            ])?;
        }
    }
    // Tag sessions an oh-my-* harness drove (it wraps Claude Code / Codex /
    // OpenCode) so they are filterable; recomputed on every reindex.
    if matches!(session.tool, "claude-code" | "codex" | "opencode") {
        if let Some(h) = crate::adapters::harness::detect(&session.project) {
            add_tag(tx, &session.id, h)?;
        }
    }
    Ok(())
}

/// The source exists again with the exact metadata we indexed before it was
/// mistakenly archived. Its searchable rows are still present, so restoring
/// the live marker needs no transcript parse or FTS rewrite.
fn restore_unchanged(conn: &mut Connection, keys: &[String]) -> Result<()> {
    if keys.is_empty() {
        return Ok(());
    }
    let tx = conn.transaction()?;
    for key in keys {
        tx.execute(
            "DELETE FROM archive WHERE session_id = (SELECT session_id FROM files WHERE path = ?1)",
            params![key],
        )?;
        tx.execute(
            "UPDATE files SET archived_at = NULL WHERE path = ?1",
            params![key],
        )?;
    }
    tx.commit()?;
    Ok(())
}

/// A Codex conversation can change path: archiving a thread moves its rollout,
/// and after the history migration Codex may delete the rollout while the
/// thread lives on in its history db. The old path's row is kept as archived,
/// so once the conversation is indexed at its new path the kept row is a second
/// listing of it. Fold it in, moving its tags and note across, unless it held
/// more messages than the new copy - folding that would lose content.
fn fold_moved_copy(
    tx: &rusqlite::Transaction,
    session: &crate::model::Session,
    key: &str,
) -> Result<()> {
    if session.tool != "codex" {
        return Ok(());
    }
    let Some(rollout) = rollout_id_of(key) else {
        return Ok(());
    };
    // Not only rows already archived: the old row can still be live when the
    // new one is indexed (its adapter reconciles later). A live row whose
    // file still exists is a second copy, not a move, and is left alone.
    let kept: Vec<(String, String, i64, bool)> = tx
        .prepare(
            "SELECT path, session_id, msg_count, archived_at IS NOT NULL FROM files
             WHERE tool = 'codex' AND path <> ?1 AND instr(lower(path), ?2) > 0",
        )?
        .query_map(params![key, rollout], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    for (path, sid, count, archived) in kept {
        if sid == session.id
            || rollout_id_of(&path).as_deref() != Some(rollout.as_str())
            || count > session.messages.len() as i64
            || (!archived && std::path::Path::new(&path).exists())
        {
            continue;
        }
        for table in ["tags", "notes", "summaries"] {
            tx.execute(
                &format!("UPDATE OR IGNORE {table} SET session_id = ?2 WHERE session_id = ?1"),
                params![sid, session.id],
            )?;
        }
        delete_session_msgs(tx, &sid)?;
        delete_session_provenance(tx, &sid)?;
        for table in ["files", "archive", "summaries", "tags", "notes"] {
            tx.execute(
                &format!("DELETE FROM {table} WHERE session_id = ?1"),
                params![sid],
            )?;
        }
    }
    Ok(())
}

/// The end-of-adapter sync line. Honest about failures: "indexed 12/14
/// (2 failed to parse)" rather than pretending everything landed.
fn report_indexed(tool: &str, total: usize, failed: usize) {
    if failed > 0 {
        eprintln!(
            "\r[{tool}] indexed {}/{total} ({failed} failed to parse)    ",
            total - failed
        );
    } else {
        eprintln!("\r[{tool}] indexed {total}/{total}    ");
    }
}

/// Brings the index up to date, after any other process that does the same.
pub fn sync(conn: &mut Connection, only_tool: Option<&str>) -> Result<()> {
    sync_bounded(conn, only_tool, None)
}

/// Like [`sync`], for a command that only wants to look something up: while
/// another process takes long over it, the index is used as it is.
pub fn freshen(conn: &mut Connection, only_tool: Option<&str>) -> Result<()> {
    if is_incomplete(conn)? {
        return sync(conn, only_tool);
    }
    let Some(turn) = my_turn(SYNC_LOCK, FRESHEN_WAITS, || ()) else {
        let whose = whose_turn(SYNC_LOCK);
        eprintln!(
            "Another sessionwiki{whose} is updating the index; this is what stands in it until then."
        );
        return Ok(());
    };
    sync_in_turn(conn, only_tool, None)?;
    drop(turn);
    Ok(())
}

/// One process at a time syncs. Two would read the same sessions, and SQLite
/// gives up on a writer that has to wait for the other for five seconds.
const SYNC_LOCK: &str = "sync.lock";
const FRESHEN_WAITS: Duration = Duration::from_secs(5);

/// Like [`sync`], but when `since` is set, only files/sessions modified at or
/// after that epoch-second are (re)parsed - a bounded FRESHNESS top-up for the
/// MCP path, so `recent_sessions` picks up a just-started sibling without paying
/// the full-corpus re-parse (the 46GB-codex trap). Deletion reconciliation still
/// sees every file, so a bounded run never archives a live session; older
/// changed files are simply left for the next full `sync`.
pub fn sync_bounded(
    conn: &mut Connection,
    only_tool: Option<&str>,
    since: Option<i64>,
) -> Result<()> {
    let first = is_incomplete(conn)?;
    let turn = my_turn(SYNC_LOCK, Duration::MAX, || {
        let what = if first { "making" } else { "updating" };
        let whose = whose_turn(SYNC_LOCK);
        eprintln!("Another sessionwiki{whose} is {what} the index; waiting for it.");
    });
    sync_in_turn(conn, only_tool, since)?;
    drop(turn);
    Ok(())
}

fn sync_in_turn(conn: &mut Connection, only_tool: Option<&str>, since: Option<i64>) -> Result<()> {
    let adapters: Vec<Box<dyn Adapter>> = match only_tool {
        Some(t) => adapters::named(t),
        None => adapters::all(),
    };
    let incomplete = is_incomplete(conn)?;
    if incomplete {
        mark_first_sync(conn, "begun")?;
    }
    let mut first = is_empty(conn)?;
    // Not to somebody who has no session yet: they would hear it at every command.
    sync_with_progress(conn, &adapters, since, &mut |now| {
        if first && now.total.is_some_and(|total| total > 0) {
            first = false;
            tell_first_time();
        }
    })?;
    if incomplete && only_tool.is_none() && since.is_none() {
        mark_first_sync(conn, "done")?;
    }
    Ok(())
}

/// Says in `meta` whether every session has been read once. An index of before
/// this mark has none, and counts as complete when it holds a session.
const FIRST_SYNC: &str = "first_sync";

fn mark_first_sync(conn: &Connection, state: &str) -> Result<()> {
    conn.execute(
        "INSERT INTO meta(key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![FIRST_SYNC, state],
    )?;
    Ok(())
}

/// Whether sessions may be missing because the first sync is not over: it is
/// running, was stopped, or read one tool or the last minutes only.
pub fn is_incomplete(conn: &Connection) -> Result<bool> {
    let state: Option<String> = conn
        .query_row("SELECT value FROM meta WHERE key = ?1", [FIRST_SYNC], |r| {
            r.get(0)
        })
        .optional()?;
    match state {
        Some(state) => Ok(state != "done"),
        None => Ok(conn.query_row(
            "SELECT NOT EXISTS (SELECT 1 FROM files WHERE archived_at IS NULL)",
            [],
            |r| r.get(0),
        )?),
    }
}

fn is_empty(conn: &Connection) -> Result<bool> {
    let sql = "SELECT NOT EXISTS (SELECT 1 FROM files) AND NOT EXISTS (SELECT 1 FROM archive)";
    Ok(conn.query_row(sql, [], |r| r.get(0))?)
}

/// What is about to be made, where, and what becomes of it: said before the
/// first session is read. Not a question, for a program that reads the answer
/// of `--json` or speaks to the MCP server could not answer one.
fn tell_first_time() {
    let place = db_path().unwrap_or_default();
    eprintln!(
        "Making a searchable copy of the AI sessions on this machine in {}. It stays on this machine.",
        place.display()
    );
    if std::env::var_os("SESSIONWIKI_NO_ARCHIVE").is_none() {
        eprintln!(
            "The copy is kept when a tool deletes a session. Set SESSIONWIKI_NO_ARCHIVE=1 to drop it then."
        );
    }
}

/// Like [`sync_bounded`], but over an explicit adapter list instead of the
/// built-in registry. A program that embeds this crate as a library can index
/// its own sessions by passing its own [`Adapter`] alongside `adapters::all()`.
/// Readers without that adapter use the indexed transcript; call this again
/// to make later changes to those sessions visible to the standalone binary.
pub fn sync_with(
    conn: &mut Connection,
    adapters: &[Box<dyn Adapter>],
    since: Option<i64>,
) -> Result<()> {
    sync_with_progress(conn, adapters, since, &mut |_| {})
}

/// A sync that is stopped keeps what it has read up to the last of these.
const SAVE_EVERY: Duration = Duration::from_secs(2);

/// A snapshot of the work attempted for one adapter during a sync.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SyncProgress<'a> {
    /// The current adapter's tool name.
    pub tool: &'a str,
    /// One-based position of the adapter in the supplied list.
    pub adapter: usize,
    /// Number of supplied adapters, including those with no pending work.
    pub adapters: usize,
    /// Number of pending sessions whose parse was attempted.
    pub done: usize,
    /// Pending sessions to attempt, or `None` while discovery is in progress.
    pub total: Option<usize>,
}

/// Like [`sync_with`], reporting per-adapter progress to an embedder.
///
/// Each adapter starts with `done = 0, total = None`, followed after discovery
/// by `done = 0, total = Some(n)`, including when `n` is zero. Unchanged,
/// restored, out-of-range and unstatable sessions are excluded from `n`.
/// Each attempted parse advances `done`, including parse failures. Callbacks
/// run synchronously and may run inside an index transaction: an attempted
/// session is not necessarily committed yet. A database error can stop sync
/// before a final report; parse errors are reported and sync continues as in
/// [`sync_with`]. An empty adapter list produces no callbacks.
pub fn sync_with_progress(
    conn: &mut Connection,
    adapters: &[Box<dyn Adapter>],
    since: Option<i64>,
    on_progress: &mut dyn FnMut(&SyncProgress<'_>),
) -> Result<()> {
    // Per-session progress redraws one line with `\r`, which only means
    // anything on a terminal. Redirected into a log it becomes a single line
    // megabytes long, so decide once per sync and skip those writes when stderr
    // is not a terminal. Warnings and the per-tool summary still print.
    let progress = std::io::stderr().is_terminal();
    let output_mode = tool_output_mode(conn)?;
    let mut known: HashMap<String, (i64, i64, bool)> = HashMap::new();
    {
        let mut stmt =
            conn.prepare("SELECT path, mtime, size, archived_at IS NOT NULL FROM files")?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                (
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, bool>(3)?,
                ),
            ))
        })?;
        for row in rows {
            let (path, ms) = row?;
            known.insert(path, ms);
        }
    }

    let mut archived_total = 0usize;
    for (adapter_index, adapter) in adapters.iter().enumerate() {
        // `store_present` tells "the tool pruned some sessions" (root exists,
        // those gone) apart from "the whole store vanished" (uninstall,
        // unmounted) - we must not mass-archive on the latter.
        let tool = adapter.name();
        let mut report = |done, total| {
            on_progress(&SyncProgress {
                tool,
                adapter: adapter_index + 1,
                adapters: adapters.len(),
                done,
                total,
            })
        };
        report(0, None);
        let store_present = adapter.root().is_some_and(|r| r.exists());

        // Shared store (e.g. OpenCode's SQLite db): enumerate sessions by key +
        // change-token and re-parse only the changed ones, bypassing the
        // file-per-session path. The token is stored in the `mtime` column
        // (size 0), so the same change comparison works.
        if let Some(store) = adapter.store() {
            let mut seen: Vec<String> = Vec::with_capacity(store.keys.len());
            let mut pending: Vec<String> = Vec::new();
            let mut restore: Vec<String> = Vec::new();
            for (key, token) in &store.keys {
                match known.get(key) {
                    Some(&(mtime, 0, true)) if mtime == *token => restore.push(key.clone()),
                    Some(&(mtime, 0, false)) if mtime == *token => {}
                    old if old.is_some_and(|row| row.2 || row.0 < 0 || row.1 < 0)
                        || since.is_none_or(|s| {
                            adapter
                                .sync_activity_at(key, old.is_some())
                                .map_or(*token, |time| time.timestamp())
                                >= s
                        }) =>
                    {
                        pending.push(key.clone());
                    }
                    _ => {}
                }
                seen.push(key.clone());
            }
            restore_unchanged(conn, &restore)?;
            report(0, Some(pending.len()));
            // Reconcile deletions only when the whole store was read this run.
            // If a backing db was present but unreadable (locked, half-written),
            // `seen` is partial - pruning off it would archive the whole corpus
            // on a transient hiccup, so skip reconciliation until a clean read.
            if store.had_error {
                // The discover path says this out loud; this one did not. It is
                // the path aider takes, whose walk is capped at two seconds over
                // the whole home - so on a large home the flag can be set every
                // run, reconciliation never happens, and nothing says why a
                // session the tool deleted is still listed.
                eprintln!(
                    "[{tool}] the store could not be read in full; \
                     skipping deletion reconciliation this run"
                );
            } else {
                archived_total += archive_or_prune(
                    conn,
                    tool,
                    &seen,
                    store_present,
                    adapter.reconcile_scope().as_deref(),
                )?;
            }

            if !pending.is_empty() {
                let token_of: HashMap<&str, i64> =
                    store.keys.iter().map(|(k, t)| (k.as_str(), *t)).collect();
                let total = pending.len();
                let mut failed = 0usize;
                let mut tx = conn.transaction()?;
                let mut saved = Instant::now();
                for (i, key) in pending.iter().enumerate() {
                    if saved.elapsed() > SAVE_EVERY {
                        tx.commit()?;
                        tx = conn.transaction()?;
                        saved = Instant::now();
                    }
                    if progress {
                        eprint!("\r[{tool}] indexing {}/{total}", i + 1);
                        std::io::stderr().flush().ok();
                    }
                    // A failed parse is warned, not silently dropped: the user
                    // must know a session is missing from the corpus.
                    let mut session = match adapters::parse_session_key(adapter.as_ref(), key) {
                        Ok(s) => s,
                        Err(e) => {
                            failed += 1;
                            eprintln!("\r[{tool}] failed to parse {key}: {e:#}");
                            report(i + 1, Some(total));
                            continue;
                        }
                    };
                    let token = token_of.get(key.as_str()).copied().unwrap_or(0);
                    let unavail = adapter.unavailable_metadata(key);
                    if unavail.any() {
                        let prior = tx
                            .query_row(
                                "SELECT title,project,kind='sub' FROM files WHERE path=?1",
                                [key],
                                |r| {
                                    Ok((
                                        r.get::<_, String>(0)?,
                                        r.get::<_, String>(1)?,
                                        r.get::<_, bool>(2)?,
                                    ))
                                },
                            )
                            .optional()?;
                        if let Some((title, project, subagent)) = prior {
                            if unavail.title {
                                session.title = title;
                            }
                            if unavail.project {
                                session.project = project;
                            }
                            if unavail.subagent {
                                session.subagent = subagent;
                            }
                        }
                    }
                    index_one(&tx, &session, key, token, 0, output_mode)?;
                    report(i + 1, Some(total));
                }
                tx.commit()?;
                report_indexed(tool, total, failed);
            }
            continue;
        }

        let discovered = adapter.discover();
        let mut seen: Vec<String> = Vec::with_capacity(discovered.files.len());
        let mut pending: Vec<(PathBuf, i64, i64)> = Vec::new();
        let mut restore: Vec<String> = Vec::new();

        for f in discovered.files {
            let meta = match f.metadata() {
                Ok(m) => m,
                Err(e) => {
                    // The file was just discovered, so it exists: a failed
                    // stat must keep it in `seen` (dropping it would let
                    // reconciliation archive a live session) and be warned,
                    // not swallowed.
                    eprintln!("\r[{tool}] failed to stat {}: {e}", f.display());
                    seen.push(f.to_string_lossy().into_owned());
                    continue;
                }
            };
            let mtime = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0);
            let size = meta.len() as i64;
            let key = f.to_string_lossy().into_owned();
            match known.get(&key) {
                Some(&(old_mtime, old_size, true)) if old_mtime == mtime && old_size == size => {
                    restore.push(key.clone());
                }
                Some(&(old_mtime, old_size, false)) if old_mtime == mtime && old_size == size => {}
                old if old.is_some_and(|row| row.2 || row.0 < 0 || row.1 < 0)
                    || since.is_none_or(|s| mtime >= s) =>
                {
                    pending.push((f, mtime, size));
                }
                _ => {}
            }
            seen.push(key);
        }
        restore_unchanged(conn, &restore)?;
        report(0, Some(pending.len()));

        // Same guard the shared-store path has: a partial walk (an unreadable
        // directory) means `seen` is incomplete - reconciling deletions off it
        // would archive live sessions, so wait for a clean walk.
        if discovered.had_error {
            eprintln!(
                "[{tool}] some session directories could not be read; \
                 skipping deletion reconciliation this run"
            );
        } else {
            archived_total += archive_or_prune(
                conn,
                tool,
                &seen,
                store_present,
                adapter.reconcile_scope().as_deref(),
            )?;
        }

        if pending.is_empty() {
            continue;
        }
        let total = pending.len();
        let mut done = 0usize;
        let mut failed = 0usize;
        let mut tx = conn.transaction()?;
        let mut saved = Instant::now();
        for (path, mtime, size) in pending {
            if saved.elapsed() > SAVE_EVERY {
                tx.commit()?;
                tx = conn.transaction()?;
                saved = Instant::now();
            }
            done += 1;
            if progress {
                eprint!("\r[{tool}] indexing {done}/{total}");
                std::io::stderr().flush().ok();
            }

            // A failed parse is warned, not silently dropped: the user must
            // know a session is missing from the corpus.
            let session = match adapters::parse_session(adapter.as_ref(), &path) {
                Ok(s) => s,
                Err(e) => {
                    failed += 1;
                    eprintln!("\r[{tool}] failed to parse {}: {e:#}", path.display());
                    report(done, Some(total));
                    continue;
                }
            };
            let key = path.to_string_lossy();
            index_one(&tx, &session, &key, mtime, size, output_mode)?;
            report(done, Some(total));
        }
        tx.commit()?;
        report_indexed(tool, total, failed);
    }

    // The one passive signal that archive is earning its keep: how many
    // sessions we kept this run that the tool deleted, and the running total.
    if archived_total > 0 {
        let kept: i64 = conn.query_row(
            "SELECT count(*) FROM files WHERE kind='main' AND archived_at IS NOT NULL",
            [],
            |r| r.get(0),
        )?;
        eprintln!(
            "archived {archived_total} session(s) the tool removed ({kept} kept that your tools have deleted)"
        );
    }
    Ok(())
}

/// One `messages` row as `index_one` stores it: role, text, full_text.
type MessageRow = (&'static str, String, Option<String>);

/// How many leading `rows` are already stored for `session_id`, in order, and
/// the id of the first stored row after them. That id is `None` when every
/// stored row matched, so the new rows only need appending.
fn stored_prefix(
    conn: &Connection,
    session_id: &str,
    rows: &[MessageRow],
) -> Result<(usize, Option<i64>)> {
    fn same_text(stored: ValueRef<'_>, new: Option<&str>) -> bool {
        match (stored, new) {
            (ValueRef::Null, None) => true,
            (ValueRef::Text(stored), Some(new)) => stored == new.as_bytes(),
            _ => false,
        }
    }
    let mut stmt = conn.prepare_cached(
        "SELECT id, role, text, full_text FROM messages WHERE session_id = ?1 ORDER BY id",
    )?;
    let mut stored = stmt.query(params![session_id])?;
    let mut kept = 0;
    while let Some(row) = stored.next()? {
        let same = match rows.get(kept) {
            Some((role, text, full_text)) => {
                same_text(row.get_ref(1)?, Some(role))
                    && same_text(row.get_ref(2)?, Some(text))
                    && same_text(row.get_ref(3)?, full_text.as_deref())
            }
            None => false,
        };
        if !same {
            return Ok((kept, Some(row.get(0)?)));
        }
        kept += 1;
    }
    Ok((kept, None))
}

/// External-content FTS5 requires handing back the old rows on delete.
fn delete_session_msgs(conn: &Connection, session_id: &str) -> Result<()> {
    delete_session_msgs_from(conn, session_id, i64::MIN)
}

/// Delete the session's messages whose id is `first_id` or larger.
fn delete_session_msgs_from(conn: &Connection, session_id: &str, first_id: i64) -> Result<()> {
    conn.execute(
        "INSERT INTO msgs(msgs, rowid, text)
         SELECT 'delete', id, text FROM messages WHERE session_id = ?1 AND id >= ?2",
        params![session_id, first_id],
    )?;
    conn.execute(
        "DELETE FROM messages WHERE session_id = ?1 AND id >= ?2",
        params![session_id, first_id],
    )?;
    Ok(())
}

/// Clear a session's derived provenance - `touched` AND `edits` together - so a
/// delete site can never remember one and forget the other (they drifted once,
/// leaving orphaned edit rows visible through `edits_for`).
fn delete_session_provenance(conn: &Connection, session_id: &str) -> Result<()> {
    conn.execute(
        "DELETE FROM touched WHERE session_id = ?1",
        params![session_id],
    )?;
    conn.execute(
        "DELETE FROM edits WHERE session_id = ?1",
        params![session_id],
    )?;
    Ok(())
}

/// Reconcile the index with a tool's store after discovery. Sessions whose
/// original file disappeared are **archived** (kept in the durable `archive`
/// table and flagged in `files`, with messages/touched left in place so
/// search and trace keep working) instead of deleted - unless
/// `SESSIONWIKI_NO_ARCHIVE` is set or the session has no indexed content, in
/// which case they are pruned as before. Returns how many were newly archived.
///
/// Guard: if the store root is gone (uninstalled, unmounted), do not touch its
/// sessions - that is "the whole store vanished", not "the tool pruned some".
/// An existing-but-empty store is a legitimate prune-everything and proceeds.
fn archive_or_prune(
    conn: &Connection,
    tool: &str,
    seen: &[String],
    store_present: bool,
    scope: Option<&str>,
) -> Result<usize> {
    let no_archive = std::env::var_os("SESSIONWIKI_NO_ARCHIVE").is_some();
    // A scoped adapter speaks only for the keys under its prefix; everything
    // else under the same tool name belongs to another store and must be left
    // alone. Filtering happens in Rust, not with SQL `LIKE`: keys are paths and
    // `_` is a LIKE wildcard.
    let in_scope = |key: &str| scope.is_none_or(|p| key.starts_with(p));
    let seen_set: std::collections::HashSet<&str> = seen
        .iter()
        .map(String::as_str)
        .filter(|k| in_scope(k))
        .collect();

    let mut stmt =
        conn.prepare("SELECT path, session_id FROM files WHERE tool = ?1 AND archived_at IS NULL")?;
    let all_live: Vec<(String, String)> = stmt
        .query_map(params![tool], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    // A session still live at a path discovery did return was not deleted; the
    // gone row is a second spelling of it, and archiving it would keep both.
    let still_live: std::collections::HashSet<String> = all_live
        .iter()
        .filter(|(p, _)| seen_set.contains(p.as_str()))
        .map(|(_, sid)| sid.clone())
        .collect();
    let live: Vec<(String, String)> = all_live.into_iter().filter(|(p, _)| in_scope(p)).collect();
    let gone: Vec<(String, String)> = live
        .into_iter()
        .filter(|(p, _)| !seen_set.contains(p.as_str()))
        .collect();
    if gone.is_empty() {
        return Ok(0);
    }
    if !store_present {
        eprintln!(
            "[{tool}] store not found - skipping ({} indexed session(s) left untouched, not archived)",
            gone.len()
        );
        return Ok(0);
    }
    // The root exists but discovery returned nothing while we still had live
    // sessions: could be a legitimate prune-everything, but also a transient
    // read failure (permissions, a half-mounted network FS). Archiving keeps
    // the data (reversible on the next good sync), but say so loudly.
    if seen_set.is_empty() {
        eprintln!(
            "[{tool}] no sessions found on disk but {} were indexed - archiving them; \
             if the store is just unreadable right now, they will un-archive on the next sync",
            gone.len()
        );
    }

    let mut archived = 0usize;
    for (path, sid) in gone {
        if still_live.contains(&sid) {
            conn.execute("DELETE FROM files WHERE path = ?1", params![path])?;
        } else if no_archive || !has_messages(conn, &sid)? {
            conn.execute("DELETE FROM files WHERE path = ?1", params![path])?;
            delete_session_msgs(conn, &sid)?;
            delete_session_provenance(conn, &sid)?;
        } else {
            archive_session(conn, &path, &sid)?;
            archived += 1;
        }
    }
    Ok(archived)
}

/// Nothing indexed means nothing to keep: an archived copy would hold a title
/// and no transcript.
fn has_messages(conn: &Connection, sid: &str) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM messages WHERE session_id = ?1)",
        params![sid],
        |r| r.get(0),
    )?)
}

/// Copy a session whose original file is gone into the durable `archive` table
/// and flag its `files` row. The messages/msgs/touched rows are left in place
/// so search and `trace` keep working; the archive copy is the rebuild-survival
/// backup (replayed by `rehydrate_archive` after a schema bump).
fn archive_session(conn: &Connection, path: &str, sid: &str) -> Result<()> {
    let mut s = conn
        .prepare("SELECT role, text, full_text FROM messages WHERE session_id = ?1 ORDER BY id")?;
    let rows: Vec<(String, String, Option<String>)> = s
        .query_map(params![sid], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<rusqlite::Result<_>>()?;
    drop(s);
    let transcript: Vec<serde_json::Value> = rows
        .into_iter()
        .map(|(role, text, full_text)| match full_text {
            Some(full_text) => serde_json::json!([role, text, full_text]),
            None => serde_json::json!([role, text]),
        })
        .collect();
    let mut s = conn.prepare("SELECT path FROM touched WHERE session_id = ?1 ORDER BY rowid")?;
    let touched: Vec<String> = s
        .query_map(params![sid], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    drop(s);
    let transcript_json = serde_json::to_string(&transcript)?;
    let touched_json = serde_json::to_string(&touched)?;
    conn.execute(
        "INSERT OR REPLACE INTO archive
         (session_id, path, mtime, size, tool, project, title, started, ended,
          msg_count, kind, transcript, touched, archived_at)
         SELECT session_id, path, mtime, size, tool, project, title, started, ended,
                msg_count, kind, ?2, ?3, datetime('now')
         FROM files WHERE path = ?1",
        params![path, transcript_json, touched_json],
    )?;
    conn.execute(
        "UPDATE files SET archived_at = datetime('now') WHERE path = ?1",
        params![path],
    )?;
    Ok(())
}

/// Serializes to the agent-facing JSON contract: snake_case keys matching the
/// web API (`id`, `msgs`, tags as an array). The absolute `path` is never
/// serialized verbatim - only the tool's own `native_id` (the codex rollout /
/// claude transcript UUID extracted from the filename) is exposed, so an agent
/// can join a harness "tower" row (which knows only the native id) back to a
/// session without the local path ever leaking.
#[derive(Serialize)]
pub struct SessionRow {
    #[serde(rename = "id")]
    pub session_id: String,
    pub tool: String,
    /// The NATIVE session file path. Never serialized as-is; it is surfaced only
    /// as the extracted `native_id` UUID (or null when the filename carries no
    /// UUID) via [`ser_native_id`].
    #[serde(rename = "native_id", serialize_with = "ser_native_id")]
    pub path: String,
    pub project: String,
    pub title: String,
    pub started: Option<String>,
    /// When the session last had a message. A session resumed for weeks began
    /// long ago; this is what makes it recent. Absent where it was not read.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_active: Option<String>,
    #[serde(rename = "msgs")]
    pub msg_count: i64,
    pub kind: String,
    /// Tail of the conversation (last assistant message), so a list can show
    /// how the session ended without opening it.
    pub preview: Option<String>,
    /// Cached LLM synopsis, if `summarize` has been run for this session.
    pub summary: Option<String>,
    /// Comma-joined user tags, if any. Serialized as a string array (or null).
    #[serde(serialize_with = "ser_tags")]
    pub tags: Option<String>,
    /// True if the tool deleted the original and we kept the indexed copy.
    pub archived: bool,
    /// The swapdex account profile active when this session started, when a
    /// swapdex switch timeline exists on the machine. Null otherwise - a
    /// missing badge, never a guess.
    pub account: Option<String>,
}

/// Tags are stored comma-joined but the JSON contract is an array (matching the
/// web API). Null when there are no tags.
fn ser_tags<S: serde::Serializer>(tags: &Option<String>, s: S) -> Result<S::Ok, S::Error> {
    match tags {
        Some(t) => s.collect_seq(t.split(',')),
        None => s.serialize_none(),
    }
}

/// Serialize a session's stored `path` as its `native_id` only: the tool's own
/// session UUID (or null when the filename carries no UUID). The absolute path
/// is never emitted - only the extracted UUID reaches the JSON contract.
fn ser_native_id<S: serde::Serializer>(path: &str, s: S) -> Result<S::Ok, S::Error> {
    match native_id_of(path) {
        Some(id) => s.serialize_some(&id),
        None => s.serialize_none(),
    }
}

/// Extract the native session UUID embedded in a session file's path - the id
/// the originating tool (and a harness "tower") knows the session by: the Codex
/// rollout UUID (`rollout-<ts>-<uuid>.jsonl`) or the Claude Code transcript UUID
/// (`<uuid>.jsonl`, or `agent-<uuid>.jsonl` for a subagent). Returns the first
/// canonical 8-4-4-4-12 UUID found in the file NAME, lowercased, or None when the
/// filename carries no UUID (tools that key sessions differently). Scanning the
/// file name (not the whole path) keeps a codex timestamp or a parent directory
/// from being mistaken for the session's own id.
pub fn native_id_of(path: &str) -> Option<String> {
    let name = std::path::Path::new(path).file_name()?.to_string_lossy();
    find_uuid(&name)
}

/// The id of the rollout that a Codex path stands for, which tells one copy of
/// a conversation from another. It is the native id, except after a revert:
/// Codex goes on in a new `rollout-<ts>-<thread>_<rollout>.jsonl` then, leaves
/// the first rollout as it is, and keeps the items of each in its history db
/// under the id of the rollout.
pub(crate) fn rollout_id_of(path: &str) -> Option<String> {
    let name = std::path::Path::new(path).file_name()?.to_string_lossy();
    let thread = find_uuid(&name)?;
    let name = name.to_ascii_lowercase();
    let rollout = name
        .split_once(&format!("{thread}_"))
        .and_then(|(_, after)| after.get(..36))
        .filter(|id| is_uuid_bytes(id.as_bytes()));
    Some(rollout.map_or(thread, str::to_owned))
}

/// The first canonical UUID (8-4-4-4-12 hex with dashes) appearing in `s`,
/// lowercased. None when there is no such substring.
fn find_uuid(s: &str) -> Option<String> {
    let b = s.as_bytes();
    if b.len() < 36 {
        return None;
    }
    for start in 0..=b.len() - 36 {
        if is_uuid_bytes(&b[start..start + 36]) {
            return Some(s[start..start + 36].to_ascii_lowercase());
        }
    }
    None
}

/// Whether a 36-byte window is a canonical UUID: hex everywhere except dashes at
/// positions 8, 13, 18, 23.
fn is_uuid_bytes(b: &[u8]) -> bool {
    b.len() == 36
        && b.iter().enumerate().all(|(i, &c)| match i {
            8 | 13 | 18 | 23 => c == b'-',
            _ => c.is_ascii_hexdigit(),
        })
}

/// Whether `q` could be a native-id lookup (full UUID or a UUID prefix), as
/// opposed to a sessionwiki short id (always 12 hex chars, no dashes). A valid
/// UUID prefix longer than its first 8-hex group must carry a dash (position 8
/// is always `-`), so a plain-hex string of 9+ chars can only be a short id and
/// never triggers the native scan - which keeps short-id resolution unchanged.
pub(crate) fn looks_like_native_prefix(q: &str) -> bool {
    let len = q.len();
    if !(4..=36).contains(&len) {
        return false;
    }
    if !q.bytes().all(|c| c.is_ascii_hexdigit() || c == b'-') {
        return false;
    }
    // Plain hex, no dash: only a first-group prefix (<= 8 chars) can be a UUID.
    q.contains('-') || len <= 8
}

/// Correlated subquery for the preview column; messages.id preserves
/// insertion order, which is message order.
const PREVIEW_SQL: &str = "(SELECT substr(m2.text, 1, 280) FROM messages m2
    WHERE m2.session_id = f.session_id AND m2.role = 'assistant'
    ORDER BY m2.id DESC LIMIT 1)";

const SUMMARY_SQL: &str = "(SELECT s.summary FROM summaries s WHERE s.session_id = f.session_id)";

const TAGS_SQL: &str =
    "(SELECT group_concat(t.tag, ',') FROM tags t WHERE t.session_id = f.session_id)";

pub fn recent(
    conn: &Connection,
    limit: usize,
    tool: Option<&str>,
    project: Option<&str>,
    tag: Option<&str>,
    include_subagents: bool,
) -> Result<Vec<SessionRow>> {
    let filters = SearchFilters {
        tool,
        project,
        ..Default::default()
    };
    recent_filtered(conn, limit, filters, tag, include_subagents)
}

/// [`recent`] with the filters by session of a search. It has no use for the roles.
pub fn recent_filtered(
    conn: &Connection,
    limit: usize,
    filters: SearchFilters<'_>,
    tag: Option<&str>,
    include_subagents: bool,
) -> Result<Vec<SessionRow>> {
    filters.prepare(conn)?;
    let mut sql = format!(
        "SELECT session_id, tool, path, project, title, started, msg_count, kind, {PREVIEW_SQL}, {SUMMARY_SQL}, {TAGS_SQL}, (archived_at IS NOT NULL), COALESCE(ended, started)
         FROM files f WHERE 1=1",
    );
    let mut args: Vec<Box<dyn rusqlite::ToSql>> = Vec::new();
    // A tag filter is an explicit ask for *those* sessions; don't hide subagent
    // hits behind the main-only default (the tag cloud counts every kind, so a
    // sub-only tag would otherwise show in the cloud but return nothing here).
    if !include_subagents && tag.is_none() {
        sql.push_str(" AND kind = 'main'");
    }
    filters.add_by_session(&mut sql, &mut args);
    if let Some(t) = tag {
        sql.push_str(
            " AND EXISTS (SELECT 1 FROM tags g WHERE g.session_id = f.session_id AND g.tag = ?)",
        );
        args.push(Box::new(norm_tag(t))); // stored tags are normalized; match their form
    }
    // Recent means recently ACTIVE: a session resumed for weeks began long
    // ago, and ordering by its start buried it below everything begun since.
    // Both columns are UTC RFC 3339, so they order as text.
    sql.push_str(&format!(
        " ORDER BY COALESCE(ended, started) DESC LIMIT {limit}"
    ));

    let mut stmt = conn.prepare(&sql)?;
    let args = rusqlite::params_from_iter(args.iter().map(|arg| arg.as_ref()));
    let rows = stmt.query_map(args, |r| {
        Ok(SessionRow {
            last_active: r.get(12)?,
            session_id: r.get(0)?,
            tool: r.get(1)?,
            path: r.get(2)?,
            project: r.get(3)?,
            title: r.get(4)?,
            started: r.get(5)?,
            msg_count: r.get(6)?,
            kind: r.get(7)?,
            preview: r.get(8)?,
            summary: r.get(9)?,
            tags: r.get(10)?,
            archived: r.get(11)?,
            account: None,
        })
    })?;
    let mut out = rows.collect::<rusqlite::Result<Vec<_>>>()?;
    crate::account_link::annotate(out.iter_mut());
    Ok(out)
}

/// Recent main sessions whose launch project is EXACTLY this directory (for the
/// SessionStart recall hook). Exact equality - never the substring `--project`
/// filter, which over-matches sibling/child paths. Newest first, stable.
pub fn project_brief(conn: &Connection, project: &str, limit: usize) -> Result<Vec<SessionRow>> {
    let p = crate::util::project_key(project.trim_end_matches('/'));
    let mut stmt = conn.prepare(&format!(
        "SELECT session_id, tool, path, project, title, started, msg_count, kind, {PREVIEW_SQL}, {SUMMARY_SQL}, {TAGS_SQL}, (archived_at IS NOT NULL)
         FROM files f
         WHERE f.project = ?1 AND f.kind = 'main'
         ORDER BY f.started DESC, f.session_id
         LIMIT ?2"
    ))?;
    let rows = stmt.query_map(params![p, limit as i64], |r| {
        Ok(SessionRow {
            last_active: None,
            session_id: r.get(0)?,
            tool: r.get(1)?,
            path: r.get(2)?,
            project: r.get(3)?,
            title: r.get(4)?,
            started: r.get(5)?,
            msg_count: r.get(6)?,
            kind: r.get(7)?,
            preview: r.get(8)?,
            summary: r.get(9)?,
            tags: r.get(10)?,
            archived: r.get(11)?,
            account: None,
        })
    })?;
    let mut out = rows.collect::<rusqlite::Result<Vec<_>>>()?;
    crate::account_link::annotate(out.iter_mut());
    Ok(out)
}

pub struct Hit {
    pub row: SessionRow,
    pub role: String,
    pub snippet: String,
}

#[derive(Clone)]
struct SearchTerm {
    text: String,
}

/// Split user text into whitespace-separated terms, keeping quoted text as one
/// phrase. An unmatched opening quote consumes the remainder of the query.
fn parse_search_terms(query: &str) -> Vec<SearchTerm> {
    fn push(terms: &mut Vec<SearchTerm>, text: String) {
        if !text.trim().is_empty() {
            terms.push(SearchTerm { text });
        }
    }

    let normalized = crate::util::nfc(query);
    let mut chars = normalized.chars().peekable();
    let mut terms = Vec::new();
    let mut current = String::new();
    let mut phrase = String::new();
    let mut in_phrase = false;

    while let Some(ch) = chars.next() {
        if in_phrase {
            if ch == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    phrase.push('"');
                } else {
                    push(&mut terms, std::mem::take(&mut phrase));
                    in_phrase = false;
                }
            } else {
                phrase.push(ch);
            }
        } else if ch == '"' {
            if !current.is_empty() {
                push(&mut terms, std::mem::take(&mut current));
            }
            in_phrase = true;
        } else if ch.is_whitespace() {
            if !current.is_empty() {
                push(&mut terms, std::mem::take(&mut current));
            }
        } else {
            current.push(ch);
        }
    }
    if in_phrase {
        push(&mut terms, phrase);
    } else if !current.is_empty() {
        push(&mut terms, current);
    }
    terms
}

/// Return an MCP query rejection, if any: only a query with no terms at all.
pub fn mcp_search_guard(_conn: &Connection, query: &str) -> Result<Option<&'static str>> {
    if parse_search_terms(query).is_empty() {
        return Ok(Some("query must contain at least one search term"));
    }
    Ok(None)
}

fn is_trigram_tokenizer(spec: &str) -> bool {
    spec.split_whitespace()
        .next()
        .is_some_and(|word| word.eq_ignore_ascii_case("trigram"))
}

/// Search each message for every query term, then return its best session hit.
/// Terms are ANDed in one message; double quotes keep their contents together
/// as a phrase. Trigram supports substring and CJK searches; other configured
/// tokenizers use their own word-search behavior.
pub fn search(
    conn: &Connection,
    query: &str,
    limit: usize,
    tool: Option<&str>,
    project: Option<&str>,
) -> Result<Vec<Hit>> {
    search_with_roles(conn, query, limit, tool, project, None)
}

/// How many messages, the newest first, [`search_bounded`] reads for a query
/// made only of short terms that the index does not help with. On a
/// 5.1M-message index these are about 60 MB of text, searched in 0.1-0.3 s with
/// the pages cached, against 3-5 s and, from a cold cache, 79 s for every
/// message.
pub const SHORT_TERM_SCAN_ROWS: usize = 200_000;

/// What [`search_bounded`] found, and how much of the index it read.
pub struct BoundedSearch {
    pub hits: Vec<Hit>,
    /// How many terms the query had. They are ANDed within one message.
    pub terms: usize,
    /// Set when the index did not help with any term and the search stopped
    /// after this many messages, with older ones unread and fewer hits than were
    /// asked for. Only messages that the filters by session let through
    /// count, and those of a session no longer once it has a hit.
    pub newest_only: Option<usize>,
    /// Set with `newest_only` if the same search would cover every message
    /// after [`index_message_ends`].
    pub index_would_help: bool,
}

/// Make the index that a search for a single character needs, unless it is
/// there. It is small, and what an earlier version made does not have it. This
/// reads every message once, and keeps others from writing for a small part of
/// that time. Returns whether it is there now.
pub fn index_message_ends(conn: &Connection) -> Result<bool> {
    crate::short_terms::index_ends(conn)
}

/// [`search_with_roles`] for a caller that cannot wait until every message is
/// read: for a query made only of short terms that the index does not help with,
/// at most `short_scan_rows` are, the newest first.
pub fn search_bounded(
    conn: &Connection,
    query: &str,
    limit: usize,
    tool: Option<&str>,
    project: Option<&str>,
    roles: Option<&[Role]>,
    short_scan_rows: usize,
) -> Result<BoundedSearch> {
    let filters = SearchFilters {
        tool,
        project,
        roles,
        ..Default::default()
    };
    search_filtered(conn, query, limit, filters, Some(short_scan_rows))
}

/// Search messages and return each session's best matching hit, optionally
/// restricted to the supplied message roles. The role restriction is applied
/// before the candidate cap and before sessions are grouped.
pub fn search_with_roles(
    conn: &Connection,
    query: &str,
    limit: usize,
    tool: Option<&str>,
    project: Option<&str>,
    roles: Option<&[Role]>,
) -> Result<Vec<Hit>> {
    let filters = SearchFilters {
        tool,
        project,
        roles,
        ..Default::default()
    };
    Ok(search_filtered(conn, query, limit, filters, None)?.hits)
}

/// [`search_bounded`] with any filters, or [`search_with_roles`] if `short_scan_rows` is `None`.
pub fn search_filtered(
    conn: &Connection,
    query: &str,
    limit: usize,
    filters: SearchFilters<'_>,
    short_scan_rows: Option<usize>,
) -> Result<BoundedSearch> {
    filters.prepare(conn)?;
    let terms = parse_search_terms(query);
    let found = |hits: Vec<Hit>, newest_only: Option<usize>| BoundedSearch {
        hits,
        terms: terms.len(),
        newest_only,
        index_would_help: false,
    };
    if terms.is_empty() || filters.roles.is_some_and(|roles| roles.is_empty()) {
        return Ok(found(Vec::new(), None));
    }
    let tokenizer = tokenizer_spec(conn)?;
    let trigram = is_trigram_tokenizer(&tokenizer);
    if trigram && terms.iter().all(|term| term.text.chars().count() < 3) {
        // Most of what is searched for is in some of the newest sessions.
        let newest = short_scan_rows.map_or(NEWEST_ROWS, |rows| rows.min(NEWEST_ROWS));
        let hits = search_like_terms(conn, &terms, limit, filters, Some(newest))?;
        if hits.len() >= limit {
            return Ok(found(hits, None));
        }
        let mut index_would_help = false;
        // With options the index can spell the terms in another way. And a few messages are
        // read sooner than it is asked.
        if tokenizer == DEFAULT_FTS_TOKENIZER && !filters.leave_at_most(conn, newest)? {
            let texts = || terms.iter().map(|term| term.text.as_str());
            let mut look_up = crate::short_terms::look_up(conn, texts(), COMMON_TERM)?;
            if matches!(look_up, LookUp::NeedsEnds) {
                // To read every message for the index takes as long as to search them.
                if short_scan_rows.is_none() && index_message_ends(conn)? {
                    look_up = crate::short_terms::look_up(conn, texts(), COMMON_TERM)?;
                } else {
                    index_would_help = short_scan_rows.is_some();
                }
            }
            if let LookUp::Found {
                messages,
                with_tiny,
            } = look_up
            {
                let hits = search_messages(conn, messages, with_tiny, &terms, limit, filters)?;
                return Ok(found(hits, None));
            }
        }
        let (hits, all_read) = newest_by_session(conn, &terms, limit, filters, short_scan_rows)?;
        let newest_only = short_scan_rows.filter(|_| !all_read);
        return Ok(BoundedSearch {
            index_would_help: index_would_help && newest_only.is_some(),
            ..found(hits, newest_only)
        });
    }
    let fts_terms: Vec<SearchTerm> = if trigram {
        terms
            .iter()
            .filter(|term| term.text.chars().count() >= 3)
            .cloned()
            .collect()
    } else {
        // unicode61, porter, and ascii tokenize punctuation as separators. A
        // punctuation-only phrase has no FTS tokens and must not form an empty
        // MATCH phrase. Dropping it also makes an all-punctuation query empty.
        terms
            .iter()
            .filter(|term| term.text.chars().any(char::is_alphanumeric))
            .cloned()
            .collect()
    };
    if fts_terms.is_empty() {
        return Ok(found(Vec::new(), None));
    }
    let hits = search_fts_terms(conn, &terms, &fts_terms, trigram, limit, filters)?;
    Ok(found(hits, None))
}

/// What to look for only. All of it is asked before anything is cut to the best or the newest.
#[derive(Clone, Copy, Debug, Default)]
pub struct SearchFilters<'a> {
    pub tool: Option<&'a str>,
    /// A part of the project path.
    pub project: Option<&'a str>,
    /// The swapdex account that [`SessionRow::account`] names.
    pub account: Option<&'a str>,
    /// Those of the messages.
    pub roles: Option<&'a [Role]>,
}

impl SearchFilters<'_> {
    /// Has to be done before a query with [`Self::add_by_session`] in it.
    fn prepare(&self, conn: &Connection) -> Result<()> {
        if self.account.is_some() {
            crate::account_link::add_to_queries(conn, crate::account_link::load_events())?;
        }
        Ok(())
    }

    fn by_session(&self) -> bool {
        self.tool.is_some() || self.project.is_some() || self.account.is_some()
    }

    /// Add what they ask of `f`, a row of `files`, to a condition.
    fn add_by_session(&self, sql: &mut String, args: &mut Vec<Box<dyn rusqlite::ToSql>>) {
        if let Some(tool) = self.tool {
            sql.push_str(" AND f.tool = ?");
            args.push(Box::new(tool.to_string()));
        }
        if let Some(project) = self.project {
            sql.push_str(" AND f.project LIKE ? ESCAPE '\\'");
            args.push(Box::new(format!(
                "%{}%",
                escape_like(&crate::util::nfc(project))
            )));
        }
        if let Some(account) = self.account {
            sql.push_str(" AND session_account(f.tool, f.started) = ?");
            args.push(Box::new(account.to_string()));
        }
    }

    /// Whether they are by session and let through sessions that have at most so many messages
    /// together.
    fn leave_at_most(&self, conn: &Connection, messages: usize) -> Result<bool> {
        if !self.by_session() {
            return Ok(false);
        }
        let mut sql = String::from("SELECT COALESCE(sum(f.msg_count), 0) FROM files f WHERE 1=1");
        let mut args = Vec::new();
        self.add_by_session(&mut sql, &mut args);
        let args = rusqlite::params_from_iter(args.iter().map(|arg| arg.as_ref()));
        let left: i64 = conn.query_row(&sql, args, |r| r.get(0))?;
        Ok(left <= messages as i64)
    }
}

/// How many of the best ranked messages are grouped by session.
const BEST_RANKED: usize = 4_000;

fn search_fts_terms(
    conn: &Connection,
    terms: &[SearchTerm],
    fts_terms: &[SearchTerm],
    trigram: bool,
    limit: usize,
    filters: SearchFilters<'_>,
) -> Result<Vec<Hit>> {
    let fts_query = fts_terms
        .iter()
        .map(|term| format!("\"{}\"", term.text.replace('"', "\"\"")))
        .collect::<Vec<_>>()
        .join(" ");
    let short_terms: Vec<&SearchTerm> = terms
        .iter()
        .filter(|term| trigram && term.text.chars().count() < 3)
        .collect();
    let query = RankedQuery {
        fts_query,
        short_terms,
        filters,
        most: BEST_RANKED,
    };
    let mut hits = query.search(conn, limit)?;
    crate::account_link::annotate(hits.iter_mut().map(|hit| &mut hit.row));
    Ok(hits)
}

/// Until it is dropped, `conn` reads one state of the index, whatever a sync writes meanwhile.
fn one_state(conn: &Connection) -> Result<Option<rusqlite::Transaction<'_>>> {
    let begin = conn.is_autocommit().then(|| conn.unchecked_transaction());
    Ok(begin.transpose()?)
}

/// Which messages are ranked.
enum Among<'a> {
    /// The best of all matches. The filters by session come after.
    All,
    /// Those of the sessions that the filters let through without the ones named, and how many
    /// of the best of them are looked at if not all.
    Left(&'a [&'a str], Option<usize>),
}

struct RankedQuery<'a> {
    fts_query: String,
    short_terms: Vec<&'a SearchTerm>,
    filters: SearchFilters<'a>,
    /// How many of the best ranked messages reach the grouping by session.
    most: usize,
}

impl RankedQuery<'_> {
    /// The best hit of each session.
    ///
    /// Only the best `most` matches reach grouping. That is all it takes mostly, but those of a
    /// common word can all be in sessions that the filters leave out, or in a few sessions. Then
    /// it is done again with the messages of the other sessions only, and if that is not enough
    /// either, without the cap. It is not done at once, as to list these messages takes longer
    /// than the search if they are most of the index.
    ///
    /// Without a filter by session a very common query can omit sessions whose matches rank
    /// below that cap; narrowing the terms or a filter surfaces the long tail.
    fn search(&self, conn: &Connection, limit: usize) -> Result<Vec<Hit>> {
        let _one_state = one_state(conn)?;
        if self.filters.leave_at_most(conn, NEWEST_ROWS)? {
            return self.best(conn, limit, &Among::Left(&[], None));
        }
        let mut hits = self.best(conn, limit, &Among::All)?;
        if !self.filters.by_session() || !self.is_common(conn)? {
            return Ok(hits);
        }
        for most in [Some(self.most), None] {
            if hits.len() >= limit {
                break;
            }
            // What is left ranks below what was found, so it goes after it.
            let found: Vec<&str> = hits.iter().map(|hit| hit.row.session_id.as_str()).collect();
            let more = self.best(conn, limit - hits.len(), &Among::Left(&found, most))?;
            if more.is_empty() {
                break;
            }
            hits.extend(more);
        }
        Ok(hits)
    }

    /// Whether there can be more matches than reach grouping.
    fn is_common(&self, conn: &Connection) -> Result<bool> {
        let mut nth = conn.prepare("SELECT 1 FROM msgs WHERE msgs MATCH ?1 LIMIT 1 OFFSET ?2")?;
        Ok(nth.exists(params![self.fts_query, self.most as i64])?)
    }

    fn best(&self, conn: &Connection, limit: usize, among: &Among<'_>) -> Result<Vec<Hit>> {
        let filters = self.filters;
        // snippet() and rank only work in a plain FTS5 query context, not under joins or GROUP BY,
        // so match in a subquery and attach metadata outside.
        let mut sql = String::from(
            "SELECT f.session_id, f.tool, f.path, f.project, f.title, f.started, f.msg_count,
                    f.kind, m.role, x.snip, min(x.score) AS best, (f.archived_at IS NOT NULL),
                    x.mid
             FROM (SELECT rowid AS mid, ",
        );
        // `rank` is sorted by before a condition is looked at, `bm25` after it, and what else is
        // selected is made for each match then.
        sql.push_str(match among {
            Among::All => {
                "snippet(msgs, 0, char(2), char(3), char(8230), 18) AS snip, rank AS score"
            }
            Among::Left(..) => "NULL AS snip, bm25(msgs) AS score",
        });
        sql.push_str(" FROM msgs WHERE msgs MATCH ?");
        let mut args: Vec<Box<dyn rusqlite::ToSql>> = vec![Box::new(self.fts_query.clone())];
        if let Among::Left(except, _) = among {
            sql.push_str(
                " AND +rowid IN (SELECT its.id FROM files f
                                 CROSS JOIN messages its ON its.session_id = f.session_id
                                 WHERE f.session_id NOT IN (SELECT value FROM json_each(?))",
            );
            args.push(Box::new(serde_json::to_string(except)?));
            filters.add_by_session(&mut sql, &mut args);
            sql.push(')');
        }
        if let Some(roles) = filters.roles {
            sql.push_str(
                " AND EXISTS (SELECT 1 FROM messages role_message
                              WHERE role_message.id = msgs.rowid AND role_message.role IN (",
            );
            for (index, role) in roles.iter().enumerate() {
                if index > 0 {
                    sql.push_str(", ");
                }
                sql.push('?');
                args.push(Box::new(role.label().to_string()));
            }
            sql.push_str("))");
        }
        // Short terms filter the candidates before the rank cap, like the roles:
        // after it, they searched only the 4000 best-ranked messages for the
        // longer terms, and a common longer term left almost nothing to find.
        for term in &self.short_terms {
            sql.push_str(
                " AND EXISTS (SELECT 1 FROM messages short_message
                              WHERE short_message.id = msgs.rowid
                                AND short_message.text LIKE ? ESCAPE '\\')",
            );
            args.push(Box::new(format!("%{}%", escape_like(&term.text))));
        }
        // Without a limit it would not be a query of its own, which bm25() needs.
        sql.push_str(&match among {
            Among::All => format!(" ORDER BY rank LIMIT {}", self.most),
            Among::Left(_, Some(most)) => format!(" ORDER BY score LIMIT {most}"),
            Among::Left(_, None) => " LIMIT -1".to_string(),
        });
        sql.push_str(
            ") x
             JOIN messages m ON m.id = x.mid
             JOIN files f ON f.session_id = m.session_id
             WHERE 1=1",
        );
        filters.add_by_session(&mut sql, &mut args);
        sql.push_str(&format!(
            " GROUP BY f.session_id ORDER BY best LIMIT {limit}"
        ));

        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(
            rusqlite::params_from_iter(args.iter().map(|arg| arg.as_ref())),
            |r| {
                let hit = Hit {
                    row: SessionRow {
                        last_active: None,
                        session_id: r.get(0)?,
                        tool: r.get(1)?,
                        path: r.get(2)?,
                        project: r.get(3)?,
                        title: r.get(4)?,
                        started: r.get(5)?,
                        msg_count: r.get(6)?,
                        kind: r.get(7)?,
                        preview: None,
                        summary: None,
                        tags: None,
                        archived: r.get(11)?,
                        account: None,
                    },
                    role: r.get(8)?,
                    snippet: r.get::<_, Option<String>>(9)?.unwrap_or_default(),
                };
                Ok((r.get(12)?, hit))
            },
        )?;
        let mut hits = rows.collect::<rusqlite::Result<Vec<(i64, Hit)>>>()?;
        if matches!(among, Among::Left(..)) && !hits.is_empty() {
            self.add_snippets(conn, &mut hits)?;
        }
        Ok(hits.into_iter().map(|(_, hit)| hit).collect())
    }

    /// In one go: on a large index it took 6 ms for each message with a common word to find it
    /// again, and 50 ms for all of them.
    fn add_snippets(&self, conn: &Connection, hits: &mut [(i64, Hit)]) -> Result<()> {
        let messages: Vec<i64> = hits.iter().map(|(message, _)| *message).collect();
        let mut snippets = conn.prepare(
            "SELECT rowid, snippet(msgs, 0, char(2), char(3), char(8230), 18) FROM msgs
             WHERE msgs MATCH ?1 AND +rowid IN (SELECT value FROM json_each(?2))",
        )?;
        let mut snippets = snippets
            .query_map(
                params![self.fts_query, serde_json::to_string(&messages)?],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?
            .collect::<rusqlite::Result<std::collections::HashMap<i64, String>>>()?;
        for (message, hit) in hits {
            hit.snippet = snippets.remove(message).unwrap_or_default();
        }
        Ok(())
    }
}

/// The newest hits in `messages`, which the index gave for short terms. It finds what
/// [`search_like`] finds without reading every message: the text decides, and the index says
/// where to look.
fn search_messages(
    conn: &Connection,
    mut messages: Vec<i64>,
    with_tiny: bool,
    terms: &[SearchTerm],
    limit: usize,
    filters: SearchFilters<'_>,
) -> Result<Vec<Hit>> {
    let (mut hits, oldest) = newest_hits(conn, &messages, terms, limit, filters)?;
    // A message of one or two characters matters only if it is newer than the last hit, or if
    // there are fewer than were asked for.
    let after = if with_tiny {
        i64::MAX
    } else {
        oldest.filter(|_| hits.len() >= limit).unwrap_or(0)
    };
    let mut tiny = conn
        .prepare_cached("SELECT id FROM msgs_docsize WHERE id > ?1 AND sz = x'00' ORDER BY id")?;
    let tiny = tiny
        .query_map([after], |r| r.get(0))?
        .collect::<rusqlite::Result<Vec<i64>>>()?;
    let mut has_terms = conn.prepare_cached(&has_terms_sql(terms))?;
    let before = messages.len();
    for id in tiny {
        let args = has_terms_args(id, terms);
        if has_terms.exists(rusqlite::params_from_iter(args))? {
            messages.push(id);
        }
    }
    if messages.len() > before {
        messages.sort_unstable();
        hits = newest_hits(conn, &messages, terms, limit, filters)?.0;
    }
    crate::account_link::annotate(hits.iter_mut().map(|hit| &mut hit.row));
    Ok(hits)
}

/// How many of the newest messages are read before the index is asked for short terms. And if a
/// filter by session leaves no more than this, only its messages are looked at from the start.
const NEWEST_ROWS: usize = 20_000;

/// A term in more messages than this is not looked up. Reading the messages of each session from
/// the newest one on finds enough of it as soon.
const COMMON_TERM: usize = 500_000;

/// The newest hit of each session that the filters let through, the newest first, from the
/// messages themselves. It is for what the index is of no use for: a common term is in one of the
/// newest messages of most sessions, and the messages of a few sessions are soon read.
///
/// It stops after `most` messages. Whether that was not necessary comes with the hits.
fn newest_by_session(
    conn: &Connection,
    terms: &[SearchTerm],
    limit: usize,
    filters: SearchFilters<'_>,
    most: Option<usize>,
) -> Result<(Vec<Hit>, bool)> {
    let _one_state = one_state(conn)?;
    let mut sql = String::from(
        "SELECT (SELECT max(m.id) FROM messages m WHERE m.session_id = f.session_id) AS newest,
                f.session_id
         FROM files f WHERE 1=1",
    );
    let mut args = Vec::new();
    filters.add_by_session(&mut sql, &mut args);
    sql.push_str(" GROUP BY f.session_id HAVING newest IS NOT NULL");
    // The newest message left of each session.
    let mut left = conn
        .prepare(&sql)?
        .query_map(
            rusqlite::params_from_iter(args.iter().map(|arg| arg.as_ref())),
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?
        .collect::<rusqlite::Result<std::collections::BinaryHeap<(i64, String)>>>()?;

    let roles = match filters.roles {
        Some(roles) => format!("role IN ({})", vec!["?"; roles.len()].join(", ")),
        None => "1".to_string(),
    };
    let has_terms = vec!["text LIKE ? ESCAPE '\\'"; terms.len()].join(" AND ");
    let mut messages = conn.prepare(&format!(
        "SELECT id, CASE WHEN {roles} THEN {has_terms} ELSE 0 END
         FROM messages WHERE session_id = ? AND id <= ? ORDER BY id DESC"
    ))?;
    let of_each: Vec<String> = filters
        .roles
        .unwrap_or_default()
        .iter()
        .map(|role| role.label().to_string())
        .chain(
            terms
                .iter()
                .map(|term| format!("%{}%", escape_like(&term.text))),
        )
        .collect();

    let (mut hits, mut read) = (Vec::new(), 0);
    let all_read = 'sessions: loop {
        if hits.len() >= limit {
            break true;
        }
        let Some((id, session_id)) = left.pop() else {
            break true;
        };
        let next = left.peek().map(|(id, _)| *id);
        let args = of_each.iter().map(|arg| arg as &dyn rusqlite::ToSql);
        let args: Vec<_> = args.chain([&session_id as _, &id as _]).collect();
        let mut rows = messages.query(args.as_slice())?;
        while let Some(row) = rows.next()? {
            let id: i64 = row.get(0)?;
            if next.is_some_and(|next| id < next) {
                left.push((id, session_id));
                continue 'sessions;
            }
            if most == Some(read) {
                break 'sessions false;
            }
            read += 1;
            if row.get(1)? {
                hits.extend(newest_hits(conn, &[id], terms, 1, filters)?.0);
                continue 'sessions;
            }
        }
    };
    crate::account_link::annotate(hits.iter_mut().map(|hit| &mut hit.row));
    Ok((hits, all_read))
}

fn has_terms_sql(terms: &[SearchTerm]) -> String {
    let each = " AND text LIKE ? ESCAPE '\\'".repeat(terms.len());
    format!("SELECT text FROM messages WHERE id = ?{each}")
}

fn has_terms_args(id: i64, terms: &[SearchTerm]) -> Vec<rusqlite::types::Value> {
    let patterns = terms
        .iter()
        .map(|term| format!("%{}%", escape_like(&term.text)).into());
    std::iter::once(id.into()).chain(patterns).collect()
}

/// The newest of `messages`, which are sorted by id, that has all terms in each session, up
/// to `limit` sessions, and the id of the last one.
fn newest_hits(
    conn: &Connection,
    messages: &[i64],
    terms: &[SearchTerm],
    limit: usize,
    filters: SearchFilters<'_>,
) -> Result<(Vec<Hit>, Option<i64>)> {
    newest_hits_after(conn, messages, terms, limit, filters, ONE_BY_ONE)
}

/// After this many messages without enough hits they are looked at by session. A common term
/// can be in hundreds of thousands of messages, and a filter leave a few sessions of them.
const ONE_BY_ONE: usize = 5_000;

fn newest_hits_after(
    conn: &Connection,
    messages: &[i64],
    terms: &[SearchTerm],
    limit: usize,
    filters: SearchFilters<'_>,
    one_by_one: usize,
) -> Result<(Vec<Hit>, Option<i64>)> {
    let mut of = conn.prepare_cached("SELECT session_id, role FROM messages WHERE id = ?1")?;
    let mut of = |id: i64| -> Result<Option<(String, String)>> {
        Ok(of
            .query_row([id], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?)
    };
    let mut text_of = conn.prepare_cached(&has_terms_sql(terms))?;
    let (mut wanted_sessions, mut wanted_args) = (String::new(), Vec::new());
    filters.add_by_session(&mut wanted_sessions, &mut wanted_args);
    let mut session = conn.prepare_cached(&format!(
        "SELECT f.session_id, f.tool, f.path, f.project, f.title, f.started, f.msg_count, f.kind,
                (f.archived_at IS NOT NULL)
         FROM files f WHERE f.session_id = ?{wanted_sessions} LIMIT 1"
    ))?;
    let mut hit = |id: i64, session_id: &str, role: String| -> Result<Looked> {
        let wanted = |roles: &[Role]| roles.iter().any(|wanted| wanted.label() == role);
        if !filters.roles.is_none_or(wanted) {
            return Ok(Looked::OtherMessage);
        }
        let args = rusqlite::params_from_iter(has_terms_args(id, terms));
        let text = text_of.query_row(args, |r| r.get::<_, String>(0));
        let Some(text) = text.optional()? else {
            return Ok(Looked::OtherMessage);
        };
        let wanted_args = wanted_args.iter().map(|arg| arg.as_ref());
        let args: Vec<&dyn rusqlite::ToSql> = std::iter::once(&session_id as _)
            .chain(wanted_args)
            .collect();
        let row = session.query_row(args.as_slice(), |r| {
            Ok(SessionRow {
                last_active: None,
                session_id: r.get(0)?,
                tool: r.get(1)?,
                path: r.get(2)?,
                project: r.get(3)?,
                title: r.get(4)?,
                started: r.get(5)?,
                msg_count: r.get(6)?,
                kind: r.get(7)?,
                preview: None,
                summary: None,
                tags: None,
                archived: r.get(8)?,
                account: None,
            })
        });
        let snippet = snippet_around(&text, terms);
        Ok(match row.optional()? {
            Some(row) => Looked::Hit(Box::new(Hit { row, role, snippet })),
            None => Looked::OtherSession,
        })
    };

    let mut done = std::collections::HashSet::new();
    let (mut hits, mut oldest) = (Vec::new(), None);
    let mut rest = messages;
    let mut by_session = None;
    while let Some((id, older)) = rest.split_last() {
        if hits.len() >= limit {
            return Ok((hits, oldest));
        }
        if messages.len() - rest.len() == one_by_one {
            let mut sessions = conn.prepare_cached(&format!(
                "SELECT DISTINCT f.session_id FROM files f WHERE 1=1{wanted_sessions}"
            ))?;
            let sessions = sessions
                .query_map(
                    rusqlite::params_from_iter(wanted_args.iter().map(|arg| arg.as_ref())),
                    |r| r.get::<_, String>(0),
                )?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            // Each session is a step at least.
            if sessions.len() < rest.len() {
                by_session = Some((sessions, *id));
                break;
            }
        }
        rest = older;
        let Some((session_id, role)) = of(*id)? else {
            continue;
        };
        if done.contains(&session_id) {
            continue;
        }
        match hit(*id, &session_id, role)? {
            Looked::OtherMessage => continue,
            // One that the filters leave out is not looked at again either.
            Looked::OtherSession => {}
            Looked::Hit(found) => {
                hits.push(*found);
                oldest = Some(*id);
            }
        }
        done.insert(session_id);
    }
    let Some((sessions, top)) = by_session else {
        return Ok((hits, oldest));
    };

    // The newest message left of each session, which the index of the sessions has.
    let mut older = conn.prepare_cached(NEWEST_OF_SESSION)?;
    let mut newest = std::collections::BinaryHeap::new();
    for session_id in sessions {
        if !done.contains(&session_id) {
            if let Some(id) = newest_in_session(&mut older, &session_id, rest, top)? {
                newest.push((id, session_id));
            }
        }
    }
    while hits.len() < limit {
        let Some((id, session_id)) = newest.pop() else {
            break;
        };
        let role = of(id)?.map(|(_, role)| role).unwrap_or_default();
        match hit(id, &session_id, role)? {
            Looked::Hit(found) => {
                hits.push(*found);
                oldest = Some(id);
            }
            Looked::OtherSession => {}
            Looked::OtherMessage => {
                if let Some(id) = newest_in_session(&mut older, &session_id, rest, id - 1)? {
                    newest.push((id, session_id));
                }
            }
        }
    }
    Ok((hits, oldest))
}

const NEWEST_OF_SESSION: &str =
    "SELECT id FROM messages WHERE session_id = ?1 AND id <= ?2 ORDER BY id DESC LIMIT 1";

/// The newest of `messages`, which are sorted by id, that is in a session and not after `top`.
///
/// It goes from a message of the one to the next older of the other. Those of a session are
/// mostly in a row, so that is a few steps however long it is.
fn newest_in_session(
    older: &mut rusqlite::Statement<'_>,
    session_id: &str,
    messages: &[i64],
    top: i64,
) -> Result<Option<i64>> {
    let up_to = |top: i64| &messages[..messages.partition_point(|id| *id <= top)];
    let mut left = up_to(top);
    while let Some(id) = left.last() {
        let of_session = older.query_row(params![session_id, id], |r| r.get(0));
        match of_session.optional()? {
            Some(found) if found == *id => return Ok(Some(found)),
            Some(older) => left = up_to(older),
            None => break,
        }
    }
    Ok(None)
}

/// What a message is for a search.
enum Looked {
    Hit(Box<Hit>),
    /// Not one with the terms or the role; another one of the session can be.
    OtherMessage,
    /// The filters leave its session out.
    OtherSession,
}

/// Substring search for terms below the trigram tokenizer's three-character
/// floor. All terms must match the same messages.text row.
///
/// Perf: SQLite scans messages to find matching rows, then the newest 50,000
/// matches reach session grouping. A session with no match among those newest
/// candidates can be missed. [`search`] scans the newest messages only in this
/// way, and goes on session by session. LIKE has no rank, so results are ordered
/// by recency.
pub fn search_like(
    conn: &Connection,
    query: &str,
    limit: usize,
    tool: Option<&str>,
    project: Option<&str>,
) -> Result<Vec<Hit>> {
    let terms = parse_search_terms(query);
    if terms.is_empty() {
        return Ok(Vec::new());
    }
    search_like_terms(
        conn,
        &terms,
        limit,
        SearchFilters {
            tool,
            project,
            ..Default::default()
        },
        None,
    )
}

/// `scan_rows` limits the scan to that many of the newest messages, so the
/// rows read stay fixed however rare the terms are; `None` reads them all.
fn search_like_terms(
    conn: &Connection,
    terms: &[SearchTerm],
    limit: usize,
    filters: SearchFilters<'_>,
    scan_rows: Option<usize>,
) -> Result<Vec<Hit>> {
    const SCAN_CAP: i64 = 50_000;

    let mut args: Vec<Box<dyn rusqlite::ToSql>> = Vec::new();
    let source = match scan_rows {
        Some(rows) => {
            args.push(Box::new(rows as i64));
            "(SELECT id, session_id, role, text FROM messages ORDER BY id DESC LIMIT ?)"
        }
        None => "messages",
    };
    let mut sql = format!(
        "SELECT f.session_id, f.tool, f.path, f.project, f.title, f.started, f.msg_count, f.kind,
                x.role, x.text, (f.archived_at IS NOT NULL)
         FROM (SELECT m.session_id AS sid, m.role AS role, m.text AS text, m.id AS mid
               FROM {source} m WHERE 1=1"
    );
    if let Some(roles) = filters.roles {
        sql.push_str(" AND m.role IN (");
        for (index, role) in roles.iter().enumerate() {
            if index > 0 {
                sql.push_str(", ");
            }
            sql.push('?');
            args.push(Box::new(role.label().to_string()));
        }
        sql.push(')');
    }
    for term in terms {
        sql.push_str(" AND m.text LIKE ? ESCAPE '\\'");
        args.push(Box::new(format!("%{}%", escape_like(&term.text))));
    }
    sql.push_str(" ORDER BY m.id DESC LIMIT ?)");
    args.push(Box::new(SCAN_CAP));
    sql.push_str(
        " x JOIN files f ON f.session_id = x.sid
         WHERE 1=1",
    );
    filters.add_by_session(&mut sql, &mut args);
    sql.push_str(&format!(
        " GROUP BY f.session_id ORDER BY max(x.mid) DESC LIMIT {limit}"
    ));

    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(
        rusqlite::params_from_iter(args.iter().map(|arg| arg.as_ref())),
        |r| {
            let text: String = r.get(9)?;
            Ok(Hit {
                row: SessionRow {
                    last_active: None,
                    session_id: r.get(0)?,
                    tool: r.get(1)?,
                    path: r.get(2)?,
                    project: r.get(3)?,
                    title: r.get(4)?,
                    started: r.get(5)?,
                    msg_count: r.get(6)?,
                    kind: r.get(7)?,
                    preview: None,
                    summary: None,
                    tags: None,
                    archived: r.get(10)?,
                    account: None,
                },
                role: r.get(8)?,
                snippet: snippet_around(&text, terms),
            })
        },
    )?;
    let mut out = rows.collect::<rusqlite::Result<Vec<_>>>()?;
    crate::account_link::annotate(out.iter_mut().map(|hit| &mut hit.row));
    Ok(out)
}

/// Build a short raw-text window around the first LIKE term, highlighting every
/// term occurrence in that window. Matching folds case, while a character map
/// keeps highlights aligned to the unmodified transcript.
fn snippet_around(text: &str, terms: &[SearchTerm]) -> String {
    const WINDOW: usize = 36;
    let chars: Vec<char> = text.chars().collect();
    let mut folded = Vec::new();
    let mut source = Vec::new();
    for (index, ch) in chars.iter().copied().enumerate() {
        for lower in ch.to_lowercase() {
            folded.push(lower);
            source.push((index, index + 1));
        }
    }

    let mut matches = Vec::new();
    for term in terms {
        let needle: Vec<char> = term.text.chars().flat_map(char::to_lowercase).collect();
        if needle.is_empty() || needle.len() > folded.len() {
            continue;
        }
        for start in 0..=folded.len() - needle.len() {
            let end = start + needle.len();
            if folded[start..end] == needle[..] {
                matches.push((source[start].0, source[end - 1].1));
            }
        }
    }

    let Some(&(anchor_start, anchor_end)) = matches.iter().min_by_key(|range| range.0) else {
        return chars
            .iter()
            .take(WINDOW * 2)
            .collect::<String>()
            .replace('\n', " ");
    };
    let lo = anchor_start.saturating_sub(WINDOW);
    let hi = (anchor_end + WINDOW).min(chars.len());
    matches.retain(|(start, end)| *start >= lo && *end <= hi);
    matches.sort_unstable();

    let mut ranges: Vec<(usize, usize)> = Vec::new();
    for (start, end) in matches {
        if let Some(previous) = ranges.last_mut() {
            if start < previous.1 {
                previous.1 = previous.1.max(end);
                continue;
            }
        }
        ranges.push((start, end));
    }

    let mut out = String::new();
    if lo > 0 {
        out.push('\u{2026}');
    }
    let mut cursor = lo;
    for (start, end) in ranges {
        out.extend(&chars[cursor..start]);
        out.push('\u{2}');
        out.extend(&chars[start..end]);
        out.push('\u{3}');
        cursor = end;
    }
    out.extend(&chars[cursor..hi]);
    if hi < chars.len() {
        out.push('\u{2026}');
    }
    out.replace('\n', " ")
}

/// A path as the path lookups compare it. On Windows `\` cannot be part of a
/// name and tools record `C:\x\y` and `C:/x/y` alike, so it reads as `/`;
/// elsewhere it is an ordinary character in a name.
fn path_query(query: &str) -> String {
    let q = crate::util::nfc(query.trim());
    let q = if cfg!(windows) {
        q.replace('\\', "/")
    } else {
        q
    };
    q.trim_start_matches("./").to_owned()
}

/// A stored path column, read the way [`path_query`] reads a query.
fn path_col(col: &str) -> String {
    if cfg!(windows) {
        format!("replace({col}, char(92), '/')")
    } else {
        col.to_owned()
    }
}

/// Escape LIKE metacharacters ('\' first) so an id/path fragment like "%" or
/// "_" can't turn a prefix match into a wildcard that resolves every session.
fn escape_like(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

/// The SELECT column list every id-resolution query shares, in the order
/// [`map_resolve_row`] reads.
const RESOLVE_COLS: &str = "session_id, tool, path, project, title, started, msg_count, kind";

/// Map a resolve-query row to a [`SessionRow`]. Callers must SELECT
/// [`RESOLVE_COLS`] followed by `{SUMMARY_SQL}, {TAGS_SQL}, (archived_at IS NOT NULL)`.
fn map_resolve_row(r: &rusqlite::Row) -> rusqlite::Result<SessionRow> {
    Ok(SessionRow {
        last_active: None,
        session_id: r.get(0)?,
        tool: r.get(1)?,
        path: r.get(2)?,
        project: r.get(3)?,
        title: r.get(4)?,
        started: r.get(5)?,
        msg_count: r.get(6)?,
        kind: r.get(7)?,
        preview: None,
        summary: r.get(8)?,
        tags: r.get(9)?,
        archived: r.get(10)?,
        account: None,
    })
}

/// Resolve a (possibly abbreviated) session id to its file row(s). Matches on
/// the sessionwiki short id (prefix) AND on the tool's own native id (the codex
/// rollout / claude transcript UUID, full or prefix), so a harness "tower" row -
/// which knows only the native id - can be reopened directly. Short-id behavior
/// is unchanged: the native scan only runs for native-shaped queries, and never
/// displaces an existing short-id match on a plain-hex prefix (see
/// [`looks_like_native_prefix`]).
pub fn resolve(conn: &Connection, id_prefix: &str) -> Result<Vec<SessionRow>> {
    let mut out = resolve_by_short_id(conn, id_prefix)?;

    // Native-id join. A plain-hex prefix stays short-id-only when it already
    // matched something (no new ambiguity); a dashed prefix is unambiguously a
    // UUID (short ids have no dashes) so it always broadens to the native scan.
    let native_ok =
        looks_like_native_prefix(id_prefix) && (out.is_empty() || id_prefix.contains('-'));
    if native_ok {
        for row in resolve_by_native_id(conn, id_prefix)? {
            if out.len() >= 10 {
                break;
            }
            if out.iter().all(|r| r.session_id != row.session_id) {
                out.push(row);
            }
        }
    }
    Ok(out)
}

/// Prefix match on the sessionwiki short id (the historical `resolve`).
fn resolve_by_short_id(conn: &Connection, id_prefix: &str) -> Result<Vec<SessionRow>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {RESOLVE_COLS}, {SUMMARY_SQL}, {TAGS_SQL}, (archived_at IS NOT NULL)
         FROM files f WHERE session_id LIKE ?1 ESCAPE '\\' LIMIT 10",
    ))?;
    let pattern = format!("{}%", escape_like(id_prefix));
    let rows = stmt.query_map(params![pattern], map_resolve_row)?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

/// Match rows whose native id (derived from the filename) starts with `prefix`.
/// The native id is a substring of the stored path, so a coarse `path LIKE
/// '%prefix%'` yields a bounded superset which we then confirm per row - a
/// planted path fragment can never satisfy the exact `native_id_of` check.
fn resolve_by_native_id(conn: &Connection, prefix: &str) -> Result<Vec<SessionRow>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {RESOLVE_COLS}, {SUMMARY_SQL}, {TAGS_SQL}, (archived_at IS NOT NULL)
         FROM files f WHERE path LIKE ?1 ESCAPE '\\' LIMIT 500",
    ))?;
    let pattern = format!("%{}%", escape_like(prefix));
    let want = prefix.to_ascii_lowercase();
    let rows = stmt.query_map(params![pattern], map_resolve_row)?;
    let mut out = Vec::new();
    for row in rows {
        let row = row?;
        if native_id_of(&row.path).is_some_and(|n| n.starts_with(&want)) {
            out.push(row);
            if out.len() >= 10 {
                break;
            }
        }
    }
    Ok(out)
}

/// Locate a session file directly on disk by its NATIVE id (codex rollout UUID
/// or claude transcript UUID), full or prefix, WITHOUT the index. This is the
/// live-session path: a session started moments ago may not be indexed yet, but
/// its file already exists under the tool's store root, so `session_window` /
/// `show` can still open it in one call. Scans only the codex and claude roots -
/// the two tools whose native id a harness tower knows - and returns the first
/// (tool, path) whose filename-derived native id matches. None if nothing on
/// disk matches (or the query is not native-shaped).
pub fn locate_by_native_id(prefix: &str) -> Option<(String, PathBuf)> {
    if !looks_like_native_prefix(prefix) {
        return None;
    }
    let want = prefix.to_ascii_lowercase();
    for name in ["claude-code", "codex"] {
        let Some(adapter) = adapters::by_name(name) else {
            continue;
        };
        let Some(root) = adapter.root() else { continue };
        if !root.exists() {
            continue;
        }
        let hit = walkdir::WalkDir::new(&root)
            .into_iter()
            .filter_map(std::result::Result::ok)
            .find(|e| {
                e.file_type().is_file()
                    && e.path().extension().is_some_and(|x| x == "jsonl")
                    && native_id_of(&e.path().to_string_lossy())
                        .is_some_and(|n| n.starts_with(&want))
            });
        if let Some(e) = hit {
            return Some((name.to_string(), e.into_path()));
        }
    }
    None
}

/// A minimal, un-indexed [`SessionRow`] for a live session located on disk by
/// [`locate_by_native_id`]. The real path and tool drive a direct parse (via
/// `load_session`); the metadata fields are placeholders the window/show render
/// path does not consult (it reads the parsed transcript). The `session_id`
/// matches the id the adapter would assign, so a later sync reconciles cleanly.
pub fn live_row(tool: String, path: PathBuf) -> SessionRow {
    let path = path.to_string_lossy().into_owned();
    SessionRow {
        last_active: None,
        session_id: crate::util::short_id(&path),
        tool,
        path,
        project: String::new(),
        title: String::new(),
        started: None,
        msg_count: 0,
        kind: "main".into(),
        preview: None,
        summary: None,
        tags: None,
        archived: false,
        account: None,
    }
}

/// Store (or replace) the cached synopsis for a session. The synopsis comes from
/// the user's own LLM over the raw transcript, so it can echo a secret - redact
/// before it lands in this durable table.
pub fn set_summary(conn: &Connection, session_id: &str, summary: &str) -> Result<()> {
    conn.execute(
        "INSERT OR REPLACE INTO summaries(session_id, summary, created)
         VALUES (?1, ?2, datetime('now'))",
        params![session_id, crate::redact::redact(summary).as_ref()],
    )?;
    Ok(())
}

/// Most recent main sessions that have no cached summary yet.
pub fn unsummarized(
    conn: &Connection,
    limit: usize,
    tool: Option<&str>,
) -> Result<Vec<SessionRow>> {
    let mut sql = format!(
        "SELECT session_id, tool, path, project, title, started, msg_count, kind, {PREVIEW_SQL}, {SUMMARY_SQL}, {TAGS_SQL}, (archived_at IS NOT NULL)
         FROM files f
         WHERE kind = 'main' AND NOT EXISTS
               (SELECT 1 FROM summaries s WHERE s.session_id = f.session_id)",
    );
    let mut args: Vec<String> = Vec::new();
    if let Some(t) = tool {
        sql.push_str(" AND tool = ?");
        args.push(t.to_string());
    }
    sql.push_str(&format!(" ORDER BY started DESC LIMIT {limit}"));
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(rusqlite::params_from_iter(args), |r| {
        Ok(SessionRow {
            last_active: None,
            session_id: r.get(0)?,
            tool: r.get(1)?,
            path: r.get(2)?,
            project: r.get(3)?,
            title: r.get(4)?,
            started: r.get(5)?,
            msg_count: r.get(6)?,
            kind: r.get(7)?,
            preview: r.get(8)?,
            summary: r.get(9)?,
            tags: r.get(10)?,
            archived: r.get(11)?,
            account: None,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

// --- curation (the editable wiki layer) ---

/// One canonical form per tag: trimmed, lowercased, NFC-normalized - the same
/// normalization every other indexed string gets, so a tag typed in decomposed
/// form (macOS IME, some CJK inputs) matches on add, filter, and remove alike.
fn norm_tag(tag: &str) -> String {
    crate::util::nfc(&tag.trim().to_lowercase())
}

pub fn add_tag(conn: &Connection, session_id: &str, tag: &str) -> Result<()> {
    // Tags are joined with ',' at read time and the JSON/web contract splits on
    // it, so a comma inside a tag would corrupt the array into two elements.
    // Reject it (and the empty tag) at the input boundary.
    let tag = norm_tag(tag);
    if tag.is_empty() || tag.contains(',') {
        anyhow::bail!("a tag must be non-empty and contain no commas");
    }
    conn.execute(
        "INSERT OR IGNORE INTO tags(session_id, tag) VALUES (?1, ?2)",
        params![session_id, tag],
    )?;
    Ok(())
}

pub fn remove_tag(conn: &Connection, session_id: &str, tag: &str) -> Result<usize> {
    Ok(conn.execute(
        "DELETE FROM tags WHERE session_id = ?1 AND tag = ?2",
        params![session_id, norm_tag(tag)],
    )?)
}

pub fn set_note(conn: &Connection, session_id: &str, note: &str) -> Result<()> {
    conn.execute(
        "INSERT OR REPLACE INTO notes(session_id, note, updated)
         VALUES (?1, ?2, datetime('now'))",
        params![session_id, note],
    )?;
    Ok(())
}

pub fn note_for(conn: &Connection, session_id: &str) -> Result<Option<String>> {
    Ok(conn
        .query_row(
            "SELECT note FROM notes WHERE session_id = ?1",
            params![session_id],
            |r| r.get(0),
        )
        .ok())
}

/// All tags in use, with how many sessions carry each.
pub fn tag_counts(conn: &Connection) -> Result<Vec<(String, i64)>> {
    let mut stmt =
        conn.prepare("SELECT tag, count(*) FROM tags GROUP BY tag ORDER BY count(*) DESC, tag")?;
    let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

// --- provenance: sessions <-> the code they produced ---

/// Files a session edited or created, in the order it first touched them.
pub fn files_for(conn: &Connection, session_id: &str) -> Result<Vec<String>> {
    let mut stmt = conn.prepare("SELECT path FROM touched WHERE session_id = ?1 ORDER BY rowid")?;
    let rows = stmt.query_map(params![session_id], |r| r.get(0))?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

/// One recorded edit to a file - the evidence layer behind `touched`. `matched_path`
/// is the absolute stored path the query resolved to.
#[derive(Debug, Serialize)]
pub struct FileEdit {
    pub session_id: String,
    pub kind: String,
    pub ts: Option<String>,
    pub snippet: String,
    pub matched_path: String,
}

/// The concrete edits made to a file, newest first - the evidence for "why does
/// this file look like this". Resolves a relative path against the absolute one
/// on disk by suffix, the same match `sessions_for_file` uses, so
/// `edits_for("src/auth.rs")` finds `/home/me/proj/src/auth.rs`.
/// A `usize` limit clamped to a positive `i64` for SQLite: a value past i64::MAX
/// wraps negative, which SQLite reads as "unlimited" - defeating the memory bound.
fn sql_limit(n: usize) -> i64 {
    i64::try_from(n).unwrap_or(i64::MAX)
}

pub fn edits_for(conn: &Connection, query: &str, limit: usize) -> Result<Vec<FileEdit>> {
    let q = path_query(query);
    // Escape LIKE metacharacters so a caller-supplied `%`/`_` matches literally.
    let esc = q
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_");
    let suffix = format!("%/{esc}");
    let p = path_col("path");
    let mut stmt = conn.prepare(&format!(
        "SELECT session_id, kind, ts, snippet, path
         FROM edits
         WHERE {p} = ?1 OR {p} LIKE ?2 ESCAPE '\\'
            OR (length(?1) > length(path)
                AND substr(?1, -length(path)) = {p}
                AND substr(?1, -length(path)-1, 1) = '/')
         ORDER BY ts DESC, rowid DESC LIMIT ?3"
    ))?;
    let rows = stmt.query_map(params![q, suffix, sql_limit(limit)], |r| {
        Ok(FileEdit {
            session_id: r.get(0)?,
            kind: r.get(1)?,
            ts: r.get(2)?,
            snippet: r.get(3)?,
            matched_path: r.get(4)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

/// A single session's edits to a file, newest first - scoped by session so no
/// session's edits can be starved by another's under a shared cap. Uses the SAME
/// suffix path match as `sessions_for_file`, so a session that edited the file
/// under more than one spelling (abs + relative) contributes ALL its edits, not
/// just the one spelling `sessions_for_file`'s GROUP BY happened to pick.
pub fn edits_for_session(
    conn: &Connection,
    session_id: &str,
    query: &str,
    limit: usize,
) -> Result<Vec<FileEdit>> {
    let q = path_query(query);
    let esc = q
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_");
    let suffix = format!("%/{esc}");
    let rooted = Path::new(&q).has_root();
    let (ep, fp) = (path_col("e.path"), path_col("f.project"));
    let mut stmt = conn.prepare(&format!(
        "SELECT e.session_id, e.kind, e.ts, e.snippet, e.path
         FROM edits e LEFT JOIN files f ON f.session_id = e.session_id
         WHERE e.session_id = ?1
           AND ({ep} = ?2 COLLATE NOCASE OR {ep} LIKE ?3 ESCAPE '\\'
                OR (length(?2) > length(e.path)
                    AND substr(?2, -length(e.path)) = {ep} COLLATE NOCASE
                    AND substr(?2, -length(e.path)-1, 1) = '/'
                    AND (NOT ?5
                         OR rtrim({fp}, '/') || '/' || {ep} = ?2 COLLATE NOCASE)))
         ORDER BY e.ts DESC, e.rowid DESC LIMIT ?4"
    ))?;
    let rows = stmt.query_map(
        params![session_id, q, suffix, sql_limit(limit), rooted],
        |r| {
            Ok(FileEdit {
                session_id: r.get(0)?,
                kind: r.get(1)?,
                ts: r.get(2)?,
                snippet: r.get(3)?,
                matched_path: r.get(4)?,
            })
        },
    )?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

/// One session's slice of a file's history: its metadata plus the edits it made
/// to this file.
#[derive(Serialize)]
pub struct SessionEvidence {
    pub session: SessionRow,
    pub edits: Vec<FileEdit>,
}

/// A file's full evidence chain - the sessions that edited it, newest first,
/// each carrying its own edits. What the file-history page renders.
#[derive(Serialize)]
pub struct FileHistory {
    pub path: String,
    pub sessions: Vec<SessionEvidence>,
}

/// Assemble a file's evidence chain: the sessions that touched it (with metadata,
/// newest first) joined to each session's recorded edits. Sessions that touched
/// the file but carry no structured edits (other adapters, archived sessions)
/// appear with an empty `edits` list - the touch is still evidence.
pub fn evidence_for(conn: &Connection, path: &str, limit: usize) -> Result<FileHistory> {
    let sessions = sessions_for_file(conn, path, limit)?;
    // Fetch edits PER session (scoped by session, matched by the SAME query path
    // so every spelling counts), so one session's edits are never starved by
    // another's - and `limit == 0` does no edit query.
    const PER_SESSION_EDIT_CAP: usize = 500;
    let sessions = sessions
        .into_iter()
        .map(|(session, _matched)| {
            let edits = edits_for_session(conn, &session.session_id, path, PER_SESSION_EDIT_CAP)?;
            Ok(SessionEvidence { session, edits })
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(FileHistory {
        path: path.to_string(),
        sessions,
    })
}

/// The file name to retry with when a full path traces to nothing.
///
/// Folders get renamed. A session recorded `~/Project/lunch/diag.py`; the folder
/// is `~/Project/slack` now, so tracing by the path the file has TODAY matched
/// nothing and reported that no session had touched it - about a file whose
/// whole history was in the index under its old directory.
///
/// The name is the part that survives a move. `None` when there is nothing to
/// fall back to: a bare name would just repeat the same miss, and a trailing
/// slash names a directory rather than a file.
pub fn basename_fallback(query: &str) -> Option<String> {
    let q = query.trim();
    if q.is_empty() || q.ends_with('/') {
        return None;
    }
    let (head, name) = q.rsplit_once('/')?;
    (!head.is_empty() && !name.is_empty()).then(|| name.to_string())
}

/// A touched path as a full path. A relative one is relative to the folder the
/// session ran in, and the file chips query the file's history with it: as a
/// bare `README.md` it matched every project's README. A file recorded both
/// ways is listed once.
pub fn full_touched_paths(project: &str, touched: &[String]) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    touched
        .iter()
        .map(|p| {
            let path = std::path::Path::new(p);
            if project.is_empty() || path.is_absolute() {
                p.clone()
            } else {
                // Joined as recorded: the index compares this exact spelling.
                std::path::Path::new(project)
                    .join(p)
                    .to_string_lossy()
                    .into_owned()
            }
        })
        .filter(|p| seen.insert(p.clone()))
        .collect()
}

/// `trace`'s fallback when no session recorded the path: sessions that touched
/// a file of the same name at a path that is gone - where the file was before
/// its folder moved. A same-named file that still exists is another file.
pub fn sessions_for_moved_file(
    conn: &Connection,
    query: &str,
    limit: usize,
) -> Result<Vec<(SessionRow, String)>> {
    let Some(name) = basename_fallback(query) else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    // A hit carries one of the session's matching paths; another may be the gone one.
    for (row, _) in sessions_for_file(conn, &name, usize::MAX)? {
        let gone = touched_paths_matching(conn, &row.session_id, &name)?
            .into_iter()
            .find(|p| !std::path::Path::new(&row.project).join(p).exists());
        if let Some(gone) = gone {
            out.push((row, gone));
            if out.len() == limit {
                break;
            }
        }
    }
    Ok(out)
}

/// Sessions that touched a file, newest first - the reverse provenance link.
/// Matches either the exact stored path or any stored path ending in the
/// query, so a relative `src/auth.rs` finds `/home/me/proj/src/auth.rs`. The
/// matched stored path is returned alongside each session.
pub fn sessions_for_file(
    conn: &Connection,
    query: &str,
    limit: usize,
) -> Result<Vec<(SessionRow, String)>> {
    let q = path_query(query);
    // Escape LIKE metacharacters: the query is a caller-supplied path (the MCP
    // trace_file arg included), so a bare `%` must match a literal `%`, not act
    // as a wildcard that enumerates the whole index.
    let esc = q
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_");
    let suffix = format!("%/{esc}");
    let rooted = Path::new(&q).has_root();
    let (tp, fp) = (path_col("t.path"), path_col("f.project"));
    // Paths compare ignoring case, as LIKE already does: on a case-insensitive
    // filesystem a tool records a path in whatever case it was typed.
    let mut stmt = conn.prepare(&format!(
        "SELECT f.session_id, f.tool, f.path, f.project, f.title, f.started, f.msg_count, f.kind,
                {SUMMARY_SQL}, {TAGS_SQL}, t.path, (f.archived_at IS NOT NULL)
         FROM touched t JOIN files f ON f.session_id = t.session_id
         WHERE {tp} = ?1 COLLATE NOCASE OR {tp} LIKE ?2 ESCAPE '\\'
            OR (length(?1) > length(t.path)
                AND substr(?1, -length(t.path)) = {tp} COLLATE NOCASE
                AND substr(?1, -length(t.path)-1, 1) = '/'
                AND (NOT ?4
                     OR rtrim({fp}, '/') || '/' || {tp} = ?1 COLLATE NOCASE))
         GROUP BY f.session_id
         ORDER BY f.started DESC, f.session_id LIMIT ?3"
    ))?;
    let rows = stmt.query_map(params![q, suffix, sql_limit(limit), rooted], |r| {
        Ok((
            SessionRow {
                last_active: None,
                session_id: r.get(0)?,
                tool: r.get(1)?,
                path: r.get(2)?,
                project: r.get(3)?,
                title: r.get(4)?,
                started: r.get(5)?,
                msg_count: r.get(6)?,
                kind: r.get(7)?,
                preview: None,
                summary: r.get(8)?,
                tags: r.get(9)?,
                archived: r.get(11)?,
                account: None,
            },
            r.get::<_, String>(10)?,
        ))
    })?;
    let mut out = rows.collect::<rusqlite::Result<Vec<_>>>()?;
    crate::account_link::annotate(out.iter_mut().map(|(r, _)| r));
    Ok(out)
}

/// Like `sessions_for_file` but returns the start/end epoch window and project
/// that blame's commit->session attribution needs. Matches both an exact stored
/// path and any stored path ending in the query suffix, so a repo-relative query
/// (e.g. `src/auth.rs`) catches Claude Code's absolute touched paths and Codex's
/// relative ones alike (NFC-normalized).
pub fn sessions_touching(
    conn: &Connection,
    query: &str,
) -> Result<Vec<crate::blame::TouchingSession>> {
    let q = path_query(query);
    let suffix = format!("%/{}", escape_like(&q));
    let tp = path_col("t.path");
    let mut stmt = conn.prepare(&format!(
        "SELECT f.session_id, f.tool, f.title, f.project, f.started, f.ended, (f.archived_at IS NOT NULL)
         FROM touched t JOIN files f ON f.session_id = t.session_id
         WHERE {tp} = ?1 OR {tp} LIKE ?2 ESCAPE '\\'
            OR (length(?1) > length(t.path)
                AND substr(?1, -length(t.path)) = {tp}
                AND substr(?1, -length(t.path)-1, 1) = '/')
         GROUP BY f.session_id"
    ))?;
    let rows = stmt.query_map(params![q, suffix], |r| {
        let started: Option<String> = r.get(4)?;
        let ended: Option<String> = r.get(5)?;
        Ok(crate::blame::TouchingSession {
            session_id: r.get(0)?,
            tool: r.get(1)?,
            title: r.get(2)?,
            project: r.get(3)?,
            started: started.as_deref().and_then(to_epoch),
            ended: ended.as_deref().and_then(to_epoch),
            archived: r.get(6)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

/// The paths one session touched that `sessions_touching` matched `query` by.
pub fn touched_paths_matching(
    conn: &Connection,
    session_id: &str,
    query: &str,
) -> Result<Vec<String>> {
    let q = path_query(query);
    let suffix = format!("%/{}", escape_like(&q));
    let p = path_col("path");
    let mut stmt = conn.prepare(&format!(
        "SELECT path FROM touched
         WHERE session_id = ?1
           AND ({p} = ?2 OR {p} LIKE ?3 ESCAPE '\\'
                OR (length(?2) > length(path)
                    AND substr(?2, -length(path)) = {p}
                    AND substr(?2, -length(path)-1, 1) = '/'))"
    ))?;
    let rows = stmt.query_map(params![session_id, q, suffix], |r| r.get(0))?;
    Ok(rows.collect::<rusqlite::Result<Vec<String>>>()?)
}

/// Parse a stored timestamp (RFC3339) to epoch seconds; None if unparseable.
fn to_epoch(s: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(s)
        .ok()
        .map(|d| d.timestamp())
}

// --- archive: serving and forgetting sessions whose originals are gone ---

/// The display name for a tool this binary's adapter registry does not know.
///
/// A program that embeds this crate can register its own adapters, so rows in
/// the index may name a tool the standalone binary has never heard of. Those
/// rows used to print as "unknown". `Session.tool` is `&'static str`, so the
/// row's own string has to outlive the call: intern it once and leak it. The
/// set of tool names is small and fixed by the tools a user actually runs, so
/// the leak is bounded by that, not by the number of sessions.
fn interned_tool(name: &str) -> &'static str {
    use std::collections::HashSet;
    use std::sync::{Mutex, OnceLock};
    static NAMES: OnceLock<Mutex<HashSet<&'static str>>> = OnceLock::new();
    let mut names = NAMES
        .get_or_init(|| Mutex::new(HashSet::new()))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(existing) = names.get(name) {
        return existing;
    }
    let leaked: &'static str = Box::leak(name.to_owned().into_boxed_str());
    names.insert(leaked);
    leaked
}

/// Reconstruct an archived or external-adapter session from its indexed copy.
/// Per-message timestamps are omitted; full tool output is present only when
/// the index's retention mode was `full` when that session was indexed.
pub fn session_from_index(conn: &Connection, row: &SessionRow) -> Result<crate::model::Session> {
    use crate::model::{Message, Role, ToolEvent, ToolSummary};
    let mut stmt = conn
        .prepare("SELECT role, text, full_text FROM messages WHERE session_id = ?1 ORDER BY id")?;
    let messages: Vec<Message> = stmt
        .query_map(params![row.session_id], |r| {
            let role: String = r.get(0)?;
            let text: String = r.get(1)?;
            let full_text: Option<String> = r.get(2)?;
            let role = match role.as_str() {
                "user" => Role::User,
                "assistant" => Role::Assistant,
                _ => Role::Tool,
            };
            let tool = full_text.and_then(|output| {
                (role == Role::Tool && crate::tool_summary::is_compact_summary_line(&text))
                    .then_some(ToolEvent::Summary(ToolSummary {
                        name: "tool".into(),
                        args: serde_json::Value::Null,
                        output: Some(output),
                        is_error: None,
                        lines: None,
                    }))
            });
            Ok(Message {
                role,
                text,
                ts: None,
                tool,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    drop(stmt);

    let tool = adapters::by_name(&row.tool)
        .map(|a| a.name())
        .unwrap_or_else(|| interned_tool(&row.tool));
    let started = row
        .started
        .as_deref()
        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
        .map(|t| t.with_timezone(&chrono::Utc));
    Ok(crate::model::Session {
        id: row.session_id.clone(),
        tool,
        // A shared-store key carries a U+001F separator in the stored path;
        // render it human-readable (`<db>#<id>`) so it never leaks into show /
        // brief / web. Real file paths never contain U+001F, so this is a no-op
        // for every other adapter.
        path: std::path::PathBuf::from(row.path.replace('\u{1f}', "#")),
        project: row.project.clone(),
        started,
        ended: started,
        title: row.title.clone(),
        subagent: row.kind == "sub",
        messages,
        touched: files_for(conn, &row.session_id)?,
        edits: Vec::new(),
    })
}

/// Permanently remove a session from the index AND the archive - the only way
/// to undo archiving for a session the user genuinely wants gone. Curation for
/// it (tags/notes/summary) goes too, since the session no longer exists here.
/// All-or-nothing: a crash mid-forget must not leave the FTS index out of sync
/// with `messages`, nor an `archive` row that would resurrect it on rebuild.
pub fn forget(conn: &mut Connection, session_id: &str) -> Result<()> {
    let tx = conn.transaction()?;
    delete_session_msgs(&tx, session_id)?;
    for table in [
        "files",
        "touched",
        "edits",
        "archive",
        "summaries",
        "tags",
        "notes",
    ] {
        tx.execute(
            &format!("DELETE FROM {table} WHERE session_id = ?1"),
            params![session_id],
        )?;
    }
    tx.commit()?;
    Ok(())
}

// --- related sessions (backlinks) ---

/// Sessions related to `session_id`. A session is most usefully "related" to
/// the others about the same codebase, so same-project sessions are the spine;
/// sessions sharing a user tag are layered on as explicit links. Both are
/// indexed lookups, so this is instant even over a large store - the earlier
/// full-text-on-title approach was both slow and noisy (generic title words
/// like "session" matched everything).
pub fn related(conn: &Connection, session_id: &str, limit: usize) -> Result<Vec<SessionRow>> {
    let Some(target) = resolve(conn, session_id)?.into_iter().next() else {
        return Ok(vec![]);
    };
    let target_tags: Vec<String> = target
        .tags
        .as_deref()
        .map(|t| t.split(',').map(String::from).collect())
        .unwrap_or_default();

    let mut out: Vec<SessionRow> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    seen.insert(target.session_id.clone());

    // 1. same project (exact), most recent first - the same-context spine.
    if !target.project.is_empty() {
        let sql = format!(
            "SELECT session_id, tool, path, project, title, started, msg_count, kind,
                    {PREVIEW_SQL}, {SUMMARY_SQL}, {TAGS_SQL}, (archived_at IS NOT NULL)
             FROM files f
             WHERE kind = 'main' AND project = ?1 AND session_id != ?2
             ORDER BY started DESC LIMIT ?3"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(
            params![target.project, target.session_id, limit as i64 + 1],
            map_row,
        )?;
        for row in rows {
            let row = row?;
            if seen.insert(row.session_id.clone()) {
                out.push(row);
            }
        }
    }

    // 2. sessions that edited a file this one also edited - the strongest
    //    signal that two sessions are about the same work, and one no other
    //    session viewer has, since it comes from the provenance link.
    if out.len() < limit {
        // Compare files, not spellings: a relative path is read against its
        // session's folder (`src/auth.rs` from `/proj/api` is the full path
        // another tool recorded; from `/proj/web` it is another file), and
        // case is ignored as `trace` ignores it. Only a Unix folder is joined:
        // a Windows path (`C:\repo\src\a.rs`) is compared as recorded.
        let full = "CASE WHEN s.project LIKE '/%' AND t.path NOT LIKE '/%'
                         THEN rtrim(s.project, '/') || '/' || t.path ELSE t.path END";
        let sql = format!(
            "SELECT DISTINCT f.session_id, f.tool, f.path, f.project, f.title, f.started,
                    f.msg_count, f.kind, {PREVIEW_SQL}, {SUMMARY_SQL}, {TAGS_SQL}, (f.archived_at IS NOT NULL)
             FROM touched t
             JOIN files s ON s.session_id = t.session_id
             JOIN files f ON f.session_id = t.session_id
             WHERE t.session_id != ?1 AND f.kind = 'main'
               AND ({full}) COLLATE NOCASE IN (
                   SELECT {full} FROM touched t JOIN files s ON s.session_id = t.session_id
                   WHERE t.session_id = ?1)
             ORDER BY f.started DESC LIMIT 50"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params![target.session_id], map_row)?;
        for row in rows {
            let row = row?;
            if seen.insert(row.session_id.clone()) {
                out.push(row);
                if out.len() >= limit {
                    break;
                }
            }
        }
    }

    // 3. sessions that share a tag with the target (explicit wiki links).
    if out.len() < limit && !target_tags.is_empty() {
        let placeholders = target_tags
            .iter()
            .map(|_| "?")
            .collect::<Vec<_>>()
            .join(",");
        let sql = format!(
            "SELECT DISTINCT f.session_id, f.tool, f.path, f.project, f.title, f.started,
                    f.msg_count, f.kind, {PREVIEW_SQL}, {SUMMARY_SQL}, {TAGS_SQL}, (f.archived_at IS NOT NULL)
             FROM files f JOIN tags t ON t.session_id = f.session_id
             WHERE f.kind = 'main' AND t.tag IN ({placeholders})
             ORDER BY f.started DESC LIMIT 50"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(&target_tags), map_row)?;
        for row in rows {
            let row = row?;
            if seen.insert(row.session_id.clone()) {
                out.push(row);
                if out.len() >= limit {
                    break;
                }
            }
        }
    }

    out.truncate(limit);
    crate::account_link::annotate(out.iter_mut());
    Ok(out)
}

/// Row mapper for the full session-list column set.
fn map_row(r: &rusqlite::Row) -> rusqlite::Result<SessionRow> {
    Ok(SessionRow {
        last_active: None,
        session_id: r.get(0)?,
        tool: r.get(1)?,
        path: r.get(2)?,
        project: r.get(3)?,
        title: r.get(4)?,
        started: r.get(5)?,
        msg_count: r.get(6)?,
        kind: r.get(7)?,
        preview: r.get(8)?,
        summary: r.get(9)?,
        tags: r.get(10)?,
        archived: r.get(11)?,
        account: None,
    })
}

// --- session engineering: management views ---

pub struct ProjectRow {
    pub project: String,
    pub sessions: i64,
    pub messages: i64,
    pub oldest: Option<String>,
    pub newest: Option<String>,
}

/// One row per project (a wiki "category" page), busiest first. `newest` is
/// the last activity, on the session list's clock: a long session begun months
/// ago but worked in yesterday makes its project recent.
pub fn projects(conn: &Connection) -> Result<Vec<ProjectRow>> {
    let mut stmt = conn.prepare(
        "SELECT project, count(*), coalesce(sum(msg_count), 0), min(started),
                max(COALESCE(ended, started))
         FROM files WHERE kind = 'main' AND project != ''
         GROUP BY project ORDER BY count(*) DESC, max(COALESCE(ended, started)) DESC",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok(ProjectRow {
            project: r.get(0)?,
            sessions: r.get(1)?,
            messages: r.get(2)?,
            oldest: r.get(3)?,
            newest: r.get(4)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

pub struct Stats {
    pub per_tool: Vec<(String, i64, i64)>, // tool, sessions, messages
    pub per_month: Vec<(String, i64)>,     // YYYY-MM, sessions
    pub total_sessions: i64,
    pub total_messages: i64,
    pub projects: i64,
    pub tags: i64,
    pub summarized: i64,
    /// Distinct files linked to at least one session (provenance coverage).
    pub files: i64,
    /// Sessions kept after the tool deleted their originals (archive mode).
    pub archived: i64,
}

pub fn stats(conn: &Connection) -> Result<Stats> {
    let mut per_tool_stmt = conn.prepare(
        "SELECT tool, count(*), coalesce(sum(msg_count),0) FROM files WHERE kind='main'
         GROUP BY tool ORDER BY count(*) DESC",
    )?;
    let per_tool = per_tool_stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    let mut per_month_stmt = conn.prepare(
        "SELECT substr(started,1,7) AS ym, count(*) FROM files
         WHERE kind='main' AND started IS NOT NULL
         GROUP BY ym ORDER BY ym DESC LIMIT 12",
    )?;
    let per_month = per_month_stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    let one = |sql: &str| -> Result<i64> { Ok(conn.query_row(sql, [], |r| r.get(0))?) };
    Ok(Stats {
        per_tool,
        per_month,
        total_sessions: one("SELECT count(*) FROM files WHERE kind='main'")?,
        total_messages: one("SELECT coalesce(sum(msg_count),0) FROM files WHERE kind='main'")?,
        projects: one(
            "SELECT count(DISTINCT project) FROM files WHERE kind='main' AND project!=''",
        )?,
        tags: one("SELECT count(DISTINCT tag) FROM tags")?,
        summarized: one("SELECT count(*) FROM summaries")?,
        files: one("SELECT count(DISTINCT path) FROM touched")?,
        archived: one("SELECT count(*) FROM files WHERE kind='main' AND archived_at IS NOT NULL")?,
    })
}

#[cfg(test)]
mod native_id_tests {
    use super::*;

    // Realistic native store paths: a Codex rollout (uuid trails a timestamp) and
    // a Claude Code transcript (uuid IS the filename), plus a subagent transcript.
    const CODEX: &str = "/home/u/.codex/sessions/2025/05/13/rollout-2025-05-13T18-19-30-0a000000-0000-4000-8000-000000000001.jsonl";
    const CODEX_UUID: &str = "0a000000-0000-4000-8000-000000000001";
    const CLAUDE: &str =
        "/home/u/.claude/projects/-home-u-proj/1b111111-1111-4111-8111-111111111111.jsonl";
    const CLAUDE_UUID: &str = "1b111111-1111-4111-8111-111111111111";
    const SUBAGENT: &str = "/home/u/.claude/projects/-x/1b111111-1111-4111-8111-111111111111/subagents/agent-2c222222-2222-4222-8222-222222222222.jsonl";
    const SUBAGENT_UUID: &str = "2c222222-2222-4222-8222-222222222222";

    fn mem() -> Connection {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(
            "CREATE TABLE files(
                 path TEXT PRIMARY KEY, mtime INTEGER NOT NULL DEFAULT 0,
                 size INTEGER NOT NULL DEFAULT 0, session_id TEXT NOT NULL,
                 tool TEXT NOT NULL, project TEXT NOT NULL DEFAULT '',
                 title TEXT NOT NULL DEFAULT '', started TEXT, ended TEXT,
                 msg_count INTEGER NOT NULL DEFAULT 0,
                 kind TEXT NOT NULL DEFAULT 'main', archived_at TEXT);
             CREATE TABLE summaries(session_id TEXT PRIMARY KEY, summary TEXT NOT NULL, created TEXT NOT NULL);
             CREATE TABLE tags(session_id TEXT NOT NULL, tag TEXT NOT NULL, PRIMARY KEY(session_id, tag));",
        )
        .unwrap();
        c
    }

    /// Insert a files row and return the sessionwiki short id it was keyed by.
    fn seed(c: &Connection, tool: &str, path: &str) -> String {
        let sid = crate::util::short_id(path);
        c.execute(
            "INSERT INTO files(path, session_id, tool, msg_count) VALUES(?1,?2,?3,3)",
            params![path, sid, tool],
        )
        .unwrap();
        sid
    }

    #[test]
    fn native_id_extracted_per_tool() {
        assert_eq!(native_id_of(CODEX).as_deref(), Some(CODEX_UUID));
        assert_eq!(native_id_of(CLAUDE).as_deref(), Some(CLAUDE_UUID));
        // A subagent transcript resolves to its OWN uuid (scanned from the file
        // name), not the parent uuid in the directory above it.
        assert_eq!(native_id_of(SUBAGENT).as_deref(), Some(SUBAGENT_UUID));
        // Files with no uuid in the name have no native id (not every tool keys
        // sessions this way).
        assert_eq!(native_id_of("/x/opencode.db#session-42"), None);
        assert_eq!(rollout_id_of(CODEX).as_deref(), Some(CODEX_UUID));
        assert_eq!(rollout_id_of("/x/opencode.db#session-42"), None);
        // After a revert: the thread first, then the rollout.
        let other = CLAUDE_UUID;
        for (path, id) in [
            (
                format!("/s/rollout-2026-10-01T10-00-00-{CODEX_UUID}_{other}.jsonl"),
                other,
            ),
            (
                format!("/s/rollout-2026-10-01T10-00-00-{CODEX_UUID}_{other}.jsonl.zst"),
                other,
            ),
            (
                format!("/s/rollout-2026-10-01T10-00-00-{CODEX_UUID}_a-copy-that-somebody-made-of-the-session.jsonl"),
                CODEX_UUID,
            ),
            (format!("/h/thread_history_1.sqlite\u{1f}{other}"), other),
            (
                format!("/{CODEX_UUID}_{CODEX_UUID}/rollout-{other}.jsonl"),
                other,
            ),
        ] {
            assert_eq!(rollout_id_of(&path).as_deref(), Some(id), "{path}");
        }
        let reverted = format!("/s/rollout-2026-10-01T10-00-00-{CODEX_UUID}_{other}.jsonl");
        assert_eq!(native_id_of(&reverted).as_deref(), Some(CODEX_UUID));
    }

    #[test]
    fn native_id_uppercase_is_normalized_to_lowercase() {
        let p = "/a/b/AB000000-0000-4000-8000-0000000000FF.jsonl";
        assert_eq!(
            native_id_of(p).as_deref(),
            Some("ab000000-0000-4000-8000-0000000000ff")
        );
    }

    #[test]
    fn resolve_by_full_native_id() {
        let c = mem();
        let sid = seed(&c, "codex", CODEX);
        let hits = resolve(&c, CODEX_UUID).unwrap();
        assert_eq!(hits.len(), 1, "full native uuid resolves");
        assert_eq!(hits[0].session_id, sid);
    }

    #[test]
    fn resolve_by_native_prefix_hex_and_dashed() {
        let c = mem();
        let sid = seed(&c, "claude-code", CLAUDE);
        // First-group (8 hex) prefix.
        let a = resolve(&c, "1b111111").unwrap();
        assert_eq!(a.len(), 1, "8-hex native prefix resolves");
        assert_eq!(a[0].session_id, sid);
        // Dashed prefix past the first group.
        let b = resolve(&c, "1b111111-1111").unwrap();
        assert_eq!(b.len(), 1, "dashed native prefix resolves");
        assert_eq!(b[0].session_id, sid);
    }

    #[test]
    fn resolve_still_matches_short_id_unchanged() {
        let c = mem();
        let sid = seed(&c, "codex", CODEX);
        // Full short id and a short-id prefix both resolve (existing behavior).
        assert_eq!(resolve(&c, &sid).unwrap().len(), 1);
        assert_eq!(resolve(&c, &sid[..6]).unwrap()[0].session_id, sid);
    }

    #[test]
    fn short_id_lookup_does_not_run_the_native_scan() {
        // A 12-hex, dash-free string is short-id-shaped and must never trigger a
        // native scan (which would be a needless path scan and could add a
        // spurious collision). Guard the gate that governs it directly.
        assert!(!looks_like_native_prefix("abcdef012345"));
        // ... while genuine native shapes do pass.
        assert!(looks_like_native_prefix("0a000000"));
        assert!(looks_like_native_prefix(
            "0a000000-0000-4000-8000-000000000001"
        ));
        assert!(looks_like_native_prefix("0a000000-0000"));
        // Non-hex, too short, or empty never look native.
        assert!(!looks_like_native_prefix("zzz"));
        assert!(!looks_like_native_prefix("a1"));
        assert!(!looks_like_native_prefix(""));
    }

    /// A long session without a candidate must not be read from end to end.
    #[test]
    fn the_newest_in_a_session_takes_few_steps() {
        let conn = Connection::open_in_memory().unwrap();
        create_cache_schema(&conn).unwrap();
        conn.execute_batch(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 5000)
             INSERT INTO messages(id, session_id, role, text)
             SELECT i, CASE WHEN i IN (1, 2500, 5000) THEN 'short' ELSE 'long' END, 'user', 'ab'
             FROM n",
        )
        .unwrap();
        let mut older = conn.prepare(NEWEST_OF_SESSION).unwrap();
        let mut of = |session: &str, messages: &[i64], top: i64| {
            older.reset_status(rusqlite::StatementStatus::VmStep);
            let id = newest_in_session(&mut older, session, messages, top).unwrap();
            let steps = older.get_status(rusqlite::StatementStatus::VmStep);
            assert!(steps < 200, "{steps} steps for {session} up to {top}");
            id
        };
        assert_eq!(of("long", &[1, 2500, 5000], 5000), None);
        assert_eq!(of("long", &[1, 7, 2500, 5000], 5000), Some(7));
        assert_eq!(of("short", &[1, 7, 2500, 5000], 5000), Some(5000));
        assert_eq!(of("short", &[1, 7, 2500, 5000], 4999), Some(2500));
        assert_eq!(of("short", &[7, 4000], 5000), None);
        assert_eq!(of("nobody", &[1, 2500, 5000], 5000), None);
        assert_eq!(of("long", &[], 5000), None);
        assert_eq!(of("long", &[7], 6), None);
    }

    /// Looking at the newest message left of each session gives what one message after the
    /// other does.
    #[test]
    fn hits_are_the_same_by_message_and_by_session() {
        let conn = Connection::open_in_memory().unwrap();
        create_cache_schema(&conn).unwrap();
        let mut state = 88172645463325252_u64;
        let mut below = move |n: u64| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state % n
        };
        for n in 0..30 {
            conn.execute(
                "INSERT INTO files(path, mtime, size, session_id, tool, project, msg_count, kind)
                 VALUES (?1, 0, 0, ?1, ?2, ?3, 1, 'main')",
                params![
                    format!("s{n}"),
                    ["a", "b"][n % 2],
                    ["/x", "/y", "/z"][n % 3]
                ],
            )
            .unwrap();
        }
        add_accounts(&conn);
        let roles = [Role::User, Role::Assistant, Role::Tool];
        for _ in 0..600 {
            // Some of a session that has no file.
            let session = format!("s{}", below(33));
            let role = roles[below(3) as usize].label();
            let text = ["ab", "a", "b", "xaby"][below(4) as usize];
            conn.execute(
                "INSERT INTO messages(session_id, role, text) VALUES (?1, ?2, ?3)",
                params![session, role, text],
            )
            .unwrap();
        }
        // Not every candidate is there, and not each has the term.
        let all: Vec<i64> = (1..=610).filter(|id| id % 5 != 0).collect();
        let terms = parse_search_terms("ab");
        let (mut found, mut stopped) = (0, 0);
        for limit in [0, 1, 4, 100] {
            for (tool, project, account) in [
                (None, None, None),
                (Some("a"), None, None),
                (None, Some("x"), None),
                (Some("a"), Some("x"), None),
                (Some("none"), None, None),
                (None, None, Some("work")),
                (None, None, Some("home")),
                (Some("a"), None, Some("home")),
                (Some("b"), Some("x"), Some("home")),
                (Some("b"), None, Some("work")),
                (None, None, Some("nobody")),
            ] {
                for roles in [None, Some(&roles[..1]), Some(&roles[1..])] {
                    let filters = SearchFilters {
                        tool,
                        project,
                        account,
                        roles,
                    };
                    let of = |one_by_one: usize| {
                        let (hits, oldest) =
                            newest_hits_after(&conn, &all, &terms, limit, filters, one_by_one)
                                .unwrap();
                        assert!(all_of_account(&hits, account), "{account:?}");
                        let hits: Vec<_> = hits
                            .into_iter()
                            .map(|h| (h.row.session_id, h.role, h.snippet))
                            .collect();
                        (hits, oldest)
                    };
                    let expected = of(usize::MAX);
                    for one_by_one in [0, 1, 7, 90, 470] {
                        assert_eq!(of(one_by_one), expected, "{limit} {filters:?}");
                    }
                    // And so does reading the messages of each session, as far as it goes.
                    let every: Vec<i64> = (1..=600).collect();
                    let (every, _) =
                        newest_hits_after(&conn, &every, &terms, limit, filters, usize::MAX)
                            .unwrap();
                    for most in [Some(0), Some(1), Some(40), Some(600), None] {
                        let (hits, all_read) =
                            newest_by_session(&conn, &terms, limit, filters, most).unwrap();
                        assert!(plain(&every).starts_with(&plain(&hits)), "{most:?}");
                        assert!(!all_read || hits.len() == every.len(), "{most:?}");
                        assert!(all_read || most.is_some_and(|most| most < 600));
                        stopped += usize::from(!all_read);
                    }
                    // As does reading the messages from the newest on.
                    let hits = search_like_terms(&conn, &terms, limit, filters, None).unwrap();
                    assert_eq!(plain(&hits), plain(&every), "{limit} {filters:?}");
                    if limit > 0 && roles.is_none() {
                        let nothing = tool == Some("none")
                            || account == Some("nobody")
                            || (tool, account) == (Some("b"), Some("work"));
                        assert_eq!(hits.is_empty(), nothing, "{limit} {filters:?}");
                    }
                    found += expected.0.len();
                }
            }
        }
        assert!(found > 200, "{found}");
        assert!(stopped > 20, "{stopped}");
    }

    /// Session, role and snippet of each.
    fn plain(hits: &[Hit]) -> Vec<(&str, &str, &str)> {
        hits.iter()
            .map(|h| {
                (
                    h.row.session_id.as_str(),
                    h.role.as_str(),
                    h.snippet.as_str(),
                )
            })
            .collect()
    }

    /// Some sessions of the tool `a` are of the account `work`, others of it and of `b` are of
    /// `home`, and some of both have none.
    fn add_accounts(conn: &Connection) {
        conn.execute(
            "UPDATE files SET started = CASE rowid % 5
                 WHEN 0 THEN NULL
                 WHEN 1 THEN '1970-01-01T00:00:50+00:00'
                 WHEN 2 THEN '1970-01-01T01:02:30+01:00'
                 WHEN 3 THEN '1970-01-01T00:02:40+00:00'
                 ELSE '1970-01-01T00:03:40+00:00' END",
            [],
        )
        .unwrap();
        crate::account_link::add_to_queries(conn, switches()).unwrap();
    }

    fn switches() -> Vec<crate::account_link::SwitchEvent> {
        [(100, "a", "work"), (200, "a", "home"), (100, "b", "home")]
            .map(|(ts, tool, account)| crate::account_link::SwitchEvent {
                ts,
                tool: tool.into(),
                account: account.into(),
                action: "use".into(),
            })
            .into()
    }

    fn all_of_account(hits: &[Hit], account: Option<&str>) -> bool {
        let of = |row: &SessionRow| {
            crate::account_link::account_for(&switches(), &row.tool, row.started.as_deref())
        };
        account.is_none() || hits.iter().all(|hit| of(&hit.row).as_deref() == account)
    }

    fn add_message(conn: &Connection, session: &str, role: Role, text: &str) {
        conn.execute(
            "INSERT INTO messages(session_id, role, text) VALUES (?1, ?2, ?3)",
            params![session, role.label(), text],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO msgs(rowid, text) VALUES (last_insert_rowid(), ?1)",
            [text],
        )
        .unwrap();
    }

    fn add_file(conn: &Connection, session: &str, tool: &str, project: &str, messages: i64) {
        conn.execute(
            "INSERT INTO files(path, mtime, size, session_id, tool, project, msg_count, kind)
             VALUES (?1, 0, 0, ?1, ?2, ?3, ?4, 'main')",
            params![session, tool, project, messages],
        )
        .unwrap();
    }

    /// However few of the best ranked messages are looked at, a filter by session gives what it
    /// gives if all of them are.
    #[test]
    fn a_filter_by_session_is_not_cut_by_the_rank_cap() {
        let conn = Connection::open_in_memory().unwrap();
        create_cache_schema(&conn).unwrap();
        for n in 0..=24 {
            let project = ["/x", "/y", "/z"][n % 3];
            add_file(&conn, &format!("s{n}"), ["a", "b"][n % 2], project, 1);
        }
        // One of `a` is in a file of another tool as well.
        conn.execute(
            "INSERT INTO files(path, mtime, size, session_id, tool, project, msg_count, kind)
             VALUES ('again', 0, 0, 's6', 'other', '/w', 1, 'main')",
            [],
        )
        .unwrap();
        add_accounts(&conn);
        let roles = [Role::User, Role::Assistant, Role::Tool];
        for n in 0..397_usize {
            // Each has a length, and so a rank, of its own. The sessions differ in how good
            // theirs are.
            let length = n * 151 % 397;
            // The last one of all is the only one of its session.
            let session = match length {
                396 => "s24".to_string(),
                _ => format!("s{}", (length / 40 + n % 15) % 24),
            };
            let end = ["yz", "ab"][n % 2];
            let text = format!("needle {} {end}", "x".repeat(length));
            add_message(&conn, &session, roles[n % 3], &text);
        }
        let short = parse_search_terms("ab");
        let mut more = 0;
        for (tool, account) in [
            (None, None),
            (Some("a"), None),
            (None, Some("work")),
            (None, Some("home")),
            (Some("a"), Some("home")),
        ] {
            for project in [None, Some("x")] {
                for roles in [None, Some(&roles[1..])] {
                    for short_terms in [vec![], vec![&short[0]]] {
                        let filters = SearchFilters {
                            tool,
                            project,
                            account,
                            roles,
                        };
                        let mut query = RankedQuery {
                            fts_query: "\"needle\"".into(),
                            short_terms,
                            filters,
                            most: 1_000,
                        };
                        let all = query.search(&conn, 100).unwrap();
                        assert!(!all.is_empty(), "{filters:?}");
                        // With few and with many messages in the sessions, as the files say.
                        for (most, messages) in [4, 50, 396, 397, 1_000]
                            .into_iter()
                            .flat_map(|most| [(most, 1), (most, 50_000)])
                        {
                            query.most = most;
                            conn.execute("UPDATE files SET msg_count = ?1", [messages])
                                .unwrap();
                            for limit in [5, 100] {
                                let hits = query.search(&conn, limit).unwrap();
                                let expected = &all[..all.len().min(limit)];
                                assert!(hits
                                    .iter()
                                    .all(|hit| tool.is_none_or(|tool| hit.row.tool == tool)));
                                assert!(all_of_account(&hits, account), "{account:?}");
                                if tool.or(project).or(account).is_some() {
                                    assert_eq!(plain(&hits), plain(expected), "{most} {limit}");
                                } else {
                                    assert!(plain(expected).starts_with(&plain(&hits)));
                                }
                                more += usize::from(hits.len() > most);
                            }
                        }
                    }
                }
            }
        }
        assert!(more > 20, "{more}");
    }

    #[test]
    fn native_prefix_never_hides_an_existing_short_id_match() {
        // A plain-hex prefix that already matched a short id stays short-id-only:
        // even if some other session's native uuid also starts with those hex
        // digits, the plain-hex query keeps the established (short-id) result.
        let c = mem();
        // Seed a session whose SHORT id begins with the same 8 hex as another
        // session's native uuid, and the native one too.
        let native_path =
            "/home/u/.codex/sessions/2025/01/01/rollout-2025-01-01T00-00-00-deadbeef-0000-4000-8000-000000000009.jsonl";
        seed(&c, "codex", native_path);
        // Force a files row whose short id we control to start with "deadbeef".
        c.execute(
            "INSERT INTO files(path, session_id, tool, msg_count) VALUES('/synthetic', 'deadbeef1234', 'codex', 1)",
            [],
        )
        .unwrap();
        let hits = resolve(&c, "deadbeef").unwrap();
        // Short id matched, so the query stays short-id-only: exactly the one row.
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].session_id, "deadbeef1234");
    }

    #[test]
    fn session_row_serializes_native_id_not_path() {
        let row = SessionRow {
            last_active: None,
            session_id: "abc123def456".into(),
            tool: "codex".into(),
            path: CODEX.into(),
            project: "proj".into(),
            title: "t".into(),
            started: None,
            msg_count: 3,
            kind: "main".into(),
            preview: None,
            summary: None,
            tags: None,
            archived: false,
            account: None,
        };
        let v = serde_json::to_value(&row).unwrap();
        assert_eq!(v["id"], "abc123def456");
        assert_eq!(v["native_id"], CODEX_UUID, "native_id present in JSON");
        assert!(
            v.get("path").is_none(),
            "the absolute path is never serialized"
        );
        // A pathless/uuid-less session serializes native_id as null, never a guess.
        let mut row2 = row;
        row2.path = "/x/opencode.db#s1".into();
        let v2 = serde_json::to_value(&row2).unwrap();
        assert!(v2["native_id"].is_null());
    }
}

#[cfg(test)]
mod edits_tests {
    use super::*;

    fn conn_with_edits() -> Connection {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(
            "CREATE TABLE edits(session_id TEXT NOT NULL, path TEXT NOT NULL,
                 kind TEXT NOT NULL, ts TEXT, snippet TEXT NOT NULL);
             CREATE INDEX idx_edits_path ON edits(path);
             CREATE TABLE files(session_id TEXT, project TEXT);",
        )
        .unwrap();
        c
    }

    fn add(c: &Connection, sid: &str, path: &str, kind: &str, ts: &str, snip: &str) {
        c.execute(
            "INSERT INTO edits(session_id, path, kind, ts, snippet) VALUES(?1,?2,?3,?4,?5)",
            params![sid, path, kind, ts, snip],
        )
        .unwrap();
    }

    #[test]
    fn edits_for_returns_a_files_edits_by_suffix_newest_first() {
        let c = conn_with_edits();
        add(
            &c,
            "s1",
            "/home/me/proj/src/auth.rs",
            "edit",
            "2026-06-08T10:00:00Z",
            "let a = 1;",
        );
        add(
            &c,
            "s2",
            "/home/me/proj/src/auth.rs",
            "write",
            "2026-06-09T10:00:00Z",
            "fn main() {}",
        );
        add(
            &c,
            "s3",
            "/home/me/proj/src/other.rs",
            "edit",
            "2026-06-10T10:00:00Z",
            "nope",
        );

        // A relative path finds the absolute stored path by suffix, like `trace`.
        let hits = edits_for(&c, "src/auth.rs", 50).unwrap();

        assert_eq!(hits.len(), 2, "both auth.rs edits, not other.rs");
        assert_eq!(hits[0].kind, "write", "newest edit first");
        assert!(hits[0].snippet.contains("fn main()"));
        assert_eq!(hits[1].kind, "edit");
    }

    #[test]
    fn index_one_persists_a_sessions_edits() {
        use crate::model::{EditEvent, EditKind, Session};
        let mut c = Connection::open_in_memory().unwrap();
        create_cache_schema(&c).unwrap();

        let session = Session {
            id: "sx".into(),
            tool: "claude-code",
            path: "/store/sx.jsonl".into(),
            project: "/proj".into(),
            started: None,
            ended: None,
            title: "t".into(),
            subagent: false,
            messages: vec![],
            touched: vec!["/proj/src/auth.rs".into()],
            edits: vec![EditEvent {
                path: "/proj/src/auth.rs".into(),
                kind: EditKind::Write,
                snippet: "fn main() {}".into(),
                ts: None,
            }],
        };

        let tx = c.transaction().unwrap();
        index_one(&tx, &session, "/store/sx.jsonl", 0, 0, ToolOutputMode::Full).unwrap();
        tx.commit().unwrap();

        let hits = edits_for(&c, "src/auth.rs", 50).unwrap();
        assert_eq!(hits.len(), 1, "the session's one edit was persisted");
        assert_eq!(hits[0].session_id, "sx");
        assert_eq!(hits[0].kind, "write");
        assert!(hits[0].snippet.contains("fn main()"));
    }

    #[test]
    fn forget_removes_a_sessions_edits() {
        let mut c = Connection::open_in_memory().unwrap();
        create_cache_schema(&c).unwrap();
        c.execute(
            "INSERT INTO files(path, session_id, tool, mtime, size) VALUES('/store/s.jsonl','s1','claude-code',0,0)",
            [],
        )
        .unwrap();
        c.execute(
            "INSERT INTO edits(session_id,path,kind,ts,snippet) VALUES('s1','/proj/a.rs','write',NULL,'x')",
            [],
        )
        .unwrap();
        assert_eq!(edits_for(&c, "a.rs", 10).unwrap().len(), 1);

        forget(&mut c, "s1").unwrap();

        assert!(
            edits_for(&c, "a.rs", 10).unwrap().is_empty(),
            "forget must remove the session's edits, not orphan them"
        );
    }

    #[test]
    fn edits_for_is_deterministic_when_timestamps_tie() {
        let c = conn_with_edits();
        add(&c, "s1", "/p/a.rs", "edit", "2026-01-01T00:00:00Z", "first");
        add(
            &c,
            "s2",
            "/p/a.rs",
            "write",
            "2026-01-01T00:00:00Z",
            "second",
        );
        let hits = edits_for(&c, "a.rs", 10).unwrap();
        // Equal ts -> deterministic tie-break by rowid DESC (latest insert first).
        assert_eq!(hits[0].snippet, "second");
        assert_eq!(hits[1].snippet, "first");
    }

    #[test]
    fn edits_for_session_returns_only_that_sessions_edits() {
        let c = conn_with_edits();
        add(
            &c,
            "s1",
            "/p/a.rs",
            "edit",
            "2026-01-01T00:00:00Z",
            "s1-edit",
        );
        add(
            &c,
            "s2",
            "/p/a.rs",
            "write",
            "2026-02-01T00:00:00Z",
            "s2-edit",
        );
        // Scoped by exact session + path, so one session's edits can never be
        // starved by another's under a shared cap.
        let hits = edits_for_session(&c, "s1", "/p/a.rs", 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].snippet, "s1-edit");
    }

    #[test]
    fn edits_for_session_reads_a_relative_path_against_the_session_folder() {
        let c = conn_with_edits();
        c.execute("INSERT INTO files VALUES ('s1', '/proj/api')", [])
            .unwrap();
        let ts = "2026-01-01T00:00:00Z";
        add(&c, "s1", "/proj/other/README.md", "edit", ts, "other");
        add(&c, "s1", "README.md", "edit", ts, "own");
        let snips = |q: &str| -> Vec<String> {
            edits_for_session(&c, "s1", q, 10)
                .unwrap()
                .into_iter()
                .map(|e| e.snippet)
                .collect()
        };
        assert_eq!(snips("/proj/other/README.md"), ["other"]);
        assert_eq!(snips("/proj/api/README.md"), ["own"]);
        assert_eq!(snips("api/README.md"), ["own"]);
    }

    #[test]
    fn edits_for_session_matches_every_spelling_of_the_path() {
        let c = conn_with_edits();
        // One session edited the file under two path spellings (abs + relative).
        add(
            &c,
            "s1",
            "/proj/src/auth.rs",
            "edit",
            "2026-01-01T00:00:00Z",
            "abs",
        );
        add(
            &c,
            "s1",
            "src/auth.rs",
            "write",
            "2026-01-02T00:00:00Z",
            "rel",
        );
        add(
            &c,
            "s2",
            "/other/auth.rs",
            "edit",
            "2026-01-03T00:00:00Z",
            "different-file",
        );
        // Suffix match scoped to s1 must catch BOTH spellings - never miss edits
        // just because sessions_for_file's GROUP BY picked the other spelling.
        let hits = edits_for_session(&c, "s1", "src/auth.rs", 10).unwrap();
        assert_eq!(hits.len(), 2, "all of s1's edits to the file, any spelling");
    }

    #[test]
    fn index_redacts_secrets_in_messages_and_edit_snippets() {
        use crate::model::{EditEvent, EditKind, Message, Role, Session};
        let mut c = Connection::open_in_memory().unwrap();
        create_cache_schema(&c).unwrap();
        let session = Session {
            id: "sx".into(),
            tool: "claude-code",
            path: "/s.jsonl".into(),
            project: "/p".into(),
            started: None,
            ended: None,
            title: "title with AKIAIOSFODNN7EXAMPLE in it".into(),
            subagent: false,
            messages: vec![Message {
                role: Role::User,
                text: "my key is sk-abcdef012345678901234567890123 ok".into(),
                ts: None,
                tool: None,
            }],
            touched: vec!["/p/a.rs".into()],
            edits: vec![EditEvent {
                path: "/p/a.rs".into(),
                kind: EditKind::Write,
                snippet: "const T = \"ghp_016C7f9aBcDeFgHiJkLmNoPqRsTuVwXyZ012\";".into(),
                ts: None,
            }],
        };
        let tx = c.transaction().unwrap();
        index_one(&tx, &session, "/s.jsonl", 0, 0, ToolOutputMode::Full).unwrap();
        tx.commit().unwrap();

        let msg: String = c
            .query_row("SELECT text FROM messages WHERE session_id='sx'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert!(!msg.contains("sk-abcdef"), "message secret redacted: {msg}");
        assert!(msg.contains("[redacted:openai]"), "{msg}");
        let snip = edits_for(&c, "a.rs", 10).unwrap()[0].snippet.clone();
        assert!(!snip.contains("ghp_016C"), "edit secret redacted: {snip}");
        assert!(snip.contains("[redacted:github]"), "{snip}");
        // Title is durable (copied into archives) - must be redacted too.
        let title: String = c
            .query_row("SELECT title FROM files WHERE session_id='sx'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert!(
            !title.contains("AKIAIOSFODNN7EXAMPLE"),
            "title secret redacted: {title}"
        );
        // LLM synopsis can echo a secret into the durable summaries table.
        set_summary(
            &c,
            "sx",
            "we set sk-abcdef012345678901234567890123 as the key",
        )
        .unwrap();
        let sum: String = c
            .query_row(
                "SELECT summary FROM summaries WHERE session_id='sx'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(!sum.contains("sk-abcdef"), "summary secret redacted: {sum}");
    }

    #[test]
    fn evidence_for_assembles_sessions_with_their_edits_newest_first() {
        use crate::model::{EditEvent, EditKind, Session};
        let mut c = Connection::open_in_memory().unwrap();
        create_cache_schema(&c).unwrap();

        for (sid, store, started, kind, snip) in [
            (
                "old",
                "/store/old.jsonl",
                "2026-06-01T00:00:00Z",
                EditKind::Edit,
                "v1",
            ),
            (
                "new",
                "/store/new.jsonl",
                "2026-06-09T00:00:00Z",
                EditKind::Write,
                "v2",
            ),
        ] {
            let started = chrono::DateTime::parse_from_rfc3339(started)
                .unwrap()
                .with_timezone(&chrono::Utc);
            let session = Session {
                id: sid.into(),
                tool: "claude-code",
                path: store.into(),
                project: "/proj".into(),
                started: Some(started),
                ended: None,
                title: format!("{sid} title"),
                subagent: false,
                messages: vec![],
                touched: vec!["/proj/src/a.rs".into()],
                edits: vec![EditEvent {
                    path: "/proj/src/a.rs".into(),
                    kind,
                    snippet: snip.into(),
                    ts: None,
                }],
            };
            let tx = c.transaction().unwrap();
            index_one(&tx, &session, store, 0, 0, ToolOutputMode::Full).unwrap();
            tx.commit().unwrap();
        }

        let hist = evidence_for(&c, "src/a.rs", 50).unwrap();
        assert_eq!(hist.path, "src/a.rs");
        assert_eq!(hist.sessions.len(), 2, "both sessions that edited the file");
        assert_eq!(
            hist.sessions[0].session.session_id, "new",
            "newest session first"
        );
        assert_eq!(hist.sessions[0].edits.len(), 1);
        assert_eq!(hist.sessions[0].edits[0].snippet, "v2");
        assert_eq!(hist.sessions[1].session.session_id, "old");
    }
}

#[cfg(test)]
mod moved_file_tests {
    use super::*;

    /// Folders get renamed. A session recorded `~/Project/lunch/diag.py`; the
    /// folder is now `~/Project/slack`, so tracing the file by the path it has
    /// TODAY found nothing and said "no session touched a file matching" - about
    /// a file whose whole history was sitting in the index under its old name.
    ///
    /// The basename is the part that survives a move, so a full path that finds
    /// nothing falls back to it, and the caller is told the match was by name so
    /// it can say the folder has moved.
    #[test]
    fn a_renamed_folder_still_traces_by_file_name() {
        assert_eq!(
            basename_fallback("/Users/b/Project/slack/diag.py").as_deref(),
            Some("diag.py"),
            "a full path falls back to its file name"
        );
        // Already a bare name: there is nothing to fall back to, and retrying
        // the same query would just repeat the miss.
        assert_eq!(basename_fallback("diag.py"), None);
        assert_eq!(basename_fallback(""), None);
        // A trailing slash names a directory, not a file to trace.
        assert_eq!(basename_fallback("/Users/b/Project/slack/"), None);
    }
}

#[cfg(test)]
mod legacy_migration_tests {
    use super::*;

    /// The migration looked for the old directories under `dirs::data_dir()`
    /// no matter where the index was actually going, and then RENAMED what it
    /// found into that destination. With `SESSIONWIKI_DATA` pointed at a temp
    /// dir - which eight test files do - a machine still holding
    /// `~/.local/share/sessiondex` would have had its real index moved into
    /// that temp dir and deleted with it. The comment above says the tags,
    /// notes and summaries in there are not rebuildable.
    #[test]
    fn a_legacy_index_is_only_looked_for_beside_the_new_one() {
        let under_home = std::path::Path::new("/home/someone/.local/share/sessionwiki");
        let got = legacy_candidates(under_home);
        assert_eq!(
            got,
            vec![
                std::path::PathBuf::from("/home/someone/.local/share/sessiondex"),
                std::path::PathBuf::from("/home/someone/.local/share/session-atlas"),
            ],
            "the normal case must keep working"
        );

        let redirected = std::path::Path::new("/tmp/sessionwiki-test-xyz");
        for c in legacy_candidates(redirected) {
            assert!(
                c.starts_with("/tmp"),
                "a redirected run reached outside its own tree: {}",
                c.display()
            );
        }
    }

    #[test]
    fn a_destination_with_no_parent_offers_nothing_to_migrate() {
        assert!(legacy_candidates(std::path::Path::new("/")).is_empty());
    }
}

#[cfg(test)]
mod codex_history_tests;

#[cfg(test)]
mod kimi_age_tests;

#[cfg(test)]
mod native_age_tests;

#[cfg(test)]
mod embedder_hook_tests {
    use super::*;
    use crate::adapters::{Adapter, Discovered, Store};
    use crate::model::{Message, Role, Session};
    use std::path::Path;

    /// A shared-store adapter an embedding program could supply: it lists only
    /// the keys under its own prefix and reconciles only that prefix.
    struct FakeStore {
        keys: Vec<(String, i64)>,
        scope: Option<String>,
    }

    impl Adapter for FakeStore {
        fn name(&self) -> &'static str {
            "mjolnir"
        }
        fn root(&self) -> Option<PathBuf> {
            // Any existing directory: the reconciliation guard only asks
            // whether the store root is still there.
            Some(std::env::current_dir().unwrap())
        }
        fn discover(&self) -> Discovered {
            Discovered {
                files: Vec::new(),
                had_error: false,
            }
        }
        fn parse(&self, _path: &Path) -> Result<Session> {
            anyhow::bail!("shared store")
        }
        fn store(&self) -> Option<Store> {
            Some(Store {
                keys: self.keys.clone(),
                files: Vec::new(),
                had_error: false,
            })
        }
        fn parse_key(&self, key: &str) -> Result<Session> {
            Ok(Session {
                id: key.rsplit('/').next().unwrap().to_string(),
                tool: "mjolnir",
                path: PathBuf::from(key),
                project: "/proj".into(),
                started: None,
                ended: None,
                title: "a restored session".into(),
                subagent: false,
                messages: vec![Message {
                    role: Role::User,
                    text: "make the tests green".into(),
                    ts: None,
                    tool: None,
                }],
                touched: vec![],
                edits: vec![],
            })
        }
        fn reconcile_scope(&self) -> Option<String> {
            self.scope.clone()
        }
    }

    fn insert_live_row(c: &Connection, path: &str, sid: &str) {
        c.execute(
            "INSERT INTO files(path, session_id, tool, mtime, size, project, title, msg_count, kind)
             VALUES(?1, ?2, 'mjolnir', 0, 0, '/proj', 't', 1, 'session')",
            params![path, sid],
        )
        .unwrap();
        c.execute(
            "INSERT INTO messages(session_id, role, text) VALUES(?1,'user','hello')",
            params![sid],
        )
        .unwrap();
    }

    fn archived_at(c: &Connection, path: &str) -> Option<String> {
        c.query_row(
            "SELECT archived_at FROM files WHERE path = ?1",
            params![path],
            |r| r.get(0),
        )
        .unwrap()
    }

    /// Two installations of one tool share a tool name and one index. A sync
    /// driven by the first must not archive the second's rows just because it
    /// never lists them.
    #[test]
    fn reconcile_scope_limits_archiving_to_the_adapters_own_keys() {
        let mut c = Connection::open_in_memory().unwrap();
        create_cache_schema(&c).unwrap();
        insert_live_row(&c, "/data/one/sess-a", "sa");
        insert_live_row(&c, "/data/two/sess-b", "sb");

        let adapters: Vec<Box<dyn Adapter>> = vec![Box::new(FakeStore {
            keys: Vec::new(),
            scope: Some("/data/one/".to_string()),
        })];
        sync_with(&mut c, &adapters, None).unwrap();

        assert!(
            archived_at(&c, "/data/one/sess-a").is_some(),
            "the in-scope row the adapter no longer lists must be archived"
        );
        assert!(
            archived_at(&c, "/data/two/sess-b").is_none(),
            "the other installation's row must be left live"
        );
    }

    /// Without a scope the adapter still speaks for every row of its tool.
    #[test]
    fn an_unscoped_adapter_still_archives_every_row_of_its_tool() {
        let mut c = Connection::open_in_memory().unwrap();
        create_cache_schema(&c).unwrap();
        insert_live_row(&c, "/data/one/sess-a", "sa");
        insert_live_row(&c, "/data/two/sess-b", "sb");

        let adapters: Vec<Box<dyn Adapter>> = vec![Box::new(FakeStore {
            keys: Vec::new(),
            scope: None,
        })];
        sync_with(&mut c, &adapters, None).unwrap();

        assert!(archived_at(&c, "/data/one/sess-a").is_some());
        assert!(archived_at(&c, "/data/two/sess-b").is_some());
    }

    #[test]
    fn a_shared_store_restores_an_archived_row_without_a_changed_token() {
        let mut c = Connection::open_in_memory().unwrap();
        create_cache_schema(&c).unwrap();
        let key = "/data/one/sess-a";
        let adapters: Vec<Box<dyn Adapter>> = vec![Box::new(FakeStore {
            keys: vec![(key.to_string(), 42)],
            scope: Some("/data/one/".to_string()),
        })];
        sync_with(&mut c, &adapters, None).unwrap();
        let message_id: i64 = c
            .query_row(
                "SELECT id FROM messages WHERE session_id = 'sess-a'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        archive_session(&c, key, "sess-a").unwrap();

        sync_with(&mut c, &adapters, Some(100)).unwrap();

        assert_eq!(archived_at(&c, key), None);
        assert_eq!(
            c.query_row(
                "SELECT id FROM messages WHERE session_id = 'sess-a'",
                [],
                |row| row.get::<_, i64>(0)
            )
            .unwrap(),
            message_id,
            "unchanged transcripts need no reparse"
        );
        assert_eq!(
            c.query_row(
                "SELECT count(*) FROM archive WHERE session_id = 'sess-a'",
                [],
                |row| row.get::<_, i64>(0)
            )
            .unwrap(),
            0
        );
    }

    #[test]
    fn a_file_store_restores_an_archived_row_without_changed_file_metadata() {
        let home = tempfile::tempdir().unwrap();
        let path = home
            .path()
            .join("sessions/2026/01/01/rollout-2026-01-01T10-00-00-abc.jsonl");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            "{\"type\":\"session_meta\",\"payload\":{\"cwd\":\"/repo\"}}\n{\"type\":\"event_msg\",\"payload\":{\"type\":\"user_message\",\"message\":\"restic\"}}\n",
        )
        .unwrap();
        let adapters: Vec<Box<dyn Adapter>> =
            vec![Box::new(crate::adapters::Codex::in_home(home.path()))];
        let mut c = Connection::open_in_memory().unwrap();
        create_cache_schema(&c).unwrap();
        sync_with(&mut c, &adapters, None).unwrap();
        let key = path.to_string_lossy();
        let sid: String = c
            .query_row(
                "SELECT session_id FROM files WHERE path = ?1",
                [key.as_ref()],
                |row| row.get(0),
            )
            .unwrap();
        let message_id: i64 = c
            .query_row(
                "SELECT id FROM messages WHERE session_id = ?1 LIMIT 1",
                [&sid],
                |row| row.get(0),
            )
            .unwrap();
        archive_session(&c, &key, &sid).unwrap();

        sync_with(&mut c, &adapters, Some(i64::MAX)).unwrap();

        assert_eq!(archived_at(&c, &key), None);
        assert_eq!(
            c.query_row(
                "SELECT id FROM messages WHERE session_id = ?1 LIMIT 1",
                [&sid],
                |row| row.get::<_, i64>(0)
            )
            .unwrap(),
            message_id,
            "unchanged files need no reparse"
        );

        archive_session(&c, &key, &sid).unwrap();
        std::fs::OpenOptions::new().append(true).open(&path).unwrap().write_all(b"{\"type\":\"event_msg\",\"payload\":{\"type\":\"user_message\",\"message\":\"new content\"}}\n").unwrap();
        sync_with(&mut c, &adapters, Some(i64::MAX)).unwrap();
        assert_eq!(archived_at(&c, &key), None);
        assert_eq!(
            c.query_row(
                "SELECT count(*) FROM messages WHERE session_id = ?1 AND text = 'new content'",
                [&sid],
                |row| row.get::<_, i64>(0)
            )
            .unwrap(),
            1,
            "changed archived files must be reparsed"
        );
    }

    /// A Codex rollout holding one user message per entry of `texts`.
    fn write_rollout(path: &Path, texts: &[&str]) {
        let mut body =
            String::from("{\"type\":\"session_meta\",\"payload\":{\"cwd\":\"/repo\"}}\n");
        for text in texts {
            body.push_str(&format!(
                "{{\"type\":\"event_msg\",\"payload\":{{\"type\":\"user_message\",\"message\":\"{text}\"}}}}\n"
            ));
        }
        std::fs::write(path, body).unwrap();
    }

    /// The (id, text) rows of the session indexed from `path`, in order.
    fn stored_rows(conn: &Connection, path: &Path) -> Vec<(i64, String)> {
        conn.prepare(
            "SELECT m.id, m.text FROM messages m JOIN files f ON f.session_id = m.session_id
             WHERE f.path = ?1 ORDER BY m.id",
        )
        .unwrap()
        .query_map([path.to_string_lossy()], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
    }

    fn fts_matches(conn: &Connection, phrase: &str) -> i64 {
        conn.query_row(
            "SELECT count(*) FROM msgs WHERE msgs MATCH ?1",
            [format!("\"{phrase}\"")],
            |r| r.get(0),
        )
        .unwrap()
    }

    /// Index a Codex session holding `texts`, then a second session after it,
    /// so the first one's rows are not the last in the table: reindexing it in
    /// full would give it new ids. Returns the home, the first session's path,
    /// the adapters and the index.
    fn index_two_rollouts(
        texts: &[&str],
    ) -> (
        tempfile::TempDir,
        PathBuf,
        Vec<Box<dyn Adapter>>,
        Connection,
    ) {
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join("sessions/2026/01/01");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("rollout-2026-01-01T10-00-00-aaa.jsonl");
        write_rollout(&path, texts);
        let adapters: Vec<Box<dyn Adapter>> =
            vec![Box::new(crate::adapters::Codex::in_home(home.path()))];
        let mut conn = Connection::open_in_memory().unwrap();
        create_cache_schema(&conn).unwrap();
        sync_with(&mut conn, &adapters, None).unwrap();
        write_rollout(
            &dir.join("rollout-2026-01-01T11-00-00-bbb.jsonl"),
            &["other session"],
        );
        sync_with(&mut conn, &adapters, None).unwrap();
        (home, path, adapters, conn)
    }

    /// The first sync of many sessions was one transaction for each tool:
    /// stopped after minutes, it began from nothing the next time.
    #[test]
    fn a_long_sync_keeps_what_it_has_read_when_it_is_stopped() {
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join("sessions/2026/01/01");
        std::fs::create_dir_all(&dir).unwrap();
        for name in ["aaa", "bbb", "ccc"] {
            let file = format!("rollout-2026-01-01T10-00-00-{name}.jsonl");
            write_rollout(&dir.join(file), &["alpha"]);
        }
        let adapters: Vec<Box<dyn Adapter>> =
            vec![Box::new(crate::adapters::Codex::in_home(home.path()))];
        let db = home.path().join("index.db");
        let mut conn = Connection::open(&db).unwrap();
        create_cache_schema(&conn).unwrap();
        let count = |conn: &Connection| -> i64 {
            conn.query_row("SELECT count(*) FROM files", [], |r| r.get(0))
                .unwrap()
        };
        let mut kept = Vec::new();
        sync_with_progress(&mut conn, &adapters, None, &mut |now| {
            if now.done == 1 {
                std::thread::sleep(SAVE_EVERY + Duration::from_millis(100));
            }
            if now.done > 0 {
                kept.push(count(&Connection::open(&db).unwrap()));
            }
        })
        .unwrap();
        assert_eq!(kept, [0, 1, 1]);
        assert_eq!(count(&conn), 3);
    }

    /// A live session grows on almost every sync. Rewriting all its rows made
    /// each sync cost the whole session in FTS deletes and inserts.
    #[test]
    fn a_sync_after_an_append_writes_only_the_new_message() {
        let (_home, path, adapters, mut conn) = index_two_rollouts(&["alpha", "bravo"]);
        let before = stored_rows(&conn, &path);
        // FTS5 writes one `msgs_docsize` row for each document it adds and
        // deletes one for each document it removes.
        conn.execute_batch(
            "CREATE TEMP TABLE writes(kind TEXT);
             CREATE TEMP TRIGGER message_insert AFTER INSERT ON main.messages
                 BEGIN INSERT INTO writes VALUES('message insert'); END;
             CREATE TEMP TRIGGER message_delete AFTER DELETE ON main.messages
                 BEGIN INSERT INTO writes VALUES('message delete'); END;
             CREATE TEMP TRIGGER fts_insert AFTER INSERT ON main.msgs_docsize
                 BEGIN INSERT INTO writes VALUES('fts insert'); END;
             CREATE TEMP TRIGGER fts_delete AFTER DELETE ON main.msgs_docsize
                 BEGIN INSERT INTO writes VALUES('fts delete'); END;",
        )
        .unwrap();

        write_rollout(&path, &["alpha", "bravo", "charlie"]);
        sync_with(&mut conn, &adapters, None).unwrap();

        let after = stored_rows(&conn, &path);
        assert_eq!(after[..2], before[..], "stored rows keep their ids");
        assert_eq!(after[2].1, "charlie");
        assert!(after[2].0 > before[1].0);
        let writes: Vec<String> = conn
            .prepare("SELECT kind FROM writes ORDER BY rowid")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(writes, ["message insert", "fts insert"]);
        let msg_count: i64 = conn
            .query_row(
                "SELECT msg_count FROM files WHERE path = ?1",
                [path.to_string_lossy()],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(msg_count, 3);
        assert_eq!(fts_matches(&conn, "charlie"), 1);
    }

    #[test]
    fn a_changed_message_replaces_the_rows_from_it_on() {
        let (_home, path, adapters, mut conn) =
            index_two_rollouts(&["alpha head", "bravo old", "charlie tail"]);
        let first = stored_rows(&conn, &path)[0].clone();

        write_rollout(&path, &["alpha head", "bravo edited", "charlie tail"]);
        sync_with(&mut conn, &adapters, None).unwrap();
        let rows = stored_rows(&conn, &path);
        assert_eq!(rows[0], first, "rows before the change keep their ids");
        let texts: Vec<&str> = rows.iter().map(|(_, text)| text.as_str()).collect();
        assert_eq!(texts, ["alpha head", "bravo edited", "charlie tail"]);
        assert_eq!(fts_matches(&conn, "bravo old"), 0);
        assert_eq!(fts_matches(&conn, "bravo edited"), 1);

        write_rollout(&path, &["alpha head", "bravo edited"]);
        sync_with(&mut conn, &adapters, None).unwrap();
        let texts: Vec<String> = stored_rows(&conn, &path)
            .into_iter()
            .map(|(_, text)| text)
            .collect();
        assert_eq!(texts, ["alpha head", "bravo edited"]);
        assert_eq!(fts_matches(&conn, "charlie tail"), 0);

        // The index now holds what a fresh index of the same files holds.
        let mut fresh = Connection::open_in_memory().unwrap();
        create_cache_schema(&fresh).unwrap();
        sync_with(&mut fresh, &adapters, None).unwrap();
        type Row = (String, String, String, Option<String>);
        let transcripts = |conn: &Connection| -> Vec<Row> {
            conn.prepare(
                "SELECT f.path, m.role, m.text, m.full_text
                 FROM messages m JOIN files f ON f.session_id = m.session_id
                 ORDER BY f.path, m.id",
            )
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
        };
        assert_eq!(transcripts(&conn), transcripts(&fresh));
        let hits = |conn: &Connection, query: &str| -> Vec<(String, String, String)> {
            search(conn, query, 10, None, None)
                .unwrap()
                .into_iter()
                .map(|h| (h.row.session_id, h.role, h.snippet))
                .collect()
        };
        for query in ["alpha", "bravo", "charlie", "session"] {
            assert_eq!(hits(&conn, query), hits(&fresh, query), "{query}");
        }
        conn.execute(
            "INSERT INTO msgs(msgs, rank) VALUES('integrity-check', 1)",
            [],
        )
        .unwrap();
    }

    /// `full_text` is not in the FTS index, but a row whose full output changed
    /// is still not an unchanged row.
    #[test]
    fn a_change_to_full_output_alone_replaces_the_row() {
        use crate::model::{ToolEvent, ToolSummary};
        let mut conn = Connection::open_in_memory().unwrap();
        create_cache_schema(&conn).unwrap();
        let session = |output: &str| Session {
            id: "full-change".into(),
            tool: "codex",
            path: "/full-change.jsonl".into(),
            project: "/repo".into(),
            started: None,
            ended: None,
            title: "full output change".into(),
            subagent: false,
            messages: vec![Message {
                role: Role::Tool,
                text: "stable tool summary".into(),
                ts: None,
                tool: Some(ToolEvent::Summary(ToolSummary {
                    name: "Bash".into(),
                    args: serde_json::json!({}),
                    output: Some(output.into()),
                    is_error: Some(false),
                    lines: Some(1),
                })),
            }],
            touched: Vec::new(),
            edits: Vec::new(),
        };
        for output in ["old full output", "new full output"] {
            let tx = conn.transaction().unwrap();
            index_one(
                &tx,
                &session(output),
                "/full-change.jsonl",
                1,
                1,
                ToolOutputMode::Full,
            )
            .unwrap();
            tx.commit().unwrap();
        }
        let full_text: Option<String> = conn
            .query_row(
                "SELECT full_text FROM messages WHERE session_id = 'full-change'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(full_text.as_deref(), Some("new full output"));
    }

    /// "Recent" is about activity. Ordering by when a session STARTED put one
    /// resumed every day for three months below everything begun this week -
    /// on the machine this was found, eleven sessions active in the last day
    /// were buried that way, including the one asking.
    #[test]
    fn recent_orders_by_last_activity_not_by_start() {
        let c = Connection::open_in_memory().unwrap();
        create_cache_schema(&c).unwrap();
        for (id, started, ended) in [
            ("resumed", "2026-06-01T00:00:00Z", "2026-09-30T01:00:00Z"),
            ("fresh", "2026-09-20T00:00:00Z", "2026-09-20T01:00:00Z"),
        ] {
            c.execute(
                "INSERT INTO files(path, mtime, size, session_id, tool, started, ended, msg_count, kind)
                 VALUES(?1, 0, 0, ?1, 'codex', ?2, ?3, 1, 'main')",
                rusqlite::params![id, started, ended],
            )
            .unwrap();
        }
        let rows = recent(&c, 10, None, None, None, false).unwrap();
        let ids: Vec<&str> = rows.iter().map(|r| r.session_id.as_str()).collect();
        assert_eq!(ids, ["resumed", "fresh"]);
        assert_eq!(rows[0].last_active.as_deref(), Some("2026-09-30T01:00:00Z"));
        assert_eq!(rows[0].started.as_deref(), Some("2026-06-01T00:00:00Z"));
    }

    /// The point of `sync_with`: an embedding program indexes its own sessions
    /// with its own adapter, which is in no built-in registry.
    #[test]
    fn sync_with_indexes_a_session_from_a_supplied_adapter() {
        let mut c = Connection::open_in_memory().unwrap();
        create_cache_schema(&c).unwrap();

        let adapters: Vec<Box<dyn Adapter>> = vec![Box::new(FakeStore {
            keys: vec![("/data/one/sess-a".to_string(), 42)],
            scope: Some("/data/one/".to_string()),
        })];
        sync_with(&mut c, &adapters, None).unwrap();

        let rows = recent(&c, 10, Some("mjolnir"), None, None, false).unwrap();
        assert_eq!(rows.len(), 1, "the supplied adapter's session was indexed");
        assert_eq!(rows[0].session_id, "sess-a");
        assert_eq!(rows[0].title, "a restored session");
        assert_eq!(rows[0].msg_count, 1);
        assert!(!rows[0].archived, "a listed session stays live");
    }

    struct ProgressAdapter {
        root: PathBuf,
        shared: bool,
    }

    impl Adapter for ProgressAdapter {
        fn name(&self) -> &'static str {
            "mjolnir"
        }
        fn root(&self) -> Option<PathBuf> {
            Some(self.root.clone())
        }
        fn discover(&self) -> Discovered {
            Discovered {
                files: ["good", "bad"].iter().map(|n| self.root.join(n)).collect(),
                had_error: false,
            }
        }
        fn parse(&self, path: &Path) -> Result<Session> {
            let key = path.to_string_lossy();
            if key.ends_with("bad") {
                anyhow::bail!("intentional parse failure")
            }
            let mut session = FakeStore {
                keys: vec![],
                scope: None,
            }
            .parse_key(&key)?;
            session.id = key.into_owned();
            Ok(session)
        }
        fn store(&self) -> Option<Store> {
            self.shared.then(|| Store {
                keys: ["good", "bad", "old"]
                    .iter()
                    .map(|n| {
                        (
                            self.root.join(n).to_string_lossy().into_owned(),
                            if *n == "old" { 1 } else { 20 },
                        )
                    })
                    .collect(),
                files: vec![],
                had_error: false,
            })
        }
        fn parse_key(&self, key: &str) -> Result<Session> {
            self.parse(Path::new(key))
        }
        fn reconcile_scope(&self) -> Option<String> {
            Some(format!("{}/", self.root.display()))
        }
    }

    #[test]
    fn progress_covers_shared_and_file_sessions_and_skips() {
        let dir = tempfile::tempdir().unwrap();
        let shared = dir.path().join("shared");
        let files = dir.path().join("files");
        std::fs::create_dir_all(&shared).unwrap();
        std::fs::create_dir_all(&files).unwrap();
        for name in ["good", "bad"] {
            std::fs::write(files.join(name), "session").unwrap();
        }
        let adapters: Vec<Box<dyn Adapter>> = vec![
            Box::new(ProgressAdapter {
                root: shared,
                shared: true,
            }),
            Box::new(ProgressAdapter {
                root: files,
                shared: false,
            }),
        ];
        let mut c = Connection::open_in_memory().unwrap();
        create_cache_schema(&c).unwrap();
        let collect = |c: &mut Connection| {
            let mut reports = Vec::new();
            sync_with_progress(c, &adapters, Some(10), &mut |p| {
                assert_eq!(p.tool, "mjolnir");
                reports.push((p.adapter, p.adapters, p.done, p.total))
            })
            .unwrap();
            reports
        };
        assert_eq!(
            collect(&mut c),
            [
                (1, 2, 0, None),
                (1, 2, 0, Some(2)),
                (1, 2, 1, Some(2)),
                (1, 2, 2, Some(2)),
                (2, 2, 0, None),
                (2, 2, 0, Some(2)),
                (2, 2, 1, Some(2)),
                (2, 2, 2, Some(2)),
            ]
        );
        // Successful unchanged sessions are skipped; failures are retried.
        assert_eq!(
            collect(&mut c),
            [
                (1, 2, 0, None),
                (1, 2, 0, Some(1)),
                (1, 2, 1, Some(1)),
                (2, 2, 0, None),
                (2, 2, 0, Some(1)),
                (2, 2, 1, Some(1)),
            ]
        );
        let count: i64 = c
            .query_row("SELECT count(*) FROM files", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 2);
    }

    #[test]
    fn progress_reports_empty_adapters_and_empty_list() {
        let mut c = Connection::open_in_memory().unwrap();
        create_cache_schema(&c).unwrap();
        let adapters: Vec<Box<dyn Adapter>> = vec![Box::new(FakeStore {
            keys: vec![],
            scope: None,
        })];
        let mut reports = Vec::new();
        sync_with_progress(&mut c, &adapters, None, &mut |p| {
            reports.push((p.done, p.total))
        })
        .unwrap();
        assert_eq!(reports, [(0, None), (0, Some(0))]);
        reports.clear();
        sync_with_progress(&mut c, &[], None, &mut |p| reports.push((p.done, p.total))).unwrap();
        assert!(reports.is_empty());
    }

    /// A row whose tool only an embedder's adapter knows still shows that
    /// tool's name, rather than the "unknown" the registry lookup used to give.
    #[test]
    fn a_session_keeps_its_own_tool_name_when_no_adapter_is_registered() {
        let mut c = Connection::open_in_memory().unwrap();
        create_cache_schema(&c).unwrap();

        let adapters: Vec<Box<dyn Adapter>> = vec![Box::new(FakeStore {
            keys: vec![("/data/one/sess-a".to_string(), 42)],
            scope: Some("/data/one/".to_string()),
        })];
        sync_with(&mut c, &adapters, None).unwrap();

        let rows = recent(&c, 10, Some("mjolnir"), None, None, false).unwrap();
        assert!(
            crate::adapters::by_name("mjolnir").is_none(),
            "the built-in registry must not know this tool, or the test proves nothing"
        );
        let session = session_from_index(&c, &rows[0]).unwrap();
        assert_eq!(session.tool, "mjolnir");
    }

    /// The interner hands back one leaked string per name, however often it is
    /// asked, so the leak is bounded by the number of tool names.
    #[test]
    fn interning_a_tool_name_twice_yields_the_same_string() {
        let first = interned_tool("a-tool-no-adapter-knows");
        let second = interned_tool(&String::from("a-tool-no-adapter-knows"));
        assert_eq!(first, "a-tool-no-adapter-knows");
        assert!(std::ptr::eq(first, second));
    }
}

#[cfg(test)]
mod tool_output_tests {
    use super::*;
    use crate::model::{Message, Role, Session, ToolEvent, ToolSummary};
    use std::cell::Cell;
    use std::rc::Rc;

    const OUTPUT: &str = "fulloutputneedle: private tool result\nsecond diagnostic";

    fn tool_session(id: &str, path: &str) -> Session {
        Session {
            id: id.into(),
            tool: "codex",
            path: path.into(),
            project: "/project".into(),
            started: None,
            ended: None,
            title: "tool output test".into(),
            subagent: false,
            messages: vec![Message {
                role: Role::Tool,
                text: "→ Bash(cargo test) ⇒ ok · 2 lines".into(),
                ts: None,
                tool: Some(ToolEvent::Summary(ToolSummary {
                    name: "Bash".into(),
                    args: serde_json::json!({"command": "cargo test"}),
                    output: Some(OUTPUT.into()),
                    is_error: Some(false),
                    lines: Some(2),
                })),
            }],
            touched: Vec::new(),
            edits: Vec::new(),
        }
    }

    fn insert_tool_session(conn: &mut Connection, id: &str, path: &str) {
        let session = tool_session(id, path);
        let tx = conn.transaction().unwrap();
        index_one(
            &tx,
            &session,
            path,
            123,
            456,
            tool_output_mode(&tx).unwrap(),
        )
        .unwrap();
        tx.commit().unwrap();
    }

    #[test]
    fn full_mode_archives_and_rehydrates_output_without_adding_it_to_fts() {
        let mut conn = Connection::open_in_memory().unwrap();
        create_cache_schema(&conn).unwrap();
        assert!(set_tool_output_mode(&conn, ToolOutputMode::Full).unwrap());
        assert_eq!(tool_output_mode(&conn).unwrap(), ToolOutputMode::Full);
        insert_tool_session(&mut conn, "full-session", "/gone/full-session.jsonl");

        let stored: String = conn
            .query_row(
                "SELECT full_text FROM messages WHERE session_id = 'full-session'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(stored, OUTPUT);
        let fts_hits: i64 = conn
            .query_row(
                "SELECT count(*) FROM msgs WHERE msgs MATCH 'fulloutputneedle'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(fts_hits, 0, "full output must not be indexed by FTS");

        archive_session(&conn, "/gone/full-session.jsonl", "full-session").unwrap();
        let transcript: String = conn
            .query_row(
                "SELECT transcript FROM archive WHERE session_id = 'full-session'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let archived = decode_archive_transcript(&transcript).unwrap();
        assert_eq!(archived[0].full_text.as_deref(), Some(OUTPUT));

        // Rehydrate is the archive path used after a schema rebuild.
        rehydrate_archive(&conn).unwrap();
        let row = resolve(&conn, "full-session").unwrap().remove(0);
        let session = session_from_index(&conn, &row).unwrap();
        let stored_output = match session.messages[0].tool.as_ref().unwrap() {
            ToolEvent::Summary(summary) => summary.output.as_deref(),
            ToolEvent::Part(_) => panic!("indexed output must be a summary"),
        };
        assert_eq!(stored_output, Some(OUTPUT));
    }

    #[test]
    fn fresh_index_defaults_to_summary_mode() {
        let conn = Connection::open_in_memory().unwrap();
        create_cache_schema(&conn).unwrap();
        assert_eq!(tool_output_mode(&conn).unwrap(), ToolOutputMode::Summary);
    }

    #[test]
    fn summary_mode_preserves_archived_output_and_full_mode_marks_live_rows_stale() {
        let mut conn = Connection::open_in_memory().unwrap();
        create_cache_schema(&conn).unwrap();
        assert!(set_tool_output_mode(&conn, ToolOutputMode::Full).unwrap());
        insert_tool_session(&mut conn, "archived", "/gone/archived.jsonl");
        insert_tool_session(&mut conn, "live", "/live/live.jsonl");
        archive_session(&conn, "/gone/archived.jsonl", "archived").unwrap();

        assert!(set_tool_output_mode(&conn, ToolOutputMode::Summary).unwrap());
        assert_eq!(tool_output_mode(&conn).unwrap(), ToolOutputMode::Summary);
        let live_output: Option<String> = conn
            .query_row(
                "SELECT full_text FROM messages WHERE session_id = 'live'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(live_output, None, "live output is cleared");
        let archived_output: Option<String> = conn
            .query_row(
                "SELECT full_text FROM messages WHERE session_id = 'archived'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(archived_output.as_deref(), Some(OUTPUT));
        let transcript: String = conn
            .query_row(
                "SELECT transcript FROM archive WHERE session_id = 'archived'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(transcript.contains("fulloutputneedle"));
        let archived_messages = decode_archive_transcript(&transcript).unwrap();
        assert_eq!(archived_messages[0].full_text.as_deref(), Some(OUTPUT));
        let archived_token_before_rehydrate: (i64, i64) = conn
            .query_row(
                "SELECT mtime, size FROM files WHERE session_id = 'archived'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(archived_token_before_rehydrate, (123, 456));

        // Rehydrating after a schema rebuild preserves the archived copy in
        // messages as well, so indexed readers can still return --full output.
        rehydrate_archive(&conn).unwrap();
        let rehydrated_output: Option<String> = conn
            .query_row(
                "SELECT full_text FROM messages WHERE session_id = 'archived'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(rehydrated_output.as_deref(), Some(OUTPUT));
        let archived_row = resolve(&conn, "archived").unwrap().remove(0);
        let archived_session = session_from_index(&conn, &archived_row).unwrap();
        let shown_output = match archived_session.messages[0].tool.as_ref().unwrap() {
            ToolEvent::Summary(summary) => summary.output.as_deref(),
            ToolEvent::Part(_) => panic!("indexed output must be a summary"),
        };
        assert_eq!(shown_output, Some(OUTPUT));

        // Newly indexed sessions follow the changed mode.
        insert_tool_session(&mut conn, "summary-new", "/live/summary-new.jsonl");
        let new_output: Option<String> = conn
            .query_row(
                "SELECT full_text FROM messages WHERE session_id = 'summary-new'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(new_output, None);
        archive_session(&conn, "/live/summary-new.jsonl", "summary-new").unwrap();
        let new_archive: String = conn
            .query_row(
                "SELECT transcript FROM archive WHERE session_id = 'summary-new'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let archived_messages = decode_archive_transcript(&new_archive).unwrap();
        assert_eq!(archived_messages.len(), 1);
        assert_eq!(
            archived_messages[0].text,
            "→ Bash(cargo test) ⇒ ok · 2 lines"
        );
        assert_eq!(archived_messages[0].full_text, None);
        assert!(!new_archive.contains("fulloutputneedle"));

        assert!(set_tool_output_mode(&conn, ToolOutputMode::Full).unwrap());
        let token: (i64, i64) = conn
            .query_row(
                "SELECT mtime, size FROM files WHERE session_id = 'live'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(token, (-1, -1), "live row must be reparsed on next sync");
        let archived_token: (i64, i64, Option<String>) = conn
            .query_row(
                "SELECT mtime, size, archived_at FROM files WHERE session_id = 'archived'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!((archived_token.0, archived_token.1), (0, 0));
        assert!(archived_token.2.is_some(), "archived row stays archived");
        let archived_output_after_full: Option<String> = conn
            .query_row(
                "SELECT full_text FROM messages WHERE session_id = 'archived'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            archived_output_after_full.as_deref(),
            Some(OUTPUT),
            "archived rows keep their prior contents"
        );
    }

    struct CountedStore {
        parses: Rc<Cell<usize>>,
    }

    impl Adapter for CountedStore {
        fn name(&self) -> &'static str {
            "tool-output-sync-test"
        }

        fn root(&self) -> Option<PathBuf> {
            std::env::current_dir().ok()
        }

        fn discover(&self) -> crate::adapters::Discovered {
            Vec::new().into()
        }

        fn parse(&self, _path: &std::path::Path) -> Result<Session> {
            anyhow::bail!("shared-store adapter")
        }

        fn store(&self) -> Option<crate::adapters::Store> {
            Some(crate::adapters::Store {
                keys: vec![("/store/forced-session".into(), 42)],
                files: Vec::new(),
                had_error: false,
            })
        }

        fn parse_key(&self, key: &str) -> Result<Session> {
            self.parses.set(self.parses.get() + 1);
            Ok(tool_session("forced-session", key))
        }
    }

    #[test]
    fn enabling_full_reparses_stale_sessions_during_a_bounded_sync() {
        let mut conn = Connection::open_in_memory().unwrap();
        create_cache_schema(&conn).unwrap();
        let parses = Rc::new(Cell::new(0));
        let adapters: Vec<Box<dyn Adapter>> = vec![Box::new(CountedStore {
            parses: Rc::clone(&parses),
        })];
        sync_with(&mut conn, &adapters, None).unwrap();
        assert_eq!(parses.get(), 1);

        set_tool_output_mode(&conn, ToolOutputMode::Summary).unwrap();
        set_tool_output_mode(&conn, ToolOutputMode::Full).unwrap();
        sync_with(&mut conn, &adapters, Some(i64::MAX)).unwrap();

        assert_eq!(parses.get(), 2, "forced sync re-parses despite its cutoff");
        let full_text: Option<String> = conn
            .query_row(
                "SELECT full_text FROM messages WHERE session_id = 'forced-session'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(full_text.as_deref(), Some(OUTPUT));
    }
}

#[cfg(test)]
mod separator_tests {
    use super::*;

    /// What each path lookup finds for `q`: sessions_for_file, edits_for,
    /// edits_for_session, sessions_touching, touched_paths_matching.
    fn found(c: &Connection, sid: &str, q: &str) -> [bool; 5] {
        [
            sessions_for_file(c, q, 10)
                .unwrap()
                .iter()
                .any(|(s, _)| s.session_id == sid),
            edits_for(c, q, 10)
                .unwrap()
                .iter()
                .any(|e| e.session_id == sid),
            !edits_for_session(c, sid, q, 10).unwrap().is_empty(),
            sessions_touching(c, q)
                .unwrap()
                .iter()
                .any(|s| s.session_id == sid),
            !touched_paths_matching(c, sid, q).unwrap().is_empty(),
        ]
    }

    /// A Windows tool records `D:\p\src\a.rs` or `D:/p/src/b.rs`, and Codex a
    /// path relative to its folder. `\` cannot be part of a name on Windows,
    /// so there a path typed with either separator finds them; elsewhere `\`
    /// is an ordinary character and only the stored spelling matches it.
    #[test]
    fn a_windows_path_is_found_by_either_separator() {
        let c = Connection::open_in_memory().unwrap();
        create_cache_schema(&c).unwrap();
        for (sid, project, path) in [
            ("s1", r"D:\p", r"D:\p\src\a.rs"),
            ("s1", r"D:\p", "D:/p/src/b.rs"),
            ("s2", r"D:\q", "src/c.rs"),
        ] {
            c.execute(
                "INSERT OR IGNORE INTO files(path, mtime, size, session_id, tool, project, title,
                                             started, ended, msg_count, kind)
                 VALUES (?1, 0, 0, ?1, 'claude-code', ?2, 't', '2026-10-01T10:00:00Z',
                         '2026-10-01T11:00:00Z', 1, 'main')",
                [sid, project],
            )
            .unwrap();
            c.execute(
                "INSERT INTO touched(session_id, path) VALUES (?1, ?2)",
                [sid, path],
            )
            .unwrap();
            c.execute(
                "INSERT INTO edits(session_id, path, kind, ts, snippet)
                 VALUES (?1, ?2, 'edit', '2026-10-01T10:30:00Z', 'x')",
                [sid, path],
            )
            .unwrap();
        }
        let windows = cfg!(windows);
        let cases: &[(&str, &str, bool)] = &[
            ("s1", r"D:\p\src\a.rs", true),
            ("s1", "D:/p/src/a.rs", windows),
            ("s1", r"src\a.rs", windows),
            ("s1", "src/a.rs", windows),
            ("s1", r".\src\a.rs", windows),
            ("s1", "a.rs", windows),
            ("s1", r"p\src\a.rs", windows),
            ("s1", r"D:\p\src\b.rs", windows),
            ("s1", r"src\b.rs", windows),
            ("s1", "src/b.rs", true),
            ("s1", "b.rs", true),
            // not a whole name, another folder, another drive
            ("s1", r"rc\a.rs", false),
            ("s1", r"x\a.rs", false),
            ("s1", r"E:\p\src\a.rs", false),
        ];
        for &(sid, q, want) in cases {
            assert_eq!(found(&c, sid, q), [want; 5], "{q}");
        }
        // A relative stored path is read against its session's folder when the
        // query is a full path (edits_for and sessions_touching match by name).
        let c2 = [true, true, true, true, true];
        assert_eq!(found(&c, "s2", r"src\c.rs"), [windows; 5]);
        if windows {
            assert_eq!(found(&c, "s2", r"D:\q\src\c.rs"), c2);
            assert_eq!(
                found(&c, "s2", r"D:\other\src\c.rs"),
                [false, true, false, true, true]
            );
        }
    }
}

#[cfg(test)]
mod empty_archive_tests {
    use super::*;

    /// The deletes run under the write lock after the scan; a session a sync
    /// restored, or the user tagged, in between is kept.
    #[test]
    fn a_session_restored_or_tagged_after_the_scan_is_kept() {
        let c = Connection::open_in_memory().unwrap();
        create_meta_schema(&c).unwrap();
        create_cache_schema(&c).unwrap();
        for sid in ["empty", "restored", "tagged"] {
            c.execute(
                "INSERT INTO files(path, mtime, size, session_id, tool, project, title, msg_count,
                                   kind, archived_at)
                 VALUES (?1, 0, 0, ?1, 'claude-code', 'wf_1', 't', 0, 'sub', '2026-10-02')",
                [sid],
            )
            .unwrap();
            c.execute(
                "INSERT INTO archive(session_id, path, mtime, size, tool, project, title,
                                     msg_count, kind, transcript, touched, archived_at)
                 VALUES (?1, ?1, 0, 0, 'claude-code', 'wf_1', 't', 0, 'sub', '[]', '[]',
                         '2026-10-02')",
                [sid],
            )
            .unwrap();
        }
        let sids = empty_archive_candidates(&c, 0, i64::MAX).unwrap();
        assert_eq!(sids, ["empty", "restored", "tagged"]);

        c.execute_batch(
            "UPDATE files SET archived_at = NULL WHERE session_id = 'restored';
             INSERT INTO messages(session_id, role, text) VALUES ('restored', 'user', 'hi');
             INSERT INTO tags(session_id, tag) VALUES ('tagged', 'keep');",
        )
        .unwrap();
        drop_still_empty(&c, "empty_archive_upto", i64::MAX, &sids).unwrap();

        let left = |table: &str| -> Vec<String> {
            c.prepare(&format!(
                "SELECT session_id FROM {table} ORDER BY session_id"
            ))
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
        };
        assert_eq!(left("files"), ["restored", "tagged"]);
        assert_eq!(left("archive"), ["restored", "tagged"]);
    }
}
