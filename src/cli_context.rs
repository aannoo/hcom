//! Shared CLI infrastructure for hcom commands.
//!
//! - `CommandContext` builder (`_build_ctx_for_command`)
//! - Identity gating (`REQUIRE_IDENTITY`)
//! - `set_hookless_command_status` — status for non-hook CLI commands
//! - `maybe_deliver_pending_messages` — append unread to adhoc command output

use crate::claude_actor;
use crate::db::HcomDb;
use crate::identity;
use crate::instance_lifecycle as lifecycle;
use crate::shared::{CommandContext, HcomError, ST_ACTIVE, ST_INACTIVE, SenderKind};
use crate::shared::{MAX_MESSAGES_PER_DELIVERY, SenderIdentity};

/// Commands that should NOT trigger hookless status update.
/// Handled internally or are lifecycle commands.
const STATUS_SKIP_COMMANDS: &[&str] = &["listen", "start", "stop", "kill", "reset", "status"];

/// Build a CommandContext for a CLI invocation (best-effort identity resolution).
///
///
/// `start` is special: it may be invoked with `--name <agent_id>` before the
/// instance exists (subagent registration), so the CLI must not resolve it.
///
/// Returns `Err` when an explicit `--name` fails to resolve — the error
/// propagates to the caller (printed + exit 1).
/// Without explicit name, resolution errors are swallowed (best-effort).
pub fn build_ctx_for_command(
    db: &HcomDb,
    cmd: Option<&str>,
    explicit_name: Option<&str>,
    go: bool,
    process_id: Option<&str>,
    codex_thread_id: Option<&str>,
) -> Result<CommandContext, HcomError> {
    let verified_actor = claude_actor::resolve_env_actor(db)?;
    if let (Some(actor), Some(name)) = (verified_actor.as_ref(), explicit_name) {
        claude_actor::ensure_explicit_matches(db, actor, name)
            .map_err(|e| name_current_agent(db, e, name, Some(actor.name.clone())))?;
    }

    let had_verified_actor = verified_actor.is_some();
    let identity = if let Some(actor) = verified_actor {
        Some(actor)
    } else if let Some(name) = explicit_name {
        if cmd != Some("start") {
            // Explicit --name: propagate typed error so router can pattern-match.
            Some(
                identity::resolve_identity(db, Some(name), None, None, process_id, codex_thread_id)
                    .map_err(|e| {
                        let bound = process_id.and_then(|pid| db.get_process_binding(pid).ok()?);
                        name_current_agent(db, e, name, bound)
                    })?,
            )
        } else {
            None
        }
    } else {
        // No explicit name: best-effort, swallow errors
        identity::resolve_identity(db, None, None, None, process_id, codex_thread_id).ok()
    };

    // Only an explicit --name can disagree with the shell's binding. A verified
    // Claude actor is already the exact acting agent (and ensure_explicit_matches
    // above hard-errors on conflict), so its process binding naming the parent
    // row is not drift.
    let identity_warning = match (&identity, explicit_name, had_verified_actor) {
        (Some(resolved), Some(_), false) => drift_warning(db, resolved, process_id),
        _ => None,
    };

    Ok(CommandContext {
        explicit_name: explicit_name.map(|s| s.to_string()),
        identity,
        go,
        identity_warning,
    })
}

/// The error for a `--name` that no longer exists, when the caller is known to be
/// another live agent. The usual advice, `hcom start --as <name>`, would make an
/// agent that still uses the name of the conversation before a `/clear` or `/new`
/// take that name over. Subagents share the parent's shell, so theirs keep it.
fn name_current_agent(
    db: &HcomDb,
    error: HcomError,
    name: &str,
    current: Option<String>,
) -> HcomError {
    let live = current.filter(|current| matches!(db.get_instance(current), Ok(Some(_))));
    match (&error, live) {
        (HcomError::NotFound(_), Some(current)) if !identity::is_subagent_reference(db, name) => {
            HcomError::NotFound(format!(
                "Instance '{name}' not found. This conversation is '{current}': use --name {current}."
            ))
        }
        _ => error,
    }
}

