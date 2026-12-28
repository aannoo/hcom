//! SQLite database access for hcom
//!
//! Three loosely-coupled state planes live in a single DB:
//! - `instances`: live per-agent state (TUI display, gating, delivery cursors)
//! - `events`: append-only history / message log / relay replication source
//! - `process_bindings`, `session_bindings`, `notify_endpoints`, `kv`: routing
//!   and control-plane state
//!
//! Callers typically write an event, advance per-instance cursors separately,
//! and touch bindings/endpoints/kv for delivery, identity resolution, relay
//! cursors, request-watch bookkeeping, and other control-plane state.
//!
//! Includes:
//! - Reading unread messages from `events`
//! - Updating cursor position (instances.last_event_id)
//! - Reading instance status
//! - Registering notify endpoints

use anyhow::{Context, Result};
use rusqlite::{Connection, Transaction, TransactionBehavior};

use crate::shared::time::now_epoch_f64;

mod claude_actors;
mod events;
mod instances;
mod kv;
mod notify;
pub(crate) mod reqwatch_policy;
mod sessions;
pub(crate) mod subscriptions;

pub use events::Message;
pub use instances::InstanceRow;
#[allow(unused_imports)]
pub use instances::InstanceStatus;
pub use instances::observe_pid_identity;

/// Schema version - bump on any schema change.
const SCHEMA_VERSION: i32 = 20;
pub const DEV_ROOT_KV_KEY: &str = "config:dev_root";
const MIGRATIONS: &[(i32, &str)] = &[
    (
        17,
        "ALTER TABLE instances ADD COLUMN terminal_preset_requested TEXT DEFAULT '';
         ALTER TABLE instances ADD COLUMN terminal_preset_effective TEXT DEFAULT '';
         UPDATE instances
         SET terminal_preset_effective = json_extract(launch_context, '$.terminal_preset')
         WHERE launch_context != '' AND json_valid(launch_context) AND json_extract(launch_context, '$.terminal_preset') IS NOT NULL;",
    ),
    (
        18,
        "ALTER TABLE instances ADD COLUMN last_seen INTEGER DEFAULT 0;
         CREATE TABLE IF NOT EXISTS claude_actor_capabilities (
             token TEXT PRIMARY KEY,
             session_id TEXT NOT NULL,
             tool_use_id TEXT NOT NULL,
             agent_id TEXT NOT NULL DEFAULT '',
             instance_name TEXT NOT NULL,
             created_at INTEGER NOT NULL,
             expires_at INTEGER NOT NULL,
             last_seen INTEGER NOT NULL,
             UNIQUE(session_id, tool_use_id, agent_id)
         );
         CREATE INDEX IF NOT EXISTS idx_claude_actor_expiry
             ON claude_actor_capabilities(expires_at);
         CREATE INDEX IF NOT EXISTS idx_claude_actor_session
             ON claude_actor_capabilities(session_id);",
    ),
    (
        19,
        "CREATE TRIGGER IF NOT EXISTS events_fts_delete
         AFTER DELETE ON events BEGIN
             DELETE FROM events_fts WHERE rowid = old.id;
         END;
         DELETE FROM events_fts WHERE rowid NOT IN (SELECT id FROM events);",
    ),
    (
        20,
        "UPDATE instances
         SET terminal_preset_effective = json_extract(launch_context, '$.terminal_preset_effective')
         WHERE COALESCE(terminal_preset_effective, '') = ''
           AND CASE WHEN json_valid(launch_context) THEN
               json_type(launch_context, '$.terminal_preset_effective') = 'text'
               AND json_extract(launch_context, '$.terminal_preset_effective') != ''
               ELSE 0 END;",
    ),
];

/// Schema compatibility check result
enum SchemaCompat {
    /// Schema is compatible (or fresh DB) — proceed with init_db
    Ok,
    /// Schema is incompatible — archive, reconnect, reinit
    NeedsArchive(String, Option<i32>),
    /// DB is newer than code — stale process, work with existing schema
    StaleProcess,
}

/// Database handle for hcom operations
pub struct HcomDb {
    conn: Connection,
    db_path: std::path::PathBuf,
    db_inode: u64,
    settings: ConnSettings,
}

/// Per-connection SQLite settings. Kept on the handle so they survive a
/// database replacement (`reconnect_if_stale`, schema archive).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ConnSettings {
    pub busy_timeout_ms: u32,
    /// `synchronous=NORMAL`: WAL commits are not fsynced (see `relax_commit_sync`).
    pub relaxed_sync: bool,
    /// `synchronous=OFF`: tests and integration fixtures only.
    pub no_sync: bool,
}

impl ConnSettings {
    pub(crate) fn standard() -> Self {
        Self {
            busy_timeout_ms: 5000,
            relaxed_sync: false,
            no_sync: cfg!(test) || std::env::var_os("HCOM_TEST_DB_NOSYNC").is_some(),
        }
    }

    fn apply(&self, conn: &Connection) -> Result<()> {
        // Every test opens a fresh tempdir DB, and the fsyncs of WAL conversion
        // and the schema commit cost ~170ms per open on Windows — most of the
        // unit suite's runtime, serialized behind the test env lock. Tests
        // never exercise crash durability, so skip the syncs. Integration
        // fixtures opt their hcom processes in via HCOM_TEST_DB_NOSYNC.
        if self.no_sync {
            conn.execute_batch("PRAGMA synchronous=OFF;")?;
        } else if self.relaxed_sync {
            conn.execute_batch("PRAGMA synchronous=NORMAL;")?;
        }
        // busy_timeout first: converting a fresh db to WAL takes a brief
        // exclusive lock, so with a 0 timeout a concurrent first-open (or heavy
        // load) fails instantly with SQLITE_BUSY. Setting the timeout up front
        // makes the WAL conversion retry instead.
        conn.execute_batch(&format!(
            "PRAGMA busy_timeout={}; PRAGMA foreign_keys=ON; PRAGMA journal_mode=WAL;",
            self.busy_timeout_ms
        ))?;
        Ok(())
    }
}

/// Whether SQLite failed to reach or lock the database, as opposed to finding
/// something wrong in it. Says nothing about whether the database is usable.
fn is_access_error(error: &anyhow::Error) -> bool {
    use rusqlite::ErrorCode::*;
    error
        .chain()
        .filter_map(|cause| cause.downcast_ref::<rusqlite::Error>())
        .filter_map(|e| e.sqlite_error_code())
        .any(|code| {
            matches!(
                code,
                DatabaseBusy
                    | DatabaseLocked
                    | DiskFull
                    | ReadOnly
                    | SystemIoFailure
                    | CannotOpen
                    | PermissionDenied
            )
        })
}

fn get_inode(path: &std::path::Path) -> u64 {
    crate::sys::fs::file_id(path)
}

/// Reject filesystem-backed unit-test databases that are not disposable state.
/// This is a last-resort tripwire for code paths that bypass Config entirely.
///
/// A path is disposable if a fixture registered its root, or if it sits under
/// the system temp tree — the backstop for ad-hoc `tempfile` DBs opened by
/// explicit path. Unlike the Config redirect, this stays lenient about temp
/// geography because tests only ever hand `open_raw` their own throwaway paths;
/// the inherited-real-DB threat flows through Config, which is registry-gated.
#[cfg(test)]
fn assert_isolated_db_path(db_path: &std::path::Path) {
    if db_path == std::path::Path::new(":memory:") {
        return;
    }

    if crate::paths::test_roots::is_registered(db_path) {
        return;
    }

    assert!(
        crate::paths::is_test_temp_path(db_path),
        "test refused to open a DB at {} (not a registered or temp-tree path).\n\
         This path is not disposable test state, so open_raw fails closed.\n\
         Tests must install an isolated environment first:\n    \
         let (_dir, _hcom_dir, _home, _guard) = crate::hooks::test_helpers::isolated_test_env();",
        db_path.display(),
    );
}

impl HcomDb {
    /// Open a hardened connection: secure the directory and database files to
    /// owner-only modes (see `paths::ensure_private_db`), then open with the
    /// standard hcom PRAGMAs. The single write path for opening the DB.
    fn open_connection(db_path: &std::path::Path, settings: &ConnSettings) -> Result<Connection> {
        crate::paths::ensure_private_db(db_path)
            .with_context(|| format!("Failed to secure database: {}", db_path.display()))?;

        let conn = Connection::open(db_path)
            .with_context(|| format!("Failed to open database: {}", db_path.display()))?;
        settings.apply(&conn)?;

        Ok(conn)
    }

    /// Access the underlying SQLite connection (for direct queries).
    pub fn conn(&self) -> &Connection {
        &self.conn
    }

    /// Counts the commits made on this connection from now on.
    #[cfg(test)]
    pub fn count_commits(&mut self) -> std::sync::Arc<std::sync::atomic::AtomicUsize> {
        let count = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hook = count.clone();
        self.conn
            .commit_hook(Some(move || {
                hook.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                false
            }))
            .expect("install commit hook");
        count
    }

