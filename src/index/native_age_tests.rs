//! A bounded sync uses actual dates independently of change-token units.
use super::*;
use crate::adapters::{GrokBuild, Muse};
use serde_json::json;

const CUTOFF: i64 = 1_800_000_000;

fn write_session(home: &Path, id: &str, seconds: i64) {
    let dir = home.join("sessions/%2Fwork").join(id);
    std::fs::create_dir_all(&dir).unwrap();
    let history = dir.join("chat_history.jsonl");
    std::fs::write(
        &history,
        format!(
            "{}\n",
            json!({
                "type":"user","content":[{"type":"text","text":"native age fixture"}],"prompt_index":0
            })
        ),
    )
    .unwrap();
    std::fs::File::open(&history)
        .unwrap()
        .set_times(
            std::fs::FileTimes::new().set_modified(
                std::time::UNIX_EPOCH + std::time::Duration::from_secs(seconds as u64),
            ),
        )
        .unwrap();
}

#[test]
fn grok_bounded_sync_uses_file_dates_and_reports_real_time_spans() {
    let directory = tempfile::tempdir().unwrap();
    let home = directory.path();
    write_session(home, "old", CUTOFF - 86_400);
    write_session(home, "recent", CUTOFF + 60);
    let adapter: Box<dyn Adapter> = Box::new(GrokBuild::in_home(home));
    let report = crate::adapters::report(adapter.as_ref()).unwrap();
    assert_eq!(report.sessions, 2);
    assert_eq!(report.oldest.unwrap().timestamp(), CUTOFF - 86_400);
    assert_eq!(report.newest.unwrap().timestamp(), CUTOFF + 60);

    let mut connection = Connection::open_in_memory().unwrap();
    create_cache_schema(&connection).unwrap();
    let adapters = vec![adapter];
    sync_with(&mut connection, &adapters, Some(CUTOFF)).unwrap();
    let indexed = |connection: &Connection| -> i64 {
        connection
            .query_row("SELECT count(*) FROM files", [], |row| row.get(0))
            .unwrap()
    };
    assert_eq!(
        indexed(&connection),
        1,
        "recent sync must skip old histories"
    );
    let hits = search(&connection, "fixture", 10, Some("grok-build"), None).unwrap();
    assert_eq!(hits.len(), 1);
    assert!(Path::new(&hits[0].row.path)
        .components()
        .any(|component| component.as_os_str() == "recent"));
    sync_with(&mut connection, &adapters, None).unwrap();
    assert_eq!(
        indexed(&connection),
        2,
        "full sync still indexes old histories"
    );
}

fn write(path: &Path, value: serde_json::Value) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, format!("{value}\n")).unwrap();
}

#[test]
fn muse_bounds_initial_sync_by_date_and_reports_real_time_spans() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("sessions");
    for id in ["old", "recent"] {
        let path = root.join("2026/11/10").join(id).join("session.jsonl");
        write(
            &path,
            json!({
                "schema_version":1,"id":id,"stream":{"kind":"session","id":id},
                "sequence":1,"recorded_at":1_700_000_000_000_000i64,
                "record_type":"event","durability":"durable",
                "payload_type":"runtime.user_intent.accepted","payload_schema_version":1,
                "payload":{"intent_id":id,"model_messages":[{"role":"user","content":[{"kind":"text","text":"native age fixture"}]}]}
            }),
        );
        let seconds = if id == "recent" {
            CUTOFF + 60
        } else {
            CUTOFF - 86_400
        };
        std::fs::File::open(&path)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(
                std::time::UNIX_EPOCH + std::time::Duration::from_secs(seconds as u64),
            ))
            .unwrap();
    }
    let adapter: Box<dyn Adapter> = Box::new(Muse::in_sessions_root(&root));
    let report = crate::adapters::report(adapter.as_ref()).unwrap();
    assert_eq!(report.oldest.unwrap().timestamp(), CUTOFF - 86_400);
    assert_eq!(report.newest.unwrap().timestamp(), CUTOFF + 60);
    let mut connection = Connection::open_in_memory().unwrap();
    create_cache_schema(&connection).unwrap();
    let adapters = vec![adapter];
    sync_with(&mut connection, &adapters, Some(CUTOFF)).unwrap();
    let indexed = |connection: &Connection| -> i64 {
        connection
            .query_row("SELECT count(*) FROM files", [], |row| row.get(0))
            .unwrap()
    };
    assert_eq!(
        indexed(&connection),
        1,
        "recent sync must skip old histories"
    );
    let hits = search(&connection, "fixture", 10, Some("muse"), None).unwrap();
    assert_eq!(hits.len(), 1, "indexed conversation is searchable");
    assert!(
        hits.iter().all(|hit| Path::new(&hit.row.path)
            .components()
            .any(|component| component.as_os_str() == "recent")),
        "bounded sync must select recent paths"
    );
    sync_with(&mut connection, &adapters, None).unwrap();
    assert_eq!(
        indexed(&connection),
        2,
        "full sync still indexes old histories"
    );
}

#[test]
fn muse_reindexes_same_millisecond_appends_even_with_unchanged_mtime() {
    use std::io::Write;
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("sessions");
    let path = root.join("2026/11/10/s/session.jsonl");
    let intent = |id: &str, text: &str| {
        json!({
            "schema_version":1,"id":id,"stream":{"kind":"session","id":"s"},
            "sequence":1,"recorded_at":1_700_000_000_000_000i64,
            "payload_type":"runtime.user_intent.accepted","payload_schema_version":1,
            "payload":{"intent_id":id,"text":text}
        })
    };
    write(&path, intent("first", "original prompt"));
    let set_time = |nanos| {
        std::fs::File::open(&path)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(
                std::time::UNIX_EPOCH + std::time::Duration::new(CUTOFF as u64, nanos),
            ))
            .unwrap()
    };
    set_time(123_000_000);
    let adapters: Vec<Box<dyn Adapter>> = vec![Box::new(Muse::in_sessions_root(&root))];
    let mut conn = Connection::open_in_memory().unwrap();
    create_cache_schema(&conn).unwrap();
    sync_with(&mut conn, &adapters, None).unwrap();
    for (i, nanos) in [123_900_000, 123_900_000].into_iter().enumerate() {
        let text = format!("unique appended prompt {i}");
        writeln!(
            std::fs::OpenOptions::new()
                .append(true)
                .open(&path)
                .unwrap(),
            "{}",
            intent(&format!("append-{i}"), &text)
        )
        .unwrap();
        set_time(nanos);
        sync_with(&mut conn, &adapters, None).unwrap();
        let count: i64 = conn
            .query_row(
                "SELECT count(*) FROM messages WHERE text=?1",
                [&text],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            count, 1,
            "append must be searchable even with the same timestamp"
        );
    }
}