/// Warn when an explicit `--name` names a different instance than the one this
/// shell's process binding points at.
///
/// `--name` is what the agent knows itself to be, so on disagreement the binding
/// is the stale side (session switch, resume, recovery). Hooks deliver by
/// binding, so messages to the agent's name silently stop arriving until it
/// reclaims the name.
///
/// Read-only: a plain binding lookup, never `resolve_identity`, whose Codex
/// recovery path can rebind or retire rows.
///
/// Returns `None` when the shell is unbound, the two agree, or the named
/// instance is a subagent of the bound row (subagents share the parent's shell).
fn drift_warning(
    db: &HcomDb,
    resolved: &SenderIdentity,
    process_id: Option<&str>,
) -> Option<String> {
    if !matches!(resolved.kind, SenderKind::Instance) {
        return None;
    }
    let bound = db.get_process_binding(process_id?).ok()??;
    if bound == resolved.name {
        return None;
    }
    let parent = resolved
        .instance_data
        .as_ref()
        .and_then(|d| d.get("parent_name"))
        .and_then(|v| v.as_str());
    if parent == Some(bound.as_str()) {
        return None;
    }
    let name = &resolved.name;
    let switched_away = resolved
        .instance_data
        .as_ref()
        .and_then(|d| d.get("status_context"))
        .and_then(|v| v.as_str())
        == Some("exit:session_switch");
    if switched_away {
        return Some(format!(
            "[hcom] warning: '{name}' is an earlier conversation. \
             This conversation is '{bound}': use --name {bound}."
        ));
    }
    Some(format!(
        "[hcom] warning: --name '{name}' but this shell is bound to '{bound}'. \
         If you are '{name}', run 'hcom start --as {name}'."
    ))
}

/// Check identity gating for a CLI command.
///
/// Returns `Ok(())` if the command can proceed, or `Err(message)` if identity
/// is required but not available.
///
pub fn check_identity_gate(
    cmd: &str,
    ctx: &CommandContext,
    has_from_flag: bool,
    is_inside_ai_tool: bool,
) -> Result<(), String> {
    if !identity::requires_identity(cmd) {
        return Ok(());
    }

    // --name provided or --from/-b bypass
    if ctx.explicit_name.is_some() {
        return Ok(());
    }
    if cmd == "send" && has_from_flag {
        return Ok(());
    }

    // Check if resolved identity is a registered instance
    let is_participant = ctx
        .identity
        .as_ref()
        .is_some_and(|id| matches!(id.kind, SenderKind::Instance) && id.instance_data.is_some());

    if !is_participant {
        let hcom_cmd = crate::runtime_env::build_hcom_command();
        let mut msg = format!(
            "hcom identity not found, you need to run '{hcom_cmd} start' first, then use '{hcom_cmd} {cmd}'"
        );
        if is_inside_ai_tool {
            msg.push_str(&format!(
                "\nUsage:\n  {hcom_cmd} start              # New hcom identity (assigns new name)\n  {hcom_cmd} start --as <name>  # Rebind to existing identity\n  Then use the command: {hcom_cmd} {cmd} --name <name>"
            ));
        } else {
            msg.push_str(&format!("\nUsage: {hcom_cmd} start"));
        }
        return Err(msg);
    }

    Ok(())
}

/// Set status for instances without PreToolUse hooks before command runs.
///
/// Claude/Gemini main instances have PreToolUse hooks that set active:tool:*.
/// These instance types need explicit status updates here:
/// - Subagent: status is also updated directly for manual/non-hook invocations
/// - Adhoc: no hooks at all
///
/// Codex is not hookless: its PreToolUse hook already marks the shell call
/// active, and an hcom call from a process that outlives the turn (a
/// backgrounded command, memory consolidation) would mark it active with no
/// Stop to follow.
///
/// Status model:
/// - Adhoc: inactive:tool:* (no hooks to reset, just records "this happened")
/// - Others: active:tool:* (hooks will reset to idle when turn ends)
pub fn set_hookless_command_status(db: &HcomDb, cmd_name: &str, ctx: &CommandContext) {
    if STATUS_SKIP_COMMANDS.contains(&cmd_name) {
        return;
    }

    let identity = match &ctx.identity {
        Some(id) => id,
        None => return,
    };

    if !matches!(identity.kind, SenderKind::Instance) {
        return;
    }

    let instance_data = match &identity.instance_data {
        Some(d) => d,
        None => return,
    };

    let tool = instance_data
        .get("tool")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let has_parent = instance_data
        .get("parent_name")
        .and_then(|v| v.as_str())
        .is_some_and(|s| !s.is_empty());

    // Only set status for hookless instances:
    // - subagent (has parent_name)
    // - adhoc
    let is_hookless = has_parent || tool == "adhoc";
    if !is_hookless {
        return;
    }

    let context = format!("tool:{cmd_name}");
    let status = if tool == "adhoc" {
        ST_INACTIVE
    } else {
        ST_ACTIVE
    };
    lifecycle::set_status(db, &identity.name, status, &context, Default::default());
}

