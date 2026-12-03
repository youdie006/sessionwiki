use sessionwiki::{
    adapters::{Adapter, GrokBuild},
    index,
};

#[test]
fn show_reads_archived_grok_history_when_summary_directory_survives() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("grok");
    let dir = home.join("sessions/%2Fwork/session");
    std::fs::create_dir_all(&dir).unwrap();
    let history = dir.join("chat_history.jsonl");
    std::fs::write(
        &history,
        "{\"type\":\"user\",\"content\":\"Archived Grok conversation\"}\n",
    )
    .unwrap();
    std::fs::write(dir.join("summary.json"), "{}").unwrap();
    std::env::set_var("SESSIONWIKI_DATA", temp.path().join("cache"));
    let mut conn = index::open().unwrap();
    let adapters: Vec<Box<dyn Adapter>> = vec![Box::new(GrokBuild::in_home(&home))];
    index::sync_with(&mut conn, &adapters, None).unwrap();
    std::fs::remove_file(history).unwrap();
    index::sync_with(&mut conn, &adapters, None).unwrap();
    let hits = index::search(
        &conn,
        "Archived Grok conversation",
        10,
        Some("grok-build"),
        None,
    )
    .unwrap();
    assert_eq!(hits.len(), 1);
    assert!(hits[0].row.archived);
    assert!(dir.exists());
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_sessionwiki"))
        .args(["show", &hits[0].row.session_id])
        .env("HOME", temp.path())
        .env("SESSIONWIKI_DATA", temp.path().join("cache"))
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("Archived Grok conversation"));
}
