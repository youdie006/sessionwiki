mod aider;
mod antigravity;
mod claude_code;
mod cline;
mod codex;
mod continue_dev;
mod copilot;
mod dsh;
mod gajae;
mod gemini;
mod gptme;
mod grok;
pub mod harness;
mod kimi;
mod muse;
mod opencode;
mod prodex;
pub use antigravity::Antigravity;
pub use claude_code::ClaudeCode;
pub(crate) use codex::is_subagent_meta as codex_is_subagent_meta;
#[cfg(test)]
pub(crate) use codex::THREAD_SCANS;
pub use codex::{Codex, CodexHistory};
pub use copilot::Copilot;
pub use dsh::Dsh;
pub(crate) use gemini::project_root as gemini_project_root;
pub use grok::GrokBuild;
pub use kimi::KimiCode;
pub use muse::Muse;
pub use prodex::thread_url_for_task as prodex_thread_url;

use crate::model::{Session, StoreReport};
use anyhow::Result;
use chrono::{DateTime, Utc};
use std::path::{Path, PathBuf};

/// One supported agent tool. An adapter knows where the tool keeps its
/// session files on disk and how to parse one file into a `Session`.
///
/// Adding support for a new tool means implementing this trait in a new
/// module and registering it in `all()`. PRs for new adapters are the main
/// way this project grows.
/// A store that holds many sessions in one place (e.g. a SQLite database)
/// rather than one file per session. Returned by [`Adapter::store`] when the
/// file-per-session model does not fit; the indexer then enumerates sessions
/// from `keys` (re-parsing only changed ones) instead of `discover`/`parse`.
pub struct Store {
    /// `(stable key, change-token)` for every session, cheap to compute without
    /// a full parse. The change-token (e.g. the session's updated-time in ms)
    /// drives incremental re-indexing; the key identifies the session for
    /// [`Adapter::parse_key`]. The key doubles as the session's stored path.
    pub keys: Vec<(String, i64)>,
    /// The backing files (the database), for `scan` size accounting.
    pub files: Vec<PathBuf>,
    /// True if a backing store existed but could not be read this run (locked,
    /// half-written, permissions). The indexer then skips deletion
    /// reconciliation, so a transient read failure cannot archive the whole
    /// corpus off an incomplete key set.
    pub had_error: bool,
}

/// The result of file discovery. `had_error` means the listing is PARTIAL: a
/// directory that exists could not be read (permissions, transient IO). The
/// indexer still indexes what was found but skips deletion reconciliation, so
/// a partial walk cannot archive live sessions off an incomplete listing - the
/// same guard [`Store::had_error`] gives shared-store adapters. A root that
/// simply does not exist on this machine is normal, not an error.
pub struct Discovered {
    pub files: Vec<PathBuf>,
    pub had_error: bool,
}

impl From<Vec<PathBuf>> for Discovered {
    fn from(files: Vec<PathBuf>) -> Self {
        Discovered {
            files,
            had_error: false,
        }
    }
}

