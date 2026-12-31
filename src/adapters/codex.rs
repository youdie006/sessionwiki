use super::{
    bounded_redacted_output, dedup_paths, ok_or_flag, parse_ts, title_from_messages, Adapter,
    Discovered,
};
use crate::model::{Message, Role, Session, ToolCall, ToolResult};
use crate::util::short_id;
use anyhow::Result;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use walkdir::WalkDir;

mod history;
pub use history::CodexHistory;
#[cfg(test)]
pub(crate) use history::THREAD_SCANS;

/// Codex CLI stores one JSONL rollout per session under
/// `~/.codex/sessions/YYYY/MM/DD/rollout-<ts>-<uuid>.jsonl`, and compresses
/// older ones in place to `.jsonl.zst`.
/// Lines carry a `type` plus a `payload`; the schema has shifted across
/// versions, so both `response_item` and `event_msg` shapes are handled.
///
/// Archiving a thread moves its rollout to `~/.codex/archived_sessions/`, laid
/// out the same way; [`Codex::archived_in`] reads that directory.
///
/// `Codex::default()` reads the stock `~/.codex` install. An embedder that
/// runs several Codex installs in different homes builds one adapter per
/// install with [`Codex::in_home`].
pub struct Codex {
    /// Explicit rollout directory, or `None` for `dir` under the stock home.
    root: Option<PathBuf>,
    dir: &'static str,
}

impl Default for Codex {
    fn default() -> Self {
        Codex {
            root: None,
            dir: "sessions",
        }
    }
}

impl Codex {
    /// An adapter for the Codex install rooted at `home` (e.g. `~/.codex2`).
    /// The sessions sub-directory layout is the adapter's business, not the
    /// caller's.
    pub fn in_home(home: impl Into<PathBuf>) -> Self {
        Codex {
            root: Some(home.into().join("sessions")),
            dir: "sessions",
        }
    }

    /// The archived rollouts of the stock install.
    pub fn archived() -> Self {
        Codex {
            root: None,
            dir: "archived_sessions",
        }
    }

    /// The archived rollouts of the Codex install rooted at `home`.
    pub fn archived_in(home: impl Into<PathBuf>) -> Self {
        Codex {
            root: Some(home.into().join("archived_sessions")),
            dir: "archived_sessions",
        }
    }
}

/// A rollout line that is conversation, for keeping from a windowed file.
///
/// Read from the record's own tags, not from anywhere in the line: Codex
/// writes the record type first and the payload's type next, while a
/// `compacted` record or a tool's output can contain the same words further in.
fn conversation_line(line: &str) -> bool {
    let mut tags = line.match_indices("\"type\":\"").map(|(at, tag)| {
        let rest = &line[at + tag.len()..];
        &rest[..rest.find('"').unwrap_or(0)]
    });
    match tags.next() {
        // Older rollouts wrote a message at the top level.
        Some("message") => true,
        Some("response_item" | "event_msg") => matches!(
            tags.next(),
            Some("message" | "user_message" | "agent_message")
        ),
        _ => false,
    }
}

