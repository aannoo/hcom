//! Track hcom-launched process PIDs for orphan detection and recovery.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::instance_lifecycle as lifecycle;

const PIDFILE_NAME: &str = ".tmp/launched_pids.json";

/// Tracked process entry.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PidEntry {
    pub tool: String,
    pub names: Vec<String>,
    pub launched_at: f64,
    #[serde(default)]
    pub directory: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub process_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub terminal_preset: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub pane_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub terminal_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub kitty_listen_on: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub zellij_session_name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub herdr_socket_path: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub wezterm_unix_socket: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub tmux: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub session_id: String,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub notify_port: u16,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub inject_port: u16,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub tag: String,
    /// [`crate::sys::process::identity`] of the process, so a PID that has since
    /// passed to an unrelated process is recognised. Empty in entries written
    /// by older versions or where the platform can't tell.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub pid_identity: String,
    /// PID namespace the PID was recorded in, when known.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub pid_namespace: String,
}

impl PidEntry {
    /// Recorded in a PID namespace other than ours, or in one we can't tell
    /// apart from ours: the number means nothing here, neither its liveness
    /// nor as something to signal. See `InstanceRow::pid_in_foreign_namespace`.
    fn in_foreign_namespace(&self, own: Option<&str>) -> bool {
        !self.pid_namespace.is_empty() && own != Some(self.pid_namespace.as_str())
    }

    /// False once the process is known to be gone. A PID from another namespace
    /// can't be judged from here.
    pub fn may_be_running(&self, pid: u32) -> bool {
        self.in_foreign_namespace(crate::sys::process::own_pid_namespace().as_deref())
            || (is_alive(pid) && !self.reused(pid))
    }

    fn reused(&self, pid: u32) -> bool {
        crate::sys::process::is_reused(pid, non_empty(&self.pid_identity))
    }

    /// Whether `other`, recorded under the same number and running now, is not
    /// the process this entry is about.
    fn is_other_process(&self, pid: u32, other: &PidEntry) -> bool {
        let differ = |a: &str, b: &str| !a.is_empty() && !b.is_empty() && a != b;
        if differ(&self.pid_identity, &other.pid_identity)
            || differ(&self.pid_namespace, &other.pid_namespace)
        {
            return true;
        }
        // Without an identity to compare with, ask the process itself. That
        // says nothing about a number from another namespace.
        other.pid_identity.is_empty()
            && !self.in_foreign_namespace(crate::sys::process::own_pid_namespace().as_deref())
            && self.reused(pid)
    }
}

fn non_empty(value: &str) -> Option<&str> {
    (!value.is_empty()).then_some(value)
}

fn is_zero(v: &u16) -> bool {
    *v == 0
}

/// Orphan process info (enriched with PID).
#[derive(Debug, Clone)]
pub struct OrphanProcess {
    pub pid: u32,
    pub tool: String,
    pub names: Vec<String>,
    pub directory: String,
    pub process_id: String,
    pub terminal_preset: String,
    pub pane_id: String,
    pub terminal_id: String,
    pub kitty_listen_on: String,
    pub zellij_session_name: String,
    pub herdr_socket_path: String,
    pub wezterm_unix_socket: String,
    pub tmux: String,
    pub session_id: String,
    pub notify_port: u16,
    pub inject_port: u16,
    pub tag: String,
    pub pid_identity: String,
}

impl OrphanProcess {
    /// Whether the PID passed to another process since this entry was recorded.
    /// Listing and signalling are separate moments: check right before the
    /// signal.
    pub fn pid_reused(&self) -> bool {
        crate::sys::process::is_reused(self.pid, non_empty(&self.pid_identity))
    }

    /// The terminal pane this process ran in, for closing it.
    pub fn terminal_info(&self) -> crate::terminal::TerminalInfo {
        crate::terminal::TerminalInfo {
            preset_name: self.terminal_preset.clone(),
            pane_id: self.pane_id.clone(),
            process_id: self.process_id.clone(),
            kitty_listen_on: self.kitty_listen_on.clone(),
            terminal_id: self.terminal_id.clone(),
            zellij_session_name: self.zellij_session_name.clone(),
            herdr_socket_path: self.herdr_socket_path.clone(),
            wezterm_unix_socket: self.wezterm_unix_socket.clone(),
            tmux: self.tmux.clone(),
        }
    }
}

impl From<(u32, &PidEntry)> for OrphanProcess {
    fn from((pid, entry): (u32, &PidEntry)) -> Self {
        Self {
            pid,
            tool: entry.tool.clone(),
            names: entry.names.clone(),
            directory: entry.directory.clone(),
            process_id: entry.process_id.clone(),
            terminal_preset: entry.terminal_preset.clone(),
            pane_id: entry.pane_id.clone(),
            terminal_id: entry.terminal_id.clone(),
            kitty_listen_on: entry.kitty_listen_on.clone(),
            zellij_session_name: entry.zellij_session_name.clone(),
            herdr_socket_path: entry.herdr_socket_path.clone(),
            wezterm_unix_socket: entry.wezterm_unix_socket.clone(),
            tmux: entry.tmux.clone(),
            session_id: entry.session_id.clone(),
            notify_port: entry.notify_port,
            inject_port: entry.inject_port,
            tag: entry.tag.clone(),
            pid_identity: entry.pid_identity.clone(),
        }
    }
}

