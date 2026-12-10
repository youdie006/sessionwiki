use super::{
    bounded_redacted_output, clean_path, dedup_paths, ok_or_flag, parse_ts, redacted_truncate,
    root_scope, title_from_messages, Adapter, Discovered,
};
use crate::model::{EditEvent, EditKind, Message, Role, Session, ToolCall, ToolResult};
use crate::util::short_id;
use anyhow::Result;
use chrono::{DateTime, NaiveDateTime, Utc};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

/// GitHub Copilot CLI (`@github/copilot`) stores session transcripts under
/// `~/.copilot/session-state/` (relocated by `COPILOT_HOME`, with historical
/// `XDG_STATE_HOME` fallback when `COPILOT_HOME` is unset):
///
/// - Current layout (Copilot CLI >= 1.0.11):
///   `<root>/<session-id>/events.jsonl` plus optional `<session-id>/workspace.yaml`.
/// - Legacy flat layout:
///   `<root>/<session-id>.jsonl`.
///
/// Each line in `events.jsonl` is a JSON event `{ type, data, id, parentId, timestamp }`.
/// User prompts arrive on `user.message`, assistant output and tool requests on
/// `assistant.message`, and tool runs on `tool.execution_start` /
/// `tool.execution_complete` joined by `toolCallId`.
#[derive(Default)]
pub struct Copilot {
    /// Explicit Copilot home directory (containing `session-state/`), or `None`
    /// to resolve from `COPILOT_HOME`, `~/.copilot`, and `XDG_STATE_HOME`.
    home: Option<PathBuf>,
}

impl Copilot {
    /// An adapter pinned to a specific Copilot home directory (e.g. an isolated
    /// profile or test directory containing `session-state/`).
    pub fn in_home(home: impl Into<PathBuf>) -> Self {
        Self {
            home: Some(home.into()),
        }
    }

    fn candidate_roots(&self) -> Vec<PathBuf> {
        let copilot_home = std::env::var_os("COPILOT_HOME").map(PathBuf::from);
        let xdg_state = std::env::var_os("XDG_STATE_HOME").map(PathBuf::from);
        session_state_dirs_with(
            self.home.as_deref(),
            copilot_home.as_deref(),
            dirs::home_dir().as_deref(),
            xdg_state.as_deref(),
        )
    }
}

impl Adapter for Copilot {
    fn name(&self) -> &'static str {
        "copilot"
    }

    fn root(&self) -> Option<PathBuf> {
        let candidates = self.candidate_roots();
        candidates
            .iter()
            .find(|dir| dir.exists())
            .cloned()
            .or_else(|| candidates.into_iter().next())
    }

    fn reconcile_scope(&self) -> Option<String> {
        // Explicit `in_home` instances speak only for rows under their root;
        // the default instance covers every discovered Copilot store location.
        self.home
            .as_ref()
            .and_then(|_| root_scope(self.root().as_deref()))
    }

    fn discover(&self) -> Discovered {
        let mut files = Vec::new();
        let mut had_error = false;
        for root in self.candidate_roots() {
            discover_in(&root, &mut files, &mut had_error);
        }
        files.sort();
        files.dedup();
        Discovered { files, had_error }
    }

    fn parse(&self, path: &Path) -> Result<Session> {
        parse_session_file(self.name(), path)
    }
}

/// Resolve candidate `session-state` directories in priority order.
///
/// 1. Explicit `Copilot::in_home(dir)` -> `<dir>/session-state`.
/// 2. Non-empty `COPILOT_HOME` -> `<COPILOT_HOME>/session-state`.
/// 3. Default `~/.copilot/session-state`, plus historical `XDG_STATE_HOME`
///    locations (`<XDG_STATE_HOME>/copilot/session-state` and
///    `<XDG_STATE_HOME>/.copilot/session-state`) when `XDG_STATE_HOME` is set.
fn session_state_dirs_with(
    explicit_home: Option<&Path>,
    copilot_home: Option<&Path>,
    home_dir: Option<&Path>,
    xdg_state_home: Option<&Path>,
) -> Vec<PathBuf> {
    if let Some(home) = explicit_home {
        return vec![home.join("session-state")];
    }
    if let Some(env_home) = copilot_home.filter(|p| !p.as_os_str().is_empty()) {
        return vec![env_home.join("session-state")];
    }
    let mut dirs = Vec::new();
    if let Some(home) = home_dir {
        dirs.push(home.join(".copilot").join("session-state"));
    }
    if let Some(xdg) = xdg_state_home.filter(|p| !p.as_os_str().is_empty()) {
        for candidate in [
            xdg.join("copilot").join("session-state"),
            xdg.join(".copilot").join("session-state"),
        ] {
            if !dirs.contains(&candidate) {
                dirs.push(candidate);
            }
        }
    }
    dirs
}

/// Discover Copilot CLI session files directly under one `session-state/` root:
/// both `<session-id>/events.jsonl` directories and legacy `<session-id>.jsonl`
/// flat files. Empty session directories without `events.jsonl` are skipped.
fn discover_in(root: &Path, files: &mut Vec<PathBuf>, had_error: &mut bool) {
    let entries = match fs::read_dir(root) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
        Err(_) => {
            *had_error = true;
            return;
        }
    };
    for entry in entries {
        let Some(entry) = ok_or_flag(entry, had_error) else {
            continue;
        };
        let path = entry.path();
        let Some(kind) = ok_or_flag(entry.file_type(), had_error) else {
            continue;
        };
        if kind.is_file() {
            if path.extension().is_some_and(|x| x == "jsonl") {
                files.push(path);
            }
        } else if kind.is_dir() {
            let events = path.join("events.jsonl");
            match fs::metadata(&events) {
                Ok(meta) if meta.is_file() => files.push(events),
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => *had_error = true,
            }
        }
    }
}

/// Prefilter for windowed (>256 MB) files: retain conversation turns and
/// session context headers from the middle while letting bulky tool output and
/// streaming telemetry drop out of the window.
fn is_conversation_line(line: &str) -> bool {
    line.contains("\"user.message\"")
        || line.contains("\"assistant.message\"")
        || line.contains("\"session.start\"")
        || line.contains("\"session.resume\"")
}

