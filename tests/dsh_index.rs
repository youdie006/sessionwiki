use sessionwiki::{
    adapters::{Adapter, Dsh},
    index,
};
use std::fs;

#[test]
fn incomplete_discovery_preserves_indexed_sessions() {
    let data = tempfile::tempdir().unwrap();
    std::env::set_var("SESSIONWIKI_DATA", data.path().join("index"));
    let home = data.path().join("home");
    let root = home.join("sessions");
    fs::create_dir_all(&root).unwrap();
    let file = root.join("one.json");
    fs::write(
        &file,
        r#"{"cwd":"/work/project","messages":[{"role":"user","content":"preserve unique transcript"},{"role":"assistant","tool_calls":[{"id":"edit","function":{"name":"edit_file","arguments":"{\"path\":\"src/a.rs\"}"}}]}],"tool_outcomes":{"edit":{"status":"completed"}}}"#,
    )
    .unwrap();
    let mut conn = index::open().unwrap();
    let adapters: Vec<Box<dyn Adapter>> = vec![Box::new(Dsh::in_home(&home))];
    index::sync_with(&mut conn, &adapters, None).unwrap();
    assert_eq!(
        index::search(&conn, "preserve unique transcript", 10, Some("dsh"), None)
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        index::sessions_for_file(&conn, "/work/project/src/a.rs", 10)
            .unwrap()
            .len(),
        1
    );
    assert!(index::sessions_for_file(&conn, "/unrelated/src/a.rs", 10)
        .unwrap()
        .is_empty());
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_sessionwiki"))
        .args(["sync", "--tool", "dsh"])
        .env("SESSIONWIKI_DATA", data.path().join("index"))
        .env("DSH_HOME", &home)
        .env("HOME", data.path())
        .env_remove("DSH_ACP_DATA_DIR")
        .output()
        .unwrap();
    assert!(output.status.success());
    assert!(!String::from_utf8_lossy(&output.stderr).contains("could not be read in full"));
    let hits = index::search(&conn, "preserve unique transcript", 10, Some("dsh"), None).unwrap();
    assert_eq!(hits.len(), 1);
    assert!(!hits[0].row.archived);
    fs::remove_file(&file).unwrap();
    // A symlink makes native traversal incomplete while leaving the store root present.
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(data.path(), root.join("incomplete")).unwrap();
        index::sync_with(&mut conn, &adapters, None).unwrap();
        let hits =
            index::search(&conn, "preserve unique transcript", 10, Some("dsh"), None).unwrap();
        assert_eq!(hits.len(), 1);
        assert!(!hits[0].row.archived);
    }
}