/// Resolve the pidfile path from hcom_dir.
fn pidfile_path(hcom_dir: &Path) -> PathBuf {
    hcom_dir.join(PIDFILE_NAME)
}

/// Check if a process is alive. See [`crate::sys::process::is_alive`].
pub fn is_alive(pid: u32) -> bool {
    crate::sys::process::is_alive(pid)
}

/// Read the pidfile. `None` when it exists but can't be read, so it must not be
/// written over. A damaged file is moved aside instead of silently dropped.
fn load(hcom_dir: &Path) -> Option<HashMap<String, PidEntry>> {
    let path = pidfile_path(hcom_dir);
    let error = match std::fs::read_to_string(&path) {
        Ok(content) => match serde_json::from_str(&content) {
            Ok(data) => return Some(data),
            Err(e) => e.to_string(),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Some(HashMap::new()),
        Err(e) if e.kind() == std::io::ErrorKind::InvalidData => e.to_string(),
        Err(e) => {
            crate::log::log_warn("pidtrack", "pidfile.unreadable", &e.to_string());
            return None;
        }
    };
    let aside = with_suffix(&path, ".corrupt");
    let moved = std::fs::rename(&path, &aside);
    crate::log::log_warn(
        "pidtrack",
        "pidfile.corrupt",
        &format!("{error}; moved to {}: {moved:?}", aside.display()),
    );
    moved.ok().map(|()| HashMap::new())
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(suffix);
    name.into()
}

/// Read, edit and (when changed) write the pidfile under its lock. The lock is
/// not re-entrant: `edit` must not call back into this module's public
/// functions.
fn edit_pidfile<T>(hcom_dir: &Path, edit: impl FnOnce(&mut HashMap<String, PidEntry>) -> T) -> T {
    let path = pidfile_path(hcom_dir);
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    // Lock a stable sibling: the pidfile itself is replaced by rename. Losing
    // the lock only risks a lost update, so carry on without it.
    let lock = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(with_suffix(&path, ".lock"))
        .and_then(|file| crate::sys::fs::lock_exclusive(&file).map(|()| file));
    if let Err(e) = &lock {
        crate::log::log_warn("pidtrack", "pidfile.lock_failed", &e.to_string());
    }

    let Some(before) = load(hcom_dir) else {
        return edit(&mut HashMap::new());
    };
    let mut data = before.clone();
    let result = edit(&mut data);
    if data != before
        && let Ok(content) = serde_json::to_string(&data)
        && let Err(e) = crate::paths::atomic_write_io(&path, &content)
    {
        crate::log::log_warn("pidtrack", "pidfile.write_failed", &e.to_string());
    }
    result
}

/// Parameters for recording a launched process.
#[derive(Debug)]
pub struct PidRecord<'a> {
    pub hcom_dir: &'a Path,
    pub pid: u32,
    pub tool: &'a str,
    pub name: &'a str,
    pub directory: &'a str,
    pub process_id: &'a str,
    pub terminal_preset: &'a str,
    pub pane_id: &'a str,
    pub terminal_id: &'a str,
    pub kitty_listen_on: &'a str,
    pub zellij_session_name: &'a str,
    pub herdr_socket_path: &'a str,
    pub wezterm_unix_socket: &'a str,
    pub tmux: &'a str,
    pub session_id: &'a str,
    pub notify_port: u16,
    pub inject_port: u16,
    pub tag: &'a str,
}

impl<'a> PidRecord<'a> {
    /// Create with required fields, defaulting optional ones.
    pub fn new(
        hcom_dir: &'a Path,
        pid: u32,
        tool: &'a str,
        name: &'a str,
        directory: &'a str,
    ) -> Self {
        Self {
            hcom_dir,
            pid,
            tool,
            name,
            directory,
            process_id: "",
            terminal_preset: "",
            pane_id: "",
            terminal_id: "",
            kitty_listen_on: "",
            zellij_session_name: "",
            herdr_socket_path: "",
            wezterm_unix_socket: "",
            tmux: "",
            session_id: "",
            notify_port: 0,
            inject_port: 0,
            tag: "",
        }
    }
}

