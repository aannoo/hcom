//! The processes hcom launched, so that one whose agent row is gone (stopped, or
//! cleared by a reset) can still be found, killed or recovered.
//!
//! They live in the `processes` table, which a plain `hcom reset` leaves alone.
//! Only the OS knows which of them still run, so every reader loads them all.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use anyhow::{Context, Result};
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::db::HcomDb;
use crate::instance_lifecycle as lifecycle;
use crate::terminal::TerminalInfo;

/// Where versions before the `processes` table kept the same entries. Agents
/// they launched still write it when they stop.
const LEGACY_FILE: &str = ".tmp/launched_pids.json";

/// A process hcom launched. Empty fields are unknown, and not stored.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TrackedProcess {
    #[serde(skip)]
    pub pid: u32,
    pub tool: String,
    /// The names it ran as, latest last.
    pub names: Vec<String>,
    pub launched_at: f64,
    pub directory: String,
    /// The terminal pane it runs in, for closing it, and its `HCOM_PROCESS_ID`.
    #[serde(flatten)]
    pub terminal: TerminalInfo,
    pub session_id: String,
    pub notify_port: u16,
    pub inject_port: u16,
    pub tag: String,
    /// [`crate::sys::process::identity`] of the process, so a PID that has since
    /// passed to an unrelated process is recognised. Empty in entries written
    /// by older versions or where the platform can't tell.
    pub pid_identity: String,
    /// PID namespace the PID was recorded in, when known.
    pub pid_namespace: String,
}

impl TrackedProcess {
    /// Take the identity from the process that has this PID now.
    pub fn observed(mut self) -> Self {
        if let Some(identity) = crate::sys::process::identity(self.pid) {
            self.pid_identity = identity;
            self.pid_namespace = crate::sys::process::own_pid_namespace().unwrap_or_default();
        }
        self
    }

    /// Recorded in a PID namespace other than ours, or in one we can't tell
    /// apart from ours: the number means nothing here, neither its liveness
    /// nor as something to signal. See `InstanceRow::pid_in_foreign_namespace`.
    fn in_foreign_namespace(&self) -> bool {
        !self.pid_namespace.is_empty()
            && crate::sys::process::own_pid_namespace().as_ref() != Some(&self.pid_namespace)
    }

    /// False once the process is known to be gone. A PID from another namespace
    /// can't be judged from here.
    pub fn may_be_running(&self) -> bool {
        self.in_foreign_namespace() || (is_alive(self.pid) && !self.pid_reused())
    }

    /// Whether the PID passed to another process since this entry was recorded.
    /// Listing and signalling are separate moments: check right before the
    /// signal.
    pub fn pid_reused(&self) -> bool {
        let identity = Some(self.pid_identity.as_str()).filter(|id| !id.is_empty());
        crate::sys::process::is_reused(self.pid, identity)
    }

    /// Whether `other`, recorded under the same number and running now, is not
    /// the process this entry is about.
    fn is_other_process(&self, other: &TrackedProcess) -> bool {
        if differ(&self.pid_identity, &other.pid_identity) {
            return true;
        }
        // Without an identity to compare with, ask the process itself. That
        // says nothing about a number from another namespace.
        other.pid_identity.is_empty() && !self.in_foreign_namespace() && self.pid_reused()
    }

    fn known_fields(&self) -> Map<String, Value> {
        let mut fields = match json!(self) {
            Value::Object(fields) => fields,
            _ => Map::new(),
        };
        fields.retain(|_, value| match value {
            Value::String(text) => !text.is_empty(),
            Value::Number(number) => number.as_f64() != Some(0.0),
            _ => true,
        });
        fields
    }

    /// This entry, updated with everything `newer` knows about the process.
    fn updated_with(&self, newer: &TrackedProcess) -> Result<TrackedProcess> {
        let mut fields = self.known_fields();
        fields.extend(newer.known_fields());
        // Recovery reuses the last name.
        let mut names = self.names.clone();
        names.retain(|name| !newer.names.contains(name));
        names.extend(newer.names.iter().cloned());
        fields.insert("names".into(), json!(names));
        if self.launched_at != 0.0 {
            fields.insert("launched_at".into(), json!(self.launched_at));
        }
        Ok(TrackedProcess {
            pid: self.pid,
            ..serde_json::from_value(Value::Object(fields))?
        })
    }
}