const SNIPPET_CAP: usize = 200;

fn parse_session_file(tool: &'static str, path: &Path) -> Result<Session> {
    let workspace = read_sibling_workspace(path);
    let (lines, windowed) = crate::util::session_lines_keeping(path, is_conversation_line)?;

    let mut started = workspace.created_at;
    let mut ended = workspace.updated_at;
    let mut cwd = workspace.cwd;
    let mut git_root = workspace.git_root;
    let mut repository = workspace.repository;
    let mut event_title: Option<String> = None;

    let mut messages: Vec<Message> = Vec::new();
    // Copilot emits tool calls both in `assistant.message.toolRequests[]` and
    // again in `tool.execution_start`. Track emitted call indices by id so one
    // invocation is never duplicated while still upgrading empty arguments.
    let mut emitted_calls: HashMap<String, usize> = HashMap::new();
    let mut evidence = EditEvidence::default();

    for line in &lines {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(Value::Object(entry)) = serde_json::from_str::<Value>(line) else {
            continue;
        };

        let event_type = entry.get("type").and_then(Value::as_str);
        let data = event_data(&entry);

        let ts = entry
            .get("timestamp")
            .and_then(parse_event_ts)
            .or_else(|| data.get("timestamp").and_then(parse_event_ts));
        record_time(ts, &mut started, &mut ended);

        if !windowed {
            evidence.observe(event_type, data, ts);
        }

        match event_type {
            Some("session.start") => {
                let start_ts = data
                    .get("startTime")
                    .or_else(|| data.get("start_time"))
                    .and_then(parse_event_ts);
                record_time(start_ts, &mut started, &mut ended);
                absorb_context(data, &mut cwd, &mut git_root, &mut repository);
                if event_title.is_none() {
                    event_title = non_empty_str(data, &["title", "summary"]).map(str::to_owned);
                }
            }
            Some("session.resume") => {
                absorb_context(data, &mut cwd, &mut git_root, &mut repository);
            }
            Some("user.message") => {
                if is_synthetic_user_event(data) {
                    continue;
                }
                if let Some(content) = data.get("content") {
                    let text = extract_text_blocks(content);
                    if let Some(cleaned) = clean_user_text(&text) {
                        push_message(&mut messages, Role::User, &cleaned, ts);
                    }
                }
            }
            Some("assistant.message") => {
                if let Some(content) = data.get("content") {
                    emit_assistant_content(content, ts, &mut messages, &mut emitted_calls);
                }
                let requests = data
                    .get("toolRequests")
                    .or_else(|| data.get("tool_requests"))
                    .or_else(|| data.get("toolCalls"))
                    .or_else(|| data.get("tool_calls"))
                    .and_then(Value::as_array);
                if let Some(requests) = requests {
                    for req in requests {
                        if let Some(obj) = req.as_object() {
                            emit_tool_call(obj, ts, &mut messages, &mut emitted_calls);
                        }
                    }
                }
            }
            Some("tool.execution_start") => {
                emit_tool_call(data, ts, &mut messages, &mut emitted_calls);
            }
            Some("tool.execution_complete") => {
                let call_id = tool_call_id(data);
                let is_error = tool_complete_is_error(data);
                let output = tool_complete_output(data);
                messages.push(Message::tool_result(
                    ts,
                    ToolResult {
                        call_id,
                        text: bounded_redacted_output(&output),
                        is_error,
                    },
                ));
            }
            // Turn markers, streaming deltas, reasoning blobs, hooks, usage,
            // compaction, and lifecycle telemetry are skipped.
            _ => {}
        }
    }

    if windowed {
        let mut full_evidence = EditEvidence::default();
        let read = crate::util::for_each_line(path, |line| {
            let line = line.trim();
            if !line.contains("\"toolRequests\"")
                && !line.contains("\"tool_requests\"")
                && !line.contains("\"toolCalls\"")
                && !line.contains("\"tool_calls\"")
                && !line.contains("\"tool_use\"")
                && !line.contains("\"toolCall\"")
                && !line.contains("\"tool.execution_start\"")
                && !line.contains("\"tool.execution_complete\"")
            {
                return;
            }
            let Ok(Value::Object(entry)) = serde_json::from_str::<Value>(line) else {
                return;
            };
            let event_type = entry.get("type").and_then(Value::as_str);
            let data = event_data(&entry);
            let ts = entry
                .get("timestamp")
                .and_then(parse_event_ts)
                .or_else(|| data.get("timestamp").and_then(parse_event_ts));
            full_evidence.observe(event_type, data, ts);
        });
        if read.is_ok() {
            evidence = full_evidence;
        }
    }

    let edits = evidence.applied();
    let touched = dedup_paths(edits.iter().map(|e| e.path.clone()).collect());

    let project = pick_project(cwd, git_root, repository);

    let base_title = workspace
        .name
        .or(workspace.summary)
        .or(event_title)
        .filter(|s| !s.trim().is_empty())
        .map(|s| redacted_truncate(&s, 80))
        .unwrap_or_else(|| title_from_messages(&messages));
    let title = if windowed {
        format!("[large] {base_title}")
    } else {
        base_title
    };

    Ok(Session {
        id: short_id(&path.to_string_lossy()),
        tool,
        path: path.to_path_buf(),
        project,
        started,
        ended,
        title,
        subagent: false,
        messages,
        touched,
        edits,
    })
}

fn event_data(entry: &serde_json::Map<String, Value>) -> &serde_json::Map<String, Value> {
    entry
        .get("data")
        .and_then(Value::as_object)
        .unwrap_or(entry)
}