/// Record a launched process PID.
pub fn record_pid(rec: &PidRecord<'_>) {
    let PidRecord {
        hcom_dir,
        pid,
        tool,
        name,
        directory,
        process_id,
        terminal_preset,
        pane_id,
        terminal_id,
        kitty_listen_on,
        zellij_session_name,
        herdr_socket_path,
        wezterm_unix_socket,
        tmux,
        session_id,
        notify_port,
        inject_port,
        tag,
    } = rec;
    let key = pid.to_string();
    let pid_identity = crate::sys::process::identity(*pid).unwrap_or_default();
    let pid_namespace = if pid_identity.is_empty() {
        String::new()
    } else {
        crate::sys::process::own_pid_namespace().unwrap_or_default()
    };

    edit_pidfile(hcom_dir, |data| {
        // The old entry's names and panes belong to a process that is gone.
        if data.get(&key).is_some_and(|entry| entry.reused(*pid)) {
            data.remove(&key);
        }
        if let Some(entry) = data.get_mut(&key) {
            // Append name if not already present
            if !entry.names.contains(&name.to_string()) {
                entry.names.push(name.to_string());
            }
            // Fill in fields that are empty
            if !process_id.is_empty() && entry.process_id.is_empty() {
                entry.process_id = process_id.to_string();
            }
            if !terminal_preset.is_empty() && entry.terminal_preset.is_empty() {
                entry.terminal_preset = terminal_preset.to_string();
            }
            if !pane_id.is_empty() && entry.pane_id.is_empty() {
                entry.pane_id = pane_id.to_string();
            }
            if !terminal_id.is_empty() && entry.terminal_id.is_empty() {
                entry.terminal_id = terminal_id.to_string();
            }
            if !kitty_listen_on.is_empty() && entry.kitty_listen_on.is_empty() {
                entry.kitty_listen_on = kitty_listen_on.to_string();
            }
            if !zellij_session_name.is_empty() && entry.zellij_session_name.is_empty() {
                entry.zellij_session_name = zellij_session_name.to_string();
            }
            if !herdr_socket_path.is_empty() && entry.herdr_socket_path.is_empty() {
                entry.herdr_socket_path = herdr_socket_path.to_string();
            }
            if !wezterm_unix_socket.is_empty() && entry.wezterm_unix_socket.is_empty() {
                entry.wezterm_unix_socket = wezterm_unix_socket.to_string();
            }
            if !tmux.is_empty() && entry.tmux.is_empty() {
                entry.tmux = tmux.to_string();
            }
            if !session_id.is_empty() && entry.session_id.is_empty() {
                entry.session_id = session_id.to_string();
            }
            if *notify_port != 0 && entry.notify_port == 0 {
                entry.notify_port = *notify_port;
            }
            if *inject_port != 0 && entry.inject_port == 0 {
                entry.inject_port = *inject_port;
            }
            if !tag.is_empty() && entry.tag.is_empty() {
                entry.tag = tag.to_string();
            }
            if entry.pid_identity.is_empty() {
                entry.pid_identity = pid_identity;
                entry.pid_namespace = pid_namespace;
            }
        } else {
            data.insert(
                key,
                PidEntry {
                    tool: tool.to_string(),
                    names: vec![name.to_string()],
                    launched_at: crate::shared::time::now_epoch_f64(),
                    directory: directory.to_string(),
                    process_id: process_id.to_string(),
                    terminal_preset: terminal_preset.to_string(),
                    pane_id: pane_id.to_string(),
                    terminal_id: terminal_id.to_string(),
                    kitty_listen_on: kitty_listen_on.to_string(),
                    zellij_session_name: zellij_session_name.to_string(),
                    herdr_socket_path: herdr_socket_path.to_string(),
                    wezterm_unix_socket: wezterm_unix_socket.to_string(),
                    tmux: tmux.to_string(),
                    session_id: session_id.to_string(),
                    notify_port: *notify_port,
                    inject_port: *inject_port,
                    tag: tag.to_string(),
                    pid_identity,
                    pid_namespace,
                },
            );
        }
    });
}

/// Track agents whose rows are about to be archived. An entry that is already
/// there keeps what `running` doesn't know, such as its terminal pane.
pub fn track_running(hcom_dir: &Path, running: Vec<(u32, PidEntry)>) {
    if running.is_empty() {
        return;
    }
    edit_pidfile(hcom_dir, |data| {
        for (pid, new) in running {
            let key = pid.to_string();
            let Some(entry) = data
                .get_mut(&key)
                .filter(|entry| !entry.is_other_process(pid, &new))
            else {
                data.insert(key, new);
                continue;
            };
            // Recovery reuses the last name.
            for name in new.names {
                entry.names.retain(|known| *known != name);
                entry.names.push(name);
            }
            for (known, value) in [
                (&mut entry.tool, new.tool),
                (&mut entry.directory, new.directory),
                (&mut entry.process_id, new.process_id),
                (&mut entry.session_id, new.session_id),
                (&mut entry.pid_identity, new.pid_identity),
                (&mut entry.pid_namespace, new.pid_namespace),
            ] {
                if !value.is_empty() {
                    *known = value;
                }
            }
            for (known, value) in [
                (&mut entry.notify_port, new.notify_port),
                (&mut entry.inject_port, new.inject_port),
            ] {
                if value != 0 {
                    *known = value;
                }
            }
        }
    });
}