impl Adapter for Codex {
    fn name(&self) -> &'static str {
        "codex"
    }

    fn root(&self) -> Option<PathBuf> {
        match &self.root {
            Some(root) => Some(root.clone()),
            None => Some(dirs::home_dir()?.join(".codex").join(self.dir)),
        }
    }

    /// Every install speaks only for the rows under the root it scans.
    fn reconcile_scope(&self) -> Option<String> {
        super::root_scope(self.root().as_deref())
    }

    fn discover(&self) -> Discovered {
        let Some(root) = self.root() else {
            return Vec::new().into();
        };
        if !root.exists() {
            return Vec::new().into(); // no store on this machine - normal
        }
        let mut had_error = false;
        let files = WalkDir::new(root)
            .into_iter()
            .filter_map(|e| ok_or_flag(e, &mut had_error))
            .filter(|e| e.file_type().is_file())
            .filter(|e| {
                let name = e.file_name().to_string_lossy();
                name.starts_with("rollout-")
                    && (name.ends_with(".jsonl") || name.ends_with(".jsonl.zst"))
            })
            .map(|e| e.into_path())
            .collect();
        Discovered { files, had_error }
    }

    fn is_subagent_file(&self, path: &Path) -> bool {
        crate::util::first_line(path)
            .and_then(|line| serde_json::from_str::<Value>(&line).ok())
            .is_some_and(|meta| is_subagent_meta(&meta))
    }

    fn parse(&self, path: &Path) -> Result<Session> {
        // Over the byte cap: window (head+tail) instead of dropping the session.
        // Past the cap, the conversation is still read from the middle; only
        // its tool calls and output are windowed.
        let (lines, windowed) = crate::util::session_lines_keeping(path, conversation_line)?;

        let mut messages: Vec<Message> = Vec::new();
        let mut patches = Patches::default();
        let mut cwd: Option<String> = None;
        // Sub-agent threads say so in session_meta; their task arrives encrypted.
        let mut subagent = false;
        // An MCP call's failure is stated only in its `mcp_tool_call_end` event;
        // the `function_call_output` carries the text alone.
        let mut failed_mcp_calls: std::collections::HashSet<String> =
            std::collections::HashSet::new();
        let mut started = None;
        let mut ended = None;
        // Current rollouts carry each user prompt TWICE (event_msg AND
        // response_item). Counted multisets cancel each pair exactly once, so
        // a genuinely repeated prompt ("continue" twice) still indexes twice.
        let mut response_user_texts: HashMap<String, u32> = HashMap::new();
        let mut event_user_texts: HashMap<String, u32> = HashMap::new();

        // Some rollouts record an MCP call only as its end event. Those are
        // indexed from the event, unless a `function_call` already stands for
        // the same call - by id, or by identical arguments under another id.
        let (function_call_ids, function_call_args) = function_calls(&lines);

        for line in &lines {
            let Ok(v) = serde_json::from_str::<Value>(line) else {
                continue;
            };

            let ts = v
                .get("timestamp")
                .and_then(Value::as_str)
                .and_then(parse_ts);
            if let Some(t) = ts {
                if started.is_none() {
                    started = Some(t);
                }
                ended = Some(t);
            }

            match v.get("type").and_then(Value::as_str) {
                Some("session_meta") => {
                    subagent |= is_subagent_meta(&v);
                    if cwd.is_none() {
                        cwd = v
                            .pointer("/payload/cwd")
                            .and_then(Value::as_str)
                            .map(String::from);
                    }
                }
                Some("response_item") => {
                    match v.pointer("/payload/type").and_then(Value::as_str) {
                        Some("message") => {
                            let role = match v.pointer("/payload/role").and_then(Value::as_str) {
                                Some("user") => Role::User,
                                Some("assistant") => Role::Assistant,
                                _ => continue,
                            };
                            let Some(Value::Array(blocks)) = v.pointer("/payload/content") else {
                                continue;
                            };
                            for b in blocks {
                                let Some(text) = b.get("text").and_then(Value::as_str) else {
                                    continue;
                                };
                                if role == Role::User && is_boilerplate(text) {
                                    continue;
                                }
                                if role == Role::User {
                                    if let Some(n) =
                                        event_user_texts.get_mut(text).filter(|n| **n > 0)
                                    {
                                        *n -= 1; // pairs with an already-pushed event_msg
                                        continue;
                                    }
                                    *response_user_texts.entry(text.to_string()).or_insert(0) += 1;
                                }
                                push(&mut messages, role, text, ts);
                            }
                        }
                        Some("function_call") => {
                            let payload = v.get("payload").unwrap_or(&Value::Null);
                            let raw_args = payload.get("arguments").and_then(Value::as_str);
                            patches.call(payload);
                            let mut args = if let Some(raw_args) = raw_args {
                                serde_json::from_str(raw_args)
                                    .unwrap_or_else(|_| json!({"arguments": raw_args}))
                            } else {
                                json!({})
                            };
                            redact_json_strings(&mut args);
                            messages.push(Message::tool_call(
                                ts,
                                ToolCall {
                                    id: call_id(payload),
                                    name: payload
                                        .get("name")
                                        .and_then(Value::as_str)
                                        .unwrap_or("?")
                                        .to_owned(),
                                    args,
                                },
                            ));
                        }
                        Some("custom_tool_call") => {
                            let payload = v.get("payload").unwrap_or(&Value::Null);
                            let input = payload.get("input").and_then(Value::as_str).unwrap_or("");
                            let is_patch = input.contains("*** Begin Patch");
                            let (name, mut args) = if is_patch {
                                let patch = input
                                    .split_once("*** Begin Patch")
                                    .map(|(_, patch)| format!("*** Begin Patch{patch}"))
                                    .unwrap_or_else(|| input.to_owned())
                                    .replace("\\n", "\n");
                                patches.call(payload);
                                ("apply_patch", json!({"patch": patch}))
                            } else if let Some(cmd) = exec_command_cmd(input) {
                                // The `exec` tool runs a JS snippet; the common shape is
                                // `await tools.exec_command({cmd:"..."})`. Surface the
                                // command itself, not the wrapper around it.
                                ("exec_command", json!({"cmd": cmd}))
                            } else {
                                ("exec", json!({"input": input}))
                            };
                            redact_json_strings(&mut args);
                            messages.push(Message::tool_call(
                                ts,
                                ToolCall {
                                    id: call_id(payload),
                                    name: if name != "exec" {
                                        name.to_owned()
                                    } else {
                                        payload
                                            .get("name")
                                            .and_then(Value::as_str)
                                            .unwrap_or(name)
                                            .to_owned()
                                    },
                                    args,
                                },
                            ));
                        }
                        Some("function_call_output" | "custom_tool_call_output") => {
                            let payload = v.get("payload").unwrap_or(&Value::Null);
                            let (output, is_error) = call_output(payload);
                            let is_error = patches.result(payload, &output, is_error) || is_error;
                            messages.push(Message::tool_result(
                                ts,
                                ToolResult {
                                    call_id: call_id(payload),
                                    text: bounded_redacted_output(&output),
                                    is_error,
                                },
                            ));
                        }
                        // Reasoning and other rollout bookkeeping are not user
                        // or tool content and remain excluded from the index.
                        _ => {}
                    }
                }
                Some("event_msg") => match v.pointer("/payload/type").and_then(Value::as_str) {
                    Some("user_message") => {
                        if let Some(t) = v.pointer("/payload/message").and_then(Value::as_str) {
                            if !is_boilerplate(t) {
                                if let Some(n) = response_user_texts.get_mut(t).filter(|n| **n > 0)
                                {
                                    *n -= 1; // pairs with an already-pushed response_item
                                } else {
                                    *event_user_texts.entry(t.to_string()).or_insert(0) += 1;
                                    push(&mut messages, Role::User, t, ts);
                                }
                            }
                        }
                    }
                    Some("agent_message") => {
                        if let Some(t) = v.pointer("/payload/message").and_then(Value::as_str) {
                            push(&mut messages, Role::Assistant, t, ts);
                        }
                    }
                    Some("mcp_tool_call_end") => {
                        let result = v.pointer("/payload/result");
                        let failed = result.is_some_and(|r| {
                            r.get("Err").is_some()
                                || r.pointer("/Ok/isError").and_then(Value::as_bool) == Some(true)
                        });
                        let id = v.pointer("/payload/call_id").and_then(Value::as_str);
                        if let (true, Some(id)) = (failed, id) {
                            failed_mcp_calls.insert(id.to_owned());
                        }
                        let mut args = v
                            .pointer("/payload/invocation/arguments")
                            .cloned()
                            .unwrap_or_else(|| json!({}));
                        let paired = id.is_some_and(|id| function_call_ids.contains(id))
                            || function_call_args.contains(&args);
                        if !paired {
                            redact_json_strings(&mut args);
                            let name = v
                                .pointer("/payload/invocation/tool")
                                .and_then(Value::as_str)
                                .unwrap_or("?")
                                .to_owned();
                            messages.push(Message::tool_call(
                                ts,
                                ToolCall {
                                    id: id.map(str::to_owned),
                                    name,
                                    args,
                                },
                            ));
                            messages.push(Message::tool_result(
                                ts,
                                ToolResult {
                                    call_id: id.map(str::to_owned),
                                    text: bounded_redacted_output(&mcp_result_text(result)),
                                    is_error: failed,
                                },
                            ));
                        }
                    }
                    _ => {}
                },
                Some("message") => {
                    let role = match v.get("role").and_then(Value::as_str) {
                        Some("user") => Role::User,
                        Some("assistant") => Role::Assistant,
                        _ => continue,
                    };
                    let Some(Value::Array(blocks)) = v.get("content") else {
                        continue;
                    };
                    for b in blocks {
                        let Some(text) = b.get("text").and_then(Value::as_str) else {
                            continue;
                        };
                        if role == Role::User && is_boilerplate(text) {
                            continue;
                        }
                        push(&mut messages, role, text, ts);
                    }
                }
                _ => {}
            }
        }

        // The window drops the middle of the file, and with it the files the
        // rollout patched there. Those are read from the whole file: only lines
        // that carry a patch marker or a patch failure are parsed.
        if windowed {
            let mut all = Patches::default();
            let read = crate::util::for_each_line(path, |line| {
                if !line.contains("*** ") && !Patches::may_report_failure(line) {
                    return;
                }
                let Ok(v) = serde_json::from_str::<Value>(line) else {
                    return;
                };
                if v.get("type").and_then(Value::as_str) != Some("response_item") {
                    return;
                }
                let payload = v.get("payload").unwrap_or(&Value::Null);
                match payload.get("type").and_then(Value::as_str) {
                    Some("function_call" | "custom_tool_call") => all.call(payload),
                    Some("function_call_output" | "custom_tool_call_output") => {
                        let (output, is_error) = call_output(payload);
                        all.result(payload, &output, is_error);
                    }
                    _ => {}
                }
            });
            if read.is_ok() {
                patches = all;
            }
        }

        let project = cwd.unwrap_or_default();
        for message in &mut messages {
            if let Some(crate::model::ToolEvent::Part(crate::model::ToolPart::Result(result))) =
                &mut message.tool
            {
                if result
                    .call_id
                    .as_ref()
                    .is_some_and(|id| failed_mcp_calls.contains(id))
                {
                    result.is_error = true;
                }
            }
        }
        let title = if windowed {
            format!("[large] {}", title_from_messages(&messages))
        } else {
            title_from_messages(&messages)
        };

        Ok(Session {
            id: short_id(&path.to_string_lossy()),
            tool: self.name(),
            path: path.to_path_buf(),
            project,
            started,
            ended,
            title,
            subagent,
            messages,
            touched: dedup_paths(patches.applied()),
            edits: Vec::new(),
        })
    }
}