fn non_empty_str<'a>(map: &'a serde_json::Map<String, Value>, keys: &[&str]) -> Option<&'a str> {
    keys.iter()
        .find_map(|key| map.get(*key).and_then(Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn absorb_context(
    data: &serde_json::Map<String, Value>,
    cwd: &mut Option<String>,
    git_root: &mut Option<String>,
    repository: &mut Option<String>,
) {
    let ctx = data
        .get("context")
        .and_then(Value::as_object)
        .unwrap_or(data);
    if let Some(c) = non_empty_str(ctx, &["cwd"]).or_else(|| non_empty_str(data, &["cwd"])) {
        if cwd.as_deref().is_none_or(|existing| existing == "/") {
            *cwd = Some(c.to_owned());
        }
    }
    if git_root.is_none() {
        if let Some(root) = non_empty_str(ctx, &["gitRoot", "git_root"])
            .or_else(|| non_empty_str(data, &["gitRoot", "git_root"]))
        {
            *git_root = Some(root.to_owned());
        }
    }
    if repository.is_none() {
        if let Some(repo) =
            non_empty_str(ctx, &["repository"]).or_else(|| non_empty_str(data, &["repository"]))
        {
            *repository = Some(repo.to_owned());
        }
    }
}

/// Prefer a specific working directory over a degenerate `"/"` (which some
/// Copilot CLI resume builds write when cwd discovery raced), falling back to
/// `git_root`, then `"/"`, then `repository`.
fn pick_project(
    cwd: Option<String>,
    git_root: Option<String>,
    repository: Option<String>,
) -> String {
    if let Some(c) = cwd.as_deref().filter(|c| !c.is_empty() && *c != "/") {
        return c.to_owned();
    }
    if let Some(root) = git_root.filter(|r| !r.is_empty()) {
        return root;
    }
    if let Some(c) = cwd.filter(|c| !c.is_empty()) {
        return c;
    }
    repository.unwrap_or_default()
}

fn is_synthetic_user_event(data: &serde_json::Map<String, Value>) -> bool {
    // Autopilot's continuation loop injects a prompt nobody typed.
    if data.get("isMeta").and_then(Value::as_bool) == Some(true)
        || data.get("synthetic").and_then(Value::as_bool) == Some(true)
        || data.get("isAutopilotContinuation").and_then(Value::as_bool) == Some(true)
    {
        return true;
    }
    matches!(
        data.get("source").and_then(Value::as_str),
        Some("system" | "hook" | "compaction" | "internal")
    )
}

/// Strip leading Copilot harness XML blocks (such as `<current_datetime>` or
/// `<system-reminder>`) if they ever appear inside `user.message.data.content`,
/// and drop messages that contain nothing but boilerplate.
fn clean_user_text(raw: &str) -> Option<String> {
    let mut rest = raw.trim();
    loop {
        let mut stripped = false;
        for tag in [
            "current_datetime",
            "system-reminder",
            "environment_context",
            "user_info",
        ] {
            let open = format!("<{tag}>");
            let close = format!("</{tag}>");
            if let Some(after_open) = rest.strip_prefix(&open) {
                if let Some((_, tail)) = after_open.split_once(&close) {
                    rest = tail.trim_start();
                    stripped = true;
                    break;
                }
            }
        }
        if !stripped {
            break;
        }
    }
    let rest = rest.trim();
    (!rest.is_empty()).then(|| rest.to_owned())
}

/// Extract visible text from a string or multi-block content array, skipping
/// non-text parts (images, thinking/reasoning blocks).
fn extract_text_blocks(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .filter_map(|block| match block {
                Value::String(s) => Some(s.as_str()),
                Value::Object(obj) => match obj.get("type").and_then(Value::as_str) {
                    None | Some("text" | "input_text" | "output_text") => obj
                        .get("text")
                        .or_else(|| obj.get("content"))
                        .and_then(Value::as_str),
                    _ => None,
                },
                _ => None,
            })
            .filter(|s| !s.trim().is_empty())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn emit_assistant_content(
    content: &Value,
    ts: Option<DateTime<Utc>>,
    messages: &mut Vec<Message>,
    emitted_calls: &mut HashMap<String, usize>,
) {
    match content {
        Value::String(s) => push_message(messages, Role::Assistant, s, ts),
        Value::Array(blocks) => {
            let mut pending_text: Vec<&str> = Vec::new();
            for block in blocks {
                match block {
                    Value::String(s) if !s.trim().is_empty() => pending_text.push(s),
                    Value::Object(obj) => match obj.get("type").and_then(Value::as_str) {
                        None | Some("text" | "output_text") => {
                            if let Some(t) = obj
                                .get("text")
                                .or_else(|| obj.get("content"))
                                .and_then(Value::as_str)
                                .filter(|s| !s.trim().is_empty())
                            {
                                pending_text.push(t);
                            }
                        }
                        Some("tool_use" | "toolCall" | "tool_call") => {
                            flush_assistant_text(&mut pending_text, ts, messages);
                            emit_tool_call(obj, ts, messages, emitted_calls);
                        }
                        // thinking / reasoning / redacted_thinking / image - skip.
                        _ => {}
                    },
                    _ => {}
                }
            }
            flush_assistant_text(&mut pending_text, ts, messages);
        }
        _ => {}
    }
}

fn flush_assistant_text(
    pending: &mut Vec<&str>,
    ts: Option<DateTime<Utc>>,
    messages: &mut Vec<Message>,
) {
    if !pending.is_empty() {
        let joined = pending.join("\n");
        pending.clear();
        push_message(messages, Role::Assistant, &joined, ts);
    }
}

fn tool_call_id(obj: &serde_json::Map<String, Value>) -> Option<String> {
    non_empty_str(obj, &["toolCallId", "tool_call_id", "id"]).map(str::to_owned)
}

fn tool_call_name(obj: &serde_json::Map<String, Value>) -> &str {
    non_empty_str(obj, &["toolName", "tool_name", "name"]).unwrap_or("?")
}

fn parse_tool_args(raw: Option<&Value>) -> Value {
    match raw {
        Some(Value::String(text)) => {
            serde_json::from_str(text).unwrap_or_else(|_| Value::String(text.clone()))
        }
        Some(Value::Null) | None => json!({}),
        Some(other) => other.clone(),
    }
}

fn args_is_empty(args: &Value) -> bool {
    match args {
        Value::Null => true,
        Value::Object(map) => map.is_empty(),
        Value::String(s) => s.trim().is_empty(),
        _ => false,
    }
}

fn emit_tool_call(
    obj: &serde_json::Map<String, Value>,
    ts: Option<DateTime<Utc>>,
    messages: &mut Vec<Message>,
    emitted_calls: &mut HashMap<String, usize>,
) {
    let call_id = tool_call_id(obj);
    let name = crate::redact::redact(tool_call_name(obj)).into_owned();
    let mut args = parse_tool_args(obj.get("arguments").or_else(|| obj.get("input")));
    redact_json_strings(&mut args);

    if let Some(id) = call_id.as_deref() {
        if let Some(&idx) = emitted_calls.get(id) {
            // Upgrade empty placeholder args if execution_start supplies them.
            if let Some(crate::model::ToolEvent::Part(crate::model::ToolPart::Call(existing))) =
                messages.get_mut(idx).and_then(|m| m.tool.as_mut())
            {
                if existing.name == "?" && name != "?" {
                    existing.name = name;
                }
                if args_is_empty(&existing.args) && !args_is_empty(&args) {
                    existing.args = args;
                }
            }
            return;
        }
        emitted_calls.insert(id.to_owned(), messages.len());
    }

    messages.push(Message::tool_call(
        ts,
        ToolCall {
            id: call_id,
            name,
            args,
        },
    ));
}

fn tool_complete_is_error(data: &serde_json::Map<String, Value>) -> bool {
    if data.get("success").and_then(Value::as_bool) == Some(false) {
        return true;
    }
    if data
        .get("isError")
        .or_else(|| data.get("is_error"))
        .and_then(Value::as_bool)
        == Some(true)
    {
        return true;
    }
    data.get("error")
        .is_some_and(|v| !v.is_null() && v != &Value::Bool(false))
}

/// Extract textual output from `tool.execution_complete`, preferring
/// `data.result.content` over `detailedContent` and falling back to
/// `data.error.message` when a failed call carries no `result` object.
fn tool_complete_output(data: &serde_json::Map<String, Value>) -> String {
    let from_result = extract_result_text(data.get("result"));
    if !from_result.trim().is_empty() {
        return from_result;
    }
    extract_error_text(data.get("error"))
}

fn extract_result_text(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| extract_result_text(Some(item)))
            .filter(|s| !s.trim().is_empty())
            .collect::<Vec<_>>()
            .join("\n"),
        Some(Value::Object(obj)) => {
            for key in [
                "content",
                "detailedContent",
                "text",
                "output",
                "message",
                "error",
            ] {
                if let Some(val) = obj.get(key) {
                    let text = extract_result_text(Some(val));
                    if !text.trim().is_empty() {
                        return text;
                    }
                }
            }
            String::new()
        }
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::Bool(b)) => b.to_string(),
        _ => String::new(),
    }
}