/// Tracked processes that run now and can be judged from here, for display:
/// neither locks nor cleans up the pidfile. `None` if it can't be read.
pub fn read_running(hcom_dir: &Path) -> Option<Vec<(u32, PidEntry)>> {
    let content = std::fs::read_to_string(pidfile_path(hcom_dir)).ok()?;
    let entries: HashMap<String, serde_json::Value> = serde_json::from_str(&content).ok()?;
    let own_namespace = crate::sys::process::own_pid_namespace();
    Some(
        entries
            .into_iter()
            .filter_map(|(pid, entry)| {
                Some((pid.parse().ok()?, serde_json::from_value(entry).ok()?))
            })
            .filter(|(pid, entry): &(u32, PidEntry)| {
                !entry.in_foreign_namespace(own_namespace.as_deref())
                    && is_alive(*pid)
                    && !entry.reused(*pid)
            })
            .collect(),
    )
}

/// Get running hcom processes not accounted for by active instances.
///
/// Auto-prunes PIDs that are dead or have passed to another process from the
/// file. If `active_pids` is provided, also prunes PIDs that are now active
/// from the file and filters them from the result. Entries from another PID
/// namespace stay in the file for a caller that can judge them.
pub fn get_orphan_processes(
    hcom_dir: &Path,
    active_pids: Option<&std::collections::HashSet<u32>>,
) -> Vec<OrphanProcess> {
    if !pidfile_path(hcom_dir).exists() {
        return Vec::new();
    }
    let own_namespace = crate::sys::process::own_pid_namespace();
    edit_pidfile(hcom_dir, |data| {
        let mut orphans = Vec::new();
        data.retain(|key, entry| {
            let Ok(pid) = key.parse::<u32>() else {
                return false;
            };
            if entry.in_foreign_namespace(own_namespace.as_deref()) {
                return true;
            }
            if !is_alive(pid) || active_pids.is_some_and(|active| active.contains(&pid)) {
                return false;
            }
            if entry.reused(pid) {
                crate::log::log_info(
                    "pidtrack",
                    "orphan.pid_reused",
                    &format!("pid={pid} names={}", entry.names.join(",")),
                );
                return false;
            }
            orphans.push(OrphanProcess::from((pid, &*entry)));
            true
        });
        orphans
    })
}

/// Remove a PID from tracking (after kill).
pub fn remove_pid(hcom_dir: &Path, pid: u32) {
    if pidfile_path(hcom_dir).exists() {
        edit_pidfile(hcom_dir, |data| data.remove(&pid.to_string()));
    }
}

/// Name of the live row that already owns this PTY, if any.
///
/// A stopped PTY can rejoin through a hook or `hcom start` without going
/// through orphan recovery. That leaves a live row with no `pid` while the
/// pidfile still lists the process, so it looks orphaned; recovering it again
/// would split one agent across two identities.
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
pub fn claim_orphans(
    db: &crate::db::HcomDb,
    hcom_dir: &Path,
) -> (Vec<OrphanProcess>, Vec<(OrphanProcess, String)>) {
    let active_pids: std::collections::HashSet<u32> = db
        .iter_instances_full()
        .map(|rows| {
            rows.iter()
                .filter_map(|i| i.pid.map(|p| p as u32))
                .collect()
        })
        .unwrap_or_default();
    let mut orphans = get_orphan_processes(hcom_dir, Some(&active_pids));
    let mut adopted = Vec::new();
    orphans.retain(|orphan| {
        let Some(name) = owning_instance(db.conn(), &orphan.process_id, &orphan.session_id) else {
            return true;
        };
        if let Err(e) = adopt_orphan(db, orphan, &name) {
            crate::log::log_warn(
                "pidtrack",
                "orphan.adopt_failed",
                &format!("pid={} instance={name}: {e}", orphan.pid),
            );
            return true;
        }
        remove_pid(hcom_dir, orphan.pid);
        crate::log::log_info(
            "pidtrack",
            "orphan.adopted",
            &format!("pid={} instance={name}", orphan.pid),
        );
        adopted.push((orphan.clone(), name));
        false
    });
    (orphans, adopted)
}

/// Give a PTY back to the live row that owns it.
///
/// Restores what `stop` took from the row (pid, terminal, notify endpoints) so
/// kill, pane close and wake reach the process again. Status and session
/// bindings are left alone: the row is already live.
fn adopt_orphan(
    db: &crate::db::HcomDb,
    orphan: &OrphanProcess,
    instance_name: &str,
) -> Result<(), String> {
    if !orphan.process_id.is_empty()
        && db
            .get_process_binding(&orphan.process_id)
            .ok()
            .flatten()
            .as_deref()
            != Some(instance_name)
    {
        db.set_process_binding(&orphan.process_id, &orphan.session_id, instance_name)
            .map_err(|e| format!("failed to set process binding: {}", e))?;
    }
    attach_runtime_state(db, orphan, instance_name)
}

