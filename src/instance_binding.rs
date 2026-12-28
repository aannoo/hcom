//! Launch-context capture plus process/session binding for instance records.
//!
//! This module owns the hook-facing identity handshake:
//! launch metadata capture, placeholder/canonical binding, and instance-row
//! initialization for newly launched or recovered sessions.

use crate::db::{HcomDb, InstanceRow};
use crate::instance_names::{PLACEHOLDER_CONTEXT, PLACEHOLDER_STATUS};
use crate::shared::time::{now_epoch_f64, now_epoch_i64};
use crate::shared::{ST_INACTIVE, ST_LISTENING};

/// Result of binding a session when the caller requires every existing owner
/// to belong to one tool family.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolCheckedBind {
    Bound(String),
    Unbound,
    Rejected,
}

/// Persist terminal launch metadata without clobbering other launch_context fields.
///
/// The launcher owns the authoritative preset decision. launch_context is only
/// for late-bound metadata such as pane_id, terminal_id, and env snapshot.
pub fn persist_terminal_launch_context(
    db: &HcomDb,
    instance_name: &str,
    requested_preset: Option<&str>,
    effective_preset: &str,
    process_id: Option<&str>,
) {
    let result = db.with_write_scope(|| {
        let mut ctx = db
            .get_instance_full(instance_name)?
            .and_then(|pos| pos.launch_context)
            .and_then(|json| {
                serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(&json).ok()
            })
            .unwrap_or_default();

        if let Some(pid) = process_id.filter(|v| !v.is_empty()) {
            ctx.insert("process_id".into(), serde_json::json!(pid));
        }
        if !effective_preset.is_empty() {
            ctx.insert(
                "terminal_preset_effective".into(),
                serde_json::json!(effective_preset),
            );
            // Legacy compatibility for older readers and migration logic.
            ctx.insert(
                "terminal_preset".into(),
                serde_json::json!(effective_preset),
            );
        }
        if let Some(requested) = requested_preset.filter(|v| !v.is_empty() && *v != "default") {
            ctx.insert(
                "terminal_preset_requested".into(),
                serde_json::json!(requested),
            );
        }

        let mut updates = serde_json::Map::new();
        updates.insert(
            "terminal_preset_requested".into(),
            serde_json::json!(
                requested_preset
                    .filter(|v| !v.is_empty() && *v != "default")
                    .unwrap_or("")
            ),
        );
        updates.insert(
            "terminal_preset_effective".into(),
            serde_json::json!(effective_preset),
        );
        updates.insert(
            "launch_context".into(),
            serde_json::json!(serde_json::to_string(&ctx).unwrap_or_else(|_| "{}".to_string())),
        );
        db.update_instance_fields(instance_name, &updates)
    });
    if let Err(e) = result {
        crate::log::log_error(
            "binding",
            "persist_terminal_launch_context",
            &format!("instance={instance_name} err={e}"),
        );
    }
}

/// Capture environment context and store it for the instance.
///
/// Captures git branch, terminal program, tty, and relevant env vars.
pub fn capture_and_store_launch_context(db: &HcomDb, instance_name: &str) {
    let new_ctx = capture_context();

    // Preserve fields from prior context that can't be recaptured in hook env
    let preserve_keys = [
        "pane_id",
        "terminal_id",
        "kitty_listen_on",
        "process_id",
        "terminal_preset_effective",
        "pid_identity",
        "pid_namespace",
        "context_window",
    ];
    let missing: Vec<&str> = preserve_keys
        .iter()
        .filter(|k| launch_context_value_missing(new_ctx.get(**k)))
        .copied()
        .collect();

    // Read-merge-write under one write lock: a concurrent PTY PID write must
    // not be overwritten with a stale pid_identity (or lose its identity).
    let result = db.with_write_scope(|| {
        let mut ctx = new_ctx;
        if !missing.is_empty()
            && let Some(pos) = db.get_instance_full(instance_name)?
            && let Some(old_json) = &pos.launch_context
            && let Ok(old_ctx) = serde_json::from_str::<serde_json::Value>(old_json)
        {
            for k in &missing {
                if let Some(val) = old_ctx.get(*k)
                    && !launch_context_value_missing(Some(val))
                {
                    ctx.insert(k.to_string(), val.clone());
                }
            }
        }

        let json = serde_json::to_string(&ctx).unwrap_or_else(|_| "{}".to_string());
        let mut updates = serde_json::Map::new();
        updates.insert("launch_context".into(), serde_json::json!(json));
        db.update_instance_fields(instance_name, &updates)?;
        db.promote_terminal_presets(Some(instance_name))
    });
    if let Err(e) = result {
        crate::log::log_error(
            "binding",
            "capture_launch_context",
            &format!("instance={instance_name} err={e}"),
        );
    }
}

/// "Missing" for the preserve-from-prior-context check. Treats absent, JSON
/// null, and empty strings as missing. Non-string non-null values (numbers,
/// objects, arrays) are considered present even though every preserved field
/// is currently a string — this is intentionally conservative so a future
/// non-string preserved field doesn't silently get clobbered by re-capture.
fn launch_context_value_missing(value: Option<&serde_json::Value>) -> bool {
    match value {
        None | Some(serde_json::Value::Null) => true,
        Some(serde_json::Value::String(s)) => s.is_empty(),
        Some(_) => false,
    }
}

