//! Centralized path resolution and file utilities for hcom.
//!
//! Single source of truth for all hcom directory and file paths.
//! Respects HCOM_DIR env var for worktrees/dev, falls back to ~/.hcom.
//! Also provides atomic file operations and flag counters.

use crate::config::Config;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

pub const LOGS_DIR: &str = ".tmp/logs";
pub const LAUNCH_DIR: &str = ".tmp/launch";
pub const FLAGS_DIR: &str = ".tmp/flags";
pub const LAUNCHES_DIR: &str = "launches";
pub const ARCHIVE_DIR: &str = "archive";
pub const SCRIPTS_DIR: &str = "scripts";

/// Resolve HCOM_DIR from an environment snapshot.
///
/// Returns the normalized path plus whether HCOM_DIR was explicitly set.
/// Normalization behavior:
/// - `~` expands against HOME/USERPROFILE when available
/// - relative paths are resolved against the provided cwd
/// - otherwise falls back to `HOME/.hcom` or `.hcom`
pub fn resolve_hcom_dir_from_env(env: &HashMap<String, String>, cwd: &Path) -> (PathBuf, bool) {
    let home = env.get("HOME").or_else(|| env.get("USERPROFILE"));
    let hcom_dir = env.get("HCOM_DIR").filter(|value| !value.is_empty());

    let resolved = if let Some(dir) = hcom_dir {
        let expanded = if dir.starts_with('~') {
            if let Some(home_dir) = home {
                dir.replacen('~', home_dir, 1)
            } else {
                dir.clone()
            }
        } else {
            dir.clone()
        };

        let path = PathBuf::from(expanded);
        if path.is_relative() {
            cwd.join(path)
        } else {
            path
        }
    } else {
        home.map(|home_dir| PathBuf::from(home_dir).join(".hcom"))
            .unwrap_or_else(|| PathBuf::from(".hcom"))
    };

    (resolved, hcom_dir.is_some())
}

/// Canonicalize a path through its deepest existing ancestor.
///
/// The existing prefix is resolved with `canonicalize` (following symlinks);
/// the not-yet-existing suffix is appended verbatim. A `..` component in that
/// suffix cannot be resolved on the filesystem here, so it is rejected outright
/// rather than folded lexically — otherwise `<tmp>/nope/../../etc` would
/// spuriously appear to sit under the temp prefix.
pub(crate) fn resolve_deepest_existing(path: &Path) -> Option<PathBuf> {
    let mut current = path;
    loop {
        if let Ok(existing) = current.canonicalize() {
            let rest = path.strip_prefix(current).ok()?;
            if rest
                .components()
                .any(|c| matches!(c, std::path::Component::ParentDir))
            {
                return None;
            }
            return Some(existing.join(rest));
        }
        current = current.parent()?;
    }
}

/// Whether a unit-test path resolves beneath the system temporary directory.
///
/// Both sides are canonicalized through their deepest existing ancestor, so the
/// decision is safe for paths whose final components do not exist yet and
/// rejects a lexical temp path that crosses a symlink to a non-temp target.
#[cfg(test)]
pub(crate) fn is_test_temp_path(path: &Path) -> bool {
    let Some(temp_dir) = resolve_deepest_existing(&std::env::temp_dir()) else {
        return false;
    };
    let Some(resolved) = resolve_deepest_existing(path) else {
        return false;
    };
    resolved.starts_with(temp_dir)
}

/// Registry of test roots a fixture has explicitly claimed as disposable.
///
/// Temp-directory *geography* is not ownership: a real hcom DB can legitimately
/// live under `$TMPDIR` (and `TMPDIR=/` would trust almost everything). So the
/// Config redirect (see `config`) trusts only roots a test fixture registered
/// here, never "it's under /tmp". `open_raw`'s tripwire additionally accepts the
/// temp tree as a disposable backstop for ad-hoc `tempfile` DBs, and registers
/// what it opens so a later Config lookup on the same root stays consistent.
#[cfg(test)]
pub(crate) mod test_roots {
    use super::{Path, PathBuf, resolve_deepest_existing};
    use std::sync::{Mutex, OnceLock};