/// Extract the files an apply_patch touched from the raw call arguments. The
/// patch format names each file on a header line - `*** Add File: path`,
/// `*** Update File: path`, `*** Delete File: path`, `*** Move to: path` -
/// regardless of whether the call arrives as a dedicated apply_patch function
/// or a shell command wrapping a heredoc. Newlines may be JSON-escaped (\\n)
/// when the patch is embedded in an arguments string, so handle both.
fn collect_patched_paths(args: &str, out: &mut Vec<String>) {
    const MARKERS: [&str; 4] = [
        "*** Add File: ",
        "*** Update File: ",
        "*** Delete File: ",
        "*** Move to: ",
    ];
    let normalized = args.replace("\\n", "\n");
    for line in normalized.lines() {
        let line = line.trim();
        for m in MARKERS {
            if let Some(rest) = line.strip_prefix(m) {
                let path = rest.trim().trim_matches('"');
                if !path.is_empty() {
                    out.push(path.to_string());
                }
            }
        }
    }
}

/// The files one `response_item` payload patched: an apply_patch carried by a
/// function call's arguments or by a custom tool call's input.
fn touched_by(payload: &Value, out: &mut Vec<String>) {
    match payload.get("type").and_then(Value::as_str) {
        // Inspect the original JSON string so escaped patch newlines continue
        // to contribute to provenance.
        Some("function_call") => collect_patched_paths(
            payload
                .get("arguments")
                .and_then(Value::as_str)
                .unwrap_or_default(),
            out,
        ),
        Some("custom_tool_call") => {
            let input = payload.get("input").and_then(Value::as_str).unwrap_or("");
            if let Some((_, patch)) = input.split_once("*** Begin Patch") {
                collect_patched_paths(&format!("*** Begin Patch{patch}").replace("\\n", "\n"), out);
            }
        }
        _ => {}
    }
}

/// The files a rollout's patches name, by call, less those of the calls that
/// did not apply. apply_patch checks every hunk before it writes, so a patch
/// that failed wrote none of its files.
#[derive(Default)]
struct Patches {
    calls: Vec<(Option<String>, Vec<String>)>,
    /// Calls that carry one patch, so their result is that patch's; true for
    /// apply_patch itself, whose error flag is the patch's error.
    single: HashMap<String, bool>,
    failed: std::collections::HashSet<String>,
}

impl Patches {
    const VERIFY_FAILED: &'static str = "apply_patch verification failed";

    fn call(&mut self, payload: &Value) {
        let id = call_id(payload);
        let text = payload
            .get("input")
            .or_else(|| payload.get("arguments"))
            .and_then(Value::as_str)
            .unwrap_or_default();
        if let (Some(id), 1) = (&id, text.matches("*** Begin Patch").count()) {
            let direct = payload.get("name").and_then(Value::as_str) == Some("apply_patch");
            self.single.insert(id.clone(), direct);
        }
        let mut paths = Vec::new();
        touched_by(payload, &mut paths);
        if !paths.is_empty() {
            self.calls.push((id, paths));
        }
    }

