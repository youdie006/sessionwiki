//! Muse's native event log, including conversation held in retained frames.
//! Active logs are useful to search: malformed records and unfinished tails
//! are skipped without requiring an importable, completed turn.
//! Format: Muse v1 session envelopes and retained frames; runtime.session
//! payloads v1/v2, user-intent/metadata/name payloads v1.

use super::{
    bounded_redacted_output, dedup_paths, ok_or_flag, redacted_truncate, title_from_messages,
    Adapter, Discovered, Store,
};
use crate::model::{EditEvent, EditKind, Message, Role, Session, ToolCall, ToolResult};
use anyhow::{ensure, Result};
use chrono::{DateTime, NaiveDate, Utc};
use serde_json::Value;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use walkdir::WalkDir;

/// An adapter for native Muse data or one isolated Muse configuration home.
pub struct Muse {
    sessions_root: Option<PathBuf>,
}

impl Default for Muse {
    fn default() -> Self {
        let (_, data) = native_directories();
        Self {
            sessions_root: data.map(|data| data.join("muse/sessions")),
        }
    }
}

impl Muse {
    /// `home` is Muse's configuration directory, not its data directory.
    /// The native configuration uses XDG data storage; private profiles keep
    /// their data under `<home>/.data/muse/sessions`.
    pub fn in_home(home: impl Into<PathBuf>) -> Self {
        let home = home.into();
        let (config, data) = native_directories();
        Self {
            sessions_root: sessions_root_at(&home, config.as_deref(), data.as_deref()),
        }
    }

    /// Read an explicit native sessions directory.
    pub fn in_sessions_root(root: impl Into<PathBuf>) -> Self {
        Self {
            sessions_root: Some(root.into()),
        }
    }
}

fn native_directories() -> (Option<PathBuf>, Option<PathBuf>) {
    let home = dirs::home_dir();
    let config = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from);
    let data = std::env::var_os("XDG_DATA_HOME").map(PathBuf::from);
    native_directories_at(home.as_deref(), config.as_deref(), data.as_deref())
}

// Muse uses XDG directories on every platform, including macOS and Windows.
// Relative/empty XDG values are invalid and use the home-relative defaults.
fn native_directories_at(
    home: Option<&Path>,
    config: Option<&Path>,
    data: Option<&Path>,
) -> (Option<PathBuf>, Option<PathBuf>) {
    let resolve = |override_path: Option<&Path>, fallback: &str| {
        override_path
            .filter(|path| path.is_absolute())
            .map(Path::to_path_buf)
            .or_else(|| home.map(|home| home.join(fallback)))
    };
    (resolve(config, ".config"), resolve(data, ".local/share"))
}

fn sessions_root_at(home: &Path, config: Option<&Path>, data: Option<&Path>) -> Option<PathBuf> {
    if config.is_some_and(|config| home == config.join("muse")) {
        data.map(|data| data.join("muse/sessions"))
    } else {
        Some(home.join(".data/muse/sessions"))
    }
}

impl Adapter for Muse {
    fn name(&self) -> &'static str {
        "muse"
    }

    fn root(&self) -> Option<PathBuf> {
        let root = self.sessions_root.as_ref()?;
        let root = if root.is_absolute() {
            root.clone()
        } else {
            std::env::current_dir().ok()?.join(root)
        };
        Some(crate::util::canonicalize_as_recorded(&root).unwrap_or(root))
    }

    fn reconcile_scope(&self) -> Option<String> {
        super::root_scope(self.root().as_deref())
    }

    fn discover(&self) -> Discovered {
        let Some(root) = self.root() else {
            return Vec::new().into();
        };
        match std::fs::symlink_metadata(&root) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Vec::new().into();
            }
            Ok(metadata) if !metadata.is_dir() => {
                return Discovered {
                    files: Vec::new(),
                    had_error: true,
                };
            }
            _ => {}
        }
        let mut had_error = false;
        let mut files = Vec::new();
        // Exactly YYYY/MM/DD/<id>/session.jsonl. Never descend into subagent
        // directories, or follow a symlink out of this home's canonical root.
        for entry in WalkDir::new(&root)
            .follow_links(false)
            .max_depth(5)
            .into_iter()
            .filter_entry(|entry| match entry.depth() {
                0 => true,
                1..=4 => entry.file_type().is_dir() && valid_directory(entry.path(), entry.depth()),
                5 => entry.file_type().is_file() && entry.file_name() == "session.jsonl",
                _ => false,
            })
        {
            let Some(entry) = ok_or_flag(entry, &mut had_error) else {
                continue;
            };
            if entry.depth() == 5 && entry.file_type().is_file() {
                files.push(entry.into_path());
            }
        }
        files.sort();
        Discovered { files, had_error }
    }

    fn store(&self) -> Option<Store> {
        let Discovered {
            files,
            mut had_error,
        } = self.discover();
        let mut keys = Vec::with_capacity(files.len());
        for file in &files {
            let Some((modified, len)) = ok_or_flag(
                file.metadata().and_then(|m| Ok((m.modified()?, m.len()))),
                &mut had_error,
            ) else {
                continue;
            };
            // Persist a stable fingerprint; modified_at supplies actual dates
            // for reporting and bounded sync independently of this opaque token.
            let nanos = modified
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos();
            let mut hash = 0xcbf29ce484222325u64;
            for byte in nanos.to_le_bytes().into_iter().chain(len.to_le_bytes()) {
                hash ^= u64::from(byte);
                hash = hash.wrapping_mul(0x100000001b3);
            }
            let token = (hash & i64::MAX as u64) as i64;
            keys.push((file.to_string_lossy().into_owned(), token));
        }
        Some(Store {
            keys,
            files,
            had_error,
        })
    }

    fn parse_key(&self, key: &str) -> Result<Session> {
        ensure!(!key.is_empty(), "no Muse session path in key");
        self.parse(Path::new(key))
    }

    fn modified_at(&self, key: &str) -> Option<DateTime<Utc>> {
        std::fs::metadata(key).ok()?.modified().ok().map(Into::into)
    }

    fn parse(&self, path: &Path) -> Result<Session> {
        let metadata = std::fs::symlink_metadata(path)?;
        ensure!(metadata.is_file(), "Muse session is not a regular file");
        let (lines, windowed) = crate::util::session_lines(path)?;
        // A retained permission frame may precede the first ordinary record.
        // Determine the outer stream first to exclude unrelated child streams.
        let stream = lines.iter().find_map(|line| {
            let value: Value = serde_json::from_str(line).ok()?;
            if value.get("retained_frame").is_some() || !supported_record(&value) {
                return None;
            }
            value.pointer("/stream/id")?.as_str().map(str::to_owned)
        });
        let mut projection = Projection::default();
        for line in lines {
            projection.line(&line, stream.as_deref());
        }
        if windowed {
            // Read the whole log one line at a time for provenance. This pass
            // keeps only edited paths and tool deduplication ids: conversation
            // and structured tool messages remain confined to the window.
            let mut provenance = Projection {
                provenance_only: true,
                ..Projection::default()
            };
            crate::util::for_each_line(path, |line| provenance.line(line, stream.as_deref()))?;
            projection.cwd = provenance.cwd;
            projection.writes = provenance.writes;
            projection.failed = provenance.failed;
        }
        let title = projection
            .title
            .unwrap_or_else(|| title_from_messages(&projection.messages));
        let (touched, edits) = applied_writes(projection.writes, &projection.failed);
        Ok(Session {
            id: crate::util::short_id(&path.to_string_lossy()),
            tool: "muse",
            path: path.to_path_buf(),
            project: projection.cwd.unwrap_or_default(),
            started: projection.started,
            ended: projection.ended,
            title: if windowed {
                format!("[large] {title}")
            } else {
                title
            },
            subagent: false,
            messages: projection.messages,
            touched: dedup_paths(touched),
            edits,
        })
    }
}