    /// Run `f` inside a `BEGIN IMMEDIATE` transaction and commit on success.
    ///
    /// The immediate write lock makes read-modify-write sequences atomic
    /// across the separate database connections used by hook processes.
    /// Queries inside `f` must use the provided transaction.
    pub fn with_immediate_transaction<T>(
        &self,
        f: impl FnOnce(&Transaction<'_>) -> Result<T>,
    ) -> Result<T> {
        let txn = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let result = f(&txn)?;
        txn.commit()?;
        Ok(result)
    }

    /// Run `f` atomically on this connection: in its own `BEGIN IMMEDIATE`
    /// transaction when none is open, or in a savepoint nested inside the
    /// caller's transaction. Any error rolls back every write made by `f`.
    pub fn with_write_scope<T>(&self, f: impl FnOnce() -> Result<T>) -> Result<T> {
        let own_transaction = self.conn.is_autocommit();
        let (begin, commit, rollback) = if own_transaction {
            ("BEGIN IMMEDIATE", "COMMIT", "ROLLBACK")
        } else {
            (
                "SAVEPOINT hcom_write_scope",
                "RELEASE hcom_write_scope",
                "ROLLBACK TO hcom_write_scope; RELEASE hcom_write_scope",
            )
        };
        self.conn.execute_batch(begin)?;
        let result = f().and_then(|value| {
            self.conn.execute_batch(commit)?;
            Ok(value)
        });
        if result.is_err() {
            let _ = self.conn.execute_batch(rollback);
        }
        result
    }

    /// Access the filesystem path backing this DB handle.
    pub fn path(&self) -> &std::path::Path {
        &self.db_path
    }

    /// Open the hcom database at ~/.hcom/hcom.db with schema migration/compat.
    pub fn open() -> Result<Self> {
        let hcom_dir = crate::paths::hcom_dir();
        crate::paths::ensure_private_directory(&hcom_dir)
            .with_context(|| format!("Failed to secure hcom directory: {}", hcom_dir.display()))?;
        Self::open_at(&hcom_dir.join("hcom.db"))
    }

    /// Open the hcom database at a specific path with schema migration/compat.
    pub fn open_at(db_path: &std::path::Path) -> Result<Self> {
        let mut db = Self::open_raw(db_path)?;
        db.ensure_schema()?;
        Ok(db)
    }

    /// Open DB connection without schema checks (for testing only).
    pub fn open_raw(db_path: &std::path::Path) -> Result<Self> {
        Self::open_raw_settings(db_path, ConnSettings::standard())
    }

    fn open_raw_settings(db_path: &std::path::Path, settings: ConnSettings) -> Result<Self> {
        #[cfg(test)]
        assert_isolated_db_path(db_path);
        let conn = Self::open_connection(db_path, &settings)?;

        let inode = get_inode(db_path);

        Ok(Self {
            conn,
            db_path: db_path.to_path_buf(),
            db_inode: inode,
            settings,
        })
    }

    /// Test-only: open with explicit settings and no schema work.
    #[cfg(test)]
    pub(crate) fn open_raw_with(db_path: &std::path::Path, settings: ConnSettings) -> Result<Self> {
        Self::open_raw_settings(db_path, settings)
    }

    /// Change this connection's busy timeout. Kept in the settings, so it
    /// survives `reconnect_if_stale`.
    pub fn set_busy_timeout(&mut self, ms: u32) -> Result<()> {
        self.conn
            .execute_batch(&format!("PRAGMA busy_timeout={ms};"))?;
        self.settings.busy_timeout_ms = ms;
        Ok(())
    }

    /// Switch this connection to `synchronous=NORMAL`: a commit no longer
    /// fsyncs the WAL (checkpoints and FULL commits on other connections still
    /// do, and make earlier frames durable). Only for connections that commit
    /// no message, cursor or ack. Call after `open()` so a schema migration
    /// commits FULL. The setting survives `reconnect_if_stale`.
    pub fn relax_commit_sync(&mut self) {
        self.settings.relaxed_sync = true;
        if let Err(e) = self.settings.apply(&self.conn) {
            crate::log::log_warn("native", "db.sync_relax_fail", &e.to_string());
        }
    }

    /// Reconnect if the DB file was replaced (e.g., by hcom reset / schema bump).
    /// Long-lived threads (PTY delivery, listeners) hold an open connection to the
    /// old inode; this moves them onto the new DB file.
    /// Returns true if reconnection happened.
    pub fn reconnect_if_stale(&mut self) -> bool {
        let current_inode = get_inode(&self.db_path);
        if current_inode == 0 || current_inode == self.db_inode {
            return false;
        }
        // DB file replaced — reconnect
        use crate::log::{log_error, log_info};
        // Best-effort re-harden: the replacement was written by another hcom
        // process (reset/archive) that already secured it, so failing here must
        // not wedge a live delivery/listener loop — log and continue.
        if let Err(e) = crate::paths::ensure_private_db(&self.db_path) {
            use crate::log::log_warn;
            log_warn(
                "native",
                "db.secure_fail",
                &format!("Failed to re-secure DB after replacement: {}", e),
            );
        }
        match Connection::open(&self.db_path) {
            Ok(new_conn) => {
                if let Err(e) = self.settings.apply(&new_conn) {
                    use crate::log::log_warn;
                    log_warn(
                        "native",
                        "db.pragma_fail",
                        &format!("PRAGMA setup failed after reconnect: {}", e),
                    );
                }
                log_info(
                    "native",
                    "db.reconnect",
                    &format!(
                        "DB file replaced (inode {} -> {}), reconnected",
                        self.db_inode, current_inode
                    ),
                );
                self.conn = new_conn;
                self.db_inode = current_inode;
                true
            }
            Err(e) => {
                log_error(
                    "native",
                    "db.reconnect_fail",
                    &format!("Failed to reconnect: {}", e),
                );
                false
            }
        }
    }

    /// Initialize database schema. Idempotent (IF NOT EXISTS).
    /// Creates all tables, indexes, events_v view, FTS5 virtual table + trigger,
    /// and sets PRAGMA user_version.
    pub fn init_db(&self) -> Result<()> {
        // Skip if already at current version (avoids DROP VIEW race with concurrent readers)
        let current: i32 = self
            .conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))?;
        if current == SCHEMA_VERSION {
            return Ok(());
        }

        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        // A concurrent initializer may have finished while we acquired the
        // write lock. Avoid rebuilding its view after it published the schema.
        let current: i32 = tx.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        if current == SCHEMA_VERSION {
            return Ok(());
        }

