//! Aider adapter: read-only index of per-repo `.aider.chat.history.md`.
//! One file accumulates many runs (one per aider launch) delimited by
//! `# aider chat started at` headers. Markdown-derived, so roles are
//! reconstructed from line prefixes (lower fidelity than the JSONL adapters);
//! an assistant `#### ` heading or `> ` blockquote is a known misclassification.
//! No per-message timestamps; `started` is the run header (local time, assumed
//! UTC). Reads are size-capped; discovery is bounded, and says only when a
//! folder kept it waiting.

use crate::adapters::{redacted_first_line, Adapter, Store};
use crate::model::{Message, Role, Session};
use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use walkdir::WalkDir;

struct Run {
    started: Option<DateTime<Utc>>,
    body: String,
}

/// Parse aider's header timestamp `%Y-%m-%d %H:%M:%S` (local naive, no tz) and
/// assume UTC. `parse_ts` in mod.rs is RFC3339-only and returns None for these.
fn parse_aider_ts(s: &str) -> Option<DateTime<Utc>> {
    chrono::NaiveDateTime::parse_from_str(s.trim(), "%Y-%m-%d %H:%M:%S")
        .ok()
        .map(|n| DateTime::<Utc>::from_naive_utc_and_offset(n, Utc))
}

/// Split a history file into runs on the `# aider chat started at ` header (the
/// only single-`#` line aider writes). Bytes before the first header belong to
/// no run and are dropped. A header with no body keeps its slot, so positional
/// run indices never renumber when new runs are appended.
fn split_runs(content: &str) -> Vec<Run> {
    let mut runs: Vec<Run> = Vec::new();
    let mut cur: Option<Run> = None;
    for line in content.lines() {
        if let Some(ts) = line.strip_prefix("# aider chat started at ") {
            if let Some(r) = cur.take() {
                runs.push(r);
            }
            cur = Some(Run {
                started: parse_aider_ts(ts),
                body: String::new(),
            });
        } else if let Some(r) = cur.as_mut() {
            r.body.push_str(line);
            r.body.push('\n');
        }
        // lines before the first header (cur == None) are dropped
    }
    if let Some(r) = cur.take() {
        runs.push(r);
    }
    runs
}

fn push_unique(v: &mut Vec<String>, s: &str) {
    let s = s.trim().to_string();
    if !s.is_empty() && !v.contains(&s) {
        v.push(s);
    }
}

fn flush(messages: &mut Vec<Message>, role: Option<Role>, buf: &mut Vec<String>) {
    if let Some(role) = role {
        let text = buf.join("\n").trim().to_string();
        // Keep empty user turns (aider writes `#### ` for empty input); drop
        // empty assistant/tool noise.
        if !text.is_empty() || role == Role::User {
            messages.push(Message {
                role,
                text,
                ts: None,
                tool: None,
            });
        }
    }
    buf.clear();
}

/// Reconstruct turns from one run body. `#### ` = user, `> ` = tool (every aider
/// tool/warning/error line is blockquoted), blank lines continue the current
/// turn, everything else is assistant (the default container). Edited files come
/// from `> Applied edit to` / `> Creating empty file` (relative paths). Known
/// limitation: an assistant `#### ` heading or `> ` blockquote is misclassified.
fn parse_turns(body: &str) -> (Vec<Message>, Vec<String>) {
    let mut messages: Vec<Message> = Vec::new();
    let mut touched: Vec<String> = Vec::new();
    let mut cur_role: Option<Role> = None;
    let mut buf: Vec<String> = Vec::new();

    for raw in body.lines() {
        let (line_role, content): (Option<Role>, String) =
            if let Some(r) = raw.strip_prefix("#### ") {
                (Some(Role::User), r.trim_end().to_string())
            } else if raw == "####" {
                (Some(Role::User), String::new())
            } else if let Some(r) = raw.strip_prefix("> ") {
                if let Some(p) = r.strip_prefix("Applied edit to ") {
                    push_unique(&mut touched, p);
                } else if let Some(p) = r.strip_prefix("Creating empty file ") {
                    push_unique(&mut touched, p);
                }
                (Some(Role::Tool), r.to_string())
            } else if raw == ">" {
                (Some(Role::Tool), String::new())
            } else if raw.trim().is_empty() {
                (None, String::new()) // blank: continue the current turn
            } else {
                (Some(Role::Assistant), raw.to_string())
            };

        match line_role {
            Some(role) => {
                if cur_role != Some(role) {
                    flush(&mut messages, cur_role, &mut buf);
                    cur_role = Some(role);
                }
                buf.push(content);
            }
            None => {
                if cur_role.is_some() {
                    buf.push(String::new());
                }
            }
        }
    }
    flush(&mut messages, cur_role, &mut buf);
    (messages, touched)
}

