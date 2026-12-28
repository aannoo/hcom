//! Shared hook functions — deliver, poll, bind, bootstrap, finalize.

use std::collections::BTreeSet;
use std::io::Read;
use std::net::TcpListener;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use rusqlite::params;
use serde_json::Value;

use crate::bootstrap;
use crate::db::{HcomDb, InstanceRow, Message};
use crate::identity;
use crate::instance_lifecycle as lifecycle;
use crate::instances;
use crate::log;
use crate::messages;
use crate::shared::constants::MAX_MESSAGES_PER_DELIVERY;
use crate::shared::context::HcomContext;
use crate::shared::{ST_ACTIVE, ST_INACTIVE, ST_LISTENING};

/// Run a hook handler with panic safety.
///
/// Catches panics in the handler closure, logs them, and returns the fallback
/// value instead of crashing the host process. Used by all tool dispatchers.
pub(crate) fn dispatch_with_panic_guard<R>(
    tool: &str,
    hook_name: &str,
    fallback: R,
    f: impl FnOnce() -> R,
) -> R {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)) {
        Ok(r) => r,
        Err(_) => {
            log::log_error(
                "hooks",
                &format!("{tool}.dispatch.panic"),
                &format!("hook={hook_name}"),
            );
            fallback
        }
    }
}

/// Commands auto-approved in tool permission rules (Claude/Gemini/Codex settings).
///
/// Included: read-only queries, messaging, and session lifecycle commands that
/// agents need to run without user approval prompts.
/// Excluded: `stop`, `kill`, `run`, `reset` — these are destructive or
/// admin-level and require explicit user approval.
pub(crate) const SAFE_HCOM_COMMANDS: &[&str] = &[
    "send",
    "start",
    "help",
    "--help",
    "-h",
    "list",
    "events",
    "listen",
    "relay",
    "config",
    "transcript",
    "archive",
    "bundle",
    "status",
    "term",
    "hooks",
    "--version",
    "-v",
    "--new-terminal",
];

/// `HCOM_AUTO_APPROVE` is set in the launched agent's env from the same config
/// value that decided whether hcom installed its approval path.
pub(crate) fn auto_approve_enabled(ctx: &HcomContext) -> bool {
    ctx.raw_env
        .get("HCOM_AUTO_APPROVE")
        .is_some_and(|v| matches!(v.to_lowercase().as_str(), "1" | "true" | "yes" | "on"))
}

/// Whether a shell command line is exactly one `hcom <safe command> …` (or
/// `uvx hcom …`), for tools where hcom approves commands at runtime.
///
/// Anything the shell could turn into a second command fails: unquoted
/// `; & | < > ( )`, backticks, newlines, and `$` outside single quotes. A
/// prefix match alone would approve `hcom send @x -- hi; rm -rf ~`.
pub(crate) fn is_safe_hcom_command(command: &str) -> bool {
    let (mut single, mut double, mut escaped) = (false, false, false);
    for ch in command.chars() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\n' | '\r' => return false,
            '\'' if !double => single = !single,
            _ if single => {}
            '\\' => escaped = true,
            '"' => double = !double,
            '$' | '`' => return false,
            ';' | '&' | '|' | '<' | '>' | '(' | ')' if !double => return false,
            _ => {}
        }
    }
    if single || double || escaped {
        return false;
    }
    let Ok(words) = shell_words::split(command) else {
        return false;
    };
    let rest = match words.as_slice() {
        [hcom, rest @ ..] if hcom == "hcom" => rest,
        [uvx, hcom, rest @ ..] if uvx == "uvx" && hcom == "hcom" => rest,
        _ => return false,
    };
    rest.first()
        .is_none_or(|command| SAFE_HCOM_COMMANDS.contains(&command.as_str()))
}

/// Only hooks in a process hcom launched participate. Global hooks also fire in
/// plain tool windows, which must stay inert even on a session hcom has bound.
pub fn hook_gate_check(ctx: &HcomContext) -> bool {
    ctx.process_id
        .as_deref()
        .is_some_and(|token| !token.is_empty())
}

/// Convert a db::Message to a serde_json::Value object.
pub(crate) fn message_to_value(m: &Message) -> Value {
    let mut obj = serde_json::Map::new();
    obj.insert("from".into(), Value::String(m.from.clone()));
    obj.insert("message".into(), Value::String(m.text.clone()));
    if let Some(ref intent) = m.intent {
        obj.insert("intent".into(), Value::String(intent.clone()));
    }
    if let Some(ref thread) = m.thread {
        obj.insert("thread".into(), Value::String(thread.clone()));
    }
    if let Some(id) = m.event_id {
        obj.insert("event_id".into(), serde_json::json!(id));
    }
    if let Some(ref ts) = m.timestamp {
        obj.insert("timestamp".into(), Value::String(ts.clone()));
    }
    if let Some(ref delivered_to) = m.delivered_to {
        obj.insert("delivered_to".into(), serde_json::json!(delivered_to));
    }
    if let Some(ref bundle_id) = m.bundle_id {
        obj.insert("bundle_id".into(), Value::String(bundle_id.clone()));
    }
    Value::Object(obj)
}

/// Load config hints string (from instance-level or global config).
/// Call once per hook invocation and pass to format functions.
pub(crate) fn load_config_hints() -> String {
    crate::config::HcomConfig::load(None).hints
}

/// Build instance-data lookup function for message formatting.
pub(crate) fn make_instance_lookup(db: &HcomDb) -> impl Fn(&str) -> Option<Value> + '_ {
    |name: &str| db.get_instance(name).ok().flatten()
}

/// Build a tip-tracking callback for hook message formatting.
pub(crate) fn make_tip_checker(db: &HcomDb) -> impl Fn(&str, &str) -> (bool, Box<dyn Fn()>) + '_ {
    move |instance_name: &str, tip_key: &str| {
        let seen = crate::core::tips::has_seen_tip(db, instance_name, tip_key);
        let db_path = db.path().to_path_buf();
        let instance_name = instance_name.to_string();
        let tip_key = tip_key.to_string();
        let mark = Box::new(move || {
            if let Ok(mark_db) = HcomDb::open_at(&db_path) {
                crate::core::tips::mark_tip_seen(&mark_db, &instance_name, &tip_key);
            }
        }) as Box<dyn Fn()>;
        (seen, mark)
    }
}

/// Prepared delivery — messages formatted but cursor not yet advanced.
///
/// Used by tools that need to ensure stdout write succeeds before committing.
pub struct PreparedDelivery {
    pub messages: Vec<Value>,
    pub formatted: String,
    pub ack: super::DeliveryAck,
}

/// Options for [`assemble_gemini_family_lifecycle_outputs`].
pub(crate) struct GeminiFamilyLifecycleOpts {
    /// BeforeAgent only: return wake-only context when agy has no pending messages.
    pub allow_wake_no_pending: bool,
    /// Set instance status to active/prompt when there are no pending messages.
    /// Should be true only for BeforeAgent; false for AfterTool (which fires mid-turn
    /// after every tool call and must not overwrite the current in-progress status).
    pub set_status_on_empty: bool,
}

/// Combined lifecycle hook text + optional deferred ack / early wake-only return.
pub(crate) struct GeminiFamilyLifecycleOutput {
    pub parts: Vec<String>,
    pub delivery_ack: Option<super::DeliveryAck>,
    pub early_wake_context: Option<String>,
}

/// Shared beforeagent/aftertool output assembly for Gemini and Antigravity.
pub(crate) fn assemble_gemini_family_lifecycle_outputs(
    db: &HcomDb,
    ctx: &HcomContext,
    instance: &InstanceRow,
    is_agy: bool,
    opts: GeminiFamilyLifecycleOpts,
) -> GeminiFamilyLifecycleOutput {
    let instance_name = &instance.name;
    let mut parts: Vec<String> = Vec::new();
    let mut delivery_ack = None;

    if is_agy {
        // agy gets one short anti-stall preamble before each delivery (see
        // ANTIGRAVITY_DELIVERY_ACTION). On an empty wake it gets nothing and
        // simply ends its turn — no discovery prompt is needed.
        if let Some(prepared) = prepare_pending_messages(db, instance_name) {
            parts.push(bootstrap::ANTIGRAVITY_DELIVERY_ACTION.to_string());
            parts.push(prepared.formatted);
            delivery_ack = Some(prepared.ack);
        } else if opts.allow_wake_no_pending && instance.name_announced != 0 {
            return GeminiFamilyLifecycleOutput {
                parts: vec![],
                delivery_ack: None,
                early_wake_context: None,
            };
        }
        if let Some(bootstrap) =
            inject_bootstrap_once(db, ctx, instance_name, instance, &instance.tool)
        {
            parts.push(bootstrap);
        }
    } else {
        if let Some(bootstrap) =
            inject_bootstrap_once(db, ctx, instance_name, instance, &instance.tool)
        {
            parts.push(bootstrap);
        }
        if let Some(prepared) = prepare_pending_messages(db, instance_name) {
            parts.push(prepared.formatted);
            delivery_ack = Some(prepared.ack);
        } else if opts.set_status_on_empty {
            lifecycle::set_status(db, instance_name, ST_ACTIVE, "prompt", Default::default());
        }
    }

    GeminiFamilyLifecycleOutput {
        parts,
        delivery_ack,
        early_wake_context: None,
    }
}

pub(crate) fn limit_delivery_messages(messages: &[Value]) -> Vec<Value> {
    if messages.len() > MAX_MESSAGES_PER_DELIVERY {
        messages[..MAX_MESSAGES_PER_DELIVERY].to_vec()
    } else {
        messages.to_vec()
    }
}

pub(crate) fn format_messages_json_for_instance(
    db: &HcomDb,
    messages: &[Value],
    instance_name: &str,
) -> String {
    let get_instance_data = make_instance_lookup(db);
    let hints = load_config_hints();
    let get_config_hints = || hints.clone();
    let tip_checker = make_tip_checker(db);
    messages::format_messages_json(
        messages,
        instance_name,
        &get_instance_data,
        &get_config_hints,
        Some(&tip_checker),
    )
}

pub(crate) fn format_hook_messages_for_instance(
    db: &HcomDb,
    messages: &[Value],
    instance_name: &str,
) -> String {
    let get_instance_data = make_instance_lookup(db);
    let hints = load_config_hints();
    let get_config_hints = || hints.clone();
    messages::format_hook_messages(
        messages,
        instance_name,
        &get_instance_data,
        &get_config_hints,
        None,
    )
}

/// Prepare pending messages for delivery without committing cursor advance.
///
/// Returns formatted text + ack token. Caller must call `commit_delivery_ack`
/// after the output is successfully written (e.g. stdout flush).
pub fn prepare_pending_messages(db: &HcomDb, instance_name: &str) -> Option<PreparedDelivery> {
    let raw_messages = db.get_unread_messages(instance_name);
    prepare_raw_messages(db, instance_name, raw_messages)
}

/// [`prepare_pending_messages`] for the points where a delivery starts or
/// extends a turn: nothing while all unread mail was sent with `--no-wake`.
pub fn prepare_waking_messages(db: &HcomDb, instance_name: &str) -> Option<PreparedDelivery> {
    db.has_pending(instance_name)
        .then(|| prepare_pending_messages(db, instance_name))
        .flatten()
}

/// Commit a deferred delivery ack — advance cursor and set status.
pub fn commit_delivery_ack(db: &HcomDb, ack: &super::DeliveryAck) {
    // Forward-only: a delayed ack must not rewind a newer concurrent delivery.
    // Cursor and announcement move together so a partial ack can't re-announce.
    // A batch read from a row that stop + resume has since replaced is void.
    match db.ack_hook_delivery(
        &ack.instance_name,
        ack.last_event_id,
        ack.mark_announced,
        ack.created_at,
    ) {
        Ok(true) => {}
        Ok(false) => {
            log::log_info(
                "hooks",
                "commit_delivery_ack.row_replaced",
                &format!("instance={} up_to={}", ack.instance_name, ack.last_event_id),
            );
            return;
        }
        Err(e) => crate::log::log_error("hooks", "commit_delivery_ack", &format!("{e}")),
    }

    lifecycle::set_status(
        db,
        &ack.instance_name,
        ST_ACTIVE,
        &ack.status_context,
        lifecycle::StatusUpdate {
            msg_ts: &ack.msg_ts,
            ..Default::default()
        },
    );
}

/// Prepare raw messages into a PreparedDelivery without committing cursor/status.
///
/// Cursor advance and status update are deferred to `commit_delivery_ack`.
fn prepare_raw_messages(
    db: &HcomDb,
    instance_name: &str,
    raw_messages: Vec<Message>,
) -> Option<PreparedDelivery> {
    if raw_messages.is_empty() {
        return None;
    }

    let messages: Vec<Value> = raw_messages.iter().map(message_to_value).collect();
    let deliver = limit_delivery_messages(&messages);
    let formatted = format_messages_json_for_instance(db, &deliver, instance_name);

    let sender = deliver
        .first()
        .and_then(|m| m.get("from").and_then(|v| v.as_str()))
        .unwrap_or("unknown");
    let sender_display = identity::get_display_name(db, sender);
    let last_id = deliver
        .last()
        .and_then(|m| m.get("event_id").and_then(|v| v.as_i64()))
        .unwrap_or(0);
    let msg_ts = deliver
        .last()
        .and_then(|m| m.get("timestamp").and_then(|v| v.as_str()))
        .unwrap_or("")
        .to_string();

    Some(PreparedDelivery {
        messages: deliver,
        formatted,
        ack: super::DeliveryAck {
            instance_name: instance_name.to_string(),
            created_at: db
                .get_instance_full(instance_name)
                .ok()
                .flatten()
                .map(|row| row.created_at),
            last_event_id: last_id,
            status_context: format!("deliver:{}", sender_display),
            msg_ts,
            mark_announced: false,
        },
    })
}

