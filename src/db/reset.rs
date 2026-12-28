//! `hcom reset`: archive the conversation and clear it in place.
//!
//! The database file stays where it is, so other processes may keep it open
//! (Windows refuses to delete an open file) and event ids keep counting. Long-
//! lived connections notice through [`RESET_COUNT_KEY`].

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension};

use super::{DEV_ROOT_KV_KEY, HcomDb, is_access_error};

/// Counts resets of this database file. Only ever goes up: a repeated value
/// would hide a reset from a connection that saw it before.
const RESET_COUNT_KEY: &str = "reset_count";
/// Longer than the usual timeout: this is a user command, and worth waiting for.
const RESET_BUSY_TIMEOUT_MS: u32 = 15_000;

/// How long a finished reset waits for readers of the old conversation before
/// it leaves shrinking the files to a later checkpoint.
const COMPACT_BUSY_TIMEOUT_MS: u32 = 500;

/// What a long-lived connection found out about the database it holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DbReset {
    /// The conversation was cleared. Event ids continue.
    Cleared,
    /// The file was replaced. Event ids start over.
    Replaced,
}

impl HcomDb {
    /// Archive the conversation and start an empty one. Returns the archive
    /// directory, or `None` if there was nothing to archive. Unless `everything`
    /// goes, settings and the processes hcom launched are kept.
    ///
    /// A database too damaged to clear is archived as it is and replaced.
    pub fn reset(mut self, everything: bool) -> Result<Option<PathBuf>> {
        let error = match self.reset_in_place(everything) {
            Ok(archive) => return Ok(archive),
            Err(e) => e,
        };
        if is_access_error(&error) || !error.chain().any(|c| c.is::<rusqlite::Error>()) {
            return Err(error);
        }
        crate::log::log_warn("db", "reset.replace_file", &format!("{error:#}"));
        let archive = self.replace_file()?;
        if everything {
            self.conn.execute("DELETE FROM processes", [])?;
            self.kv_set(DEV_ROOT_KV_KEY, None)?;
        }
        Ok(archive.map(PathBuf::from))
    }