const HISTORY_FILE: &str = ".aider.chat.history.md";
const MAX_DEPTH: usize = 4;
const MAX_DIRS: usize = 50_000;
const MAX_FILES: usize = 5_000;
const WALK_BUDGET: Duration = Duration::from_secs(2);
const SKIP_DIRS: &[&str] = &[
    ".git",
    "node_modules",
    "target",
    ".cache",
    "Library",
    "go",
    ".cargo",
    ".rustup",
    ".npm",
    ".pnpm-store",
    ".gradle",
    ".m2",
    "vendor",
    "dist",
    "build",
    ".venv",
    "venv",
    "__pycache__",
    ".svn",
    ".hg",
];

/// Folders directly under home that macOS guards.
#[derive(Clone, Copy, Default)]
struct Guarded {
    /// Not looked at. walkdir 3 does not open what `filter_entry` leaves out; 2 did.
    left_out: &'static [&'static str],
    /// Opened after everything else.
    last: &'static [&'static str],
}

/// No code lives in Photos via Pictures, Media Library via Music, Movies and the
/// Trash, so the default walk never raises a dialog for one of them. Desktop,
/// Documents and Downloads are walked: projects live there, and since macOS
/// binaries are signed with one stable identity, the grant given once outlives
/// upgrades at the same install path. But until somebody answers, the one that is
/// opened keeps the walk waiting, so all the others come before.
const MACOS_GUARDED: Guarded = Guarded {
    left_out: &["Pictures", "Movies", "Music", ".Trash"],
    last: &["Desktop", "Documents", "Downloads"],
};

/// What is guarded for these roots: only on macOS, and only for the default walk
/// of home - roots the user listed in SESSIONWIKI_AIDER_ROOTS are walked as given.
fn guarded_dirs() -> Guarded {
    if cfg!(target_os = "macos") && std::env::var_os("SESSIONWIKI_AIDER_ROOTS").is_none() {
        MACOS_GUARDED
    } else {
        Guarded::default()
    }
}

fn aider_roots() -> Vec<PathBuf> {
    if let Some(v) = std::env::var_os("SESSIONWIKI_AIDER_ROOTS") {
        return std::env::split_paths(&v)
            .filter_map(|p| std::fs::canonicalize(p).ok())
            .collect();
    }
    // Default: a bounded, capped walk of the home directory (NOT unbounded - the
    // depth/dir/file/time caps below keep it cheap; an over-cap sets had_error).
    dirs::home_dir().into_iter().collect()
}

fn is_skipped(entry: &walkdir::DirEntry) -> bool {
    entry.file_type().is_dir()
        && entry
            .file_name()
            .to_str()
            .is_some_and(|n| SKIP_DIRS.contains(&n))
}

/// What a walk comes upon.
enum Found {
    /// It opens this folder next, unless it is too deep.
    Folder(PathBuf),
    History(PathBuf),
    /// Something could not be read, for want of a permission for example.
    Unread,
}