/// Both known, and not the same.
fn differ(a: &str, b: &str) -> bool {
    !a.is_empty() && !b.is_empty() && a != b
}

/// Check if a process is alive. See [`crate::sys::process::is_alive`].
pub fn is_alive(pid: u32) -> bool {
    crate::sys::process::is_alive(pid)
}

/// Every tracked process, running or not.
pub fn load(conn: &Connection) -> Result<Vec<TrackedProcess>> {
    let mut stmt = conn.prepare("SELECT pid, data FROM processes ORDER BY pid")?;
    let rows = stmt.query_map([], |row| {
        Ok((row.get::<_, u32>(0)?, row.get::<_, String>(1)?))
    })?;
    let mut processes = Vec::new();
    for row in rows {
        let (pid, data) = row?;
        match serde_json::from_str::<TrackedProcess>(&data) {
            Ok(process) => processes.push(TrackedProcess { pid, ..process }),
            Err(e) => crate::log::log_warn("pidtrack", "entry.damaged", &format!("{pid}: {e}")),
        }
    }
    Ok(processes)
}

/// Remember a process. What is already known about it and `process` doesn't
/// say, such as its terminal pane, is kept.
pub fn track(db: &HcomDb, process: &TrackedProcess) -> Result<()> {
    db.with_write_scope(|| {
        // The same number in two known namespaces is two processes.
        let known = load(db.conn())?.into_iter().find(|known| {
            known.pid == process.pid && !differ(&known.pid_namespace, &process.pid_namespace)
        });
        let mut entry = process.clone();
        if let Some(known) = known {
            forget(db, &known)?;
            if !known.is_other_process(process) {
                entry = known.updated_with(process)?;
            }
        }
        db.conn().execute(
            "INSERT OR REPLACE INTO processes (pid, pid_namespace, data) VALUES (?1, ?2, ?3)",
            params![
                entry.pid,
                entry.pid_namespace,
                Value::Object(entry.known_fields()).to_string()
            ],
        )?;
        Ok(())
    })
}

/// [`track`], for callers that carry on without it.
pub fn track_or_log(db: &HcomDb, process: &TrackedProcess) {
    if let Err(e) = track(db, process) {
        crate::log::log_warn(
            "pidtrack",
            "track_failed",
            &format!("pid={}: {e:#}", process.pid),
        );
    }
}

/// Stop tracking a process (it was killed, or a live row owns it again).
pub fn forget(db: &HcomDb, process: &TrackedProcess) -> Result<()> {
    db.conn().execute(
        "DELETE FROM processes WHERE pid = ?1 AND pid_namespace = ?2",
        params![process.pid, process.pid_namespace],
    )?;
    Ok(())
}

/// What rows of this device with a process say is theirs.
struct Active {
    pids: HashSet<u32>,
    /// Of their launches. A headless launch is tracked under its runner's PID,
    /// but the row moves on to the PID of the agent that runner started.
    process_ids: HashSet<String>,
}

impl Active {
    fn includes(&self, process: &TrackedProcess) -> bool {
        self.pids.contains(&process.pid) || self.process_ids.contains(&process.terminal.process_id)
    }
}

