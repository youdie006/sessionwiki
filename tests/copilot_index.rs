use sessionwiki::adapters::{Adapter, Copilot};
use sessionwiki::index;
use std::fs;
use std::path::Path;

fn copy_copilot_fixtures(home: &Path) {
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/copilot");
    let state = home.join("session-state");
    let dir_id = "18f37928-7b41-4fc2-b157-6e9bfb6eee3e";
    fs::create_dir_all(state.join(dir_id)).unwrap();
    for file in ["workspace.yaml", "events.jsonl"] {
        fs::copy(
            source.join(dir_id).join(file),
            state.join(dir_id).join(file),
        )
        .unwrap();
    }
    let flat = "9a1b2c3d-4e5f-4a6b-8c7d-0e1f2a3b4c5d.jsonl";
    fs::copy(source.join(flat), state.join(flat)).unwrap();
}

/// Runs the CLI with none of the developer's environment, so `scan` and `sync`
/// see only the stores this test builds. `copilot` is the one variable that
/// points the Copilot adapter at its store.
fn isolated_sessionwiki(
    args: &[&str],
    home: &Path,
    data: &Path,
    copilot: (&str, &Path),
) -> std::process::Output {
    std::process::Command::new(env!("CARGO_BIN_EXE_sessionwiki"))
        .args(args)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", home)
        .env("XDG_DATA_HOME", home.join("share"))
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env("SESSIONWIKI_DATA", data)
        .env("SESSIONWIKI_AIDER_ROOTS", home.join("aider"))
        .env("SESSIONWIKI_PRODEX_REGISTRY", home.join("prodex.json"))
        .env("SESSIONWIKI_SWAPDEX_TIMELINE", home.join("timeline.jsonl"))
        .env(copilot.0, copilot.1)
        .output()
        .unwrap()
}

#[test]
fn copilot_sessions_index_search_trace_and_respect_copilot_home() {
    let data = tempfile::tempdir().unwrap();
    let index_dir = data.path().join("index");
    std::env::set_var("SESSIONWIKI_DATA", &index_dir);

    let copilot_home = data.path().join("copilot-home");
    copy_copilot_fixtures(&copilot_home);

    let mut conn = index::open().unwrap();
    let adapters: Vec<Box<dyn Adapter>> = vec![Box::new(Copilot::in_home(&copilot_home))];
    index::sync_with(&mut conn, &adapters, None).unwrap();

    let hits = index::search(&conn, "validate JWT", 10, Some("copilot"), None).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].row.tool, "copilot");
    assert_eq!(hits[0].row.project, "/home/dev/myapp");
    assert_eq!(hits[0].row.title, "Refactor auth middleware to use JWT");

    assert_eq!(
        index::files_for(&conn, &hits[0].row.session_id).unwrap(),
        vec![
            "/home/dev/myapp/src/auth.ts",
            "/home/dev/myapp/tests/auth.test.ts",
        ]
    );
    let edits = index::edits_for(&conn, "auth.ts", 10).unwrap();
    assert_eq!(edits.len(), 1);
    assert_eq!(edits[0].snippet, "verifyJwt(req)");

    // Legacy flat session is also indexed and searchable.
    let legacy = index::search(&conn, "config loader", 10, Some("copilot"), None).unwrap();
    assert_eq!(legacy.len(), 1);
    assert_eq!(legacy[0].row.project, "/home/dev/legacy-app");

    // Verify CLI sync and scan resolve COPILOT_HOME cleanly.
    let cli_index = data.path().join("cli-index");
    let sync_out = isolated_sessionwiki(
        &["sync", "--tool", "copilot"],
        data.path(),
        &cli_index,
        ("COPILOT_HOME", &copilot_home),
    );
    assert!(
        sync_out.status.success(),
        "sync stderr: {}",
        String::from_utf8_lossy(&sync_out.stderr)
    );
    assert!(
        !String::from_utf8_lossy(&sync_out.stderr).contains("failed to parse"),
        "sync stderr: {}",
        String::from_utf8_lossy(&sync_out.stderr)
    );

    let scan_out = isolated_sessionwiki(
        &["scan"],
        data.path(),
        &cli_index,
        ("COPILOT_HOME", &copilot_home),
    );
    assert!(scan_out.status.success());
    let scan_stdout = String::from_utf8_lossy(&scan_out.stdout);
    assert!(
        scan_stdout.contains("copilot"),
        "scan output should list copilot: {scan_stdout}"
    );

    // Verify XDG_STATE_HOME fallback works when COPILOT_HOME is unset.
    let xdg_root = data.path().join("xdg-state");
    copy_copilot_fixtures(&xdg_root.join("copilot"));
    let xdg_index = data.path().join("xdg-index");
    let xdg_sync = isolated_sessionwiki(
        &["sync", "--tool", "copilot"],
        &data.path().join("empty-home"),
        &xdg_index,
        ("XDG_STATE_HOME", &xdg_root),
    );
    assert!(
        xdg_sync.status.success(),
        "xdg sync stderr: {}",
        String::from_utf8_lossy(&xdg_sync.stderr)
    );
    let xdg_search = isolated_sessionwiki(
        &["search", "--tool", "copilot", "--no-sync", "validate JWT"],
        &data.path().join("empty-home"),
        &xdg_index,
        ("XDG_STATE_HOME", &xdg_root),
    );
    assert!(xdg_search.status.success());
    let xdg_stdout = String::from_utf8_lossy(&xdg_search.stdout);
    assert!(
        xdg_stdout.contains("copilot"),
        "xdg search stdout: {xdg_stdout}"
    );

    // Incomplete discovery (unreadable session subdir) must not archive live rows.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if unsafe { libc_geteuid() } != 0 {
            let blocked_dir =
                copilot_home.join("session-state/18f37928-7b41-4fc2-b157-6e9bfb6eee3e");
            fs::set_permissions(&blocked_dir, fs::Permissions::from_mode(0o000)).unwrap();
            let res = index::sync_with(&mut conn, &adapters, None);
            fs::set_permissions(&blocked_dir, fs::Permissions::from_mode(0o755)).unwrap();
            res.unwrap();
            let after = index::search(&conn, "validate JWT", 10, Some("copilot"), None).unwrap();
            assert_eq!(after.len(), 1);
            assert!(!after[0].row.archived);
        }
    }
}

#[cfg(unix)]
extern "C" {
    #[link_name = "geteuid"]
    fn libc_geteuid() -> u32;
}
