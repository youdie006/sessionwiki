use super::*;
const LIVE: &str = include_str!("../../../tests/fixtures/antigravity/agy-1.5.7-linux.jsonl");
fn transcript(home: &Path, variant: &str, id: &str, name: &str, content: &str) -> PathBuf {
    let p = home
        .join(variant)
        .join("brain")
        .join(id)
        .join(".system_generated/logs")
        .join(name);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(&p, content).unwrap();
    p
}
fn edit_log(status: &str) -> String {
    [json!({"step_index":0,"type":"USER_INPUT","created_at":"2026-11-13T12:00:00Z","content":"<USER_REQUEST>Update auth</USER_REQUEST>","cwd":"/work/example"}),
    json!({"step_index":1,"type":"PLANNER_RESPONSE","tool_calls":[{"name":"edit_file","args":{"Path":"src/auth.rs","Replacement":"token = secret","api_key":"sk-test_abcdefghijklmnopqrstuvwxyz0123456789"}}]}),
    json!({"step_index":2,"type":"GENERIC","status":status,"content":"Edit result"})].iter().map(|v|v.to_string()+"\n").collect()
}
#[test]
fn native_capture_parses_messages_and_paired_tools() {
    let tmp = tempfile::tempdir().unwrap();
    // macOS temp dirs sit behind the /var symlink; store keys are canonical.
    let home = tmp.path().canonicalize().unwrap();
    let path = transcript(
        &home,
        "antigravity-cli",
        "cli-session",
        "transcript.jsonl",
        LIVE,
    );
    let a = Antigravity::cli_in_home(&home);
    let store = a.store().unwrap();
    assert_eq!(store.keys.len(), 1);
    assert!(!store.had_error);
    let s = crate::adapters::parse_session_key(&a, &store.keys[0].0).unwrap();
    assert_eq!(s.title, "Inspect the example project");
    assert_eq!(
        s.project, "antigravity",
        "a nested read is not a workspace root"
    );
    assert_eq!(
        s.messages.iter().filter(|m| m.role == Role::User).count(),
        1
    );
    assert_eq!(
        s.messages.iter().filter(|m| m.role == Role::Tool).count(),
        3
    );
    assert!(s.edits.is_empty());
    assert_eq!(a.parse(&path).unwrap().id, s.id);
    assert!(a.modified_at(&store.keys[0].0).is_some());
}
#[test]
fn roots_are_independent_and_ids_do_not_collide() {
    let h = tempfile::tempdir().unwrap();
    for v in ["antigravity", "antigravity-cli"] {
        transcript(h.path(), v, "same-id", "transcript.jsonl", LIVE);
    }
    let ide = Antigravity::in_home(h.path());
    let cli = Antigravity::cli_in_home(h.path());
    let a = ide.store().unwrap();
    let b = cli.store().unwrap();
    assert_eq!(a.keys.len(), 1);
    assert_eq!(b.keys.len(), 1);
    assert_ne!(
        ide.parse_key(&a.keys[0].0).unwrap().id,
        cli.parse_key(&b.keys[0].0).unwrap().id
    );
    assert_ne!(ide.reconcile_scope(), cli.reconcile_scope());
    assert!(a.keys[0].0.starts_with(
        ide.reconcile_scope()
            .unwrap()
            .trim_end_matches(std::path::MAIN_SEPARATOR)
    ));
}
#[test]
fn full_and_compact_share_a_key_and_metadata_fingerprint() {
    let tmp = tempfile::tempdir().unwrap();
    // macOS temp dirs sit behind the /var symlink; store keys are canonical.
    let h = tmp.path().canonicalize().unwrap();
    let compact = transcript(&h, "antigravity-cli", "s", "transcript.jsonl", LIVE);
    let a = Antigravity::cli_in_home(&h);
    let old = a.store().unwrap();
    let id = a.parse_key(&old.keys[0].0).unwrap().id;
    let full = transcript(
        &h,
        "antigravity-cli",
        "s",
        "transcript_full.jsonl",
        &LIVE.replace(
            "Inspecting the example project.",
            "Full reply without truncation.",
        ),
    );
    let new = a.store().unwrap();
    assert_eq!(old.keys[0].0, new.keys[0].0);
    assert_ne!(old.keys[0].1, new.keys[0].1);
    let s = a.parse_key(&new.keys[0].0).unwrap();
    assert_eq!(s.id, id);
    assert!(s
        .messages
        .iter()
        .any(|m| m.text == "Full reply without truncation."));
    std::fs::remove_file(full).unwrap();
    assert_eq!(a.parse(&compact).unwrap().id, id);
}
#[test]
fn a_stale_full_log_does_not_hide_new_compact_turns() {
    let h = tempfile::tempdir().unwrap();
    let compact = transcript(h.path(), "antigravity-cli", "s", "transcript.jsonl", LIVE);
    let full = transcript(
        h.path(),
        "antigravity-cli",
        "s",
        "transcript_full.jsonl",
        LIVE,
    );
    let a = Antigravity::cli_in_home(h.path());
    let before = a.store().unwrap();
    let newer = format!(
        "{LIVE}{}\n",
        json!({"step_index":7,"type":"USER_INPUT","content":"A new live turn"})
    );
    std::fs::write(&compact, &newer).unwrap();
    let after = a.store().unwrap();
    assert_ne!(before.keys[0].1, after.keys[0].1);
    let s = a.parse_key(&after.keys[0].0).unwrap();
    assert!(s.messages.iter().any(|m| m.text == "A new live turn"));
    let id = s.id;
    // Once the full log catches up, its richer content wins at equal coverage.
    std::fs::write(
        &full,
        newer.replace("A new live turn", "The full untruncated turn"),
    )
    .unwrap();
    let s = a.parse_key(&after.keys[0].0).unwrap();
    assert_eq!(s.id, id);
    assert!(s
        .messages
        .iter()
        .any(|m| m.text == "The full untruncated turn"));
}
#[test]
fn only_completed_edits_are_evidence_and_arguments_are_redacted() {
    let h = tempfile::tempdir().unwrap();
    let a = Antigravity::cli_in_home(h.path());
    for status in ["DONE", "ERROR", "RUNNING"] {
        let p = transcript(
            h.path(),
            "antigravity-cli",
            "s",
            "transcript.jsonl",
            &edit_log(status),
        );
        let s = crate::adapters::parse_session(&a, &p).unwrap();
        assert_eq!(s.edits.len(), usize::from(status == "DONE"));
        assert!(
            !format!("{:?}", s.messages).contains("sk-test_abcdefghijklmnopqrstuvwxyz0123456789")
        );
    }
}
#[test]
fn windowed_transcripts_keep_middle_edit_provenance() {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            crate::util::TEST_WINDOW.with(|w| w.set(None));
        }
    }
    let h = tempfile::tempdir().unwrap();
    let mut text = edit_log("DONE");
    text.push_str(&format!(
        "{}\n",
        json!({"step_index":3,"type":"GENERIC","content":"x".repeat(8000)})
    ));
    let p = transcript(h.path(), "antigravity-cli", "s", "transcript.jsonl", &text);
    let a = Antigravity::cli_in_home(h.path());
    let whole = a.parse(&p).unwrap();
    crate::util::TEST_WINDOW.with(|w| w.set(Some((400, 100, 120))));
    let _reset = Reset;
    let window = a.parse(&p).unwrap();
    assert_eq!(whole.edits.len(), window.edits.len());
    assert_eq!(window.edits[0].path, "src/auth.rs");
}
#[test]
fn malformed_lines_and_empty_files_are_tolerated() {
    let h = tempfile::tempdir().unwrap();
    let a = Antigravity::in_home(h.path());
    let p = transcript(
        h.path(),
        "antigravity",
        "s",
        "transcript.jsonl",
        &(LIVE.to_owned() + "\n{bad json"),
    );
    assert!(a.parse(&p).is_ok());
    std::fs::write(&p, "").unwrap();
    assert!(a
        .parse_key(
            p.parent()
                .unwrap()
                .parent()
                .unwrap()
                .parent()
                .unwrap()
                .to_str()
                .unwrap()
        )
        .is_err());
}
#[test]
fn native_summary_supplies_workspace_title_and_parent() {
    let h = tempfile::tempdir().unwrap();
    transcript(h.path(), "antigravity-cli", "s", "transcript.jsonl", LIVE);
    let db = h.path().join("antigravity-cli/conversation_summaries.db");
    let c = rusqlite::Connection::open(&db).unwrap();
    c.execute_batch("CREATE TABLE conversation_summaries(conversation_id TEXT,title TEXT,workspace_uris TEXT,parent_conversation_id TEXT); INSERT INTO conversation_summaries VALUES('s','Native title','[\"file:///work/my%20project\"]','parent')").unwrap();
    let a = Antigravity::cli_in_home(h.path());
    let store = a.store().unwrap();
    let s = a.parse_key(&store.keys[0].0).unwrap();
    assert_eq!(s.project, "/work/my project");
    assert_eq!(s.title, "Native title");
    assert!(s.subagent);
}
#[test]
fn uri_decoding_handles_unicode_and_windows() {
    assert_eq!(
        file_uri("file:///C:/work/a%20b"),
        Some("C:/work/a b".into())
    );
    assert_eq!(
        file_uri("file:///work/λ%20test"),
        Some("/work/λ test".into())
    );
    assert_eq!(file_uri("https://example.test/path"), None);
}
#[test]
fn malformed_percent_escapes_do_not_panic() {
    assert_eq!(file_uri("file:///work/%€"), Some("/work/%€".into()));
}
#[cfg(unix)]
#[test]
fn symlinked_transcripts_cannot_escape_the_conversation() {
    let h = tempfile::tempdir().unwrap();
    let p = transcript(h.path(), "antigravity-cli", "s", "transcript.jsonl", LIVE);
    let outside = h.path().join("outside.jsonl");
    std::fs::write(&outside, LIVE).unwrap();
    std::fs::remove_file(&p).unwrap();
    std::os::unix::fs::symlink(outside, &p).unwrap();
    let a = Antigravity::cli_in_home(h.path());
    assert!(a.store().unwrap().had_error);
    assert!(a
        .parse_key(
            p.parent()
                .unwrap()
                .parent()
                .unwrap()
                .parent()
                .unwrap()
                .to_str()
                .unwrap()
        )
        .is_err());
}
#[test]
fn nullable_summary_fields_do_not_discard_other_conversations() {
    let h = tempfile::tempdir().unwrap();
    for id in ["empty", "good"] {
        transcript(h.path(), "antigravity-cli", id, "transcript.jsonl", LIVE);
    }
    let c = rusqlite::Connection::open(h.path().join("antigravity-cli/conversation_summaries.db"))
        .unwrap();
    c.execute_batch("CREATE TABLE conversation_summaries(conversation_id TEXT,title TEXT,workspace_uris TEXT,parent_conversation_id TEXT); INSERT INTO conversation_summaries VALUES('empty',NULL,NULL,NULL); INSERT INTO conversation_summaries VALUES('good','Valid native title','[\"file:///work/example\"]',NULL)").unwrap();
    let a = Antigravity::cli_in_home(h.path());
    let before = a.store().unwrap();
    let good = before
        .keys
        .iter()
        .find(|(k, _)| k.ends_with("good"))
        .unwrap();
    assert_eq!(a.parse_key(&good.0).unwrap().title, "Valid native title");
    c.execute(
        "UPDATE conversation_summaries SET title='Other update' WHERE conversation_id='empty'",
        [],
    )
    .unwrap();
    let after = a.store().unwrap();
    assert_eq!(
        good.1,
        after
            .keys
            .iter()
            .find(|(k, _)| k.ends_with("good"))
            .unwrap()
            .1,
        "unrelated metadata must not invalidate this conversation"
    );
}

