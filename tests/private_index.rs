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

    // Somebody without a session has nothing copied, and would hear it every time.
    std::fs::remove_dir_all(home.0.path().join(".claude")).unwrap();
    std::fs::remove_dir_all(home.data()).unwrap();
    for _ in 0..2 {
        let none = home.run("list", &[]);
        assert!(none.status.success());
        let said = String::from_utf8_lossy(&none.stderr).into_owned();
        assert!(!said.contains("stays on this machine"), "{said}");
    }

    // Whoever has switched the archive off is not told how to.
    let home = Home::new();
    let off = home.run("sync", &[("SESSIONWIKI_NO_ARCHIVE", "1")]);
    let said = String::from_utf8_lossy(&off.stderr).into_owned();
    assert!(said.contains("stays on this machine"), "{said}");
    assert!(!said.contains("SESSIONWIKI_NO_ARCHIVE"), "{said}");
}

/// A hook, a search and the server of an agent can all be the first one.
#[test]
fn first_runs_at_the_same_time_all_work() {
    for round in 0..6 {
        let home = Home::new();
        let runs: Vec<Output> = std::thread::scope(|all| {
            let one = |_| all.spawn(|| home.run("search --json -- zebras", &[]));
            let runs: Vec<_> = (0..6).map(one).collect();
            runs.into_iter().map(|run| run.join().unwrap()).collect()
        });
        for run in runs {
            let said = String::from_utf8_lossy(&run.stderr).into_owned();
            assert!(run.status.success(), "round {round}: {said}");
            let found = String::from_utf8_lossy(&run.stdout).into_owned();
            assert!(found.contains("zebras"), "round {round}: {found} {said}");
        }
        // An index that is new has nothing a migration could lose.
        let names: Vec<String> = files(&home.data()).into_iter().map(|(n, _)| n).collect();
        assert!(!names.iter().any(|n| n.contains(".bak-")), "{names:?}");
    }
}

/// A first copy of many sessions takes minutes, and so does reading them all
/// again. Whoever came meanwhile got "database is locked" after five seconds.
#[test]
fn one_syncs_at_a_time() {
    let home = Home::new();
    std::fs::create_dir_all(home.data()).unwrap();
    let other = std::fs::File::create(home.data().join("sync.lock")).unwrap();
    // Runs it while another one is at it, which ends after so many seconds.
    let beside = |args: &str, seconds: u64| {
        other.lock().unwrap();
        std::thread::scope(|all| {
            let run = all.spawn(|| home.run(args, &[]));
            let end = std::time::Instant::now() + std::time::Duration::from_secs(seconds);
            while !run.is_finished() && std::time::Instant::now() < end {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            let waited = !run.is_finished();
            other.unlock().unwrap();
            let run = run.join().unwrap();
            let said = String::from_utf8_lossy(&run.stderr).into_owned();
            assert!(run.status.success(), "{args}: {said}");
            let found = String::from_utf8_lossy(&run.stdout).contains("zebras");
            (waited, found, said)
        })
    };

    // Without an index there is nothing to find yet.
    let (waited, found, said) = beside("search --json -- zebras", 2);
    assert!(waited && found && said.contains("making"), "{said}");
    // Later it is good for an answer as it is.
    let (waited, found, said) = beside("search --json -- zebras", 20);
    assert!(!waited && found && said.contains("updating"), "{said}");
    // Whoever asks for a sync gets one, and nobody hears of a short one.
    let (waited, _, said) = beside("sync", 7);
    assert!(waited && said.contains("waiting"), "{said}");
    let (_, found, said) = beside("search --json -- zebras", 1);
    assert!(found && !said.contains("Another"), "{said}");
}

/// One that stands still keeps all others from syncing until it is ended, and
/// nothing said which it was.
#[test]
fn whoever_waits_for_a_sync_hears_whose_it_is() {
    let home = Home::new();
    let sync = || {
        Command::new(env!("CARGO_BIN_EXE_sessionwiki"))
            .arg("sync")
            .env_remove("CLAUDE_CONFIG_DIR")
            .env_remove("CODEX_HOME")
            .env_remove("SESSIONWIKI_AIDER_ROOTS")
            .env("HOME", home.0.path())
            .env("SESSIONWIKI_DATA", home.data())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap()
    };
    let search = || {
        let run = home.run("search --json -- zebras", &[]);
        assert!(String::from_utf8_lossy(&run.stdout).contains("zebras"));
        String::from_utf8_lossy(&run.stderr).into_owned()
    };
    let lock = home.data().join("sync.lock");
    let in_lock = || std::fs::read_to_string(&lock).unwrap();
    assert!(sync().wait().unwrap().success());
    assert_eq!(in_lock(), "", "nobody has it");

    // A pipe that nobody writes to: whoever opens it to read waits.
    let pipe = home.0.path().join("code/.aider.chat.history.md");
    std::fs::create_dir(pipe.parent().unwrap()).unwrap();
    assert!(Command::new("mkfifo")
        .arg(&pipe)
        .status()
        .unwrap()
        .success());
    let killed = "4000000000"; // left by one that was killed, and longer than the next
    std::fs::write(&lock, killed).unwrap();
    let mut still = sync();
    let end = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while ["", killed].contains(&in_lock().as_str()) && std::time::Instant::now() < end {
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    let since = std::fs::metadata(&lock).unwrap().modified().unwrap();
    let since = chrono::DateTime::<chrono::Local>::from(since).format("%Y-%m-%d %H:%M");
    let whose = format!("sessionwiki (process {}, since {since}) is", still.id());
    let said = search();
    let mut waits = sync();
    let mut first_line = String::new();
    let mut waits_said = std::io::BufReader::new(waits.stderr.take().unwrap());
    std::io::BufRead::read_line(&mut waits_said, &mut first_line).unwrap();
    std::fs::remove_file(&pipe).unwrap();
    still.kill().unwrap();
    still.wait().unwrap();
    assert!(waits.wait().unwrap().success());
    assert!(said.contains(&format!("{whose} updating the index; this is")));
    assert!(first_line.contains(&format!("{whose} updating the index; waiting")));
    assert_eq!(in_lock(), "", "the one that was ended is not named again");

    // One of an earlier version does not say who it is.
    let other = std::fs::File::options().write(true).open(&lock).unwrap();
    other.lock().unwrap();
    let said = search();
    assert!(said.contains("Another sessionwiki is updating"), "{said}");
}