    /// A script or shell command can fail after its patch applied, or print
    /// apply_patch's error text from a log, so it failed only if it failed with
    /// that error. Returns whether the call is a patch that did.
    fn result(&mut self, payload: &Value, output: &str, is_error: bool) -> bool {
        let Some(id) = call_id(payload) else {
            return false;
        };
        let Some(&direct) = self.single.get(&id) else {
            return false;
        };
        let verify_failed = output.contains(Self::VERIFY_FAILED);
        let failed = if direct {
            is_error || verify_failed || output.starts_with("aborted by user")
        } else {
            is_error && verify_failed
        };
        if failed {
            self.failed.insert(id);
        }
        failed
    }

    /// Whether a raw line can be a result that says a patch failed.
    fn may_report_failure(line: &str) -> bool {
        line.contains("_output\"")
            && (line.contains(Self::VERIFY_FAILED)
                || line.contains("aborted by user")
                || line.contains("exit_code")
                || line.contains("Exit code: ")
                || line.contains("exited with code "))
    }

    fn applied(self) -> Vec<String> {
        let failed = self.failed;
        self.calls
            .into_iter()
            .filter(|(id, _)| !id.as_ref().is_some_and(|id| failed.contains(id)))
            .flat_map(|(_, paths)| paths)
            .collect()
    }
}