fn valid_directory(path: &Path, depth: usize) -> bool {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    if depth == 4 {
        return !name.is_empty()
            && name.len() <= 64
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
            && !matches!(name, "." | "..");
    }
    let width = if depth == 1 { 4 } else { 2 };
    if name.len() != width || !name.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    match depth {
        2 => name
            .parse::<u32>()
            .is_ok_and(|month| (1..=12).contains(&month)),
        3 => {
            let Some(month) = path.parent() else {
                return false;
            };
            let Some(year) = month.parent() else {
                return false;
            };
            let date = format!(
                "{}-{}-{name}",
                year.file_name().unwrap_or_default().to_string_lossy(),
                month.file_name().unwrap_or_default().to_string_lossy()
            );
            NaiveDate::parse_from_str(&date, "%Y-%m-%d").is_ok()
        }
        _ => true,
    }
}

fn supported_record(value: &Value) -> bool {
    value["schema_version"] == 1
        && value.pointer("/stream/kind").and_then(Value::as_str) == Some("session")
        && value
            .pointer("/stream/id")
            .and_then(Value::as_str)
            .is_some()
        && value["payload"].is_object()
        && match value["payload_type"].as_str() {
            Some("runtime.session") => {
                matches!(value["payload_schema_version"].as_u64(), Some(1 | 2))
            }
            Some(
                "runtime.session.metadata"
                | "runtime.user_intent.accepted"
                | "runtime.user_intent.materialized"
                | "session.name.changed",
            ) => value["payload_schema_version"] == 1,
            _ => false,
        }
}

struct FrameBudget {
    bytes: usize,
    records: usize,
}

/// Only decode the designated frame child fields, never JSON inside prompts
/// or tool output. Depth and aggregate decoded bytes bound nested encodings.
fn flatten(
    value: &Value,
    retained: bool,
    depth: usize,
    budget: &mut FrameBudget,
    emit: &mut impl FnMut(&Value, bool),
) {
    if depth > 8 || budget.records == 0 {
        return;
    }
    budget.records -= 1;
    if value.get("retained_frame").is_none() {
        emit(value, retained);
        return;
    }
    if value["frame_schema_version"] != 1 {
        return;
    }
    if let Some(children) = value.get("children").or_else(|| value.get("children_json")) {
        frame_children(children, depth + 1, budget, emit);
    }
}

fn decode_frame_json(text: &str, budget: &mut FrameBudget) -> Option<Value> {
    if text.len() > budget.bytes {
        return None;
    }
    budget.bytes -= text.len();
    serde_json::from_str(text).ok()
}

fn frame_children(
    children: &Value,
    depth: usize,
    budget: &mut FrameBudget,
    emit: &mut impl FnMut(&Value, bool),
) {
    if depth > 8 || budget.records == 0 {
        return;
    }
    if let Some(text) = children.as_str() {
        if let Some(decoded) = decode_frame_json(text, budget) {
            frame_children(&decoded, depth + 1, budget, emit);
        }
        return;
    }
    let Some(children) = children.as_array() else {
        return;
    };
    for child in children {
        if budget.records == 0 {
            break;
        }
        if let Some(text) = child
            .get("record_json")
            .and_then(Value::as_str)
            .or_else(|| child.as_str())
        {
            if let Some(record) = decode_frame_json(text, budget) {
                flatten(&record, true, depth + 1, budget, emit);
            }
        } else {
            flatten(child, true, depth + 1, budget, emit);
        }
    }
}

#[derive(Default)]
struct Projection {
    provenance_only: bool,
    cwd: Option<String>,
    title: Option<String>,
    started: Option<DateTime<Utc>>,
    ended: Option<DateTime<Utc>>,
    messages: Vec<Message>,
    /// Write-tool calls, in order. Provenance outlives the conversation
    /// window; `failed` holds the calls whose results reported an error.
    writes: Vec<Write>,
    failed: HashSet<String>,
    records: HashSet<String>,
    intents: HashSet<String>,
    assistants: HashSet<String>,
    calls: HashSet<String>,
    results: HashSet<String>,
}