        tx.execute_batch(
            "
            -- Events table
            CREATE TABLE IF NOT EXISTS events (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                timestamp TEXT NOT NULL,
                type TEXT NOT NULL,
                instance TEXT NOT NULL,
                data TEXT NOT NULL
            );

            -- Notify endpoints
            CREATE TABLE IF NOT EXISTS notify_endpoints (
                instance TEXT NOT NULL,
                kind TEXT NOT NULL,
                port INTEGER NOT NULL,
                updated_at REAL NOT NULL,
                PRIMARY KEY (instance, kind)
            );
            CREATE INDEX IF NOT EXISTS idx_notify_endpoints_instance ON notify_endpoints(instance);
            CREATE INDEX IF NOT EXISTS idx_notify_endpoints_port ON notify_endpoints(port);

            -- Process bindings
            CREATE TABLE IF NOT EXISTS process_bindings (
                process_id TEXT PRIMARY KEY,
                session_id TEXT,
                instance_name TEXT,
                updated_at REAL NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_process_bindings_instance ON process_bindings(instance_name);
            CREATE INDEX IF NOT EXISTS idx_process_bindings_session ON process_bindings(session_id);

            -- Session bindings
            CREATE TABLE IF NOT EXISTS session_bindings (
                session_id TEXT PRIMARY KEY,
                instance_name TEXT NOT NULL,
                created_at REAL NOT NULL,
                FOREIGN KEY (instance_name) REFERENCES instances(name) ON DELETE CASCADE
            );
            CREATE INDEX IF NOT EXISTS idx_session_bindings_instance ON session_bindings(instance_name);

            -- Instances table
            CREATE TABLE IF NOT EXISTS instances (
                name TEXT PRIMARY KEY,
                session_id TEXT UNIQUE,
                parent_session_id TEXT,
                parent_name TEXT,
                tag TEXT,
                last_event_id INTEGER DEFAULT 0,
                status TEXT DEFAULT 'active',
                status_time INTEGER DEFAULT 0,
                last_seen INTEGER DEFAULT 0,
                status_context TEXT DEFAULT '',
                status_detail TEXT DEFAULT '',
                last_stop INTEGER DEFAULT 0,
                directory TEXT,
                created_at REAL NOT NULL,
                transcript_path TEXT DEFAULT '',
                tcp_mode INTEGER DEFAULT 0,
                wait_timeout INTEGER,
                background INTEGER DEFAULT 0,
                background_log_file TEXT DEFAULT '',
                name_announced INTEGER DEFAULT 0,
                agent_id TEXT UNIQUE,
                running_tasks TEXT DEFAULT '',
                origin_device_id TEXT DEFAULT '',
                hints TEXT DEFAULT '',
                subagent_timeout INTEGER,
                tool TEXT DEFAULT 'claude',
                launch_args TEXT DEFAULT '',
                terminal_preset_requested TEXT DEFAULT '',
                terminal_preset_effective TEXT DEFAULT '',
                idle_since TEXT DEFAULT '',
                pid INTEGER DEFAULT NULL,
                launch_context TEXT DEFAULT '',
                FOREIGN KEY (parent_session_id) REFERENCES instances(session_id) ON DELETE SET NULL
            );

            -- Claude shell actor capabilities
            CREATE TABLE IF NOT EXISTS claude_actor_capabilities (
                token TEXT PRIMARY KEY,
                session_id TEXT NOT NULL,
                tool_use_id TEXT NOT NULL,
                agent_id TEXT NOT NULL DEFAULT '',
                instance_name TEXT NOT NULL,
                created_at INTEGER NOT NULL,
                expires_at INTEGER NOT NULL,
                last_seen INTEGER NOT NULL,
                UNIQUE(session_id, tool_use_id, agent_id)
            );
            CREATE INDEX IF NOT EXISTS idx_claude_actor_expiry ON claude_actor_capabilities(expires_at);
            CREATE INDEX IF NOT EXISTS idx_claude_actor_session ON claude_actor_capabilities(session_id);

            -- KV table
            CREATE TABLE IF NOT EXISTS kv (key TEXT PRIMARY KEY, value TEXT);

            -- Event indexes
            CREATE INDEX IF NOT EXISTS idx_timestamp ON events(timestamp);
            CREATE INDEX IF NOT EXISTS idx_type ON events(type);
            CREATE INDEX IF NOT EXISTS idx_instance ON events(instance);
            CREATE INDEX IF NOT EXISTS idx_type_instance ON events(type, instance);

            -- Instance indexes
            CREATE INDEX IF NOT EXISTS idx_session_id ON instances(session_id);
            CREATE INDEX IF NOT EXISTS idx_parent_session_id ON instances(parent_session_id);
            CREATE INDEX IF NOT EXISTS idx_parent_name ON instances(parent_name);
            CREATE INDEX IF NOT EXISTS idx_created_at ON instances(created_at DESC);
            CREATE INDEX IF NOT EXISTS idx_status ON instances(status);
            CREATE UNIQUE INDEX IF NOT EXISTS idx_agent_id_unique ON instances(agent_id) WHERE agent_id IS NOT NULL;
            CREATE INDEX IF NOT EXISTS idx_instances_origin ON instances(origin_device_id);

            -- Flattened events view (DROP first to apply schema changes)
            DROP VIEW IF EXISTS events_v;
            CREATE VIEW IF NOT EXISTS events_v AS
            SELECT
                id, timestamp, type, instance, data,
                json_extract(data, '$.from') as msg_from,
                json_extract(data, '$.text') as msg_text,
                json_extract(data, '$.scope') as msg_scope,
                json_extract(data, '$.sender_kind') as msg_sender_kind,
                json_extract(data, '$.delivered_to') as msg_delivered_to,
                json_extract(data, '$.mentions') as msg_mentions,
                json_extract(data, '$.intent') as msg_intent,
                json_extract(data, '$.thread') as msg_thread,
                json_extract(data, '$.reply_to') as msg_reply_to,
                json_extract(data, '$.reply_to_local') as msg_reply_to_local,
                json_extract(data, '$.bundle_id') as bundle_id,
                json_extract(data, '$.title') as bundle_title,
                json_extract(data, '$.description') as bundle_description,
                json_extract(data, '$.extends') as bundle_extends,
                json_extract(data, '$.refs.events') as bundle_events,
                json_extract(data, '$.refs.files') as bundle_files,
                json_extract(data, '$.refs.transcript') as bundle_transcript,
                json_extract(data, '$.created_by') as bundle_created_by,
                json_extract(data, '$.status') as status_val,
                json_extract(data, '$.context') as status_context,
                json_extract(data, '$.detail') as status_detail,
                json_extract(data, '$.action') as life_action,
                json_extract(data, '$.by') as life_by,
                json_extract(data, '$.batch_id') as life_batch_id,
                json_extract(data, '$.reason') as life_reason
            FROM events;

            -- FTS5 full-text search index
            CREATE VIRTUAL TABLE IF NOT EXISTS events_fts USING fts5(
                searchable,
                tokenize='unicode61'
            );
            CREATE TRIGGER IF NOT EXISTS events_fts_insert
            AFTER INSERT ON events BEGIN
                INSERT INTO events_fts(rowid, searchable) VALUES (
                    new.id,
                    COALESCE(json_extract(new.data, '$.text'), '') || ' ' ||
                    COALESCE(json_extract(new.data, '$.from'), '') || ' ' ||
                    COALESCE(new.instance, '') || ' ' ||
                    COALESCE(json_extract(new.data, '$.context'), '') || ' ' ||
                    COALESCE(json_extract(new.data, '$.detail'), '') || ' ' ||
                    COALESCE(json_extract(new.data, '$.action'), '') || ' ' ||
                    COALESCE(json_extract(new.data, '$.reason'), '')
                );
            END;
            CREATE TRIGGER IF NOT EXISTS events_fts_delete
            AFTER DELETE ON events BEGIN
                DELETE FROM events_fts WHERE rowid = old.id;
            END;
            ",
        )?;

        // Set schema version
        tx.execute_batch(&format!("PRAGMA user_version = {}", SCHEMA_VERSION))?;
        tx.commit()?;

        Ok(())
    }

    /// Full schema bootstrap: check version, archive if mismatched, reconnect, init.
    ///
    /// Checks schema version, archives DB if mismatched, reconnects, and reinitializes.
    /// Call after open() for production use.
    pub fn ensure_schema(&mut self) -> Result<()> {
        match self.check_schema_compat()? {
            SchemaCompat::Ok => {
                self.init_db()?;
                Ok(())
            }
            SchemaCompat::NeedsArchive(reason, _) => {
                match self.try_apply_migrations() {
                    Ok(true) => return Ok(()),
                    Ok(false) => {}
                    // The database is fine, this process just couldn't get at
                    // it: archiving would take it away from everyone.
                    Err(e) if is_access_error(&e) => {
                        return Err(e.context(format!("could not migrate the database ({reason})")));
                    }
                    Err(e) => {
                        crate::log::log_warn(
                            "db",
                            "schema.migration_failed",
                            &format!("{reason}: migrating to v{SCHEMA_VERSION} failed: {e}"),
                        );
                    }
                }
                self.archive_and_recreate()
            }
            SchemaCompat::StaleProcess => {
                // DB is newer than our code — work with it, don't archive
                Ok(())
            }
        }
    }

    /// Move an unusable database to the archive and start a fresh one. One
    /// process at a time: whoever waited here finds the replacement in place.
    fn archive_and_recreate(&mut self) -> Result<()> {
        let mut lock_path = self.db_path.as_os_str().to_os_string();
        lock_path.push(".archive.lock");
        // Held until this function returns.
        let lock = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
            .context("Failed to open the database archive lock")?;
        crate::sys::fs::lock_exclusive(&lock).context("Failed to lock the database archive")?;

        self.reopen()?;
        let reason = match self.check_schema_compat()? {
            SchemaCompat::Ok => return self.init_db(),
            SchemaCompat::StaleProcess => return Ok(()),
            SchemaCompat::NeedsArchive(reason, _) => reason,
        };
        eprintln!("hcom: {}, archiving...", reason);

        // Snapshot running instances to pidtrack before archive so orphan
        // recovery can re-register them into the fresh DB.
        self.snapshot_running_to_pidtrack();

        // Release our handle to the old DB file before archiving. Windows
        // refuses to delete a file that still has an open handle; Unix
        // unlinks an open file fine, so this is a no-op there.
        //
        // This only releases *our own* connection. If any other hcom
        // process — another agent instance, a relay worker, a hook
        // invocation — has the same DB file open at this moment, the
        // `remove_file` inside `archive_db_at` below can still fail on
        // Windows; see the doc comment there for why closing our own
        // handle isn't sufficient in general.
        self.conn = Connection::open_in_memory()?;

        // Archive the old DB
        let archive_path = Self::archive_db_at(&self.db_path)?;
        if let Some(ref path) = archive_path {
            eprintln!("hcom: Archived to {}", path);
            eprintln!("       Query with: hcom archive 1");
        }

        self.reopen()?;
        self.init_db()?;

        // Log reset event to fresh DB
        self.log_reset_event()
    }

    /// Point this handle at whatever file is at the path now.
    fn reopen(&mut self) -> Result<()> {
        self.conn = Self::open_connection(&self.db_path, &self.settings)?;
        self.db_inode = get_inode(&self.db_path);
        Ok(())
    }

