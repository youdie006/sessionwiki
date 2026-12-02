//! In-place self-reload for the long-lived `sessionwiki mcp` server (unix).
//!
//! An MCP client keeps its stdio server for the whole agent session, which can
//! run for weeks, so an upgraded binary used to reach a running session only
//! after someone restarted the server by hand; until then the old binary kept
//! answering, and kept indexing with the old parsers. Between requests the
//! server now checks the executable it was started from. When that file has
//! been replaced, it re-executes it in the same process (same pid, same stdin
//! and stdout), handing over the request it has already read through
//! [`PENDING_ENV`], so the client sees no disconnect.
//!
//! Set `SESSIONWIKI_MCP_NO_RELOAD=1` to keep the running version.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// Carries the request the old process read to the process it became.
pub(crate) const PENDING_ENV: &str = "SESSIONWIKI_MCP_PENDING";
const NO_RELOAD_ENV: &str = "SESSIONWIKI_MCP_NO_RELOAD";
/// A file modified more recently than this may still be mid-install.
const SETTLE: Duration = Duration::from_secs(2);
/// Well under Linux's 128 KiB limit on one environment string.
const MAX_PENDING_BYTES: usize = 64 * 1024;

/// Identity of the file at the watched path: a rename or a new install changes
/// the inode, an in-place rewrite changes the length or mtime.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Fingerprint {
    dev: u64,
    ino: u64,
    len: u64,
    mtime: Option<SystemTime>,
}

#[cfg(unix)]
fn fingerprint(path: &Path) -> Option<Fingerprint> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    // `metadata` follows symlinks, so a package-manager link (Homebrew's
    // bin/sessionwiki -> Cellar/<version>/...) is watched by its target.
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() || meta.permissions().mode() & 0o111 == 0 {
        return None;
    }
    Some(Fingerprint {
        dev: meta.dev(),
        ino: meta.ino(),
        len: meta.len(),
        mtime: meta.modified().ok(),
    })
}

#[cfg(not(unix))]
fn fingerprint(_path: &Path) -> Option<Fingerprint> {
    None
}

/// The executable this process was started as: argv[0] when it names a path,
/// otherwise the first match on PATH, the way the client's spawn found it.
fn invocation_path() -> Option<PathBuf> {
    let argv0 = PathBuf::from(std::env::args_os().next()?);
    if argv0.components().count() > 1 {
        return Some(std::env::current_dir().ok()?.join(argv0));
    }
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|dir| dir.join(&argv0))
        .find(|candidate| fingerprint(candidate).is_some())
}

/// Watches the server's own executable and re-executes it when it changes.
#[derive(Debug)]
pub(crate) struct Reloader {
    path: PathBuf,
    loaded: Fingerprint,
    /// A replacement that failed to start; not retried until it changes again.
    refused: Option<Fingerprint>,
}

impl Reloader {
    /// `None` when reload is turned off, unsupported here, or the executable
    /// cannot be found.
    pub(crate) fn from_env() -> Option<Self> {
        if !cfg!(unix) || std::env::var_os(NO_RELOAD_ENV).is_some_and(|v| v == "1") {
            return None;
        }
        let path = invocation_path()?;
        let loaded = fingerprint(&path)?;
        Some(Reloader {
            path,
            loaded,
            refused: None,
        })
    }

    /// The replacement's fingerprint when the watched file is a different,
    /// settled executable.
    fn changed(&self, now: SystemTime) -> Option<Fingerprint> {
        let current = fingerprint(&self.path)?;
        if current == self.loaded || self.refused.as_ref() == Some(&current) {
            return None;
        }
        let settled = current
            .mtime
            .and_then(|m| now.duration_since(m).ok())
            .is_some_and(|age| age >= SETTLE);
        settled.then_some(current)
    }

    /// Re-execute the replaced binary in this process with `pending` (one
    /// already-read request line) handed over. Returns only when no reload
    /// happened; the caller then answers `pending` itself.
    pub(crate) fn reload_if_changed(&mut self, pending: &[u8]) {
        let Some(current) = self.changed(SystemTime::now()) else {
            return;
        };
        if pending.len() > MAX_PENDING_BYTES || pending.contains(&0) {
            return; // cannot travel in an environment string; try on a later request
        }
        eprintln!(
            "sessionwiki mcp: {} was replaced; reloading in place",
            self.path.display()
        );
        let err = self.exec(pending);
        eprintln!("sessionwiki mcp: reload failed ({err}); the running version continues");
        self.refused = Some(current);
    }