const AGY_1014: &str = include_str!("../../../tests/fixtures/antigravity/agy-1.0.14-linux.jsonl");
#[test]
fn typed_capture_pairs_out_of_order_results_and_edits() {
    let h = tempfile::tempdir().unwrap();
    let p = transcript(
        h.path(),
        "antigravity-cli",
        "s",
        "transcript.jsonl",
        AGY_1014,
    );
    let s = parse_transcript(&p, "s").unwrap();
    let encoded = serde_json::to_value(&s.messages).unwrap().to_string();
    for id in ["2:0", "2:1", "6:0"] {
        assert!(encoded.matches(id).count() >= 2, "{id}: {encoded}");
    }
    assert_eq!(s.edits.len(), 1);
    assert_eq!(s.edits[0].kind, EditKind::Edit);
    assert_eq!(s.touched, vec!["/work/sample.txt"]);
    assert!(s.edits[0].snippet.contains("beta"));
    assert!(s.edits[0].snippet.contains("gamma"));
    assert!(!encoded.contains("Resuming from a compaction"));
}
#[test]
fn typed_failure_and_bookkeeping_do_not_create_edits() {
    let h = tempfile::tempdir().unwrap();
    for (status, error) in [
        ("ERROR", false),
        ("DONE", true),
        ("RUNNING", false),
        ("PENDING", false),
    ] {
        let mut steps: Vec<Value> = AGY_1014
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        for v in &mut steps {
            if kind(v) == "CODE_ACTION" {
                v["status"] = json!(status);
                v["is_error"] = json!(error);
            }
        }
        steps.push(json!({"step_index": 3, "type":"TASK_BOUNDARY", "status":"DONE"}));
        steps.push(json!({"step_index": 3, "type":"SYSTEM_MESSAGE", "status":"DONE"}));
        let data = steps
            .iter()
            .map(|v| v.to_string() + "\n")
            .collect::<String>();
        let p = transcript(h.path(), "antigravity-cli", "s", "transcript.jsonl", &data);
        assert!(parse_transcript(&p, "s").unwrap().edits.is_empty());
    }
}
#[test]
fn missing_optional_columns_keep_available_metadata_and_activity() {
    let h = tempfile::tempdir().unwrap();
    let p = transcript(h.path(), "antigravity-cli", "s", "transcript.jsonl", LIVE);
    std::fs::File::open(&p)
        .unwrap()
        .set_times(
            std::fs::FileTimes::new()
                .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1600000000)),
        )
        .unwrap();
    let c = rusqlite::Connection::open(h.path().join("antigravity-cli/conversation_summaries.db"))
        .unwrap();
    c.execute_batch("CREATE TABLE conversation_summaries(conversation_id TEXT,title TEXT,parent_conversation_id TEXT); INSERT INTO conversation_summaries VALUES('s','Native','parent')").unwrap();
    let a = Antigravity::cli_in_home(h.path());
    let store = a.store().unwrap();
    let key = &store.keys[0].0;
    let s = a.parse_key(key).unwrap();
    assert_eq!(s.title, "Native");
    assert!(s.subagent);
    assert_eq!(a.modified_at(key).unwrap().timestamp(), 1600000000);
    assert!(a.sync_activity_at(key, true) > a.modified_at(key));
    let report = crate::adapters::report(&a).unwrap();
    assert_eq!(report.newest.unwrap().timestamp(), 1600000000);
}