    fn reset_in_place(&mut self, everything: bool) -> Result<Option<PathBuf>> {
        self.set_busy_timeout(RESET_BUSY_TIMEOUT_MS)?;
        let mut archive = None;
        // The write lock spans both steps, so nothing can be written after the
        // copy and then cleared without being in the archive.
        let cleared = self.with_write_scope(|| {
            let has_content: bool = self.conn.query_row(
                "SELECT EXISTS (SELECT 1 FROM events) OR EXISTS (SELECT 1 FROM instances)",
                [],
                |row| row.get(0),
            )?;
            if has_content {
                let dir = archive.insert(new_archive_dir(&self.db_path)?);
                self.copy_to(&dir.join("hcom.db"))
                    .context("could not archive the database")?;
            }
            let count = self.read_reset_count()? + 1;
            self.clear_conversation(everything)?;
            self.kv_set(RESET_COUNT_KEY, Some(&count.to_string()))?;
            self.log_reset_event()?;
            Ok(count)
        });
        match cleared {
            Ok(count) => self.reset_count = count,
            Err(e) => {
                // Nothing was cleared, so a partial copy is worth nothing.
                if let Some(dir) = archive {
                    let _ = std::fs::remove_dir_all(dir);
                }
                return Err(e);
            }
        }
        // Give the space back, and don't leave deleted messages in free pages.
        // The reset itself is done, so a reader in the way is no error.
        let compacted = (|| -> Result<()> {
            self.conn.execute_batch("VACUUM")?;
            self.set_busy_timeout(COMPACT_BUSY_TIMEOUT_MS)?;
            Ok(self.conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")?)
        })();
        if let Err(e) = compacted {
            crate::log::log_warn("db", "reset.compact_failed", &format!("{e:#}"));
        }
        Ok(archive)
    }

    /// Copy the committed database to `target`. `VACUUM INTO` can't run in a
    /// transaction, so this reads through a connection of its own.
    fn copy_to(&self, target: &Path) -> Result<()> {
        // SQLite accepts an empty file, and keeps its owner-only mode.
        drop(crate::sys::fs::create_private_new(target)?);
        let reader = Connection::open(&self.db_path)?;
        reader.busy_timeout(std::time::Duration::from_millis(
            RESET_BUSY_TIMEOUT_MS.into(),
        ))?;
        let name = target
            .to_str()
            .context("the archive path is not valid UTF-8")?;
        reader.execute("VACUUM INTO ?1", [name])?;
        // SQLite doesn't sync the copy, and the original is about to go.
        std::fs::OpenOptions::new()
            .write(true)
            .open(target)?
            .sync_all()?;
        Ok(())
    }

    fn clear_conversation(&self, everything: bool) -> Result<()> {
        // The triggers and the search index would make this row by row. They
        // are put back as they were, also if a newer hcom defined them.
        let mut stmt = self.conn.prepare(
            "SELECT type, name, sql FROM sqlite_master
             WHERE (type = 'trigger' AND tbl_name = 'events') OR name = 'events_fts'
             ORDER BY type = 'trigger'",
        )?;
        let derived = stmt
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
            .collect::<rusqlite::Result<Vec<(String, String, String)>>>()?;
        drop(stmt);
        for (kind, name, _) in derived.iter().rev() {
            self.conn
                .execute_batch(&format!("DROP {kind} \"{name}\""))?;
        }
        self.conn.execute_batch(
            "DELETE FROM events;
             DELETE FROM notify_endpoints;
             DELETE FROM process_bindings;
             DELETE FROM session_bindings;
             DELETE FROM claude_actor_capabilities;
             DELETE FROM instances;",
        )?;
        for (_, _, sql) in &derived {
            self.conn.execute_batch(sql)?;
        }
        self.conn.execute(
            "DELETE FROM kv WHERE ?1 OR key != ?2",
            rusqlite::params![everything, DEV_ROOT_KV_KEY],
        )?;
        self.conn
            .execute("DELETE FROM processes WHERE ?1", [everything])?;
        Ok(())
    }

    /// 0 for a database that was never reset, or has no tables yet.
    pub(super) fn read_reset_count(&self) -> Result<i64> {
        read_reset_count(&self.conn)
    }
}

pub(super) fn read_reset_count(conn: &Connection) -> Result<i64> {
    let count = conn
        .prepare_cached("SELECT CAST(value AS INTEGER) FROM kv WHERE key = ?1")?
        .query_row([RESET_COUNT_KEY], |row| row.get(0))
        .optional()?;
    Ok(count.unwrap_or(0))
}

/// Create a directory for one archive of the database at `db_path`.
pub(super) fn new_archive_dir(db_path: &Path) -> Result<PathBuf> {
    let root = db_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(crate::paths::ARCHIVE_DIR);
    std::fs::create_dir_all(&root)?;
    let timestamp = chrono::Local::now().format("%Y-%m-%d_%H%M%S");
    // Two archives in one second must not overwrite each other.
    let mut dir = root.join(format!("session-{timestamp}"));
    let mut copy = 1;
    while let Err(e) = std::fs::create_dir(&dir) {
        if e.kind() != std::io::ErrorKind::AlreadyExists {
            return Err(e.into());
        }
        copy += 1;
        dir = root.join(format!("session-{timestamp}-{copy}"));
    }
    Ok(dir)
}

/// Remove a database and its sidecars, sidecars first: if one is locked, the
/// database itself is still there.
pub(super) fn remove_database_files(db_path: &Path) -> Result<()> {
    for path in [
        crate::paths::sidecar_path(db_path, "-wal"),
        crate::paths::sidecar_path(db_path, "-shm"),
        db_path.to_path_buf(),
    ] {
        match std::fs::remove_file(&path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                anyhow::bail!(
                    "could not remove {}: {e}. Stop other hcom processes using this database and retry",
                    path.display()
                );
            }
            _ => {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn open(dir: &Path) -> HcomDb {
        HcomDb::open_at(&dir.join("hcom.db")).unwrap()
    }

    fn say(db: &HcomDb, text: &str) -> i64 {
        db.log_event("message", "luna", &json!({"from": "luna", "text": text}))
            .unwrap()
    }

    fn count(conn: &Connection, sql: &str) -> i64 {
        conn.query_row(sql, [], |row| row.get(0)).unwrap()
    }

    const MESSAGES: &str = "SELECT COUNT(*) FROM events WHERE type = 'message'";
    const FOUND: &str = "SELECT COUNT(*) FROM events_fts WHERE events_fts MATCH 'zebra'";

    #[test]
    fn reset_archives_and_clears_while_others_have_the_database_open() {
        let dir = tempfile::tempdir().unwrap();
        let db = open(dir.path());
        let mut other = open(dir.path());
        let last = say(&db, "zebra");
        db.conn()
            .execute_batch(
                "INSERT INTO instances (name, session_id, created_at) VALUES ('luna', 's', 1);
                 INSERT INTO session_bindings VALUES ('s', 'luna', 1);
                 INSERT INTO process_bindings VALUES ('p', 's', 'luna', 1);
                 INSERT INTO notify_endpoints (instance, kind, port, updated_at)
                 VALUES ('luna', 'pty', 1, 1);",
            )
            .unwrap();
        assert_eq!(other.reconnect_if_stale(), None);

        let archive = db.reset(false).unwrap().unwrap();

        let archived = Connection::open(archive.join("hcom.db")).unwrap();
        assert_eq!(count(&archived, MESSAGES), 1);
        assert_eq!(count(&archived, FOUND), 1);
        assert_eq!(count(&archived, "SELECT COUNT(*) FROM instances"), 1);
        assert_eq!(
            count(&archived, "PRAGMA user_version"),
            i64::from(super::super::SCHEMA_VERSION)
        );

        assert_eq!(other.reconnect_if_stale(), Some(DbReset::Cleared));
        assert_eq!(other.reconnect_if_stale(), None, "reported once");
        for table in [
            "instances",
            "session_bindings",
            "process_bindings",
            "notify_endpoints",
        ] {
            let sql = format!("SELECT COUNT(*) FROM {table}");
            assert_eq!(count(other.conn(), &sql), 0, "{table}");
        }
        assert_eq!(count(other.conn(), MESSAGES), 0);
        assert_eq!(count(other.conn(), FOUND), 0);
        assert!(other.kv_get("relay_local_reset_ts").unwrap().is_some());

        // Ids go on, and the search index still follows the events.
        let next = say(&other, "zebra again");
        assert!(next > last + 1, "{next} follows the reset event");
        assert_eq!(count(other.conn(), FOUND), 1);
        other.conn().execute("DELETE FROM events", []).unwrap();
        assert_eq!(count(other.conn(), FOUND), 0);
    }

    #[test]
    fn a_reset_does_not_wait_for_a_reader() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hcom.db");
        let db = HcomDb::open_at(&path).unwrap();
        let count = |db: &HcomDb| -> i64 {
            db.conn()
                .query_row("SELECT COUNT(*) FROM events", [], |row| row.get(0))
                .unwrap()
        };
        for _ in 0..3 {
            db.log_event("message", "luna", &serde_json::json!({"text": "hi"}))
                .unwrap();
        }
        let reader = HcomDb::open_at(&path).unwrap();
        reader.conn().execute_batch("BEGIN").unwrap();
        assert_eq!(count(&reader), 3);

        let started = std::time::Instant::now();
        db.reset(false).unwrap().unwrap();
        let limit = u128::from(RESET_BUSY_TIMEOUT_MS / 2);
        assert!(started.elapsed().as_millis() < limit);

        assert_eq!(count(&reader), 3, "still in its snapshot");
        reader.conn().execute_batch("COMMIT").unwrap();
        assert_eq!(count(&reader), 1, "only the reset event");
    }

    #[test]
    fn repeated_resets_are_each_noticed_and_archived() {
        let dir = tempfile::tempdir().unwrap();
        let mut watcher = open(dir.path());
        let mut archives = std::collections::HashSet::new();
        for _ in 0..3 {
            archives.insert(open(dir.path()).reset(false).unwrap());
            assert_eq!(watcher.reconnect_if_stale(), Some(DbReset::Cleared));
        }
        // The first found nothing to archive, the others the reset event.
        assert!(archives.contains(&None));
        assert_eq!(archives.len(), 3);
    }

    #[test]
    fn only_a_plain_reset_keeps_settings_and_processes() {
        let dir = tempfile::tempdir().unwrap();
        let process = crate::pidtrack::TrackedProcess {
            pid: 12345,
            tool: "claude".into(),
            ..Default::default()
        };
        for (everything, expected) in [(false, Some("/src".to_string())), (true, None)] {
            let db = open(dir.path());
            crate::pidtrack::track(&db, &process).unwrap();
            db.kv_set(DEV_ROOT_KV_KEY, Some("/src")).unwrap();
            db.kv_set("events_sub:x", Some("{}")).unwrap();
            db.reset(everything).unwrap();
            let db = open(dir.path());
            assert_eq!(db.kv_get(DEV_ROOT_KV_KEY).unwrap(), expected);
            assert_eq!(db.kv_get("events_sub:x").unwrap(), None);
            let tracked = crate::pidtrack::load(db.conn()).unwrap();
            assert_eq!(tracked.is_empty(), everything);
        }
    }

    #[test]
    fn the_reset_event_names_this_device() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(".tmp")).unwrap();
        std::fs::write(dir.path().join(".tmp/device_id"), "device-1\n").unwrap();
        open(dir.path()).reset(false).unwrap();
        let device: String = open(dir.path())
            .conn()
            .query_row(
                "SELECT json_extract(data, '$.device') FROM events WHERE instance = '_device'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(device, "device-1");
    }

    #[test]
    fn a_failed_reset_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = open(dir.path());
        say(&db, "kept");
        db.conn()
            .execute_batch(
                "CREATE TRIGGER refuse BEFORE DELETE ON kv BEGIN SELECT RAISE(ABORT, 'no'); END;",
            )
            .unwrap();
        db.kv_set("x", Some("y")).unwrap();
        let triggers = "SELECT COUNT(*) FROM sqlite_master WHERE type = 'trigger'";
        let before = count(db.conn(), triggers);

        assert!(db.reset_in_place(false).is_err());

        assert_eq!(count(db.conn(), MESSAGES), 1);
        assert_eq!(count(db.conn(), triggers), before);
        assert_eq!(db.reconnect_if_stale(), None);
        let archives = std::fs::read_dir(dir.path().join("archive")).unwrap();
        assert_eq!(archives.count(), 0);
    }