fn active(conn: &Connection) -> Result<Active> {
    let own_namespace = crate::sys::process::own_pid_namespace();
    let mut stmt = conn.prepare(
        "SELECT pid, CASE WHEN json_valid(launch_context)
                     THEN json_extract(launch_context, '$.pid_namespace') END
         FROM instances
         WHERE pid IS NOT NULL AND COALESCE(origin_device_id, '') = ''",
    )?;
    let mut rows = stmt.query([])?;
    let mut pids = HashSet::new();
    while let Some(row) = rows.next()? {
        // A PID from another namespace is some other process than ours.
        let namespace: Option<String> = row.get(1)?;
        if namespace.is_none() || namespace == own_namespace {
            pids.insert(row.get(0)?);
        }
    }
    let mut stmt = conn.prepare(
        "SELECT process_id FROM process_bindings
         WHERE instance_name IN (SELECT name FROM instances WHERE pid IS NOT NULL)",
    )?;
    let process_ids = stmt
        .query_map([], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(Active { pids, process_ids })
}

/// Running processes that belong to no live row with a process.
///
/// Forgets those that are gone or whose PID passed to another process. Kept but
/// not returned: entries from another PID namespace, for a caller that can
/// judge them, and those of a live row, which may be about to be stopped.
pub fn orphans(db: &HcomDb) -> Vec<TrackedProcess> {
    let list = || {
        if load(db.conn())?.is_empty() {
            return Ok(Vec::new());
        }
        db.with_write_scope(|| {
            let active = active(db.conn())?;
            let mut orphans = Vec::new();
            for process in load(db.conn())? {
                if process.in_foreign_namespace() {
                    continue;
                }
                if !process.may_be_running() {
                    forget(db, &process)?;
                } else if !active.includes(&process) {
                    orphans.push(process);
                }
            }
            Ok(orphans)
        })
    };
    list().unwrap_or_else(|e: anyhow::Error| {
        crate::log::log_warn("pidtrack", "orphans.unreadable", &format!("{e:#}"));
        Vec::new()
    })
}

/// [`orphans`] that no live row owns either, for display: writes nothing.
pub fn unowned_orphans(conn: &Connection) -> Result<Vec<TrackedProcess>> {
    let active = active(conn)?;
    let mut processes = load(conn)?;
    processes.retain(|process| {
        !process.in_foreign_namespace()
            && !active.includes(process)
            && process.may_be_running()
            && owning_instance(conn, &process.terminal.process_id, &process.session_id).is_none()
    });
    Ok(processes)
}

/// Take over what an older version left in, or since wrote to, its own file.
pub fn import_legacy_file(db: &HcomDb) {
    let hcom_dir = db.path().parent().unwrap_or_else(|| Path::new("."));
    let path = hcom_dir.join(LEGACY_FILE);
    let taken = path.with_extension("json.importing");
    if !path.exists() && !taken.exists() {
        return;
    }
    let import = || -> Result<()> {
        // One importer at a time.
        let lock = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(path.with_extension("json.lock"))?;
        crate::sys::fs::lock_exclusive(&lock)?;
        // Left by an import that didn't finish.
        if taken.exists() {
            import_file(db, &taken)?;
        }
        // Released versions replace the file without a lock. Moved aside first,
        // it can't be replaced between reading and deleting it.
        match std::fs::rename(&path, &taken) {
            Ok(()) => import_file(db, &taken),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e.into()),
        }
    };
    if let Err(e) = import() {
        crate::log::log_warn("pidtrack", "legacy_import_failed", &format!("{e:#}"));
    }
}

/// Track what `taken` lists and delete it. A damaged one is moved aside.
fn import_file(db: &HcomDb, taken: &Path) -> Result<()> {
    let content = std::fs::read(taken)?;
    let entries: HashMap<u32, TrackedProcess> = match serde_json::from_slice(&content) {
        Ok(entries) => entries,
        Err(e) => {
            std::fs::rename(taken, taken.with_extension("corrupt"))?;
            return Err(e).context("damaged, moved aside");
        }
    };
    db.with_write_scope(|| {
        for (pid, process) in entries {
            track(db, &TrackedProcess { pid, ..process })?;
        }
        Ok(())
    })?;
    Ok(std::fs::remove_file(taken)?)
}