/// Capture launch context snapshot.
fn capture_context() -> serde_json::Map<String, serde_json::Value> {
    let mut ctx = serde_json::Map::new();

    // Git branch
    let git_branch = std::process::Command::new("git")
        .args(["branch", "--show-current"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    ctx.insert("git_branch".into(), serde_json::json!(git_branch));

    // TTY
    let tty = std::process::Command::new("tty")
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    ctx.insert("tty".into(), serde_json::json!(tty));

    // Env vars (only include if set)
    let env_keys = [
        "TERM_PROGRAM",
        "TERM_SESSION_ID",
        "WINDOWID",
        "ITERM_SESSION_ID",
        "KITTY_WINDOW_ID",
        "KITTY_PID",
        "KITTY_LISTEN_ON",
        "ALACRITTY_WINDOW_ID",
        "WEZTERM_PANE",
        "WEZTERM_UNIX_SOCKET",
        "PTYXIS_PROFILE",
        "PTYXIS_VERSION",
        "GNOME_TERMINAL_SCREEN",
        "KONSOLE_DBUS_WINDOW",
        "TERMINATOR_UUID",
        "TILIX_ID",
        "GUAKE_TAB_UUID",
        "WT_SESSION",
        "ConEmuHWND",
        "TMUX",
        "TMUX_PANE",
        "STY",
        "ZELLIJ_SESSION_NAME",
        "ZELLIJ_PANE_ID",
        "HERDR_SOCKET_PATH",
        "REX_BLOCK",
        "REX_SERVER",
        "SSH_TTY",
        "SSH_CONNECTION",
        "WSL_DISTRO_NAME",
        "VSCODE_PID",
        "CURSOR_AGENT",
        "INSIDE_EMACS",
        "NVIM_LISTEN_ADDRESS",
        "CODESPACE_NAME",
        "GITPOD_WORKSPACE_ID",
        "CLOUD_SHELL",
        "REPL_ID",
    ];
    let mut env_map = serde_json::Map::new();
    for key in &env_keys {
        if let Ok(val) = std::env::var(key)
            && !val.is_empty()
        {
            env_map.insert((*key).to_string(), serde_json::json!(val));
        }
    }
    ctx.insert("env".into(), serde_json::Value::Object(env_map));

    // The launcher already resolved the effective preset; record it so
    // child agents can inherit it (see commands::launch). Pane IDs are
    // late-bound from the env vars the preset declares.
    if let Ok(preset_name) = std::env::var("HCOM_LAUNCHED_PRESET")
        && !preset_name.is_empty()
    {
        ctx.insert(
            "terminal_preset_effective".into(),
            serde_json::json!(preset_name),
        );

        if let Some(pane_id_env) = crate::config::get_merged_preset_pane_id_env(&preset_name)
            && let Ok(pane_id) = std::env::var(pane_id_env)
            && !pane_id.is_empty()
        {
            ctx.insert("pane_id".into(), serde_json::json!(pane_id));
        }
    }

    // Process ID for kitty close-by-env matching
    if let Ok(pid) = std::env::var("HCOM_PROCESS_ID")
        && !pid.is_empty()
    {
        ctx.insert("process_id".into(), serde_json::json!(pid));

        // Terminal ID from parent's stdout capture
        let id_file = crate::paths::hcom_dir()
            .join(".tmp")
            .join("terminal_ids")
            .join(&pid);
        if id_file.exists() {
            if let Ok(content) = std::fs::read_to_string(&id_file) {
                let terminal_id = content.trim().to_string();
                if !terminal_id.is_empty() {
                    if std::env::var("HCOM_LAUNCHED_PRESET").as_deref() == Ok("zellij")
                        && let Some(pane_id) = zellij_pane_id_from_terminal_id(&terminal_id)
                    {
                        ctx.insert("pane_id".into(), serde_json::json!(pane_id));
                    }
                    ctx.insert("terminal_id".into(), serde_json::json!(terminal_id));
                }
            }
            let _ = std::fs::remove_file(&id_file);
        }
    }

    ctx
}

fn zellij_pane_id_from_terminal_id(terminal_id: &str) -> Option<String> {
    terminal_id
        .strip_prefix("terminal_")
        .filter(|suffix| !suffix.is_empty() && suffix.chars().all(|c| c.is_ascii_digit()))
        .map(|suffix| suffix.to_string())
}

fn is_true_launch_placeholder(data: Option<&InstanceRow>) -> bool {
    let Some(data) = data else {
        return false;
    };
    if data.session_id.is_some() {
        return false;
    }

    if crate::instances::is_launching_placeholder(data) {
        return true;
    }

    // OpenCode and other PTY-backed tools can be marked ready/listening by the PTY
    // watcher before their later session-start hook binds a session id. Those rows
    // are still launch placeholders, but no longer match the stricter "pending/new"
    // display predicate. Keep this narrow: active no-session rows are real work, not
    // launch placeholders.
    data.status == ST_LISTENING
        && matches!(
            data.status_context.as_str(),
            "start" | "ready_observed" | "launch_blocked_cleared"
        )
}

fn migrate_placeholder_notify(db: &HcomDb, placeholder_name: &str, canonical_name: &str) -> bool {
    match db.migrate_notify_endpoints(placeholder_name, canonical_name) {
        Ok(()) => true,
        Err(e) => {
            crate::log::log_error("binding", "placeholder.migrate_endpoints", &format!("{e}"));
            false
        }
    }
}

/// Delete a true launch placeholder row. Notify endpoints remain on the canonical instance.
fn delete_true_placeholder_instance(db: &HcomDb, placeholder_name: &str) {
    match db.delete_instance(placeholder_name) {
        Ok(true) => {
            if let Err(e) = db.cleanup_subscriptions(placeholder_name) {
                crate::log::log_error(
                    "binding",
                    "placeholder.cleanup_subscriptions",
                    &format!("{e}"),
                );
            }
        }
        Ok(false) => {
            crate::log::log_info(
                "binding",
                "placeholder.delete_missing",
                &format!("placeholder={placeholder_name}"),
            );
        }
        Err(e) => {
            crate::log::log_error("binding", "placeholder.delete", &format!("{e}"));
        }
    }
}

/// Carry runtime state the PTY wrapper wrote onto the placeholder row over to the
/// canonical instance before the placeholder is deleted. The OS `pid` and terminal
/// `launch_context` (pane_id) are written once at spawn under the launch name
/// (`src/pty/mod.rs`); without migrating them, `hcom kill <canonical>` finds no pid
/// and can't close the terminal pane.
pub(crate) fn migrate_runtime_state(
    db: &HcomDb,
    canonical_name: &str,
    placeholder_data: Option<&InstanceRow>,
) -> bool {
    let Some(ph) = placeholder_data else {
        return true;
    };
    // PID and launch context move together: a PID copied without its context
    // (or vice versa) would leave both rows claiming the same process.
    let result = db.with_write_scope(|| {
        if let Some(pid) = ph.pid
            && let Ok(pid_u32) = u32::try_from(pid)
        {
            // Carry the placeholder's stored identity (or its absence) over as-is:
            // re-observing now could adopt an unrelated process that reused the PID.
            // The namespace goes with it: it names where that identity was observed,
            // not where this binding happens to run.
            let identity = db.get_instance_pid_identity(&ph.name)?;
            let namespace = db.get_instance_pid_namespace(&ph.name)?;
            db.update_instance_pid_with_identity_in_namespace(
                canonical_name,
                pid_u32,
                identity.as_deref(),
                namespace.as_deref(),
            )?;
        }
        if let Some(ref ctx) = ph.launch_context {
            db.store_launch_context(canonical_name, ctx)?;
        }
        db.promote_terminal_presets(Some(canonical_name))?;
        Ok(())
    });
    if let Err(e) = result {
        crate::log::log_error(
            "binding",
            "placeholder.migrate_runtime_state",
            &format!("placeholder={} canonical={canonical_name} err={e}", ph.name),
        );
        return false;
    }
    true
}

fn delete_true_placeholder_if_migrated(
    db: &HcomDb,
    placeholder_name: &str,
    canonical_name: &str,
    placeholder_data: Option<&InstanceRow>,
) -> bool {
    if is_true_launch_placeholder(placeholder_data) {
        // Move pid/launch_context to the canonical row before dropping the placeholder
        // so the restored agent stays killable and its pane closeable.
        if migrate_runtime_state(db, canonical_name, placeholder_data) {
            delete_true_placeholder_instance(db, placeholder_name);
            return true;
        }
        return false;
    }
    true
}

/// Path 2: after restore_stopped bind, merge notify ports and drop the launch placeholder.
fn retire_true_placeholder_after_canonical_bind(
    db: &HcomDb,
    placeholder_name: Option<&String>,
    canonical_name: &str,
    placeholder_data: Option<&InstanceRow>,
) -> bool {
    let Some(ph_name) = placeholder_name else {
        return true;
    };
    if ph_name == canonical_name {
        return true;
    }

    // A notify migration failure only keeps the placeholder row (which still
    // owns its PID); it is not a PID-ownership failure, so the bind proceeds.
    if !migrate_placeholder_notify(db, ph_name, canonical_name) {
        return true;
    }

    delete_true_placeholder_if_migrated(db, ph_name, canonical_name, placeholder_data)
}

/// Give `new_name` the messages sent to a launch name that never had a session.
/// Codex reports the thread picked in `/resume` only with its first turn, so
/// until then peers can only write to the launch name. A name that had a
/// conversation keeps its messages for when that conversation is resumed.
fn hand_over_launch_messages(
    db: &HcomDb,
    launch: Option<&InstanceRow>,
    new_name: &str,
) -> anyhow::Result<()> {
    let Some(launch) = launch.filter(|row| row.session_id.is_none()) else {
        return Ok(());
    };
    let moved = db.hand_over_unread(&launch.name, new_name)?;
    if moved > 0 {
        crate::log::log_info(
            "binding",
            "bind_session_to_process.unread_handed_over",
            &format!("old={} new={new_name} messages={moved}", launch.name),
        );
    }
    Ok(())
}

/// Retire a live identity whose process switched to another session's identity.
/// Unlike a launch placeholder it is a real agent row, so it is soft-stopped
/// (kept, inactive) rather than deleted. The stopped event records its session so
/// resuming that session later restores this identity instead of the current one.
/// The process's pid and terminal context move to the new identity so
/// `hcom kill <new>` still works and `hcom kill <old>` can't reach a process it
/// no longer owns.
fn retire_switched_identity(
    db: &HcomDb,
    name: &str,
    new_name: &str,
    old_data: Option<&InstanceRow>,
) -> bool {
    if !migrate_runtime_state(db, new_name, old_data) {
        return false;
    }
    if let Err(e) = db.clear_instance_pid(name) {
        crate::log::log_error("binding", "session_switch.clear_pid", &format!("{e}"));
    }
    if let Err(e) = crate::hooks::common::soft_finalize_session(
        db,
        name,
        "session_switch",
        None,
        false,
        crate::hooks::common::SoftStop::IdentityRetired,
    ) {
        crate::log::log_error("binding", "sessionend.soft_failed", &format!("{name}: {e}"));
    }
    if let Err(e) = db.delete_session_bindings_for_instance(name) {
        crate::log::log_error(
            "binding",
            "session_switch.delete_session_bindings",
            &format!("{e}"),
        );
    }
    true
}

/// Recreate a missing instance row from an active placeholder (resume after stop/kill).
fn recreate_instance_from_placeholder(
    db: &HcomDb,
    target_name: &str,
    session_id: &str,
    ph: Option<&InstanceRow>,
) {
    if db.get_instance_full(target_name).ok().flatten().is_some() {
        return;
    }
    let Some(ph) = ph else {
        return;
    };
    initialize_instance_in_position_file(
        db,
        target_name,
        Some(session_id),
        ph.parent_session_id.as_deref(),
        ph.parent_name.as_deref(),
        ph.agent_id.as_deref(),
        (!ph.transcript_path.is_empty()).then_some(ph.transcript_path.as_str()),
        Some(ph.tool.as_str()),
        ph.background != 0,
        ph.tag.as_deref(),
        ph.wait_timeout,
        ph.subagent_timeout,
        ph.hints.as_deref(),
        Some(ph.directory.as_str()),
    );
    let mut updates = serde_json::Map::new();
    if let Some(ref args) = ph.launch_args {
        updates.insert("launch_args".into(), serde_json::json!(args));
    }
    if !ph.background_log_file.is_empty() {
        updates.insert(
            "background_log_file".into(),
            serde_json::json!(ph.background_log_file),
        );
    }
    if !updates.is_empty() {
        crate::instances::update_instance_position(db, target_name, &updates);
    }
}

/// Whether a session id the process has not reported before is a different
/// conversation. Only the tool can tell, so callers with a signal pass it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionChange {
    /// `/new`, `/clear`, a fork: the conversation gets its own name.
    NewConversation,
    /// The tool gave the running conversation a new id (compaction).
    SameConversation,
}

/// The session `process_id` last ran, when it is not `session_id` and its
/// identity is a started agent. A launch, `hcom r` and a Claude `/resume`
/// hand-off all start with no session on the process, so their first bind
/// keeps the name they were given.
pub(crate) fn session_left_behind(
    db: &HcomDb,
    session_id: &str,
    process_id: Option<&str>,
) -> anyhow::Result<Option<String>> {
    let Some(pid) = process_id else {
        return Ok(None);
    };
    Ok(db
        .get_process_binding_full(pid)?
        .and_then(|(held, _)| held)
        .filter(|held| !held.is_empty() && held != session_id))
}

fn latest_stop_event(db: &HcomDb, name: &str) -> anyhow::Result<Option<i64>> {
    Ok(db.conn().query_row(
        "SELECT MAX(id) FROM events
         WHERE type = 'life' AND instance = ?1
           AND json_extract(data, '$.action') = 'stopped'",
        [name],
        |row| row.get(0),
    )?)
}

/// Give a new conversation in a running process its own identity, with the
/// settings of the one it replaces, and stop that one.
fn start_new_conversation(
    db: &HcomDb,
    old: &InstanceRow,
    old_session_id: &str,
    session_id: &str,
    process_id: &str,
) -> anyhow::Result<String> {
    let boundary = db.get_last_event_id();
    let name = crate::instance_names::allocate_unreserved_name(db)?;

    // A hook of the new conversation can reach the old row before this bind.
    // Going back to the old conversation finds its name by this session id.
    let updates =
        serde_json::Map::from_iter([("session_id".into(), serde_json::json!(old_session_id))]);
    db.update_instance_fields(&old.name, &updates)?;

    recreate_instance_from_placeholder(db, &name, session_id, Some(old));
    let updates = serde_json::Map::from_iter([
        ("last_event_id".into(), serde_json::json!(boundary)),
        ("transcript_path".into(), serde_json::json!("")),
    ]);
    db.update_instance_fields(&name, &updates)?;

    migrate_placeholder_notify(db, &old.name, &name);
    let old = db.get_instance_full(&old.name)?;
    let Some(old) = old else {
        anyhow::bail!("old identity is gone");
    };
    if !retire_switched_identity(db, &old.name, &name, Some(&old)) {
        anyhow::bail!("runtime state was not migrated");
    }
    db.rebind_session(session_id, &name)?;
    db.set_process_binding(process_id, session_id, &name)?;
    crate::log::log_info(
        "binding",
        "bind_session_to_process.new_conversation",
        &format!("old={} new={name} session_id={session_id}", old.name),
    );
    Ok(name)
}

/// Bind session_id to canonical instance for process_id.
/// Handles 4 paths: canonical exists (with placeholder merge/switch), placeholder bind,
/// and two no-op paths.
pub fn bind_session_to_process(
    db: &HcomDb,
    session_id: &str,
    process_id: Option<&str>,
) -> Option<String> {
    bind_session_change(db, session_id, process_id, SessionChange::NewConversation)
}

/// [`bind_session_to_process`] for a tool that says what a new id means.
pub fn bind_session_change(
    db: &HcomDb,
    session_id: &str,
    process_id: Option<&str>,
    change: SessionChange,
) -> Option<String> {
    // Taken before the write scope, in the order a launch takes them.
    let bound = name_lock_for_bind(db, session_id, process_id, change, false).and_then(|lock| {
        bind_session_to_process_checked(db, session_id, process_id, change, &lock)
    });
    bound.unwrap_or_else(|e| {
        crate::log::log_error(
            "binding",
            "bind_session_to_process.failed",
            &format!("session_id={session_id} process_id={process_id:?} err={e}"),
        );
        None
    })
}

/// Like [`bind_session_to_process`], but distinguishes "nothing to bind"
/// (`Ok(None)`) from a failed PID/launch-context migration (`Err`). On `Err`
/// every write the bind made (session rebind, placeholder retirement, ...) has
/// been rolled back, so ownership stays with the placeholder.
fn bind_session_to_process_checked(
    db: &HcomDb,
    session_id: &str,
    process_id: Option<&str>,
    change: SessionChange,
    name_lock: &Option<std::fs::File>,
) -> anyhow::Result<Option<String>> {
    let result = db.with_write_scope(|| {
        bind_session_to_process_inner(db, session_id, process_id, change, name_lock)
    });
    if let Err(ref e) = result {
        crate::log::log_error(
            "binding",
            "bind_session_to_process.rolled_back",
            &format!("session_id={session_id} process_id={process_id:?} err={e}"),
        );
    }
    result
}

fn bind_session_to_process_inner(
    db: &HcomDb,
    session_id: &str,
    process_id: Option<&str>,
    change: SessionChange,
    name_lock: &Option<std::fs::File>,
) -> anyhow::Result<Option<String>> {
    if session_id.is_empty() {
        crate::log::log_info("binding", "bind_session_to_process.no_session_id", "");
        return Ok(None);
    }

    crate::log::log_info(
        "binding",
        "bind_session_to_process.entry",
        &format!("session_id={}, process_id={:?}", session_id, process_id),
    );

    // Find placeholder from process binding
    let (placeholder_name, placeholder_data) = if let Some(pid) = process_id {
        match db.get_process_binding(pid) {
            Ok(Some(name)) => {
                let data = match db.get_instance_full(&name) {
                    Ok(d) => d,
                    Err(e) => {
                        eprintln!("[hcom] warn: get_instance_full failed for {name}: {e}");
                        None
                    }
                };
                (Some(name), data)
            }
            _ => (None, None),
        }
    } else {
        (None, None)
    };

    // Find canonical from session binding
    let canonical = match db.get_session_binding(session_id) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("[hcom] warn: get_session_binding failed for {session_id}: {e}");
            None
        }
    };

    // Path 1: Canonical exists (session already bound)
    if let Some(ref canonical_name) = canonical {
        crate::log::log_info(
            "binding",
            "bind_session_to_process.canonical_exists",
            &format!(
                "canonical={}, placeholder={:?}",
                canonical_name, placeholder_name
            ),
        );

        recreate_instance_from_placeholder(
            db,
            canonical_name,
            session_id,
            placeholder_data.as_ref(),
        );

        // Reset last_stop on resume
        let now = now_epoch_i64();
        let mut resume_updates = serde_json::Map::new();
        resume_updates.insert("last_stop".into(), serde_json::json!(now));

        let mut ownership_migrated = true;
        if let Some(ref ph_name) = placeholder_name
            && ph_name != canonical_name
        {
            hand_over_launch_messages(db, placeholder_data.as_ref(), canonical_name)?;
            let migrated = migrate_placeholder_notify(db, ph_name, canonical_name);

            if is_true_launch_placeholder(placeholder_data.as_ref()) {
                // Path 1a: True placeholder merge
                if let Some(ref ph_data) = placeholder_data {
                    if let Some(ref tag) = ph_data.tag {
                        resume_updates.insert("tag".into(), serde_json::json!(tag));
                    }
                    if ph_data.background != 0 {
                        resume_updates
                            .insert("background".into(), serde_json::json!(ph_data.background));
                    }
                    if let Some(ref args) = ph_data.launch_args {
                        resume_updates.insert("launch_args".into(), serde_json::json!(args));
                    }
                    // Reset status_context for ready event
                    if std::env::var("HCOM_LAUNCHED").as_deref() == Ok("1") {
                        resume_updates.insert("status_context".into(), serde_json::json!("new"));
                    }
                }

                // Without notify migration the placeholder is kept and still owns
                // its PID, so only a failed runtime-state migration blocks the bind.
                if migrated {
                    ownership_migrated = delete_true_placeholder_if_migrated(
                        db,
                        ph_name,
                        canonical_name,
                        placeholder_data.as_ref(),
                    );
                }
            } else {
                // Path 1b: Session switch — retire the real old identity. Unlike a true
                // launch placeholder (deletion above stays gated on endpoint migration),
                // this is a live old identity: retire it regardless of migration outcome,
                // else a migrate failure leaves a duplicate active/listening row and a
                // stale session binding. Endpoints may remain imperfect on the old name,
                // but the delivery loop re-registers under the canonical name.
                if !migrated {
                    crate::log::log_info(
                        "binding",
                        "bind_canonical.session_switch_migrate_failed",
                        &format!("endpoints may remain on {ph_name}; retiring identity anyway"),
                    );
                }
                ownership_migrated = retire_switched_identity(
                    db,
                    ph_name,
                    canonical_name,
                    placeholder_data.as_ref(),
                );
            }
        }

        db.update_instance_fields(canonical_name, &resume_updates)?;

        if !ownership_migrated {
            anyhow::bail!("placeholder runtime state was not migrated");
        }
        if let Some(pid) = process_id {
            db.set_process_binding(pid, session_id, canonical_name)?;
        }

        return Ok(Some(canonical_name.clone()));
    }

    // Path 2: session_bindings CASCADE'd on delete — recover canonical name from life.stopped
    if canonical.is_none()
        && let Ok(Some((stopped_name, stopped_event))) =
            db.find_stopped_event_by_session_id(session_id)
    {
        crate::log::log_info(
            "binding",
            "bind_session_to_process.restore_stopped",
            &format!("stopped_name={stopped_name}, session_id={session_id}"),
        );
        let row_is_gone = db.get_instance_full(&stopped_name)?.is_none();
        recreate_instance_from_placeholder(
            db,
            &stopped_name,
            session_id,
            placeholder_data.as_ref(),
        );
        if row_is_gone {
            // A new row starts at the event this process was launched at, which
            // would deliver messages this conversation has already read.
            db.conn().execute(
                "UPDATE instances SET last_event_id = COALESCE(
                    (SELECT json_extract(data, '$.snapshot.last_event_id') FROM events
                      WHERE id = ?1
                        AND json_extract(data, '$.snapshot.last_event_id') BETWEEN 0 AND ?1),
                    last_event_id)
                 WHERE name = ?2",
                rusqlite::params![stopped_event, stopped_name],
            )?;
        }
        // Without a live placeholder there is nothing to restore into (e.g. the
        // instance was stopped while its process kept running). Binding anyway
        // would point the process at a missing row and report a bogus identity.
        if db.get_instance_full(&stopped_name).ok().flatten().is_none() {
            crate::log::log_warn(
                "binding",
                "restore_stopped.no_instance",
                &format!("stopped_name={stopped_name}, session_id={session_id}"),
            );
            return Ok(None);
        }

        db.clear_session_id_from_other_instances(session_id, &stopped_name)?;
        let mut updates = serde_json::Map::new();
        updates.insert("session_id".into(), serde_json::json!(session_id));
        db.update_instance_fields(&stopped_name, &updates)?;
        db.rebind_session(session_id, &stopped_name)?;
        if placeholder_name.as_ref() != Some(&stopped_name) {
            hand_over_launch_messages(db, placeholder_data.as_ref(), &stopped_name)?;
        }
        let mut ownership_migrated = retire_true_placeholder_after_canonical_bind(
            db,
            placeholder_name.as_ref(),
            &stopped_name,
            placeholder_data.as_ref(),
        );
        // Session switch into a stopped identity (e.g. Pi /resume): the process now
        // belongs to stopped_name, so the identity it had must not stay listening.
        if let Some(ph_name) = placeholder_name.as_ref()
            && *ph_name != stopped_name
            && placeholder_data.is_some()
            && !is_true_launch_placeholder(placeholder_data.as_ref())
        {
            ownership_migrated =
                retire_switched_identity(db, ph_name, &stopped_name, placeholder_data.as_ref());
        }

        if !ownership_migrated {
            anyhow::bail!("placeholder runtime state was not migrated");
        }
        if let Some(pid) = process_id {
            db.set_process_binding(pid, session_id, &stopped_name)?;
        }
        // `hcom r` has already done this for the row it starts. The latest stop
        // of a reused name can belong to another conversation.
        if placeholder_name.as_ref() != Some(&stopped_name)
            && latest_stop_event(db, &stopped_name)? == Some(stopped_event)
            && let Err(e) =
                crate::db::subscriptions::restore_stopped_subscriptions(db, &stopped_name)
        {
            crate::log::log_warn(
                "binding",
                "restore_stopped.subscriptions_failed",
                &format!("stopped_name={stopped_name} err={e}"),
            );
        }

        return Ok(Some(stopped_name));
    }

    // Path 3a: the process was running another conversation.
    if change == SessionChange::NewConversation
        && let Some(ref old) = placeholder_data
        && let Some(pid) = process_id
        && let Some(old_session_id) = session_left_behind(db, session_id, process_id)?
    {
        anyhow::ensure!(name_lock.is_some(), "process binding changed during bind");
        return start_new_conversation(db, old, &old_session_id, session_id, pid).map(Some);
    }

    // Path 3b: first bind, or the same conversation under a new id.
    if let Some(ref ph_name) = placeholder_name {
        crate::log::log_info(
            "binding",
            "bind_session_to_process.bind_placeholder",
            &format!("placeholder={}, session_id={}", ph_name, session_id),
        );

        db.clear_session_id_from_other_instances(session_id, ph_name)?;

        let mut updates = serde_json::Map::new();
        updates.insert("session_id".into(), serde_json::json!(session_id));
        db.update_instance_fields(ph_name, &updates)?;

        db.rebind_session(session_id, ph_name)?;
        if let Some(pid) = process_id {
            db.set_process_binding(pid, session_id, ph_name)?;
        }

        return Ok(Some(ph_name.clone()));
    }

    crate::log::log_info("binding", "bind_session_to_process.return_none", "");
    Ok(None)
}