    /// Internal: check schema compatibility without taking action.
    fn check_schema_compat(&self) -> Result<SchemaCompat> {
        let version: i32 = self
            .conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap_or(0);

        // Check what tables exist
        let mut stmt = self
            .conn
            .prepare("SELECT name FROM sqlite_master WHERE type='table'")?;
        let tables: std::collections::HashSet<String> = stmt
            .query_map([], |row| row.get::<_, String>(0))?
            .filter_map(|r| r.ok())
            .collect();

        let required: std::collections::HashSet<&str> = [
            "events",
            "instances",
            "kv",
            "notify_endpoints",
            "session_bindings",
            "claude_actor_capabilities",
        ]
        .into_iter()
        .collect();

        if version == 0 {
            // Race handling: another process may be initializing
            if !tables.is_empty() && required.iter().any(|t| tables.contains(*t)) {
                let mut resolved_version = 0i32;
                for _ in 0..20 {
                    let v2: i32 = self
                        .conn
                        .query_row("PRAGMA user_version", [], |row| row.get(0))
                        .unwrap_or(0);
                    if v2 != 0 {
                        resolved_version = v2;
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
                if resolved_version == SCHEMA_VERSION {
                    return Ok(SchemaCompat::Ok);
                }
                if resolved_version > SCHEMA_VERSION {
                    crate::log::log_warn(
                        "db",
                        "schema.stale_process",
                        &format!(
                            "DB v{} > code v{}, working with newer schema",
                            resolved_version, SCHEMA_VERSION
                        ),
                    );
                    return Ok(SchemaCompat::StaleProcess);
                }
                if resolved_version != 0 {
                    // Not ours to judge by the unversioned read above.
                    return Ok(SchemaCompat::NeedsArchive(
                        format!(
                            "DB version mismatch (DB v{resolved_version}, code v{SCHEMA_VERSION})"
                        ),
                        Some(resolved_version),
                    ));
                }
                // Timeout exhausted — another process is still initializing.
                // Return Ok rather than falling through to NeedsArchive which
                // would incorrectly archive a valid in-progress DB.
                crate::log::log_warn(
                    "db",
                    "schema.init_timeout",
                    "Concurrent init poll timed out, assuming OK",
                );
                return Ok(SchemaCompat::Ok);
            }
            // Fresh DB (no tables) - safe to initialize
            if tables.is_empty() {
                return Ok(SchemaCompat::Ok);
            }
            // Has tables but not ours - fresh enough
            return Ok(SchemaCompat::Ok);
        }

        if version != SCHEMA_VERSION {
            if version > SCHEMA_VERSION {
                // DB newer than code - stale process, work with it
                crate::log::log_warn(
                    "db",
                    "schema.stale_process",
                    &format!(
                        "DB v{} > code v{}, working with newer schema",
                        version, SCHEMA_VERSION
                    ),
                );
                return Ok(SchemaCompat::StaleProcess);
            }
            // DB older - needs archive
            return Ok(SchemaCompat::NeedsArchive(
                format!(
                    "DB version mismatch (DB v{}, code v{})",
                    version, SCHEMA_VERSION
                ),
                Some(version),
            ));
        }

        // Verify required tables exist
        let have_all = required.iter().all(|t| tables.contains(*t));
        if !have_all {
            let missing: Vec<&&str> = required.iter().filter(|t| !tables.contains(**t)).collect();
            return Ok(SchemaCompat::NeedsArchive(
                format!("DB missing tables {:?}", missing),
                None,
            ));
        }

        // Column guard: verify all expected columns exist (catches partial schema from
        // version bump before migration was written)
        let missing_col: Option<String> = self
            .conn
            .prepare("PRAGMA table_info(instances)")
            .and_then(|mut s| {
                let cols: Vec<String> = s
                    .query_map([], |row| row.get::<_, String>(1))?
                    .filter_map(|r| r.ok())
                    .collect();
                let required = [
                    "tool",
                    "terminal_preset_requested",
                    "terminal_preset_effective",
                    "last_seen",
                ];
                Ok(required
                    .iter()
                    .find(|c| !cols.contains(&c.to_string()))
                    .map(|s| s.to_string()))
            })
            .unwrap_or(None);
        if let Some(col) = missing_col {
            return Ok(SchemaCompat::NeedsArchive(
                format!("DB schema missing instances.{}", col),
                Some(version),
            ));
        }

        Ok(SchemaCompat::Ok)
    }

    /// Decide the version to migrate *from* when repairing a DB that may have
    /// been stamped without actually running its migrations.
    ///
    /// Migrations only ADD COLUMN, so an existing column proves its migration
    /// ran. We walk back to the migration that adds the earliest column still
    /// missing; a genuinely up-to-date-but-one-behind DB (all older columns
    /// present) just re-runs the remaining steps.
    fn repair_migrate_from(&self, version: i32) -> i32 {
        let columns: std::collections::HashSet<String> = self
            .conn
            .prepare("PRAGMA table_info(instances)")
            .and_then(|mut s| {
                Ok(s.query_map([], |row| row.get::<_, String>(1))?
                    .filter_map(|r| r.ok())
                    .collect())
            })
            .unwrap_or_default();

        // (migration version, a column that migration introduces)
        const COLUMN_MIGRATIONS: &[(i32, &str)] =
            &[(17, "terminal_preset_requested"), (18, "last_seen")];
        for (migration, column) in COLUMN_MIGRATIONS {
            if !columns.contains(*column) {
                return migration - 1;
            }
        }

        // All migration-added columns present: ordinary version-behind DB, or a
        // current stamp flagged for some other reason — re-run just the last step.
        if version >= SCHEMA_VERSION {
            SCHEMA_VERSION - 1
        } else {
            version
        }
    }

    /// Try in-place migration for consecutive schema versions.
    ///
    /// Returns `Ok(false)` if any step is missing from `MIGRATIONS`,
    /// causing `ensure_schema()` to fall back to archive+recreate.
    fn try_apply_migrations(&self) -> Result<bool> {
        // Take the write lock before judging the schema: another process may
        // have migrated the database while we waited for it.
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let old_version = match self.check_schema_compat()? {
            SchemaCompat::Ok | SchemaCompat::StaleProcess => return Ok(true),
            SchemaCompat::NeedsArchive(_, None) => return Ok(false),
            // A DB can be stamped at some version yet be missing columns
            // an earlier migration should have added ("stamped without
            // migration"). The stamp alone can't tell us how far back to
            // start, so key off the columns actually present.
            SchemaCompat::NeedsArchive(_, Some(version)) => self.repair_migrate_from(version),
        };
        if old_version <= 0 || old_version >= SCHEMA_VERSION {
            return Ok(false);
        }
        for next_version in (old_version + 1)..=SCHEMA_VERSION {
            if next_version == 17 {
                let has_launch_context = tx
                    .prepare("PRAGMA table_info(instances)")?
                    .query_map([], |row| row.get::<_, String>(1))?
                    .filter_map(|r| r.ok())
                    .any(|col| col == "launch_context");
                if !has_launch_context {
                    tx.execute(
                        "ALTER TABLE instances ADD COLUMN launch_context TEXT DEFAULT ''",
                        [],
                    )?;
                }
            }
            let Some((_, sql)) = MIGRATIONS.iter().find(|(v, _)| *v == next_version) else {
                return Ok(false);
            };
            let has_status_time = if next_version == 18 {
                let mut statement = tx.prepare("PRAGMA table_info(instances)")?;
                let columns: Vec<String> = statement
                    .query_map([], |row| row.get::<_, String>(1))?
                    .filter_map(|row| row.ok())
                    .collect();
                columns.iter().any(|column| column == "status_time")
            } else {
                false
            };
            tx.execute_batch(sql)?;
            if next_version == 18 && has_status_time {
                tx.execute(
                    "UPDATE instances SET last_seen = status_time WHERE last_seen = 0",
                    [],
                )?;
            }
            tx.execute_batch(&format!("PRAGMA user_version = {}", next_version))?;
        }
        tx.commit()?;
        Ok(true)
    }

    /// Archive current database at a given path.
    /// WAL checkpoint, copy to archive dir (sibling archive/ directory), delete original.
    ///
    /// Known, deliberately deferred limitation on Windows: the `remove_file`
    /// below can fail even though the caller already released its own
    /// connection (see `ensure_schema`). Windows only allows deleting a file
    /// while other handles remain open if *every* one of those handles was
    /// opened with `FILE_SHARE_DELETE` — and SQLite's Windows VFS (and thus
    /// rusqlite's default `Connection::open`) does not request that flag.
    /// Unix has no equivalent restriction; `unlink` on an open file always
    /// succeeds there, which is why this asymmetry doesn't show up in the
    /// Unix path at all.
    ///
    /// In practice this only bites when a schema-version mismatch forces an
    /// archive-and-reset (rare) while some other hcom process — another agent
    /// instance, a relay worker, a hook invocation — still has the same DB
    /// file open anywhere on the machine. When that happens, this call
    /// returns a real, un-recoverable-in-place `Err`; there is no retry that
    /// helps within this function. A proper fix would need a different
    /// strategy entirely — e.g. copying the live file's contents into a fresh
    /// DB and resetting schema in place, rather than deleting the original —
    /// so no cross-process handle-closing coordination is required. That is a
    /// larger change than this narrow Windows-support pass and is deferred
    /// given how rare schema mismatches are in practice.
    fn archive_db_at(db_path: &std::path::Path) -> Result<Option<String>> {
        if !db_path.exists() {
            return Ok(None);
        }

        let db_wal = db_path.with_extension("db-wal");
        let db_shm = db_path.with_extension("db-shm");

        // WAL checkpoint before archive
        if let Ok(temp_conn) = Connection::open(db_path) {
            let _ = temp_conn.execute_batch("PRAGMA wal_checkpoint(PASSIVE)");
        }

        // Create archive directory next to the DB file
        let parent = db_path
            .parent()
            .unwrap_or_else(|| std::path::Path::new("."));
        let timestamp = crate::commands::reset_ops::get_archive_timestamp();
        let archive_root = parent.join("archive");
        std::fs::create_dir_all(&archive_root)?;
        // Two archives in one second must not overwrite each other.
        let mut archive_dir = archive_root.join(format!("session-{timestamp}"));
        let mut copy = 1;
        while let Err(e) = std::fs::create_dir(&archive_dir) {
            if e.kind() != std::io::ErrorKind::AlreadyExists {
                return Err(e.into());
            }
            copy += 1;
            archive_dir = archive_root.join(format!("session-{timestamp}-{copy}"));
        }

        // Copy DB files to archive
        let db_name = db_path
            .file_name()
            .unwrap_or_else(|| std::ffi::OsStr::new("hcom.db"));
        std::fs::copy(db_path, archive_dir.join(db_name))?;
        if db_wal.exists() {
            let wal_name = format!("{}-wal", db_name.to_string_lossy());
            let _ = std::fs::copy(&db_wal, archive_dir.join(wal_name));
        }
        if db_shm.exists() {
            let shm_name = format!("{}-shm", db_name.to_string_lossy());
            let _ = std::fs::copy(&db_shm, archive_dir.join(shm_name));
        }

        // Delete original
        std::fs::remove_file(db_path)?;
        let _ = std::fs::remove_file(&db_wal);
        let _ = std::fs::remove_file(&db_shm);

        Ok(Some(archive_dir.to_string_lossy().to_string()))
    }

    /// Snapshot running instances to pidtrack before DB archive.
    ///
    /// Tracks live instances (with their PIDs) in ~/.hcom/.tmp/launched_pids.json
    /// so orphan recovery can re-register them into the fresh DB after schema bump.
    fn snapshot_running_to_pidtrack(&self) {
        let running = match self.running_pid_entries() {
            Ok(running) => running,
            Err(e) => {
                crate::log::log_warn("db", "schema.snapshot_failed", &e.to_string());
                return;
            }
        };
        let hcom_dir = self
            .db_path
            .parent()
            .unwrap_or_else(|| std::path::Path::new("."));
        crate::pidtrack::track_running(hcom_dir, running);
    }

    fn running_pid_entries(&self) -> Result<Vec<(u32, crate::pidtrack::PidEntry)>> {
        let mut stmt = self.conn.prepare(
            "SELECT i.name, i.pid, i.tool, i.directory, i.session_id, p.process_id, \
                    n_pty.port AS notify_port, n_inj.port AS inject_port \
             FROM instances i \
             LEFT JOIN process_bindings p ON i.name = p.instance_name \
             LEFT JOIN notify_endpoints n_pty ON i.name = n_pty.instance AND n_pty.kind = 'pty' \
             LEFT JOIN notify_endpoints n_inj ON i.name = n_inj.instance AND n_inj.kind = 'inject' \
             WHERE i.pid IS NOT NULL",
        )?;
        let text = |row: &rusqlite::Row<'_>, i| -> rusqlite::Result<String> {
            Ok(row.get::<_, Option<String>>(i)?.unwrap_or_default())
        };
        let port = |row: &rusqlite::Row<'_>, i| -> rusqlite::Result<u16> {
            Ok(row.get::<_, Option<u16>>(i)?.unwrap_or(0))
        };
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, u32>(1)?,
                crate::pidtrack::PidEntry {
                    names: vec![row.get(0)?],
                    tool: row
                        .get::<_, Option<String>>(2)?
                        .unwrap_or_else(|| "claude".to_string()),
                    directory: text(row, 3)?,
                    session_id: text(row, 4)?,
                    process_id: text(row, 5)?,
                    notify_port: port(row, 6)?,
                    inject_port: port(row, 7)?,
                    launched_at: now_epoch_f64(),
                    ..Default::default()
                },
            ))
        })?;

        let mut running = Vec::new();
        for (pid, mut entry) in rows.flatten() {
            // Read apart from the rest: an old schema may lack the column.
            let context = self
                .conn
                .query_row(
                    "SELECT launch_context FROM instances WHERE name = ?1",
                    [&entry.names[0]],
                    |row| row.get::<_, Option<String>>(0),
                )
                .ok()
                .flatten()
                .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
                .unwrap_or_default();
            entry.pid_identity = context["pid_identity"].as_str().unwrap_or("").to_string();
            entry.pid_namespace = context["pid_namespace"].as_str().unwrap_or("").to_string();
            if entry.may_be_running(pid) {
                running.push((pid, entry));
            }
        }
        Ok(running)
    }

    /// Log _device reset event + set relay timestamp. Call after any DB archive/reset.
    pub fn log_reset_event(&self) -> Result<()> {
        // Derive hcom_dir from db_path (db is at hcom_dir/hcom.db)
        let hcom_dir = self
            .db_path
            .parent()
            .unwrap_or_else(|| std::path::Path::new("."));
        let device_id = std::fs::read_to_string(hcom_dir.join(".tmp").join("device_uuid"))
            .unwrap_or_else(|_| "unknown".to_string())
            .trim()
            .to_string();

        self.log_event(
            "life",
            "_device",
            &serde_json::json!({"action": "reset", "device": device_id}),
        )?;

        self.kv_set("relay_local_reset_ts", Some(&now_epoch_f64().to_string()))?;

        Ok(())
    }

    /// Remove all event subscriptions owned by an instance.
    ///
    /// Subscriptions are stored as kv entries with key 'events_sub:sub-{hash}'
    /// and a JSON value containing a "caller" field.
    pub fn cleanup_subscriptions(&self, name: &str) -> Result<u32> {
        // Delegates to db::subscriptions; events_sub: kv ownership lives there.
        subscriptions::cleanup_subscriptions(self, name)
    }

    /// Remove delivery-only thread memberships for an instance.
    ///
    /// This is used when a stopped name is being reused by a fresh instance:
    /// normal stop/resume should preserve memberships, but identity replacement
    /// must not inherit old thread state.
    pub fn cleanup_thread_memberships_for_name_reuse(&self, name: &str) -> Result<u32> {
        // Delegates to db::subscriptions; events_sub: kv ownership lives there.
        subscriptions::cleanup_thread_memberships_for_name_reuse(self, name)
    }

    /// Return active members of a thread in join order.
    pub fn get_thread_members(&self, thread: &str) -> Vec<String> {
        // Delegates to db::subscriptions; events_sub: kv ownership lives there.
        subscriptions::get_thread_members(self, thread)
    }

    /// Upsert memberships for recipients of a thread message.
    pub fn add_thread_memberships(
        &self,
        thread: &str,
        sender: Option<&str>,
        recipients: &[String],
    ) {
        // Delegates to db::subscriptions; events_sub: kv ownership lives there.
        subscriptions::add_thread_memberships(self, thread, sender, recipients);
    }

    /// Send a system notification message (simplified inline version).
    /// Parses @mentions, computes scope, inserts message event.
    pub fn send_system_message(&self, sender_name: &str, message: &str) -> Result<Vec<String>> {
        // Delegates to db::subscriptions; events_sub: kv ownership lives there.
        subscriptions::send_system_message(self, sender_name, message)
    }

    /// Like `send_system_message` but lets the caller specify `sender_kind`
    /// ("instance" | "external" | "system"). Used by subscription on-hit to
    /// preserve the sub caller's real identity on the event.
    pub fn send_message_as(
        &self,
        sender_name: &str,
        sender_kind: &str,
        message: &str,
    ) -> Result<Vec<String>> {
        // Delegates to db::subscriptions; events_sub: kv ownership lives there.
        subscriptions::send_message_as(self, sender_name, sender_kind, message)
    }
}