#[test]
fn typed_results_skip_incompatible_pending_edits() {
    use crate::model::{ToolEvent, ToolPart};
    let h = tempfile::tempdir().unwrap();
    for (result_type, call_name) in [
        ("VIEW_FILE", "view_file"),
        ("LIST_DIRECTORY", "list_dir"),
        ("RUN_COMMAND", "run_command"),
        ("SEARCH_WEB", "search_web"),
        ("GREP_SEARCH", "grep_search"),
    ] {
        let data = [
            json!({"step_index":0,"type":"PLANNER_RESPONSE","tool_calls":[
                {"name":"replace_file_content","args":{"TargetFile":"/work/sample.txt","TargetContent":"old","ReplacementContent":"new"}},
                {"name":call_name,"args":{}}
            ]}),
            json!({"step_index":1,"type":result_type,"source":"MODEL","status":"DONE","content":"read-only result"}),
        ].iter().map(|v| v.to_string()+"\n").collect::<String>();
        let p = transcript(h.path(), "antigravity-cli", "s", "transcript.jsonl", &data);
        let s = parse_transcript(&p, "s").unwrap();
        assert!(s.edits.is_empty(), "{result_type}");
        assert!(s.touched.is_empty(), "{result_type}");
        let result = s
            .messages
            .iter()
            .find_map(|m| match &m.tool {
                Some(ToolEvent::Part(ToolPart::Result(r))) => Some(r),
                _ => None,
            })
            .unwrap();
        assert_eq!(result.call_id.as_deref(), Some("0:1"), "{result_type}");
    }
}