fn extract_error_text(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Object(obj)) => {
            for key in ["message", "content", "text", "error", "code"] {
                if let Some(val) = obj.get(key) {
                    let text = extract_error_text(Some(val));
                    if !text.trim().is_empty() {
                        return text;
                    }
                }
            }
            String::new()
        }
        _ => String::new(),
    }
}

/// File-edit provenance for Copilot CLI. An edit call counts only after a
/// matching `tool.execution_complete` succeeds without error; failed and
/// pending calls do not contribute to `touched` or `edits`.
#[derive(Default)]
struct EditEvidence {
    calls: Vec<(String, Vec<EditEvent>)>,
    seen_calls: HashSet<String>,
    completed: HashSet<String>,
}

impl EditEvidence {
    fn observe(
        &mut self,
        event_type: Option<&str>,
        data: &serde_json::Map<String, Value>,
        ts: Option<DateTime<Utc>>,
    ) {
        match event_type {
            Some("assistant.message") => {
                if let Some(Value::Array(blocks)) = data.get("content") {
                    for block in blocks {
                        if let Some(obj) = block.as_object() {
                            if matches!(
                                obj.get("type").and_then(Value::as_str),
                                Some("tool_use" | "toolCall" | "tool_call")
                            ) {
                                self.observe_call(obj, ts);
                            }
                        }
                    }
                }
                let requests = data
                    .get("toolRequests")
                    .or_else(|| data.get("tool_requests"))
                    .or_else(|| data.get("toolCalls"))
                    .or_else(|| data.get("tool_calls"))
                    .and_then(Value::as_array);
                if let Some(requests) = requests {
                    for req in requests {
                        if let Some(obj) = req.as_object() {
                            self.observe_call(obj, ts);
                        }
                    }
                }
            }
            Some("tool.execution_start") => {
                self.observe_call(data, ts);
            }
            Some("tool.execution_complete") if !tool_complete_is_error(data) => {
                if let Some(id) = tool_call_id(data) {
                    self.completed.insert(id);
                }
            }
            _ => {}
        }
    }

    fn observe_call(&mut self, obj: &serde_json::Map<String, Value>, ts: Option<DateTime<Utc>>) {
        let Some(id) = tool_call_id(obj) else {
            return;
        };
        if self.seen_calls.contains(&id) {
            return;
        }
        let name = tool_call_name(obj);
        let args = parse_tool_args(obj.get("arguments").or_else(|| obj.get("input")));
        let events = extract_edit_events(name, &args, ts);
        if !events.is_empty() {
            self.seen_calls.insert(id.clone());
            self.calls.push((id, events));
        }
    }

    fn applied(self) -> Vec<EditEvent> {
        self.calls
            .into_iter()
            .filter(|(id, _)| self.completed.contains(id))
            .flat_map(|(_, events)| events)
            .collect()
    }
}