/// Point a row at a tracked PTY: notify endpoints, terminal context and pid.
///
/// The pid is written last and must succeed: once a row has it, the pidfile
/// entry is dropped, so every other route to the process has to be in place.
fn attach_runtime_state(
    db: &crate::db::HcomDb,
    orphan: &OrphanProcess,
    instance_name: &str,
) -> Result<(), String> {
    if orphan.notify_port != 0 {
        db.register_notify_port(instance_name, orphan.notify_port)
            .map_err(|e| format!("failed to register notify port: {}", e))?;
    }
    if orphan.inject_port != 0 {
        // The agent's own proxy adds its token back on its next refresh.
        db.upsert_notify_endpoint(instance_name, "inject", orphan.inject_port)
            .map_err(|e| format!("failed to register inject port: {}", e))?;
    }

    db.with_write_scope(|| {
        let mut updates = serde_json::Map::new();
        if !orphan.terminal_preset.is_empty() {
            updates.insert(
                "terminal_preset_effective".into(),
                serde_json::json!(orphan.terminal_preset),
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
            ("process_id", &orphan.process_id),
            ("pane_id", &orphan.pane_id),
            ("terminal_id", &orphan.terminal_id),
            ("kitty_listen_on", &orphan.kitty_listen_on),
        ] {
            if !value.is_empty() {
                launch_context.insert(key.into(), serde_json::json!(value));
            }
        }
        for (key, value) in [
            ("ZELLIJ_SESSION_NAME", &orphan.zellij_session_name),
            ("HERDR_SOCKET_PATH", &orphan.herdr_socket_path),
            ("WEZTERM_UNIX_SOCKET", &orphan.wezterm_unix_socket),
            ("TMUX", &orphan.tmux),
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
    .map_err(|e| format!("failed to attach runtime state to '{instance_name}': {e}"))?;
    Ok(())
}

/// Where a recovered agent resumes reading: the cursor saved when it was
/// stopped, else the newest event. Never 0, which would deliver the whole
/// broadcast backlog. After a reset event ids start over, so a saved cursor
/// past the newest event is stale and would hide new messages.
fn recovered_cursor(db: &crate::db::HcomDb, orphan: &OrphanProcess, name: &str) -> i64 {
    // Another agent may have used the name since. Either id is enough: the
    // session in the pidfile can be older than the one the agent stopped with.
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

/// Re-register a single orphan into the DB.
///
/// Creates instance row, sets PID/directory, creates process/session bindings,
/// and sets status to listening so the PTY delivery gate can inject messages.
/// Does NOT log events, print output, or remove from pidtrack — caller handles those.
///
/// Returns `Err` if the critical instance INSERT fails. Caller must leave the
/// pidtrack entry intact on failure so recovery can be retried later.
pub fn recover_single_orphan_to_db(
    db: &crate::db::HcomDb,
    orphan: &OrphanProcess,
    instance_name: &str,
) -> Result<(), String> {
    use crate::shared::constants::ST_LISTENING;

    let now = crate::shared::time::now_epoch_i64();
    let cursor = recovered_cursor(db, orphan, instance_name);

    db.conn()
        .execute_batch("SAVEPOINT hcom_recover_orphan")
        .map_err(|e| format!("failed to begin orphan recovery: {e}"))?;
    let recovery = (|| -> Result<(), String> {
        // Create instance row — this is the critical step; fail = abort recovery
        db.conn()
            .execute(
                "INSERT OR IGNORE INTO instances (name, tool, status, status_context, created_at, last_event_id) VALUES (?1, ?2, 'inactive', 'new', ?3, ?4)",
                rusqlite::params![instance_name, orphan.tool, now, cursor],
            )
            .map_err(|e| format!("failed to insert instance '{}': {}", instance_name, e))?;

        if !orphan.directory.is_empty() {
            let mut updates = serde_json::Map::new();
            updates.insert("directory".into(), serde_json::json!(orphan.directory));
            db.update_instance_fields(instance_name, &updates)
                .map_err(|e| format!("failed to set orphan directory: {e}"))?;
        }

        // Create process binding
        if !orphan.process_id.is_empty() {
            db.set_process_binding(&orphan.process_id, &orphan.session_id, instance_name)
                .map_err(|e| format!("failed to set process binding: {}", e))?;
        }

        // Create session binding
        if !orphan.session_id.is_empty() {
            db.rebind_session(&orphan.session_id, instance_name)
                .map_err(|e| format!("failed to rebind session: {}", e))?;
            let mut sid_update = serde_json::Map::new();
            sid_update.insert("session_id".into(), serde_json::json!(orphan.session_id));
            db.update_instance_fields(instance_name, &sid_update)
                .map_err(|e| format!("failed to set orphan session id: {e}"))?;
        }

        attach_runtime_state(db, orphan, instance_name)
    })();

    if let Err(error) = recovery {
        let _ = db.conn().execute_batch("ROLLBACK TO hcom_recover_orphan");
        let _ = db.conn().execute_batch("RELEASE hcom_recover_orphan");
        return Err(error);
    }
    db.conn()
        .execute_batch("RELEASE hcom_recover_orphan")
        .map_err(|e| format!("failed to commit orphan recovery: {e}"))?;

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
    use std::collections::HashSet;

    fn make_temp_dir() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".tmp")).unwrap();
        dir
    }

    fn read_raw(dir: &Path) -> HashMap<String, PidEntry> {
        load(dir).unwrap()
    }

    /// A pidfile with one entry for this test's own, live process.
    fn track_self(dir: &Path, pid_identity: &str, pid_namespace: &str) -> u32 {
        let pid = std::process::id();
        let entry = PidEntry {
            tool: "claude".into(),
            names: vec!["luna".into()],
            pid_identity: pid_identity.into(),
            pid_namespace: pid_namespace.into(),
            ..Default::default()
        };
        edit_pidfile(dir, |data| data.insert(pid.to_string(), entry));
        pid
    }

    #[test]
    fn a_reused_pid_is_pruned_not_listed() {
        let dir = make_temp_dir();
        track_self(dir.path(), "some-other-process", "");
        assert!(read_running(dir.path()).unwrap().is_empty());
        assert!(get_orphan_processes(dir.path(), None).is_empty());
        assert!(read_raw(dir.path()).is_empty());
    }

    #[test]
    fn a_matching_or_unknown_identity_is_listed() {
        let own = crate::sys::process::identity(std::process::id()).unwrap();
        for identity in [own.as_str(), ""] {
            let dir = make_temp_dir();
            let pid = track_self(dir.path(), identity, "");
            assert_eq!(read_running(dir.path()).unwrap().len(), 1);
            let orphans = get_orphan_processes(dir.path(), None);
            assert_eq!(orphans.len(), 1, "identity {identity:?}");
            assert_eq!(orphans[0].pid, pid);
            assert!(!orphans[0].pid_reused());
        }
    }

    #[test]
    fn an_entry_from_another_namespace_is_kept_but_not_offered() {
        // Its number names some unrelated process here, dead or alive.
        let dir = make_temp_dir();
        track_self(dir.path(), "their-process", "pid:[1]");
        assert!(read_running(dir.path()).unwrap().is_empty());
        assert!(get_orphan_processes(dir.path(), None).is_empty());
        assert_eq!(read_raw(dir.path()).len(), 1);
    }

    #[test]
    fn tracking_a_running_agent_compares_it_with_the_recorded_one() {
        let own = crate::sys::process::identity(std::process::id()).unwrap();
        // (recorded identity and namespace, incoming ones, same process)
        for (recorded, incoming, same) in [
            // Not a process here: what our PID says is beside the point.
            (("theirs", "pid:[1]"), ("theirs", "pid:[1]"), true),
            (("theirs", "pid:[1]"), ("", ""), true),
            (("theirs", "pid:[1]"), ("other", "pid:[1]"), false),
            (("theirs", "pid:[1]"), ("theirs", "pid:[2]"), false),
            ((own.as_str(), ""), ("", ""), true),
            (("gone", ""), ("", ""), false),
            (("", ""), (own.as_str(), ""), true),
        ] {
            let dir = make_temp_dir();
            let pid = track_self(dir.path(), recorded.0, recorded.1);
            edit_pidfile(dir.path(), |data| {
                data.get_mut(&pid.to_string()).unwrap().pane_id = "pane-1".into();
            });
            let new = PidEntry {
                names: vec!["nova".into()],
                pid_identity: incoming.0.into(),
                pid_namespace: incoming.1.into(),
                ..Default::default()
            };
            track_running(dir.path(), vec![(pid, new)]);
            let entry = &read_raw(dir.path())[&pid.to_string()];
            let expected = if same { "pane-1" } else { "" };
            assert_eq!(entry.pane_id, expected, "{recorded:?} {incoming:?}");
        }
    }

    #[test]
    fn recording_a_reused_pid_starts_a_fresh_entry() {
        let dir = make_temp_dir();
        let pid = track_self(dir.path(), "some-other-process", "");
        record_pid(&rec(dir.path(), pid, "codex", "nova"));
        let data = read_raw(dir.path());
        let entry = &data[&pid.to_string()];
        assert_eq!(entry.names, vec!["nova"]);
        assert_eq!(entry.tool, "codex");
        assert_eq!(
            Some(entry.pid_identity.clone()),
            crate::sys::process::identity(pid)
        );
    }

    #[test]
    fn a_damaged_pidfile_is_moved_aside() {
        let dir = make_temp_dir();
        for damaged in [&b"{\"123\": {\"tool\""[..], b"\xff\xfe"] {
            std::fs::write(pidfile_path(dir.path()), damaged).unwrap();
            record_pid(&rec(dir.path(), 12345, "claude", "luna"));
            assert_eq!(read_raw(dir.path()).len(), 1);
            let aside = with_suffix(&pidfile_path(dir.path()), ".corrupt");
            assert_eq!(std::fs::read(aside).unwrap(), damaged);
        }
    }

    #[test]
    fn concurrent_records_are_all_kept() {
        let dir = make_temp_dir();
        std::thread::scope(|scope| {
            for i in 0..8u32 {
                let dir = dir.path();
                scope.spawn(move || {
                    record_pid(&rec(dir, 90_000_000 + i, "claude", "luna"));
                });
            }
        });
        assert_eq!(read_raw(dir.path()).len(), 8);
    }

    fn rec<'a>(dir: &'a Path, pid: u32, tool: &'a str, name: &'a str) -> PidRecord<'a> {
        PidRecord::new(dir, pid, tool, name, "/tmp")
    }

    #[test]
    fn test_record_and_read() {
        let dir = make_temp_dir();
        record_pid(&PidRecord {
            hcom_dir: dir.path(),
            pid: 12345,
            tool: "claude",
            name: "luna",
            directory: "/tmp",
            process_id: "pid-1",
            terminal_preset: "kitty",
            pane_id: "pane-1",
            terminal_id: "term-1",
            kitty_listen_on: "/tmp/kitty.sock",
            zellij_session_name: "wise-kangaroo",
            herdr_socket_path: "/run/herdr/sessions/work/herdr.sock",
            wezterm_unix_socket: "",
            tmux: "/tmp/tmux-1000/default,4242,0",
            session_id: "sess-1",
            notify_port: 8080,
            inject_port: 8081,
            tag: "test-tag",
        });

        let data = read_raw(dir.path());
        assert_eq!(data.len(), 1);
        let entry = data.get("12345").unwrap();
        assert_eq!(entry.tool, "claude");
        assert_eq!(entry.names, vec!["luna"]);
        assert_eq!(entry.process_id, "pid-1");
        assert_eq!(entry.terminal_preset, "kitty");
        assert_eq!(entry.pane_id, "pane-1");
        assert_eq!(entry.terminal_id, "term-1");
        assert_eq!(entry.kitty_listen_on, "/tmp/kitty.sock");
        assert_eq!(entry.zellij_session_name, "wise-kangaroo");
        assert_eq!(
            entry.herdr_socket_path,
            "/run/herdr/sessions/work/herdr.sock"
        );
        assert_eq!(entry.session_id, "sess-1");
        assert_eq!(entry.notify_port, 8080);
        assert_eq!(entry.inject_port, 8081);

        // An orphan closes its pane on the herdr server that owns it.
        let orphan = OrphanProcess::from((12345, entry));
        let info = orphan.terminal_info();
        assert_eq!(info.preset_name, "kitty");
        assert_eq!(info.pane_id, "pane-1");
        assert_eq!(
            info.herdr_socket_path,
            "/run/herdr/sessions/work/herdr.sock"
        );
        assert_eq!(info.tmux, "/tmp/tmux-1000/default,4242,0");
    }

    #[test]
    fn test_record_appends_name() {
        let dir = make_temp_dir();
        record_pid(&rec(dir.path(), 12345, "claude", "luna"));
        record_pid(&rec(dir.path(), 12345, "claude", "nova"));

        let data = read_raw(dir.path());
        let entry = data.get("12345").unwrap();
        assert_eq!(entry.names, vec!["luna", "nova"]);
    }

    #[test]
    fn test_record_fills_empty_fields() {
        let dir = make_temp_dir();
        record_pid(&rec(dir.path(), 12345, "claude", "luna"));
        record_pid(&PidRecord {
            process_id: "pid-1",
            terminal_preset: "kitty",
            zellij_session_name: "wise-kangaroo",
            notify_port: 8080,
            ..rec(dir.path(), 12345, "claude", "luna")
        });

        let data = read_raw(dir.path());
        let entry = data.get("12345").unwrap();
        assert_eq!(entry.process_id, "pid-1");
        assert_eq!(entry.terminal_preset, "kitty");
        assert_eq!(entry.zellij_session_name, "wise-kangaroo");
        assert_eq!(entry.notify_port, 8080);
    }

    #[test]
    fn test_record_does_not_overwrite_existing_fields() {
        let dir = make_temp_dir();
        record_pid(&PidRecord {
            process_id: "pid-1",
            terminal_preset: "kitty",
            ..rec(dir.path(), 12345, "claude", "luna")
        });
        record_pid(&PidRecord {
            process_id: "pid-2",
            terminal_preset: "wezterm",
            ..rec(dir.path(), 12345, "claude", "luna")
        });

        let data = read_raw(dir.path());
        let entry = data.get("12345").unwrap();
        assert_eq!(entry.process_id, "pid-1");
        assert_eq!(entry.terminal_preset, "kitty");
    }

    #[test]
    fn test_remove_pid() {
        let dir = make_temp_dir();
        record_pid(&rec(dir.path(), 12345, "claude", "luna"));
        record_pid(&rec(dir.path(), 67890, "gemini", "nova"));

        remove_pid(dir.path(), 12345);
        let data = read_raw(dir.path());
        assert_eq!(data.len(), 1);
        assert!(data.contains_key("67890"));
        assert!(!data.contains_key("12345"));
    }

    #[test]
    fn test_remove_nonexistent_pid() {
        let dir = make_temp_dir();
        record_pid(&rec(dir.path(), 12345, "claude", "luna"));
        remove_pid(dir.path(), 99999);
        let data = read_raw(dir.path());
        assert_eq!(data.len(), 1);
    }

    #[test]
    fn test_orphan_prunes_dead_pids() {
        let dir = make_temp_dir();
        record_pid(&rec(dir.path(), 99999999, "claude", "dead"));

        let orphans = get_orphan_processes(dir.path(), None);
        let data = read_raw(dir.path());
        assert!(!data.contains_key("99999999"));
        assert!(orphans.iter().all(|o| o.pid != 99999999));
    }

    #[test]
    fn test_orphan_active_pids_pruned() {
        let dir = make_temp_dir();
        let our_pid = std::process::id();
        record_pid(&rec(dir.path(), our_pid, "claude", "luna"));

        let mut active = HashSet::new();
        active.insert(our_pid);

        let orphans = get_orphan_processes(dir.path(), Some(&active));
        // Our PID is active — should be filtered from results AND pruned from file
        assert!(orphans.is_empty());
        let data = read_raw(dir.path());
        assert!(!data.contains_key(&our_pid.to_string()));
    }

    #[test]
    fn test_empty_pidfile() {
        let dir = make_temp_dir();
        let orphans = get_orphan_processes(dir.path(), None);
        assert!(orphans.is_empty());
    }

    #[test]
    fn test_is_alive_current_process() {
        assert!(is_alive(std::process::id()));
    }

    #[test]
    fn test_is_alive_dead_process() {
        assert!(!is_alive(99999999));
    }

    #[test]
    fn test_recover_single_orphan_returns_error_on_db_failure() {
        // DB without init_db → no instances table → INSERT fails
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test.db");
        let db = crate::db::HcomDb::open_raw(&db_path).unwrap();
        // Deliberately NOT calling db.init_db()

        let orphan = OrphanProcess {
            pid: std::process::id(),
            tool: "claude".into(),
            names: vec!["luna".into()],
            directory: "/tmp".into(),
            process_id: "pid-1".into(),
            terminal_preset: String::new(),
            pane_id: String::new(),
            terminal_id: String::new(),
            kitty_listen_on: String::new(),
            zellij_session_name: String::new(),
            herdr_socket_path: String::new(),
            wezterm_unix_socket: String::new(),
            tmux: String::new(),
            session_id: String::new(),
            notify_port: 0,
            inject_port: 0,
            tag: String::new(),
            pid_identity: String::new(),
        };

        let result = recover_single_orphan_to_db(&db, &orphan, "luna");
        assert!(
            result.is_err(),
            "expected error when DB has no instances table"
        );
    }

    #[test]
    #[serial_test::serial]
    fn test_recover_single_orphan_rolls_back_partial_registration() {
        let (_dir, _hcom_dir, _home, _guard) = crate::hooks::test_helpers::isolated_test_env();
        let db = crate::db::HcomDb::open().unwrap();
        let orphan = OrphanProcess {
            pid: u32::MAX,
            tool: "claude".into(),
            names: vec!["luna".into()],
            directory: "/tmp".into(),
            process_id: "proc-retry".into(),
            terminal_preset: String::new(),
            pane_id: String::new(),
            terminal_id: String::new(),
            kitty_listen_on: String::new(),
            zellij_session_name: String::new(),
            herdr_socket_path: String::new(),
            wezterm_unix_socket: String::new(),
            tmux: String::new(),
            session_id: "sess-retry".into(),
            notify_port: 0,
            inject_port: 0,
            tag: String::new(),
            pid_identity: String::new(),
        };

        let result = recover_single_orphan_to_db(&db, &orphan, "luna");
        assert!(result.is_err(), "unobservable PID must fail recovery");
        assert!(
            db.get_instance_full("luna").unwrap().is_none(),
            "failed recovery must not strand an inactive row"
        );
        assert_eq!(
            db.get_process_binding("proc-retry").unwrap(),
            None,
            "failed recovery must roll back process ownership"
        );
    }

    #[test]
    #[serial_test::serial]
    fn test_owning_instance_ignores_rows_with_their_own_process() {
        let (_dir, _hcom_dir, _home, _guard) = crate::hooks::test_helpers::isolated_test_env();
        let db = crate::db::HcomDb::open().unwrap();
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