/// Set when the running command has taken over inline delivery for this
/// invocation (send after persisting its message, listen once it reads the
/// inbox), so the router's after-command delivery must not run.
static COMMAND_OWNS_INLINE_DELIVERY: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

pub fn claim_inline_delivery() {
    COMMAND_OWNS_INLINE_DELIVERY.store(true, std::sync::atomic::Ordering::Relaxed);
}

/// The invoking instance, if the router delivers its messages inline after
/// every hcom command.
///
/// Only adhoc instances: they have no hooks, so command output is their only
/// delivery path while working. Hooked tools (including codex, via
/// UserPromptSubmit/PostToolUse) get messages from their hooks instead.
pub fn inline_receiver(ctx: &CommandContext) -> Option<&SenderIdentity> {
    let identity = ctx.identity.as_ref()?;
    let tool = identity.instance_data.as_ref()?.get("tool")?.as_str()?;
    (matches!(identity.kind, SenderKind::Instance) && tool == "adhoc").then_some(identity)
}

/// True when stdout is /dev/null: writes succeed but nobody reads them, as when
/// an agent runs `hcom listen 60 >/dev/null` as a timer. Always false on Windows.
pub fn stdout_is_discarded() -> bool {
    #[cfg(unix)]
    return is_null_device(std::io::stdout());
    #[cfg(not(unix))]
    return false;
}

#[cfg(unix)]
fn is_null_device(fd: impl std::os::fd::AsFd) -> bool {
    use nix::sys::stat::{fstat, stat};
    matches!(
        (fstat(fd), stat("/dev/null")),
        (Ok(output), Ok(null)) if output.st_dev == null.st_dev && output.st_ino == null.st_ino
    )
}

/// One chronological prefix of an instance's unread messages, capped per delivery.
///
/// A single cursor acknowledges everything up to the batch's last event, so the
/// batch must be a prefix: capping per sender or per group would skip messages.
pub struct InlineBatch {
    pub messages: Vec<crate::db::Message>,
    /// Unread messages left after this batch.
    pub remaining: usize,
    /// Event id of the last unread message when the batch was taken.
    pub backlog_end: Option<i64>,
}

impl InlineBatch {
    pub fn take(db: &HcomDb, name: &str) -> Option<Self> {
        let mut messages = db.get_unread_messages(name);
        if messages.is_empty() {
            return None;
        }
        let remaining = messages.len().saturating_sub(MAX_MESSAGES_PER_DELIVERY);
        let backlog_end = messages.last().and_then(|m| m.event_id);
        messages.truncate(MAX_MESSAGES_PER_DELIVERY);
        Some(Self {
            messages,
            remaining,
            backlog_end,
        })
    }

    /// Text line telling the reader more unread messages are waiting (empty if none).
    pub fn remaining_note(&self, name: &str) -> String {
        if self.remaining == 0 {
            return String::new();
        }
        format!(
            "[+{} more unread — run: hcom listen --name {name}]\n",
            self.remaining
        )
    }

    /// Note for messages that arrived after this batch was taken (empty if none,
    /// or if the remaining note already covers them).
    pub fn arrived_since_note(&self, db: &HcomDb, name: &str) -> String {
        if self.remaining > 0 || db.get_unread_messages(name).is_empty() {
            return String::new();
        }
        format!("[hcom] new message(s) arrived — run: hcom listen --name {name}\n")
    }

    /// Write `output` to stdout, then acknowledge the batch.
    ///
    /// Nothing is acknowledged if the write fails or goes to /dev/null, so a retry
    /// after partial output may duplicate messages but never skips them. The cursor only moves
    /// forward, so a slow writer cannot rewind a newer concurrent delivery.
    ///
    /// `set_status` records the delivery in the receiver's status. Used when the
    /// command's own status would not reflect it (router delivery, send --from).
    pub fn emit(
        &self,
        db: &HcomDb,
        name: &str,
        output: &str,
        set_status: bool,
    ) -> Result<(), String> {
        use std::io::Write;

        let written = {
            let mut stdout = std::io::stdout().lock();
            stdout
                .write_all(output.as_bytes())
                .and_then(|_| stdout.flush())
        };
        if let Err(e) = written {
            return Err(format!(
                "incoming message output failed; unread messages retained: {e}"
            ));
        }
        if stdout_is_discarded() {
            return Ok(());
        }

        let last = self.messages.last();
        if let Some(id) = last.and_then(|m| m.event_id) {
            db.advance_instance_cursor(name, id)
                .map_err(|e| format!("receive acknowledgment failed: {e}"))?;
        }

        if set_status {
            let sender_display = identity::get_display_name(db, &self.messages[0].from);
            lifecycle::set_status(
                db,
                name,
                ST_INACTIVE,
                &format!("deliver:{sender_display}"),
                lifecycle::StatusUpdate {
                    msg_ts: last.and_then(|m| m.timestamp.as_deref()).unwrap_or(""),
                    ..Default::default()
                },
            );
        }
        Ok(())
    }
}