fn extract_edit_events(name: &str, args: &Value, ts: Option<DateTime<Utc>>) -> Vec<EditEvent> {
    let lower = name.to_ascii_lowercase();
    match lower.as_str() {
        "edit" | "editfile" | "edit_file" | "replace_string_in_file" | "str_replace" => {
            single_edit_event(
                args,
                EditKind::Edit,
                &["path", "file_path", "filePath", "filepath"],
                &[
                    "new_str",
                    "new_string",
                    "newString",
                    "replacement",
                    "content",
                ],
                ts,
            )
            .into_iter()
            .collect()
        }
        "str_replace_editor" | "str_replace_based_edit_tool" => {
            let cmd = args.get("command").and_then(Value::as_str);
            if cmd == Some("view") {
                return Vec::new();
            }
            let kind = if cmd == Some("create") {
                EditKind::Write
            } else {
                EditKind::Edit
            };
            single_edit_event(
                args,
                kind,
                &["path", "file_path", "filePath", "filepath"],
                &["file_text", "new_str", "new_string", "content"],
                ts,
            )
            .into_iter()
            .collect()
        }
        "create" | "create_file" | "createfile" | "write_file" | "writefile" => single_edit_event(
            args,
            EditKind::Write,
            &["path", "file_path", "filePath", "filepath"],
            &["file_text", "content", "text"],
            ts,
        )
        .into_iter()
        .collect(),
        "multi_edit" | "multi_replace_string_in_file" => {
            if let Some(ev) = single_edit_event(
                args,
                EditKind::MultiEdit,
                &["path", "file_path", "filePath", "filepath"],
                &["new_str", "new_string", "newString"],
                ts,
            ) {
                return vec![ev];
            }
            args.get("replacements")
                .or_else(|| args.get("edits"))
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(|item| {
                            single_edit_event(
                                item,
                                EditKind::MultiEdit,
                                &["filePath", "file_path", "path", "filepath"],
                                &["newString", "new_string", "new_str"],
                                ts,
                            )
                        })
                        .collect()
                })
                .unwrap_or_default()
        }
        "notebook_edit" | "edit_notebook_file" => single_edit_event(
            args,
            EditKind::NotebookEdit,
            &["notebook_path", "path", "file_path", "filePath"],
            &["new_source", "new_str", "content"],
            ts,
        )
        .into_iter()
        .collect(),
        "apply_patch" => extract_patch_edits(args, ts),
        _ => Vec::new(),
    }
}

fn single_edit_event(
    args: &Value,
    kind: EditKind,
    path_keys: &[&str],
    snippet_keys: &[&str],
    ts: Option<DateTime<Utc>>,
) -> Option<EditEvent> {
    let path = path_keys
        .iter()
        .find_map(|key| args.get(*key).and_then(Value::as_str))
        .and_then(clean_path)?;
    let raw_snippet = snippet_keys
        .iter()
        .find_map(|key| args.get(*key).and_then(Value::as_str))
        .unwrap_or_default();
    Some(EditEvent {
        path,
        kind,
        snippet: redacted_truncate(raw_snippet.trim(), SNIPPET_CAP),
        ts,
    })
}

fn extract_patch_edits(args: &Value, ts: Option<DateTime<Utc>>) -> Vec<EditEvent> {
    let patch_text = if let Some(text) = args.as_str() {
        Some(text)
    } else {
        ["patch", "input", "body", "diff", "patchText"]
            .iter()
            .find_map(|key| args.get(*key).and_then(Value::as_str))
            .or_else(|| {
                args.as_object()?
                    .values()
                    .find_map(|v| v.as_str().filter(|s| s.contains("*** ")))
            })
    };

    if let Some(patch) = patch_text {
        let mut events = Vec::new();
        let mut current: Option<(String, EditKind, Vec<String>)> = None;

        let flush = |current: &mut Option<(String, EditKind, Vec<String>)>,
                     events: &mut Vec<EditEvent>| {
            if let Some((path, kind, added)) = current.take() {
                if let Some(cleaned) = clean_path(&path) {
                    let snippet = redacted_truncate(&added.join("\n"), SNIPPET_CAP);
                    events.push(EditEvent {
                        path: cleaned,
                        kind,
                        snippet,
                        ts,
                    });
                }
            }
        };

        for line in patch.lines() {
            if let Some(path) = line.strip_prefix("*** Update File: ") {
                flush(&mut current, &mut events);
                current = Some((path.to_owned(), EditKind::Edit, Vec::new()));
            } else if let Some(path) = line.strip_prefix("*** Add File: ") {
                flush(&mut current, &mut events);
                current = Some((path.to_owned(), EditKind::Write, Vec::new()));
            } else if let Some(path) = line.strip_prefix("*** Move to: ") {
                if let Some((ref mut target, _, _)) = current {
                    *target = path.to_owned();
                }
            } else if line.starts_with("*** Delete File: ") || line.starts_with("*** End Patch") {
                flush(&mut current, &mut events);
            } else if let Some((_, _, ref mut added)) = current {
                if let Some(added_line) = line.strip_prefix('+') {
                    if !line.starts_with("+++") {
                        added.push(added_line.to_owned());
                    }
                }
            }
        }
        flush(&mut current, &mut events);
        if !events.is_empty() {
            return events;
        }
    }

    single_edit_event(
        args,
        EditKind::Edit,
        &["path", "file_path", "filePath", "filepath"],
        &["patch", "input", "diff"],
        ts,
    )
    .into_iter()
    .collect()
}

#[derive(Default, Debug, PartialEq, Eq)]
struct WorkspaceMeta {
    cwd: Option<String>,
    git_root: Option<String>,
    repository: Option<String>,
    summary: Option<String>,
    name: Option<String>,
    created_at: Option<DateTime<Utc>>,
    updated_at: Option<DateTime<Utc>>,
}

/// Read `<session-dir>/workspace.yaml` when parsing a directory-layout
/// `events.jsonl`. Missing or malformed files are ignored cleanly.
fn read_sibling_workspace(events_path: &Path) -> WorkspaceMeta {
    if events_path.file_name().and_then(|n| n.to_str()) != Some("events.jsonl") {
        return WorkspaceMeta::default();
    }
    let Some(dir) = events_path.parent() else {
        return WorkspaceMeta::default();
    };
    let yaml_path = dir.join("workspace.yaml");
    let Ok(raw) = crate::util::read_to_string_capped(&yaml_path) else {
        return WorkspaceMeta::default();
    };
    parse_workspace_yaml(&raw)
}

