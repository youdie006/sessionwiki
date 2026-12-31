//! What the index holds is as private as the sessions it was made from.
#![cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Output};

struct Home(tempfile::TempDir);

impl Home {
    /// Somebody with one session of Claude Code, and nothing of sessionwiki yet.
    fn new() -> Self {
        let home = tempfile::tempdir().unwrap();
        let project = home.path().join(".claude/projects/-work");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(
            project.join("11111111-2222-4333-8444-555555555555.jsonl"),
            r#"{"type":"user","sessionId":"11111111-2222-4333-8444-555555555555","cwd":"/work","timestamp":"2026-12-30T10:00:00Z","message":{"role":"user","content":"count the zebras"}}
"#,
        )
        .unwrap();
        Self(home)
    }

    fn data(&self) -> std::path::PathBuf {
        self.0.path().join("share/sessionwiki")
    }

    /// Runs it with the mask most systems have, under which a new file can be read by all.
    fn run(&self, args: &str, more: &[(&str, &str)]) -> Output {
        let bin = env!("CARGO_BIN_EXE_sessionwiki");
        Command::new("sh")
            .args(["-c", &format!("umask 022; exec '{bin}' {args}")])
            .env_remove("CLAUDE_CONFIG_DIR")
            .env_remove("CODEX_HOME")
            .env_remove("SESSIONWIKI_NO_ARCHIVE")
            .env("HOME", self.0.path())
            .env("SESSIONWIKI_DATA", self.data())
            .envs(more.iter().copied())
            .output()
            .unwrap()
    }
}

fn mode(path: &Path) -> u32 {
    std::fs::metadata(path).unwrap().permissions().mode() & 0o777
}

fn set(path: &Path, mode: u32) {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

fn files(dir: &Path) -> Vec<(String, u32)> {
    let all = std::fs::read_dir(dir).unwrap().map(|entry| {
        let entry = entry.unwrap();
        let name = entry.file_name().into_string().unwrap();
        (name, mode(&entry.path()))
    });
    let mut all: Vec<_> = all.collect();
    all.sort();
    all
}

#[test]
fn only_the_owner_can_read_a_new_index() {
    let home = Home::new();
    let out = home.run("search --json -- zebras", &[]);
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("zebras"));
    assert_eq!(mode(&home.data()), 0o700);
    let files = files(&home.data());
    assert!(files.iter().any(|(name, _)| name == "index.db"));
    assert!(files.iter().all(|(_, mode)| *mode == 0o600), "{files:?}");
}

#[test]
fn an_index_of_an_earlier_version_is_closed_when_it_is_opened() {
    let home = Home::new();
    assert!(home.run("sync", &[]).status.success());
    let db = home.data().join("index.db");
    // Somebody has it open, so the files beside it are there too.
    let other = rusqlite::Connection::open(&db).unwrap();
    other
        .execute_batch("BEGIN; SELECT count(*) FROM files;")
        .unwrap();
    let backup = home.data().join("index.db.bak-v1");
    std::fs::write(&backup, "an older one").unwrap();
    let foreign = home.data().join("notes.txt");
    std::fs::write(&foreign, "not ours").unwrap();
    for (name, _) in files(&home.data()) {
        set(&home.data().join(name), 0o644);
    }
    set(&home.data(), 0o755);
    assert!(home.run("list --no-sync", &[]).status.success());
    let files = files(&home.data());
    for name in [
        "index.db",
        "index.db-shm",
        "index.db-wal",
        "index.db.bak-v1",
    ] {
        assert!(files.contains(&(name.into(), 0o600)), "{name}: {files:?}");
    }
    // What is not ours stays as it is, and so does a directory that was there before.
    assert!(files.contains(&("notes.txt".into(), 0o644)), "{files:?}");
    assert_eq!(mode(&home.data()), 0o755);
}

#[test]
fn the_first_time_it_says_what_it_makes() {
    let home = Home::new();
    let first = home.run("search --json -- zebras", &[]);
    let said = String::from_utf8_lossy(&first.stderr).into_owned();
    let place = home.data().join("index.db");
    assert!(said.contains(place.to_str().unwrap()), "{said}");
    assert!(said.contains("stays on this machine"), "{said}");
    assert!(said.contains("SESSIONWIKI_NO_ARCHIVE"), "{said}");
    let about = said.find("stays on this machine");
    assert!(about < said.find("indexed 1/1"), "{said}");
    // The answer itself is as before.
    assert!(serde_json::from_slice::<serde_json::Value>(&first.stdout).is_ok());

    let second = home.run("search --json -- zebras", &[]);
    let said = String::from_utf8_lossy(&second.stderr).into_owned();
    assert!(!said.contains("stays on this machine"), "{said}");

    // Whoever has switched the archive off is not told how to.
    let home = Home::new();
    let off = home.run("sync", &[("SESSIONWIKI_NO_ARCHIVE", "1")]);
    let said = String::from_utf8_lossy(&off.stderr).into_owned();
    assert!(said.contains("stays on this machine"), "{said}");
    assert!(!said.contains("SESSIONWIKI_NO_ARCHIVE"), "{said}");
}