/// Look for histories under `roots` until `found` returns false.
fn walk(roots: &[PathBuf], guarded: Guarded, found: &dyn Fn(Found) -> bool) {
    let last = roots
        .iter()
        .flat_map(|root| guarded.last.iter().map(move |name| root.join(name)))
        .filter(|folder| match folder.symlink_metadata() {
            Ok(meta) => meta.is_dir(),
            // Of any other error the walk says that it could not read it.
            Err(e) => e.kind() != std::io::ErrorKind::NotFound,
        });
    let all = roots.iter().map(|root| (root.clone(), MAX_DEPTH));
    for (root, max_depth) in all.chain(last.map(|folder| (folder, MAX_DEPTH - 1))) {
        let is_guarded = |e: &walkdir::DirEntry| {
            max_depth == MAX_DEPTH
                && e.depth() == 1
                && e.file_type().is_dir()
                && e.file_name()
                    .to_str()
                    .is_some_and(|n| guarded.left_out.contains(&n) || guarded.last.contains(&n))
        };
        let walker = WalkDir::new(root)
            .max_depth(max_depth)
            .follow_links(false) // never escape via symlinks (first walk over user space)
            .into_iter()
            .filter_entry(|e| !(is_skipped(e) || is_guarded(e)));
        for entry in walker {
            let go_on = match entry {
                Ok(e) if e.file_type().is_dir() => found(Found::Folder(e.into_path())),
                Ok(e) if e.file_name() == HISTORY_FILE => found(Found::History(e.into_path())),
                Ok(_) => true,
                Err(_) => found(Found::Unread),
            };
            if !go_on {
                return;
            }
        }
    }
}

/// What came of a walk in the time it had.
#[derive(Debug, Default, PartialEq)]
struct Walked {
    files: Vec<PathBuf>,
    /// Not everything was looked at.
    partial: bool,
    /// The folder that the walk was still waiting for at the end.
    waits_for: Option<PathBuf>,
}

/// How far a walk has come.
#[derive(Default)]
struct Progress {
    files: Vec<PathBuf>,
    partial: bool,
    folders: usize,
    /// The last folder, and when it was found.
    current: Option<(PathBuf, Instant)>,
    /// Nobody waits for it any more, or it has found too much.
    ended: bool,
}

impl Progress {
    /// Whether to go on.
    fn add(&mut self, what: Found) -> bool {
        if self.ended {
            return false;
        }
        match what {
            Found::Folder(folder) => {
                self.current = Some((folder, Instant::now()));
                self.folders += 1;
            }
            Found::History(file) => self.files.push(file),
            Found::Unread => self.partial = true,
        }
        if self.folders > MAX_DIRS || self.files.len() > MAX_FILES {
            (self.ended, self.partial) = (true, true);
        }
        !self.ended
    }
}

/// Do `walk` in a thread of its own, for no longer than `budget`. To open a folder can take for
/// ever: macOS keeps the call waiting until somebody answers whether that is allowed, and a
/// network drive until it is back. Nobody else could sync meanwhile.
///
/// A thread that waits cannot be ended. `waiting` has it, and there is no other walk before it
/// is through.
fn walk_within(
    budget: Duration,
    waiting: &Mutex<Option<JoinHandle<()>>>,
    walk: impl FnOnce(&dyn Fn(Found) -> bool) + Send + 'static,
) -> Walked {
    let nothing = Walked {
        partial: true,
        ..Default::default()
    };
    let mut waiting = waiting.lock().unwrap_or_else(PoisonError::into_inner);
    if waiting.as_ref().is_some_and(|walker| !walker.is_finished()) {
        return nothing;
    }
    let progress = Arc::new(Mutex::new(Progress::default()));
    // Nothing is sent. It is closed when the thread ends, in whatever way.
    let (open, closed) = mpsc::channel::<()>();
    let of_walk = Arc::clone(&progress);
    let walker = std::thread::Builder::new().spawn(move || {
        let _open = open;
        walk(&|what| {
            let mut progress = of_walk.lock().unwrap_or_else(PoisonError::into_inner);
            progress.add(what)
        });
    });
    let Ok(walker) = walker else {
        return nothing;
    };
    let in_time = closed.recv_timeout(budget) != Err(mpsc::RecvTimeoutError::Timeout);
    let mut progress = progress.lock().unwrap_or_else(PoisonError::into_inner);
    progress.ended = true;
    let mut walked = Walked {
        files: std::mem::take(&mut progress.files),
        partial: progress.partial || !in_time,
        waits_for: None,
    };
    if in_time {
        walked.partial |= walker.join().is_err();
    } else {
        // A large home takes that long as well, but there is always another folder in it.
        let last = progress.current.take();
        walked.waits_for = last
            .filter(|(_, at)| at.elapsed() >= budget / 2)
            .map(|(folder, _)| folder);
        *waiting = Some(walker);
    }
    walked
}