/// Fetch unread messages, update cursor, set delivery status.
///
/// Returns (delivered_messages, formatted_json). Empty vec and None if no messages.
/// Callers that need additional formatting can use the returned messages vec.
///
pub fn deliver_pending_messages(db: &HcomDb, instance_name: &str) -> (Vec<Value>, Option<String>) {
    let raw_messages = db.get_unread_messages(instance_name);
    let Some(prepared) = prepare_raw_messages(db, instance_name, raw_messages) else {
        return (vec![], None);
    };
    commit_delivery_ack(db, &prepared.ack);
    (prepared.messages, Some(prepared.formatted))
}

/// Result of [`poll_messages`].
pub struct PollResult {
    /// True if a message was delivered (Stop/SubagentStop should be blocked
    /// so Claude sees `output` on its next turn instead of ending).
    pub delivered: bool,
    /// `{"decision":"block","reason":...}` when `delivered`, else `None`.
    pub output: Option<Value>,
    pub timed_out: bool,
    /// Deferred cursor/status commit. Caller must call `commit_delivery_ack`
    /// only after `output` has been successfully written to stdout — never
    /// before, since Claude only reads `output` on exit 0 and a premature
    /// commit would advance the cursor past a message Claude never saw.
    pub ack: Option<super::DeliveryAck>,
}

/// Stop hook polling loop — NOT used by main PTY path.
///
/// Runs for: headless instances and subagent polling.
/// Main PTY path bypasses this (HCOM_PTY_MODE=1, PTY wrapper handles injection).
///
/// Uses select() on a TCP socket for efficient wake-on-message delivery.
/// Senders call `crate::notify::wake` (kind=`hook`) to wake the select().
///
/// Always exits 0: Claude ignores stdout JSON on exit 2 for Stop/SubagentStop
/// (stderr-only feedback), so a delivered message must go out as exit 0 +
/// `{"decision":"block"}` or Claude never sees it.
pub fn poll_messages(
    db: &HcomDb,
    instance_name: &str,
    timeout_secs: u64,
    is_background: bool,
) -> PollResult {
    match poll_messages_inner(db, instance_name, timeout_secs, is_background) {
        Ok(result) => result,
        Err(e) => {
            log::log_error(
                "hooks",
                "hook.error",
                &format!("hook=poll_messages err={}", e),
            );
            PollResult {
                delivered: false,
                output: None,
                timed_out: false,
                ack: None,
            }
        }
    }
}

fn poll_messages_inner(
    db: &HcomDb,
    instance_name: &str,
    timeout_secs: u64,
    is_background: bool,
) -> Result<PollResult> {
    // Check instance exists. Its created_at is the launch this poll speaks
    // for, read before the notify port is advertised so a stop+resume racing
    // the registration is still seen as a different launch.
    let Some(instance_data) = db
        .get_instance_full(instance_name)
        .context("DB error checking instance")?
    else {
        return Ok(PollResult {
            delivered: false,
            output: None,
            timed_out: false,
            ack: None,
        });
    };

    // Setup TCP notification socket
    let (notify_server, tcp_mode) = setup_tcp_notification(instance_name);
    let notify_port = notify_server
        .as_ref()
        .and_then(|s| s.local_addr().ok())
        .map(|a| a.port());

    // Register TCP mode
    let mut updates = serde_json::Map::new();
    updates.insert("tcp_mode".into(), serde_json::json!(tcp_mode));
    instances::update_instance_position(db, instance_name, &updates);

    // Register hook notify endpoint
    if let Some(port) = notify_port {
        register_hook_notify_port(db, instance_name, port);
    }

    // Set listening status
    lifecycle::set_status(db, instance_name, ST_LISTENING, "", Default::default());

    let start = Instant::now();
    let timeout = Duration::from_secs(timeout_secs);

    let result = poll_loop(
        db,
        instance_name,
        instance_data.created_at,
        timeout,
        start,
        is_background,
        notify_server.as_ref(),
    );

    // Cleanup: close socket, remove notify endpoint
    drop(notify_server);
    if let Some(port) = notify_port {
        delete_hook_notify_endpoint(db, instance_name, port);
    }

    result
}

fn poll_loop(
    db: &HcomDb,
    instance_name: &str,
    created_at: f64,
    timeout: Duration,
    start: Instant,
    is_background: bool,
    notify_server: Option<&TcpListener>,
) -> Result<PollResult> {
    let empty = || PollResult {
        delivered: false,
        output: None,
        timed_out: false,
        ack: None,
    };
    let mut waited = false;
    while start.elapsed() < timeout {
        // Poll for messages BEFORE select to catch transition gap
        // Delivering here extends the turn, so `--no-wake` mail alone keeps waiting.
        let raw_messages = if db.has_pending(instance_name) {
            db.get_unread_messages(instance_name)
        } else {
            vec![]
        };

        // Stopped (row deleted) or stopped and resumed (row recreated): the
        // waiting process no longer speaks for this name. Checked after the
        // read: created_at only moves forward, so a row unchanged now was ours
        // during the read, while checking first would let a resume in between
        // hand this poll mail meant for the new launch.
        let Some(instance_data) = db.get_instance_full(instance_name)? else {
            return Ok(empty());
        };
        if instance_data.created_at != created_at {
            return Ok(empty());
        }

        if !raw_messages.is_empty() {
            // Orphan detection: don't deliver if parent died.
            // Only check after we've waited at least once — on the first iteration stdin
            // may legitimately be closed (e.g. subprocess invocation via `input=...`).
            if waited && !is_background && check_stdin_closed() {
                return Ok(empty());
            }

            if let Some(prepared) = prepare_raw_messages(db, instance_name, raw_messages) {
                // Do NOT commit the ack here — the caller must only advance
                // the cursor after `output` is actually flushed to stdout.
                // Claude discards stdout JSON on exit 2, so this must be
                // reported via exit 0 + decision:block for Claude to see it.
                let output = serde_json::json!({
                    "decision": "block",
                    "reason": prepared.formatted,
                });
                return Ok(PollResult {
                    delivered: true,
                    output: Some(output),
                    timed_out: false,
                    ack: Some(prepared.ack),
                });
            }
        }

        // Calculate remaining time
        let elapsed = start.elapsed();
        if elapsed >= timeout {
            break;
        }
        let remaining = timeout - elapsed;

        // TCP select for notifications (or fallback poll). Relay imports
        // (pull.rs) call `crate::notify::wake_all` after every batch, so the
        // TCP wake fires as soon as remote events land — no separate relay
        // polling needed.
        let wait_time = if notify_server.is_some() {
            remaining.min(Duration::from_secs(30))
        } else {
            remaining.min(Duration::from_millis(100))
        };

        if let Some(server) = notify_server {
            // Block until a wake-up connection arrives instead of busy-looping
            if crate::sys::net::wait_readable(server, wait_time) {
                // Drain all pending connections
                if let Err(e) = server.set_nonblocking(true) {
                    log::log_warn(
                        "hooks",
                        "poll.nonblocking_failed",
                        &format!("set_nonblocking failed: {e}, skipping drain"),
                    );
                } else {
                    while let Ok((conn, _)) = server.accept() {
                        drop(conn);
                    }
                }
            }
        } else {
            std::thread::sleep(wait_time);
        }

        waited = true;

        // Update heartbeat (also re-asserts tcp_mode=1 for self-healing)
        let _ = db.update_heartbeat(instance_name);
    }

    // Timeout reached
    Ok(PollResult {
        delivered: false,
        output: None,
        timed_out: true,
        ack: None,
    })
}

/// Check if stdin is closed (orphan detection heuristic).
///
/// Piped stdin (normal for hook subprocess invocation) always gets POLLHUP
/// after the payload is consumed — this is NOT an orphan signal. Only check
/// POLLERR (broken pipe) and POLLNVAL (fd was closed/invalidated).
///
fn check_stdin_closed() -> bool {
    crate::sys::io::stdin_appears_broken()
}

/// Create TCP server socket for instant message wake notifications.
fn setup_tcp_notification(instance_name: &str) -> (Option<TcpListener>, bool) {
    match TcpListener::bind("127.0.0.1:0") {
        Ok(listener) => {
            listener.set_nonblocking(true).unwrap_or(());
            (Some(listener), true)
        }
        Err(e) => {
            log::log_error(
                "hooks",
                "hook.error",
                &format!("hook=tcp_notification instance={} err={}", instance_name, e),
            );
            (None, false)
        }
    }
}

/// Register hook notify port in DB.
fn register_hook_notify_port(db: &HcomDb, instance_name: &str, port: u16) {
    if let Err(e) = db.upsert_notify_endpoint(instance_name, "hook", port) {
        log::log_warn(
            "native",
            "hooks.register_notify_fail",
            &format!(
                "Failed to register hook notify port for {}: {}",
                instance_name, e
            ),
        );
    }
}

/// Remove hook notify endpoint from DB.
/// Remove only this poll's port: a resumed launch may have registered its own.
fn delete_hook_notify_endpoint(db: &HcomDb, instance_name: &str, port: u16) {
    let _ = db.conn().execute(
        "DELETE FROM notify_endpoints WHERE instance = ? AND kind = 'hook' AND port = ?",
        params![instance_name, port],
    );
}

/// Inject bootstrap text if not already announced.
///
/// Idempotent — checks name_announced flag and only injects once
/// per instance lifecycle. Returns bootstrap text if injection needed,
/// None if already announced.
///
pub fn inject_bootstrap_once(
    db: &HcomDb,
    ctx: &HcomContext,
    instance_name: &str,
    instance_data: &InstanceRow,
    tool: &str,
) -> Option<String> {
    if instance_data.name_announced != 0 {
        return None;
    }

    let bootstrap_text = bootstrap::get_bootstrap(db, ctx, instance_name, tool);

    // Mark as announced
    let mut updates = serde_json::Map::new();
    updates.insert("name_announced".into(), serde_json::json!(true));
    instances::update_instance_position(db, instance_name, &updates);

    Some(bootstrap_text)
}