/// Minimal, panic-free key-value reader for Copilot CLI's flat `workspace.yaml`.
/// Handles quoted strings, colons in values, Windows paths, null markers, and
/// YAML block scalars without pulling in a YAML dependency.
fn parse_workspace_yaml(raw: &str) -> WorkspaceMeta {
    let mut meta = WorkspaceMeta::default();
    let lines: Vec<&str> = raw.lines().collect();
    let mut i = 0;

    while i < lines.len() {
        let line = lines[i];
        i += 1;
        // Skip comments, blank lines, and indented continuations of unknown keys.
        if line.is_empty()
            || line.starts_with(' ')
            || line.starts_with('\t')
            || line.trim_start().starts_with('#')
        {
            continue;
        }
        let Some((key, rest)) = line.split_once(':') else {
            continue;
        };
        let key = key.trim();
        let rest = rest.trim();

        let value = if matches!(rest, "|" | "|-" | "|+" | ">" | ">-" | ">+") {
            let fold = rest.starts_with('>');
            let mut block_lines = Vec::new();
            while i < lines.len() {
                let next = lines[i];
                if next.starts_with(' ') || next.starts_with('\t') {
                    block_lines.push(next.trim());
                    i += 1;
                } else if next.trim().is_empty() {
                    block_lines.push("");
                    i += 1;
                } else {
                    break;
                }
            }
            let sep = if fold { " " } else { "\n" };
            let joined = block_lines.join(sep);
            let trimmed = joined.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        } else {
            parse_yaml_scalar(rest)
        };

        let Some(value) = value else {
            continue;
        };
        match key {
            "cwd" => meta.cwd = Some(value),
            "git_root" => meta.git_root = Some(value),
            "repository" => meta.repository = Some(value),
            "summary" => meta.summary = Some(value),
            "name" => meta.name = Some(value),
            "created_at" => meta.created_at = parse_ts_str(&value),
            "updated_at" => meta.updated_at = parse_ts_str(&value),
            _ => {}
        }
    }

    meta
}

fn parse_yaml_scalar(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || matches!(trimmed, "null" | "Null" | "NULL" | "~") {
        return None;
    }
    if trimmed.len() >= 2 && trimmed.starts_with('"') && trimmed.ends_with('"') {
        let unquoted = serde_json::from_str::<String>(trimmed)
            .unwrap_or_else(|_| trimmed[1..trimmed.len() - 1].to_owned());
        let cleaned = unquoted.trim();
        return (!cleaned.is_empty()).then(|| cleaned.to_owned());
    }
    if trimmed.len() >= 2 && trimmed.starts_with('\'') && trimmed.ends_with('\'') {
        let inner = &trimmed[1..trimmed.len() - 1];
        let unquoted = inner.replace("''", "'");
        let cleaned = unquoted.trim();
        return (!cleaned.is_empty()).then(|| cleaned.to_owned());
    }
    Some(trimmed.to_owned())
}

fn parse_event_ts(value: &Value) -> Option<DateTime<Utc>> {
    value
        .as_str()
        .and_then(parse_ts_str)
        .or_else(|| value.as_i64().and_then(DateTime::from_timestamp_millis))
}

fn parse_ts_str(s: &str) -> Option<DateTime<Utc>> {
    parse_ts(s).or_else(|| s.parse::<NaiveDateTime>().ok().map(|n| n.and_utc()))
}

fn record_time(
    ts: Option<DateTime<Utc>>,
    started: &mut Option<DateTime<Utc>>,
    ended: &mut Option<DateTime<Utc>>,
) {
    if let Some(ts) = ts {
        *started = Some(started.map_or(ts, |old| old.min(ts)));
        *ended = Some(ended.map_or(ts, |old| old.max(ts)));
    }
}

fn push_message(messages: &mut Vec<Message>, role: Role, text: &str, ts: Option<DateTime<Utc>>) {
    let text = text.trim();
    if !text.is_empty() {
        messages.push(Message {
            role,
            text: text.to_owned(),
            ts,
            tool: None,
        });
    }
}