/// Generate ISO timestamp for current time.
pub(super) fn chrono_now_iso() -> String {
    crate::shared::time::now_iso()
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use rusqlite::{Connection, params};
    use std::path::PathBuf;

    /// Clean up test database
    pub(super) fn cleanup_test_db(path: PathBuf) {
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(PathBuf::from(format!("{}-wal", path.display())));
        let _ = std::fs::remove_file(PathBuf::from(format!("{}-shm", path.display())));
    }

    #[cfg(unix)]
    fn mode(path: &std::path::Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[cfg(unix)]
    #[test]
    fn open_raw_creates_private_database_files() {
        let tmp = tempfile::TempDir::new().unwrap();
        let db_path = tmp.path().join("hcom.db");

        let db = HcomDb::open_raw(&db_path).unwrap();
        db.conn()
            .execute("CREATE TABLE permission_probe (id INTEGER)", [])
            .unwrap();
        db.conn()
            .execute("INSERT INTO permission_probe VALUES (1)", [])
            .unwrap();

        assert_eq!(mode(&db_path), 0o600);
        assert_eq!(mode(&crate::paths::sidecar_path(&db_path, "-wal")), 0o600);
        assert_eq!(mode(&crate::paths::sidecar_path(&db_path, "-shm")), 0o600);
    }

    #[cfg(unix)]
    #[test]
    fn open_raw_restricts_existing_database_files() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::TempDir::new().unwrap();
        let db_path = tmp.path().join("hcom.db");
        let first = HcomDb::open_raw(&db_path).unwrap();
        first
            .conn()
            .execute("CREATE TABLE permission_probe (id INTEGER)", [])
            .unwrap();
        first
            .conn()
            .execute("INSERT INTO permission_probe VALUES (1)", [])
            .unwrap();

        for path in [
            db_path.clone(),
            crate::paths::sidecar_path(&db_path, "-wal"),
            crate::paths::sidecar_path(&db_path, "-shm"),
        ] {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o644)).unwrap();
        }

        let _second = HcomDb::open_raw(&db_path).unwrap();

        assert_eq!(mode(&db_path), 0o600);
        assert_eq!(mode(&crate::paths::sidecar_path(&db_path, "-wal")), 0o600);
        assert_eq!(mode(&crate::paths::sidecar_path(&db_path, "-shm")), 0o600);
    }

    #[cfg(unix)]
    #[test]
    fn open_raw_restricts_sidecars_for_non_db_filename() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::TempDir::new().unwrap();
        let db_path = tmp.path().join("state.sqlite");

        let db = HcomDb::open_raw(&db_path).unwrap();
        db.conn()
            .execute("CREATE TABLE permission_probe (id INTEGER)", [])
            .unwrap();
        db.conn()
            .execute("INSERT INTO permission_probe VALUES (1)", [])
            .unwrap();

        let wal_path = tmp.path().join("state.sqlite-wal");
        let shm_path = tmp.path().join("state.sqlite-shm");
        std::fs::set_permissions(&wal_path, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::fs::set_permissions(&shm_path, std::fs::Permissions::from_mode(0o644)).unwrap();

        let _second = HcomDb::open_raw(&db_path).unwrap();

        assert_eq!(mode(&wal_path), 0o600);
        assert_eq!(mode(&shm_path), 0o600);
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn open_restricts_the_configured_hcom_directory_and_database() {
        use std::os::unix::fs::PermissionsExt;

        let (_tmp, hcom_dir, _home, _guard) = crate::hooks::test_helpers::isolated_test_env();
        std::fs::set_permissions(&hcom_dir, std::fs::Permissions::from_mode(0o755)).unwrap();

        let db = HcomDb::open().unwrap();

        assert_eq!(mode(&hcom_dir), 0o700);
        assert_eq!(mode(db.path()), 0o600);
    }

    #[cfg(unix)]
    #[test]
    fn reconnect_if_stale_resecures_replaced_database() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::TempDir::new().unwrap();
        let db_path = tmp.path().join("hcom.db");
        let mut db = HcomDb::open_raw(&db_path).unwrap();

        // Simulate another process replacing the DB with a broad-mode file
        // (new inode), as reset/schema-archive does.
        std::fs::remove_file(&db_path).unwrap();
        let _ = std::fs::remove_file(crate::paths::sidecar_path(&db_path, "-wal"));
        let _ = std::fs::remove_file(crate::paths::sidecar_path(&db_path, "-shm"));
        drop(HcomDb::open_raw(&db_path).unwrap());
        std::fs::set_permissions(&db_path, std::fs::Permissions::from_mode(0o644)).unwrap();

        assert!(db.reconnect_if_stale());
        assert_eq!(mode(&db_path), 0o600);
    }

    const PROD: ConnSettings = ConnSettings {
        busy_timeout_ms: 5000,
        relaxed_sync: false,
        no_sync: false,
    };

    fn pragma_i64(db: &HcomDb, name: &str) -> i64 {
        db.conn()
            .query_row(&format!("PRAGMA {name}"), [], |r| r.get(0))
            .unwrap()
    }

    #[test]
    fn sync_is_per_connection_full_by_default() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sync.db");
        let raw = Connection::open(&path).unwrap();
        let default_sync: i64 = raw
            .query_row("PRAGMA synchronous", [], |r| r.get(0))
            .unwrap();
        assert_eq!(default_sync, 2, "bundled default is FULL");

        let mut a = HcomDb::open_raw_with(&path, PROD).unwrap();
        let b = HcomDb::open_raw_with(&path, PROD).unwrap();
        assert_eq!(pragma_i64(&a, "synchronous"), 2);
        a.relax_commit_sync();
        assert_eq!(pragma_i64(&a, "synchronous"), 1);
        assert_eq!(pragma_i64(&b, "synchronous"), 2, "relax is per connection");
    }

    // Replaces the open database file, which Windows does not allow.
    #[cfg(unix)]
    #[test]
    fn settings_survive_reconnect() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hcom.db");
        let staged = dir.path().join("staged.db");
        let relaxed = ConnSettings {
            busy_timeout_ms: 7000,
            relaxed_sync: true,
            no_sync: false,
        };
        let mut kept = HcomDb::open_raw_with(&path, relaxed).unwrap();
        let mut plain = HcomDb::open_raw_with(&path, PROD).unwrap();

        // Replace the file (new inode) while both handles hold the old one.
        drop(HcomDb::open_raw_with(&staged, PROD).unwrap());
        std::fs::rename(&staged, &path).unwrap();
        let _ = std::fs::remove_file(crate::paths::sidecar_path(&path, "-wal"));
        let _ = std::fs::remove_file(crate::paths::sidecar_path(&path, "-shm"));

        assert!(kept.reconnect_if_stale());
        assert_eq!(pragma_i64(&kept, "synchronous"), 1);
        assert_eq!(pragma_i64(&kept, "busy_timeout"), 7000);

        // Negative control: a handle that was never relaxed stays FULL / 5000.
        assert!(plain.reconnect_if_stale());
        assert_eq!(pragma_i64(&plain, "synchronous"), 2);
        assert_eq!(pragma_i64(&plain, "busy_timeout"), 5000);

        // A timeout changed after open is kept as well.
        kept.set_busy_timeout(8000).unwrap();
        assert_eq!(pragma_i64(&kept, "busy_timeout"), 8000);
        drop(HcomDb::open_raw_with(&staged, PROD).unwrap());
        std::fs::rename(&staged, &path).unwrap();
        let _ = std::fs::remove_file(crate::paths::sidecar_path(&path, "-wal"));
        let _ = std::fs::remove_file(crate::paths::sidecar_path(&path, "-shm"));
        assert!(kept.reconnect_if_stale());
        assert_eq!(pragma_i64(&kept, "busy_timeout"), 8000);
        assert_eq!(pragma_i64(&kept, "synchronous"), 1);
    }

    #[test]
    #[should_panic(expected = "not a registered or temp-tree path")]
    fn test_open_raw_rejects_non_temp_path() {
        let db_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join(".hcom-unsafe-test")
            .join("hcom.db");
        let _ = HcomDb::open_raw(&db_path);
    }

    #[test]
    fn test_open_raw_allows_temp_path() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("allowed.db");

        let db = HcomDb::open_raw(&db_path).unwrap();

        assert_eq!(db.path(), db_path);
    }

    #[cfg(unix)]
    #[test]
    #[should_panic(expected = "not a registered or temp-tree path")]
    fn test_open_raw_rejects_temp_symlink_to_non_temp_path() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().unwrap();
        let link = temp.path().join("outside");
        symlink(env!("CARGO_MANIFEST_DIR"), &link).unwrap();
        let db_path = link.join(".hcom").join("hcom.db");

        let _ = HcomDb::open_raw(&db_path);
    }

    #[test]
    fn test_all_methods_return_ok_none_when_not_found() {
        let (db, db_path) = setup_full_test_db();

        // All these should return Ok(None) for non-existent data
        assert!(db.get_instance_status("nonexistent").unwrap().is_none());
        assert!(db.get_status("nonexistent").unwrap().is_none());
        assert!(db.get_process_binding("nonexistent").unwrap().is_none());
        assert!(db.get_transcript_path("nonexistent").unwrap().is_none());
        assert!(db.get_instance_snapshot("nonexistent").unwrap().is_none());

        cleanup_test_db(db_path);
    }

    /// Create a test DB with full init_db() schema
    pub(super) fn setup_full_test_db() -> (HcomDb, PathBuf) {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(0);

        let temp_dir = std::env::temp_dir();
        let test_id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let db_path = temp_dir.join(format!(
            "test_hcom_full_{}_{}.db",
            std::process::id(),
            test_id
        ));

        let db = HcomDb::open_at(&db_path).unwrap();
        (db, db_path)
    }

    #[test]
    fn schema_initialization_failure_rolls_back() {
        let dir = tempfile::tempdir().unwrap();
        let db = HcomDb::open_raw(&dir.path().join("broken.db")).unwrap();
        db.conn()
            .execute_batch("CREATE TABLE instances (name TEXT PRIMARY KEY);")
            .unwrap();
        assert!(db.init_db().is_err());
        let mut statement = db.conn().prepare(
            "SELECT name FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%' ORDER BY name",
        ).unwrap();
        let tables: Vec<String> = statement
            .query_map([], |row| row.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(tables, vec!["instances"]);
        let version: i32 = db
            .conn()
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(version, 0);
        db.conn().execute_batch("DROP TABLE instances;").unwrap();
        db.init_db().unwrap();
    }

    #[test]
    fn concurrent_schema_initializers_succeed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("concurrent.db");
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(4));
        // Open connections before spawning: a failed open must fail the test,
        // rather than leave other workers stuck at a barrier forever.
        let connections: Vec<_> = (0..4).map(|_| HcomDb::open_raw(&path).unwrap()).collect();
        let workers: Vec<_> = connections
            .into_iter()
            .map(|db| {
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    db.init_db().unwrap();
                    db.conn().execute(
                        "INSERT INTO events(timestamp,type,instance,data) VALUES ('now','test','probe','{}')",
                        [],
                    ).unwrap();
                })
            })
            .collect();
        for worker in workers {
            worker.join().unwrap();
        }
        let db = HcomDb::open_raw(&path).unwrap();
        let count: i64 = db
            .conn()
            .query_row("SELECT COUNT(*) FROM events", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 4);
    }

    #[test]
    fn test_init_db_creates_all_tables() {
        let (db, db_path) = setup_full_test_db();

        let tables: Vec<String> = db
            .conn
            .prepare("SELECT name FROM sqlite_master WHERE type='table' ORDER BY name")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .filter_map(|r| r.ok())
            .collect();

        assert!(tables.contains(&"events".to_string()));
        assert!(tables.contains(&"instances".to_string()));
        assert!(tables.contains(&"kv".to_string()));
        assert!(tables.contains(&"notify_endpoints".to_string()));
        assert!(tables.contains(&"process_bindings".to_string()));
        assert!(tables.contains(&"session_bindings".to_string()));

        cleanup_test_db(db_path);
    }

    #[test]
    fn test_init_db_sets_schema_version() {
        let (db, db_path) = setup_full_test_db();

        let version: i32 = db
            .conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);

        cleanup_test_db(db_path);
    }

    #[test]
    fn test_init_db_idempotent() {
        let (db, db_path) = setup_full_test_db();

        // Call init_db again - should be no-op
        db.init_db().unwrap();

        let version: i32 = db
            .conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);

        cleanup_test_db(db_path);
    }

    #[test]
    fn test_init_db_creates_events_v_view() {
        let (db, db_path) = setup_full_test_db();

        // Check view exists
        let count: i64 = db
            .conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='view' AND name='events_v'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 1);

        cleanup_test_db(db_path);
    }

    #[test]
    fn test_init_db_creates_fts5_table() {
        let (db, db_path) = setup_full_test_db();

        // FTS5 tables show up as 'table' in sqlite_master
        let count: i64 = db
            .conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE name='events_fts'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(count > 0, "events_fts should exist");

        cleanup_test_db(db_path);
    }

    #[test]
    fn test_init_db_fts_trigger_indexes_on_insert() {
        let (db, db_path) = setup_full_test_db();

        // Insert an event
        db.conn
            .execute(
                "INSERT INTO events (timestamp, type, instance, data) VALUES ('2026-01-01T00:00:00Z', 'message', 'luna', ?)",
                params![serde_json::json!({"from": "luna", "text": "hello world"}).to_string()],
            )
            .unwrap();

        // Search FTS
        let count: i64 = db
            .conn
            .query_row(
                "SELECT COUNT(*) FROM events_fts WHERE searchable MATCH 'hello'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 1);

        cleanup_test_db(db_path);
    }

    #[test]
    fn test_v19_migration_removes_orphans_and_tracks_deletes_in_place() {
        let (mut db, db_path) = setup_full_test_db();
        db.conn
            .execute_batch("DROP TRIGGER events_fts_delete; PRAGMA user_version = 18;")
            .unwrap();
        db.log_event(
            "message",
            "sender",
            &serde_json::json!({"text": "purgedword"}),
        )
        .unwrap();
        db.conn.execute("DELETE FROM events", []).unwrap();
        db.log_event(
            "message",
            "sender",
            &serde_json::json!({"text": "retainedword"}),
        )
        .unwrap();
        db.kv_set("migration_sentinel", Some("preserved")).unwrap();
        let inode = get_inode(&db_path);
        db.ensure_schema().unwrap();
        assert_eq!(get_inode(&db_path), inode);
        assert_eq!(
            db.kv_get("migration_sentinel").unwrap().as_deref(),
            Some("preserved")
        );
        let count = |word: &str| {
            db.conn
                .query_row(
                    "SELECT count(*) FROM events_fts WHERE events_fts MATCH ?",
                    [word],
                    |r| r.get::<_, i64>(0),
                )
                .unwrap()
        };
        assert_eq!(count("purgedword"), 0);
        assert_eq!(count("retainedword"), 1);
        db.conn.execute("DELETE FROM events", []).unwrap();
        assert_eq!(count("retainedword"), 0);
        cleanup_test_db(db_path);
    }

    #[test]
    fn test_check_schema_compat_fresh_db() {
        let (db, db_path) = setup_full_test_db();
        match db.check_schema_compat().unwrap() {
            SchemaCompat::Ok => {} // expected
            other => panic!(
                "Expected SchemaCompat::Ok, got {:?}",
                match other {
                    SchemaCompat::NeedsArchive(r, v) => format!("NeedsArchive({}, {:?})", r, v),
                    SchemaCompat::StaleProcess => "StaleProcess".to_string(),
                    SchemaCompat::Ok => unreachable!(),
                }
            ),
        }
        cleanup_test_db(db_path);
    }

    #[test]
    fn test_ensure_schema_fresh_db() {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(1000);

        let temp_dir = std::env::temp_dir();
        let test_id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let db_path = temp_dir.join(format!(
            "test_hcom_ensure_{}_{}.db",
            std::process::id(),
            test_id
        ));

        let mut db = HcomDb::open_raw(&db_path).unwrap();
        db.ensure_schema().unwrap();

        // Should have full schema
        let version: i32 = db
            .conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);

        cleanup_test_db(db_path);
    }

    #[test]
    fn test_ensure_schema_archives_old_version() {
        // Archiving writes an `archive` folder next to the database.
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("hcom.db");

        // Create a DB with old schema version
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE events (id INTEGER PRIMARY KEY, timestamp TEXT, type TEXT, instance TEXT, data TEXT);
                 CREATE TABLE instances (name TEXT PRIMARY KEY, created_at REAL NOT NULL);
                 CREATE TABLE kv (key TEXT PRIMARY KEY, value TEXT);
                 CREATE TABLE notify_endpoints (instance TEXT, kind TEXT, port INTEGER, updated_at REAL, PRIMARY KEY(instance, kind));
                 CREATE TABLE session_bindings (session_id TEXT PRIMARY KEY, instance_name TEXT NOT NULL, created_at REAL NOT NULL);
                 PRAGMA user_version = 5;",
            )
            .unwrap();
        }

        let mut db = HcomDb::open_raw(&db_path).unwrap();
        db.ensure_schema().unwrap();

        // Should have been archived and recreated at current version
        let version: i32 = db
            .conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);

        assert!(dir.path().join("archive").exists());
    }

    /// An ordinary database one version behind, with a row and an event in it.
    fn one_version_behind(db_path: &std::path::Path) {
        let db = HcomDb::open_at(db_path).unwrap();
        db.conn
            .execute(
                "INSERT INTO instances (name, created_at) VALUES ('luna', 1.0)",
                [],
            )
            .unwrap();
        db.conn
            .execute_batch(&format!("PRAGMA user_version = {}", SCHEMA_VERSION - 1))
            .unwrap();
    }

    fn assert_migrated_in_place(db: &HcomDb, dir: &std::path::Path) {
        let version: i32 = db
            .conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);
        assert!(db.get_instance_full("luna").unwrap().is_some());
        assert!(!dir.join("archive").exists());
    }

    #[test]
    fn a_locked_database_is_kept_and_migrated_later() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("hcom.db");
        one_version_behind(&db_path);
        let writer = Connection::open(&db_path).unwrap();
        writer.execute_batch("BEGIN IMMEDIATE").unwrap();

        let mut db = HcomDb::open_raw(&db_path).unwrap();
        db.set_busy_timeout(50).unwrap();
        let err = db.ensure_schema().unwrap_err();
        assert!(is_access_error(&err), "{err:#}");
        assert!(!dir.path().join("archive").exists());

        writer.execute_batch("COMMIT").unwrap();
        db.ensure_schema().unwrap();
        assert_migrated_in_place(&db, dir.path());
    }

    #[test]
    fn a_migration_another_process_finished_is_accepted() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("hcom.db");
        one_version_behind(&db_path);
        let late = HcomDb::open_raw(&db_path).unwrap();
        assert!(matches!(
            late.check_schema_compat().unwrap(),
            SchemaCompat::NeedsArchive(..)
        ));
        HcomDb::open_at(&db_path).unwrap();
        assert!(late.try_apply_migrations().unwrap());
        assert_migrated_in_place(&late, dir.path());
    }

    #[test]
    fn concurrent_upgrades_keep_the_database() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("hcom.db");
        one_version_behind(&db_path);
        std::thread::scope(|scope| {
            for _ in 0..6 {
                scope.spawn(|| HcomDb::open_at(&db_path).map(drop).unwrap());
            }
        });
        assert_migrated_in_place(&HcomDb::open_at(&db_path).unwrap(), dir.path());
    }

    #[test]
    fn a_database_already_replaced_is_not_archived_again() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("hcom.db");
        // Lost the race: this handle judged the old file, the path has a new one.
        let mut late = HcomDb::open_at(&db_path).unwrap();
        late.archive_and_recreate().unwrap();
        assert!(!dir.path().join("archive").exists());
    }

    #[test]
    fn only_access_errors_keep_an_unmigratable_database() {
        let sqlite = |code| {
            anyhow::Error::from(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(code),
                None,
            ))
            .context("outer")
        };
        for code in [
            rusqlite::ffi::SQLITE_BUSY,
            rusqlite::ffi::SQLITE_FULL,
            rusqlite::ffi::SQLITE_READONLY,
        ] {
            assert!(is_access_error(&sqlite(code)), "{code}");
        }
        assert!(!is_access_error(&sqlite(rusqlite::ffi::SQLITE_ERROR)));
        assert!(!is_access_error(&anyhow::anyhow!("other")));
    }

    #[test]
    fn archives_in_the_same_second_do_not_overwrite_each_other() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("hcom.db");
        let mut paths = std::collections::HashSet::new();
        for i in 0..3 {
            std::fs::write(&db_path, format!("db {i}")).unwrap();
            let path = HcomDb::archive_db_at(&db_path).unwrap().unwrap();
            let kept = std::fs::read_to_string(std::path::Path::new(&path).join("hcom.db"));
            assert_eq!(kept.unwrap(), format!("db {i}"));
            paths.insert(path);
        }
        assert_eq!(paths.len(), 3);
    }

    #[cfg(unix)]
    #[test]
    fn snapshot_keeps_what_the_pidfile_already_knew() {
        let dir = tempfile::tempdir().unwrap();
        let db = HcomDb::open_at(&dir.path().join("hcom.db")).unwrap();
        let pid = std::process::id();
        crate::pidtrack::record_pid(&crate::pidtrack::PidRecord {
            pane_id: "pane-1",
            tag: "red",
            ..crate::pidtrack::PidRecord::new(dir.path(), pid, "claude", "old", "/old")
        });
        for (name, pid, context) in [
            ("luna", pid, "{}"),
            // Its PID passed to another process: not running.
            (
                "gone",
                std::os::unix::process::parent_id(),
                r#"{"pid_identity":"other"}"#,
            ),
        ] {
            db.conn
                .execute(
                    "INSERT INTO instances (name, created_at, pid, directory, launch_context)
                     VALUES (?1, 1.0, ?2, '/new', ?3)",
                    rusqlite::params![name, pid, context],
                )
                .unwrap();
        }
        db.snapshot_running_to_pidtrack();

        let tracked = crate::pidtrack::get_orphan_processes(dir.path(), None);
        assert_eq!(tracked.len(), 1);
        assert_eq!(tracked[0].names, vec!["old", "luna"]);
        assert_eq!(tracked[0].directory, "/new");
        assert_eq!(tracked[0].pane_id, "pane-1");
        assert_eq!(tracked[0].tag, "red");
    }

    #[test]
    fn test_ensure_schema_migrates_v16_to_v18_in_place_without_status_time() {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(2500);

        let temp_dir = std::env::temp_dir();
        let test_id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let db_path = temp_dir.join(format!(
            "test_hcom_migrate_{}_{}.db",
            std::process::id(),
            test_id
        ));

        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE events (id INTEGER PRIMARY KEY, timestamp TEXT, type TEXT, instance TEXT, data TEXT);
                 CREATE TABLE instances (
                     name TEXT PRIMARY KEY,
                     tool TEXT DEFAULT 'claude',
                     created_at REAL NOT NULL,
                     launch_context TEXT DEFAULT ''
                 );
                 CREATE TABLE kv (key TEXT PRIMARY KEY, value TEXT);
                 CREATE TABLE notify_endpoints (instance TEXT, kind TEXT, port INTEGER, updated_at REAL, PRIMARY KEY(instance, kind));
                 CREATE TABLE session_bindings (session_id TEXT PRIMARY KEY, instance_name TEXT NOT NULL, created_at REAL NOT NULL);
                 CREATE VIRTUAL TABLE events_fts USING fts5(searchable);
                 PRAGMA user_version = 16;",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO instances (name, tool, created_at, launch_context) VALUES (?1, ?2, ?3, ?4)",
                rusqlite::params![
                    "luna",
                    "claude",
                    1.0f64,
                    r#"{"terminal_preset":"ghostty-tab"}"#
                ],
            )
            .unwrap();
        }

        let mut db = HcomDb::open_raw(&db_path).unwrap();
        db.ensure_schema().unwrap();

        let version: i32 = db
            .conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);

        let preset: String = db
            .conn
            .query_row(
                "SELECT terminal_preset_effective FROM instances WHERE name = ?",
                params!["luna"],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(preset, "ghostty-tab");
        let launch_context: String = db
            .conn
            .query_row(
                "SELECT launch_context FROM instances WHERE name = ?",
                params!["luna"],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(launch_context, r#"{"terminal_preset":"ghostty-tab"}"#);
        let last_seen: i64 = db
            .conn
            .query_row(
                "SELECT last_seen FROM instances WHERE name = ?",
                params!["luna"],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(last_seen, 0);

        cleanup_test_db(db_path);
    }

    #[test]
    fn test_ensure_schema_migrates_v17_to_v18_using_status_time() {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(2750);

        let temp_dir = std::env::temp_dir();
        let test_id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let db_path = temp_dir.join(format!(
            "test_hcom_migrate_status_time_{}_{}.db",
            std::process::id(),
            test_id
        ));

        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE events (id INTEGER PRIMARY KEY, timestamp TEXT, type TEXT, instance TEXT, data TEXT);
                 CREATE TABLE instances (
                     name TEXT PRIMARY KEY,
                     tool TEXT DEFAULT 'claude',
                     status_time INTEGER DEFAULT 0,
                     created_at REAL NOT NULL,
                     launch_context TEXT DEFAULT '',
                     terminal_preset_requested TEXT DEFAULT '',
                     terminal_preset_effective TEXT DEFAULT ''
                 );
                 CREATE TABLE kv (key TEXT PRIMARY KEY, value TEXT);
                 CREATE TABLE notify_endpoints (instance TEXT, kind TEXT, port INTEGER, updated_at REAL, PRIMARY KEY(instance, kind));
                 CREATE TABLE session_bindings (session_id TEXT PRIMARY KEY, instance_name TEXT NOT NULL, created_at REAL NOT NULL);
                 CREATE VIRTUAL TABLE events_fts USING fts5(searchable);
                 PRAGMA user_version = 17;",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO instances (name, tool, status_time, created_at) VALUES (?1, ?2, ?3, ?4)",
                rusqlite::params!["luna", "claude", 123i64, 1.0f64],
            )
            .unwrap();
        }

        let mut db = HcomDb::open_raw(&db_path).unwrap();
        db.ensure_schema().unwrap();

        let last_seen: i64 = db
            .conn
            .query_row(
                "SELECT last_seen FROM instances WHERE name = ?",
                params!["luna"],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(last_seen, 123);

        cleanup_test_db(db_path);
    }

    #[test]
    fn test_ensure_schema_column_guard() {
        // Archiving writes an `archive` folder next to the database.
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("hcom.db");

        // Create a DB at current version but missing 'tool' column
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(&format!(
                "CREATE TABLE events (id INTEGER PRIMARY KEY, timestamp TEXT, type TEXT, instance TEXT, data TEXT);
                 CREATE TABLE instances (name TEXT PRIMARY KEY, created_at REAL NOT NULL);
                 CREATE TABLE kv (key TEXT PRIMARY KEY, value TEXT);
                 CREATE TABLE notify_endpoints (instance TEXT, kind TEXT, port INTEGER, updated_at REAL, PRIMARY KEY(instance, kind));
                 CREATE TABLE session_bindings (session_id TEXT PRIMARY KEY, instance_name TEXT NOT NULL, created_at REAL NOT NULL);
                 CREATE TABLE claude_actor_capabilities (
                     token TEXT PRIMARY KEY,
                     session_id TEXT NOT NULL,
                     tool_use_id TEXT NOT NULL,
                     agent_id TEXT NOT NULL DEFAULT '',
                     instance_name TEXT NOT NULL,
                     created_at INTEGER NOT NULL,
                     expires_at INTEGER NOT NULL,
                     last_seen INTEGER NOT NULL,
                     UNIQUE(session_id, tool_use_id, agent_id)
                 );
                 PRAGMA user_version = {};",
                SCHEMA_VERSION
            ))
            .unwrap();
        }

        let mut db = HcomDb::open_raw(&db_path).unwrap();

        // check_schema_compat should detect missing column
        match db.check_schema_compat().unwrap() {
            SchemaCompat::NeedsArchive(reason, _) => {
                assert!(reason.contains("instances.tool"), "reason: {}", reason);
            }
            _ => panic!("Expected NeedsArchive for missing tool column"),
        }

        // ensure_schema should fix it
        db.ensure_schema().unwrap();

        let version: i32 = db
            .conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);
    }

    /// Regression test for issue #16: init_db() stamped user_version=17 without
    /// actually adding the terminal_preset_* columns. ensure_schema must repair
    /// this via migration instead of archiving (which would lose data).
    #[test]
    fn test_ensure_schema_repairs_stamped_but_not_migrated_db() {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(4000);

        let temp_dir = std::env::temp_dir();
        let test_id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let db_path = temp_dir.join(format!(
            "test_hcom_repair_{}_{}.db",
            std::process::id(),
            test_id
        ));

        // Simulate the bug: create a v16-style DB but stamp it as v17
        // (this is what init_db() did — CREATE IF NOT EXISTS is a no-op on
        // existing tables, then it unconditionally set user_version = 17)
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE events (id INTEGER PRIMARY KEY AUTOINCREMENT, timestamp TEXT NOT NULL, type TEXT NOT NULL, instance TEXT NOT NULL, data TEXT NOT NULL);
                 CREATE TABLE instances (
                     name TEXT PRIMARY KEY,
                     session_id TEXT UNIQUE,
                     parent_session_id TEXT,
                     parent_name TEXT,
                     tag TEXT,
                     last_event_id INTEGER DEFAULT 0,
                     status TEXT DEFAULT 'active',
                     status_time INTEGER DEFAULT 0,
                     status_context TEXT DEFAULT '',
                     status_detail TEXT DEFAULT '',
                     last_stop INTEGER DEFAULT 0,
                     directory TEXT,
                     created_at REAL NOT NULL,
                     transcript_path TEXT DEFAULT '',
                     tcp_mode INTEGER DEFAULT 0,
                     wait_timeout INTEGER DEFAULT 86400,
                     background INTEGER DEFAULT 0,
                     background_log_file TEXT DEFAULT '',
                     name_announced INTEGER DEFAULT 0,
                     agent_id TEXT UNIQUE,
                     running_tasks TEXT DEFAULT '',
                     origin_device_id TEXT DEFAULT '',
                     hints TEXT DEFAULT '',
                     subagent_timeout INTEGER,
                     tool TEXT DEFAULT 'claude',
                     launch_args TEXT DEFAULT '',
                     idle_since TEXT DEFAULT '',
                     pid INTEGER DEFAULT NULL,
                     launch_context TEXT DEFAULT ''
                 );
                 CREATE TABLE kv (key TEXT PRIMARY KEY, value TEXT);
                 CREATE TABLE notify_endpoints (instance TEXT NOT NULL, kind TEXT NOT NULL, port INTEGER NOT NULL, updated_at REAL NOT NULL, PRIMARY KEY(instance, kind));
                 CREATE TABLE session_bindings (session_id TEXT PRIMARY KEY, instance_name TEXT NOT NULL, created_at REAL NOT NULL);
                 CREATE TABLE process_bindings (process_id TEXT PRIMARY KEY, session_id TEXT, instance_name TEXT, updated_at REAL NOT NULL);
                 CREATE VIRTUAL TABLE events_fts USING fts5(searchable);
                 PRAGMA user_version = 17;",
            )
            .unwrap();
            // Insert test data that should survive the repair
            conn.execute(
                "INSERT INTO instances (name, tool, created_at) VALUES ('luna', 'claude', 1.0)",
                [],
            )
            .unwrap();
        }

        // Verify columns are missing before repair
        {
            let conn = Connection::open(&db_path).unwrap();
            let cols: Vec<String> = conn
                .prepare("PRAGMA table_info(instances)")
                .unwrap()
                .query_map([], |row| row.get::<_, String>(1))
                .unwrap()
                .filter_map(|r| r.ok())
                .collect();
            assert!(
                !cols.contains(&"terminal_preset_requested".to_string()),
                "column should be missing before repair"
            );
        }

        let mut db = HcomDb::open_raw(&db_path).unwrap();
        db.ensure_schema().unwrap();

        // Should be at current version
        let version: i32 = db
            .conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);

        // Columns should now exist
        let cols: Vec<String> = db
            .conn
            .prepare("PRAGMA table_info(instances)")
            .unwrap()
            .query_map([], |row| row.get::<_, String>(1))
            .unwrap()
            .filter_map(|r| r.ok())
            .collect();
        assert!(
            cols.contains(&"terminal_preset_requested".to_string()),
            "terminal_preset_requested column should exist after repair"
        );
        assert!(
            cols.contains(&"terminal_preset_effective".to_string()),
            "terminal_preset_effective column should exist after repair"
        );

        // Test data should have survived (not archived)
        let name: String = db
            .conn
            .query_row(
                "SELECT name FROM instances WHERE name = 'luna'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(name, "luna");

        cleanup_test_db(db_path);
    }
}