/// The name lock, when this bind may have to create a name: for a new
/// conversation, or for a process with no identity whose caller wants one.
fn name_lock_for_bind(
    db: &HcomDb,
    session_id: &str,
    process_id: Option<&str>,
    change: SessionChange,
    create_if_unbound: bool,
) -> anyhow::Result<Option<std::fs::File>> {
    if change == SessionChange::NewConversation
        && !session_id.is_empty()
        && session_left_behind(db, session_id, process_id)?.is_some()
    {
        return crate::instance_names::acquire_name_generation_lock(db).map(Some);
    }
    let bound = match process_id {
        Some(pid) => db.get_process_binding(pid)?.is_some(),
        None => false,
    };
    if create_if_unbound && !bound {
        return crate::instance_names::acquire_name_generation_lock(db).map(Some);
    }
    Ok(None)
}

/// Bind a session without allowing a hook from one tool to adopt another
/// tool's process, live session, or stopped-session identity.
///
/// The ownership checks and the existing binding operation share one SQLite
/// transaction. A disagreement therefore rolls back any mutation performed by
/// `bind_session_to_process`, including placeholder retirement and rebinding.
///
/// `create_if_unbound` is the session-start bind: with nothing to bind, a new
/// identity is created. Without it (a lazy bind from a later hook) only a
/// process that is still attached binds. `hcom stop` drops the process binding,
/// and checking it in this transaction keeps a stop that commits first from
/// being undone by a hook already in flight.
pub fn bind_session_to_process_for_tool(
    db: &HcomDb,
    session_id: &str,
    process_id: Option<&str>,
    expected_tool: &str,
    change: SessionChange,
    create_if_unbound: bool,
) -> ToolCheckedBind {
    // Taken before the write transaction, in the order a launch takes them.
    let name_lock = match name_lock_for_bind(db, session_id, process_id, change, create_if_unbound)
    {
        Ok(lock) => lock,
        Err(error) => {
            crate::log::log_error(
                "binding",
                "bind_for_tool.name_lock",
                &format!("session_id={session_id} expected_tool={expected_tool} err={error}"),
            );
            return ToolCheckedBind::Rejected;
        }
    };
    let transaction = match rusqlite::Transaction::new_unchecked(
        db.conn(),
        rusqlite::TransactionBehavior::Immediate,
    ) {
        Ok(transaction) => transaction,
        Err(error) => {
            crate::log::log_error(
                "binding",
                "bind_for_tool.transaction",
                &format!("session_id={session_id} expected_tool={expected_tool} err={error}"),
            );
            return ToolCheckedBind::Rejected;
        }
    };

    let owner_matches = |kind: &str, name: &str, tool: Option<&str>| {
        if tool == Some(expected_tool) {
            return true;
        }
        crate::log::log_warn(
            "binding",
            "bind_for_tool.owner_rejected",
            &format!(
                "kind={kind} instance={name} actual_tool={tool:?} expected_tool={expected_tool} session_id={session_id} process_id={process_id:?}"
            ),
        );
        false
    };

    if let Some(pid) = process_id {
        match db.get_process_binding(pid) {
            Ok(Some(name)) => {
                let tool = db
                    .get_instance_full(&name)
                    .ok()
                    .flatten()
                    .map(|row| row.tool);
                if !owner_matches("process", &name, tool.as_deref()) {
                    return ToolCheckedBind::Rejected;
                }
            }
            Ok(None) if !create_if_unbound => {
                crate::log::log_info(
                    "binding",
                    "bind_for_tool.process_detached",
                    &format!(
                        "session_id={session_id} process_id={pid} expected_tool={expected_tool}"
                    ),
                );
                return ToolCheckedBind::Unbound;
            }
            Ok(None) => {}
            Err(error) => {
                crate::log::log_error(
                    "binding",
                    "bind_for_tool.process_owner",
                    &format!("process_id={pid} err={error}"),
                );
                return ToolCheckedBind::Rejected;
            }
        }
    }

    let session_owner = match db.get_session_binding(session_id) {
        Ok(owner) => owner,
        Err(error) => {
            crate::log::log_error(
                "binding",
                "bind_for_tool.session_owner",
                &format!("session_id={session_id} err={error}"),
            );
            return ToolCheckedBind::Rejected;
        }
    };
    if let Some(ref name) = session_owner {
        let tool = db
            .get_instance_full(name)
            .ok()
            .flatten()
            .map(|row| row.tool);
        if !owner_matches("session", name, tool.as_deref()) {
            return ToolCheckedBind::Rejected;
        }
    } else {
        match db.find_stopped_instance_by_session_id(session_id) {
            Ok(Some(name)) => {
                let tool = db
                    .conn()
                    .query_row(
                        "SELECT json_extract(data, '$.snapshot.tool') FROM events
                         WHERE type = 'life'
                           AND instance = ?1
                           AND json_extract(data, '$.action') = 'stopped'
                           AND json_extract(data, '$.snapshot.session_id') = ?2
                         ORDER BY id DESC LIMIT 1",
                        rusqlite::params![name, session_id],
                        |row| row.get::<_, Option<String>>(0),
                    )
                    .ok()
                    .flatten();
                if !owner_matches("stopped_session", &name, tool.as_deref()) {
                    return ToolCheckedBind::Rejected;
                }
            }
            Ok(None) => {}
            Err(error) => {
                crate::log::log_error(
                    "binding",
                    "bind_for_tool.stopped_owner",
                    &format!("session_id={session_id} err={error}"),
                );
                return ToolCheckedBind::Rejected;
            }
        }
    }

    // A failed migration must not fall through to orphan creation: reject so
    // the transaction drops and ownership stays where it was.
    let bound =
        match bind_session_to_process_checked(db, session_id, process_id, change, &name_lock) {
            Ok(Some(name)) => Some(name),
            Ok(None) if create_if_unbound && name_lock.is_some() => {
                match crate::instance_names::allocate_unreserved_name(db) {
                    Ok(name) => initialize_orphaned_identity(
                        db,
                        name,
                        session_id,
                        process_id,
                        expected_tool,
                    ),
                    Err(error) => {
                        crate::log::log_error("binding", "bind_for_tool.name", &error.to_string());
                        return ToolCheckedBind::Rejected;
                    }
                }
            }
            Ok(None) => None,
            Err(_) => return ToolCheckedBind::Rejected,
        };
    if let Some(ref name) = bound {
        let tool = db
            .get_instance_full(name)
            .ok()
            .flatten()
            .map(|row| row.tool);
        if !owner_matches("bound", name, tool.as_deref()) {
            return ToolCheckedBind::Rejected;
        }
    }

    if let Err(error) = transaction.commit() {
        crate::log::log_error(
            "binding",
            "bind_for_tool.commit",
            &format!("session_id={session_id} expected_tool={expected_tool} err={error}"),
        );
        return ToolCheckedBind::Rejected;
    }

    match bound {
        Some(name) => ToolCheckedBind::Bound(name),
        None => ToolCheckedBind::Unbound,
    }
}

/// Rebind process/session after soft-finalize cleared bindings but left the
/// instance row (typically inactive). Used when `bind_session_to_process` finds
/// no process binding, but the caller still knows the instance name via
/// `HCOM_INSTANCE_NAME` in a live OMP process.
pub fn recover_process_binding_for_instance(
    db: &HcomDb,
    instance_name: &str,
    session_id: &str,
    process_id: &str,
) -> Option<String> {
    if instance_name.is_empty() || session_id.is_empty() || process_id.is_empty() {
        return None;
    }

    let instance = db.get_instance_full(instance_name).ok().flatten()?;

    if instance.tool != "omp" {
        return None;
    }
    if instance.status != ST_INACTIVE {
        return None;
    }

    if let Err(e) = db.clear_session_id_from_other_instances(session_id, instance_name) {
        crate::log::log_error("binding", "recover.clear_session", &format!("{e}"));
        return None;
    }

    let mut updates = serde_json::Map::new();
    updates.insert("session_id".into(), serde_json::json!(session_id));
    if let Err(e) = db.update_instance_fields(instance_name, &updates) {
        crate::log::log_error("binding", "recover.update_session_id", &format!("{e}"));
        return None;
    }

    if let Err(e) = db.rebind_session(session_id, instance_name) {
        crate::log::log_error("binding", "recover.rebind_session", &format!("{e}"));
        return None;
    }
    if let Err(e) = db.set_process_binding(process_id, session_id, instance_name) {
        crate::log::log_error("binding", "recover.set_process_binding", &format!("{e}"));
        return None;
    }

    crate::log::log_info(
        "binding",
        "recover_process_binding_for_instance",
        &format!(
            "instance={} session_id={} process_id={}",
            instance_name, session_id, process_id
        ),
    );
    Some(instance_name.to_string())
}