/// `result.ok()` that records the failure in `had_error` instead of dropping
/// it silently - for walk loops that must report a partial listing.
pub(crate) fn ok_or_flag<T, E>(r: std::result::Result<T, E>, had_error: &mut bool) -> Option<T> {
    match r {
        Ok(v) => Some(v),
        Err(_) => {
            *had_error = true;
            None
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UnavailableMetadata {
    pub title: bool,
    pub project: bool,
    pub subagent: bool,
}
impl UnavailableMetadata {
    pub fn any(self) -> bool {
        self.title || self.project || self.subagent
    }
}

pub trait Adapter {
    fn name(&self) -> &'static str;
    /// Store root, e.g. ~/.claude/projects. May not exist on this machine.
    fn root(&self) -> Option<PathBuf>;
    /// All session files under the root, with a partial-walk flag the indexer
    /// uses to protect deletion reconciliation (see [`Discovered`]).
    fn discover(&self) -> Discovered;
    /// Parse one session file. Must never panic on malformed input;
    /// skip bad lines and return what could be read.
    fn parse(&self, path: &Path) -> Result<Session>;
    /// Whether a discovered file is a subagent transcript, judged without a
    /// full parse, so `scan` counts sessions the way `list` and `stats` do.
    fn is_subagent_file(&self, _path: &Path) -> bool {
        false
    }
    /// A shared store (many sessions in one database) for tools that do not use
    /// one file per session. When `Some`, the indexer uses it instead of
    /// `discover`/`parse`. Default `None` = ordinary file-per-session adapter.
    fn store(&self) -> Option<Store> {
        None
    }
    /// Parse one session out of a shared store by its key (from `store().keys`).
    /// Only called for adapters that return a [`Store`].
    fn parse_key(&self, _key: &str) -> Result<Session> {
        anyhow::bail!("this adapter is not a shared store")
    }
    /// Fields whose stored values should survive temporarily unavailable metadata.
    fn unavailable_metadata(&self, _key: &str) -> UnavailableMetadata {
        UnavailableMetadata::default()
    }
    /// Most recent timestamp relevant to bounded-sync eligibility. Shared metadata
    /// freshness may be included for already-indexed keys without backfilling old
    /// unindexed conversations. Defaults to real per-key activity.
    fn sync_activity_at(&self, key: &str, already_indexed: bool) -> Option<DateTime<Utc>> {
        let _ = already_indexed;
        self.modified_at(key)
    }
    /// Actual last activity time for a shared-store key, independent of its
    /// opaque change-token. The default bounded-sync hook and
    /// `scan` use it for the store's time span. Keep this metadata-only; it
    /// must not parse the conversation. `None` preserves the legacy token
    /// interpretation for adapters whose tokens already encode timestamps.
    fn modified_at(&self, _key: &str) -> Option<chrono::DateTime<chrono::Utc>> {
        None
    }
    /// Limit deletion reconciliation to part of this tool's indexed rows. When
    /// `Some(prefix)`, only indexed rows whose key starts with `prefix` are
    /// considered for archiving after this adapter runs. Use it when the
    /// adapter's store holds only part of a tool's sessions - for example
    /// several installations of the same tool sharing one tool name, each
    /// listing only its own keys - so that one installation's sync cannot
    /// archive another's rows. Default `None` = the adapter speaks for every
    /// row of its tool.
    fn reconcile_scope(&self) -> Option<String> {
        None
    }
}

/// Parse a session through an adapter and normalize any structured tool parts.
/// Callers that consume adapter output should use this rather than `parse`
/// directly so indexing and live readers share identical tool summaries.
pub fn parse_session(adapter: &dyn Adapter, path: &Path) -> Result<Session> {
    let mut session = adapter.parse(path)?;
    crate::tool_summary::fold_tool_parts(&mut session);
    Ok(session)
}

/// Parse one key from a shared-store adapter and apply the same normalization
/// as the ordinary file-backed path.
pub fn parse_session_key(adapter: &dyn Adapter, key: &str) -> Result<Session> {
    let mut session = adapter.parse_key(key)?;
    crate::tool_summary::fold_tool_parts(&mut session);
    Ok(session)
}

/// The [`Adapter::reconcile_scope`] for an adapter pinned to `root`: every key
/// under that directory, as a path prefix.
pub(crate) fn root_scope(root: Option<&Path>) -> Option<String> {
    let root = root?;
    let mut prefix = root.to_string_lossy().into_owned();
    if !prefix.ends_with(std::path::MAIN_SEPARATOR) {
        prefix.push(std::path::MAIN_SEPARATOR);
    }
    Some(prefix)
}

pub fn all() -> Vec<Box<dyn Adapter>> {
    let mut adapters: Vec<Box<dyn Adapter>> = vec![
        Box::new(ClaudeCode::default()),
        Box::new(Codex::default()),
        Box::new(Codex::archived()),
        Box::new(CodexHistory::default()),
        Box::new(gemini::Gemini),
        Box::new(Antigravity::ide()),
        Box::new(Antigravity::cli()),
        Box::new(opencode::OpenCode::default()),
        Box::new(Muse::default()),
        Box::new(KimiCode::default()),
        Box::new(Dsh::default()),
        Box::new(cline::Cline),
        Box::new(cline::RooCode),
        Box::new(cline::KiloCode),
        Box::new(gajae::GajaeCode),
        Box::new(continue_dev::Continue),
        Box::new(gptme::Gptme),
        Box::new(aider::Aider::default()),
        Box::new(prodex::Prodex),
        Box::new(GrokBuild::default()),
        Box::new(Copilot::default()),
    ];
    let acp = Dsh::acp_default();
    if acp.root().is_some() {
        adapters.push(Box::new(acp));
    }
    adapters
}

pub fn by_name(name: &str) -> Option<Box<dyn Adapter>> {
    all().into_iter().find(|a| a.name() == name)
}

/// Every registered store of one tool. Codex has three: its rollouts, its
/// archived rollouts and its thread history; [`by_name`] returns the first.
pub fn named(name: &str) -> Vec<Box<dyn Adapter>> {
    all().into_iter().filter(|a| a.name() == name).collect()
}

/// Filesystem-only summary of a store, used by `scan`. No parsing involved.
pub fn report(adapter: &dyn Adapter) -> Option<StoreReport> {
    let root = adapter.root()?;
    // Shared store (e.g. SQLite): presence comes from the store itself (the db
    // can live outside `root` via OPENCODE_DB), so this is checked before the
    // root-exists gate. Size is the backing files, count is the sessions, and
    // the time span comes from the per-session change-tokens.
    if let Some(store) = adapter.store() {
        if store.keys.is_empty() {
            return None; // present but no sessions yet - not worth a scan row
        }
        let bytes = store
            .files
            .iter()
            .filter_map(|f| f.metadata().ok())
            .map(|m| m.len())
            .sum();
        // Prefer explicit activity dates. Legacy stores encode milliseconds
        // in their tokens; zero means an unknown date.
        let activity_times: Vec<_> = store
            .keys
            .iter()
            .filter_map(|(key, token)| {
                adapter.modified_at(key).or_else(|| {
                    if *token > 0 {
                        DateTime::from_timestamp_millis(*token)
                    } else {
                        None
                    }
                })
            })
            .collect();
        let oldest = activity_times.iter().min().copied();
        let newest = activity_times.iter().max().copied();
        return Some(StoreReport {
            tool: adapter.name(),
            root,
            sessions: store.keys.len(),
            subagents: 0,
            bytes,
            oldest,
            newest,
        });
    }
    if !root.exists() {
        return None;
    }
    let files = adapter.discover().files;
    let mut bytes: u64 = 0;
    let mut oldest: Option<DateTime<Utc>> = None;
    let mut newest: Option<DateTime<Utc>> = None;
    let (mut sessions, mut subagents) = (0usize, 0usize);
    for f in &files {
        let Ok(meta) = f.metadata() else { continue };
        if adapter.is_subagent_file(f) {
            subagents += 1;
        } else {
            sessions += 1;
        }
        bytes += meta.len();
        if let Ok(modified) = meta.modified() {
            let t: DateTime<Utc> = modified.into();
            if oldest.is_none_or(|o| t < o) {
                oldest = Some(t);
            }
            if newest.is_none_or(|n| t > n) {
                newest = Some(t);
            }
        }
    }
    if sessions + subagents == 0 {
        return None; // root exists but holds no session files
    }
    Some(StoreReport {
        tool: adapter.name(),
        root,
        sessions,
        subagents,
        bytes,
        oldest,
        newest,
    })
}

/// Shared helper: pick a session title from messages when the tool does not
/// store one. First user message that is not harness boilerplate wins.
pub(crate) fn title_from_messages(messages: &[crate::model::Message]) -> String {
    messages
        .iter()
        .filter(|m| m.role == crate::model::Role::User)
        .find_map(|m| title_text(&m.text))
        .map(|t| redacted_truncate(t, 80))
        .unwrap_or_else(|| "(no user prompt)".into())
}

/// The part of a user message that can name its session, or None for injected
/// boilerplate. OpenRig opens each seat with an identity prompt and wraps every
/// `rig send` in a From/To envelope; the task is the envelope's body.
fn title_text(text: &str) -> Option<&str> {
    let text = text.trim();
    if text.is_empty()
        || text.starts_with('<')
        || text.starts_with("OpenRig-generated identity context (not a project task):")
    {
        return None;
    }
    Some(openrig_envelope_body(text).unwrap_or(text))
}

fn openrig_envelope_body(text: &str) -> Option<&str> {
    let (header, rest) = text.split_once("\n---\n")?;
    let (body, reply) = rest.rsplit_once("\n---\n")?;
    let header_only = header.starts_with("From: ")
        && header.lines().all(|l| {
            ["From: ", "To: ", "Sent: "]
                .iter()
                .any(|p| l.starts_with(p))
        });
    let body = body.trim();
    (header_only && reply.starts_with('\u{21a9}') && !body.is_empty()).then_some(body)
}

/// Redact the complete logical value before bounding a derived field. The
/// order matters: truncating first can leave a credential prefix too short for
/// the redactor to recognize.
pub(crate) fn redacted_truncate(text: &str, max: usize) -> String {
    crate::util::truncate(&crate::redact::redact(text), max)
}

const MAX_TOOL_OUTPUT_BYTES: usize = 8 * 1024;

/// Redact a complete tool result, then cap it without splitting a UTF-8 code
/// point. Redacting before truncation keeps credential detection intact.
pub(crate) fn bounded_redacted_output(text: &str) -> String {
    let redacted = crate::redact::redact(text);
    let mut end = redacted.len().min(MAX_TOOL_OUTPUT_BYTES);
    while !redacted.is_char_boundary(end) {
        end -= 1;
    }
    redacted[..end].to_owned()
}

/// First-line title variant for adapters whose existing format uses a hard
/// character cap without an ellipsis. Redaction happens before line selection
/// so a multi-line credential is considered as one logical value.
pub(crate) fn redacted_first_line(text: &str, max: usize) -> String {
    let redacted = crate::redact::redact(text);
    redacted
        .lines()
        .next()
        .unwrap_or("")
        .chars()
        .take(max)
        .collect()
}

pub(crate) fn parse_ts(s: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(s)
        .ok()
        .map(|t| t.with_timezone(&Utc))
}

/// Path hygiene shared by `touched` and `edits`: trim, and reject the shapes
/// that are not a real edited path (empty, embedded newline, absurdly long).
/// Returns the cleaned path or None to drop it, so the two provenance layers
/// apply IDENTICAL rules and never diverge.
pub(crate) fn clean_path(p: &str) -> Option<String> {
    let p = p.trim();
    (!p.is_empty() && !p.contains('\n') && p.len() <= 4096).then(|| p.to_string())
}

/// Tidy the list of files a session touched: `clean_path` each, then de-duplicate
/// while preserving first-seen order. A session edits the same file many times;
/// the link cares only that it did.
pub(crate) fn dedup_paths(paths: Vec<String>) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    paths
        .into_iter()
        .filter_map(|p| clean_path(&p))
        .filter(|p| seen.insert(p.clone()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::title_from_messages;
    use crate::model::{Message, Role};

    fn title(texts: &[&str]) -> String {
        let messages: Vec<Message> = texts
            .iter()
            .map(|t| Message {
                role: Role::User,
                text: (*t).to_owned(),
                ts: None,
                tool: None,
            })
            .collect();
        title_from_messages(&messages)
    }

    #[test]
    fn openrig_boilerplate_is_not_a_title() {
        let identity = "OpenRig-generated identity context (not a project task):\ndev@lab\nEnd of generated identity context.";
        assert_eq!(title(&[identity]), "(no user prompt)");
        let send = "From: lead@lab\nTo: dev@lab\n---\nfix a\n---\nb\n---\n\u{21a9} Reply: rig send lead@lab \"...\"";
        assert_eq!(title(&[identity, send]), "fix a --- b");
    }

    #[test]
    fn text_shaped_like_an_envelope_is_kept_whole() {
        // No reply line, or a header line OpenRig never writes: a person wrote it.
        let pasted = "From: alice\nTo: bob\n---\nhello\n---\nbye";
        assert_eq!(title(&[pasted]), "From: alice To: bob --- hello --- bye");
        let subject = "From: a\nSubject: b\n---\nbody\n---\n\u{21a9} Reply: x";
        assert!(title(&[subject]).starts_with("From: a Subject: b"));
    }
}