    #[test]
    fn a_damaged_database_is_archived_as_it_is_and_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let db = open(dir.path());
        say(&db, "kept");
        let process = crate::pidtrack::TrackedProcess {
            pid: 12345,
            tool: "claude".into(),
            ..Default::default()
        };
        crate::pidtrack::track(&db, &process).unwrap();
        db.kv_set(DEV_ROOT_KV_KEY, Some("/src")).unwrap();
        db.conn()
            .execute_batch("DROP TABLE process_bindings")
            .unwrap();

        let archive = db.reset(false).unwrap().unwrap();

        let archived = Connection::open(archive.join("hcom.db")).unwrap();
        assert_eq!(count(&archived, MESSAGES), 1);
        let fresh = open(dir.path());
        assert_eq!(count(fresh.conn(), MESSAGES), 0);
        assert_eq!(
            count(fresh.conn(), "SELECT COUNT(*) FROM process_bindings"),
            0
        );
        assert_eq!(crate::pidtrack::load(fresh.conn()).unwrap(), vec![process]);
        assert_eq!(
            fresh.kv_get(DEV_ROOT_KV_KEY).unwrap().as_deref(),
            Some("/src")
        );
    }

    #[test]
    fn a_database_that_cannot_be_removed_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hcom.db");
        std::fs::create_dir(&path).unwrap();
        let error = remove_database_files(&path).unwrap_err().to_string();
        assert!(error.contains("could not remove"));
        assert!(error.contains("Stop other hcom processes"));
    }
}