/// Name of the live row that already owns this PTY, if any.
///
/// A stopped PTY can rejoin through a hook or `hcom start` without going
/// through orphan recovery. That leaves a live row with no `pid` while the
/// process is still tracked, so it looks orphaned; recovering it again would
/// split one agent across two identities.
///
/// Only a row without a pid of its own can own the entry: through the PTY's
/// process binding, or through its session when no other PTY is bound to it.
pub fn owning_instance(
    conn: &rusqlite::Connection,
    process_id: &str,
    session_id: &str,
) -> Option<String> {
    use rusqlite::OptionalExtension;

    if !process_id.is_empty() {
        let bound = conn
            .query_row(
                "SELECT i.name FROM process_bindings pb JOIN instances i ON i.name = pb.instance_name
                 WHERE pb.process_id = ?1 AND i.pid IS NULL",
                [process_id],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .ok()
            .flatten();
        if bound.is_some() {
            return bound;
        }
    }

    if session_id.is_empty() {
        return None;
    }
    conn.query_row(
        "SELECT i.name FROM instances i WHERE i.session_id = ?1 AND i.pid IS NULL
         AND NOT EXISTS (SELECT 1 FROM process_bindings pb
                         WHERE pb.instance_name = i.name AND pb.process_id != ?2)",
        rusqlite::params![session_id, process_id],
        |row| row.get::<_, String>(0),
    )
    .optional()
    .ok()
    .flatten()
}

/// Alive orphans nothing owns, after handing owned entries back to their rows.
///
/// Returns the remaining orphans and each adopted entry with the row it went to.
pub fn claim_orphans(db: &HcomDb) -> (Vec<TrackedProcess>, Vec<(TrackedProcess, String)>) {
    let mut unowned = Vec::new();
    let mut adopted = Vec::new();
    for orphan in orphans(db) {
        let owner = owning_instance(db.conn(), &orphan.terminal.process_id, &orphan.session_id);
        let Some(name) = owner else {
            unowned.push(orphan);
            continue;
        };
        let adoption = db.with_write_scope(|| {
            adopt_orphan(db, &orphan, &name)?;
            forget(db, &orphan)
        });
        if let Err(e) = adoption {
            crate::log::log_warn(
                "pidtrack",
                "orphan.adopt_failed",
                &format!("pid={} instance={name}: {e:#}", orphan.pid),
            );
            unowned.push(orphan);
            continue;
        }
        crate::log::log_info(
            "pidtrack",
            "orphan.adopted",
            &format!("pid={} instance={name}", orphan.pid),
        );
        adopted.push((orphan, name));
    }
    (unowned, adopted)
}

/// Give a PTY back to the live row that owns it.
///
/// Restores what `stop` took from the row (pid, terminal, notify endpoints) so
/// kill, pane close and wake reach the process again. Status and session
/// bindings are left alone: the row is already live.
fn adopt_orphan(db: &HcomDb, orphan: &TrackedProcess, instance_name: &str) -> Result<()> {
    let process_id = &orphan.terminal.process_id;
    if !process_id.is_empty()
        && db.get_process_binding(process_id)?.as_deref() != Some(instance_name)
    {
        db.set_process_binding(process_id, &orphan.session_id, instance_name)
            .context("failed to set process binding")?;
    }
    attach_runtime_state(db, orphan, instance_name)
}

/// Point a row at a tracked PTY: notify endpoints, terminal context and pid.
fn attach_runtime_state(db: &HcomDb, orphan: &TrackedProcess, instance_name: &str) -> Result<()> {
    if orphan.notify_port != 0 {
        db.register_notify_port(instance_name, orphan.notify_port)
            .context("failed to register notify port")?;
    }
    if orphan.inject_port != 0 {
        // The agent's own proxy adds its token back on its next refresh.
        db.upsert_notify_endpoint(instance_name, "inject", orphan.inject_port)
            .context("failed to register inject port")?;
    }

    let terminal = &orphan.terminal;
    db.with_write_scope(|| {
        let mut updates = serde_json::Map::new();
        if !terminal.preset_name.is_empty() {
            updates.insert(
                "terminal_preset_effective".into(),
                serde_json::json!(terminal.preset_name),
            );
        }

        // Merge into whatever a hook already captured (tty, env, git branch).
        let existing = db
            .get_instance_full(instance_name)?
            .and_then(|row| row.launch_context)
            .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
            .and_then(|v| v.as_object().cloned());
        let mut launch_context = existing.clone().unwrap_or_default();
        for (key, value) in [
            ("process_id", &terminal.process_id),
            ("pane_id", &terminal.pane_id),
            ("terminal_id", &terminal.terminal_id),
            ("kitty_listen_on", &terminal.kitty_listen_on),
        ] {
            if !value.is_empty() {
                launch_context.insert(key.into(), serde_json::json!(value));
            }
        }
        for (key, value) in [
            ("ZELLIJ_SESSION_NAME", &terminal.zellij_session_name),
            ("HERDR_SOCKET_PATH", &terminal.herdr_socket_path),
            ("WEZTERM_UNIX_SOCKET", &terminal.wezterm_unix_socket),
            ("TMUX", &terminal.tmux),
        ] {
            if value.is_empty() {
                continue;
            }
            let env = launch_context
                .entry("env")
                .or_insert_with(|| serde_json::json!({}));
            if !env.is_object() {
                *env = serde_json::json!({});
            }
            env[key] = serde_json::json!(value);
        }
        if Some(&launch_context) != existing.as_ref() && !launch_context.is_empty() {
            updates.insert(
                "launch_context".into(),
                serde_json::json!(
                    serde_json::to_string(&launch_context).unwrap_or_else(|_| "{}".to_string())
                ),
            );
        }
        db.update_instance_pid_with_fields(instance_name, orphan.pid, &updates)
    })
    .with_context(|| format!("failed to attach runtime state to '{instance_name}'"))
}

/// Where a recovered agent resumes reading: the cursor saved when it was
/// stopped, else the newest event. Never 0, which would deliver the whole
/// broadcast backlog. Event ids start over when the database had to be
/// replaced, so a saved cursor past the newest event is stale and would hide
/// new messages.
fn recovered_cursor(db: &HcomDb, orphan: &TrackedProcess, name: &str) -> i64 {
    // Another agent may have used the name since. Either id is enough: the
    // tracked session can be older than the one the agent stopped with.
    let is_ours = |snapshot: &serde_json::Value| {
        let pid = snapshot["pid"].as_i64();
        let session = snapshot["session_id"].as_str().unwrap_or("");
        (pid.is_none() && session.is_empty())
            || pid == Some(i64::from(orphan.pid))
            || (!session.is_empty() && session == orphan.session_id)
    };
    let newest = db.get_last_event_id();
    db.last_stop_snapshot(name, is_ours)
        .ok()
        .flatten()
        .and_then(|snapshot| snapshot["last_event_id"].as_i64())
        .filter(|saved| (0..=newest).contains(saved))
        .unwrap_or(newest)
}

/// Re-register an orphan as `instance_name`, and stop tracking it.
///
/// Creates the instance row and its bindings, sets PID and directory, and sets
/// the status to listening so the PTY delivery gate can inject messages. Logs
/// no event. On an error nothing changed, so recovery can be retried later.
pub fn recover_orphan(db: &HcomDb, orphan: &TrackedProcess, instance_name: &str) -> Result<()> {
    use crate::shared::constants::ST_LISTENING;

    let now = crate::shared::time::now_epoch_i64();
    let cursor = recovered_cursor(db, orphan, instance_name);

    db.with_write_scope(|| {
        db.conn()
            .execute(
                "INSERT OR IGNORE INTO instances (name, tool, status, status_context, created_at, last_event_id) VALUES (?1, ?2, 'inactive', 'new', ?3, ?4)",
                params![instance_name, orphan.tool, now, cursor],
            )
            .with_context(|| format!("failed to insert instance '{instance_name}'"))?;

        let mut updates = Map::new();
        if !orphan.directory.is_empty() {
            updates.insert("directory".into(), json!(orphan.directory));
        }
        let process_id = &orphan.terminal.process_id;
        if !process_id.is_empty() {
            db.set_process_binding(process_id, &orphan.session_id, instance_name)
                .context("failed to set process binding")?;
        }
        if !orphan.session_id.is_empty() {
            db.rebind_session(&orphan.session_id, instance_name)
                .context("failed to rebind session")?;
            // hcom recorded the session itself. A reset clears this mark, and
            // Claude's mod delivers nothing without it.
            if orphan.tool == "claude" {
                db.mark_claude_session_validated(&orphan.session_id, instance_name)
                    .context("failed to validate the Claude session")?;
            }
            updates.insert("session_id".into(), json!(orphan.session_id));
        }
        if !updates.is_empty() {
            db.update_instance_fields(instance_name, &updates)
                .context("failed to set directory and session")?;
        }
        attach_runtime_state(db, orphan, instance_name)?;
        forget(db, orphan)
    })?;

    // Set listening so PTY delivery gate allows message injection.
    lifecycle::set_status(
        db,
        instance_name,
        ST_LISTENING,
        "recovered",
        Default::default(),
    );

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_db() -> (tempfile::TempDir, HcomDb) {
        let dir = tempfile::tempdir().unwrap();
        let db = HcomDb::open_at(&dir.path().join("hcom.db")).unwrap();
        (dir, db)
    }

    fn process(pid: u32, name: &str) -> TrackedProcess {
        TrackedProcess {
            pid,
            tool: "claude".into(),
            names: vec![name.into()],
            ..Default::default()
        }
    }

    /// An entry for this test's own, live process.
    fn own_process(pid_identity: &str, pid_namespace: &str) -> TrackedProcess {
        TrackedProcess {
            pid_identity: pid_identity.into(),
            pid_namespace: pid_namespace.into(),
            ..process(std::process::id(), "luna")
        }
    }

    fn tracked(db: &HcomDb) -> Vec<TrackedProcess> {
        load(db.conn()).unwrap()
    }

    #[test]
    fn everything_known_is_stored_and_nothing_else() {
        let (_dir, db) = test_db();
        let full = TrackedProcess {
            launched_at: 1.5,
            directory: "/tmp".into(),
            terminal: TerminalInfo {
                preset_name: "kitty".into(),
                pane_id: "pane-1".into(),
                process_id: "proc-1".into(),
                kitty_listen_on: "/tmp/kitty.sock".into(),
                terminal_id: "term-1".into(),
                zellij_session_name: "wise-kangaroo".into(),
                herdr_socket_path: "/run/herdr/sessions/work/herdr.sock".into(),
                wezterm_unix_socket: "/run/wezterm".into(),
                tmux: "/tmp/tmux-1000/default,4242,0".into(),
            },
            session_id: "sess-1".into(),
            notify_port: 8080,
            inject_port: 8081,
            tag: "red".into(),
            pid_identity: "identity".into(),
            pid_namespace: "pid:[1]".into(),
            ..process(12345, "luna")
        };
        track(&db, &full).unwrap();
        assert_eq!(tracked(&db), vec![full.clone()]);

        // Knowing less later loses nothing.
        track(&db, &process(12345, "luna")).unwrap();
        assert_eq!(tracked(&db), vec![full]);

        track(&db, &process(777, "nova")).unwrap();
        let data: String = db
            .conn()
            .query_row("SELECT data FROM processes WHERE pid = 777", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(data, r#"{"names":["nova"],"tool":"claude"}"#);
    }

    #[test]
    fn tracking_again_updates_and_moves_the_name_last() {
        let (_dir, db) = test_db();
        // This PID isn't running, but nothing says it was reused either.
        for (name, session, launched_at) in
            [("luna", "s1", 1.0), ("nova", "s2", 2.0), ("luna", "", 3.0)]
        {
            let entry = TrackedProcess {
                session_id: session.into(),
                launched_at,
                ..process(12345, name)
            };
            track(&db, &entry).unwrap();
        }
        let entry = &tracked(&db)[0];
        assert_eq!(entry.names, vec!["nova", "luna"]);
        assert_eq!(entry.session_id, "s2");
        assert_eq!(entry.launched_at, 1.0);
    }

    #[test]
    fn a_dead_or_reused_pid_is_forgotten_not_listed() {
        let (_dir, db) = test_db();
        track(&db, &own_process("some-other-process", "")).unwrap();
        track(&db, &process(99_999_999, "dead")).unwrap();
        assert!(unowned_orphans(db.conn()).unwrap().is_empty());
        assert_eq!(tracked(&db).len(), 2, "displaying forgets nothing");
        assert!(orphans(&db).is_empty());
        assert!(tracked(&db).is_empty());
    }

    #[test]
    fn a_matching_or_unknown_identity_is_listed() {
        let own = own_process("", "").observed();
        assert!(!own.pid_identity.is_empty());
        for entry in [own, own_process("", "")] {
            let (_dir, db) = test_db();
            track(&db, &entry).unwrap();
            assert_eq!(unowned_orphans(db.conn()).unwrap().len(), 1);
            let orphans = orphans(&db);
            assert_eq!(orphans, vec![entry]);
            assert!(!orphans[0].pid_reused());
        }
    }

    #[test]
    fn a_process_with_a_live_row_is_no_orphan() {
        // (device and PID namespace of the row, whether it leaves ours an orphan)
        for (origin, context, listed) in [
            ("", "", false),
            ("other-device", "", true),
            ("", r#"{"pid_namespace":"pid:[1]"}"#, true),
        ] {
            let (_dir, db) = test_db();
            db.conn()
                .execute(
                    "INSERT INTO instances
                         (name, pid, origin_device_id, launch_context, created_at)
                     VALUES ('luna', ?1, ?2, ?3, 1)",
                    params![std::process::id(), origin, context],
                )
                .unwrap();
            track(&db, &own_process("", "")).unwrap();
            assert_eq!(!unowned_orphans(db.conn()).unwrap().is_empty(), listed);
            assert_eq!(!orphans(&db).is_empty(), listed);
            // Kept either way: a stop tracks the process before its row goes.
            assert_eq!(tracked(&db).len(), 1);
        }
    }

    #[test]
    fn an_entry_from_another_namespace_is_kept_but_not_offered() {
        // Its number names some unrelated process here, dead or alive.
        let (_dir, db) = test_db();
        track(&db, &own_process("their-process", "pid:[1]")).unwrap();
        assert!(unowned_orphans(db.conn()).unwrap().is_empty());
        assert!(orphans(&db).is_empty());
        assert_eq!(tracked(&db).len(), 1);

        // Nor does tracking our process with that number replace it.
        let own = TrackedProcess {
            pid_namespace: "pid:[2]".into(),
            ..own_process("ours", "")
        };
        track(&db, &own).unwrap();
        assert_eq!(tracked(&db).len(), 2);
    }

    #[test]
    fn tracking_compares_the_process_with_the_recorded_one() {
        let own = crate::sys::process::identity(std::process::id()).unwrap();
        // (recorded identity and namespace, incoming ones, same process)
        for (recorded, incoming, same) in [
            // Not a process here: what our PID says is beside the point.
            (("theirs", "pid:[1]"), ("theirs", "pid:[1]"), true),
            (("theirs", "pid:[1]"), ("", ""), true),
            (("theirs", "pid:[1]"), ("other", "pid:[1]"), false),
            ((own.as_str(), ""), ("", ""), true),
            (("gone", ""), ("", ""), false),
            (("", ""), (own.as_str(), ""), true),
        ] {
            let (_dir, db) = test_db();
            let mut entry = own_process(recorded.0, recorded.1);
            entry.terminal.pane_id = "pane-1".into();
            track(&db, &entry).unwrap();
            track(&db, &own_process(incoming.0, incoming.1)).unwrap();
            let entries = tracked(&db);
            assert_eq!(entries.len(), 1, "{recorded:?} {incoming:?}");
            let expected = if same { "pane-1" } else { "" };
            assert_eq!(
                entries[0].terminal.pane_id, expected,
                "{recorded:?} {incoming:?}"
            );
        }
    }

    #[test]
    fn concurrent_records_are_all_kept() {
        let (dir, _db) = test_db();
        std::thread::scope(|scope| {
            for i in 0..8u32 {
                let path = dir.path().join("hcom.db");
                scope.spawn(move || {
                    let db = HcomDb::open_at(&path).unwrap();
                    track(&db, &process(90_000_000 + i, "luna")).unwrap();
                });
            }
        });
        assert_eq!(tracked(&_db).len(), 8);
    }

    #[test]
    fn a_file_from_an_older_version_is_imported_whenever_it_appears() {
        let (dir, _db) = test_db();
        let path = dir.path().join(LEGACY_FILE);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let open = || HcomDb::open_at(&dir.path().join("hcom.db")).unwrap();
        for (name, pane) in [("luna", "pane-1"), ("nova", "")] {
            // As written by 0.7.32.
            let entry = json!({"12345": {
                "tool": "claude", "names": [name], "launched_at": 1.0, "directory": "/tmp",
                "process_id": "proc-1", "terminal_preset": "kitty", "pane_id": pane,
                "notify_port": 8080,
            }});
            std::fs::write(&path, entry.to_string()).unwrap();
            open();
            assert!(!path.exists());
        }
        let entry = &tracked(&open())[0];
        assert_eq!(entry.pid, 12345);
        assert_eq!(entry.names, vec!["luna", "nova"]);
        assert_eq!(entry.terminal.preset_name, "kitty");
        assert_eq!(entry.terminal.pane_id, "pane-1");
        assert_eq!(entry.terminal.process_id, "proc-1");
        assert_eq!(entry.notify_port, 8080);
    }

    #[test]
    fn an_entry_an_older_version_writes_during_the_import_is_kept() {
        let (dir, db) = test_db();
        let path = dir.path().join(LEGACY_FILE);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let file = |pid: &str| json!({pid: {"tool": "claude", "names": ["luna"]}}).to_string();
        std::fs::write(&path, file("111")).unwrap();

        // Holds the import up after it took the file.
        db.conn().execute_batch("BEGIN IMMEDIATE").unwrap();
        std::thread::scope(|scope| {
            let import = scope.spawn(|| HcomDb::open_at(&dir.path().join("hcom.db")).map(drop));
            let waited = std::time::Instant::now();
            while path.exists() {
                assert!(waited.elapsed().as_secs() < 4, "the file was never taken");
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            std::fs::write(&path, file("222")).unwrap();
            db.conn().execute_batch("COMMIT").unwrap();
            import.join().unwrap().unwrap();
        });

        import_legacy_file(&db);
        let pids: Vec<u32> = tracked(&db).iter().map(|process| process.pid).collect();
        assert_eq!(pids, vec![111, 222]);
        assert!(!path.exists());
    }

    #[test]
    fn an_unfinished_import_is_picked_up() {
        let (dir, db) = test_db();
        let taken = dir
            .path()
            .join(LEGACY_FILE)
            .with_extension("json.importing");
        std::fs::create_dir_all(taken.parent().unwrap()).unwrap();
        std::fs::write(&taken, r#"{"111": {"tool": "claude", "names": ["luna"]}}"#).unwrap();
        import_legacy_file(&db);
        assert_eq!(tracked(&db)[0].pid, 111);
        assert!(!taken.exists());
    }

    #[test]
    fn a_damaged_file_from_an_older_version_is_moved_aside() {
        let (dir, db) = test_db();
        let path = dir.path().join(LEGACY_FILE);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        for damaged in [&b"{\"123\": {\"tool\""[..], b"\xff\xfe"] {
            std::fs::write(&path, damaged).unwrap();
            import_legacy_file(&db);
            assert!(!path.exists());
            let aside = path.with_extension("json.corrupt");
            assert_eq!(std::fs::read(aside).unwrap(), damaged);
        }
        assert!(tracked(&db).is_empty());
    }

    #[test]
    fn the_runner_of_a_live_headless_agent_is_no_orphan() {
        let (_dir, db) = test_db();
        db.conn()
            .execute(
                "INSERT INTO instances (name, pid, background, created_at)
                 VALUES ('luna', 99999999, 1, 1)",
                [],
            )
            .unwrap();
        db.set_process_binding("proc-1", "", "luna").unwrap();
        let mut runner = own_process("", "");
        runner.terminal.process_id = "proc-1".into();
        track(&db, &runner).unwrap();
        assert!(unowned_orphans(db.conn()).unwrap().is_empty());
        assert!(orphans(&db).is_empty());

        db.conn().execute("DELETE FROM instances", []).unwrap();
        assert_eq!(orphans(&db).len(), 1, "it is once the agent is gone");
    }

    #[test]
    fn a_recovered_claude_agent_owns_its_session_again() {
        let (_dir, db) = test_db();
        let mut orphan = own_process("", "");
        orphan.terminal.process_id = "proc-1".into();
        orphan.session_id = "sess-1".into();
        track(&db, &orphan).unwrap();

        recover_orphan(&db, &orphan, "luna").unwrap();
        let owner = db.get_validated_claude_session_owner("sess-1").unwrap();
        assert_eq!(owner.as_deref(), Some("luna"));
        assert!(tracked(&db).is_empty());
    }

    #[test]
    fn a_failed_recovery_changes_nothing() {
        let (_dir, db) = test_db();
        let mut orphan = process(u32::MAX, "luna");
        orphan.terminal.process_id = "proc-retry".into();
        orphan.session_id = "sess-retry".into();
        track(&db, &orphan).unwrap();

        let result = recover_orphan(&db, &orphan, "luna");
        assert!(result.is_err(), "unobservable PID must fail recovery");
        assert!(db.get_instance_full("luna").unwrap().is_none());
        assert_eq!(db.get_process_binding("proc-retry").unwrap(), None);
        assert_eq!(tracked(&db), vec![orphan], "still there for a retry");
    }

    #[test]
    fn a_row_with_its_own_process_owns_no_other() {
        let (_dir, db) = test_db();
        db.conn()
            .execute(
                "INSERT INTO instances (name, session_id, pid, tool, status, created_at)
                 VALUES ('luna', 'sess-1', 99999999, 'claude', 'active', 0)",
                [],
            )
            .unwrap();
        db.set_process_binding("proc-1", "sess-1", "luna").unwrap();

        // luna runs some other process, so neither link makes it this PTY's owner.
        assert_eq!(owning_instance(db.conn(), "proc-1", "sess-1"), None);
        assert_eq!(owning_instance(db.conn(), "proc-2", "sess-1"), None);

        db.conn()
            .execute("UPDATE instances SET pid = NULL WHERE name = 'luna'", [])
            .unwrap();
        assert_eq!(
            owning_instance(db.conn(), "proc-1", "sess-1").as_deref(),
            Some("luna")
        );
        // Bound to proc-1, so a PTY sharing only the session is not its owner.
        assert_eq!(owning_instance(db.conn(), "proc-2", "sess-1"), None);
    }
}