/// Initialize the DB row and default bindings for an instance identity.
///
/// This is the shared setup path used by launch, resume, and orphan recovery.
#[allow(clippy::too_many_arguments)]
pub fn initialize_instance_in_position_file(
    db: &HcomDb,
    instance_name: &str,
    session_id: Option<&str>,
    parent_session_id: Option<&str>,
    parent_name: Option<&str>,
    agent_id: Option<&str>,
    transcript_path: Option<&str>,
    tool: Option<&str>,
    background: bool,
    tag: Option<&str>,
    wait_timeout: Option<i64>,
    subagent_timeout: Option<i64>,
    hints: Option<&str>,
    cwd_override: Option<&str>,
) -> bool {
    let cwd = cwd_override.map(|s| s.to_string()).unwrap_or_else(|| {
        std::env::current_dir()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_default()
    });
    let is_launched = std::env::var("HCOM_LAUNCHED").as_deref() == Ok("1");

    match db.get_instance_full(instance_name) {
        Ok(Some(existing)) => {
            let mut updates = serde_json::Map::new();
            updates.insert("directory".into(), serde_json::json!(cwd));

            if let Some(sid) = session_id {
                updates.insert("session_id".into(), serde_json::json!(sid));
            }
            if let Some(psid) = parent_session_id {
                updates.insert("parent_session_id".into(), serde_json::json!(psid));
            }
            if let Some(pn) = parent_name {
                updates.insert("parent_name".into(), serde_json::json!(pn));
            }
            if let Some(aid) = agent_id {
                updates.insert("agent_id".into(), serde_json::json!(aid));
            }
            if let Some(tp) = transcript_path {
                updates.insert("transcript_path".into(), serde_json::json!(tp));
            }
            if let Some(t) = tool {
                updates.insert("tool".into(), serde_json::json!(t));
            }
            if let Some(t) = tag {
                updates.insert("tag".into(), serde_json::json!(t));
            }
            if background {
                updates.insert("background".into(), serde_json::json!(1));
            }

            let is_true_placeholder = existing.session_id.is_none();
            let is_pending_placeholder = is_true_placeholder
                && existing.status == PLACEHOLDER_STATUS
                && existing.status_context == PLACEHOLDER_CONTEXT;
            if existing.last_event_id == 0 && is_true_placeholder {
                let current_max = db.get_last_event_id();
                let launch_event_id = std::env::var("HCOM_LAUNCH_EVENT_ID")
                    .ok()
                    .and_then(|s| s.parse::<i64>().ok());

                let eid = match launch_event_id {
                    Some(id) if id <= current_max => id,
                    _ => current_max,
                };
                updates.insert("last_event_id".into(), serde_json::json!(eid));
            }

            if is_launched {
                updates.insert("status_context".into(), serde_json::json!("new"));
            }

            if !updates.is_empty() {
                let _ = db.update_instance_fields(instance_name, &updates);
            }

            if is_pending_placeholder {
                auto_subscribe_defaults(db, instance_name, tool.unwrap_or(existing.tool.as_str()));
            }

            true
        }
        Ok(None) => {
            let now = now_epoch_f64();
            let current_max = db.get_last_event_id();
            let launch_event_id = std::env::var("HCOM_LAUNCH_EVENT_ID")
                .ok()
                .and_then(|s| s.parse::<i64>().ok());

            let initial_event_id = match launch_event_id {
                Some(id) if id <= current_max => id,
                _ => current_max,
            };

            let mut data = serde_json::Map::new();
            data.insert("name".into(), serde_json::json!(instance_name));
            data.insert("last_event_id".into(), serde_json::json!(initial_event_id));
            data.insert("directory".into(), serde_json::json!(cwd));
            data.insert("last_stop".into(), serde_json::json!(0));
            data.insert("created_at".into(), serde_json::json!(now));
            data.insert(
                "session_id".into(),
                match session_id {
                    Some(s) if !s.is_empty() => serde_json::json!(s),
                    _ => serde_json::Value::Null,
                },
            );
            data.insert("transcript_path".into(), serde_json::json!(""));
            data.insert("name_announced".into(), serde_json::json!(0));
            data.insert("tag".into(), serde_json::Value::Null);
            data.insert("status".into(), serde_json::json!(ST_INACTIVE));
            data.insert("status_time".into(), serde_json::json!(now_epoch_i64()));
            data.insert("status_context".into(), serde_json::json!("new"));
            data.insert("tool".into(), serde_json::json!(tool.unwrap_or("claude")));
            data.insert(
                "background".into(),
                serde_json::json!(if background { 1 } else { 0 }),
            );

            if let Some(t) = tag {
                data.insert("tag".into(), serde_json::json!(t));
            } else if session_id.is_some() || parent_session_id.is_some() || is_launched {
                let config_tag = crate::config::HcomConfig::load(None).tag;
                if !config_tag.is_empty() {
                    data.insert("tag".into(), serde_json::json!(config_tag));
                }
            }

            // Resolve HCOM_TIMEOUT explicitly rather than leaving the column
            // unset — the schema's DEFAULT 86400 would otherwise silently
            // mask the configured value for every non-PTY instance (issue #71).
            let effective_wait_timeout =
                wait_timeout.unwrap_or_else(crate::config::HcomConfig::effective_timeout);
            data.insert(
                "wait_timeout".into(),
                serde_json::json!(effective_wait_timeout),
            );
            if let Some(st) = subagent_timeout {
                data.insert("subagent_timeout".into(), serde_json::json!(st));
            }
            if let Some(h) = hints {
                data.insert("hints".into(), serde_json::json!(h));
            }
            if let Some(psid) = parent_session_id {
                data.insert("parent_session_id".into(), serde_json::json!(psid));
            }
            if let Some(pn) = parent_name {
                data.insert("parent_name".into(), serde_json::json!(pn));
            }
            if let Some(aid) = agent_id {
                data.insert("agent_id".into(), serde_json::json!(aid));
            }
            if let Some(tp) = transcript_path {
                data.insert("transcript_path".into(), serde_json::json!(tp));
            }

            match db.save_instance_named(instance_name, &data) {
                Ok(true) => {
                    log_created_and_auto_subscribe(
                        db,
                        instance_name,
                        is_launched,
                        parent_session_id,
                        parent_name,
                        tool.unwrap_or(""),
                    );
                    true
                }
                _ => true,
            }
        }
        Err(_) => false,
    }
}

fn log_created_and_auto_subscribe(
    db: &HcomDb,
    instance_name: &str,
    is_launched: bool,
    parent_session_id: Option<&str>,
    parent_name: Option<&str>,
    tool: &str,
) {
    let launcher = std::env::var("HCOM_LAUNCHED_BY").unwrap_or_else(|_| "unknown".to_string());
    let event_data = serde_json::json!({
        "action": "created",
        "by": launcher,
        "is_hcom_launched": is_launched,
        "is_subagent": parent_session_id.is_some(),
        "parent_name": parent_name.unwrap_or(""),
    });
    let _ = db.log_event("life", instance_name, &event_data);
    auto_subscribe_defaults(db, instance_name, tool);
}

/// Create orphaned PTY identity — called when process binding exists but session_id
/// is fresh (e.g., after /clear). Generates new name, creates instance, binds it.
pub fn create_orphaned_pty_identity(
    db: &HcomDb,
    session_id: &str,
    process_id: Option<&str>,
    tool: &str,
) -> Option<String> {
    let name = match crate::instance_names::generate_unique_name(db) {
        Ok(n) => n,
        Err(e) => {
            crate::log::log_error(
                "instances",
                "create_orphaned_pty_identity.name_gen",
                &e.to_string(),
            );
            return None;
        }
    };
    initialize_orphaned_identity(db, name, session_id, process_id, tool)
}

fn initialize_orphaned_identity(
    db: &HcomDb,
    name: String,
    session_id: &str,
    process_id: Option<&str>,
    tool: &str,
) -> Option<String> {
    // Unread starts here, not at the launch event the environment still names.
    let boundary = db.get_last_event_id();
    // Same process as before /clear, so it keeps the tag it was launched with.
    let launch_tag = std::env::var("HCOM_TAG").ok().filter(|tag| !tag.is_empty());

    let success = initialize_instance_in_position_file(
        db,
        &name,
        Some(session_id),
        None,
        None,
        None,
        None,
        Some(tool),
        false,
        launch_tag.as_deref(),
        None,
        None,
        None,
        None,
    );

    if !success {
        return None;
    }
    let updates =
        serde_json::Map::from_iter([("last_event_id".into(), serde_json::json!(boundary))]);
    crate::instances::update_instance_position(db, &name, &updates);

    if let Err(e) = db.rebind_session(session_id, &name) {
        eprintln!("[hcom] warn: rebind_session failed for {name}: {e}");
    }
    if let Some(pid) = process_id
        && let Err(e) = db.set_process_binding(pid, session_id, &name)
    {
        eprintln!("[hcom] warn: set_process_binding failed for {name}: {e}");
    }

    Some(name)
}

/// Resolve instance name for a process_id via process_bindings.
pub fn resolve_process_binding(db: &HcomDb, process_id: Option<&str>) -> Option<String> {
    let pid = process_id?;
    db.get_process_binding(pid).ok()?
}

/// Resolve the instance this launched process is attached to. A session alone
/// never selects an instance: stopped or plain tool processes share sessions
/// with live agents. An incoming session bound elsewhere rejects the hook.
pub fn resolve_instance_from_binding(
    db: &HcomDb,
    session_id: Option<&str>,
    process_id: Option<&str>,
) -> Option<InstanceRow> {
    let name = db.get_process_binding(process_id?).ok()??;
    if let Some(sid) = session_id.filter(|s| !s.is_empty())
        && db
            .get_session_binding(sid)
            .ok()?
            .is_some_and(|owner| owner != name)
    {
        return None;
    }
    db.get_instance_full(&name).ok()?
}

/// Auto-subscribe instance to default event subscriptions from config.
/// Called during instance creation.
fn auto_subscribe_eligible(tool: &str) -> bool {
    tool.parse::<crate::tool::Tool>()
        .is_ok_and(|tool| tool.spec().released)
}