#[test]
fn preferred_log_uses_completion_before_full_format() {
    let h = tempfile::tempdir().unwrap();
    let running =
        json!({"step_index":4,"type":"CODE_ACTION","status":"RUNNING","content":"pending"})
            .to_string();
    let done = running.replace("RUNNING", "DONE");
    let full = transcript(
        h.path(),
        "antigravity-cli",
        "s",
        "transcript_full.jsonl",
        &done,
    );
    let compact = transcript(h.path(), "antigravity-cli", "s", "transcript.jsonl", &done);
    let dir = full.parent().unwrap().parent().unwrap().parent().unwrap();
    // Compact is newer on disk even when its step content is identical.
    std::fs::File::open(&full)
        .unwrap()
        .set_times(std::fs::FileTimes::new().set_modified(std::time::UNIX_EPOCH))
        .unwrap();
    assert_eq!(preferred(dir).unwrap(), full);
    std::fs::write(&full, running).unwrap();
    assert_eq!(preferred(dir).unwrap(), compact);
}

#[test]
fn unmatched_typed_result_stays_orphaned_after_summary_folding() {
    use crate::model::ToolEvent;
    let h = tempfile::tempdir().unwrap();
    for indexed in [false, true] {
        let mut steps = [
            json!({"type":"PLANNER_RESPONSE","tool_calls":[{"name":"replace_file_content","args":{"TargetFile":"/work/sample.txt","ReplacementContent":"new"}}]}),
            json!({"type":"VIEW_FILE","status":"DONE","content":"Unique unrelated view output"}),
        ];
        if indexed {
            for (i, step) in steps.iter_mut().enumerate() {
                step["step_index"] = json!(i);
            }
        }
        let data = steps
            .iter()
            .map(|v| v.to_string() + "\n")
            .collect::<String>();
        let p = transcript(h.path(), "antigravity-cli", "s", "transcript.jsonl", &data);
        let mut s = parse_transcript(&p, "s").unwrap();
        assert!(s.edits.is_empty());
        crate::tool_summary::fold_tool_parts(&mut s);
        assert_eq!(s.messages.len(), 2);
        let Some(ToolEvent::Summary(edit)) = &s.messages[0].tool else {
            panic!("missing edit summary")
        };
        assert_eq!(edit.name, "replace_file_content");
        assert!(edit.output.is_none());
        assert!(edit.is_error.is_none());
        assert!(s.messages[0].text.ends_with(" ⇒ pending"));
        let Some(ToolEvent::Summary(orphan)) = &s.messages[1].tool else {
            panic!("missing orphan summary")
        };
        assert_eq!(
            orphan.output.as_deref(),
            Some("Unique unrelated view output")
        );
    }
}