/// Find `.aider.chat.history.md` files under `roots`, bounded and reading
/// nothing but matching files. Returns (files, had_error). `had_error` is set on
/// ANY cap-hit or walk error so the indexer skips deletion reconciliation on a
/// partial result (the only safe guard for this rootless adapter).
fn discover_history(roots: &[PathBuf], guarded: Guarded) -> (Vec<PathBuf>, bool) {
    static WAITING: Mutex<Option<JoinHandle<()>>> = Mutex::new(None);
    let roots = roots.to_vec();
    let walked = walk_within(WALK_BUDGET, &WAITING, move |found| {
        walk(&roots, guarded, found)
    });
    if let Some(folder) = &walked.waits_for {
        let asks = if cfg!(target_os = "macos") {
            " macOS may be asking on the screen whether sessionwiki may read it."
        } else {
            ""
        };
        eprintln!(
            "[aider] {} does not open, so no history was looked for in it and after it.{asks} \
             SESSIONWIKI_AIDER_ROOTS can name the folders to look in instead.",
            folder.display()
        );
    }
    (walked.files, walked.partial)
}

/// U+001F, matching the shared-store key separator used by the OpenCode adapter,
/// so display rendering stays uniform. Never appears in a path.
const KEY_SEP: char = '\u{1f}';

fn make_key(path: &str, idx: usize) -> String {
    format!("{path}{KEY_SEP}{idx}")
}

/// Render a store key as `<path>#<idx>` for human/`show`/web output.
fn display_path(key: &str) -> String {
    match key.split_once(KEY_SEP) {
        Some((p, i)) => format!("{p}#{i}"),
        None => key.to_string(),
    }
}

fn title_from(messages: &[Message]) -> String {
    messages
        .iter()
        .find(|m| m.role == Role::User && !m.text.trim().is_empty())
        .map(|m| redacted_first_line(m.text.trim(), 80))
        .unwrap_or_default()
}

/// Assemble one already-split run into a Session.
fn session_from_run(path: &Path, idx: usize, run: &Run) -> Result<Session> {
    let (messages, touched) = parse_turns(&run.body);
    let key = make_key(&path.to_string_lossy(), idx);
    let project = path
        .parent()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    Ok(Session {
        id: crate::util::short_id(&key),
        tool: "aider",
        path: std::path::PathBuf::from(display_path(&key)),
        project,
        started: run.started,
        ended: None,
        title: title_from(&messages),
        subagent: false,
        messages,
        touched,
        edits: Vec::new(),
    })
}

/// Read a history file, split it, and assemble the run at `idx` into a Session.
/// The indexer goes through the cached `parse_key` path instead; this direct
/// road is for tests.
#[cfg(test)]
fn build_session(path: &Path, idx: usize) -> Result<Session> {
    let content = crate::util::read_to_string_capped(path)
        .with_context(|| format!("read {}", path.display()))?;
    let runs = split_runs(&content);
    let run = runs
        .get(idx)
        .with_context(|| format!("no run {idx} in {}", path.display()))?;
    session_from_run(path, idx, run)
}

/// The last split history file, so indexing N runs of one file costs one read
/// and one split instead of N (the indexer asks for a file's runs one key at a
/// time, consecutively - re-reading the whole file per run made a long history
/// O(runs^2)). Keyed by (path, mtime): any rewrite invalidates it.
struct RunCache {
    path: PathBuf,
    mtime_ms: i64,
    runs: Vec<Run>,
}

#[derive(Default)]
pub struct Aider {
    cache: std::sync::Mutex<Option<RunCache>>,
}