fn auto_subscribe_defaults(db: &HcomDb, instance_name: &str, tool: &str) {
    if !auto_subscribe_eligible(tool) {
        return;
    }

    let _ = db.cleanup_subscriptions(instance_name);
    let _ = db.cleanup_thread_memberships_for_name_reuse(instance_name);
    let config = crate::config::HcomConfig::load(None);
    if config.auto_subscribe.is_empty() {
        return;
    }

    use std::collections::HashMap;

    let preset_to_flags: HashMap<&str, Vec<(&str, &str)>> = HashMap::from([
        ("collision", vec![("collision", "1")]),
        ("created", vec![("action", "created")]),
        ("stopped", vec![("action", "stopped")]),
        ("blocked", vec![("status", "blocked")]),
    ]);

    for preset in config
        .auto_subscribe
        .split(',')
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
    {
        if let Some(flag_pairs) = preset_to_flags.get(preset) {
            let mut filters: HashMap<String, Vec<String>> = HashMap::new();
            for (key, val) in flag_pairs {
                filters
                    .entry(key.to_string())
                    .or_default()
                    .push(val.to_string());
            }
            let _ = crate::db::subscriptions::create_filter_subscription(
                db,
                &filters,
                &[],
                instance_name,
                false,
                None,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serial_test::serial;
    use std::path::PathBuf;

    use crate::hooks::test_helpers::EnvVarGuard;

    fn setup_test_db() -> (HcomDb, PathBuf) {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(0);

        let temp_dir = std::env::temp_dir();
        let test_id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let db_path = temp_dir.join(format!(
            "test_instance_binding_{}_{}.db",
            std::process::id(),
            test_id
        ));

        let db = HcomDb::open_at(&db_path).unwrap();
        (db, db_path)
    }

    fn cleanup(path: PathBuf) {
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(path.with_extension("db-wal"));
        let _ = std::fs::remove_file(path.with_extension("db-shm"));
    }

    #[test]
    fn auto_subscribe_eligibility_follows_released_specs() {
        assert!(auto_subscribe_eligible("pi"));
        assert!(auto_subscribe_eligible("kimi"));
        assert!(!auto_subscribe_eligible("adhoc"));
        assert!(!auto_subscribe_eligible("unknown"));
    }

    #[test]
    fn test_persist_terminal_launch_context_stores_presets_in_launch_context() {
        let (db, path) = setup_test_db();
        db.conn()
            .execute(
                "INSERT INTO instances (name, tool, created_at) VALUES (?1, ?2, ?3)",
                rusqlite::params!["luna", "codex", 1.0f64],
            )
            .unwrap();

        db.store_launch_context("luna", r#"{"pid_identity":"spawn-1"}"#)
            .unwrap();
        db.with_write_scope(|| {
            persist_terminal_launch_context(
                &db,
                "luna",
                Some("kitty"),
                "kitty-tab",
                Some("proc-1"),
            );
            Ok(())
        })
        .unwrap();

        let row = db.get_instance_full("luna").unwrap().unwrap();
        let ctx: serde_json::Value =
            serde_json::from_str(row.launch_context.as_deref().unwrap_or("{}")).unwrap();

        assert_eq!(ctx["pid_identity"], "spawn-1");
        assert_eq!(
            ctx.get("terminal_preset_effective")
                .and_then(|v| v.as_str()),
            Some("kitty-tab")
        );
        assert_eq!(
            ctx.get("terminal_preset").and_then(|v| v.as_str()),
            Some("kitty-tab")
        );
        assert_eq!(
            ctx.get("terminal_preset_requested")
                .and_then(|v| v.as_str()),
            Some("kitty")
        );
        assert_eq!(
            ctx.get("process_id").and_then(|v| v.as_str()),
            Some("proc-1")
        );

        cleanup(path);
    }

    #[test]
    #[serial]
    fn test_capture_context_records_launched_preset() {
        // capture_context tags the launch with HCOM_LAUNCHED_PRESET so later
        // child agents launched from inside this pane can inherit the preset.
        // Running tests inside a herdr session would otherwise leak
        // HERDR_PANE_ID into the captured context, so explicitly clear the
        // herdr-related identity vars before exercising the capture path.
        crate::config::Config::init();
        let _preset = EnvVarGuard::set("HCOM_LAUNCHED_PRESET", "herdr");
        let _herdr_pane = EnvVarGuard::set("HERDR_PANE_ID", "");
        let _herdr_socket = EnvVarGuard::set("HERDR_SOCKET_PATH", "");
        let _herdr_env = EnvVarGuard::set("HERDR_ENV", "");
        let _process_id = EnvVarGuard::set("HCOM_PROCESS_ID", "");

        let ctx = capture_context();

        assert_eq!(
            ctx.get("terminal_preset_effective")
                .and_then(|v| v.as_str()),
            Some("herdr")
        );
        assert!(
            ctx.get("pane_id").is_none(),
            "pane_id should be absent when HERDR_PANE_ID isn't set"
        );
    }

    #[test]
    #[serial]
    fn test_capture_and_store_launch_context_preserves_terminal_metadata() {
        // Preserve only the fields we can't recapture from hook env:
        // pane_id, terminal_id, kitty_listen_on, process_id, and the resolved
        // terminal preset name.
        let (db, path) = setup_test_db();
        db.conn()
            .execute(
                "INSERT INTO instances (name, tool, created_at, launch_context) VALUES (?1, ?2, ?3, ?4)",
                rusqlite::params![
                    "luna",
                    "claude",
                    1.0f64,
                    r#"{"terminal_preset_effective":"herdr","pane_id":"p_7","process_id":"proc-1","pid_identity":"spawn-1"}"#
                ],
            )
            .unwrap();
        let _preset = EnvVarGuard::set("HCOM_LAUNCHED_PRESET", "");
        let _process_id = EnvVarGuard::set("HCOM_PROCESS_ID", "");

        capture_and_store_launch_context(&db, "luna");

        let row = db.get_instance_full("luna").unwrap().unwrap();
        assert_eq!(row.terminal_preset_effective.as_deref(), Some("herdr"));
        let ctx: serde_json::Value =
            serde_json::from_str(row.launch_context.as_deref().unwrap_or("{}")).unwrap();
        assert_eq!(
            ctx.get("terminal_preset_effective")
                .and_then(|v| v.as_str()),
            Some("herdr")
        );
        assert_eq!(ctx.get("pane_id").and_then(|v| v.as_str()), Some("p_7"));
        assert_eq!(
            ctx.get("process_id").and_then(|v| v.as_str()),
            Some("proc-1")
        );
        assert_eq!(
            ctx.get("pid_identity").and_then(|v| v.as_str()),
            Some("spawn-1")
        );

        cleanup(path);
    }

    /// The PID namespace stored beside `pid_identity` was observed by whoever
    /// recorded the PID; a hook re-capturing the context can't observe it again
    /// and must carry it over unchanged, like the identity itself.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    #[serial]
    fn test_capture_and_store_launch_context_preserves_pid_namespace() {
        let (db, path) = setup_test_db();
        db.conn()
            .execute(
                "INSERT INTO instances (name, tool, created_at, launch_context) VALUES (?1, ?2, ?3, ?4)",
                rusqlite::params![
                    "luna",
                    "codex",
                    1.0f64,
                    r#"{"pid_identity":"spawn-1","pid_namespace":"pid:[1]"}"#
                ],
            )
            .unwrap();
        let _preset = EnvVarGuard::set("HCOM_LAUNCHED_PRESET", "");
        let _process_id = EnvVarGuard::set("HCOM_PROCESS_ID", "");

        capture_and_store_launch_context(&db, "luna");

        let row = db.get_instance_full("luna").unwrap().unwrap();
        let ctx: serde_json::Value =
            serde_json::from_str(row.launch_context.as_deref().unwrap_or("{}")).unwrap();
        assert_eq!(
            ctx.get("pid_identity").and_then(|v| v.as_str()),
            Some("spawn-1")
        );
        assert_eq!(
            ctx.get("pid_namespace").and_then(|v| v.as_str()),
            Some("pid:[1]")
        );

        cleanup(path);
    }

    #[test]
    #[serial]
    fn test_bind_session_path2_placeholder() {
        crate::config::Config::init();
        let (db, path) = setup_test_db();
        let now = now_epoch_i64();

        let mut data = serde_json::Map::new();
        data.insert("name".into(), serde_json::json!("luna"));
        data.insert("status".into(), serde_json::json!("pending"));
        data.insert("status_context".into(), serde_json::json!("new"));
        data.insert("created_at".into(), serde_json::json!(now));
        db.save_instance_named("luna", &data).unwrap();

        db.set_process_binding("pid-123", "", "luna").unwrap();

        let result = bind_session_to_process(&db, "sid-456", Some("pid-123"));
        assert_eq!(result, Some("luna".to_string()));

        let inst = db.get_instance_full("luna").unwrap().unwrap();
        assert_eq!(inst.session_id.as_deref(), Some("sid-456"));

        let binding = db.get_session_binding("sid-456").unwrap();
        assert_eq!(binding, Some("luna".to_string()));

        cleanup(path);
    }

    #[test]
    #[serial]
    fn test_bind_session_path1a_true_placeholder_merge() {
        crate::config::Config::init();
        let (db, path) = setup_test_db();
        let now = now_epoch_i64();

        let mut canonical_data = serde_json::Map::new();
        canonical_data.insert("name".into(), serde_json::json!("miso"));
        canonical_data.insert("session_id".into(), serde_json::json!("sid-789"));
        canonical_data.insert("created_at".into(), serde_json::json!(now));
        canonical_data.insert("status".into(), serde_json::json!("listening"));
        db.save_instance_named("miso", &canonical_data).unwrap();
        db.rebind_session("sid-789", "miso").unwrap();

        let mut ph_data = serde_json::Map::new();
        ph_data.insert("name".into(), serde_json::json!("temp"));
        ph_data.insert("tag".into(), serde_json::json!("team"));
        ph_data.insert("created_at".into(), serde_json::json!(now));
        ph_data.insert("status".into(), serde_json::json!("pending"));
        ph_data.insert("status_context".into(), serde_json::json!("new"));
        db.save_instance_named("temp", &ph_data).unwrap();

        for name in ["temp", "miso"] {
            let sub = serde_json::json!({"caller": name, "filters": {"collision": ["1"]}});
            db.kv_set(&format!("events_sub:{name}"), Some(&sub.to_string()))
                .unwrap();
        }
        db.set_process_binding("pid-123", "", "temp").unwrap();

        let result = bind_session_to_process(&db, "sid-789", Some("pid-123"));
        assert_eq!(result, Some("miso".to_string()));

        assert!(db.get_instance_full("temp").unwrap().is_none());

        assert!(db.kv_get("events_sub:temp").unwrap().is_none());
        assert!(db.kv_get("events_sub:miso").unwrap().is_some());
        let inst = db.get_instance_full("miso").unwrap().unwrap();
        assert_eq!(inst.tag.as_deref(), Some("team"));

        cleanup(path);
    }

    #[test]
    #[serial]
    fn test_bind_session_path1b_session_switch_marks_old_inactive() {
        crate::config::Config::init();
        let (db, path) = setup_test_db();
        let now = now_epoch_i64();

        let mut canonical_data = serde_json::Map::new();
        canonical_data.insert("name".into(), serde_json::json!("miso"));
        canonical_data.insert("session_id".into(), serde_json::json!("sid-789"));
        canonical_data.insert("created_at".into(), serde_json::json!(now));
        canonical_data.insert("status".into(), serde_json::json!("listening"));
        db.save_instance_named("miso", &canonical_data).unwrap();
        db.rebind_session("sid-789", "miso").unwrap();

        let mut ph_data = serde_json::Map::new();
        ph_data.insert("name".into(), serde_json::json!("temp"));
        ph_data.insert("session_id".into(), serde_json::json!("sid-old"));
        ph_data.insert("created_at".into(), serde_json::json!(now));
        ph_data.insert("status".into(), serde_json::json!("listening"));
        db.save_instance_named("temp", &ph_data).unwrap();
        db.rebind_session("sid-old", "temp").unwrap();
        db.set_process_binding("pid-123", "sid-old", "temp")
            .unwrap();

        let result = bind_session_to_process(&db, "sid-789", Some("pid-123"));
        assert_eq!(result, Some("miso".to_string()));

        let placeholder = db.get_instance_full("temp").unwrap().unwrap();
        assert_eq!(placeholder.status, ST_INACTIVE);
        assert_eq!(placeholder.status_context, "exit:session_switch");

        assert_eq!(db.get_session_binding("sid-old").unwrap(), None);
        assert_eq!(
            db.get_process_binding("pid-123").unwrap(),
            Some("miso".to_string())
        );

        cleanup(path);
    }

    #[test]
    #[serial]
    fn test_bind_session_no_match() {
        crate::config::Config::init();
        let (db, path) = setup_test_db();

        let result = bind_session_to_process(&db, "sid-999", None);
        assert_eq!(result, None);

        cleanup(path);
    }

    #[test]
    #[serial]
    fn test_create_orphaned_pty_identity_basic() {
        crate::config::Config::init();
        let (db, path) = setup_test_db();

        let result = create_orphaned_pty_identity(&db, "sess-orphan", Some("pid-orphan"), "claude");
        assert!(result.is_some(), "should create orphaned identity");

        let name = result.unwrap();
        let inst = db.get_instance_full(&name).unwrap().unwrap();
        assert_eq!(inst.session_id.as_deref(), Some("sess-orphan"));
        assert_eq!(inst.tool, "claude");

        assert_eq!(
            db.get_session_binding("sess-orphan").unwrap(),
            Some(name.clone())
        );
        assert_eq!(db.get_process_binding("pid-orphan").unwrap(), Some(name));

        cleanup(path);
    }

    #[test]
    #[serial]
    fn test_create_orphaned_pty_identity_no_process_id() {
        crate::config::Config::init();
        let (db, path) = setup_test_db();

        let result = create_orphaned_pty_identity(&db, "sess-orphan2", None, "gemini");
        assert!(result.is_some());

        let name = result.unwrap();
        let inst = db.get_instance_full(&name).unwrap().unwrap();
        assert_eq!(inst.tool, "gemini");
        assert_eq!(db.get_session_binding("sess-orphan2").unwrap(), Some(name));

        cleanup(path);
    }

    /// Register a launched instance, then stop it the way SessionEnd does on /clear.
    fn launch_then_clear(db: &HcomDb, name: &str, tag: Option<&str>, pid: &str) {
        assert!(initialize_instance_in_position_file(
            db,
            name,
            None,
            None,
            None,
            None,
            None,
            Some("claude"),
            false,
            tag,
            None,
            None,
            None,
            None,
        ));
        db.set_process_binding(pid, "", name).unwrap();
        crate::hooks::common::stop_instance(db, name, "session", "exit:clear");
        assert_eq!(db.get_process_binding(pid).unwrap(), None);
    }

    #[test]
    #[serial]
    fn test_create_orphaned_pty_identity_keeps_launch_tag() {
        crate::config::Config::init();
        let (db, path) = setup_test_db();
        let _tag = EnvVarGuard::set("HCOM_TAG", "team_a");

        launch_then_clear(&db, "luna", Some("team_a"), "pid-a");
        let name =
            create_orphaned_pty_identity(&db, "sess-after-clear", Some("pid-a"), "claude").unwrap();

        let inst = db.get_instance_full(&name).unwrap().unwrap();
        assert_eq!(inst.tag.as_deref(), Some("team_a"));
        assert_eq!(db.get_process_binding("pid-a").unwrap(), Some(name));

        cleanup(path);
    }

    #[test]
    #[serial]
    fn test_create_orphaned_pty_identity_untagged_launch_stays_untagged() {
        crate::config::Config::init();
        let (db, path) = setup_test_db();
        let _tag = EnvVarGuard::set("HCOM_TAG", "");

        launch_then_clear(&db, "luna", None, "pid-b");
        let name =
            create_orphaned_pty_identity(&db, "sess-after-clear", Some("pid-b"), "claude").unwrap();

        let inst = db.get_instance_full(&name).unwrap().unwrap();
        assert_eq!(inst.tag, None);

        cleanup(path);
    }

    #[test]
    #[serial]
    fn test_resolve_from_binding_process_binding() {
        crate::config::Config::init();
        let (db, path) = setup_test_db();
        let now = now_epoch_i64();

        let mut data = serde_json::Map::new();
        data.insert("name".into(), serde_json::json!("luna"));
        data.insert("session_id".into(), serde_json::json!("sess-1"));
        data.insert("created_at".into(), serde_json::json!(now));
        data.insert("status".into(), serde_json::json!("listening"));
        db.save_instance_named("luna", &data).unwrap();
        db.set_process_binding("pid-1", "sess-1", "luna").unwrap();

        let result = resolve_instance_from_binding(&db, None, Some("pid-1"));
        assert!(result.is_some());
        assert_eq!(result.unwrap().name, "luna");

        cleanup(path);
    }

    #[test]
    #[serial]
    fn test_resolve_from_binding_session_alone_resolves_nothing() {
        crate::config::Config::init();
        let (db, path) = setup_test_db();
        let now = now_epoch_i64();

        let mut data = serde_json::Map::new();
        data.insert("name".into(), serde_json::json!("nova"));
        data.insert("session_id".into(), serde_json::json!("sess-2"));
        data.insert("created_at".into(), serde_json::json!(now));
        data.insert("status".into(), serde_json::json!("active"));
        db.save_instance_named("nova", &data).unwrap();
        db.rebind_session("sess-2", "nova").unwrap();

        assert!(resolve_instance_from_binding(&db, Some("sess-2"), None).is_none());
        assert!(resolve_instance_from_binding(&db, Some("sess-2"), Some("stopped")).is_none());

        cleanup(path);
    }

    #[test]
    #[serial]
    fn test_resolve_from_binding_rejects_session_owned_elsewhere() {
        crate::config::Config::init();
        let (db, path) = setup_test_db();
        let now = now_epoch_i64();

        let mut d1 = serde_json::Map::new();
        d1.insert("name".into(), serde_json::json!("luna"));
        d1.insert("created_at".into(), serde_json::json!(now));
        d1.insert("status".into(), serde_json::json!("active"));
        db.save_instance_named("luna", &d1).unwrap();
        db.set_process_binding("pid-1", "", "luna").unwrap();

        let mut d2 = serde_json::Map::new();
        d2.insert("name".into(), serde_json::json!("nova"));
        d2.insert("session_id".into(), serde_json::json!("sess-2"));
        d2.insert("created_at".into(), serde_json::json!(now));
        d2.insert("status".into(), serde_json::json!("active"));
        db.save_instance_named("nova", &d2).unwrap();
        db.rebind_session("sess-2", "nova").unwrap();

        assert!(resolve_instance_from_binding(&db, Some("sess-2"), Some("pid-1")).is_none());
        let unbound = resolve_instance_from_binding(&db, Some("sess-new"), Some("pid-1"));
        assert_eq!(unbound.unwrap().name, "luna");

        cleanup(path);
    }

    #[test]
    #[serial]
    fn test_resolve_from_binding_process_binding_instance_deleted() {
        crate::config::Config::init();
        let (db, path) = setup_test_db();

        db.set_process_binding("pid-ghost", "", "ghost").unwrap();

        let result = resolve_instance_from_binding(&db, None, Some("pid-ghost"));
        assert!(result.is_none());

        cleanup(path);
    }

    #[test]
    #[serial]
    fn test_resolve_from_binding_no_match() {
        crate::config::Config::init();
        let (db, path) = setup_test_db();

        let result = resolve_instance_from_binding(&db, Some("nonexistent"), Some("nope"));
        assert!(result.is_none());

        cleanup(path);
    }

    #[test]
    #[serial]
    fn test_session_binding_cascade_on_instance_delete() {
        crate::config::Config::init();
        let (db, path) = setup_test_db();
        let now = now_epoch_i64();

        let mut data = serde_json::Map::new();
        data.insert("name".into(), serde_json::json!("luna"));
        data.insert("session_id".into(), serde_json::json!("sess-1"));
        data.insert("created_at".into(), serde_json::json!(now));
        data.insert("status".into(), serde_json::json!("active"));
        db.save_instance_named("luna", &data).unwrap();
        db.rebind_session("sess-1", "luna").unwrap();

        assert_eq!(
            db.get_session_binding("sess-1").unwrap(),
            Some("luna".to_string())
        );

        db.delete_instance("luna").unwrap();
        assert_eq!(db.get_session_binding("sess-1").unwrap(), None);

        cleanup(path);
    }

    #[test]
    #[serial]
    fn test_bind_session_restores_deleted_canonical_from_placeholder() {
        crate::config::Config::init();
        let (db, path) = setup_test_db();
        let now = now_epoch_i64();

        let mut canonical_data = serde_json::Map::new();
        canonical_data.insert("name".into(), serde_json::json!("miso"));
        canonical_data.insert("session_id".into(), serde_json::json!("sid-resume"));
        canonical_data.insert("tool".into(), serde_json::json!("antigravity"));
        canonical_data.insert("created_at".into(), serde_json::json!(now));
        canonical_data.insert("status".into(), serde_json::json!("listening"));
        db.save_instance_named("miso", &canonical_data).unwrap();
        db.rebind_session("sid-resume", "miso").unwrap();

        let mut ph_data = serde_json::Map::new();
        ph_data.insert("name".into(), serde_json::json!("nova"));
        ph_data.insert("tool".into(), serde_json::json!("antigravity"));
        ph_data.insert("tag".into(), serde_json::json!("work"));
        ph_data.insert("created_at".into(), serde_json::json!(now));
        ph_data.insert("status".into(), serde_json::json!("pending"));
        ph_data.insert("status_context".into(), serde_json::json!("new"));
        db.save_instance_named("nova", &ph_data).unwrap();
        db.set_process_binding("pid-agy", "", "nova").unwrap();

        let snapshot = serde_json::json!({
            "session_id": "sid-resume",
            "tool": "antigravity",
            "tag": "work",
        });
        db.log_life_event("miso", "stopped", "test", "exit", Some(snapshot))
            .unwrap();

        db.delete_instance("miso").unwrap();
        assert!(db.get_instance_full("miso").unwrap().is_none());
        assert_eq!(db.get_session_binding("sid-resume").unwrap(), None);

        let result = bind_session_to_process(&db, "sid-resume", Some("pid-agy"));
        assert_eq!(result, Some("miso".to_string()));

        let restored = db.get_instance_full("miso").unwrap().unwrap();
        assert_eq!(restored.session_id.as_deref(), Some("sid-resume"));
        assert_eq!(restored.tool, "antigravity");
        assert_eq!(restored.tag.as_deref(), Some("work"));
        assert!(db.get_instance_full("nova").unwrap().is_none());

        cleanup(path);
    }

    #[test]
    #[serial]
    fn test_bind_session_restore_stopped_deletes_true_placeholder() {
        crate::config::Config::init();
        let (db, path) = setup_test_db();
        let now = now_epoch_i64();

        let mut fano_data = serde_json::Map::new();
        fano_data.insert("name".into(), serde_json::json!("fano"));
        fano_data.insert("tool".into(), serde_json::json!("opencode"));
        fano_data.insert("created_at".into(), serde_json::json!(now));
        fano_data.insert("status".into(), serde_json::json!("inactive"));
        db.save_instance_named("fano", &fano_data).unwrap();

        let snapshot = serde_json::json!({
            "session_id": "ses-opencode-1",
            "tool": "opencode",
        });
        db.log_life_event("fano", "stopped", "test", "exit", Some(snapshot))
            .unwrap();

        let mut mozi_data = serde_json::Map::new();
        mozi_data.insert("name".into(), serde_json::json!("mozi"));
        mozi_data.insert("tool".into(), serde_json::json!("opencode"));
        mozi_data.insert("created_at".into(), serde_json::json!(now));
        mozi_data.insert("status".into(), serde_json::json!("pending"));
        mozi_data.insert("status_context".into(), serde_json::json!("new"));
        db.save_instance_named("mozi", &mozi_data).unwrap();
        db.set_process_binding("pid-oc", "", "mozi").unwrap();

        db.upsert_notify_endpoint("mozi", "pty", 55_568).unwrap();
        db.upsert_notify_endpoint("fano", "plugin", 58_898).unwrap();

        let result = bind_session_to_process(&db, "ses-opencode-1", Some("pid-oc"));
        assert_eq!(result, Some("fano".to_string()));

        assert!(db.get_instance_full("mozi").unwrap().is_none());
        let fano = db.get_instance_full("fano").unwrap().unwrap();
        assert_eq!(fano.session_id.as_deref(), Some("ses-opencode-1"));
        assert_eq!(
            db.get_session_binding("ses-opencode-1").unwrap(),
            Some("fano".to_string())
        );
        assert_eq!(
            db.get_process_binding("pid-oc").unwrap(),
            Some("fano".to_string())
        );

        cleanup(path);
    }

    /// A stopped instance whose process lost its binding has no row to restore
    /// into: binding must fail rather than point the process at a missing row.
    #[test]
    #[serial]
    fn test_restore_stopped_without_placeholder_does_not_bind() {
        crate::config::Config::init();
        let (db, path) = setup_test_db();

        let snapshot = serde_json::json!({"session_id": "ses-pi-1", "tool": "pi"});
        db.log_life_event("miro", "stopped", "session", "exit:reload", Some(snapshot))
            .unwrap();

        let result = bind_session_to_process(&db, "ses-pi-1", Some("pid-pi"));
        assert_eq!(result, None);
        assert!(db.get_instance_full("miro").unwrap().is_none());
        assert_eq!(db.get_session_binding("ses-pi-1").unwrap(), None);
        assert_eq!(db.get_process_binding("pid-pi").unwrap(), None);

        cleanup(path);
    }

    /// A live process resuming another agent's stopped session takes that identity;
    /// its previous identity is retired instead of left listening without a process.
    #[test]
    #[serial]
    fn test_restore_stopped_retires_switched_live_identity() {
        crate::config::Config::init();
        let (db, path) = setup_test_db();
        let now = now_epoch_i64();

        let mut nene = serde_json::Map::new();
        nene.insert("name".into(), serde_json::json!("nene"));
        nene.insert("tool".into(), serde_json::json!("pi"));
        nene.insert("session_id".into(), serde_json::json!("ses-nene"));
        nene.insert("created_at".into(), serde_json::json!(now));
        nene.insert("status".into(), serde_json::json!("listening"));
        db.save_instance_named("nene", &nene).unwrap();
        let live_pid = std::process::id();
        db.update_instance_pid("nene", live_pid).unwrap();
        db.rebind_session("ses-nene", "nene").unwrap();
        db.set_process_binding("pid-pi", "ses-nene", "nene")
            .unwrap();

        let snapshot = serde_json::json!({"session_id": "ses-zumi", "tool": "pi"});
        db.log_life_event("zumi", "stopped", "session", "exit:closed", Some(snapshot))
            .unwrap();

        let result = bind_session_to_process(&db, "ses-zumi", Some("pid-pi"));
        assert_eq!(result, Some("zumi".to_string()));
        assert_eq!(
            db.get_process_binding("pid-pi").unwrap(),
            Some("zumi".to_string())
        );
        assert_eq!(
            db.get_session_binding("ses-zumi").unwrap(),
            Some("zumi".to_string())
        );

        let nene = db.get_instance_full("nene").unwrap().unwrap();
        assert_eq!(nene.status, ST_INACTIVE);
        assert_eq!(nene.status_context, "exit:session_switch");
        assert_eq!(db.get_session_binding("ses-nene").unwrap(), None);
        assert_eq!(nene.pid, None, "retired identity must not keep the process");
        let zumi = db.get_instance_full("zumi").unwrap().unwrap();
        assert_eq!(
            zumi.pid,
            Some(live_pid as i64),
            "new identity must stay killable"
        );

        // Resuming the previous session switches back to its original identity.
        let result = bind_session_to_process(&db, "ses-nene", Some("pid-pi"));
        assert_eq!(result, Some("nene".to_string()));
        assert_eq!(
            db.get_process_binding("pid-pi").unwrap(),
            Some("nene".to_string())
        );
        assert_eq!(
            db.get_session_binding("ses-nene").unwrap(),
            Some("nene".to_string())
        );
        assert_eq!(db.get_session_binding("ses-zumi").unwrap(), None);
        let nene = db.get_instance_full("nene").unwrap().unwrap();
        assert_eq!(nene.pid, Some(live_pid as i64));
        let zumi = db.get_instance_full("zumi").unwrap().unwrap();
        assert_eq!(zumi.status_context, "exit:session_switch");
        assert_eq!(zumi.pid, None);

        cleanup(path);
    }

    #[test]
    #[serial]
    fn test_restore_stopped_migrates_pid_and_launch_context_to_canonical() {
        crate::config::Config::init();
        let (db, path) = setup_test_db();
        let now = now_epoch_i64();

        let mut fano_data = serde_json::Map::new();
        fano_data.insert("name".into(), serde_json::json!("fano"));
        fano_data.insert("tool".into(), serde_json::json!("opencode"));
        fano_data.insert("created_at".into(), serde_json::json!(now));
        fano_data.insert("status".into(), serde_json::json!("inactive"));
        db.save_instance_named("fano", &fano_data).unwrap();
        db.log_life_event(
            "fano",
            "stopped",
            "test",
            "exit",
            Some(serde_json::json!({ "session_id": "ses-oc-pid", "tool": "opencode" })),
        )
        .unwrap();

        // Launch placeholder with the runtime state the PTY wrapper writes at spawn.
        let mut mozi_data = serde_json::Map::new();
        mozi_data.insert("name".into(), serde_json::json!("mozi"));
        mozi_data.insert("tool".into(), serde_json::json!("opencode"));
        mozi_data.insert("created_at".into(), serde_json::json!(now));
        mozi_data.insert("status".into(), serde_json::json!("pending"));
        mozi_data.insert("status_context".into(), serde_json::json!("new"));
        db.save_instance_named("mozi", &mozi_data).unwrap();
        db.set_process_binding("pid-oc", "", "mozi").unwrap();
        db.update_instance_pid_with_identity("mozi", 4242, Some("spawn-incarnation"))
            .unwrap();
        db.store_launch_context("mozi", r#"{"pane_id":"kitty-99"}"#)
            .unwrap();

        let result = bind_session_to_process(&db, "ses-oc-pid", Some("pid-oc"));
        assert_eq!(result, Some("fano".to_string()));

        // Placeholder gone; pid + launch_context now live on the canonical so the
        // restored agent stays killable and its pane closeable.
        assert!(db.get_instance_full("mozi").unwrap().is_none());
        let fano = db.get_instance_full("fano").unwrap().unwrap();
        assert_eq!(fano.pid, Some(4242));
        assert_eq!(
            db.get_instance_pid_identity("fano").unwrap().as_deref(),
            Some("spawn-incarnation")
        );
        assert!(
            fano.launch_context
                .as_deref()
                .unwrap_or_default()
                .contains("kitty-99"),
            "launch_context not migrated: {:?}",
            fano.launch_context
        );

        cleanup(path);
    }

    /// The placeholder's identity was observed by the PTY wrapper, possibly in
    /// another PID namespace than the hook binding the session: the canonical
    /// row must keep the namespace stored with it, not take the hook's.
    #[test]
    #[serial]
    fn test_restore_stopped_carries_pid_namespace_with_the_identity() {
        crate::config::Config::init();
        let (db, path) = setup_test_db();
        let now = now_epoch_i64();

        let mut fano_data = serde_json::Map::new();
        fano_data.insert("name".into(), serde_json::json!("fano"));
        fano_data.insert("tool".into(), serde_json::json!("opencode"));
        fano_data.insert("created_at".into(), serde_json::json!(now));
        fano_data.insert("status".into(), serde_json::json!("inactive"));
        db.save_instance_named("fano", &fano_data).unwrap();
        db.log_life_event(
            "fano",
            "stopped",
            "test",
            "exit",
            Some(serde_json::json!({ "session_id": "ses-oc-ns", "tool": "opencode" })),
        )
        .unwrap();

        let mut mozi_data = serde_json::Map::new();
        mozi_data.insert("name".into(), serde_json::json!("mozi"));
        mozi_data.insert("tool".into(), serde_json::json!("opencode"));
        mozi_data.insert("created_at".into(), serde_json::json!(now));
        mozi_data.insert("status".into(), serde_json::json!("pending"));
        mozi_data.insert("status_context".into(), serde_json::json!("new"));
        db.save_instance_named("mozi", &mozi_data).unwrap();
        db.set_process_binding("pid-oc-ns", "", "mozi").unwrap();
        db.update_instance_pid_with_identity_in_namespace(
            "mozi",
            4242,
            Some("spawn-incarnation"),
            Some("pid:[1]"),
        )
        .unwrap();

        let result = bind_session_to_process(&db, "ses-oc-ns", Some("pid-oc-ns"));
        assert_eq!(result, Some("fano".to_string()));

        assert_eq!(
            db.get_instance_pid_identity("fano").unwrap().as_deref(),
            Some("spawn-incarnation")
        );
        assert_eq!(
            db.get_instance_pid_namespace("fano").unwrap().as_deref(),
            Some("pid:[1]")
        );

        cleanup(path);
    }

    #[test]
    #[serial]
    fn test_tool_checked_bind_rolls_back_failed_rebind() {
        crate::config::Config::init();
        let (db, path) = setup_test_db();
        let data = serde_json::json!({"tool": "kimi", "created_at": 1.0, "status": "pending", "status_context": "new"});
        db.save_instance_named("mozi", data.as_object().unwrap())
            .unwrap();
        db.set_process_binding("pid-kimi", "", "mozi").unwrap();
        db.conn().execute_batch("CREATE TRIGGER fail_rebind BEFORE INSERT ON session_bindings BEGIN SELECT RAISE(ABORT, 'test rebind failure'); END;").unwrap();
        assert_eq!(
            bind_session_to_process_for_tool(
                &db,
                "ses-kimi",
                Some("pid-kimi"),
                "kimi",
                SessionChange::NewConversation,
                true
            ),
            ToolCheckedBind::Rejected
        );
        assert!(
            db.get_instance_full("mozi")
                .unwrap()
                .unwrap()
                .session_id
                .is_none()
        );
        assert!(db.conn().is_autocommit());
        cleanup(path);
    }

    /// A lazy bind (no `create_if_unbound`) checks the process binding inside
    /// its transaction: a process `hcom stop` detached never attaches to the
    /// session's new owner, while an attached process still binds.
    #[test]
    #[serial]
    fn test_tool_checked_lazy_bind_requires_attached_process() {
        crate::config::Config::init();
        let (db, path) = setup_test_db();
        let row = |status: &str| {
            serde_json::json!({"tool": "vibe", "created_at": 1.0, "status": status})
                .as_object()
                .unwrap()
                .clone()
        };
        // `luna` was resumed into pid-2 and owns ses-1; pid-1 was stopped.
        db.save_instance_named("luna", &row("listening")).unwrap();
        db.rebind_session("ses-1", "luna").unwrap();
        db.set_process_binding("pid-2", "ses-1", "luna").unwrap();

        assert_eq!(
            bind_session_to_process_for_tool(
                &db,
                "ses-1",
                Some("pid-1"),
                "vibe",
                SessionChange::NewConversation,
                false
            ),
            ToolCheckedBind::Unbound
        );
        assert_eq!(db.get_process_binding("pid-1").unwrap(), None);
        assert_eq!(
            db.get_process_binding("pid-2").unwrap().as_deref(),
            Some("luna")
        );
        assert!(db.conn().is_autocommit());

        db.save_instance_named("nova", &row("pending")).unwrap();
        db.set_process_binding("pid-3", "", "nova").unwrap();
        assert_eq!(
            bind_session_to_process_for_tool(
                &db,
                "ses-3",
                Some("pid-3"),
                "vibe",
                SessionChange::NewConversation,
                false
            ),
            ToolCheckedBind::Bound("nova".to_string())
        );
        assert_eq!(
            db.get_session_binding("ses-3").unwrap().as_deref(),
            Some("nova")
        );
        cleanup(path);
    }

    /// An unbound process gets a new name without waiting for the name lock
    /// inside the write transaction, and starts with nothing unread.
    #[test]
    #[serial]
    fn test_tool_checked_bind_names_an_unbound_process() {
        crate::config::Config::init();
        let (db, path) = setup_test_db();
        let _launch_event = EnvVarGuard::set("HCOM_LAUNCH_EVENT_ID", "0");
        db.log_event("message", "luna", &serde_json::json!({"text": "old"}))
            .unwrap();
        let before = db.get_last_event_id();

        let ToolCheckedBind::Bound(name) = bind_session_to_process_for_tool(
            &db,
            "ses-kimi",
            Some("pid-kimi"),
            "kimi",
            SessionChange::NewConversation,
            true,
        ) else {
            panic!("expected a new identity");
        };
        let row = db.get_instance_full(&name).unwrap().unwrap();
        assert_eq!(row.tool, "kimi");
        assert_eq!(row.session_id.as_deref(), Some("ses-kimi"));
        assert_eq!(row.last_event_id, before);
        assert_eq!(db.get_process_binding("pid-kimi").unwrap(), Some(name));
        cleanup(path);
    }

    fn listening_agent(db: &HcomDb, name: &str, session_id: &str, pid: &str) {
        let data = serde_json::json!({
            "tool": "codex", "created_at": 1.0, "status": "listening", "tag": "api",
            "directory": "/work", "session_id": session_id, "last_event_id": 0,
            "launch_args": "[\"--model\",\"x\"]", "transcript_path": "/old.jsonl",
        });
        db.save_instance_named(name, data.as_object().unwrap())
            .unwrap();
        db.update_instance_pid(name, std::process::id()).unwrap();
        db.rebind_session(session_id, name).unwrap();
        db.set_process_binding(pid, session_id, name).unwrap();
    }

    #[test]
    #[serial]
    fn test_new_session_in_a_running_process_gets_a_new_name() {
        crate::config::Config::init();
        let (db, path) = setup_test_db();
        let _launch_event = EnvVarGuard::set("HCOM_LAUNCH_EVENT_ID", "0");
        listening_agent(&db, "luna", "ses-1", "pid-1");
        db.log_event("message", "nova", &serde_json::json!({"text": "old"}))
            .unwrap();
        let before = db.get_last_event_id();
        db.advance_instance_cursor("luna", before).unwrap();
        let watch = |name: &str| {
            let key = format!("events_sub:sub-{name}");
            let sub = serde_json::json!({
                "id": format!("sub-{name}"), "caller": name, "sql": "type = 'none'",
                "created": 1.0, "last_id": 0, "once": false,
            });
            (key, sub.to_string())
        };
        let (luna_watch, sub) = watch("luna");
        db.kv_set(&luna_watch, Some(&sub)).unwrap();
        // A prompt hook of the new session can write its id on the old row first.
        let updates = serde_json::json!({"session_id": "ses-2"});
        db.update_instance_fields("luna", updates.as_object().unwrap())
            .unwrap();

        let name = bind_session_to_process(&db, "ses-2", Some("pid-1")).unwrap();
        assert_ne!(name, "luna");
        let new = db.get_instance_full(&name).unwrap().unwrap();
        assert_eq!(new.session_id.as_deref(), Some("ses-2"));
        assert_eq!(new.tag.as_deref(), Some("api"));
        assert_eq!(new.tool, "codex");
        assert_eq!(new.directory, "/work");
        assert_eq!(new.launch_args.as_deref(), Some("[\"--model\",\"x\"]"));
        assert_eq!(new.transcript_path, "");
        assert_eq!(new.name_announced, 0);
        assert_eq!(new.last_event_id, before, "old messages are not unread");
        assert_eq!(new.pid, Some(std::process::id() as i64));

        let old = db.get_instance_full("luna").unwrap().unwrap();
        assert_eq!(old.status, ST_INACTIVE);
        assert_eq!(old.pid, None);
        assert_eq!(db.get_session_binding("ses-1").unwrap(), None);
        assert!(db.kv_get(&luna_watch).unwrap().is_none());
        let (new_watch, sub) = watch(&name);
        db.kv_set(&new_watch, Some(&sub)).unwrap();

        // Back to the first conversation, whose stopped row has been cleaned up:
        // it has read what it had read. Then forward again.
        crate::hooks::common::stop_instance(&db, "luna", "system", "exit_cleanup");
        assert!(db.get_instance_full("luna").unwrap().is_none());
        let back = bind_session_to_process(&db, "ses-1", Some("pid-1"));
        assert_eq!(back.as_deref(), Some("luna"));
        let row = db.get_instance_full("luna").unwrap().unwrap();
        assert_eq!(row.last_event_id, before);
        assert!(db.kv_get(&luna_watch).unwrap().is_some(), "keeps its watch");
        assert!(db.kv_get(&new_watch).unwrap().is_none());

        let forward = bind_session_to_process(&db, "ses-2", Some("pid-1"));
        assert_eq!(forward.as_deref(), Some(name.as_str()));
        assert!(db.kv_get(&new_watch).unwrap().is_some());
        assert!(db.kv_get(&luna_watch).unwrap().is_none(), "stopped again");
        cleanup(path);
    }

    #[test]
    #[serial]
    fn test_same_conversation_under_a_new_id_keeps_its_name() {
        crate::config::Config::init();
        let (db, path) = setup_test_db();
        listening_agent(&db, "luna", "ses-1", "pid-1");
        let bound =
            bind_session_change(&db, "ses-2", Some("pid-1"), SessionChange::SameConversation);
        assert_eq!(bound.as_deref(), Some("luna"));
        let row = db.get_instance_full("luna").unwrap().unwrap();
        assert_eq!(row.session_id.as_deref(), Some("ses-2"));
        cleanup(path);
    }

    /// `hcom r` fills in the session it asks for; the tool may report another.
    #[test]
    #[serial]
    fn test_first_bind_keeps_the_launch_name() {
        crate::config::Config::init();
        let (db, path) = setup_test_db();
        listening_agent(&db, "luna", "ses-1", "pid-1");
        db.set_process_binding("pid-2", "", "luna").unwrap();
        let bound = bind_session_to_process(&db, "ses-9", Some("pid-2"));
        assert_eq!(bound.as_deref(), Some("luna"));
        cleanup(path);
    }

    /// The tool-checked bind (Kimi) runs inside a transaction; migrating the
    /// placeholder's launch_context must not need its own top-level one, or the
    /// stopped identity is abandoned for a fresh orphan.
    #[test]
    #[serial]
    fn test_tool_checked_restore_stopped_migrates_launch_context_inside_transaction() {
        crate::config::Config::init();
        let (db, path) = setup_test_db();
        let now = now_epoch_i64();

        let mut fano_data = serde_json::Map::new();
        fano_data.insert("name".into(), serde_json::json!("fano"));
        fano_data.insert("tool".into(), serde_json::json!("kimi"));
        fano_data.insert("created_at".into(), serde_json::json!(now));
        fano_data.insert("status".into(), serde_json::json!("inactive"));
        db.save_instance_named("fano", &fano_data).unwrap();
        db.log_life_event(
            "fano",
            "stopped",
            "test",
            "exit",
            Some(serde_json::json!({ "session_id": "ses-kimi", "tool": "kimi" })),
        )
        .unwrap();

        let mut mozi_data = serde_json::Map::new();
        mozi_data.insert("name".into(), serde_json::json!("mozi"));
        mozi_data.insert("tool".into(), serde_json::json!("kimi"));
        mozi_data.insert("created_at".into(), serde_json::json!(now));
        mozi_data.insert("status".into(), serde_json::json!("pending"));
        mozi_data.insert("status_context".into(), serde_json::json!("new"));
        db.save_instance_named("mozi", &mozi_data).unwrap();
        db.set_process_binding("pid-kimi", "", "mozi").unwrap();
        db.update_instance_pid_with_identity("mozi", 4242, Some("spawn-incarnation"))
            .unwrap();
        db.store_launch_context(
            "mozi",
            r#"{"pane_id":"kitty-7","terminal_preset_effective":"kitty-tab"}"#,
        )
        .unwrap();

        let result = bind_session_to_process_for_tool(
            &db,
            "ses-kimi",
            Some("pid-kimi"),
            "kimi",
            SessionChange::NewConversation,
            true,
        );
        assert_eq!(result, ToolCheckedBind::Bound("fano".to_string()));

        assert!(db.get_instance_full("mozi").unwrap().is_none());
        let fano = db.get_instance_full("fano").unwrap().unwrap();
        assert_eq!(fano.pid, Some(4242));
        assert_eq!(fano.terminal_preset_effective.as_deref(), Some("kitty-tab"));
        assert!(
            fano.launch_context
                .as_deref()
                .unwrap_or_default()
                .contains("kitty-7")
        );

        cleanup(path);
    }

    #[test]
    #[serial]
    fn test_restore_stopped_migrates_ready_promoted_placeholder_runtime_state() {
        crate::config::Config::init();
        let (db, path) = setup_test_db();
        let now = now_epoch_i64();

        let mut fano_data = serde_json::Map::new();
        fano_data.insert("name".into(), serde_json::json!("fano"));
        fano_data.insert("tool".into(), serde_json::json!("opencode"));
        fano_data.insert("created_at".into(), serde_json::json!(now));
        fano_data.insert("status".into(), serde_json::json!("inactive"));
        db.save_instance_named("fano", &fano_data).unwrap();
        db.log_life_event(
            "fano",
            "stopped",
            "test",
            "exit",
            Some(serde_json::json!({ "session_id": "ses-oc-ready", "tool": "opencode" })),
        )
        .unwrap();

        // PTY ready detection can promote the launch row before opencode-start binds
        // the session. It is still the launch placeholder and must be retired.
        let mut mozi_data = serde_json::Map::new();
        mozi_data.insert("name".into(), serde_json::json!("mozi"));
        mozi_data.insert("tool".into(), serde_json::json!("opencode"));
        mozi_data.insert("created_at".into(), serde_json::json!(now));
        mozi_data.insert("status".into(), serde_json::json!("listening"));
        mozi_data.insert("status_context".into(), serde_json::json!("start"));
        db.save_instance_named("mozi", &mozi_data).unwrap();
        db.set_process_binding("pid-oc-ready", "", "mozi").unwrap();
        db.update_instance_pid_with_identity("mozi", 4343, Some("ready-incarnation"))
            .unwrap();
        db.store_launch_context("mozi", r#"{"pane_id":"kitty-101"}"#)
            .unwrap();

        let result = bind_session_to_process(&db, "ses-oc-ready", Some("pid-oc-ready"));
        assert_eq!(result, Some("fano".to_string()));

        assert!(db.get_instance_full("mozi").unwrap().is_none());
        let fano = db.get_instance_full("fano").unwrap().unwrap();
        assert_eq!(fano.pid, Some(4343));
        assert!(
            fano.launch_context
                .as_deref()
                .unwrap_or_default()
                .contains("kitty-101"),
            "launch_context not migrated: {:?}",
            fano.launch_context
        );

        cleanup(path);
    }

    #[test]
    #[serial]
    fn test_restore_stopped_keeps_active_no_session_row() {
        crate::config::Config::init();
        let (db, path) = setup_test_db();
        let now = now_epoch_i64();

        let mut fano_data = serde_json::Map::new();
        fano_data.insert("name".into(), serde_json::json!("fano"));
        fano_data.insert("tool".into(), serde_json::json!("opencode"));
        fano_data.insert("created_at".into(), serde_json::json!(now));
        fano_data.insert("status".into(), serde_json::json!("inactive"));
        db.save_instance_named("fano", &fano_data).unwrap();
        db.log_life_event(
            "fano",
            "stopped",
            "test",
            "exit",
            Some(serde_json::json!({ "session_id": "ses-keep", "tool": "opencode" })),
        )
        .unwrap();

        // An ACTIVE row bound to the pid that happens to lack a session_id — NOT a launch
        // placeholder (status_context != "new", status active). It must not be deleted.
        let mut busy_data = serde_json::Map::new();
        busy_data.insert("name".into(), serde_json::json!("busy"));
        busy_data.insert("tool".into(), serde_json::json!("opencode"));
        busy_data.insert("created_at".into(), serde_json::json!(now));
        busy_data.insert("status".into(), serde_json::json!("active"));
        busy_data.insert("status_context".into(), serde_json::json!("tool:write"));
        db.save_instance_named("busy", &busy_data).unwrap();
        db.set_process_binding("pid-busy", "", "busy").unwrap();

        let result = bind_session_to_process(&db, "ses-keep", Some("pid-busy"));
        assert_eq!(result, Some("fano".to_string()));

        assert!(
            db.get_instance_full("busy").unwrap().is_some(),
            "active non-placeholder row must not be deleted by restore_stopped"
        );

        cleanup(path);
    }

    fn notify_endpoint_port(db: &HcomDb, instance: &str, kind: &str) -> Option<i64> {
        db.conn()
            .query_row(
                "SELECT port FROM notify_endpoints WHERE instance = ?1 AND kind = ?2",
                rusqlite::params![instance, kind],
                |row| row.get(0),
            )
            .ok()
    }

    struct MigrateNotifyFailGuard;

    impl MigrateNotifyFailGuard {
        fn enable() -> Self {
            HcomDb::set_test_migrate_notify_fail(true);
            Self
        }
    }

    impl Drop for MigrateNotifyFailGuard {
        fn drop(&mut self) {
            HcomDb::set_test_migrate_notify_fail(false);
        }
    }

    #[test]
    #[serial]
    fn test_delete_placeholder_failure_keeps_notify_on_canonical() {
        let (db, path) = setup_test_db();

        db.upsert_notify_endpoint("fano", "plugin", 58_898).unwrap();
        db.upsert_notify_endpoint("mozi", "pty", 55_568).unwrap();
        db.migrate_notify_endpoints("mozi", "fano").unwrap();

        delete_true_placeholder_instance(&db, "ghost_placeholder");

        assert_eq!(notify_endpoint_port(&db, "fano", "plugin"), Some(58_898));
        assert_eq!(notify_endpoint_port(&db, "fano", "pty"), Some(55_568));

        cleanup(path);
    }

    #[test]
    #[serial]
    fn test_retire_skips_delete_when_migrate_fails() {
        crate::config::Config::init();
        let (db, path) = setup_test_db();
        let _guard = MigrateNotifyFailGuard::enable();
        let now = now_epoch_i64();

        let mut fano_data = serde_json::Map::new();
        fano_data.insert("name".into(), serde_json::json!("fano"));
        fano_data.insert("tool".into(), serde_json::json!("opencode"));
        fano_data.insert("created_at".into(), serde_json::json!(now));
        fano_data.insert("status".into(), serde_json::json!("inactive"));
        db.save_instance_named("fano", &fano_data).unwrap();

        let snapshot = serde_json::json!({
            "session_id": "ses-opencode-1",
            "tool": "opencode",
        });
        db.log_life_event("fano", "stopped", "test", "exit", Some(snapshot))
            .unwrap();

        let mut mozi_data = serde_json::Map::new();
        mozi_data.insert("name".into(), serde_json::json!("mozi"));
        mozi_data.insert("tool".into(), serde_json::json!("opencode"));
        mozi_data.insert("created_at".into(), serde_json::json!(now));
        mozi_data.insert("status".into(), serde_json::json!("pending"));
        mozi_data.insert("status_context".into(), serde_json::json!("new"));
        db.save_instance_named("mozi", &mozi_data).unwrap();
        db.set_process_binding("pid-oc", "", "mozi").unwrap();

        let result = bind_session_to_process(&db, "ses-opencode-1", Some("pid-oc"));
        assert_eq!(result, Some("fano".to_string()));

        assert!(db.get_instance_full("mozi").unwrap().is_some());
        assert_eq!(
            db.get_session_binding("ses-opencode-1").unwrap(),
            Some("fano".to_string())
        );

        cleanup(path);
    }

    #[test]
    #[serial]
    fn test_bind_session_idempotent_same_session() {
        crate::config::Config::init();
        let (db, path) = setup_test_db();
        let now = now_epoch_i64();

        let mut data = serde_json::Map::new();
        data.insert("name".into(), serde_json::json!("luna"));
        data.insert("status".into(), serde_json::json!("pending"));
        data.insert("status_context".into(), serde_json::json!("new"));
        data.insert("created_at".into(), serde_json::json!(now));
        db.save_instance_named("luna", &data).unwrap();
        db.set_process_binding("pid-1", "", "luna").unwrap();

        let r1 = bind_session_to_process(&db, "sess-1", Some("pid-1"));
        assert_eq!(r1, Some("luna".to_string()));

        let r2 = bind_session_to_process(&db, "sess-1", Some("pid-1"));
        assert_eq!(r2, Some("luna".to_string()));

        let inst = db.get_instance_full("luna").unwrap().unwrap();
        assert_eq!(inst.session_id.as_deref(), Some("sess-1"));

        cleanup(path);
    }

    #[test]
    fn test_auto_subscribe_creates_collision_subscription() {
        let (db, path) = setup_test_db();

        use std::collections::HashMap;
        let mut filters: HashMap<String, Vec<String>> = HashMap::new();
        filters.insert("collision".to_string(), vec!["1".to_string()]);

        let result = crate::db::subscriptions::create_filter_subscription(
            &db,
            &filters,
            &[],
            "test-agent",
            false,
            None,
        );
        assert!(result.is_ok(), "subscription creation should succeed");

        let rows: Vec<String> = db
            .conn()
            .prepare("SELECT key FROM kv WHERE key LIKE 'events_sub:%'")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .filter_map(|r| r.ok())
            .collect();
        assert_eq!(rows.len(), 1, "should have 1 subscription");

        cleanup(path);
    }

    #[test]
    #[serial]
    fn test_pending_placeholder_promotion_auto_subscribes_without_created_event() {
        let _env = EnvVarGuard::set("HCOM_AUTO_SUBSCRIBE", "collision");
        let (db, path) = setup_test_db();

        let now = now_epoch_i64();
        let mut data = serde_json::Map::new();
        data.insert("name".into(), serde_json::json!("luna"));
        data.insert("status".into(), serde_json::json!(PLACEHOLDER_STATUS));
        data.insert(
            "status_context".into(),
            serde_json::json!(PLACEHOLDER_CONTEXT),
        );
        data.insert("created_at".into(), serde_json::json!(now));
        data.insert(
            "last_event_id".into(),
            serde_json::json!(db.get_last_event_id()),
        );
        db.save_instance_named("luna", &data).unwrap();

        let ok = initialize_instance_in_position_file(
            &db,
            "luna",
            None,
            None,
            None,
            None,
            None,
            Some("codex"),
            false,
            None,
            None,
            None,
            None,
            None,
        );
        assert!(ok);
        let ok_again = initialize_instance_in_position_file(
            &db,
            "luna",
            None,
            None,
            None,
            None,
            None,
            Some("codex"),
            false,
            None,
            None,
            None,
            None,
            None,
        );
        assert!(ok_again);

        let created_count: i64 = db
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM events
                 WHERE instance = 'luna'
                   AND type = 'life'
                   AND json_extract(data, '$.action') = 'created'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(created_count, 0);

        let collision_sub_count: i64 = db
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM kv
                 WHERE key LIKE 'events_sub:%'
                   AND json_extract(value, '$.caller') = 'luna'
                   AND json_extract(value, '$.filters.collision[0]') IS NOT NULL
                   AND COALESCE(json_extract(value, '$.delivery_only'), 0) != 1",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(collision_sub_count, 1);

        cleanup(path);
    }

    #[test]
    #[serial]
    fn new_row_honors_configured_hcom_timeout() {
        // Regression test for issue #71: a brand-new instance row (the path
        // used by adhoc `hcom start`, launched, and resumed sessions) must
        // carry the effective HCOM_TIMEOUT rather than silently falling back
        // to the old always-86400 schema default.
        let _env = EnvVarGuard::set("HCOM_TIMEOUT", "30");
        let (db, path) = setup_test_db();

        let ok = initialize_instance_in_position_file(
            &db,
            "luna",
            None,
            None,
            None,
            None,
            None,
            Some("claude"),
            false,
            None,
            None,
            None,
            None,
            None,
        );
        assert!(ok);

        let row = db.get_instance_full("luna").unwrap().unwrap();
        assert_eq!(row.wait_timeout, Some(30));

        cleanup(path);
    }

    #[test]
    #[serial]
    fn new_row_falls_back_to_120_without_config() {
        let _env = EnvVarGuard::unset("HCOM_TIMEOUT");
        let (db, path) = setup_test_db();

        let ok = initialize_instance_in_position_file(
            &db,
            "luna",
            None,
            None,
            None,
            None,
            None,
            Some("claude"),
            false,
            None,
            None,
            None,
            None,
            None,
        );
        assert!(ok);

        let row = db.get_instance_full("luna").unwrap().unwrap();
        // Default HcomConfig::timeout is 86400 (schema-equivalent default),
        // preserved for anyone who hasn't set HCOM_TIMEOUT.
        assert_eq!(row.wait_timeout, Some(86400));

        cleanup(path);
    }

    #[test]
    #[serial]
    fn picked_conversation_gets_the_messages_sent_to_the_launch_name() {
        crate::config::Config::init();
        let (db, path) = setup_test_db();
        let now = now_epoch_i64();
        let add = |name: &str, status: &str| {
            let data = serde_json::Map::from_iter([
                ("name".to_string(), serde_json::json!(name)),
                ("tool".to_string(), serde_json::json!("codex")),
                ("created_at".to_string(), serde_json::json!(now)),
                ("status".to_string(), serde_json::json!(status)),
                ("status_context".to_string(), serde_json::json!("start")),
            ]);
            db.save_instance_named(name, &data).unwrap();
        };
        add("fano", "inactive");
        db.log_life_event(
            "fano",
            "stopped",
            "test",
            "exit",
            Some(serde_json::json!({ "session_id": "ses-old", "tool": "codex" })),
        )
        .unwrap();
        add("luna", "listening");
        add("mozi", "listening");
        db.set_process_binding("pid-1", "", "mozi").unwrap();
        let request = db
            .log_event(
                "message",
                "luna",
                &serde_json::json!({
                    "from": "luna", "scope": "mentions", "intent": "request", "text": "hi",
                    "mentions": ["mozi", "luna"], "delivered_to": ["mozi", "luna"],
                    "thread": "ops",
                }),
            )
            .unwrap();
        db.add_thread_memberships("ops", Some("luna"), &["mozi".to_string()]);
        crate::db::subscriptions::create_request_watches(
            &db,
            "luna",
            request,
            &["mozi".to_string()],
        );

        let bound = bind_session_to_process(&db, "ses-old", Some("pid-1"));
        assert_eq!(bound.as_deref(), Some("fano"));
        let unread = db.get_unread_messages("fano");
        assert_eq!(unread.len(), 1);
        assert_eq!(unread[0].text, "hi");
        let watch = |name: &str| {
            db.kv_get(&format!("events_sub:reqwatch-{request}-{name}"))
                .unwrap()
        };
        assert!(watch("mozi").is_none());
        let sub: serde_json::Value = serde_json::from_str(&watch("fano").unwrap()).unwrap();
        assert_eq!(sub["filters"]["target"], "fano");
        assert_eq!(sub["params"], serde_json::json!(["fano", "fano"]));
        assert_eq!(db.get_thread_members("ops"), ["fano", "luna"]);

        cleanup(path);
    }
}