#[test]
fn unindexed_steps_have_distinct_ids_and_fold_compatible_results() {
    use crate::model::{ToolEvent, ToolPart};
    let h = tempfile::tempdir().unwrap();
    let data = [
        json!({"type":"PLANNER_RESPONSE","tool_calls":[{"name":"replace_file_content","args":{"TargetFile":"/work/sample.txt","ReplacementContent":"new"}}]}),
        json!({"type":"PLANNER_RESPONSE","tool_calls":[{"name":"view_file","args":{}}]}),
        json!({"type":"VIEW_FILE","status":"DONE","content":"Unindexed view output"}),
        json!({"type":"CODE_ACTION","status":"DONE","content":"Unindexed edit output"}),
    ].iter().map(|v| v.to_string()+"\n").collect::<String>();
    let p = transcript(h.path(), "antigravity-cli", "s", "transcript.jsonl", &data);
    let mut s = parse_transcript(&p, "s").unwrap();
    let ids: Vec<_> = s
        .messages
        .iter()
        .filter_map(|m| match &m.tool {
            Some(ToolEvent::Part(ToolPart::Call(c))) => c.id.clone(),
            _ => None,
        })
        .collect();
    assert_eq!(ids.len(), 2);
    assert_ne!(ids[0], ids[1]);
    let links: Vec<_> = s
        .messages
        .iter()
        .filter_map(|m| match &m.tool {
            Some(ToolEvent::Part(ToolPart::Result(r))) => r.call_id.clone(),
            _ => None,
        })
        .collect();
    assert_eq!(links, vec![ids[1].clone(), ids[0].clone()]);
    assert_eq!(s.edits.len(), 1);
    crate::tool_summary::fold_tool_parts(&mut s);
    assert_eq!(s.messages.len(), 2);
    for (i, output) in ["Unindexed edit output", "Unindexed view output"]
        .iter()
        .enumerate()
    {
        let Some(ToolEvent::Summary(summary)) = &s.messages[i].tool else {
            panic!("missing linked summary")
        };
        assert_eq!(summary.output.as_deref(), Some(*output));
        assert_eq!(summary.is_error, Some(false));
    }
}