impl Adapter for Aider {
    fn name(&self) -> &'static str {
        "aider"
    }

    /// Rootless: returns home (or the first configured root) so the tool appears
    /// in `scan`/`report`. Because that always exists, `store_present` is always
    /// true, so `Store.had_error` (not `store_present`) guards against archiving
    /// the corpus on a partial walk.
    fn root(&self) -> Option<PathBuf> {
        aider_roots().into_iter().next()
    }

    fn discover(&self) -> crate::adapters::Discovered {
        Vec::new().into() // shared-store adapter; see `store`
    }

    fn parse(&self, _path: &Path) -> Result<Session> {
        anyhow::bail!("aider is a shared-store adapter; use parse_key")
    }

    fn store(&self) -> Option<Store> {
        let (history_files, mut had_error) = discover_history(&aider_roots(), guarded_dirs());
        let mut keys: Vec<(String, i64)> = Vec::new();
        for path in &history_files {
            // token = file mtime (ms), shared across all runs of the file, so any
            // write re-parses the whole file (one capped read).
            let token = std::fs::metadata(path)
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_millis() as i64)
                .unwrap_or(0);
            let content = match crate::util::read_to_string_capped(path) {
                Ok(content) => content,
                Err(_) => {
                    // Discovery saw the history, but its complete run list
                    // could not be read. An empty key set is therefore partial
                    // and must not drive deletion reconciliation.
                    had_error = true;
                    continue;
                }
            };
            let runs = split_runs(&content);
            for idx in 0..runs.len() {
                keys.push((make_key(&path.to_string_lossy(), idx), token));
            }
        }
        Some(Store {
            keys,
            files: history_files,
            had_error,
        })
    }

    fn parse_key(&self, key: &str) -> Result<Session> {
        let (path, idx) = key.split_once(KEY_SEP).context("malformed aider key")?;
        let idx: usize = idx.parse().context("bad run index")?;
        let path = Path::new(path);
        let mtime_ms = std::fs::metadata(path)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        let mut guard = self.cache.lock().unwrap();
        let hit = guard
            .as_ref()
            .is_some_and(|c| c.path == path && c.mtime_ms == mtime_ms);
        if !hit {
            let content = crate::util::read_to_string_capped(path)
                .with_context(|| format!("read {}", path.display()))?;
            *guard = Some(RunCache {
                path: path.to_path_buf(),
                mtime_ms,
                runs: split_runs(&content),
            });
        }
        let cache = guard.as_ref().expect("cache filled above");
        let run = cache
            .runs
            .get(idx)
            .with_context(|| format!("no run {idx} in {}", path.display()))?;
        session_from_run(path, idx, run)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_runs_keeps_empty_and_drops_preamble() {
        let c = "junk before any header\n\
                 # aider chat started at 2026-06-09 14:01:00\n\
                 #### hi\n\
                 answer\n\
                 # aider chat started at 2026-06-09 15:00:00\n\
                 # aider chat started at 2026-06-09 16:00:00\n\
                 #### again\n";
        let runs = split_runs(c);
        assert_eq!(runs.len(), 3, "empty middle run keeps its slot");
        assert_eq!(runs[0].started, parse_aider_ts("2026-06-09 14:01:00"));
        assert!(
            runs[1].body.trim().is_empty(),
            "header-only run has empty body"
        );
        assert!(runs[0].body.contains("#### hi"));
    }

    #[test]
    fn parse_aider_ts_handles_naive_local_as_utc_and_rejects_garbage() {
        assert!(parse_aider_ts("2026-06-09 14:01:00").is_some());
        assert!(parse_aider_ts("not a date").is_none());
    }

    #[test]
    fn assistant_markdown_and_tool_lines_classified() {
        let body = "#### fix the bug\n\
                    Here is the fix.\n\
                    Some prose.\n\
                    > Applied edit to src/a.py\n\
                    > Applied edit to src/a.py\n\
                    > Creating empty file src/b.py\n\
                    > Did not apply edit to src/c.py (--dry-run)\n";
        let (msgs, touched) = parse_turns(body);
        let roles: Vec<Role> = msgs.iter().map(|m| m.role).collect();
        assert_eq!(roles, vec![Role::User, Role::Assistant, Role::Tool]);
        assert_eq!(msgs[0].text, "fix the bug");
        assert!(msgs[1].text.contains("Here is the fix."));
        assert_eq!(touched, vec!["src/a.py", "src/b.py"]); // dedup; dry-run ignored
        assert!(msgs.iter().all(|m| m.ts.is_none()));
    }

    #[test]
    fn blank_lines_do_not_split_an_assistant_message() {
        let body = "#### q\n\
                    para one\n\
                    \n\
                    para two\n";
        let (msgs, _) = parse_turns(body);
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[1].role, Role::Assistant);
        assert!(msgs[1].text.contains("para one") && msgs[1].text.contains("para two"));
    }

    #[test]
    fn build_session_from_a_fixture_file() {
        use std::io::Write;
        let dir = std::env::temp_dir().join("sw-aider-t3");
        let _ = std::fs::remove_dir_all(&dir);
        let repo = dir.join("myrepo");
        std::fs::create_dir_all(&repo).unwrap();
        let path = repo.join(".aider.chat.history.md");
        let mut f = std::fs::File::create(&path).unwrap();
        write!(
            f,
            "# aider chat started at 2026-06-09 14:01:00\n#### add retry\nDone.\n> Applied edit to src/x.py\n"
        )
        .unwrap();

        let s = build_session(&path, 0).unwrap();
        assert_eq!(s.tool, "aider");
        assert_eq!(s.project, repo.to_string_lossy());
        assert_eq!(s.title, "add retry");
        assert_eq!(s.touched, vec!["src/x.py"]);
        assert!(s.started.is_some());
        assert!(!s.subagent);
        // id is stable for the same (path, idx)
        assert_eq!(s.id, build_session(&path, 0).unwrap().id);
    }

    #[test]
    fn discover_finds_history_and_skips_node_modules() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("proj");
        std::fs::create_dir_all(repo.join("node_modules/skipme")).unwrap();
        std::fs::write(repo.join(".aider.chat.history.md"), "x\n").unwrap();
        std::fs::write(repo.join("README.md"), "x\n").unwrap();
        std::fs::write(
            repo.join("node_modules/skipme/.aider.chat.history.md"),
            "x\n",
        )
        .unwrap();

        let (files, had_error) = discover_history(&[dir.path().to_path_buf()], Guarded::default());
        assert_eq!(files.len(), 1, "found the repo file, skipped node_modules");
        assert!(files[0].ends_with(".aider.chat.history.md"));
        assert!(!had_error);
    }

    fn add_history(folder: &Path) -> PathBuf {
        std::fs::create_dir_all(folder).unwrap();
        let file = folder.join(HISTORY_FILE);
        std::fs::write(&file, "x\n").unwrap();
        file
    }

    /// macOS asks before any process reads Pictures (Photos), Music or Movies,
    /// and the default walk of home entered them: on one Mac, 23 Photos
    /// prompts in three days for an adapter that found nothing there. Those
    /// media folders are skipped directly under the walked home; Documents and
    /// other folders where projects live are still walked, but those that macOS
    /// asks about after the others.
    #[test]
    fn the_default_walk_skips_folders_macos_guards_or_leaves_them_for_the_end() {
        let home = tempfile::tempdir().unwrap();
        let at = |folder: &str| home.path().join(folder);
        for name in MACOS_GUARDED.left_out {
            add_history(&at(name));
        }
        add_history(&at("a/b/c/too-deep"));
        add_history(&at("Documents/b/c/too-deep"));
        // A folder with a guarded name deeper down is just a folder.
        let mut histories = vec![
            add_history(&at("a/b/c")),
            add_history(&at("code/Documents")),
            add_history(&at("code/Pictures")),
            add_history(&at("zoo/proj")),
            add_history(&at("Desktop")),
            add_history(&at("Documents/b/c")),
            add_history(&at("Downloads/proj")),
        ];

        let found = std::cell::RefCell::new(vec![]);
        walk(&[home.path().into()], MACOS_GUARDED, &|what| {
            match what {
                Found::Folder(_) => {}
                Found::History(file) => found.borrow_mut().push(file),
                Found::Unread => panic!("all of it can be read"),
            }
            true
        });
        let mut found = found.into_inner();
        assert_eq!(found[4..], histories[4..]);
        found.sort();
        histories.sort();
        assert_eq!(found, histories);

        let (mut files, had_error) = discover_history(&[home.path().into()], MACOS_GUARDED);
        files.sort();
        assert_eq!(files, histories);
        assert!(!had_error);
        // Somebody can name a folder that would be skipped.
        let (files, had_error) = discover_history(&[at("Pictures")], Guarded::default());
        assert_eq!(files, [at("Pictures").join(HISTORY_FILE)]);
        assert!(!had_error);
    }

    /// As with a question of macOS that nobody answers.
    #[test]
    fn a_folder_that_does_not_open_does_not_hold_the_walk() {
        let waiting = Mutex::new(None);
        let budget = Duration::from_secs(2);
        let (answer, answered) = mpsc::channel::<()>();
        let began = Instant::now();
        let (done, walked) = mpsc::channel();
        std::thread::scope(|all| {
            all.spawn(|| {
                let walked = walk_within(budget, &waiting, move |found| {
                    found(Found::Folder("code".into()));
                    found(Found::History("code/a".into()));
                    found(Found::History("code/b".into()));
                    found(Found::Folder("Desktop".into()));
                    let _ = answered.recv();
                });
                done.send(walked).unwrap();
            });
            let walked = walked.recv_timeout(Duration::from_secs(20));
            let took = began.elapsed();
            if walked.is_err() {
                answer.send(()).unwrap(); // so that the test ends
            }
            let expected = Walked {
                files: vec!["code/a".into(), "code/b".into()],
                partial: true,
                waits_for: Some("Desktop".into()),
            };
            assert_eq!(walked, Ok(expected));
            assert!(took >= budget, "{took:?}");
        });

        // Nor does each sync of a server leave one more thread behind.
        let again = walk_within(budget, &waiting, |found| {
            found(Found::History("of a second walk".into()));
        });
        assert!(again.partial && again.files.is_empty() && again.waits_for.is_none());
        answer.send(()).unwrap();
        while waiting
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|w| !w.is_finished())
        {
            std::thread::sleep(Duration::from_millis(5));
        }
        let whole = walk_within(Duration::from_secs(20), &waiting, |found| {
            found(Found::History("c".into()));
        });
        assert_eq!((whole.files.len(), whole.partial), (1, false));
    }

    /// A home that is too large for the time is cut, but no folder is to blame.
    #[test]
    fn a_walk_without_an_end_is_cut() {
        let waiting = Mutex::new(None);
        let walked = walk_within(Duration::from_secs(2), &waiting, |found| {
            while found(Found::Folder("one of many".into())) {
                std::thread::sleep(Duration::from_millis(1));
            }
        });
        assert!(walked.partial && walked.waits_for.is_none(), "{walked:?}");
        // It does not go on for itself.
        let walker = waiting.into_inner().unwrap().unwrap();
        let end = Instant::now() + Duration::from_secs(20);
        while !walker.is_finished() {
            assert!(Instant::now() < end, "nobody waits for it");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_folder_that_cannot_be_read_makes_the_walk_partial() {
        use std::os::unix::fs::PermissionsExt;
        let home = tempfile::tempdir().unwrap();
        let history = add_history(&home.path().join("code"));
        let shut = home.path().join("shut");
        std::fs::create_dir(&shut).unwrap();
        std::fs::set_permissions(&shut, std::fs::Permissions::from_mode(0o000)).unwrap();
        let refused = std::fs::read_dir(&shut).is_err(); // not to root
        let (files, had_error) = discover_history(&[home.path().into()], MACOS_GUARDED);
        std::fs::set_permissions(&shut, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(files, [history]);
        assert_eq!(had_error, refused);
        // That there is no Desktop is no error, but that it cannot be looked at is one.
        let (_, had_error) = discover_history(&[home.path().into()], MACOS_GUARDED);
        assert!(!had_error);
        let home = tempfile::tempdir().unwrap();
        add_history(&home.path().join("Desktop"));
        let set = |mode| std::fs::set_permissions(home.path(), PermissionsExt::from_mode(mode));
        set(0o400).unwrap(); // its names can be read, and nothing about them
        let (_, had_error) = discover_history(&[home.path().into()], MACOS_GUARDED);
        set(0o700).unwrap();
        assert_eq!(had_error, refused);
    }
}