    fn roots() -> &'static Mutex<Vec<PathBuf>> {
        static ROOTS: OnceLock<Mutex<Vec<PathBuf>>> = OnceLock::new();
        ROOTS.get_or_init(|| Mutex::new(Vec::new()))
    }

    /// Claim `path` (canonicalized through its deepest existing ancestor) as a
    /// disposable test root. Idempotent.
    pub(crate) fn register(path: &Path) {
        if let Some(canonical) = resolve_deepest_existing(path) {
            let mut roots = roots().lock().unwrap();
            if !roots.contains(&canonical) {
                roots.push(canonical);
            }
        }
    }

    /// Whether `path` resolves at or beneath a registered disposable root.
    pub(crate) fn is_registered(path: &Path) -> bool {
        let Some(canonical) = resolve_deepest_existing(path) else {
            return false;
        };
        roots()
            .lock()
            .unwrap()
            .iter()
            .any(|root| canonical.starts_with(root))
    }
}

/// Directory components that some AI tools (codex, claude, gemini) treat as
/// protected metadata under any writable root. Placing HCOM_DIR beneath one of
/// these means the parent tool's sandbox/permission layer will block writes to
/// the hcom DB, with no escalation path for codex apply_patch.
///
/// - `.git`: codex (apply_patch hard-deny via FileSystemSandboxPolicy), claude
///   (DANGEROUS_DIRECTORIES auto-edit gate), gemini (GOVERNANCE_FILES).
/// - `.codex`, `.agents`: codex protected metadata.
/// - `.claude`: claude DANGEROUS_DIRECTORIES.
const PROTECTED_HCOM_DIR_COMPONENTS: &[&str] = &[".git", ".codex", ".claude", ".agents", ".omp"];

/// If `path` sits at or beneath a protected metadata component, return that
/// component name. Component-wise match — `.gitfoo` and `dot.git` do not trigger.
pub fn protected_hcom_dir_component(path: &Path) -> Option<&'static str> {
    for component in path.components() {
        if let std::path::Component::Normal(name) = component {
            for protected in PROTECTED_HCOM_DIR_COMPONENTS {
                if name == std::ffi::OsStr::new(*protected) {
                    return Some(*protected);
                }
            }
        }
    }
    None
}

/// Get the hcom base directory.
///
/// Uses centralized Config (HCOM_DIR env var or ~/.hcom fallback).
pub fn hcom_dir() -> PathBuf {
    Config::get().hcom_dir
}

/// Build path under hcom directory, optionally ensuring parent exists.
pub fn hcom_path(parts: &[&str]) -> PathBuf {
    let mut path = hcom_dir();
    for part in parts {
        path = path.join(part);
    }
    path
}

/// Get the database path (hcom_dir/hcom.db)
pub fn db_path() -> PathBuf {
    hcom_dir().join("hcom.db")
}

/// Get the log file path (hcom_dir/.tmp/logs/hcom.log)
pub fn log_path() -> PathBuf {
    hcom_dir().join(".tmp").join("logs").join("hcom.log")
}

/// Get the pidtrack file path (hcom_dir/.tmp/launched_pids.json)
pub fn pidtrack_path() -> PathBuf {
    hcom_dir().join(".tmp").join("launched_pids.json")
}

/// Get the config TOML path (hcom_dir/config.toml)
pub fn config_toml_path() -> PathBuf {
    hcom_dir().join("config.toml")
}

/// Get the scripts directory (hcom_dir/scripts/)
pub fn scripts_dir() -> PathBuf {
    hcom_dir().join(SCRIPTS_DIR)
}

/// Ensure all critical HCOM directories exist. Idempotent, safe to call repeatedly.
/// Called at hook entry to support opt-in scenarios where hooks execute before CLI commands.
/// Returns true on success, false on failure.
pub fn ensure_hcom_directories() -> bool {
    ensure_hcom_directories_at(&hcom_dir())
}