#[test]
fn cancelled_results_are_errors_without_edit_provenance() {
    use crate::model::{ToolEvent, ToolPart};
    let h = tempfile::tempdir().unwrap();
    for status in ["CANCELLED", "CANCELED"] {
        for step_type in ["GENERIC", "CODE_ACTION"] {
            let data = edit_log(status).replace("GENERIC", step_type);
            let p = transcript(h.path(), "antigravity-cli", "s", "transcript.jsonl", &data);
            let mut s = parse_transcript(&p, "s").unwrap();
            let result = s
                .messages
                .iter()
                .find_map(|m| match &m.tool {
                    Some(ToolEvent::Part(ToolPart::Result(r))) => Some(r),
                    _ => None,
                })
                .unwrap();
            assert!(result.is_error, "{status} {step_type}");
            assert_eq!(result.call_id.as_deref(), Some("1:0"));
            assert!(s.edits.is_empty());
            assert!(s.touched.is_empty());
            crate::tool_summary::fold_tool_parts(&mut s);
            let summary = s
                .messages
                .iter()
                .find_map(|m| match &m.tool {
                    Some(ToolEvent::Summary(s)) if s.name == "edit_file" => Some(s),
                    _ => None,
                })
                .unwrap();
            assert_eq!(summary.is_error, Some(true));
        }
    }
}

#[test]
fn nonterminal_results_do_not_finish_or_consume_pending_calls() {
    let h = tempfile::tempdir().unwrap();
    for step_type in ["GENERIC", "CODE_ACTION"] {
        for status in ["RUNNING", "PENDING", "QUEUED"] {
            let data = edit_log(status).replace("GENERIC", step_type);
            let p = transcript(h.path(), "antigravity-cli", "s", "transcript.jsonl", &data);
            let mut s = parse_transcript(&p, "s").unwrap();
            crate::tool_summary::fold_tool_parts(&mut s);
            assert!(s.messages.last().unwrap().text.ends_with(" ⇒ pending"));
            assert!(s.edits.is_empty());
            let completed = format!(
                "{data}{}\n",
                json!({"step_index":3,"type":step_type,"status":"DONE","content":"Final output"})
            );
            std::fs::write(&p, completed).unwrap();
            let mut s = parse_transcript(&p, "s").unwrap();
            assert_eq!(s.edits.len(), 1);
            crate::tool_summary::fold_tool_parts(&mut s);
            assert!(s.messages.last().unwrap().text.contains(" ⇒ ok"));
            assert_eq!(s.messages.len(), 2);
        }
    }
}

#[test]
fn windowed_duplicate_indices_never_link_to_a_different_occurrence() {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            crate::util::TEST_WINDOW.with(|w| w.set(None));
        }
    }
    let h = tempfile::tempdir().unwrap();
    for duplicate_planners in [false, true] {
        let steps = [
            json!({"step_index":0,"type":"PLANNER_RESPONSE","tool_calls":[{"name":"view_file","args":{}}]}),
            json!({"step_index":if duplicate_planners {0} else {1},"type":"PLANNER_RESPONSE","tool_calls":[{"name":"view_file","args":{}}]}),
            json!({"step_index":2,"type":"VIEW_FILE","status":"DONE","content":"first output"}),
            json!({"step_index":3,"type":"CHECKPOINT","content":"x".repeat(8000)}),
            json!({"step_index":if duplicate_planners {4} else {2},"type":"VIEW_FILE","status":"DONE","content":"second output"}),
        ];
        let data = steps
            .iter()
            .map(|v| v.to_string() + "\n")
            .collect::<String>();
        let p = transcript(h.path(), "antigravity-cli", "s", "transcript.jsonl", &data);
        crate::util::TEST_WINDOW.with(|w| w.set(Some((400, 1, 150))));
        let _reset = Reset;
        let mut s = parse_transcript(&p, "s").unwrap();
        assert_eq!(
            s.messages.len(),
            2,
            "only the two retained calls are safe to link"
        );
        crate::tool_summary::fold_tool_parts(&mut s);
        assert!(s.messages.iter().all(|m| m.text.ends_with(" ⇒ pending")));
    }
}

#[test]
fn failed_and_status_less_results_finish_their_calls() {
    let h = tempfile::tempdir().unwrap();
    let mut steps: Vec<Value> = edit_log("DONE")
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    steps[2].as_object_mut().unwrap().remove("status");
    let status_less: String = steps.iter().map(|v| v.to_string() + "\n").collect();
    for (data, outcome) in [
        (edit_log("ERROR"), " ⇒ error"),
        (edit_log("FAILED"), " ⇒ error"),
        (status_less, " ⇒ ok"),
    ] {
        let p = transcript(h.path(), "antigravity-cli", "s", "transcript.jsonl", &data);
        let mut s = parse_transcript(&p, "s").unwrap();
        crate::tool_summary::fold_tool_parts(&mut s);
        let text = &s.messages.last().unwrap().text;
        assert!(text.contains(outcome), "{text}");
    }
}