/// For adhoc instances: append unread messages after command output.
///
/// Skips for --json output to preserve machine-readable format, and when the
/// command claimed delivery itself. Not display-only: advances the cursor
/// (after a successful write) and updates delivery status.
///
/// Returns Ok(true) if messages were delivered, Err if writing them failed
/// (they stay unread).
pub fn maybe_deliver_pending_messages(
    db: &HcomDb,
    ctx: &CommandContext,
    has_json_flag: bool,
) -> Result<bool, String> {
    if has_json_flag || COMMAND_OWNS_INLINE_DELIVERY.load(std::sync::atomic::Ordering::Relaxed) {
        return Ok(false);
    }
    let Some(identity) = inline_receiver(ctx) else {
        return Ok(false);
    };
    let Some(batch) = InlineBatch::take(db, &identity.name) else {
        return Ok(false);
    };
    let formatted = format_hook_messages_simple_from_msgs(db, &batch.messages, &identity.name);
    let output = format!(
        "\n{}\n[hcom]\n{}\n{}\n",
        "─".repeat(40),
        "─".repeat(40),
        formatted,
    ) + &batch.remaining_note(&identity.name);
    batch.emit(db, &identity.name, &output, true)?;
    Ok(true)
}

/// Format: `[intent:thread #id]` or `[intent #id]` or `[thread:name #id]` or `[new message #id]`,
/// where `id` is what `hcom send --reply-to` accepts.
pub(crate) fn format_envelope_prefix(
    intent: Option<&str>,
    thread: Option<&str>,
    reply_id: Option<&str>,
) -> String {
    let prefix = match (intent, thread) {
        (Some(i), Some(t)) => format!("{i}:{t}"),
        (Some(i), None) => i.to_string(),
        (None, Some(t)) => format!("thread:{t}"),
        (None, None) => "new message".to_string(),
    };

    match reply_id {
        Some(id) => format!("[{prefix} #{id}]"),
        None => format!("[{prefix}]"),
    }
}