/// Ensure directories under a given base (testable without global config).
pub fn ensure_hcom_directories_at(base: &Path) -> bool {
    if ensure_private_directory(base).is_err() {
        return false;
    }
    for dir_name in [LOGS_DIR, LAUNCH_DIR, FLAGS_DIR, LAUNCHES_DIR, ARCHIVE_DIR] {
        if fs::create_dir_all(base.join(dir_name)).is_err() {
            return false;
        }
    }
    true
}

/// Create an hcom-owned directory and keep it private on POSIX (`0o700`).
pub(crate) fn ensure_private_directory(path: &Path) -> std::io::Result<()> {
    fs::create_dir_all(path)?;
    crate::sys::fs::set_private_dir(path)
}

/// SQLite sidecar path (`-wal` / `-shm`), appending the suffix to the *full*
/// database filename so custom names like `state.sqlite` map to
/// `state.sqlite-wal`, not `state.db-wal`.
pub(crate) fn sidecar_path(db_path: &Path, suffix: &str) -> PathBuf {
    let mut os = db_path.as_os_str().to_os_string();
    os.push(suffix);
    os.into()
}

/// Keep an hcom SQLite database and any WAL/SHM sidecars owner-private on POSIX
/// (`0o600`). No-op on `:memory:` and on Windows.
///
/// This secures the *files* only; the containing directory's `0o700` mode is
/// owned by the caller that creates the hcom directory (`ensure_private_db` is
/// also handed arbitrary temp paths under a shared, sometimes un-chmoddable
/// parent, so it must not touch the parent's mode).
///
/// Newly created sidecars inherit `0o600` from the main file via SQLite's Unix
/// VFS, but a pre-existing broad `-wal`/`-shm` (legacy install) is not
/// re-chmodded by SQLite on reopen — so we repair existing ones explicitly.
pub(crate) fn ensure_private_db(db_path: &Path) -> std::io::Result<()> {
    if db_path == Path::new(":memory:") {
        return Ok(());
    }
    if let Some(parent) = db_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)?;
    }
    // Create the main db private, or repair an existing broad mode.
    match crate::sys::fs::create_private_new(db_path) {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            crate::sys::fs::set_private(db_path)?;
        }
        Err(e) => return Err(e),
    }
    for suffix in ["-wal", "-shm"] {
        let sidecar = sidecar_path(db_path, suffix);
        if sidecar.exists() {
            crate::sys::fs::set_private(&sidecar)?;
        }
    }
    Ok(())
}

/// Follow `path` through symlinks to the file they name. Unlike
/// `fs::canonicalize`, the final target does not have to exist yet, so a
/// write through a dangling link creates the file it points to.
fn resolve_symlink_target(path: &Path) -> std::io::Result<PathBuf> {
    let mut resolved = path.to_path_buf();
    // Follow at most 40 links like Linux's MAXSYMLINKS; the extra pass checks
    // what the 40th link names. A cycle would otherwise spin.
    for _ in 0..=40 {
        match fs::symlink_metadata(&resolved) {
            Ok(metadata) if metadata.file_type().is_symlink() => {}
            Ok(_) => return Ok(resolved),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(resolved),
            // Guessing "not a link" here would let the rename replace a link.
            Err(error) => return Err(error),
        }
        let target = fs::read_link(&resolved)?;
        resolved = match resolved.parent() {
            Some(parent) => parent.join(target),
            None => target,
        };
    }
    Err(std::io::Error::other(format!(
        "too many levels of symbolic links: {}",
        path.display()
    )))
}