impl Projection {
    fn line(&mut self, line: &str, stream: Option<&str>) {
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            return;
        };
        let mut budget = FrameBudget {
            bytes: 16 * 1024 * 1024,
            records: 10_000,
        };
        flatten(&value, false, 0, &mut budget, &mut |record, retained| {
            if supported_record(record)
                && stream.is_none_or(|stream| {
                    record.pointer("/stream/id").and_then(Value::as_str) == Some(stream)
                })
            {
                self.record(record, retained);
            }
        });
    }

    fn record(&mut self, value: &Value, retained: bool) {
        if self.provenance_only {
            let kind = value.pointer("/payload/event/kind").and_then(Value::as_str);
            let run = value["payload_type"] == "runtime.session"
                && value.pointer("/payload/kind").and_then(Value::as_str) == Some("run");
            let metadata = value["payload_type"] == "runtime.session.metadata" && !retained;
            if !(metadata
                || run
                    && matches!(
                        kind,
                        Some("assistant_tool_calls_committed" | "tool_result_batch_committed")
                    ))
            {
                return;
            }
        }
        if !first_id(&mut self.records, value.get("id")) {
            return;
        }
        let ts = value["recorded_at"]
            .as_i64()
            .and_then(DateTime::from_timestamp_micros);
        if let Some(ts) = ts {
            self.started = Some(self.started.map_or(ts, |old| old.min(ts)));
            self.ended = Some(self.ended.map_or(ts, |old| old.max(ts)));
        }
        let payload = &value["payload"];
        match value["payload_type"].as_str() {
            Some("runtime.session.metadata") if !retained => {
                if let Some(cwd) = payload
                    .pointer("/record/workspace_root")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                {
                    self.cwd = Some(cwd.to_owned());
                }
            }
            Some("session.name.changed") if !retained => {
                if let Some(title) = payload["new_name"]
                    .as_str()
                    .filter(|s| !s.trim().is_empty())
                {
                    self.title = Some(redacted_truncate(title, 80));
                }
            }
            Some("runtime.user_intent.accepted") => {
                if let Some(text) = intent_text(payload) {
                    let key = payload["intent_id"]
                        .as_str()
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                        .unwrap_or_else(|| format!("{}:{text}", value["sequence"]));
                    if self.intents.insert(key) {
                        self.message(Role::User, &text, ts);
                    }
                }
            }
            Some("runtime.session") if payload["kind"] == "run" => {
                let event = &payload["event"];
                match event["kind"].as_str() {
                    Some("assistant_message_committed") => {
                        if let Some(text) = event["text"].as_str().filter(|s| !s.trim().is_empty())
                        {
                            if first_id(&mut self.assistants, event.get("message_id")) {
                                self.message(Role::Assistant, text, ts);
                            }
                        }
                    }
                    Some("assistant_tool_calls_committed") => {
                        for call in event["tool_calls"].as_array().into_iter().flatten() {
                            self.call(call, ts);
                        }
                    }
                    Some("tool_result_batch_committed") => {
                        for result in event["results"].as_array().into_iter().flatten() {
                            self.result(result, ts);
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }

    fn message(&mut self, role: Role, text: &str, ts: Option<DateTime<Utc>>) {
        self.messages.push(Message {
            role,
            text: crate::redact::redact(text).into_owned(),
            ts,
            tool: None,
        });
    }

    fn call(&mut self, call: &Value, ts: Option<DateTime<Utc>>) {
        let Some(name) = call["name"].as_str().filter(|s| !s.is_empty()) else {
            return;
        };
        let id = call.get("call_id").or_else(|| call.get("id"));
        if !first_id(&mut self.calls, id) {
            return;
        }
        let mut args = call.get("args").cloned().unwrap_or(Value::Null);
        if let Some(text) = args.as_str() {
            args = serde_json::from_str(text).unwrap_or_else(|_| Value::String(text.to_owned()));
        }
        redact_json_strings(&mut args);
        if let Some(write) = Write::new(
            name,
            id.and_then(Value::as_str),
            &args,
            ts,
            self.cwd.clone(),
        ) {
            self.writes.push(write);
        }
        if self.provenance_only {
            return;
        }
        self.messages.push(Message::tool_call(
            ts,
            ToolCall {
                id: id
                    .and_then(Value::as_str)
                    .map(|s| crate::redact::redact(s).into_owned()),
                name: crate::redact::redact(name).into_owned(),
                args,
            },
        ));
    }

    fn result(&mut self, result: &Value, ts: Option<DateTime<Utc>>) {
        let id = result.get("tool_call_id").or_else(|| result.get("call_id"));
        if result["is_error"].as_bool() == Some(true) {
            if let Some(id) = id.and_then(Value::as_str) {
                self.failed.insert(id.to_owned());
            }
        }
        if self.provenance_only {
            return;
        }
        let Some(text) = result["text"].as_str() else {
            return;
        };
        if !first_id(&mut self.results, id) {
            return;
        }
        self.messages.push(Message::tool_result(
            ts,
            ToolResult {
                call_id: id
                    .and_then(Value::as_str)
                    .map(|s| crate::redact::redact(s).into_owned()),
                text: bounded_redacted_output(text),
                is_error: result["is_error"].as_bool().unwrap_or(false),
            },
        ));
    }
}

fn first_id(seen: &mut HashSet<String>, value: Option<&Value>) -> bool {
    value
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .is_none_or(|id| seen.insert(id.to_owned()))
}

fn intent_text(payload: &Value) -> Option<String> {
    let text_parts = |parts: Vec<&Value>| {
        parts
            .into_iter()
            .filter(|part| {
                part.get("kind")
                    .or_else(|| part.get("type"))
                    .and_then(Value::as_str)
                    == Some("text")
            })
            .filter_map(|part| part["text"].as_str())
            .filter(|text| !text.trim().is_empty())
            .collect::<Vec<_>>()
            .join("\n")
    };
    let messages = payload["model_messages"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|message| message["content"].as_array().into_iter().flatten())
        .collect();
    let text = text_parts(messages);
    if !text.is_empty() {
        return Some(text);
    }
    let text = text_parts(
        payload["refill_blocks"]
            .as_array()
            .into_iter()
            .flatten()
            .collect(),
    );
    if !text.is_empty() {
        return Some(text);
    }
    payload
        .get("prompt")
        .or_else(|| payload.get("text"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(str::to_owned)
}

fn redact_json_strings(value: &mut Value) {
    match value {
        Value::String(text) => *text = crate::redact::redact(text).into_owned(),
        Value::Array(values) => values.iter_mut().for_each(redact_json_strings),
        Value::Object(values) => values.values_mut().for_each(redact_json_strings),
        _ => {}
    }
}

/// A write-tool call: the files it names and, when it names one file, the
/// edit evidence. Paths in the log are relative to the session's workspace.
struct Write {
    cwd: Option<String>,
    call_id: Option<String>,
    paths: Vec<String>,
    edit: Option<EditEvent>,
}

impl Write {
    fn new(
        name: &str,
        id: Option<&str>,
        args: &Value,
        ts: Option<DateTime<Utc>>,
        cwd: Option<String>,
    ) -> Option<Self> {
        let lower = name.to_ascii_lowercase();
        if lower.contains("read")
            || ![
                "write", "edit", "patch", "replace", "rename", "delete", "move",
            ]
            .iter()
            .any(|verb| lower.contains(verb))
        {
            return None;
        }
        let mut paths = Vec::new();
        collect_paths(args, &mut paths);
        let (kind, fields): (_, &[&str]) = if lower.contains("write") {
            (EditKind::Write, &["content", "text", "file_text"])
        } else if lower.contains("edit") || lower.contains("replace") {
            (
                EditKind::Edit,
                &[
                    "replace",
                    "new_string",
                    "new_str",
                    "replacement",
                    "new_text",
                ],
            )
        } else {
            return Some(Self {
                cwd,
                call_id: id.map(str::to_owned),
                paths,
                edit: None,
            });
        };
        // Only a call that names exactly one top-level file is edit evidence.
        let edit = ["path", "file_path", "filePath", "target_path", "targetPath"]
            .iter()
            .find_map(|key| args.get(key).and_then(Value::as_str))
            .map(|path| {
                let snippet = fields
                    .iter()
                    .find_map(|field| args.get(field).and_then(Value::as_str))
                    .unwrap_or("");
                EditEvent {
                    path: path.to_owned(),
                    kind,
                    snippet: redacted_truncate(snippet.trim(), 200),
                    ts,
                }
            });
        Some(Self {
            cwd,
            call_id: id.map(str::to_owned),
            paths,
            edit,
        })
    }
}

/// The writes that took effect, with relative paths resolved against the
/// session's workspace. A call whose result never arrived is kept: nothing
/// says it did not run.
fn applied_writes(writes: Vec<Write>, failed: &HashSet<String>) -> (Vec<String>, Vec<EditEvent>) {
    let mut touched = Vec::new();
    let mut edits = Vec::new();
    for write in writes {
        if write.call_id.as_ref().is_some_and(|id| failed.contains(id)) {
            continue;
        }
        let cwd = write.cwd.as_deref();
        for path in &write.paths {
            touched.extend(resolve_path(path, cwd));
        }
        if let Some(edit) = write.edit {
            if let Some(path) = resolve_path(&edit.path, cwd) {
                edits.push(EditEvent { path, ..edit });
            }
        }
    }
    (touched, edits)
}

fn resolve_path(path: &str, cwd: Option<&str>) -> Option<String> {
    let path = super::clean_path(path)?;
    let Some(cwd) = cwd.filter(|cwd| Path::new(cwd).is_absolute()) else {
        return Some(path);
    };
    if Path::new(&path).is_absolute() {
        return Some(path);
    }
    let mut resolved = PathBuf::from(cwd);
    for part in Path::new(&path).components() {
        match part {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                resolved.pop();
            }
            part => resolved.push(part),
        }
    }
    Some(resolved.to_string_lossy().into_owned())
}

fn collect_paths(value: &Value, paths: &mut Vec<String>) {
    match value {
        Value::Object(values) => {
            for (key, value) in values {
                if matches!(
                    key.as_str(),
                    "path" | "file_path" | "filePath" | "target_path" | "targetPath" | "filename"
                ) {
                    if let Some(path) = value.as_str() {
                        paths.push(path.to_owned());
                    }
                }
                collect_paths(value, paths);
            }
        }
        Value::Array(values) => values.iter().for_each(|value| collect_paths(value, paths)),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{EditKind, ToolEvent, ToolPart};
    use serde_json::json;
    use std::fs;

    const TIME: i64 = 1_788_872_000_000_000;

    // Native envelope and payload shapes from mj-checkpoint's Muse fixtures.
    fn record(sequence: u64, payload_type: &str, payload: Value) -> Value {
        json!({
            "schema_version": 1,
            "id": format!("record-{sequence}"),
            "stream": {"kind": "session", "id": "session-1"},
            "sequence": sequence,
            "recorded_at": TIME + sequence as i64,
            "record_type": "event", "durability": "durable",
            "payload_type": payload_type, "payload_schema_version": 1,
            "payload": payload,
        })
    }

    fn intent(sequence: u64, id: &str, text: &str) -> Value {
        record(
            sequence,
            "runtime.user_intent.accepted",
            json!({
                "intent_id": id,
                "model_messages": [{"role":"user", "content":[{"kind":"text", "text": text}]}],
            }),
        )
    }

    fn run(sequence: u64, event: Value) -> Value {
        record(
            sequence,
            "runtime.session",
            json!({"kind":"run", "run_id":"run-1", "event":event}),
        )
    }

    fn frame(children: Vec<Value>) -> Value {
        json!({
            "retained_frame": "session_permission_transaction", "frame_schema_version":1,
            "outer_log_ordinal":1, "transaction_id":"tx-1", "content_sha256":"sha256:opaque",
            "children": children.into_iter().enumerate().map(|(i, child)| json!({"child_index":i,"record_json":child.to_string()})).collect::<Vec<_>>(),
        })
    }

    fn write(root: &Path, relative: &str, records: &[Value]) -> PathBuf {
        let path = root.join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let body = records
            .iter()
            .map(|record| format!("{record}\n"))
            .collect::<String>();
        fs::write(&path, body).unwrap();
        path
    }

    fn texts(session: &Session, role: Role) -> Vec<&str> {
        session
            .messages
            .iter()
            .filter(|message| message.role == role)
            .map(|message| message.text.as_str())
            .collect()
    }

    #[test]
    fn native_and_private_config_homes_use_distinct_data_roots() {
        let config = Path::new("/xdg/config");
        let data = Path::new("/xdg/data");
        assert_eq!(
            sessions_root_at(&config.join("muse"), Some(config), Some(data)),
            Some(data.join("muse/sessions"))
        );
        let private = Path::new("/profiles/private-muse");
        assert_eq!(
            sessions_root_at(private, Some(config), Some(data)),
            Some(private.join(".data/muse/sessions"))
        );
        assert_eq!(
            Muse::in_home(private).root(),
            Some(private.join(".data/muse/sessions"))
        );
        if let Some(config) = native_directories().0 {
            assert_eq!(
                Muse::in_home(config.join("muse")).root(),
                Muse::default().root()
            );
        }
        assert_eq!(
            sessions_root_at(&config.join("muse"), Some(config), None),
            None
        );
    }

    #[test]
    fn native_directories_use_xdg_defaults_on_every_platform() {
        // These are user homes, not platform application-data directories.
        // The same path operations apply when built on macOS or Windows.
        for home in [Path::new("/Users/alice"), Path::new(r"C:\Users\alice")] {
            assert_eq!(
                native_directories_at(Some(home), None, None),
                (Some(home.join(".config")), Some(home.join(".local/share")))
            );
            assert_eq!(
                native_directories_at(
                    Some(home),
                    Some(Path::new("relative/config")),
                    Some(Path::new(""))
                ),
                (Some(home.join(".config")), Some(home.join(".local/share")))
            );
        }
        let directory = tempfile::tempdir().unwrap();
        let config = directory.path().join("custom-config");
        let data = directory.path().join("custom-data");
        let (resolved_config, resolved_data) =
            native_directories_at(None, Some(&config), Some(&data));
        assert_eq!(resolved_config.as_deref(), Some(config.as_path()));
        assert_eq!(resolved_data.as_deref(), Some(data.as_path()));
        assert_eq!(
            sessions_root_at(
                &config.join("muse"),
                resolved_config.as_deref(),
                resolved_data.as_deref()
            ),
            Some(data.join("muse/sessions"))
        );
        assert_eq!(
            native_directories_at(None, Some(Path::new("relative")), None),
            (None, None)
        );
    }

    #[test]
    fn discovers_only_top_level_dated_sessions_and_keeps_file_keys() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let path = write(root, "2026/09/08/session-1/session.jsonl", &[]);
        for relative in [
            "2026/09/08/session-1/subagent/child/session.jsonl",
            "2026/09/08/session-1/other.jsonl",
            "2026/9/08/session-2/session.jsonl",
            "2026/13/08/session-2/session.jsonl",
            "2026/02/30/session-2/session.jsonl",
            "202x/09/08/session-2/session.jsonl",
            "2026/09/08/invalid id/session.jsonl",
            "session.jsonl",
        ] {
            write(root, relative, &[]);
        }
        let adapter = Muse::in_sessions_root(root);
        let path = crate::util::canonicalize_as_recorded(&path).unwrap();
        let found = adapter.discover();
        assert!(!found.had_error);
        assert_eq!(found.files, vec![path.clone()]);
        let store = adapter.store().unwrap();
        assert!(!store.had_error);
        assert_eq!(store.files, found.files);
        assert_eq!(store.keys.len(), 1);
        assert_eq!(store.keys[0].0, path.to_string_lossy());
        let modified: DateTime<Utc> = path.metadata().unwrap().modified().unwrap().into();
        assert_eq!(adapter.modified_at(&store.keys[0].0), Some(modified));
        assert_eq!(
            adapter.store().unwrap().keys,
            store.keys,
            "unchanged files have stable tokens"
        );
        let parsed = adapter.parse_key(&store.keys[0].0).unwrap();
        assert_eq!(parsed.id, crate::util::short_id(&store.keys[0].0));
        assert_eq!(parsed.path, path);
        assert!(store.keys[0]
            .0
            .starts_with(&adapter.reconcile_scope().unwrap()));
    }

    #[test]
    fn transcript_growth_updates_the_token_without_changing_directory_mtime() {
        use std::fs::FileTimes;
        use std::io::Write;
        use std::time::{Duration, UNIX_EPOCH};

        let directory = tempfile::tempdir().unwrap();
        let path = write(
            directory.path(),
            "2026/09/08/session-1/session.jsonl",
            &[intent(1, "intent-1", "initial prompt")],
        );
        let mut transcript = fs::OpenOptions::new().append(true).open(&path).unwrap();
        let initial_mtime = UNIX_EPOCH + Duration::from_millis(1_788_872_000_100);
        transcript
            .set_times(FileTimes::new().set_modified(initial_mtime))
            .unwrap();
        let directory_mtime = path
            .parent()
            .unwrap()
            .metadata()
            .unwrap()
            .modified()
            .unwrap();
        let adapter = Muse::in_sessions_root(directory.path());
        let before = adapter.store().unwrap();
        assert!(!before.had_error);
        assert_eq!(before.keys.len(), 1);
        let original = adapter.parse_key(&before.keys[0].0).unwrap();
        assert!(texts(&original, Role::Assistant).is_empty());

        let answer = "new searchable transcript-growth beacon";
        writeln!(
            transcript,
            "{}",
            run(
                2,
                json!({
                    "kind":"assistant_message_committed", "message_id":"answer-1", "text":answer,
                })
            )
        )
        .unwrap();
        transcript
            .set_times(FileTimes::new().set_modified(initial_mtime + Duration::from_millis(1)))
            .unwrap();

        let after = adapter.store().unwrap();
        assert!(!after.had_error);
        assert_eq!(after.keys.len(), 1);
        assert_eq!(
            before.keys[0].0, after.keys[0].0,
            "the file key stays stable"
        );
        assert_ne!(after.keys[0].1, before.keys[0].1);
        assert_eq!(
            adapter
                .modified_at(&after.keys[0].0)
                .unwrap()
                .timestamp_millis(),
            (initial_mtime + Duration::from_millis(1))
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_millis() as i64
        );
        assert_eq!(
            path.parent()
                .unwrap()
                .metadata()
                .unwrap()
                .modified()
                .unwrap(),
            directory_mtime
        );
        let refreshed = adapter.parse_key(&after.keys[0].0).unwrap();
        assert_eq!(refreshed.id, original.id);
        assert_eq!(texts(&refreshed, Role::Assistant), [answer]);
    }

    #[test]
    fn missing_roots_are_normal_but_failed_walks_protect_reconciliation() {
        let directory = tempfile::tempdir().unwrap();
        let missing = Muse::in_sessions_root(directory.path().join("missing"));
        assert!(!missing.discover().had_error);
        assert!(!missing.store().unwrap().had_error);
        let file = directory.path().join("not-a-directory");
        fs::write(&file, "").unwrap();
        let broken = Muse::in_sessions_root(file).store().unwrap();
        assert!(broken.had_error);
        assert!(broken.keys.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn partial_walk_still_returns_readable_sessions() {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir().unwrap();
        let path = write(directory.path(), "2026/09/08/session-1/session.jsonl", &[]);
        let blocked = directory.path().join("2026/10");
        fs::create_dir_all(&blocked).unwrap();
        fs::set_permissions(&blocked, fs::Permissions::from_mode(0o0)).unwrap();
        let denied = fs::read_dir(&blocked).is_err();
        let store = Muse::in_sessions_root(directory.path()).store().unwrap();
        fs::set_permissions(&blocked, fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(
            store.files,
            vec![crate::util::canonicalize_as_recorded(&path).unwrap()]
        );
        if denied {
            assert!(store.had_error);
        }
    }

    #[test]
    fn indexes_active_conversation_metadata_and_deduplicates_commits() {
        let directory = tempfile::tempdir().unwrap();
        let records = vec![
            record(
                1,
                "runtime.session.metadata",
                json!({"kind":"metadata", "record":{"workspace_root":"/old"}}),
            ),
            intent(2, "intent-1", "continue"),
            intent(3, "intent-1", "continue"),
            record(
                4,
                "runtime.user_intent.materialized",
                json!({"intent_id":"intent-1", "outcome":{"run_id":"run-1"}}),
            ),
            run(
                5,
                json!({"kind":"assistant_message_committed", "message_id":"answer-1", "text":"hello back"}),
            ),
            run(
                6,
                json!({"kind":"assistant_message_committed", "message_id":"answer-1", "text":"hello back"}),
            ),
            intent(7, "intent-2", "continue"),
            record(
                8,
                "runtime.session.metadata",
                json!({"kind":"metadata", "record":{"workspace_root":"/work"}}),
            ),
            record(9, "session.name.changed", json!({"new_name":"Old title"})),
            record(
                10,
                "session.name.changed",
                json!({"new_name":"Native title"}),
            ),
            run(11, json!({"kind":"started"})),
        ];
        let path = write(directory.path(), "session-1/session.jsonl", &records);
        let session = Muse::default().parse(&path).unwrap();
        assert_eq!(session.tool, "muse");
        assert_eq!(session.project, "/work");
        assert_eq!(session.title, "Native title");
        assert!(!session.subagent);
        assert_eq!(texts(&session, Role::User), ["continue", "continue"]);
        assert_eq!(texts(&session, Role::Assistant), ["hello back"]);
        assert_eq!(session.started.unwrap().timestamp_micros(), TIME + 1);
        assert_eq!(session.ended.unwrap().timestamp_micros(), TIME + 11);
        assert_eq!(session.messages[0].ts.unwrap().timestamp_micros(), TIME + 2);
        assert_eq!(session.messages[1].ts.unwrap().timestamp_micros(), TIME + 5);
    }

    #[test]
    fn retained_frames_flatten_both_child_encodings_without_project_pollution() {
        let directory = tempfile::tempdir().unwrap();
        let child = intent(1, "intent-1", "inside the frame");
        let mut foreign = intent(20, "foreign", "foreign stream");
        foreign["stream"]["id"] = json!("child-session");
        let records = vec![
            frame(vec![
                child.clone(),
                foreign,
                record(
                    21,
                    "runtime.session.metadata",
                    json!({"record":{"workspace_root":"/wrong"}}),
                ),
            ]),
            record(
                2,
                "runtime.session.metadata",
                json!({"record":{"workspace_root":"/work"}}),
            ),
            child,
            json!({"retained_frame":"permission", "frame_schema_version":1,
                "children_json": json!([
                    {"record_json":"bad json"},
                    {"record_json":run(3, json!({"kind":"assistant_message_committed", "message_id":"answer", "text":"retained answer"})).to_string()},
                    {"record_json":null}
                ]).to_string()}),
        ];
        let path = write(directory.path(), "session-1/session.jsonl", &records);
        let session = Muse::default().parse(&path).unwrap();
        assert_eq!(session.project, "/work");
        assert_eq!(session.title, "inside the frame");
        assert_eq!(texts(&session, Role::User), ["inside the frame"]);
        assert_eq!(texts(&session, Role::Assistant), ["retained answer"]);
    }

    #[test]
    fn tool_batches_keep_structured_calls_results_paths_and_redact_all_text() {
        let directory = tempfile::tempdir().unwrap();
        let secret = "sk-abcdefghijklmnopqrstuvwxyz123456789012345678901234567890";
        let records = vec![
            intent(1, "intent", &format!("fix {secret}")),
            record(
                2,
                "session.name.changed",
                json!({"new_name":format!("title {secret}")}),
            ),
            run(
                3,
                json!({"kind":"assistant_tool_calls_committed", "message_id":"tools", "tool_calls":[
                    {"id":"provider-id", "call_id":"call-1", "name":"write_file", "args":json!({"path":"src/lib.rs", "content":secret}).to_string()},
                    {"call_id":"call-2", "name":"edit_file", "args":{"path":"src/lib.rs", "replacement":secret}},
                    {"call_id":"call-3", "name":"read_file", "args":{"path":"read-only.rs"}},
                    {"call_id":"call-4", "name":"bash", "args":"malformed arguments"}
                ]}),
            ),
            run(
                4,
                json!({"kind":"tool_result_batch_committed", "batch_id":"batch", "results":[
                    {"tool_call_id":"call-1", "tool_call_index":0, "text":format!("saved {secret}")},
                    {"tool_call_id":"call-2", "text":"failed", "is_error":true},
                    {"tool_call_id":"call-3", "text":"x".repeat(20_000)}
                ]}),
            ),
            run(
                5,
                json!({"kind":"assistant_message_committed", "message_id":"answer", "text":format!("done {secret}")}),
            ),
        ];
        let path = write(directory.path(), "session-1/session.jsonl", &records);
        let adapter = Muse::default();
        let raw = adapter.parse(&path).unwrap();
        assert_eq!(raw.touched, ["src/lib.rs"]);
        assert!(!serde_json::to_string(&raw).unwrap().contains(secret));
        let Some(ToolEvent::Part(ToolPart::Call(call))) = &raw.messages[1].tool else {
            panic!("structured call missing");
        };
        assert_eq!(call.id.as_deref(), Some("call-1"));
        assert_eq!(call.args["path"], "src/lib.rs");
        assert!(raw
            .messages
            .iter()
            .filter_map(|message| match &message.tool {
                Some(ToolEvent::Part(ToolPart::Result(result))) => Some(result),
                _ => None,
            })
            .any(|result| result.is_error));
        let folded = super::super::parse_session(&adapter, &path).unwrap();
        let summaries: Vec<_> = folded
            .messages
            .iter()
            .filter_map(|message| match &message.tool {
                Some(ToolEvent::Summary(summary)) => Some(summary),
                _ => None,
            })
            .collect();
        assert_eq!(summaries.len(), 4);
        assert_eq!(summaries[0].name, "write_file");
        assert!(summaries[0].output.as_ref().unwrap().starts_with("saved "));
        assert_eq!(summaries[1].is_error, Some(true));
        assert!(summaries[2].output.as_ref().unwrap().len() <= 8192);
    }

    #[test]
    fn malformed_unknown_records_and_truncated_tail_preserve_valid_turns() {
        let directory = tempfile::tempdir().unwrap();
        let mut unknown = intent(1, "unknown", "unsupported envelope");
        unknown["schema_version"] = json!(99);
        let mut future = intent(2, "future", "unsupported payload");
        future["payload_schema_version"] = json!(99);
        let records = vec![
            Value::Null,
            json!("scalar"),
            json!([]),
            json!({"payload":{}}),
            unknown,
            future,
            record(3, "future.payload", json!({"text":"unknown"})),
            record(
                4,
                "runtime.user_intent.accepted",
                json!({"intent_id":"intent"}),
            ),
            intent(5, "intent", "valid user"),
            run(
                6,
                json!({"kind":"assistant_message_committed", "message_id":"answer", "text":false}),
            ),
            run(
                7,
                json!({"kind":"assistant_message_committed", "message_id":"answer", "text":"valid answer"}),
            ),
            json!({"retained_frame":"broken", "frame_schema_version":1, "children":42}),
            json!({"retained_frame":"future", "frame_schema_version":99, "children":[]}),
        ];
        let path = write(directory.path(), "session-1/session.jsonl", &records);
        use std::io::Write;
        let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
        writeln!(file, "not json").unwrap();
        write!(file, "{{\"schema_version\":1,").unwrap();
        let session = Muse::default().parse(&path).unwrap();
        assert_eq!(texts(&session, Role::User), ["valid user"]);
        assert_eq!(texts(&session, Role::Assistant), ["valid answer"]);
        assert_eq!(session.title, "valid user");
    }

    #[test]
    fn intent_fallbacks_and_idless_repeated_prompts_preserve_distinct_turns() {
        let directory = tempfile::tempdir().unwrap();
        let records = vec![
            record(
                1,
                "runtime.user_intent.accepted",
                json!({"refill_blocks":[{"type":"image","text":"ignore"},{"type":"text","text":"refill"}]}),
            ),
            record(
                2,
                "runtime.user_intent.accepted",
                json!({"prompt":"continue"}),
            ),
            record(
                3,
                "runtime.user_intent.accepted",
                json!({"text":"continue"}),
            ),
            record(
                4,
                "runtime.user_intent.accepted",
                json!({"model_messages":[{"content":[{"kind":"text","text":"first"},{"type":"text","text":"second"}]}],"prompt":"ignore fallback"}),
            ),
        ];
        let path = write(directory.path(), "session-1/session.jsonl", &records);
        assert_eq!(
            texts(&Muse::default().parse(&path).unwrap(), Role::User),
            ["refill", "continue", "continue", "first\nsecond"]
        );
    }

    #[test]
    fn retained_frame_depth_and_decode_budgets_are_bounded() {
        let child = intent(1, "intent", "bounded");
        let mut nested = child.clone();
        for _ in 0..10 {
            nested = frame(vec![nested]);
        }
        let mut emitted = 0;
        flatten(
            &nested,
            false,
            0,
            &mut FrameBudget {
                bytes: 1_000_000,
                records: 100,
            },
            &mut |_, _| emitted += 1,
        );
        assert_eq!(emitted, 0);
        flatten(
            &frame(vec![child.clone()]),
            false,
            0,
            &mut FrameBudget {
                bytes: 1,
                records: 100,
            },
            &mut |_, _| emitted += 1,
        );
        assert_eq!(emitted, 0);
        flatten(
            &frame(vec![child.clone(), child]),
            false,
            0,
            &mut FrameBudget {
                bytes: 1_000_000,
                records: 2,
            },
            &mut |_, _| emitted += 1,
        );
        assert_eq!(emitted, 1);
    }

    #[test]
    fn large_sessions_use_bounded_util_windows() {
        let directory = tempfile::tempdir().unwrap();
        let mut records = vec![intent(1, "start", "first prompt")];
        for sequence in 2..20 {
            records.push(run(
                sequence,
                json!({"kind":"padding", "text":"x".repeat(1000)}),
            ));
        }
        records.push(intent(20, "end", "latest prompt"));
        let path = write(directory.path(), "session-1/session.jsonl", &records);
        crate::util::TEST_WINDOW.with(|window| window.set(Some((1024, 1024, 1024))));
        let parsed = Muse::default().parse(&path);
        crate::util::TEST_WINDOW.with(|window| window.set(None));
        let parsed = parsed.unwrap();
        let window = crate::window::render_window_json(&parsed, &Default::default());
        assert_eq!(window["large"], true);
        assert!(!window["title"].as_str().unwrap().contains("[large]"));
        assert_eq!(
            texts(&parsed, Role::User),
            ["first prompt", "latest prompt"]
        );
    }

    #[test]
    fn edits_resolve_against_the_workspace_and_skip_failed_calls() {
        let directory = tempfile::tempdir().unwrap();
        let call =
            |id: &str, name: &str, args: Value| json!({"call_id":id, "name":name, "args":args});
        let records = vec![
            record(
                1,
                "runtime.session.metadata",
                json!({"record":{"workspace_root":"/work/app"}}),
            ),
            run(
                2,
                json!({"kind":"assistant_tool_calls_committed", "tool_calls":[
                    call("edit-ok", "edit_file", json!({"path":"./src/../lib.rs", "find":"a", "replace":"b"}).to_string().into()),
                    call("edit-failed", "edit_file", json!({"path":"failed.rs", "find":"a", "replace":"b"})),
                    call("write", "write_file", json!({"path":"/abs/new.rs", "content":"fn main() {}\n"})),
                    call("rename", "move_file", json!({"path":"old.rs", "target_path":"new/place.rs"})),
                    call("read", "read_file", json!({"path":"read.rs"})),
                ]}),
            ),
            run(
                3,
                json!({"kind":"tool_result_batch_committed", "results":[
                    {"tool_call_id":"edit-failed", "text":"no match", "is_error":true},
                ]}),
            ),
        ];
        let path = write(directory.path(), "session-1/session.jsonl", &records);
        let session = Muse::default().parse(&path).unwrap();
        let mut touched = session.touched.clone();
        touched.sort();
        assert_eq!(
            touched,
            [
                "/abs/new.rs",
                "/work/app/lib.rs",
                "/work/app/new/place.rs",
                "/work/app/old.rs"
            ]
        );
        let edits: Vec<_> = session
            .edits
            .iter()
            .map(|edit| (edit.path.as_str(), edit.kind, edit.snippet.as_str()))
            .collect();
        assert_eq!(
            edits,
            [
                ("/work/app/lib.rs", EditKind::Edit, "b"),
                ("/abs/new.rs", EditKind::Write, "fn main() {}"),
            ]
        );
    }

    #[test]
    fn windowed_sessions_keep_workspace_and_failed_results_from_the_omitted_middle() {
        let directory = tempfile::tempdir().unwrap();
        let records = vec![
            intent(1, "first", "first prompt"),
            run(2, json!({"kind":"padding", "text":"x".repeat(5000)})),
            record(
                3,
                "runtime.session.metadata",
                json!({"record":{"workspace_root":"/work/middle"}}),
            ),
            run(
                4,
                json!({"kind":"assistant_tool_calls_committed", "tool_calls":[
                    {"call_id":"bad", "name":"edit_file", "args":{"path":"bad.rs", "replace":"x"}},
                    {"call_id":"good", "name":"edit_file", "args":{"path":"good.rs", "replace":"y"}},
                ]}),
            ),
            run(
                5,
                json!({"kind":"tool_result_batch_committed", "results":[
                    {"tool_call_id":"bad", "text":"no match", "is_error":true},
                ]}),
            ),
            run(6, json!({"kind":"padding", "text":"x".repeat(5000)})),
            intent(7, "last", "latest prompt"),
        ];
        let path = write(directory.path(), "session-1/session.jsonl", &records);
        let adapter = Muse::default();
        let full = adapter.parse(&path).unwrap();
        crate::util::TEST_WINDOW.with(|window| window.set(Some((1024, 1024, 1024))));
        let windowed = adapter.parse(&path).unwrap();
        crate::util::TEST_WINDOW.with(|window| window.set(None));
        assert!(windowed.messages.len() < full.messages.len());
        for session in [&full, &windowed] {
            assert_eq!(session.project, "/work/middle");
            assert_eq!(session.touched, ["/work/middle/good.rs"]);
            assert_eq!(session.edits.len(), 1);
            assert_eq!(session.edits[0].path, "/work/middle/good.rs");
        }
    }

    #[test]
    fn windowed_sessions_keep_omitted_edit_provenance_without_growing_messages() {
        let directory = tempfile::tempdir().unwrap();
        let tool = |sequence, id: &str, path: &str| {
            run(
                sequence,
                json!({
                    "kind":"assistant_tool_calls_committed", "tool_calls":[{
                        "call_id":id, "name":"edit_file", "args":{"path":path, "replacement":"updated"},
                    }],
                }),
            )
        };
        let mut foreign = tool(6, "foreign-call", "foreign.rs");
        foreign["stream"]["id"] = json!("child-session");
        let records = vec![
            intent(1, "first", "first prompt"),
            frame(vec![tool(2, "retained-call", "head.rs")]),
            run(3, json!({"kind":"padding", "text":"x".repeat(5000)})),
            intent(4, "middle", "omitted middle conversation"),
            frame(vec![tool(5, "omitted-call", "middle.rs"), foreign]),
            run(
                7,
                json!({"kind":"tool_result_batch_committed", "results":[{
                    "tool_call_id":"omitted-call", "text":"omitted output".repeat(100),
                }]}),
            ),
            run(8, json!({"kind":"padding", "text":"x".repeat(5000)})),
            run(
                9,
                json!({"kind":"assistant_message_committed", "message_id":"latest", "text":"latest answer"}),
            ),
            intent(10, "last", "latest prompt"),
        ];
        let path = write(directory.path(), "session-1/session.jsonl", &records);
        let adapter = Muse::default();
        let full = adapter.parse(&path).unwrap();
        crate::util::TEST_WINDOW.with(|window| window.set(Some((2048, 2048, 2048))));
        let window_lines = crate::util::session_lines(&path);
        let parsed = adapter.parse(&path);
        crate::util::TEST_WINDOW.with(|window| window.set(None));
        let (window_lines, windowed) = window_lines.unwrap();
        assert!(windowed);
        assert!(!window_lines.iter().any(|line| line.contains("middle.rs")));
        let parsed = parsed.unwrap();
        assert_eq!(parsed.touched, full.touched);
        assert_eq!(parsed.touched, ["head.rs", "middle.rs"]);
        assert_eq!(parsed.messages.len(), 4);
        assert!(parsed.messages.len() < full.messages.len());
        assert_eq!(
            texts(&parsed, Role::User),
            ["first prompt", "latest prompt"]
        );
        assert_eq!(texts(&parsed, Role::Assistant), ["latest answer"]);
        let calls: Vec<_> = parsed
            .messages
            .iter()
            .filter_map(|message| match &message.tool {
                Some(ToolEvent::Part(ToolPart::Call(call))) => Some(call),
                _ => None,
            })
            .collect();
        assert_eq!(
            calls.len(),
            1,
            "the head's retained call is not duplicated by the provenance pass"
        );
        assert_eq!(calls[0].id.as_deref(), Some("retained-call"));
    }
    #[test]
    fn edits_keep_the_workspace_active_at_each_call_in_full_and_windowed_logs() {
        let directory = tempfile::tempdir().unwrap();
        let records = vec![
            intent(1, "first", "first prompt"),
            run(2, json!({"kind":"padding", "text":"x".repeat(5000)})),
            record(
                3,
                "runtime.session.metadata",
                json!({"record":{"workspace_root":"/first"}}),
            ),
            run(
                4,
                json!({"kind":"assistant_tool_calls_committed", "tool_calls":[{"call_id":"first", "name":"edit_file", "args":{"path":"same.rs", "replace":"a"}}]}),
            ),
            record(
                5,
                "runtime.session.metadata",
                json!({"record":{"workspace_root":"/second"}}),
            ),
            run(
                6,
                json!({"kind":"assistant_tool_calls_committed", "tool_calls":[{"call_id":"second", "name":"edit_file", "args":{"path":"same.rs", "replace":"b"}}]}),
            ),
            run(7, json!({"kind":"padding", "text":"x".repeat(5000)})),
            intent(8, "last", "latest prompt"),
        ];
        let path = write(directory.path(), "session-1/session.jsonl", &records);
        let full = Muse::default().parse(&path).unwrap();
        crate::util::TEST_WINDOW.with(|w| w.set(Some((1024, 1024, 1024))));
        let parsed = Muse::default().parse(&path);
        crate::util::TEST_WINDOW.with(|w| w.set(None));
        let windowed = parsed.unwrap();
        for session in [&full, &windowed] {
            assert_eq!(session.project, "/second");
            assert_eq!(session.touched, ["/first/same.rs", "/second/same.rs"]);
            assert_eq!(
                session
                    .edits
                    .iter()
                    .map(|e| e.path.as_str())
                    .collect::<Vec<_>>(),
                ["/first/same.rs", "/second/same.rs"]
            );
        }
    }
}