/// Simple format for hook-style messages from `Message` structs (no ANSI colors).
///
/// Used by `maybe_deliver_pending_messages` which works with `db::Message` directly.
fn format_hook_messages_simple_from_msgs(
    db: &HcomDb,
    messages: &[crate::db::Message],
    instance_name: &str,
) -> String {
    if messages.is_empty() {
        return String::new();
    }

    let recipient_display = identity::get_display_name(db, instance_name);

    if messages.len() == 1 {
        let msg = &messages[0];
        let prefix = format_envelope_prefix(
            msg.intent.as_deref(),
            msg.thread.as_deref(),
            msg.reply_id().as_deref(),
        );
        let sender_display = identity::get_display_name(db, &msg.from);

        let others = msg
            .delivered_to
            .as_ref()
            .map(|a| a.len().saturating_sub(1))
            .unwrap_or(0);
        let recipient = if others > 0 {
            let plural = if others > 1 { "s" } else { "" };
            format!("{recipient_display} (+{others} other{plural})")
        } else {
            recipient_display
        };

        format!("{prefix} {sender_display} → {recipient}: {}", msg.text)
    } else {
        let parts: Vec<String> = messages
            .iter()
            .map(|msg| {
                let prefix = format_envelope_prefix(
                    msg.intent.as_deref(),
                    msg.thread.as_deref(),
                    msg.reply_id().as_deref(),
                );
                let sender_display = identity::get_display_name(db, &msg.from);

                let others = msg
                    .delivered_to
                    .as_ref()
                    .map(|a| a.len().saturating_sub(1))
                    .unwrap_or(0);
                let recipient = if others > 0 {
                    format!("{recipient_display} (+{others})")
                } else {
                    recipient_display.clone()
                };

                format!("{prefix} {sender_display} → {recipient}: {}", msg.text)
            })
            .collect();

        format!("[{} new messages] | {}", parts.len(), parts.join(" | "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_test_db() -> (HcomDb, tempfile::TempDir) {
        crate::config::Config::init();
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test.db");
        let db = HcomDb::open_raw(&db_path).unwrap();
        db.init_db().unwrap();
        (db, dir)
    }

    fn insert_instance(db: &HcomDb, name: &str, tool: &str) {
        let now = chrono::Utc::now().timestamp() as f64;
        db.conn()
            .execute(
                "INSERT INTO instances (name, status, created_at, tool) VALUES (?1, 'active', ?2, ?3)",
                rusqlite::params![name, now, tool],
            )
            .unwrap();
    }

    fn insert_process_binding(db: &HcomDb, process_id: &str, instance_name: &str) {
        let now = chrono::Utc::now().timestamp() as f64;
        db.conn()
            .execute(
                "INSERT INTO process_bindings (process_id, instance_name, updated_at) VALUES (?1, ?2, ?3)",
                rusqlite::params![process_id, instance_name, now],
            )
            .unwrap();
    }

    // ── build_ctx_for_command tests ──

    #[test]
    fn test_build_ctx_no_identity() {
        let (db, _dir) = make_test_db();
        let ctx = build_ctx_for_command(&db, Some("list"), None, false, None, None).unwrap();
        assert!(ctx.identity.is_none());
        assert!(ctx.explicit_name.is_none());
        assert!(!ctx.go);
    }

    #[test]
    fn test_build_ctx_with_name() {
        let (db, _dir) = make_test_db();
        insert_instance(&db, "luna", "claude");
        let ctx =
            build_ctx_for_command(&db, Some("send"), Some("luna"), false, None, None).unwrap();
        assert!(ctx.identity.is_some());
        assert_eq!(ctx.identity.as_ref().unwrap().name, "luna");
        assert_eq!(ctx.explicit_name.as_deref(), Some("luna"));
    }

    #[test]
    fn test_build_ctx_start_skips_name_resolution() {
        let (db, _dir) = make_test_db();
        insert_instance(&db, "luna", "claude");
        let ctx =
            build_ctx_for_command(&db, Some("start"), Some("luna"), false, None, None).unwrap();
        // start skips name resolution
        assert!(ctx.identity.is_none());
        assert_eq!(ctx.explicit_name.as_deref(), Some("luna"));
    }

    #[test]
    fn test_build_ctx_with_process_id() {
        let (db, _dir) = make_test_db();
        insert_instance(&db, "luna", "claude");
        insert_process_binding(&db, "pid-1", "luna");
        let ctx =
            build_ctx_for_command(&db, Some("send"), None, false, Some("pid-1"), None).unwrap();
        assert!(ctx.identity.is_some());
        assert_eq!(ctx.identity.as_ref().unwrap().name, "luna");
    }

    #[test]
    fn test_build_ctx_go_flag() {
        let (db, _dir) = make_test_db();
        let ctx = build_ctx_for_command(&db, Some("stop"), None, true, None, None).unwrap();
        assert!(ctx.go);
    }

    #[test]
    fn test_build_ctx_invalid_name_returns_error() {
        let (db, _dir) = make_test_db();
        // "garbage" doesn't exist — explicit --name must propagate error
        let result = build_ctx_for_command(&db, Some("send"), Some("garbage"), false, None, None);
        assert!(result.is_err());
    }

    #[test]
    fn test_build_ctx_invalid_name_not_swallowed_by_gate() {
        let (db, _dir) = make_test_db();
        // Explicit --name that fails resolution → error before gate is reached
        let result = build_ctx_for_command(&db, Some("send"), Some("garbage"), false, None, None);
        assert!(result.is_err());
        // Gate should never see this case because build_ctx_for_command fails first
    }

    // ── check_identity_gate tests ──

    #[test]
    fn test_gate_non_gated_command() {
        let ctx = CommandContext {
            explicit_name: None,
            identity: None,
            go: false,
            identity_warning: None,
        };
        assert!(check_identity_gate("list", &ctx, false, false).is_ok());
    }

    #[test]
    fn test_gate_with_name() {
        let ctx = CommandContext {
            explicit_name: Some("luna".to_string()),
            identity: None,
            go: false,
            identity_warning: None,
        };
        assert!(check_identity_gate("send", &ctx, false, false).is_ok());
    }

    #[test]
    fn test_gate_send_with_from() {
        let ctx = CommandContext {
            explicit_name: None,
            identity: None,
            go: false,
            identity_warning: None,
        };
        assert!(check_identity_gate("send", &ctx, true, false).is_ok());
    }

    #[test]
    fn test_gate_send_no_identity() {
        let ctx = CommandContext {
            explicit_name: None,
            identity: None,
            go: false,
            identity_warning: None,
        };
        let err = check_identity_gate("send", &ctx, false, false).unwrap_err();
        assert!(err.contains("identity not found"));
    }

    #[test]
    fn test_gate_with_participant_identity() {
        let ctx = CommandContext {
            explicit_name: None,
            identity: Some(SenderIdentity {
                kind: SenderKind::Instance,
                name: "luna".into(),
                instance_data: Some(serde_json::json!({"tool": "claude"})),
                session_id: None,
            }),
            go: false,
            identity_warning: None,
        };
        assert!(check_identity_gate("send", &ctx, false, false).is_ok());
    }

    #[test]
    fn test_gate_listen_no_identity_inside_ai_tool() {
        let ctx = CommandContext {
            explicit_name: None,
            identity: None,
            go: false,
            identity_warning: None,
        };
        let err = check_identity_gate("listen", &ctx, false, true).unwrap_err();
        assert!(err.contains("start --as"));
    }

    #[test]
    fn name_of_an_earlier_conversation_points_to_the_current_one() {
        let (db, _dir) = make_test_db();
        insert_instance(&db, "kiri", "codex");
        insert_process_binding(&db, "proc-1", "kiri");
        let warning = |status_context: &str| {
            let resolved = SenderIdentity {
                kind: SenderKind::Instance,
                name: "luna".into(),
                instance_data: Some(serde_json::json!({"status_context": status_context})),
                session_id: None,
            };
            drift_warning(&db, &resolved, Some("proc-1")).unwrap()
        };
        assert!(warning("exit:session_switch").contains("use --name kiri"));
        assert!(warning("").contains("hcom start --as luna"));
    }

    // ── set_hookless_command_status tests ──

    #[test]
    fn test_hookless_status_skip_commands() {
        let (db, _dir) = make_test_db();
        insert_instance(&db, "luna", "codex");
        let ctx = CommandContext {
            explicit_name: None,
            identity: Some(SenderIdentity {
                kind: SenderKind::Instance,
                name: "luna".into(),
                instance_data: Some(serde_json::json!({"tool": "codex"})),
                session_id: None,
            }),
            go: false,
            identity_warning: None,
        };
        // listen is in skip list — should not change status
        set_hookless_command_status(&db, "listen", &ctx);
        let data = db.get_instance_full("luna").unwrap().unwrap();
        // Status should remain the original (active from INSERT)
        assert_eq!(data.status, "active");
    }

    #[test]
    fn test_hookless_status_codex_skipped() {
        let (db, _dir) = make_test_db();
        insert_instance(&db, "luna", "codex");
        db.set_status("luna", crate::shared::ST_LISTENING, "")
            .unwrap();
        let ctx = CommandContext {
            explicit_name: None,
            identity: Some(SenderIdentity {
                kind: SenderKind::Instance,
                name: "luna".into(),
                instance_data: Some(serde_json::json!({"tool": "codex"})),
                session_id: None,
            }),
            go: false,
            identity_warning: None,
        };
        // A backgrounded `hcom send` after Stop must not mark it active:
        // no later Stop would return it to listening (#151).
        set_hookless_command_status(&db, "send", &ctx);
        let data = db.get_instance_full("luna").unwrap().unwrap();
        assert_eq!(data.status, crate::shared::ST_LISTENING);
    }

    #[test]
    fn test_hookless_status_adhoc() {
        let (db, _dir) = make_test_db();
        insert_instance(&db, "luna", "adhoc");
        let ctx = CommandContext {
            explicit_name: None,
            identity: Some(SenderIdentity {
                kind: SenderKind::Instance,
                name: "luna".into(),
                instance_data: Some(serde_json::json!({"tool": "adhoc"})),
                session_id: None,
            }),
            go: false,
            identity_warning: None,
        };
        set_hookless_command_status(&db, "events", &ctx);
        let data = db.get_instance_full("luna").unwrap().unwrap();
        assert_eq!(data.status, ST_INACTIVE);
        assert_eq!(data.status_context, "tool:events");
    }

    #[test]
    fn test_hookless_status_claude_main_skipped() {
        let (db, _dir) = make_test_db();
        insert_instance(&db, "luna", "claude");
        let ctx = CommandContext {
            explicit_name: None,
            identity: Some(SenderIdentity {
                kind: SenderKind::Instance,
                name: "luna".into(),
                instance_data: Some(serde_json::json!({"tool": "claude"})),
                session_id: None,
            }),
            go: false,
            identity_warning: None,
        };
        set_hookless_command_status(&db, "send", &ctx);
        let data = db.get_instance_full("luna").unwrap().unwrap();
        // Claude main has hooks — should NOT be changed
        assert_eq!(data.status, "active"); // unchanged from INSERT
    }

    #[test]
    fn test_hookless_status_subagent() {
        let (db, _dir) = make_test_db();
        let now = chrono::Utc::now().timestamp() as f64;
        db.conn()
            .execute(
                "INSERT INTO instances (name, status, created_at, tool, parent_name) VALUES ('sub1', 'active', ?1, 'claude', 'luna')",
                rusqlite::params![now],
            )
            .unwrap();
        let ctx = CommandContext {
            explicit_name: None,
            identity: Some(SenderIdentity {
                kind: SenderKind::Instance,
                name: "sub1".into(),
                instance_data: Some(serde_json::json!({"tool": "claude", "parent_name": "luna"})),
                session_id: None,
            }),
            go: false,
            identity_warning: None,
        };
        set_hookless_command_status(&db, "send", &ctx);
        let data = db.get_instance_full("sub1").unwrap().unwrap();
        assert_eq!(data.status, ST_ACTIVE);
        assert_eq!(data.status_context, "tool:send");
    }

    // ── format_envelope_prefix tests ──

    #[test]
    fn test_prefix_intent_and_thread() {
        let prefix = format_envelope_prefix(Some("request"), Some("pr-42"), Some("42"));
        assert_eq!(prefix, "[request:pr-42 #42]");
    }

    #[test]
    fn test_prefix_intent_only() {
        assert_eq!(
            format_envelope_prefix(Some("inform"), None, Some("10")),
            "[inform #10]"
        );
    }

    #[test]
    fn test_prefix_thread_only() {
        let prefix = format_envelope_prefix(None, Some("bugfix"), Some("5"));
        assert_eq!(prefix, "[thread:bugfix #5]");
    }

    #[test]
    fn test_prefix_no_envelope() {
        assert_eq!(
            format_envelope_prefix(None, None, Some("1")),
            "[new message #1]"
        );
    }

    #[test]
    fn test_prefix_no_id() {
        assert_eq!(format_envelope_prefix(Some("ack"), None, None), "[ack]");
    }

    // ── maybe_deliver_pending_messages tests ──

    #[test]
    fn test_deliver_skips_json_flag() {
        let (db, _dir) = make_test_db();
        let ctx = CommandContext {
            explicit_name: None,
            identity: Some(SenderIdentity {
                kind: SenderKind::Instance,
                name: "luna".into(),
                instance_data: Some(serde_json::json!({"tool": "codex"})),
                session_id: None,
            }),
            go: false,
            identity_warning: None,
        };
        assert_eq!(maybe_deliver_pending_messages(&db, &ctx, true), Ok(false));
    }

    #[test]
    fn test_deliver_skips_non_codex_adhoc() {
        let (db, _dir) = make_test_db();
        let ctx = CommandContext {
            explicit_name: None,
            identity: Some(SenderIdentity {
                kind: SenderKind::Instance,
                name: "luna".into(),
                instance_data: Some(serde_json::json!({"tool": "claude"})),
                session_id: None,
            }),
            go: false,
            identity_warning: None,
        };
        assert_eq!(maybe_deliver_pending_messages(&db, &ctx, false), Ok(false));
    }

    #[test]
    fn test_deliver_skips_no_identity() {
        let (db, _dir) = make_test_db();
        let ctx = CommandContext {
            explicit_name: None,
            identity: None,
            go: false,
            identity_warning: None,
        };
        assert_eq!(maybe_deliver_pending_messages(&db, &ctx, false), Ok(false));
    }

    #[test]
    fn build_ctx_warns_when_explicit_name_disagrees_with_this_shell() {
        let (db, _dir) = make_test_db();
        insert_instance(&db, "riko", "claude");
        insert_instance(&db, "voni", "claude");
        insert_process_binding(&db, "pid-1", "voni");

        let ctx =
            build_ctx_for_command(&db, Some("send"), Some("riko"), false, Some("pid-1"), None)
                .unwrap();

        let warning = ctx
            .identity_warning
            .expect("a --name that disagrees with this shell must warn");
        assert!(
            warning.contains("riko"),
            "warning names the sender: {warning}"
        );
        assert!(
            warning.contains("voni"),
            "warning names this shell: {warning}"
        );
    }

    #[test]
    fn build_ctx_is_quiet_when_explicit_name_matches_this_shell() {
        let (db, _dir) = make_test_db();
        insert_instance(&db, "voni", "claude");
        insert_process_binding(&db, "pid-1", "voni");

        let ctx =
            build_ctx_for_command(&db, Some("send"), Some("voni"), false, Some("pid-1"), None)
                .unwrap();
        assert!(ctx.identity_warning.is_none());
    }

    #[test]
    fn build_ctx_is_quiet_when_this_shell_has_no_identity() {
        let (db, _dir) = make_test_db();
        insert_instance(&db, "riko", "claude");

        let ctx =
            build_ctx_for_command(&db, Some("send"), Some("riko"), false, None, None).unwrap();
        assert!(
            ctx.identity_warning.is_none(),
            "an unbound shell has nothing to disagree with"
        );
    }

    #[test]
    fn build_ctx_is_quiet_for_a_subagent_acting_under_its_own_row() {
        let (db, _dir) = make_test_db();
        insert_instance(&db, "voni", "claude");
        let now = chrono::Utc::now().timestamp() as f64;
        db.conn()
            .execute(
                "INSERT INTO instances (name, parent_name, agent_id, status, created_at, tool)
                 VALUES ('voni_task_1', 'voni', 'a6d9caf', 'active', ?1, 'claude')",
                rusqlite::params![now],
            )
            .unwrap();
        insert_process_binding(&db, "pid-1", "voni");

        let ctx = build_ctx_for_command(
            &db,
            Some("send"),
            Some("voni_task_1"),
            false,
            Some("pid-1"),
            None,
        )
        .unwrap();
        assert!(
            ctx.identity_warning.is_none(),
            "a subagent legitimately differs from the parent row its shell resolves to"
        );
    }

    #[test]
    fn build_ctx_warns_for_a_subagent_of_another_parent() {
        let (db, _dir) = make_test_db();
        insert_instance(&db, "voni", "claude");
        insert_instance(&db, "riko", "claude");
        let now = chrono::Utc::now().timestamp() as f64;
        db.conn()
            .execute(
                "INSERT INTO instances (name, parent_name, agent_id, status, created_at, tool)
                 VALUES ('riko_task_1', 'riko', 'a6d9caf', 'active', ?1, 'claude')",
                rusqlite::params![now],
            )
            .unwrap();
        insert_process_binding(&db, "pid-1", "voni");

        let ctx = build_ctx_for_command(
            &db,
            Some("send"),
            Some("riko_task_1"),
            false,
            Some("pid-1"),
            None,
        )
        .unwrap();
        assert!(
            ctx.identity_warning.is_some(),
            "only the bound row's own subagents are exempt"
        );
    }

    #[test]
    fn build_ctx_skips_drift_check_without_explicit_name() {
        let (db, _dir) = make_test_db();
        insert_instance(&db, "voni", "claude");
        insert_process_binding(&db, "pid-1", "voni");

        let ctx =
            build_ctx_for_command(&db, Some("send"), None, false, Some("pid-1"), None).unwrap();
        assert!(ctx.identity_warning.is_none());
    }

    #[test]
    fn a_name_that_is_gone_points_to_the_current_agent() {
        let (db, _dir) = make_test_db();
        insert_instance(&db, "vino", "claude");
        insert_process_binding(&db, "proc-1", "vino");
        insert_process_binding(&db, "proc-2", "gone");
        let error = |name: &str, process: Option<&str>| {
            build_ctx_for_command(&db, Some("list"), Some(name), false, process, None)
                .err()
                .unwrap()
                .to_string()
        };
        assert_eq!(
            error("kira", Some("proc-1")),
            "Instance 'kira' not found. This conversation is 'vino': use --name vino."
        );
        // Nothing better to suggest: no agent known, or its row is gone as well.
        assert!(error("kira", None).contains("hcom start --as kira"));
        assert!(error("kira", Some("proc-2")).contains("hcom start --as kira"));
        // A finished subagent must not carry on as its parent.
        assert!(error("a6d9caf", Some("proc-1")).contains("Stop working"));
    }

    #[test]
    fn drift_warning_text_has_no_stray_whitespace() {
        let (db, _dir) = make_test_db();
        insert_instance(&db, "riko", "claude");
        insert_instance(&db, "voni", "claude");
        insert_process_binding(&db, "pid-1", "voni");

        let resolved = identity::resolve_from_name(&db, "riko").unwrap();
        let warning = drift_warning(&db, &resolved, Some("pid-1")).unwrap();
        assert!(warning.contains("hcom start --as riko"), "{warning}");
        assert!(
            !warning.contains("  "),
            "the warning is printed to a terminal; it must not carry a run of spaces: {warning:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn only_dev_null_counts_as_discarded() {
        let null = std::fs::File::create("/dev/null").unwrap();
        assert!(is_null_device(&null));
        assert!(!is_null_device(tempfile::tempfile().unwrap()));
    }
}