/// Write content to file atomically (temp file + rename).
/// Returns the underlying IO error on failure for callers that need error detail.
pub fn atomic_write_io(filepath: &Path, content: &str) -> std::io::Result<()> {
    // Renaming over a symlink replaces the link itself, which detaches
    // config-managed files (e.g. a home-manager-linked ~/.claude/settings.json)
    // from their source. Write through to the link's final target instead.
    let resolved = resolve_symlink_target(filepath)?;
    let filepath = resolved.as_path();

    // Ensure parent directory exists
    if let Some(parent) = filepath.parent() {
        fs::create_dir_all(parent)?;
    }

    // Write to temp file in the same directory (same filesystem for rename)
    let tmp = tempfile::NamedTempFile::new_in(filepath.parent().unwrap_or_else(|| Path::new(".")))?;

    // Write content and fsync before rename to ensure data is on disk
    std::io::Write::write_all(&mut &tmp, content.as_bytes())?;
    tmp.as_file().sync_all()?;

    // Persist atomically (temp file → target path via rename)
    persist_temp_file(tmp, filepath)?;
    Ok(())
}

#[cfg(not(windows))]
fn persist_temp_file(tmp: tempfile::NamedTempFile, filepath: &Path) -> std::io::Result<()> {
    tmp.persist(filepath).map(|_| ()).map_err(|e| e.error)
}

#[cfg(windows)]
fn persist_temp_file(mut tmp: tempfile::NamedTempFile, filepath: &Path) -> std::io::Result<()> {
    // MoveFileExW can transiently return ERROR_ACCESS_DENIED while antivirus,
    // indexing, or another reader briefly holds the destination. Preserve the
    // same temp file and retry the atomic replacement for a short bounded
    // window instead of failing a config update immediately.
    const MAX_ATTEMPTS: u64 = 6;
    for attempt in 1..=MAX_ATTEMPTS {
        match tmp.persist(filepath) {
            Ok(_) => return Ok(()),
            Err(err)
                if err.error.kind() == std::io::ErrorKind::PermissionDenied
                    && attempt < MAX_ATTEMPTS =>
            {
                tmp = err.file;
                std::thread::sleep(std::time::Duration::from_millis(10 * attempt));
            }
            Err(err) => return Err(err.error),
        }
    }
    unreachable!("persist loop returns on success or final error")
}

/// Write content to file atomically (temp file + rename).
/// Returns true on success, false on failure.
pub fn atomic_write(filepath: &Path, content: &str) -> bool {
    atomic_write_io(filepath, content).is_ok()
}

/// Increment a counter in .tmp/flags/{name} and return new value.
pub fn increment_flag_counter(name: &str) -> i32 {
    increment_flag_counter_at(&hcom_dir(), name)
}

/// Increment flag counter under a given base (testable).
pub fn increment_flag_counter_at(base: &Path, name: &str) -> i32 {
    let flag_file = base.join(FLAGS_DIR).join(name);
    let _ = fs::create_dir_all(flag_file.parent().unwrap());

    let count = read_flag_file(&flag_file) + 1;
    atomic_write(&flag_file, &count.to_string());
    count
}