/// The bootstrap for a conversation whose launch instructions carry another
/// agent's name (Codex and Grok take theirs as launch arguments).
pub(crate) fn renamed_bootstrap(
    db: &HcomDb,
    ctx: &HcomContext,
    instance_name: &str,
    launched_name: &str,
    tool: &str,
) -> String {
    format!(
        "This conversation's hcom name is '{instance_name}', not '{launched_name}'. \
         Use --name {instance_name}. This replaces your earlier hcom instructions.\n\n{}",
        bootstrap::get_bootstrap(db, ctx, instance_name, tool)
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TranscriptOwnerResolution {
    Owner(String),
    Ambiguous(Vec<String>),
    Unknown,
}

/// Resolve Claude ownership from bounded, structured transcript/session evidence.
///
/// Only envelope metadata is inspected. Ordinary message content, summaries,
/// tool output, bootstrap text, and `[hcom:name]` markers are intentionally out
/// of scope for lineage resolution.
pub(crate) fn resolve_claude_transcript_owner(
    db: &HcomDb,
    transcript_path: &str,
    incoming_session_id: Option<&str>,
) -> Result<TranscriptOwnerResolution> {
    const MAX_BYTES: usize = 512 * 1024;
    const MAX_RECORDS: usize = 2048;

    let mut owners = BTreeSet::new();
    let mut structured_session_ids = BTreeSet::new();

    let incoming_is_validated = match incoming_session_id.filter(|value| !value.is_empty()) {
        Some(session_id) => db.get_validated_claude_session_owner(session_id)?.is_some(),
        None => false,
    };
    if incoming_is_validated && let Some(session_id) = incoming_session_id {
        // A hook-provided incoming ID is only self-authenticating after a
        // trusted SessionStart or prior structured-lineage validation.
        structured_session_ids.insert(session_id.to_string());
    }

    if !transcript_path.is_empty() {
        owners.extend(db.get_instances_by_transcript_path(transcript_path)?);

        match std::fs::File::open(transcript_path) {
            Ok(file) => {
                // Head-biased by design: fork ancestry is copied into the first
                // records, and SessionStart must never stall on a huge transcript.
                let mut input = Vec::with_capacity(MAX_BYTES + 1);
                file.take((MAX_BYTES + 1) as u64).read_to_end(&mut input)?;
                let input_is_truncated = input.len() > MAX_BYTES;
                input.truncate(MAX_BYTES);
                for line in input
                    .split_inclusive(|byte| *byte == b'\n')
                    .take(MAX_RECORDS)
                {
                    // The bounded read may end in the middle of a UTF-8 code
                    // point or JSON record. Ignore only that incomplete tail
                    // rather than failing after valid earlier rows.
                    if input_is_truncated && !line.ends_with(b"\n") {
                        break;
                    }
                    let Ok(line) = std::str::from_utf8(line) else {
                        continue;
                    };
                    let Ok(value) = serde_json::from_str::<Value>(line) else {
                        continue;
                    };
                    for session_id in [
                        value.get("sessionId").and_then(Value::as_str),
                        value.get("session_id").and_then(Value::as_str),
                    ]
                    .into_iter()
                    .flatten()
                    .filter(|value| !value.is_empty())
                    {
                        // Claude rewrites top-level IDs to the new fork UUID.
                        // Until that incoming binding is validated, the same ID
                        // cannot prove its own ownership. Different top-level
                        // IDs remain useful structured ancestry evidence.
                        if incoming_session_id != Some(session_id) || incoming_is_validated {
                            structured_session_ids.insert(session_id.to_string());
                        }
                    }
                    if let Some(session_id) = value
                        .get("message")
                        .and_then(|message| message.get("session_id"))
                        .and_then(Value::as_str)
                        .filter(|value| !value.is_empty())
                    {
                        // Envelope message.session_id is independent structured
                        // provenance and may legitimately equal the current ID.
                        structured_session_ids.insert(session_id.to_string());
                    }
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }

    for session_id in structured_session_ids {
        if let Some(owner) = db.get_session_binding(&session_id)? {
            owners.insert(owner);
        }
    }

    Ok(match owners.len() {
        0 => TranscriptOwnerResolution::Unknown,
        1 => TranscriptOwnerResolution::Owner(owners.into_iter().next().unwrap()),
        _ => TranscriptOwnerResolution::Ambiguous(owners.into_iter().collect()),
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ClaudeIdentityEvidence {
    pub process_binding: Option<(Option<String>, String)>,
    pub process_session_id: Option<String>,
    pub process_owner: Option<String>,
    pub session_owner: Option<String>,
    pub validated_session_owner: Option<String>,
    pub owners_disagree: bool,
    pub lineage_scanned: bool,
    pub lineage: TranscriptOwnerResolution,
}

/// Load the identity facts shared by SessionStart and ordinary Claude hooks.
///
/// The caller supplies only the lineage-scan policy; owner selection remains
/// local to each resolution path.
pub(crate) fn load_claude_identity_evidence(
    db: &HcomDb,
    process_id: &str,
    session_id: &str,
    transcript_path: &str,
    should_scan_lineage: impl FnOnce(&ClaudeIdentityEvidence) -> bool,
) -> Result<ClaudeIdentityEvidence> {
    let process_binding = db.get_process_binding_full(process_id)?;
    let process_session_id = process_binding
        .as_ref()
        .and_then(|(session_id, _)| session_id.clone());
    let process_owner = process_binding
        .as_ref()
        .map(|(_, instance_name)| instance_name.clone());
    let session_owner = if session_id.is_empty() {
        None
    } else {
        db.get_session_binding(session_id)?
    };
    let validated_session_owner = if session_id.is_empty() {
        None
    } else {
        db.get_validated_claude_session_owner(session_id)?
    };
    let owners_disagree = matches!(
        (&process_owner, &session_owner),
        (Some(process_owner), Some(session_owner)) if process_owner != session_owner
    );

    let mut evidence = ClaudeIdentityEvidence {
        process_binding,
        process_session_id,
        process_owner,
        session_owner,
        validated_session_owner,
        owners_disagree,
        lineage_scanned: false,
        lineage: TranscriptOwnerResolution::Unknown,
    };
    evidence.lineage_scanned = should_scan_lineage(&evidence);
    if evidence.lineage_scanned {
        evidence.lineage = resolve_claude_transcript_owner(
            db,
            transcript_path,
            (!session_id.is_empty()).then_some(session_id),
        )?;
    }
    Ok(evidence)
}

/// Initialize instance context from hook data via binding lookup.
///
/// Hooks only run in hcom-launched Claude processes, but one process can
/// switch sessions (`/resume`, `/clear`, `/branch`, `--fork-session`) while
/// its process binding still names the previous generation's owner. So
/// structured session/transcript identity wins over a conflicting process
/// binding. Transcript scanning stays off the common hot path: it runs only
/// when the session is unbound or its binding has not yet been validated.
///
/// Returns (instance_name, metadata_updates, is_matched_resume). A hook with
/// no hcom process id never resolves an identity.
pub fn init_hook_context(
    db: &HcomDb,
    ctx: &HcomContext,
    session_id: &str,
    transcript_path: &str,
) -> (Option<String>, serde_json::Map<String, Value>, bool) {
    let Some(process_id) = ctx.process_id.as_deref() else {
        return (None, serde_json::Map::new(), false);
    };
    let start = Instant::now();
    let evidence = match load_claude_identity_evidence(
        db,
        process_id,
        session_id,
        transcript_path,
        |evidence| {
            let binding_needs_validation = evidence.session_owner.is_some()
                && evidence.validated_session_owner.as_ref() != evidence.session_owner.as_ref();
            evidence.session_owner.is_none() || binding_needs_validation
        },
    ) {
        Ok(evidence) => evidence,
        Err(error) => {
            log::log_warn(
                "hooks",
                "init_hook_context.identity_evidence_error",
                &format!(
                    "session_id={} transcript_path={} process_id={:?} err={}",
                    session_id, transcript_path, ctx.process_id, error
                ),
            );
            return (None, serde_json::Map::new(), false);
        }
    };
    let evidence_ms = start.elapsed().as_secs_f64() * 1000.0;
    let historical_process_binding = evidence
        .process_session_id
        .as_deref()
        .filter(|bound_session_id| !bound_session_id.is_empty())
        .is_some_and(|bound_session_id| bound_session_id != session_id);

    let instance_name = if let Some(validated_owner) = evidence.validated_session_owner.clone() {
        Some(validated_owner)
    } else if evidence.lineage_scanned {
        match &evidence.lineage {
            TranscriptOwnerResolution::Owner(owner) => Some(owner.clone()),
            TranscriptOwnerResolution::Ambiguous(owners) => {
                log::log_warn(
                    "hooks",
                    "init_hook_context.identity_ambiguous",
                    &format!(
                        "session_id={} transcript_path={} process_id={:?} process_owner={:?} session_owner={:?} transcript_owners={:?}",
                        session_id,
                        transcript_path,
                        ctx.process_id,
                        evidence.process_owner,
                        evidence.session_owner,
                        owners,
                    ),
                );
                None
            }
            TranscriptOwnerResolution::Unknown => {
                if evidence.session_owner.is_some() {
                    log::log_warn(
                        "hooks",
                        "init_hook_context.unvalidated_session_rejected",
                        &format!(
                            "session_id={} transcript_path={} process_id={:?} process_owner={:?} session_owner={:?}",
                            session_id,
                            transcript_path,
                            ctx.process_id,
                            evidence.process_owner,
                            evidence.session_owner,
                        ),
                    );
                    None
                } else if historical_process_binding {
                    log::log_warn(
                        "hooks",
                        "init_hook_context.historical_process_rejected",
                        &format!(
                            "session_id={} transcript_path={} process_id={:?} process_session_id={:?} process_owner={:?}",
                            session_id,
                            transcript_path,
                            ctx.process_id,
                            evidence.process_session_id,
                            evidence.process_owner,
                        ),
                    );
                    None
                } else {
                    evidence.process_owner.clone()
                }
            }
        }
    } else {
        evidence
            .session_owner
            .clone()
            .or_else(|| evidence.process_owner.clone())
    };

    let Some(name) = instance_name else {
        log::log_info(
            "hooks",
            "init_hook_context.timing",
            &format!(
                "evidence_ms={:.2} total_ms={:.2} result=no_instance owners_disagree={}",
                evidence_ms,
                start.elapsed().as_secs_f64() * 1000.0,
                evidence.owners_disagree
            ),
        );
        return (None, serde_json::Map::new(), false);
    };

    // Session evidence picks among this process's identities; it never lets a
    // stopped process act for a name now attached to another launch.
    if evidence.process_owner.as_deref() != Some(name.as_str()) {
        log::log_info(
            "hooks",
            "init_hook_context.not_attached",
            &format!(
                "name={} process_owner={:?} session_id={}",
                name, evidence.process_owner, session_id
            ),
        );
        return (None, serde_json::Map::new(), false);
    }

    let mut updates = serde_json::Map::new();
    updates.insert(
        "directory".into(),
        Value::String(ctx.cwd.to_string_lossy().to_string()),
    );
    if !transcript_path.is_empty() {
        updates.insert(
            "transcript_path".into(),
            Value::String(transcript_path.to_string()),
        );
    }
    if ctx.is_background
        && let Some(ref bg_name) = ctx.background_name
    {
        updates.insert("background".into(), serde_json::json!(true));
        let log_file = ctx.hcom_dir.join(".tmp").join("logs").join(bg_name);
        updates.insert(
            "background_log_file".into(),
            Value::String(log_file.to_string_lossy().to_string()),
        );
    }

    let instance = db.get_instance_full(&name).ok().flatten();
    let is_matched_resume = !session_id.is_empty()
        && instance
            .as_ref()
            .is_some_and(|data| data.session_id.as_deref() == Some(session_id));

    if is_matched_resume
        && matches!(&evidence.lineage, TranscriptOwnerResolution::Owner(owner) if owner == &name)
        && evidence.session_owner.as_deref() == Some(name.as_str())
        && let Err(error) = db.mark_claude_session_validated(session_id, &name)
    {
        log::log_warn(
            "hooks",
            "init_hook_context.validation_cache_write_failed",
            &format!("session_id={} owner={} err={}", session_id, name, error),
        );
    }

    if evidence.lineage_scanned
        && matches!(&evidence.lineage, TranscriptOwnerResolution::Owner(owner) if owner == &name)
        && !is_matched_resume
    {
        log::log_warn(
            "hooks",
            "init_hook_context.unpromoted_lineage_rejected",
            &format!(
                "session_id={} owner={} primary_session={:?} total_ms={:.2}",
                session_id,
                name,
                instance.as_ref().and_then(|row| row.session_id.as_deref()),
                start.elapsed().as_secs_f64() * 1000.0,
            ),
        );
        return (None, serde_json::Map::new(), false);
    }

    log::log_info(
        "hooks",
        "init_hook_context.timing",
        &format!(
            "instance={} evidence_ms={:.2} total_ms={:.2} validated={} owners_disagree={}",
            name,
            evidence_ms,
            start.elapsed().as_secs_f64() * 1000.0,
            evidence.validated_session_owner.is_some(),
            evidence.owners_disagree,
        ),
    );

    (Some(name), updates, is_matched_resume)
}

/// Wake an instance's hook poll loop via TCP connection.
///
/// Best-effort: opens DB, finds hook wake endpoint, sends brief TCP connect.
/// Wraps `crate::notify::wake` with kind=`hook` for the hook poll path —
/// PTY/listen wakes go through `crate::notify::wake` directly.
///
pub fn notify_hook_instance(instance_name: &str) {
    if let Ok(db) = HcomDb::open() {
        notify_hook_instance_with_db(&db, instance_name);
    }
}

/// Wake hook poll loop with an existing DB handle.
pub fn notify_hook_instance_with_db(db: &HcomDb, instance_name: &str) {
    crate::notify::wake(db, instance_name, &[crate::notify::WakeKind::Hook]);
}

/// Stop instance: log snapshot, clean bindings, delete row.
///
/// Handles: snapshot capture, session/process/notify/subscription cleanup,
/// life event logging, and instance deletion.
pub fn stop_instance(
    db: &HcomDb,
    instance_name: &str,
    initiated_by: &str,
    reason: &str,
) -> StopOutcome {
    stop_instance_inner(db, instance_name, initiated_by, reason, false, 0, None)
}

/// Stop a row only while it still owns the inspected dead process incarnation.
pub(crate) fn stop_instance_if_pid_identity(
    db: &HcomDb,
    instance_name: &str,
    initiated_by: &str,
    reason: &str,
    pid: u32,
    pid_identity: &str,
) -> StopOutcome {
    // Hold the write lock from identity verification through child teardown
    // and parent deletion. A rebind must not leave a live parent's children
    // deleted by a stale cleanup pass.
    let mut outcome = None;
    let result = db.with_write_scope(|| {
        let stopped = stop_instance_inner(
            db,
            instance_name,
            initiated_by,
            reason,
            false,
            0,
            Some((pid, pid_identity)),
        );
        let complete = stopped == StopOutcome::Stopped;
        outcome = Some(stopped);
        if !complete {
            anyhow::bail!("guarded stop did not complete");
        }
        Ok(())
    });
    match (result, outcome) {
        (_, Some(outcome @ (StopOutcome::AlreadyStopped | StopOutcome::RetryableError(_)))) => {
            outcome
        }
        (Ok(()), Some(outcome)) => outcome,
        (Ok(()), None) => unreachable!("write scope did not run"),
        (Err(error), _) => StopOutcome::RetryableError(error.to_string()),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StopOutcome {
    Stopped,
    AlreadyStopped,
    RetryableError(String),
}

pub(crate) fn stop_placeholder_instance(
    db: &HcomDb,
    instance_name: &str,
    initiated_by: &str,
    reason: &str,
) -> StopOutcome {
    stop_instance_inner(db, instance_name, initiated_by, reason, true, 0, None)
}

/// Max recursion depth for subagent cleanup. Prevents stack overflow if DB
/// corruption creates a parent_session_id cycle.
const MAX_STOP_DEPTH: u32 = 10;

fn child_instance_names(db: &HcomDb, column: &str, value: &str) -> Result<Vec<String>> {
    let sql = match column {
        "parent_session_id" => "SELECT name FROM instances WHERE parent_session_id = ?",
        "parent_name" => "SELECT name FROM instances WHERE parent_name = ?",
        _ => anyhow::bail!("unsupported child relationship: {column}"),
    };
    let mut stmt = db.conn().prepare(sql)?;
    let rows = stmt.query_map(params![value], |row| row.get::<_, String>(0))?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

fn stop_instance_inner(
    db: &HcomDb,
    instance_name: &str,
    initiated_by: &str,
    reason: &str,
    placeholder: bool,
    depth: u32,
    pid_guard: Option<(u32, &str)>,
) -> StopOutcome {
    if depth >= MAX_STOP_DEPTH {
        log::log_warn(
            "core",
            "stop_instance.max_depth",
            &format!(
                "Recursion limit ({}) reached stopping {}; possible cycle",
                MAX_STOP_DEPTH, instance_name
            ),
        );
        return StopOutcome::RetryableError(format!(
            "recursion limit reached while stopping {instance_name}"
        ));
    }

    let instance_data = match db.get_instance_full(instance_name) {
        Ok(Some(data)) => data,
        Ok(None) => return StopOutcome::AlreadyStopped,
        Err(e) => {
            return StopOutcome::RetryableError(format!(
                "could not read instance {instance_name}: {e}"
            ));
        }
    };

    if let Some((expected_pid, expected_identity)) = pid_guard {
        if instance_data.pid != Some(expected_pid as i64) {
            return StopOutcome::AlreadyStopped;
        }
        match db.get_instance_pid_identity(instance_name) {
            Ok(Some(identity)) if identity == expected_identity => {}
            Ok(_) => return StopOutcome::AlreadyStopped,
            Err(e) => {
                return StopOutcome::RetryableError(format!(
                    "could not verify process identity for {instance_name}: {e}"
                ));
            }
        }
    }

    // Kill headless processes (background=true), unless only the conversation
    // ended: after /clear or /resume the same process runs the next one.
    let pid = instance_data.pid;
    let kill_process =
        instance_data.background != 0 && !matches!(reason, "exit:clear" | "exit:resume");
    // After a reboot or crash the PID may belong to an unrelated process now
    // (stored identity mismatch): never signal it or track it as an orphan.
    // A merely dead leader still gets its group signalled, which reaches any
    // children it left behind.
    // From another PID namespace the number says nothing: only track it, as the
    // row recorded it, for a caller who can tell.
    let foreign = instance_data.pid_in_foreign_namespace();
    if pid_guard.is_none()
        && let Some(pid_val) = pid
        && (foreign || !instance_data.pid_reused(pid_val as u32))
    {
        let pid_u32 = pid_val as u32;
        if kill_process && !foreign {
            // Graceful-then-forceful group kill: terminate_group (Unix: SIGTERM;
            // Windows: forceful process-tree kill) → poll up to 2s for exit →
            // kill_group (Unix: SIGKILL; Windows: tree kill again). The poll also
            // waits out Windows' asynchronous TerminateProcess.
            use crate::sys::process::GroupSignal;
            if crate::sys::process::terminate_group(pid_u32) == GroupSignal::Sent {
                let mut dead = false;
                for _ in 0..20 {
                    std::thread::sleep(Duration::from_millis(100));
                    if !crate::sys::process::is_alive(pid_u32) {
                        dead = true;
                        break;
                    }
                }
                if !dead {
                    crate::sys::process::kill_group(pid_u32);
                }
            }
            // NotFound/PermissionDenied from initial signal is fine — process already gone or foreign
        } else {
            // The row is about to go: remember a surviving process.
            if foreign || crate::sys::process::is_alive(pid_u32) {
                let mut terminal = crate::terminal::resolve_terminal_info(
                    instance_data.terminal_preset_effective.as_deref(),
                    instance_data.launch_context.as_deref(),
                );
                if terminal.process_id.is_empty()
                    && let Ok(process_id) = db.conn().query_row(
                        "SELECT process_id FROM process_bindings WHERE instance_name = ?",
                        params![instance_name],
                        |row| row.get(0),
                    )
                {
                    terminal.process_id = process_id;
                }
                let port = |kind: &str| {
                    db.conn()
                        .query_row(
                            "SELECT port FROM notify_endpoints WHERE instance = ? AND kind = ?",
                            params![instance_name, kind],
                            |row| row.get(0),
                        )
                        .unwrap_or(0)
                };
                let mut process = crate::pidtrack::TrackedProcess {
                    pid: pid_u32,
                    tool: instance_data.tool.clone(),
                    names: vec![instance_name.to_string()],
                    launched_at: crate::shared::time::now_epoch_f64(),
                    directory: instance_data.directory.clone(),
                    terminal,
                    session_id: instance_data.session_id.clone().unwrap_or_default(),
                    notify_port: port("pty"),
                    inject_port: port("inject"),
                    tag: instance_data.tag.clone().unwrap_or_default(),
                    pid_identity: instance_data.pid_identity().unwrap_or_default(),
                    pid_namespace: instance_data.pid_namespace().unwrap_or_default(),
                };
                if !foreign {
                    process = process.observed();
                }
                crate::pidtrack::track_or_log(db, &process);
                log::log_info(
                    "stop",
                    "pidtrack_recorded",
                    &format!(
                        "pid={pid_val} instance={instance_name} preset={} pane_id={}",
                        process.terminal.preset_name, process.terminal.pane_id
                    ),
                );
            }
        }
    }

    // Capture wake ports BEFORE cleanup deletes them; we'll fire wakes after
    // delete so any remaining listeners see the row is gone.
    let wake_ports = crate::notify::snapshot_wake_ports(db, instance_name);

    // Prepare snapshot before delete (preserves data for transcript access)
    // Use Option values directly so None serializes as JSON null
    let snapshot = serde_json::json!({
        "name": instance_name,
        "transcript_path": instance_data.transcript_path,
        "session_id": instance_data.session_id,
        "tool": instance_data.tool,
        "directory": instance_data.directory,
        "parent_name": instance_data.parent_name,
        "parent_session_id": instance_data.parent_session_id,
        "tag": instance_data.tag,
        "wait_timeout": instance_data.wait_timeout,
        "subagent_timeout": instance_data.subagent_timeout,
        "hints": instance_data.hints,
        "pid": instance_data.pid,
        "created_at": instance_data.created_at,
        "last_seen": instance_data.last_seen,
        "background": instance_data.background,
        "agent_id": instance_data.agent_id,
        "name_announced": instance_data.name_announced,
        "launch_args": instance_data.launch_args,
        "origin_device_id": instance_data.origin_device_id,
        "background_log_file": instance_data.background_log_file,
        "last_event_id": instance_data.last_event_id,
    });

    // Snapshot both child sets before deleting the parent. Only the teardown
    // winner processes them, but it still needs relationships that may be
    // cascaded or otherwise obscured by the parent deletion.
    let session_subagents = match instance_data.session_id.as_deref() {
        Some(session_id) => match child_instance_names(db, "parent_session_id", session_id) {
            Ok(children) => children,
            Err(e) => {
                return StopOutcome::RetryableError(format!(
                    "could not enumerate session children of {instance_name}: {e}"
                ));
            }
        },
        None => Vec::new(),
    };
    let native_children = match child_instance_names(db, "parent_name", instance_name) {
        Ok(children) => children,
        Err(e) => {
            return StopOutcome::RetryableError(format!(
                "could not enumerate native children of {instance_name}: {e}"
            ));
        }
    };

    // A guarded stop only knows the parent's process incarnation is gone.
    // Children without a process of their own (native subagents) ran inside
    // it, so they are gone too and are retired with it. A child that has its
    // own tracked process may outlive the parent: defer to its own cleanup,
    // after which a later pass can finalize the parent. Children are stopped
    // before the parent is deleted so a failed child stop stays retryable.
    if pid_guard.is_some() {
        for child in session_subagents.iter().chain(&native_children) {
            match db.get_instance_full(child) {
                Ok(Some(row)) if row.pid.is_some() => {
                    return StopOutcome::RetryableError(format!(
                        "guarded stop deferred while {instance_name} has child {child} with its own process"
                    ));
                }
                Ok(_) => {}
                Err(e) => {
                    return StopOutcome::RetryableError(format!(
                        "could not read child {child} of {instance_name}: {e}"
                    ));
                }
            }
        }
    }

    for sub_name in &session_subagents {
        if let StopOutcome::RetryableError(error) = stop_instance_inner(
            db,
            sub_name,
            initiated_by,
            "parent_stopped",
            false,
            depth + 1,
            None,
        ) {
            log::log_warn(
                "hooks",
                "finalize.child_stop_incomplete",
                &format!("parent={instance_name} child={sub_name} err={error}"),
            );
            return StopOutcome::RetryableError(format!(
                "could not stop child {sub_name}: {error}"
            ));
        }
    }

    for child in &native_children {
        if let StopOutcome::RetryableError(error) = stop_instance_inner(
            db,
            child,
            initiated_by,
            "parent_stopped",
            false,
            depth + 1,
            None,
        ) {
            log::log_warn(
                "hooks",
                "finalize.child_stop_incomplete",
                &format!("parent={instance_name} child={child} err={error}"),
            );
            return StopOutcome::RetryableError(format!("could not stop child {child}: {error}"));
        }
    }

    // Publish the winner's pre-delete snapshot in the same transaction that
    // deletes the row and its control-plane state. Event failure rolls the
    // deletion back, so another invocation can retry the whole teardown.
    let mut event_data = serde_json::json!({
        "action": "stopped",
        "by": initiated_by,
        "reason": reason,
        "snapshot": snapshot,
    });
    if placeholder {
        event_data["placeholder"] = serde_json::json!(true);
    }
    let finalize_result = if let Some((expected_pid, expected_identity)) = pid_guard {
        db.finalize_instance_stop_if_pid_identity(
            instance_name,
            instance_data.created_at,
            instance_data.session_id.as_deref(),
            instance_data.agent_id.as_deref(),
            (expected_pid, expected_identity),
            &event_data,
        )
    } else {
        db.finalize_instance_stop(
            instance_name,
            instance_data.created_at,
            instance_data.session_id.as_deref(),
            instance_data.agent_id.as_deref(),
            &event_data,
        )
    };
    match finalize_result {
        Ok(true) => {}
        Ok(false) => return StopOutcome::AlreadyStopped,
        Err(e) => {
            log::log_warn(
                "hooks",
                "finalize.transaction_failed",
                &format!("instance={instance_name} err={e}"),
            );
            return StopOutcome::RetryableError(format!(
                "could not finalize stop for {instance_name}: {e}"
            ));
        }
    }

    // Capabilities are scoped to the deleted actor. Root teardown also
    // revokes every child token in the shared Claude session and drops
    // outstanding stop-claim correlation records.
    let _ = db.revoke_claude_actor_capabilities_for_instance(instance_name);
    if let Some(ref session_id) = instance_data.session_id {
        let _ = db.revoke_claude_actor_capabilities_for_session(session_id);
        let _ = db.kv_delete_prefix(&format!("subagent_stop_inflight:{session_id}:"));
        if instance_data.parent_name.is_none() {
            let _ = db.kv_delete_prefix(&super::claude_mod::session_prefix(session_id));
            let _ = db.kv_set(&super::claude::background_job_key(session_id), None);
        }
    }

    // Notify remaining listeners AFTER delete (so they see the row is gone)
    crate::notify::wake_ports(&wake_ports, crate::notify::WAKE_TARGETED_MS);

    // Trigger relay push (best-effort)
    crate::relay::spawn_background_push();
    StopOutcome::Stopped
}

/// What happens to the process behind a soft-stopped identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SoftStop {
    /// The process lives on and may take more turns (Antigravity loop end,
    /// OMP soft stop), so its subscriptions stay live. The hard stop that
    /// eventually retires the row saves them for `hcom r`.
    ProcessContinues,
    /// The process now runs another identity (session switch): this one's
    /// subscriptions are saved to the snapshot and removed.
    IdentityRetired,
}

/// Soft session end for Antigravity: mark inactive without deleting the `instances` row.
///
/// agy has no process-death hook — its hook set is only PreToolUse/PostToolUse/
/// PreInvocation/PostInvocation/Stop. We synthesize "SessionEnd" from `Stop`, which
/// fires when an *execution loop* terminates, NOT when the process dies: the agy
/// editor stays alive and routinely runs more turns after a `Stop` (observed in the
/// wild — instances soft-stopped here go straight back to listening/active). So the
/// hook path must never hard-delete: doing so would strand a still-running agent.
/// agy's real teardown is the PTY exit (`cleanup_antigravity_pty_exit`), which sees
/// the inactive status and preserves the row for `hcom r`.
///
/// Clears session bindings (and process bindings unless `keep_process_binding`),
/// and logs a stopped life event with snapshot, but does not delete the instance row.
///
/// OMP soft-stop passes `keep_process_binding: true` so the live process can rebind
/// via `bind_session_to_process` on the next turn. Antigravity passes `false`.
pub fn soft_finalize_session(
    db: &HcomDb,
    instance_name: &str,
    reason: &str,
    updates: Option<&serde_json::Map<String, Value>>,
    keep_process_binding: bool,
    soft_stop: SoftStop,
) -> anyhow::Result<()> {
    log::log_info(
        "hooks",
        "sessionend.soft",
        &format!("instance={} reason={}", instance_name, reason),
    );

    lifecycle::try_set_status(
        db,
        instance_name,
        ST_INACTIVE,
        &format!("exit:{}", reason),
        Default::default(),
    )?;

    if let Some(updates) = updates {
        instances::update_instance_position(db, instance_name, updates);
    }

    // No row: nothing left to stop.
    let Some(instance_data) = db.get_instance_full(instance_name)? else {
        return Ok(());
    };

    let mut snapshot = serde_json::json!({
        "name": instance_name,
        "transcript_path": instance_data.transcript_path,
        "session_id": instance_data.session_id,
        "tool": instance_data.tool,
        "directory": instance_data.directory,
        "parent_name": instance_data.parent_name,
        "parent_session_id": instance_data.parent_session_id,
        "tag": instance_data.tag,
        "wait_timeout": instance_data.wait_timeout,
        "subagent_timeout": instance_data.subagent_timeout,
        "hints": instance_data.hints,
        "pid": instance_data.pid,
        "created_at": instance_data.created_at,
        "last_seen": instance_data.last_seen,
        "background": instance_data.background,
        "agent_id": instance_data.agent_id,
        "name_announced": instance_data.name_announced,
        "launch_args": instance_data.launch_args,
        "origin_device_id": instance_data.origin_device_id,
        "background_log_file": instance_data.background_log_file,
        "last_event_id": instance_data.last_event_id,
    });
    // A retired identity's subscriptions are saved before the cleanup below,
    // so the row's later hard stop carries them into the snapshot `hcom r`
    // restores from.
    let retired = soft_stop == SoftStop::IdentityRetired;
    if retired
        && let Ok(saved) = crate::db::subscriptions::subscriptions_to_save(
            db,
            instance_name,
            instance_data.created_at,
        )
    {
        snapshot["subscriptions"] = serde_json::json!(saved);
    }

    // Binding and endpoint cleanup is what makes the stop real; subscription
    // cleanup and the life event below stay best-effort.
    if let Some(ref session_id) = instance_data.session_id {
        db.conn().execute(
            "DELETE FROM session_bindings WHERE session_id = ?",
            params![session_id],
        )?;
        if !keep_process_binding {
            db.conn().execute(
                "DELETE FROM process_bindings WHERE session_id = ?",
                params![session_id],
            )?;
        }
    }

    db.delete_notify_endpoints(instance_name)?;
    if !keep_process_binding {
        db.conn().execute(
            "DELETE FROM process_bindings WHERE instance_name = ?",
            params![instance_name],
        )?;
    }
    if retired {
        let _ = db.cleanup_subscriptions(instance_name);
    }

    if let Err(e) = db.log_life_event(
        instance_name,
        "stopped",
        "session",
        &format!("exit:{}", reason),
        Some(snapshot),
    ) {
        log::log_warn(
            "hooks",
            "sessionend.soft.life_event_failed",
            &format!("log_life_event failed for {instance_name}: {e}"),
        );
    }
    Ok(())
}

/// Set inactive status, persist updates, and stop instance.
///
/// Common to SessionEnd handlers. Errors are handled internally; the returned
/// outcome is for callers that must report whether the stop completed.
pub fn finalize_session(
    db: &HcomDb,
    instance_name: &str,
    reason: &str,
    updates: Option<&serde_json::Map<String, Value>>,
) -> StopOutcome {
    log::log_info(
        "hooks",
        "sessionend",
        &format!("instance={} reason={}", instance_name, reason),
    );

    // `hcom kill` records exit:killed + its initiator before signalling, and the
    // tool's SessionEnd fires in response to that signal. Keep the kill as the
    // stop reason: overwriting it here would make whichever finalizer wins (this
    // hook, the PTY cleanup, or the kill command) record a plain session exit.
    let killed_by = db
        .get_instance_full(instance_name)
        .ok()
        .flatten()
        .filter(|inst| inst.status_context == "exit:killed")
        .map(|inst| inst.status_detail);

    if killed_by.is_none() {
        lifecycle::set_status(
            db,
            instance_name,
            ST_INACTIVE,
            &format!("exit:{}", reason),
            Default::default(),
        );
    }

    // Persist metadata updates
    if let Some(updates) = updates {
        instances::update_instance_position(db, instance_name, updates);
    }

    // Full stop_instance chain: snapshot, cleanup bindings, log, delete
    match killed_by {
        Some(initiator) if !initiator.is_empty() => {
            stop_instance(db, instance_name, &initiator, "killed")
        }
        Some(_) => stop_instance(db, instance_name, "session", "killed"),
        None => stop_instance(db, instance_name, "session", &format!("exit:{}", reason)),
    }
}

/// Whether launch `batch_id` has emitted `ready` for `instance_name`.
pub fn launch_reached_ready(db: &HcomDb, instance_name: &str, batch_id: &str) -> bool {
    db.conn()
        .query_row(
            "SELECT EXISTS(
                SELECT 1 FROM events
                WHERE type = 'life' AND instance = ?1
                  AND json_extract(data, '$.action') = 'ready'
                  AND json_extract(data, '$.batch_id') = ?2
            )",
            rusqlite::params![instance_name, batch_id],
            |row| row.get::<_, bool>(0),
        )
        .unwrap_or(true)
}

/// Update instance status for tool execution.
///
/// Calls extract_tool_detail for tool-specific detail formatting,
/// then sets status to active with tool context.
///
pub fn update_tool_status(
    db: &HcomDb,
    instance_name: &str,
    tool: &str,
    tool_name: &str,
    tool_input: &Value,
) {
    let detail = super::family::extract_tool_detail(tool, tool_name, tool_input);
    lifecycle::set_status(
        db,
        instance_name,
        ST_ACTIVE,
        &format!("tool:{}", tool_name),
        lifecycle::StatusUpdate {
            detail: &detail,
            ..Default::default()
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hooks::test_helpers::isolated_test_env;
    use serial_test::serial;
    use std::io::Write;

    #[test]
    fn test_check_stdin_closed_does_not_panic() {
        // Verify the function runs without panicking regardless of stdin state.
        // In test context stdin is typically a pipe — check_stdin_closed should
        // return false because POLLHUP (normal pipe EOF) is NOT treated as closed.
        let result = check_stdin_closed();
        // Don't assert specific value — stdin state varies across test runners.
        let _ = result;
    }

    #[test]
    fn test_setup_tcp_notification() {
        let (server, tcp_mode) = setup_tcp_notification("test_instance");
        assert!(tcp_mode);
        assert!(server.is_some());

        let addr = server.as_ref().unwrap().local_addr().unwrap();
        assert!(addr.port() > 0);
    }

    #[test]
    #[serial]
    fn test_notify_hook_instance_missing_instance() {
        // Best-effort wake must not panic when the DB opens but the named
        // instance has no row (the common case for a stale notify target).
        let (_dir, _hcom_dir, _home, _guard) = isolated_test_env();
        notify_hook_instance("nonexistent");
    }

    fn make_test_db() -> (tempfile::TempDir, crate::db::HcomDb) {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test.db");
        let db = crate::db::HcomDb::open_raw(&db_path).unwrap();
        db.init_db().unwrap();
        (dir, db)
    }

    fn insert_test_instance(db: &crate::db::HcomDb, name: &str) {
        db.conn()
            .execute(
                "INSERT INTO instances (name, tool, status, status_context, status_time, created_at, last_event_id)
                 VALUES (?1, 'claude', 'listening', 'start', 0, 0, 0)",
                [name],
            )
            .unwrap();
    }

    #[test]
    fn delayed_ack_does_not_advance_a_resumed_row() {
        let (_dir, db) = make_test_db();
        insert_test_instance(&db, "nova");
        db.send_message_as("bigboss", "external", "@nova hi")
            .unwrap();
        let prepared = prepare_pending_messages(&db, "nova").expect("pending");

        // Output blocked across stop + resume: the batch went to the old process.
        db.conn()
            .execute(
                "UPDATE instances SET created_at = 1 WHERE name = 'nova'",
                [],
            )
            .unwrap();
        commit_delivery_ack(&db, &prepared.ack);
        assert_eq!(db.get_unread_messages("nova").len(), 1);

        let prepared = prepare_pending_messages(&db, "nova").expect("pending");
        commit_delivery_ack(&db, &prepared.ack);
        assert!(db.get_unread_messages("nova").is_empty());
    }

    #[test]
    fn waiting_poll_does_not_deliver_to_a_resumed_row() {
        let (dir, db) = make_test_db();
        insert_test_instance(&db, "nova");
        let path = dir.path().join("test.db");
        let waiter = std::thread::spawn(move || {
            let db = crate::db::HcomDb::open_raw(&path).unwrap();
            let started = Instant::now();
            (poll_messages(&db, "nova", 10, true), started.elapsed())
        });
        let hook_port = || -> Option<i64> {
            db.conn()
                .query_row(
                    "SELECT port FROM notify_endpoints WHERE instance='nova' AND kind='hook'",
                    [],
                    |r| r.get(0),
                )
                .ok()
        };
        let deadline = Instant::now() + Duration::from_secs(5);
        while hook_port().is_none() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        let port = hook_port().expect("poll registered its port") as u16;

        // Stop + resume: the row is recreated, then mail arrives for the new launch.
        db.conn()
            .execute(
                "UPDATE instances SET created_at = 1 WHERE name = 'nova'",
                [],
            )
            .unwrap();
        db.send_message_as("bigboss", "external", "@nova for the resumed launch")
            .unwrap();
        let _ = std::net::TcpStream::connect(("127.0.0.1", port));

        let (result, elapsed) = waiter.join().unwrap();
        assert!(!result.delivered && result.ack.is_none());
        assert!(elapsed < Duration::from_secs(5), "{elapsed:?}");
        assert_eq!(db.get_unread_messages("nova").len(), 1);
    }

    fn insert_bound_claude_instance(
        db: &crate::db::HcomDb,
        name: &str,
        session_id: &str,
        transcript_path: &str,
    ) {
        db.conn()
            .execute(
                "INSERT INTO instances
                 (name, tool, session_id, transcript_path, status, status_context, status_time, created_at, last_event_id)
                 VALUES (?1, 'claude', ?2, ?3, 'listening', 'start', 0, 0, 0)",
                rusqlite::params![name, session_id, transcript_path],
            )
            .unwrap();
        db.set_session_binding(session_id, name).unwrap();
        db.mark_claude_session_validated(session_id, name).unwrap();
    }

    #[test]
    fn fractional_notification_timeout_does_not_spin_heartbeat_writes() {
        let (_dir, db) = make_test_db();
        db.conn()
            .execute(
                "INSERT INTO instances (name, tool, created_at) VALUES ('polltest', 'claude', 0)",
                [],
            )
            .unwrap();
        db.conn().execute_batch(
            "CREATE TABLE heartbeat_writes (n INTEGER); INSERT INTO heartbeat_writes VALUES (0);
             CREATE TRIGGER count_heartbeat AFTER UPDATE OF last_stop ON instances
             BEGIN UPDATE heartbeat_writes SET n = n + 1; END;").unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let start = Instant::now();
        let timeout = Duration::from_millis(180);
        let result =
            poll_loop(&db, "polltest", 0.0, timeout, start, true, Some(&listener)).unwrap();
        assert!(result.timed_out);
        assert!(start.elapsed() >= timeout);
        let writes: i64 = db
            .conn()
            .query_row("SELECT n FROM heartbeat_writes", [], |r| r.get(0))
            .unwrap();
        assert!(
            writes <= 3,
            "fractional wait spun {writes} heartbeat writes"
        );
    }

    fn context_with_process_id(
        cwd: &std::path::Path,
        process_id: Option<&str>,
    ) -> crate::shared::context::HcomContext {
        let mut env = std::collections::HashMap::new();
        if let Some(process_id) = process_id {
            env.insert("HCOM_PROCESS_ID".to_string(), process_id.to_string());
        }
        crate::shared::context::HcomContext::from_env(&env, cwd.to_path_buf())
    }

    #[test]
    fn transcript_lineage_uses_structured_fork_ancestry() {
        let (dir, db) = make_test_db();
        insert_bound_claude_instance(&db, "niza", "session-original", "");
        let transcript = dir.path().join("fork.jsonl");
        std::fs::write(
            &transcript,
            concat!(
                "{\"sessionId\":\"session-new\",\"message\":{\"session_id\":\"session-original\"}}\n",
                "{\"session_id\":\"session-new\"}\n"
            ),
        )
        .unwrap();

        assert_eq!(
            resolve_claude_transcript_owner(
                &db,
                transcript.to_str().unwrap(),
                Some("session-new"),
            )
            .unwrap(),
            TranscriptOwnerResolution::Owner("niza".to_string())
        );
    }

    #[test]
    fn transcript_lineage_deduplicates_multiple_records_for_one_owner() {
        let (dir, db) = make_test_db();
        insert_bound_claude_instance(&db, "niza", "session-original", "");
        let transcript = dir.path().join("same-owner.jsonl");
        std::fs::write(
            &transcript,
            concat!(
                "{\"sessionId\":\"session-original\"}\n",
                "{\"session_id\":\"session-original\"}\n",
                "{\"message\":{\"session_id\":\"session-original\"}}\n"
            ),
        )
        .unwrap();

        assert_eq!(
            resolve_claude_transcript_owner(&db, transcript.to_str().unwrap(), None).unwrap(),
            TranscriptOwnerResolution::Owner("niza".to_string())
        );
    }

    #[test]
    fn transcript_lineage_rejects_conflicting_owners() {
        let (dir, db) = make_test_db();
        insert_bound_claude_instance(&db, "niza", "session-niza", "");
        insert_bound_claude_instance(&db, "lava", "session-lava", "");
        let transcript = dir.path().join("conflict.jsonl");
        std::fs::write(
            &transcript,
            concat!(
                "{\"sessionId\":\"session-niza\"}\n",
                "{\"message\":{\"session_id\":\"session-lava\"}}\n"
            ),
        )
        .unwrap();

        assert_eq!(
            resolve_claude_transcript_owner(&db, transcript.to_str().unwrap(), None).unwrap(),
            TranscriptOwnerResolution::Ambiguous(vec!["lava".to_string(), "niza".to_string()])
        );
    }

    #[test]
    fn transcript_lineage_ignores_ids_inside_message_content() {
        let (dir, db) = make_test_db();
        insert_bound_claude_instance(&db, "lava", "session-lava", "");
        let transcript = dir.path().join("quoted.jsonl");
        std::fs::write(
            &transcript,
            "{\"message\":{\"content\":\"quoted session_id session-lava\",\"nested\":{\"session_id\":\"session-lava\"}}}\n",
        )
        .unwrap();

        assert_eq!(
            resolve_claude_transcript_owner(&db, transcript.to_str().unwrap(), None).unwrap(),
            TranscriptOwnerResolution::Unknown
        );
    }

    #[test]
    fn transcript_lineage_handles_missing_and_oversized_files() {
        let (dir, db) = make_test_db();
        insert_bound_claude_instance(&db, "niza", "session-original", "");
        assert_eq!(
            resolve_claude_transcript_owner(
                &db,
                dir.path().join("missing.jsonl").to_str().unwrap(),
                None,
            )
            .unwrap(),
            TranscriptOwnerResolution::Unknown
        );

        let transcript = dir.path().join("oversized.jsonl");
        let mut file = std::fs::File::create(&transcript).unwrap();
        for _ in 0..2048 {
            writeln!(file, "{{\"type\":\"padding\"}}").unwrap();
        }
        writeln!(file, "{{\"sessionId\":\"session-original\"}}").unwrap();
        assert_eq!(
            resolve_claude_transcript_owner(&db, transcript.to_str().unwrap(), None).unwrap(),
            TranscriptOwnerResolution::Unknown
        );
    }

    #[test]
    fn transcript_lineage_ignores_truncated_utf8_tail() {
        const MAX_BYTES: usize = 512 * 1024;

        let (dir, db) = make_test_db();
        insert_bound_claude_instance(&db, "niza", "session-original", "");
        let transcript = dir.path().join("truncated-utf8.jsonl");
        let mut contents = b"{\"sessionId\":\"session-original\"}\n".to_vec();
        contents.resize(MAX_BYTES - 1, b' ');
        contents.extend_from_slice("€\n".as_bytes());
        std::fs::write(&transcript, contents).unwrap();

        assert_eq!(
            resolve_claude_transcript_owner(&db, transcript.to_str().unwrap(), None).unwrap(),
            TranscriptOwnerResolution::Owner("niza".to_string())
        );
    }

    #[test]
    fn transcript_lineage_rejects_duplicate_exact_path_owners() {
        let (dir, db) = make_test_db();
        let transcript = dir.path().join("shared.jsonl");
        std::fs::write(&transcript, "").unwrap();
        insert_bound_claude_instance(&db, "niza", "session-niza", transcript.to_str().unwrap());
        insert_bound_claude_instance(&db, "lava", "session-lava", transcript.to_str().unwrap());

        assert_eq!(
            resolve_claude_transcript_owner(&db, transcript.to_str().unwrap(), None).unwrap(),
            TranscriptOwnerResolution::Ambiguous(vec!["lava".to_string(), "niza".to_string()])
        );
    }

    #[test]
    fn hook_context_skips_transcript_scan_when_process_and_session_agree() {
        let (dir, db) = make_test_db();
        insert_bound_claude_instance(&db, "niza", "session-niza", "");
        insert_bound_claude_instance(&db, "lava", "session-lava", "");
        db.set_process_binding("process-niza", "session-niza", "niza")
            .unwrap();
        let transcript = dir.path().join("irrelevant-conflict.jsonl");
        std::fs::write(
            &transcript,
            "{\"message\":{\"session_id\":\"session-lava\"}}\n",
        )
        .unwrap();
        let ctx = context_with_process_id(dir.path(), Some("process-niza"));

        let (owner, _, _) =
            init_hook_context(&db, &ctx, "session-niza", transcript.to_str().unwrap());
        assert_eq!(owner.as_deref(), Some("niza"));
    }

    #[test]
    fn hook_context_requires_hcom_process_id() {
        // Per-run Claude hooks only load in hcom launches, which always set
        // HCOM_PROCESS_ID; a hook without one is not an hcom participant.
        let (dir, db) = make_test_db();
        insert_bound_claude_instance(&db, "niza", "session-niza", "");
        for process_id in [None, Some("")] {
            let ctx = context_with_process_id(dir.path(), process_id);
            let (owner, _, _) = init_hook_context(&db, &ctx, "session-niza", "");
            assert_eq!(owner, None);
        }
    }

    #[test]
    fn hook_context_never_acts_for_a_session_owned_by_another_launch() {
        let (dir, db) = make_test_db();
        insert_bound_claude_instance(&db, "niza", "session-niza", "");
        insert_bound_claude_instance(&db, "lava", "session-lava", "");
        db.set_process_binding("process-restored", "session-lava", "lava")
            .unwrap();

        // Attached elsewhere, or stopped and still running (binding deleted):
        // niza's session evidence must not let this process act as niza.
        for token in ["process-restored", "process-stopped"] {
            let ctx = context_with_process_id(dir.path(), Some(token));
            let (owner, _, _) = init_hook_context(&db, &ctx, "session-niza", "");
            assert_eq!(owner, None, "{token}");
        }
    }

    #[test]
    fn hook_context_fails_closed_on_poisoned_session_vs_transcript_ancestry() {
        let (dir, db) = make_test_db();
        insert_bound_claude_instance(&db, "niza", "session-original", "");
        insert_bound_claude_instance(&db, "lava", "session-poisoned", "");
        db.kv_set("claude_lineage_validated:session-poisoned", None)
            .unwrap();
        db.set_process_binding("process-restored", "session-original", "niza")
            .unwrap();
        let transcript = dir.path().join("poisoned.jsonl");
        std::fs::write(
            &transcript,
            "{\"message\":{\"session_id\":\"session-original\"}}\n",
        )
        .unwrap();
        let ctx = context_with_process_id(dir.path(), Some("process-restored"));

        let (owner, _, _) =
            init_hook_context(&db, &ctx, "session-poisoned", transcript.to_str().unwrap());
        assert!(owner.is_none());
    }

    #[test]
    fn hook_context_revalidates_agreeing_but_untrusted_poisoned_binding() {
        let (dir, db) = make_test_db();
        insert_bound_claude_instance(&db, "niza", "session-original", "");
        insert_bound_claude_instance(&db, "lava", "session-poisoned", "");
        db.kv_set("claude_lineage_validated:session-poisoned", None)
            .unwrap();
        db.set_process_binding("process-poisoned", "session-poisoned", "lava")
            .unwrap();
        let transcript = dir.path().join("poisoned-agree.jsonl");
        std::fs::write(
            &transcript,
            "{\"sessionId\":\"session-poisoned\",\"message\":{\"session_id\":\"session-original\"}}\n",
        )
        .unwrap();
        let ctx = context_with_process_id(dir.path(), Some("process-poisoned"));

        let (owner, _, is_primary) =
            init_hook_context(&db, &ctx, "session-poisoned", transcript.to_str().unwrap());
        assert!(owner.is_none());
        assert!(!is_primary, "ordinary hooks must not promote a generation");
        assert_eq!(
            db.get_instance_full("lava")
                .unwrap()
                .unwrap()
                .status_context,
            "start",
            "rejecting a hook must not mutate the other instance's status"
        );
    }

    #[test]
    fn hook_context_caches_validated_lineage_after_one_scan() {
        let (dir, db) = make_test_db();
        insert_bound_claude_instance(&db, "niza", "session-niza", "");
        db.kv_set("claude_lineage_validated:session-niza", None)
            .unwrap();
        db.set_process_binding("process-niza", "session-niza", "niza")
            .unwrap();
        let transcript = dir.path().join("validate-once.jsonl");
        std::fs::write(
            &transcript,
            "{\"message\":{\"session_id\":\"session-niza\"}}\n",
        )
        .unwrap();
        let ctx = context_with_process_id(dir.path(), Some("process-niza"));

        let (owner, _, is_primary) =
            init_hook_context(&db, &ctx, "session-niza", transcript.to_str().unwrap());
        assert_eq!(owner.as_deref(), Some("niza"));
        assert!(is_primary);
        assert_eq!(
            db.get_validated_claude_session_owner("session-niza")
                .unwrap()
                .as_deref(),
            Some("niza")
        );

        std::fs::write(
            &transcript,
            "{\"message\":{\"session_id\":\"session-other\"}}\n",
        )
        .unwrap();
        let (owner, _, _) =
            init_hook_context(&db, &ctx, "session-niza", transcript.to_str().unwrap());
        assert_eq!(owner.as_deref(), Some("niza"));
    }

    #[test]
    fn hook_context_rejects_historical_process_fallback_for_unbound_session() {
        let (dir, db) = make_test_db();
        insert_bound_claude_instance(&db, "lava", "session-old", "");
        db.set_process_binding("process-restored", "session-old", "lava")
            .unwrap();
        let ctx = context_with_process_id(dir.path(), Some("process-restored"));

        let (owner, _, _) = init_hook_context(&db, &ctx, "session-new", "");
        assert!(owner.is_none());
    }

    #[test]
    fn hook_context_keeps_fresh_process_fallback_without_lineage() {
        let (dir, db) = make_test_db();
        insert_test_instance(&db, "fresh");
        db.set_process_binding("process-fresh", "", "fresh")
            .unwrap();
        let ctx = context_with_process_id(dir.path(), Some("process-fresh"));

        let (owner, _, _) = init_hook_context(&db, &ctx, "session-new", "");
        assert_eq!(owner.as_deref(), Some("fresh"));
    }

    fn insert_test_message(
        db: &crate::db::HcomDb,
        instance: &str,
        from: &str,
        text: &str,
        timestamp: &str,
    ) {
        let data = serde_json::json!({
            "from": from,
            "text": text,
            "scope": "broadcast",
        })
        .to_string();
        db.conn()
            .execute(
                "INSERT INTO events (type, timestamp, instance, data) VALUES ('message', ?1, ?2, ?3)",
                rusqlite::params![timestamp, instance, data],
            )
            .unwrap();
    }

    #[test]
    fn test_prepare_and_commit_delivery() {
        let (_dir, db) = make_test_db();
        insert_test_instance(&db, "nova");
        insert_test_message(&db, "luna", "luna", "hello", "2026-01-01T00:00:01Z");

        let prepared = prepare_pending_messages(&db, "nova").unwrap();
        assert!(!prepared.formatted.is_empty());
        assert_eq!(prepared.ack.instance_name, "nova");

        // Before commit: cursor not advanced (prepare_raw_messages defers)
        let cursor_before: i64 = db
            .conn()
            .query_row(
                "SELECT last_event_id FROM instances WHERE name = 'nova'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(cursor_before, 0);

        // Commit
        commit_delivery_ack(&db, &prepared.ack);

        // After commit: cursor advanced, status updated
        let cursor_after: i64 = db
            .conn()
            .query_row(
                "SELECT last_event_id FROM instances WHERE name = 'nova'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(cursor_after, prepared.ack.last_event_id);

        let instance = db.get_instance_full("nova").unwrap().unwrap();
        assert_eq!(instance.status, ST_ACTIVE);
        assert!(instance.status_context.starts_with("deliver:"));
    }

    #[test]
    fn stopping_from_another_pid_namespace_tracks_the_process_as_recorded() {
        crate::config::Config::init();
        // Ours can't be read, so no recorded one counts as ours.
        let _unreadable = crate::sys::process::test_pid_namespace::force_unreadable();
        // Here the first number is some other process, and the second is none.
        for (pid, identity) in [(std::process::id(), "elsewhere"), (99_999_999, "")] {
            for headless in [false, true] {
                let (_dir, db) = make_test_db();
                let context =
                    serde_json::json!({"pid_identity": identity, "pid_namespace": "pid:[1]"});
                db.conn()
                    .execute(
                        "INSERT INTO instances
                             (name, tool, pid, background, launch_context, created_at)
                         VALUES ('luna', 'claude', ?1, ?2, ?3, 0)",
                        params![pid, headless, context.to_string()],
                    )
                    .unwrap();

                stop_instance(&db, "luna", "test", "test");

                assert!(db.get_instance_full("luna").unwrap().is_none());
                let tracked = crate::pidtrack::load(db.conn()).unwrap();
                assert_eq!(tracked.len(), 1);
                assert_eq!(tracked[0].pid, pid);
                assert_eq!(tracked[0].names, vec!["luna"]);
                assert_eq!(tracked[0].pid_identity, identity);
                assert_eq!(tracked[0].pid_namespace, "pid:[1]");
            }
        }
    }

    #[test]
    fn test_stop_instance_basic_cleanup() {
        crate::config::Config::init();
        let (_dir, db) = make_test_db();

        // Create parent instance
        let _ = db.conn().execute(
            "INSERT INTO instances (name, tool, session_id, status, status_context, status_time, created_at)
             VALUES ('parent', 'claude', 'sess-1', 'active', 'new', 0, 0)",
            [],
        );
        // Add notify endpoint
        let _ = db.conn().execute(
            "INSERT INTO notify_endpoints (instance, kind, port, updated_at) VALUES ('parent', 'pty', 9999, 0)",
            [],
        );
        // Add process binding and Claude actor correlation state
        let _ = db.conn().execute(
            "INSERT INTO process_bindings (process_id, session_id, instance_name, updated_at) VALUES ('proc-1', 'sess-1', 'parent', 0)",
            [],
        );
        let token = db
            .issue_claude_actor_capability("sess-1", "tool-1", None, "parent")
            .unwrap();
        db.kv_set("subagent_stop_inflight:sess-1:a1:x", Some("owner"))
            .unwrap();

        stop_instance(&db, "parent", "test", "test_cleanup");

        // Instance should be deleted
        let count: i64 = db
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM instances WHERE name = 'parent'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count, 0, "instance should be deleted");

        // Notify endpoints should be deleted
        let count: i64 = db
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM notify_endpoints WHERE instance = 'parent'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count, 0, "notify endpoints should be deleted");

        // Process bindings should be deleted
        let count: i64 = db
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM process_bindings WHERE instance_name = 'parent'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count, 0, "process bindings should be deleted");

        assert_eq!(
            db.resolve_claude_actor_capability(&token, "sess-1")
                .unwrap(),
            None,
            "root stop should revoke session actor capabilities"
        );
        let claude_kv: i64 = db
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM kv WHERE key LIKE 'subagent_stop_inflight:sess-1:%'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            claude_kv, 0,
            "root stop should remove Claude actor correlation state"
        );

        // Life event should be logged
        let count: i64 = db
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM events WHERE type = 'life' AND instance = 'parent'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count, 1, "life event should be logged");
    }

    #[test]
    fn test_stop_instance_recursive_subagent_cleanup() {
        crate::config::Config::init();
        let (_dir, db) = make_test_db();

        // Create parent instance with session_id
        let _ = db.conn().execute(
            "INSERT INTO instances (name, tool, session_id, status, status_context, status_time, created_at)
             VALUES ('parent', 'claude', 'sess-parent', 'active', 'new', 0, 0)",
            [],
        );
        // Create subagent linked to parent via parent_session_id
        let _ = db.conn().execute(
            "INSERT INTO instances (name, tool, session_id, parent_session_id, parent_name, status, status_context, status_time, created_at)
             VALUES ('sub1', 'claude', 'sess-sub1', 'sess-parent', 'parent', 'active', 'new', 0, 0)",
            [],
        );
        // Create second subagent
        let _ = db.conn().execute(
            "INSERT INTO instances (name, tool, session_id, parent_session_id, parent_name, status, status_context, status_time, created_at)
             VALUES ('sub2', 'claude', 'sess-sub2', 'sess-parent', 'parent', 'active', 'new', 0, 0)",
            [],
        );

        // Stop parent — should recursively stop subagents
        stop_instance(&db, "parent", "test", "test_recursive");

        // All three instances should be deleted
        let count: i64 = db
            .conn()
            .query_row("SELECT COUNT(*) FROM instances", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            count, 0,
            "all instances (parent + subagents) should be deleted"
        );

        // Life events should be logged for all three
        let count: i64 = db
            .conn()
            .query_row("SELECT COUNT(*) FROM events WHERE type = 'life'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(count, 3, "life events for parent + 2 subagents");
    }

    #[test]
    fn test_stop_instance_recursive_depth_2() {
        crate::config::Config::init();
        let (_dir, db) = make_test_db();

        // parent → sub1 → subsub1 (depth-2 chain proves real recursion)
        let _ = db.conn().execute(
            "INSERT INTO instances (name, tool, session_id, status, status_context, status_time, created_at)
             VALUES ('parent', 'claude', 'sess-p', 'active', 'running', 0, 0)",
            [],
        );
        let _ = db.conn().execute(
            "INSERT INTO instances (name, tool, session_id, parent_session_id, parent_name, status, status_context, status_time, created_at)
             VALUES ('sub1', 'claude', 'sess-s1', 'sess-p', 'parent', 'active', 'running', 0, 0)",
            [],
        );
        let _ = db.conn().execute(
            "INSERT INTO instances (name, tool, session_id, parent_session_id, parent_name, status, status_context, status_time, created_at)
             VALUES ('subsub1', 'claude', 'sess-ss1', 'sess-s1', 'sub1', 'active', 'running', 0, 0)",
            [],
        );

        stop_instance(&db, "parent", "test", "test_depth2");

        // All three levels should be cleaned up
        let count: i64 = db
            .conn()
            .query_row("SELECT COUNT(*) FROM instances", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 0, "all 3 levels should be deleted");

        // Verify life events logged for each level
        let stopped: Vec<String> = db.conn()
            .prepare("SELECT instance FROM events WHERE type = 'life' AND data LIKE '%stopped%' ORDER BY id")
            .unwrap()
            .query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .filter_map(|r| r.ok())
            .collect();
        assert_eq!(stopped.len(), 3, "life events for all 3 levels");
        // subsub1 stopped first (deepest), then sub1, then parent
        assert_eq!(stopped[0], "subsub1");
        assert_eq!(stopped[1], "sub1");
        assert_eq!(stopped[2], "parent");
    }

    #[test]
    fn test_stop_instance_depth_limit() {
        crate::config::Config::init();
        let (_dir, db) = make_test_db();

        // Create a chain deeper than MAX_STOP_DEPTH to verify the limit kicks in
        // We'll create 12 levels (limit is 10)
        for i in 0..12u32 {
            let name = format!("inst{}", i);
            let session_id = format!("sess-{}", i);
            let parent_sid = if i == 0 {
                String::new()
            } else {
                format!("sess-{}", i - 1)
            };

            if i == 0 {
                let _ = db.conn().execute(
                    "INSERT INTO instances (name, tool, session_id, status, status_context, status_time, created_at)
                     VALUES (?1, 'claude', ?2, 'active', 'running', 0, 0)",
                    rusqlite::params![name, session_id],
                );
            } else {
                let parent_name = format!("inst{}", i - 1);
                let _ = db.conn().execute(
                    "INSERT INTO instances (name, tool, session_id, parent_session_id, parent_name, status, status_context, status_time, created_at)
                     VALUES (?1, 'claude', ?2, ?3, ?4, 'active', 'running', 0, 0)",
                    rusqlite::params![name, session_id, parent_sid, parent_name],
                );
            }
        }

        // Stop root. Hitting the depth guard leaves the full chain retryable;
        // partial deletion would orphan the surviving descendants.
        stop_instance(&db, "inst0", "test", "test_depth_limit");

        let remaining: Vec<String> = db
            .conn()
            .prepare("SELECT name FROM instances ORDER BY CAST(SUBSTR(name, 5) AS INTEGER)")
            .unwrap()
            .query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .filter_map(|r| r.ok())
            .collect();
        assert_eq!(
            remaining,
            (0..12).map(|i| format!("inst{i}")).collect::<Vec<_>>(),
            "an incomplete child cascade must leave every ancestor retryable"
        );
        let stopped: i64 = db
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM events WHERE type = 'life'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(stopped, 0, "an incomplete cascade must publish no stops");
    }

    #[test]
    fn test_stop_instance_idempotent() {
        crate::config::Config::init();
        let (_dir, db) = make_test_db();

        // Create instance
        let _ = db.conn().execute(
            "INSERT INTO instances (name, tool, status, status_context, status_time, created_at)
             VALUES ('inst', 'claude', 'active', 'new', 0, 0)",
            [],
        );

        // Stop twice — second call should be a no-op
        stop_instance(&db, "inst", "test", "first");
        stop_instance(&db, "inst", "test", "second");

        // Only one life event
        let count: i64 = db
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM events WHERE type = 'life' AND instance = 'inst'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count, 1, "only one life event for idempotent stop");
    }

    #[test]
    fn test_stop_instance_nonexistent() {
        crate::config::Config::init();
        let (_dir, db) = make_test_db();

        // Should be a no-op, not panic
        stop_instance(&db, "nonexistent", "test", "test");
    }

    #[test]
    fn test_stale_stop_cannot_delete_reused_name() {
        crate::config::Config::init();
        let (_dir, db) = make_test_db();
        db.conn()
            .execute(
                "INSERT INTO instances
                 (name, session_id, agent_id, tool, status, status_context, status_time, created_at)
                 VALUES ('inst', 'old-session', 'old-agent', 'claude', 'active', 'running', 0, 1)",
                [],
            )
            .unwrap();
        let old = db.get_instance_full("inst").unwrap().unwrap();
        db.delete_instance("inst").unwrap();
        db.conn()
            .execute(
                "INSERT INTO instances
                 (name, session_id, agent_id, tool, status, status_context, status_time, created_at)
                 VALUES ('inst', 'new-session', 'new-agent', 'claude', 'active', 'running', 0, 2)",
                [],
            )
            .unwrap();
        let event = serde_json::json!({"action": "stopped", "snapshot": {"name": "inst"}});

        let won = db
            .finalize_instance_stop(
                "inst",
                old.created_at,
                old.session_id.as_deref(),
                old.agent_id.as_deref(),
                &event,
            )
            .unwrap();
        assert!(!won, "the stale row incarnation must lose its delete CAS");
        let current = db.get_instance_full("inst").unwrap().unwrap();
        assert_eq!(current.session_id.as_deref(), Some("new-session"));
        let stopped: i64 = db
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM events WHERE type = 'life' AND instance = 'inst'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(stopped, 0, "a stale stopper must publish no event");
    }

    #[test]
    fn guarded_stop_rolls_back_children_when_parent_delete_loses() {
        crate::config::Config::init();
        let (_dir, db) = make_test_db();
        insert_test_instance(&db, "parent");
        insert_test_instance(&db, "child");
        db.update_instance_pid_with_identity("parent", 999999, Some("dead"))
            .unwrap();
        db.conn()
            .execute(
                "UPDATE instances SET parent_name = 'parent' WHERE name = 'child'",
                [],
            )
            .unwrap();
        // Force the final ownership CAS to lose after the child teardown.
        db.conn()
            .execute_batch(
                "CREATE TRIGGER lose_parent_delete BEFORE DELETE ON instances
            WHEN OLD.name = 'parent' BEGIN SELECT RAISE(IGNORE); END;",
            )
            .unwrap();
        let outcome =
            stop_instance_if_pid_identity(&db, "parent", "test", "process_exit", 999999, "dead");
        assert_eq!(outcome, StopOutcome::AlreadyStopped);
        assert!(db.get_instance_full("child").unwrap().is_some());
        let events: i64 = db
            .conn()
            .query_row("SELECT COUNT(*) FROM events WHERE type = 'life'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(events, 0);
        db.conn()
            .execute_batch("DROP TRIGGER lose_parent_delete")
            .unwrap();
        assert_eq!(
            stop_instance_if_pid_identity(&db, "parent", "test", "process_exit", 999999, "dead"),
            StopOutcome::Stopped
        );
        assert!(db.get_instance_full("parent").unwrap().is_none());
        assert!(db.get_instance_full("child").unwrap().is_none());
    }

    #[test]
    fn test_child_enumeration_error_keeps_parent_retryable() {
        crate::config::Config::init();
        let (_dir, db) = make_test_db();
        db.conn()
            .execute(
                "INSERT INTO instances
                 (name, session_id, tool, status, status_context, status_time, created_at)
                 VALUES ('parent', 'sess-1', 'claude', 'active', 'running', 0, 1)",
                [],
            )
            .unwrap();
        db.conn()
            .execute(
                "INSERT INTO instances
                 (name, parent_name, tool, status, status_context, status_time, created_at)
                 VALUES (x'80', 'parent', 'claude', 'active', 'running', 0, 2)",
                [],
            )
            .unwrap();

        let outcome = stop_instance(&db, "parent", "test", "child-read-error");
        assert!(matches!(outcome, StopOutcome::RetryableError(_)));
        assert!(db.get_instance("parent").unwrap().is_some());
        let stopped: i64 = db
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM events WHERE type = 'life' AND instance = 'parent'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(stopped, 0);
    }

    #[test]
    fn test_stop_instance_does_not_publish_until_delete_wins() {
        crate::config::Config::init();
        let (_dir, db) = make_test_db();
        db.conn()
            .execute(
                "INSERT INTO instances (name, session_id, tool, status, status_context, status_time, created_at)
                 VALUES ('inst', 'sess-1', 'claude', 'active', 'running', 0, 0)",
                [],
            )
            .unwrap();
        db.set_session_binding("sess-1", "inst").unwrap();
        // RAISE(IGNORE) makes DELETE report zero affected rows, modeling a
        // contender that lost the teardown ownership CAS.
        db.conn()
            .execute_batch(
                "CREATE TRIGGER suppress_inst_delete BEFORE DELETE ON instances
                 WHEN OLD.name = 'inst' BEGIN SELECT RAISE(IGNORE); END;",
            )
            .unwrap();

        stop_instance(&db, "inst", "test", "first");
        assert!(db.get_instance("inst").unwrap().is_some());
        assert_eq!(
            db.get_session_binding("sess-1").unwrap().as_deref(),
            Some("inst"),
            "a failed ownership delete must leave bindings retryable"
        );
        let stopped: i64 = db
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM events WHERE type = 'life' AND instance = 'inst'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(stopped, 0, "a losing teardown must not publish stopped");

        db.conn()
            .execute_batch("DROP TRIGGER suppress_inst_delete;")
            .unwrap();

        // Event insertion and deletion form one transaction. If publication
        // fails, SQLite must restore both the row and its binding.
        db.conn()
            .execute_batch(
                "CREATE TRIGGER reject_stopped_event BEFORE INSERT ON events
                 WHEN NEW.type = 'life' AND NEW.instance = 'inst'
                 BEGIN SELECT RAISE(ABORT, 'injected event failure'); END;",
            )
            .unwrap();
        stop_instance(&db, "inst", "test", "event-failure");
        assert!(db.get_instance("inst").unwrap().is_some());
        assert_eq!(
            db.get_session_binding("sess-1").unwrap().as_deref(),
            Some("inst"),
            "event failure must roll back deletion and cleanup"
        );
        db.conn()
            .execute_batch("DROP TRIGGER reject_stopped_event;")
            .unwrap();

        stop_instance(&db, "inst", "test", "retry");
        assert!(db.get_instance("inst").unwrap().is_none());
        let stopped: i64 = db
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM events WHERE type = 'life' AND instance = 'inst'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(stopped, 1, "the retry winner publishes exactly once");
    }

    #[cfg(unix)]
    #[test]
    #[serial]
    fn headless_process_survives_a_conversation_switch() {
        use std::os::unix::process::CommandExt;
        crate::config::Config::init();
        let (_dir, _hcom_dir, _home, _guard) = isolated_test_env();
        let (_db_dir, db) = make_test_db();
        let mut child = std::process::Command::new("sleep")
            .arg("60")
            .process_group(0)
            .spawn()
            .unwrap();
        for reason in ["clear", "resume"] {
            db.conn()
                .execute(
                    "INSERT INTO instances (name, tool, status, status_context, created_at, background)
                     VALUES ('inst', 'claude', 'listening', 'start', 0, 1)",
                    [],
                )
                .unwrap();
            db.update_instance_pid("inst", child.id()).unwrap();
            finalize_session(&db, "inst", reason, None);
            assert!(db.get_instance_full("inst").unwrap().is_none());
        }
        let survived = child.try_wait().unwrap().is_none();
        let _ = child.kill();
        let _ = child.wait();
        assert!(survived, "a conversation switch must not kill the tool");
    }

    #[test]
    fn test_finalize_session_calls_stop() {
        crate::config::Config::init();
        let (_dir, db) = make_test_db();

        // Use status_context != "new" to avoid triggering the "ready" life event
        let _ = db.conn().execute(
            "INSERT INTO instances (name, tool, session_id, status, status_context, status_time, created_at)
             VALUES ('inst', 'claude', 'sess-1', 'active', 'running', 0, 0)",
            [],
        );

        finalize_session(&db, "inst", "user_quit", None);

        // Instance should be deleted
        let count: i64 = db
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM instances WHERE name = 'inst'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count, 0, "finalize_session should delete instance");

        // "stopped" life event logged
        let count: i64 = db.conn().query_row(
            "SELECT COUNT(*) FROM events WHERE type = 'life' AND instance = 'inst' AND data LIKE '%stopped%'",
            [], |r| r.get(0)
        ).unwrap();
        assert_eq!(count, 1, "stopped life event should be logged");
    }

    #[test]
    fn test_launch_reached_ready_is_scoped_to_batch() {
        crate::config::Config::init();
        let (_dir, db) = make_test_db();
        // An earlier launch of the same name was ready; the current one is not.
        db.log_event(
            "life",
            "inst",
            &serde_json::json!({"action": "ready", "batch_id": "old"}),
        )
        .unwrap();
        assert!(launch_reached_ready(&db, "inst", "old"));
        assert!(!launch_reached_ready(&db, "inst", "new"));
    }

    #[test]
    fn test_finalize_session_keeps_recorded_kill() {
        crate::config::Config::init();
        let (_dir, db) = make_test_db();
        let _ = db.conn().execute(
            "INSERT INTO instances (name, tool, session_id, status, status_context, status_time, created_at)
             VALUES ('inst', 'claude', 'sess-1', 'active', 'running', 0, 0)",
            [],
        );
        db.mark_killed("inst", "boss").unwrap();

        // The tool's SessionEnd fires in response to the kill's SIGTERM.
        finalize_session(&db, "inst", "other", None);

        let (by, reason): (String, String) = db
            .conn()
            .query_row(
                "SELECT json_extract(data, '$.by'), json_extract(data, '$.reason') FROM events
                 WHERE type = 'life' AND instance = 'inst' AND json_extract(data, '$.action') = 'stopped'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((by.as_str(), reason.as_str()), ("boss", "killed"));
        let exit_statuses: i64 = db
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM events WHERE type = 'status' AND instance = 'inst'
                 AND json_extract(data, '$.context') = 'exit:other'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(exit_statuses, 0, "SessionEnd must not overwrite the kill");
    }

    #[test]
    fn test_stale_placeholder_marker_does_not_rebind() {
        crate::config::Config::init();
        let (dir, db) = make_test_db();

        // Simulate a leaked launch placeholder older than the stale threshold.
        let old_time = crate::shared::time::now_epoch_f64()
            - (lifecycle::CLEANUP_PLACEHOLDER_THRESHOLD as f64 + 80.0);
        let _ = db.conn().execute(
            "INSERT INTO instances (name, tool, status, status_context, created_at)
             VALUES ('luna', 'claude', 'pending', 'new', ?1)",
            rusqlite::params![old_time],
        );

        let transcript = dir.path().join("transcript.jsonl");
        std::fs::write(&transcript, "assistant output [hcom:luna]\n").unwrap();

        // A launched process with no binding: only structured lineage could
        // name an owner, and marker text is never lineage.
        let ctx = context_with_process_id(dir.path(), Some("process-unbound"));
        let (instance_name, _updates, _matched_resume) =
            init_hook_context(&db, &ctx, "sess-fresh", transcript.to_str().unwrap());

        assert!(
            instance_name.is_none(),
            "a transcript marker must not establish ownership"
        );

        assert!(
            db.get_instance_full("luna").unwrap().is_some(),
            "unrelated hook must leave the placeholder untouched"
        );

        assert_eq!(
            db.get_session_binding("sess-fresh").unwrap(),
            None,
            "fresh session must not get bound via stale marker"
        );
    }

    #[test]
    fn soft_finalize_session_keeps_instance_row() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test.db");
        let db = crate::db::HcomDb::open_raw(&db_path).unwrap();
        db.init_db().unwrap();
        let now = chrono::Utc::now().timestamp() as f64;
        db.conn()
            .execute(
                "INSERT INTO instances (name, status, created_at, tool, session_id)
                 VALUES ('vine', 'listening', ?1, 'antigravity', 'sess-soft-1')",
                rusqlite::params![now],
            )
            .unwrap();
        db.conn()
            .execute(
                "INSERT INTO session_bindings (session_id, instance_name, created_at)
                 VALUES ('sess-soft-1', 'vine', ?1)",
                rusqlite::params![now],
            )
            .unwrap();

        db.conn()
            .execute(
                "INSERT INTO process_bindings (process_id, session_id, instance_name, updated_at)
                 VALUES ('pid-soft', 'sess-soft-1', 'vine', ?1)",
                rusqlite::params![now],
            )
            .unwrap();

        soft_finalize_session(
            &db,
            "vine",
            "unknown",
            None,
            false,
            SoftStop::ProcessContinues,
        )
        .unwrap();

        assert!(db.get_instance_full("vine").unwrap().is_some());
        let status = db.get_status("vine").unwrap().map(|(s, _)| s);
        assert_eq!(status.as_deref(), Some(ST_INACTIVE));
        assert_eq!(db.get_session_binding("sess-soft-1").unwrap(), None);
        assert_eq!(
            db.find_stopped_instance_by_session_id("sess-soft-1")
                .unwrap()
                .as_deref(),
            Some("vine")
        );
        assert_eq!(db.get_process_binding("pid-soft").unwrap(), None);
    }

    #[test]
    fn soft_finalize_session_can_keep_process_binding() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test.db");
        let db = crate::db::HcomDb::open_raw(&db_path).unwrap();
        db.init_db().unwrap();
        let now = chrono::Utc::now().timestamp() as f64;
        db.conn()
            .execute(
                "INSERT INTO instances (name, status, created_at, tool, session_id)
                 VALUES ('luna', 'listening', ?1, 'omp', 'sess-keep')",
                rusqlite::params![now],
            )
            .unwrap();
        db.conn()
            .execute(
                "INSERT INTO session_bindings (session_id, instance_name, created_at)
                 VALUES ('sess-keep', 'luna', ?1)",
                rusqlite::params![now],
            )
            .unwrap();
        db.conn()
            .execute(
                "INSERT INTO process_bindings (process_id, session_id, instance_name, updated_at)
                 VALUES ('pid-keep', 'sess-keep', 'luna', ?1)",
                rusqlite::params![now],
            )
            .unwrap();

        soft_finalize_session(
            &db,
            "luna",
            "turn_end",
            None,
            true,
            SoftStop::ProcessContinues,
        )
        .unwrap();

        assert_eq!(
            db.get_process_binding("pid-keep").unwrap(),
            Some("luna".to_string())
        );
        assert_eq!(db.get_session_binding("sess-keep").unwrap(), None);
        assert_eq!(
            db.get_status("luna").unwrap().map(|(s, _)| s),
            Some(ST_INACTIVE.to_string())
        );
    }

    fn soft_stop_db_with_sub() -> (tempfile::TempDir, crate::db::HcomDb) {
        let dir = tempfile::tempdir().unwrap();
        let db = crate::db::HcomDb::open_raw(&dir.path().join("test.db")).unwrap();
        db.init_db().unwrap();
        db.conn()
            .execute(
                "INSERT INTO instances (name, status, created_at, tool)
                 VALUES ('vine', 'listening', 1.0, 'antigravity')",
                [],
            )
            .unwrap();
        let sub = serde_json::json!({"id": "sub-w", "caller": "vine", "sql": "0", "last_id": 0});
        db.kv_set("events_sub:sub-w", Some(&sub.to_string()))
            .unwrap();
        (dir, db)
    }

    fn last_stop_subscription_ids(db: &crate::db::HcomDb) -> Vec<String> {
        let data: String = db
            .conn()
            .query_row(
                "SELECT data FROM events WHERE type = 'life' AND instance = 'vine'
                   AND json_extract(data, '$.action') = 'stopped'
                 ORDER BY id DESC LIMIT 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let data: serde_json::Value = serde_json::from_str(&data).unwrap();
        data["snapshot"]["subscriptions"]
            .as_array()
            .map(|subs| {
                subs.iter()
                    .filter_map(|s| s["id"].as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default()
    }

    #[test]
    fn soft_stop_of_live_process_keeps_subscriptions_until_hard_stop() {
        let (_dir, db) = soft_stop_db_with_sub();

        soft_finalize_session(
            &db,
            "vine",
            "turn_end",
            None,
            false,
            SoftStop::ProcessContinues,
        )
        .unwrap();
        assert!(
            db.kv_get("events_sub:sub-w").unwrap().is_some(),
            "a process that takes more turns keeps its watches"
        );

        assert_eq!(
            stop_instance(&db, "vine", "test", "closed"),
            StopOutcome::Stopped
        );
        assert!(db.kv_get("events_sub:sub-w").unwrap().is_none());
        assert_eq!(last_stop_subscription_ids(&db), vec!["sub-w".to_string()]);
    }

    #[test]
    fn soft_stop_of_retired_identity_saves_and_removes_subscriptions() {
        let (_dir, db) = soft_stop_db_with_sub();

        soft_finalize_session(
            &db,
            "vine",
            "session_switch",
            None,
            false,
            SoftStop::IdentityRetired,
        )
        .unwrap();
        assert!(db.kv_get("events_sub:sub-w").unwrap().is_none());
        assert_eq!(last_stop_subscription_ids(&db), vec!["sub-w".to_string()]);

        // The kept row's later hard stop still carries them.
        assert_eq!(
            stop_instance(&db, "vine", "test", "closed"),
            StopOutcome::Stopped
        );
        assert_eq!(last_stop_subscription_ids(&db), vec!["sub-w".to_string()]);
    }
}
