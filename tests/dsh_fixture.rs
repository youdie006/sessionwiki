//! Sanitized native DeepSeek Harness 0.1.2-rc.1 session; see fixture README.

use sessionwiki::adapters::{self, Adapter, Dsh};
use sessionwiki::index;
use sessionwiki::model::{Role, ToolEvent, ToolPart};
use std::fs;
use std::path::{Path, PathBuf};

const SESSION: &str = "session-00000000-0000-4000-8000-000000000001";
const PROJECT: &str = "/capture/project";
const FILE: &str = "/capture/project/sample.txt";

fn install(home: &Path) -> PathBuf {
    let relative = Path::new("sessions/--capture-project--").join(SESSION);
    let source = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/dsh/dsh-0.1.2-rc.1-linux")
        .join(&relative)
        .join("session.jsonl");
    let dir = home.join(relative);
    fs::create_dir_all(&dir).unwrap();
    fs::copy(source, dir.join("session.jsonl")).unwrap();
    sessionwiki::util::canonicalize_as_recorded(&dir).unwrap()
}

#[test]
fn native_session_discovers_parses_and_indexes() {
    let home = tempfile::tempdir().unwrap();
    let dir = install(home.path());
    let content = fs::read_to_string(dir.join("session.jsonl")).unwrap();
    let header: serde_json::Value = serde_json::from_str(content.lines().next().unwrap()).unwrap();
    assert_eq!(header["type"], "session");
    assert_eq!(header["version"], 0);
    assert_eq!(header["id"], SESSION);
    assert_eq!(header["cwd"], PROJECT);
    let adapter = Dsh::in_home(home.path());
    let store = adapter.store().unwrap();
    assert!(!store.had_error);
    assert_eq!(store.keys.len(), 1);
    assert_eq!(store.keys[0].0, dir.to_string_lossy());

    let session = adapters::parse_session(&adapter, &dir).unwrap();
    assert_eq!(session.tool, "dsh");
    assert_eq!(session.project, PROJECT);
    assert_eq!(session.title, "Replace beta with gamma in sample.txt");
    assert!(!session.subagent);
    assert_eq!(
        session.started.unwrap().to_rfc3339(),
        "2026-11-24T12:00:00+00:00"
    );
    assert_eq!(
        session.ended.unwrap().to_rfc3339(),
        "2026-11-24T12:00:02.749+00:00"
    );
    let users: Vec<_> = session
        .messages
        .iter()
        .filter(|m| m.role == Role::User)
        .map(|m| m.text.as_str())
        .collect();
    assert_eq!(
        users,
        ["Read sample.txt, replace beta with gamma in that file, and reply Done."]
    );
    assert!(session
        .messages
        .iter()
        .any(|m| m.role == Role::Assistant && m.text == "Done"));

    let raw = adapter.parse(&dir).unwrap();
    let calls: Vec<_> = raw
        .messages
        .iter()
        .filter_map(|m| match &m.tool {
            Some(ToolEvent::Part(ToolPart::Call(c))) => Some((c.id.clone(), c.name.clone())),
            _ => None,
        })
        .collect();
    let results: Vec<_> = raw
        .messages
        .iter()
        .filter_map(|m| match &m.tool {
            Some(ToolEvent::Part(ToolPart::Result(r))) => Some((r.call_id.clone(), r.is_error)),
            _ => None,
        })
        .collect();
    assert_eq!(calls.len(), 2);
    assert_eq!(
        calls.iter().map(|c| c.1.as_str()).collect::<Vec<_>>(),
        ["read", "edit"]
    );
    assert_eq!(
        calls.iter().map(|c| &c.0).collect::<Vec<_>>(),
        results.iter().map(|r| &r.0).collect::<Vec<_>>()
    );
    assert!(results.iter().all(|r| !r.1));
    assert_eq!(session.touched, [FILE]);
    assert_eq!(session.edits.len(), 1);
    assert_eq!(session.edits[0].path, FILE);
    assert_eq!(session.edits[0].kind.as_str(), "edit");
    assert_eq!(session.edits[0].snippet, "gamma");

    // This binary opens only this temporary index, never the user's live data.
    let data = tempfile::tempdir().unwrap();
    std::env::set_var("SESSIONWIKI_DATA", data.path());
    let mut conn = index::open().unwrap();
    let readers: Vec<Box<dyn Adapter>> = vec![Box::new(Dsh::in_home(home.path()))];
    index::sync_with(&mut conn, &readers, None).unwrap();
    let hits = index::search(&conn, "gamma", 10, Some("dsh"), None).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].row.project, PROJECT);
    assert_eq!(
        index::files_for(&conn, &hits[0].row.session_id).unwrap(),
        [FILE]
    );
    let edits = index::edits_for(&conn, "sample.txt", 10).unwrap();
    assert_eq!(edits.len(), 1);
    assert_eq!(edits[0].kind, "edit");
    assert_eq!(edits[0].snippet, "gamma");
}