fn read_flag_file(path: &Path) -> i32 {
    fs::read_to_string(path)
        .ok()
        .and_then(|s| s.trim().parse::<i32>().ok())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn test_is_test_temp_path_accepts_temp_child() {
        let tmp = TempDir::new().unwrap();
        assert!(is_test_temp_path(
            &tmp.path().join("nested").join("hcom.db")
        ));
    }

    #[test]
    fn test_is_test_temp_path_rejects_non_temp() {
        assert!(!is_test_temp_path(
            &PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("hcom.db")
        ));
    }

    #[test]
    fn test_is_test_temp_path_rejects_parent_dir_escape() {
        // A `..` in the not-yet-existing suffix lexically starts_with the temp
        // dir but resolves outside it on the real filesystem. Must fail closed.
        let escape = std::env::temp_dir()
            .join("nonexistent")
            .join("..")
            .join("..")
            .join("etc")
            .join(".hcom")
            .join("hcom.db");
        assert!(!is_test_temp_path(&escape));
    }

    #[test]
    fn test_ensure_hcom_directories_at() {
        let tmp = TempDir::new().unwrap();
        assert!(ensure_hcom_directories_at(tmp.path()));

        // Verify all directories were created
        assert!(tmp.path().join(LOGS_DIR).is_dir());
        assert!(tmp.path().join(LAUNCH_DIR).is_dir());
        assert!(tmp.path().join(FLAGS_DIR).is_dir());
        assert!(tmp.path().join(LAUNCHES_DIR).is_dir());
        assert!(tmp.path().join(ARCHIVE_DIR).is_dir());

        // Idempotent — second call succeeds too
        assert!(ensure_hcom_directories_at(tmp.path()));
    }

    #[cfg(unix)]
    #[test]
    fn ensure_hcom_directories_creates_private_base_directory() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = TempDir::new().unwrap();
        let base = tmp.path().join("state").join(".hcom");

        assert!(ensure_hcom_directories_at(&base));

        let mode = fs::metadata(&base).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
    }

    #[cfg(unix)]
    #[test]
    fn ensure_hcom_directories_restricts_existing_base_directory() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = TempDir::new().unwrap();
        let base = tmp.path().join(".hcom");
        fs::create_dir(&base).unwrap();
        fs::set_permissions(&base, fs::Permissions::from_mode(0o755)).unwrap();

        assert!(ensure_hcom_directories_at(&base));

        let mode = fs::metadata(&base).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
    }

    /// A change of the inode's ctime is what a file watcher would report.
    #[cfg(unix)]
    #[test]
    fn private_directory_is_left_alone_when_already_private() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        let tmp = TempDir::new().unwrap();
        let base = tmp.path().join(".hcom");
        let changed = || {
            let meta = fs::metadata(&base).unwrap();
            (meta.ctime(), meta.ctime_nsec())
        };
        ensure_private_directory(&base).unwrap();
        let before = changed();
        std::thread::sleep(std::time::Duration::from_millis(20));

        ensure_private_directory(&base).unwrap();
        assert_eq!(changed(), before);

        fs::set_permissions(&base, fs::Permissions::from_mode(0o1700)).unwrap();
        ensure_private_directory(&base).unwrap();
        let mode = fs::metadata(&base).unwrap().permissions().mode() & 0o7777;
        assert_eq!(mode, 0o700);
    }

    #[test]
    fn test_atomic_write() {
        let tmp = TempDir::new().unwrap();
        let filepath = tmp.path().join("test.txt");

        assert!(atomic_write(&filepath, "hello world"));
        assert_eq!(fs::read_to_string(&filepath).unwrap(), "hello world");

        // Overwrite
        assert!(atomic_write(&filepath, "new content"));
        assert_eq!(fs::read_to_string(&filepath).unwrap(), "new content");
    }

    #[cfg(unix)]
    #[test]
    fn test_atomic_write_follows_symlink() {
        let tmp = TempDir::new().unwrap();
        let target = tmp.path().join("real").join("settings.json");
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::write(&target, "old").unwrap();
        let link = tmp.path().join("settings.json");
        std::os::unix::fs::symlink(&target, &link).unwrap();

        assert!(atomic_write(&link, "new"));
        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(fs::read_to_string(&target).unwrap(), "new");
    }

    #[cfg(unix)]
    #[test]
    fn test_atomic_write_symlink_hop_limit() {
        let tmp = TempDir::new().unwrap();
        let target = tmp.path().join("settings.json");
        fs::write(&target, "old").unwrap();
        let mut link = target.clone();
        for i in 1..=41 {
            let next = tmp.path().join(format!("link{i}"));
            std::os::unix::fs::symlink(&link, &next).unwrap();
            link = next;
        }

        assert!(atomic_write(&tmp.path().join("link40"), "new"));
        assert_eq!(fs::read_to_string(&target).unwrap(), "new");
        assert!(!atomic_write(&link, "newer"));
    }

    #[cfg(unix)]
    #[test]
    fn test_atomic_write_creates_missing_symlink_target() {
        let tmp = TempDir::new().unwrap();
        let link = tmp.path().join("settings.json");
        std::os::unix::fs::symlink("real/settings.json", &link).unwrap();

        assert!(atomic_write(&link, "new"));
        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(
            fs::read_to_string(tmp.path().join("real").join("settings.json")).unwrap(),
            "new"
        );
    }

    #[test]
    fn test_atomic_write_creates_parent_dirs() {
        let tmp = TempDir::new().unwrap();
        let filepath = tmp.path().join("a").join("b").join("test.txt");

        assert!(atomic_write(&filepath, "nested"));
        assert_eq!(fs::read_to_string(&filepath).unwrap(), "nested");
    }

    #[test]
    fn test_flag_counters() {
        let tmp = TempDir::new().unwrap();

        // Counter starts at 0 (read raw flag file)
        assert_eq!(
            read_flag_file(&tmp.path().join(FLAGS_DIR).join("test_flag")),
            0
        );

        assert_eq!(increment_flag_counter_at(tmp.path(), "test_flag"), 1);
        assert_eq!(
            read_flag_file(&tmp.path().join(FLAGS_DIR).join("test_flag")),
            1
        );

        assert_eq!(increment_flag_counter_at(tmp.path(), "test_flag"), 2);
        assert_eq!(
            read_flag_file(&tmp.path().join(FLAGS_DIR).join("test_flag")),
            2
        );

        // Different flag is independent
        assert_eq!(
            read_flag_file(&tmp.path().join(FLAGS_DIR).join("other_flag")),
            0
        );
    }

    #[test]
    fn test_resolve_hcom_dir_default() {
        let env = HashMap::from([("HOME".to_string(), "/home/test".to_string())]);
        let (path, overridden) = resolve_hcom_dir_from_env(&env, Path::new("/worktree"));
        assert_eq!(path, PathBuf::from("/home/test/.hcom"));
        assert!(!overridden);
    }

    #[test]
    fn test_resolve_hcom_dir_expands_tilde() {
        let env = HashMap::from([
            ("HOME".to_string(), "/home/test".to_string()),
            ("HCOM_DIR".to_string(), "~/custom/.hcom".to_string()),
        ]);
        let (path, overridden) = resolve_hcom_dir_from_env(&env, Path::new("/worktree"));
        assert_eq!(path, PathBuf::from("/home/test/custom/.hcom"));
        assert!(overridden);
    }

    #[test]
    fn test_protected_hcom_dir_component() {
        assert_eq!(
            protected_hcom_dir_component(Path::new("/home/u/proj/.git/hcom")),
            Some(".git")
        );
        assert_eq!(
            protected_hcom_dir_component(Path::new("/home/u/.codex/hcom")),
            Some(".codex")
        );
        assert_eq!(
            protected_hcom_dir_component(Path::new("/home/u/.claude/.hcom")),
            Some(".claude")
        );
        assert_eq!(
            protected_hcom_dir_component(Path::new("/home/u/.agents/.hcom")),
            Some(".agents")
        );
        assert_eq!(
            protected_hcom_dir_component(Path::new("/home/u/.hcom")),
            None
        );
        // Component-wise match: '.gitfoo' must not trigger.
        assert_eq!(
            protected_hcom_dir_component(Path::new("/home/u/.gitfoo/.hcom")),
            None
        );
        assert_eq!(
            protected_hcom_dir_component(Path::new("/home/u/proj/.hcom/sub")),
            None
        );
    }

    #[test]
    fn test_resolve_hcom_dir_makes_relative_absolute() {
        let env = HashMap::from([("HCOM_DIR".to_string(), "relative/.hcom".to_string())]);
        let (path, overridden) = resolve_hcom_dir_from_env(&env, Path::new("/worktree"));
        assert_eq!(path, PathBuf::from("/worktree").join("relative/.hcom"));
        assert!(overridden);
    }
}