    #[cfg(unix)]
    fn exec(&self, pending: &[u8]) -> std::io::Error {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::process::CommandExt;
        std::process::Command::new(&self.path)
            .args(std::env::args_os().skip(1))
            .env(PENDING_ENV, OsStr::from_bytes(pending))
            .exec()
    }

    #[cfg(not(unix))]
    fn exec(&self, _pending: &[u8]) -> std::io::Error {
        std::io::Error::from(std::io::ErrorKind::Unsupported)
    }
}

/// A handle on stdin of the serve loop's own, so every byte read ahead of the
/// current line sits in a buffer the loop can see (std's `Stdin` keeps a
/// buffer of its own). It is closed on exec; the next build reads fd 0 itself.
#[cfg(unix)]
pub(crate) fn input() -> Option<std::fs::File> {
    use std::os::fd::AsFd;
    let fd = std::io::stdin().as_fd().try_clone_to_owned().ok()?;
    Some(std::fs::File::from(fd))
}

#[cfg(not(unix))]
pub(crate) fn input() -> Option<std::fs::File> {
    None
}

/// The request a previous version of this process read but did not answer.
pub(crate) fn take_pending() -> Option<String> {
    let pending = std::env::var_os(PENDING_ENV)?;
    // Not passed on to anything this process starts. The serve loop calls this
    // before it starts any thread, so nothing reads the environment meanwhile.
    std::env::remove_var(PENDING_ENV);
    Some(pending.to_string_lossy().into_owned())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn write_exe(path: &Path, body: &str, age: Duration) {
        let staged = path.with_extension("staged");
        std::fs::write(&staged, body).unwrap();
        std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o755)).unwrap();
        let file = std::fs::File::options().write(true).open(&staged).unwrap();
        file.set_modified(SystemTime::now() - age).unwrap();
        drop(file);
        std::fs::rename(&staged, path).unwrap();
    }

    fn watching(path: &Path) -> Reloader {
        Reloader {
            path: path.to_path_buf(),
            loaded: fingerprint(path).unwrap(),
            refused: None,
        }
    }

    #[test]
    fn unchanged_file_is_not_a_reload() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("sessionwiki");
        write_exe(&exe, "v1", Duration::from_secs(60));
        assert_eq!(watching(&exe).changed(SystemTime::now()), None);
    }

    #[test]
    fn replaced_file_is_a_reload_once_it_settles() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("sessionwiki");
        write_exe(&exe, "v1", Duration::from_secs(60));
        let r = watching(&exe);
        write_exe(&exe, "v2", Duration::ZERO);
        assert_eq!(r.changed(SystemTime::now()), None, "just written: wait");
        let later = SystemTime::now() + SETTLE;
        assert_eq!(r.changed(later), fingerprint(&exe), "settled: reload");
    }

    #[test]
    fn a_replacement_that_failed_is_not_retried_until_it_changes() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("sessionwiki");
        write_exe(&exe, "v1", Duration::from_secs(60));
        let mut r = watching(&exe);
        write_exe(&exe, "v2", Duration::from_secs(60));
        r.refused = fingerprint(&exe);
        assert_eq!(r.changed(SystemTime::now()), None);
        write_exe(&exe, "v3", Duration::from_secs(60));
        assert_eq!(r.changed(SystemTime::now()), fingerprint(&exe));
    }

    #[test]
    fn a_missing_or_non_executable_file_is_not_a_reload() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("sessionwiki");
        write_exe(&exe, "v1", Duration::from_secs(60));
        let r = watching(&exe);
        std::fs::write(&exe, "half-written").unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(r.changed(SystemTime::now() + SETTLE * 10), None);
        std::fs::remove_file(&exe).unwrap();
        assert_eq!(r.changed(SystemTime::now() + SETTLE * 10), None);
    }
}