fn call_id(payload: &Value) -> Option<String> {
    payload
        .get("call_id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
}

/// The ids and parsed arguments of every `function_call` in a rollout.
fn function_calls(lines: &[String]) -> (std::collections::HashSet<String>, Vec<Value>) {
    let mut ids = std::collections::HashSet::new();
    let mut args = Vec::new();
    for line in lines {
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if v.get("type").and_then(Value::as_str) != Some("response_item") {
            continue;
        }
        let payload = v.get("payload").unwrap_or(&Value::Null);
        if !matches!(
            payload.get("type").and_then(Value::as_str),
            Some("function_call" | "custom_tool_call")
        ) {
            continue;
        }
        if let Some(id) = payload.get("call_id").and_then(Value::as_str) {
            ids.insert(id.to_owned());
        }
        if let Some(parsed) = payload
            .get("arguments")
            .and_then(Value::as_str)
            .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
        {
            args.push(parsed);
        }
    }
    (ids, args)
}

/// The text an MCP end event's result carries: its text blocks, or the error.
fn mcp_result_text(result: Option<&Value>) -> String {
    let Some(result) = result else {
        return String::new();
    };
    if let Some(err) = result.get("Err") {
        return err.as_str().map_or_else(|| err.to_string(), str::to_owned);
    }
    result
        .pointer("/Ok/content")
        .and_then(Value::as_array)
        .map(|blocks| {
            blocks
                .iter()
                .filter_map(|b| b.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default()
}

/// What a call put out, and whether it failed or was aborted.
fn call_output(payload: &Value) -> (String, bool) {
    let Some(output) = payload.get("output") else {
        return Default::default();
    };
    let (text, is_error) = unwrap_output_value(output);
    (text, is_error || is_aborted(output))
}

/// Flatten a result payload's `output` to text and an error flag. A string is
/// unwrapped as one chunk. The `exec` tool returns an array: a preamble block
/// (`Script completed\nWall time ...\nOutput:`), then one JSON chunk per
/// `exec_command` the script ran, each with its own `exit_code`, sometimes
/// with other text blocks between. The preamble is dropped, every chunk is
/// unwrapped, and any nonzero exit code or a failed script marks the result.
fn unwrap_output_value(output: &Value) -> (String, bool) {
    match output {
        Value::String(text) => unwrap_output(text),
        Value::Array(blocks) => {
            let mut parts = Vec::new();
            let mut is_error = false;
            for text in blocks
                .iter()
                .filter_map(|block| block.get("text").and_then(Value::as_str))
            {
                if text.starts_with("Script completed\n") || text.starts_with("Script failed") {
                    is_error |= text.starts_with("Script failed");
                    continue;
                }
                let (chunk, chunk_error) = unwrap_output(text);
                is_error |= chunk_error;
                if !chunk.is_empty() {
                    parts.push(chunk);
                }
            }
            (parts.join("\n"), is_error)
        }
        _ => (String::new(), false),
    }
}

/// Whether a call was aborted: Codex records `aborted by user after 4.2s` in place of its
/// output then. A command can print that too, so it has to be all there is, without the header
/// that the output of a command has.
fn is_aborted(output: &Value) -> bool {
    fn says_so(text: &str) -> bool {
        let text = match text.split_once('\n') {
            Some((header, text)) if header.starts_with("Wall time: ") => text,
            _ => text,
        };
        let Some(after) = text.strip_prefix("aborted by user") else {
            return false;
        };
        let seconds = after
            .strip_prefix(" after ")
            .and_then(|after| after.strip_suffix('s'));
        after.is_empty() || seconds.is_some_and(|seconds| seconds.parse::<f64>().is_ok())
    }
    fn only_block(blocks: &[Value]) -> Option<&str> {
        match blocks {
            [block] => block.get("text").and_then(Value::as_str),
            _ => None,
        }
    }
    match output {
        Value::String(text) if text.starts_with('[') => serde_json::from_str::<Vec<Value>>(text)
            .is_ok_and(|blocks| only_block(&blocks).is_some_and(says_so)),
        Value::String(text) => says_so(text),
        Value::Array(blocks) => only_block(blocks).is_some_and(says_so),
        _ => false,
    }
}

/// Unwrap Codex's JSON-encoded command result while preserving ordinary text.
/// Both current top-level exit_code and the older metadata.exit_code shape are
/// used to mark failed calls.
fn unwrap_output(text: &str) -> (String, bool) {
    let Ok(Value::Object(object)) = serde_json::from_str::<Value>(text) else {
        return unwrap_text_output(text).unwrap_or_else(|| (text.to_owned(), false));
    };
    let Some(output) = object.get("output").and_then(Value::as_str) else {
        return (text.to_owned(), false);
    };
    let exit_code = object.get("exit_code").and_then(Value::as_i64).or_else(|| {
        object
            .get("metadata")
            .and_then(|metadata| metadata.get("exit_code"))
            .and_then(Value::as_i64)
    });
    (output.to_owned(), exit_code.is_some_and(|code| code != 0))
}

/// Codex also writes command results as plain text: a header with
/// `Exit code: N` or `Process exited with code N`, then `Output:` and the
/// output itself.
fn unwrap_text_output(text: &str) -> Option<(String, bool)> {
    let (header, output) = text
        .split_once("\nOutput:\n")
        .or_else(|| text.strip_suffix("\nOutput:").map(|header| (header, "")))?;
    let exit_code = header.lines().find_map(|line| {
        line.strip_prefix("Exit code: ")
            .or_else(|| line.strip_prefix("Process exited with code "))
            .and_then(|code| code.trim().parse::<i64>().ok())
    })?;
    Some((output.to_owned(), exit_code != 0))
}

fn redact_json_strings(value: &mut Value) {
    match value {
        Value::String(text) => *text = crate::redact::redact(text).into_owned(),
        Value::Array(values) => values.iter_mut().for_each(redact_json_strings),
        Value::Object(values) => values.values_mut().for_each(redact_json_strings),
        _ => {}
    }
}

/// Codex wraps instructions and environment dumps in pseudo-XML tags and
/// repeats them in every session. Indexing them buries real matches.
fn is_boilerplate(text: &str) -> bool {
    let t = text.trim_start();
    t.starts_with("<user_instructions>")
        || t.starts_with("<environment_context>")
        || t.starts_with("<ENVIRONMENT_CONTEXT>")
        || t.starts_with("<turn_context>")
        || t.starts_with("# AGENTS.md instructions")
        || t.starts_with("<INSTRUCTIONS>")
}

fn push(
    messages: &mut Vec<Message>,
    role: Role,
    text: &str,
    ts: Option<chrono::DateTime<chrono::Utc>>,
) {
    let text = text.trim();
    if !text.is_empty() {
        messages.push(Message {
            role,
            text: text.to_string(),
            ts,
            tool: None,
        });
    }
}

/// Whether a rollout's `session_meta` line marks a sub-agent thread. Shared
/// with the index, which reclassifies rows parsed before this was read.
pub(crate) fn is_subagent_meta(v: &Value) -> bool {
    v.pointer("/payload/thread_source").and_then(Value::as_str) == Some("subagent")
        || v.pointer("/payload/source/subagent").is_some()
}

/// Pull the command strings out of an `exec` tool snippet of the form
/// `tools.exec_command({cmd:"..."})`, decoding JS string escapes. A script
/// that runs several commands yields them joined with `; `. Returns None for
/// any other snippet so the caller keeps the raw input.
fn exec_command_cmd(input: &str) -> Option<String> {
    let cmds: Vec<String> = input
        .split("tools.exec_command(")
        .skip(1)
        .filter_map(js_cmd_literal)
        .collect();
    (!cmds.is_empty()).then(|| cmds.join("; "))
}

/// Decode the `cmd` string literal from one `exec_command` argument object.
fn js_cmd_literal(call: &str) -> Option<String> {
    let (_, after_key) = call.split_once("cmd")?;
    let rest = after_key.trim_start().strip_prefix(':')?.trim_start();
    let mut chars = rest.chars();
    let quote = chars.next()?;
    if !matches!(quote, '"' | '\'' | '`') {
        return None;
    }
    let mut cmd = String::new();
    while let Some(c) = chars.next() {
        match c {
            c if c == quote => return (!cmd.trim().is_empty()).then_some(cmd),
            '\\' => match chars.next()? {
                'n' => cmd.push('\n'),
                't' => cmd.push('\t'),
                'r' => cmd.push('\r'),
                other => cmd.push(other),
            },
            c => cmd.push(c),
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{ToolEvent, ToolPart};

    /// `scan` counts sessions the way `list` and `stats` do: a rollout whose
    /// session_meta names a subagent thread is not a session of its own, and
    /// compressed rollouts are judged the same way.
    #[test]
    fn report_counts_subagent_rollouts_apart_from_sessions() {
        let home = tempfile::tempdir().unwrap();
        let day = home
            .path()
            .join("sessions")
            .join("2026")
            .join("01")
            .join("01");
        std::fs::create_dir_all(&day).unwrap();
        let meta = |payload: &str| format!("{{\"type\":\"session_meta\",\"payload\":{payload}}}\n");
        let write = |name: &str, text: String| std::fs::write(day.join(name), text).unwrap();
        write("rollout-a-main.jsonl", meta(r#"{"cwd":"/repo"}"#));
        // Rollouts from before session_meta existed have no payload.
        write(
            "rollout-b-legacy.jsonl",
            "{\"id\":\"b\",\"instructions\":\"\"}\n".into(),
        );
        write(
            "rollout-c-worker.jsonl",
            meta(r#"{"cwd":"/repo","thread_source":"subagent"}"#),
        );
        std::fs::write(
            day.join("rollout-d-worker.jsonl.zst"),
            ruzstd::encoding::compress_to_vec(
                meta(r#"{"cwd":"/repo","source":{"subagent":{"thread_spawn":{"depth":1}}}}"#)
                    .as_bytes(),
                ruzstd::encoding::CompressionLevel::Fastest,
            ),
        )
        .unwrap();

        let report = crate::adapters::report(&Codex::in_home(home.path())).unwrap();
        assert_eq!((report.sessions, report.subagents), (2, 2));
    }

    /// An embedder points one adapter at each Codex install. The adapter must
    /// find that install's rollouts and claim only that install's rows for
    /// deletion reconciliation.
    #[test]
    fn in_home_discovers_that_installs_rollouts_and_scopes_reconciliation() {
        let home = tempfile::tempdir().unwrap();
        let day = home
            .path()
            .join("sessions")
            .join("2026")
            .join("01")
            .join("01");
        std::fs::create_dir_all(&day).unwrap();
        let file = day.join("rollout-2026-01-01T10-00-00-abc.jsonl");
        std::fs::write(
            &file,
            "{\"type\":\"session_meta\",\"payload\":{\"cwd\":\"/repo\"}}\n",
        )
        .unwrap();

        let adapter = Codex::in_home(home.path());
        let found = adapter.discover();
        assert!(!found.had_error);
        assert_eq!(found.files, vec![file.clone()]);

        let scope = adapter
            .reconcile_scope()
            .expect("an explicit install is scoped");
        assert!(
            file.to_string_lossy().starts_with(&scope),
            "{scope} must be a prefix of the discovered {}",
            file.display()
        );
        assert_eq!(
            Codex::default().reconcile_scope(),
            crate::adapters::root_scope(Codex::default().root().as_deref()),
            "the stock adapter speaks only for its own install"
        );
    }

    /// Codex marks a rollout a sub-agent's in its session_meta
    /// (`thread_source: "subagent"`, `source.subagent`). The adapter called
    /// every rollout a main session, so on one machine 2,925 of 4,725
    /// rollouts - sub-agent threads whose task arrives encrypted - filled
    /// `list`, `projects` and the recall hook as "(no user prompt)" rows.
    #[test]
    fn a_subagent_rollout_is_parsed_as_a_subagent() {
        let dir = tempfile::tempdir().unwrap();
        let write = |name: &str, meta: &str| {
            let file = dir.path().join(name);
            std::fs::write(
                &file,
                format!(
                    "{{\"timestamp\":\"2026-10-07T00:00:00Z\",\"type\":\"session_meta\",\"payload\":{meta}}}\n\
                     {{\"timestamp\":\"2026-10-07T00:00:01Z\",\"type\":\"response_item\",\"payload\":{{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{{\"type\":\"output_text\",\"text\":\"working\"}}]}}}}\n"
                ),
            )
            .unwrap();
            file
        };
        let main = write("main.jsonl", r#"{"cwd":"/repo","source":"cli"}"#);
        let by_thread = write(
            "sub1.jsonl",
            r#"{"cwd":"/repo","thread_source":"subagent","agent_path":"/root/worker"}"#,
        );
        let by_source = write(
            "sub2.jsonl",
            r#"{"cwd":"/repo","source":{"subagent":{"thread_spawn":{"depth":1}}}}"#,
        );
        let codex = Codex::default();
        assert!(!codex.parse(&main).unwrap().subagent);
        assert!(codex.parse(&by_thread).unwrap().subagent);
        assert!(codex.parse(&by_source).unwrap().subagent);
    }

    /// A patch Codex did not apply edited nothing. apply_patch checks every
    /// hunk before it writes, so a call that failed verification, or that the
    /// user aborted, wrote none of the files it names. Each output below is a
    /// shape real rollouts carry.
    fn failed_patch_rollout() -> String {
        let patch = |id: &str, name: &str, input: &str| {
            json!({"type":"response_item","payload":{"type":"custom_tool_call","call_id":id,"name":name,"input":input}}).to_string()
        };
        let output = |id: &str, output: Value| {
            json!({"type":"response_item","payload":{"type":"custom_tool_call_output","call_id":id,"output":output}}).to_string()
        };
        let one = |path: &str| {
            format!("*** Begin Patch\n*** Update File: {path}\n@@\n-a\n+b\n*** End Patch")
        };
        let script_failed = |error: &str| {
            json!([
                {"type":"input_text","text":"Script failed\nWall time 0.3 seconds\nOutput:\n"},
                {"type":"input_text","text":format!("Script error:\n{error}")}
            ])
        };
        [
            json!({"type":"session_meta","payload":{"cwd":"/repo"}}).to_string(),
            patch(
                "verify",
                "apply_patch",
                "*** Begin Patch\n*** Update File: src/a.rs\n@@\n-a\n+b\n*** Update File: src/b.rs\n@@\n-a\n+b\n*** End Patch",
            ),
            output(
                "verify",
                json!("apply_patch verification failed: Failed to find expected lines in src/b.rs:\na"),
            ),
            patch("exit", "apply_patch", &one("src/c.rs")),
            output(
                "exit",
                json!(r#"{"output":"Failed to find expected lines in src/c.rs","metadata":{"exit_code":1,"duration_seconds":0.0}}"#),
            ),
            patch("text", "apply_patch", &one("src/t.rs")),
            output(
                "text",
                json!("Exit code: 1\nWall time: 0 seconds\nOutput:\nFailed to find expected lines in src/t.rs"),
            ),
            patch("process", "apply_patch", &one("src/u.rs")),
            output(
                "process",
                json!("Process exited with code 1\nOutput:\nFailed to read file to update src/u.rs"),
            ),
            patch("abort", "apply_patch", &one("src/d.rs")),
            output("abort", json!("aborted by user after 4.2s")),
            patch("block", "apply_patch", &one("src/v.rs")),
            output(
                "block",
                json!(r#"[{"type":"text","text":"aborted by user after 4.2s"}]"#),
            ),
            patch(
                "script",
                "exec",
                &format!("text(await tools.apply_patch({:?}))", one("src/e.rs")),
            ),
            output(
                "script",
                script_failed("apply_patch verification failed: Failed to find expected lines in src/e.rs:\na"),
            ),
            // Applied: these stay.
            patch("ok", "apply_patch", &one("src/ok.rs")),
            output(
                "ok",
                json!(r#"{"output":"Success. Updated the following files:\nM src/ok.rs\n","metadata":{"exit_code":0,"duration_seconds":0.0}}"#),
            ),
            patch("pending", "apply_patch", &one("src/pending.rs")),
            // A script that failed elsewhere may have applied its patch, and of
            // two patches in one script the first may have applied.
            patch(
                "other",
                "exec",
                &format!("text(await tools.apply_patch({:?})); boom()", one("src/f.rs")),
            ),
            output("other", script_failed("ReferenceError: boom is not defined")),
            // A script that applied its patch and then printed the phrase.
            patch(
                "printed",
                "exec",
                &format!("text(await tools.apply_patch({:?})); text(log)", one("src/p.rs")),
            ),
            output(
                "printed",
                json!([
                    {"type":"input_text","text":"Script completed\nWall time 0.2 seconds\nOutput:\n"},
                    {"type":"input_text","text":"Success. Updated the following files:\nM src/p.rs\nlog: apply_patch verification failed: Failed to find expected lines"}
                ]),
            ),
            patch(
                "two",
                "exec",
                &format!(
                    "await tools.apply_patch({:?}); await tools.apply_patch({:?})",
                    one("src/g.rs"),
                    one("src/h.rs")
                ),
            ),
            output(
                "two",
                script_failed("apply_patch verification failed: Failed to find expected lines in src/h.rs:\na"),
            ),
            // Failed once, applied on the retry.
            patch("first", "apply_patch", &one("src/r.rs")),
            output(
                "first",
                json!("apply_patch verification failed: Failed to find expected lines in src/r.rs:\na"),
            ),
            patch("retry", "apply_patch", &one("src/r.rs")),
            output(
                "retry",
                json!(r#"{"output":"Success. Updated the following files:\nM src/r.rs\n","metadata":{"exit_code":0}}"#),
            ),
        ]
        .join("\n")
            + "\n"
    }

    const APPLIED: [&str; 7] = [
        "src/f.rs",
        "src/g.rs",
        "src/h.rs",
        "src/ok.rs",
        "src/p.rs",
        "src/pending.rs",
        "src/r.rs",
    ];

    fn sorted(mut paths: Vec<String>) -> Vec<String> {
        paths.sort();
        paths
    }

    #[test]
    fn a_patch_codex_did_not_apply_edited_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("rollout-2026-10-01T00-00-00-abc.jsonl");
        std::fs::write(&file, failed_patch_rollout()).unwrap();
        let session = Codex::default().parse(&file).unwrap();
        assert_eq!(sorted(session.touched), APPLIED);
    }

    /// The results of a rollout by call: whether each is an error.
    fn errors(rollout: &str) -> Vec<(String, bool)> {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("rollout-2026-10-01T00-00-00-abc.jsonl");
        std::fs::write(&file, rollout).unwrap();
        let session = Codex::default().parse(&file).unwrap();
        session
            .messages
            .into_iter()
            .filter_map(|m| match m.tool {
                Some(ToolEvent::Part(ToolPart::Result(r))) => Some((r.call_id?, r.is_error)),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_patch_codex_did_not_apply_is_shown_as_an_error() {
        let failed: Vec<String> = errors(&failed_patch_rollout())
            .into_iter()
            .filter_map(|(id, is_error)| is_error.then_some(id))
            .collect();
        // `other` and `two` are scripts that failed. `printed` only printed the phrase.
        let expected = [
            "verify", "exit", "text", "process", "abort", "block", "script", "other", "two",
            "first",
        ];
        assert_eq!(failed, expected);
    }

    /// Codex says so in place of the output, whatever the tool was.
    #[test]
    fn a_call_the_user_aborted_is_shown_as_an_error() {
        let aborted = [
            json!("aborted by user after 4.2s"),
            json!("aborted by user after 12s"),
            json!("aborted by user"),
            json!("Wall time: 10.0 seconds\naborted by user"),
            json!(r#"[{"type":"text","text":"aborted by user after 31.5s"}]"#),
            json!([{"type":"input_text","text":"aborted by user after 0.4s"}]),
        ];
        let printed = [
            json!("aborted by user after 4.2s\nand then it went on"),
            json!("aborted by user after three tries"),
            json!("the log ends here:\naborted by user"),
            json!("the job was aborted by user after 4.2s"),
            json!(r#"{"output":"aborted by user after 4.2s","metadata":{"exit_code":0}}"#),
            json!("Exit code: 0\nWall time: 1 seconds\nOutput:\naborted by user"),
            json!(
                r#"[{"type":"text","text":"aborted by user after 4.2s"},{"type":"text","text":"x"}]"#
            ),
        ];
        for (kind, name) in [("function_call", "shell"), ("custom_tool_call", "exec")] {
            for (outputs, expected) in [(&aborted[..], true), (&printed[..], false)] {
                for output in outputs {
                    let rollout = [
                        json!({"type":"session_meta","payload":{"cwd":"/repo"}}),
                        json!({"type":"response_item","payload":{"type":kind,"call_id":"c","name":name,"arguments":"{}","input":"x"}}),
                        json!({"type":"response_item","payload":{"type":format!("{kind}_output"),"call_id":"c","output":output}}),
                    ];
                    let rollout = rollout.map(|line| line.to_string() + "\n").concat();
                    let got = errors(&rollout);
                    assert_eq!(got, [("c".to_owned(), expected)], "{kind} {output}");
                }
            }
        }
    }

    /// A patch that names no file is one that failed as well.
    #[test]
    fn a_patch_codex_could_not_read_is_shown_as_an_error() {
        let rollout = [
            json!({"type":"session_meta","payload":{"cwd":"/repo"}}),
            json!({"type":"response_item","payload":{"type":"custom_tool_call","call_id":"c","name":"apply_patch","input":"*** Begin Patch\nnothing\n*** End Patch"}}),
            json!({"type":"response_item","payload":{"type":"custom_tool_call_output","call_id":"c","output":"apply_patch verification failed: invalid hunk at line 2"}}),
        ];
        let rollout = rollout.map(|line| line.to_string() + "\n").concat();
        assert_eq!(errors(&rollout), [("c".to_owned(), true)]);
    }

    /// The same when the patches sit in the middle of a windowed rollout.
    #[test]
    fn a_windowed_rollout_drops_the_patches_codex_did_not_apply() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("rollout-2026-10-01T00-00-00-abc.jsonl");
        let filler = |i: usize| {
            json!({"type":"response_item","payload":{"type":"function_call_output","call_id":format!("x{i}"),"output":"x".repeat(200)}}).to_string() + "\n"
        };
        let mut body = (0..10).map(filler).collect::<String>();
        body.push_str(&failed_patch_rollout());
        body.extend((10..20).map(filler));
        std::fs::write(&file, body).unwrap();
        crate::util::TEST_WINDOW.with(|w| w.set(Some((2_000, 600, 600))));
        let session = Codex::default().parse(&file).unwrap();
        crate::util::TEST_WINDOW.with(|w| w.set(None));
        assert!(session.title.starts_with("[large]"), "{}", session.title);
        assert_eq!(sorted(session.touched), APPLIED);
    }

    /// The same for a Codex rollout: its patches in the middle of a windowed
    /// file are still the files it edited.
    #[test]
    fn a_windowed_rollout_keeps_every_file_it_patched() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("rollout-2026-10-01T00-00-00-abc.jsonl");
        let mut body =
            String::from("{\"type\":\"session_meta\",\"payload\":{\"cwd\":\"/repo\"}}\n");
        for i in 0..30 {
            body.push_str(&format!(
                "{{\"type\":\"response_item\",\"payload\":{{\"type\":\"custom_tool_call\",\"call_id\":\"c{i}\",\"name\":\"apply_patch\",\"input\":\"*** Begin Patch\\n*** Update File: src/f{i}.rs\\n@@\\n-a\\n+b\\n*** End Patch\"}}}}\n"
            ));
            body.push_str(&format!(
                "{{\"type\":\"response_item\",\"payload\":{{\"type\":\"function_call\",\"call_id\":\"s{i}\",\"name\":\"shell\",\"arguments\":\"{{\\\"cmd\\\":\\\"apply_patch <<EOF\\\\n*** Begin Patch\\\\n*** Add File: src/g{i}.rs\\\\n+x\\\\n*** End Patch\\\\nEOF\\\"}}\"}}}}\n"
            ));
        }
        std::fs::write(&file, body).unwrap();
        crate::util::TEST_WINDOW.with(|w| w.set(Some((2_000, 600, 600))));
        let session = Codex::default().parse(&file).unwrap();
        crate::util::TEST_WINDOW.with(|w| w.set(None));
        assert!(session.title.starts_with("[large]"), "{}", session.title);
        assert_eq!(session.touched.len(), 60, "{:?}", session.touched);
        assert!(session.touched.contains(&"src/f15.rs".to_string()));
        assert!(session.touched.contains(&"src/g15.rs".to_string()));
    }

    /// Only conversation is kept from the middle. A `compacted` record carries
    /// the whole replacement history, so it contains `"type":"message"` too;
    /// kept, 205 of them filled the 64 MB budget of a real 1.1 GB rollout and
    /// 5025 of its 6960 conversation lines were dropped. A tool's output that
    /// merely mentions `user_message` is not conversation either.
    #[test]
    fn only_conversation_records_are_kept_from_the_middle() {
        let t = |line: &str| conversation_line(line);
        assert!(t(
            r#"{"timestamp":"t","type":"event_msg","payload":{"type":"user_message","message":"hi"}}"#
        ));
        assert!(t(
            r#"{"timestamp":"t","type":"event_msg","payload":{"type":"agent_message","message":"ok"}}"#
        ));
        assert!(t(
            r#"{"timestamp":"t","type":"response_item","payload":{"type":"message","role":"user","content":[]}}"#
        ));
        assert!(t(
            r#"{"type":"response_item","payload":{"type":"message","role":"assistant","content":[]}}"#
        ));
        // Older rollouts wrote a message at the top level.
        assert!(t(
            r#"{"type":"message","role":"user","content":[{"type":"input_text","text":"hi"}]}"#
        ));
        assert!(!t(
            r#"{"timestamp":"t","type":"compacted","payload":{"message":"","replacement_history":[{"type":"message","role":"user","content":[]}]}}"#
        ));
        assert!(!t(
            r#"{"timestamp":"t","type":"response_item","payload":{"type":"function_call_output","call_id":"c","output":{"content":[{"type":"message","text":"from a tool"}]}}}"#
        ));
    }

    /// The same for a Codex rollout's conversation.
    #[test]
    fn a_windowed_rollout_keeps_the_conversation_in_between() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("rollout-2026-10-01T00-00-00-abc.jsonl");
        let mut body =
            String::from("{\"type\":\"session_meta\",\"payload\":{\"cwd\":\"/repo\"}}\n");
        for i in 0..30 {
            body.push_str(&format!(
                "{{\"type\":\"event_msg\",\"payload\":{{\"type\":\"user_message\",\"message\":\"question number {i}\"}}}}\n"
            ));
            body.push_str(&format!(
                "{{\"type\":\"response_item\",\"payload\":{{\"type\":\"message\",\"role\":\"user\",\"content\":[{{\"type\":\"input_text\",\"text\":\"question number {i}\"}}]}}}}\n"
            ));
            body.push_str(&format!(
                "{{\"type\":\"response_item\",\"payload\":{{\"type\":\"function_call_output\",\"call_id\":\"c{i}\",\"output\":\"bulky output {i}\"}}}}\n"
            ));
            body.push_str(&format!(
                "{{\"type\":\"event_msg\",\"payload\":{{\"type\":\"agent_message\",\"message\":\"answer number {i}\"}}}}\n"
            ));
        }
        std::fs::write(&file, body).unwrap();
        crate::util::TEST_WINDOW.with(|w| w.set(Some((2_000, 600, 600))));
        let session = Codex::default().parse(&file).unwrap();
        crate::util::TEST_WINDOW.with(|w| w.set(None));
        assert!(session.title.starts_with("[large]"), "{}", session.title);
        let text = |role: Role| -> Vec<String> {
            session
                .messages
                .iter()
                .filter(|m| m.role == role)
                .map(|m| m.text.clone())
                .collect()
        };
        let questions: Vec<String> = (0..30).map(|i| format!("question number {i}")).collect();
        let answers: Vec<String> = (0..30).map(|i| format!("answer number {i}")).collect();
        assert_eq!(text(Role::User), questions, "each prompt once");
        assert_eq!(text(Role::Assistant), answers);
    }
}