fn redact_json_strings(value: &mut Value) {
    match value {
        Value::String(text) => *text = crate::redact::redact(text).into_owned(),
        Value::Array(values) => values.iter_mut().for_each(redact_json_strings),
        Value::Object(values) => values.values_mut().for_each(redact_json_strings),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapters::parse_session;
    use crate::model::ToolEvent;
    use serde_json::json;

    #[test]
    fn root_resolution_honors_in_home_copilot_home_default_and_xdg() {
        let explicit = Path::new("/isolated/copilot");
        let env_home = Path::new("/custom/copilot");
        let user_home = Path::new("/home/dev");
        let xdg = Path::new("/home/dev/.local/state");

        assert_eq!(
            session_state_dirs_with(Some(explicit), Some(env_home), Some(user_home), Some(xdg)),
            vec![explicit.join("session-state")]
        );
        assert_eq!(
            session_state_dirs_with(None, Some(env_home), Some(user_home), Some(xdg)),
            vec![env_home.join("session-state")]
        );
        // Empty COPILOT_HOME is ignored and falls back to ~/.copilot + XDG.
        assert_eq!(
            session_state_dirs_with(None, Some(Path::new("")), Some(user_home), Some(xdg)),
            vec![
                user_home.join(".copilot/session-state"),
                xdg.join("copilot/session-state"),
                xdg.join(".copilot/session-state"),
            ]
        );
        assert_eq!(
            session_state_dirs_with(None, None, Some(user_home), None),
            vec![user_home.join(".copilot/session-state")]
        );
    }

    #[test]
    fn discovers_directory_and_legacy_flat_sessions_and_skips_sidecars() {
        let tmp = tempfile::tempdir().unwrap();
        let state = tmp.path().join("session-state");
        let active = state.join("11111111-1111-4111-8111-111111111111");
        let empty = state.join("22222222-2222-4222-8222-222222222222");
        fs::create_dir_all(active.join("checkpoints")).unwrap();
        fs::create_dir_all(&empty).unwrap();

        let dir_events = active.join("events.jsonl");
        let flat_events = state.join("33333333-3333-4333-8333-333333333333.jsonl");
        fs::write(&dir_events, "{}\n").unwrap();
        fs::write(active.join("workspace.yaml"), "cwd: /work/app\n").unwrap();
        fs::write(active.join("plan.md"), "# Plan\n").unwrap();
        fs::write(active.join("inuse.42.lock"), "42").unwrap();
        fs::write(active.join("checkpoints/snap.jsonl"), "{}\n").unwrap();
        fs::write(empty.join("workspace.yaml"), "cwd: /work/empty\n").unwrap();
        fs::write(&flat_events, "{}\n").unwrap();
        fs::write(state.join("notes.txt"), "ignore").unwrap();

        let adapter = Copilot::in_home(tmp.path());
        assert_eq!(adapter.root(), Some(state));
        let discovered = adapter.discover();
        assert!(!discovered.had_error);
        assert_eq!(discovered.files, vec![dir_events, flat_events]);
    }

    #[test]
    fn parses_workspace_yaml_variants_gracefully() {
        let yaml = r#"
# Session metadata
id: 18f37928-7b41-4fc2-b157-6e9bfb6eee3e
cwd: "C:\\Users\\dev\\repo"
git_root: /home/dev/repo
repository: octocat/hello-world
summary: >-
  Refactor auth middleware
  and add unit tests
name: 'Session: ''auth'' fix'
empty_field: null
tilde_field: ~
created_at: "2026-05-27T06:21:12.763Z"
updated_at: 2026-05-27T06:49:43.985Z
"#;
        let meta = parse_workspace_yaml(yaml);
        assert_eq!(meta.cwd.as_deref(), Some(r"C:\Users\dev\repo"));
        assert_eq!(meta.git_root.as_deref(), Some("/home/dev/repo"));
        assert_eq!(meta.repository.as_deref(), Some("octocat/hello-world"));
        assert_eq!(
            meta.summary.as_deref(),
            Some("Refactor auth middleware and add unit tests")
        );
        assert_eq!(meta.name.as_deref(), Some("Session: 'auth' fix"));
        assert_eq!(meta.created_at, parse_ts("2026-05-27T06:21:12.763Z"));
        assert_eq!(meta.updated_at, parse_ts("2026-05-27T06:49:43.985Z"));
    }

    #[test]
    fn redacts_secrets_before_truncating_title_args_output_and_snippets() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("session-state/redaction-test");
        fs::create_dir_all(&dir).unwrap();
        let secret = format!("sk-{}", "K".repeat(45));
        let long_title = format!("{} {secret}", "T".repeat(65));
        let long_new_str = format!("{} {secret}", "N".repeat(190));

        fs::write(
            dir.join("workspace.yaml"),
            format!("cwd: /work/app\nsummary: \"{long_title}\"\n"),
        )
        .unwrap();
        let events = [
            json!({
                "type": "user.message",
                "data": {"content": "update config"},
                "timestamp": "2026-06-01T10:00:00Z"
            }),
            json!({
                "type": "assistant.message",
                "data": {
                    "content": "Updating now.",
                    "toolRequests": [{
                        "toolCallId": "call-1",
                        "name": "edit",
                        "arguments": {
                            "path": "/work/app/src/cfg.rs",
                            "old_str": "old",
                            "new_str": long_new_str
                        }
                    }]
                },
                "timestamp": "2026-06-01T10:00:01Z"
            }),
            json!({
                "type": "tool.execution_complete",
                "data": {
                    "toolCallId": "call-1",
                    "success": true,
                    "result": {"content": format!("updated with {secret}")}
                },
                "timestamp": "2026-06-01T10:00:02Z"
            }),
        ];
        let events_path = dir.join("events.jsonl");
        fs::write(
            &events_path,
            events
                .iter()
                .map(Value::to_string)
                .collect::<Vec<_>>()
                .join("\n"),
        )
        .unwrap();

        let session = parse_session(&Copilot::in_home(tmp.path()), &events_path).unwrap();
        assert!(!session.title.contains(&secret[..12]), "{}", session.title);
        assert_eq!(session.edits.len(), 1);
        assert!(
            !session.edits[0].snippet.contains(&secret[..8]),
            "{}",
            session.edits[0].snippet
        );
        let tool_msg = session
            .messages
            .iter()
            .find(|m| m.role == Role::Tool)
            .expect("tool summary present");
        let Some(ToolEvent::Summary(summary)) = &tool_msg.tool else {
            panic!("expected folded tool summary");
        };
        let arg = summary.args["new_str"].as_str().unwrap();
        assert!(!arg.contains(&secret[..8]));
        assert!(arg.contains("[redacted:openai]"));
        let output = summary.output.as_deref().unwrap();
        assert!(!output.contains(&secret[..8]));
        assert!(output.contains("[redacted:openai]"));
    }

    #[test]
    fn windowed_large_session_keeps_middle_conversation_and_full_file_edits() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("session-state/large-session");
        fs::create_dir_all(&dir).unwrap();
        let events_path = dir.join("events.jsonl");

        let filler = "x".repeat(400);
        let lines = [
            json!({
                "type": "session.start",
                "data": {"sessionId": "large-session", "context": {"cwd": "/work/large"}},
                "timestamp": "2026-06-01T10:00:00Z"
            }),
            json!({
                "type": "user.message",
                "data": {"content": "Initial prompt in head"},
                "timestamp": "2026-06-01T10:00:01Z"
            }),
            json!({
                "type": "tool.execution_start",
                "data": {
                    "toolCallId": "mid-edit",
                    "toolName": "edit",
                    "arguments": {"path": "/work/large/src/middle.rs", "old_str": "a", "new_str": "b", "pad": filler}
                },
                "timestamp": "2026-06-01T10:00:02Z"
            }),
            json!({
                "type": "tool.execution_complete",
                "data": {
                    "toolCallId": "mid-edit",
                    "success": true,
                    "result": {"content": filler}
                },
                "timestamp": "2026-06-01T10:00:03Z"
            }),
            json!({
                "type": "user.message",
                "data": {"content": "Middle turn question"},
                "timestamp": "2026-06-01T10:00:04Z"
            }),
            json!({
                "type": "tool.execution_start",
                "data": {
                    "toolCallId": "tail-bash",
                    "toolName": "bash",
                    "arguments": {"command": "cargo test", "pad": filler}
                },
                "timestamp": "2026-06-01T10:00:05Z"
            }),
            json!({
                "type": "tool.execution_complete",
                "data": {
                    "toolCallId": "tail-bash",
                    "success": true,
                    "result": {"content": "ok"}
                },
                "timestamp": "2026-06-01T10:00:06Z"
            }),
            json!({
                "type": "assistant.message",
                "data": {"content": "Finished in tail."},
                "timestamp": "2026-06-01T10:00:07Z"
            }),
        ];
        fs::write(
            &events_path,
            lines
                .iter()
                .map(Value::to_string)
                .collect::<Vec<_>>()
                .join("\n")
                + "\n",
        )
        .unwrap();

        crate::util::TEST_WINDOW.with(|w| w.set(Some((600, 260, 260))));
        let parsed = parse_session(&Copilot::in_home(tmp.path()), &events_path);
        crate::util::TEST_WINDOW.with(|w| w.set(None));
        let session = parsed.unwrap();

        assert!(session.title.starts_with("[large] "), "{}", session.title);
        assert!(
            session
                .messages
                .iter()
                .any(|m| m.role == Role::User && m.text.contains("Middle turn question")),
            "middle user message must survive windowing"
        );
        assert_eq!(session.touched, vec!["/work/large/src/middle.rs"]);
        assert_eq!(session.edits.len(), 1);
        assert_eq!(session.edits[0].path, "/work/large/src/middle.rs");
    }

    #[test]
    fn autopilot_continuation_prompts_are_not_user_turns() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("flat.jsonl");
        let lines = [
            json!({"type": "user.message", "data": {"content": "Port the parser to nom", "isAutopilotContinuation": false}, "timestamp": "2026-06-01T10:00:00Z"}),
            json!({"type": "assistant.message", "data": {"content": "Starting with the lexer."}, "timestamp": "2026-06-01T10:00:01Z"}),
            json!({"type": "user.message", "data": {"content": "Continue until the task is complete.", "isAutopilotContinuation": true}, "timestamp": "2026-06-01T10:00:02Z"}),
            json!({"type": "assistant.message", "data": {"content": "The parser now uses nom."}, "timestamp": "2026-06-01T10:00:03Z"}),
        ];
        fs::write(
            &file,
            lines
                .iter()
                .map(Value::to_string)
                .collect::<Vec<_>>()
                .join("\n"),
        )
        .unwrap();

        let session = parse_session(&Copilot::in_home(tmp.path()), &file).unwrap();
        let users: Vec<&str> = session
            .messages
            .iter()
            .filter(|m| m.role == Role::User)
            .map(|m| m.text.as_str())
            .collect();
        assert_eq!(users, ["Port the parser to nom"]);
        assert_eq!(session.messages.len(), 3);
    }

    #[test]
    fn failed_and_pending_edits_do_not_count_as_touched() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("flat.jsonl");
        let lines = [
            json!({
                "type": "assistant.message",
                "data": {
                    "content": "",
                    "toolRequests": [
                        {"toolCallId": "ok-edit", "name": "edit", "arguments": {"path": "/repo/ok.rs", "old_str": "a", "new_str": "b"}},
                        {"toolCallId": "fail-edit", "name": "edit", "arguments": {"path": "/repo/fail.rs", "old_str": "x", "new_str": "y"}},
                        {"toolCallId": "pending-edit", "name": "create", "arguments": {"path": "/repo/pending.rs", "file_text": "hello"}},
                        {"toolCallId": "view-call", "name": "str_replace_editor", "arguments": {"command": "view", "path": "/repo/read_only.rs"}}
                    ]
                },
                "timestamp": "2026-06-01T10:00:00Z"
            }),
            json!({
                "type": "tool.execution_complete",
                "data": {"toolCallId": "ok-edit", "success": true, "result": {"content": "edited"}},
                "timestamp": "2026-06-01T10:00:01Z"
            }),
            json!({
                "type": "tool.execution_complete",
                "data": {"toolCallId": "fail-edit", "success": false, "error": {"message": "old_str not found"}},
                "timestamp": "2026-06-01T10:00:02Z"
            }),
            json!({
                "type": "tool.execution_complete",
                "data": {"toolCallId": "view-call", "success": true, "result": {"content": "fn main() {}"}},
                "timestamp": "2026-06-01T10:00:03Z"
            }),
        ];
        fs::write(
            &file,
            lines
                .iter()
                .map(Value::to_string)
                .collect::<Vec<_>>()
                .join("\n"),
        )
        .unwrap();

        let session = parse_session(&Copilot::in_home(tmp.path()), &file).unwrap();
        assert_eq!(session.touched, vec!["/repo/ok.rs"]);
        assert_eq!(session.edits.len(), 1);
        assert_eq!(session.edits[0].path, "/repo/ok.rs");
        assert_eq!(session.edits[0].kind, EditKind::Edit);
    }

    #[test]
    fn degenerate_root_cwd_falls_back_to_git_root_or_repository() {
        assert_eq!(
            pick_project(
                Some("/".into()),
                Some("/work/repo".into()),
                Some("org/repo".into())
            ),
            "/work/repo"
        );
        assert_eq!(
            pick_project(Some("/".into()), None, Some("org/repo".into())),
            "/"
        );
        assert_eq!(
            pick_project(None, None, Some("org/repo".into())),
            "org/repo"
        );
    }

    #[test]
    fn non_directory_session_state_sets_had_error() {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join("session-state"), "not a directory").unwrap();
        let discovered = Copilot::in_home(tmp.path()).discover();
        assert!(discovered.had_error);
        assert!(discovered.files.is_empty());
    }

    #[test]
    fn report_accounts_for_both_session_layouts() {
        let home = tempfile::tempdir().unwrap();
        let dir = home
            .path()
            .join("session-state/18f37928-7b41-4fc2-b157-6e9bfb6eee3e");
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("events.jsonl"),
            format!(
                "{}\n",
                json!({
                    "type": "user.message",
                    "data": {"content": "hello"},
                    "timestamp": "2026-06-01T10:00:01Z"
                })
            ),
        )
        .unwrap();
        fs::write(
            home.path().join("session-state/legacy-session.jsonl"),
            format!(
                "{}\n",
                json!({
                    "type": "user.message",
                    "data": {"content": "legacy"},
                    "timestamp": "2026-06-01T10:00:02Z"
                })
            ),
        )
        .unwrap();

        let adapter = Copilot::in_home(home.path());
        let report = crate::adapters::report(&adapter).expect("report should exist");
        assert_eq!(report.tool, "copilot");
        assert_eq!(report.sessions, 2);
        assert_eq!(report.subagents, 0);
        assert!(report.bytes > 0);
    }
}
