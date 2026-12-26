//! Mistral Vibe hook handlers and plugin install.
//!
//! Vibe runs the command hooks of hcom's plugin (see `config`). Output
//! `{"hook_specific_output":{"additional_context": …}}` reaches the model from
//! `pre_agent` (appended to the user message) and `post_tool` (appended to the
//! tool result); those are the delivery channels. The PTY wake path types a
//! bare `<hcom>` prompt when the agent is idle, and `pre_agent` attaches the
//! messages to it. `notification` (turn end, approval, question) and
//! `session_end` are observation-only.
//!
//! `post_agent` is not used: its deny makes Vibe discard the reply and ask
//! again, so messages arriving at turn end wait for the idle wake instead.
//!
//! An hcom name belongs to one conversation. `/clear`, `/new`, `/resume` and a
//! rewind into a new session switch the running process to another one: its
//! `session_start` stops the old name and binds the process to the next.

mod config;

#[cfg(test)]
mod tests;

pub(crate) use config::{configured_vibe_home, launch_env, vibe_config_dir};
pub use config::{
    ensure_installed, get_vibe_plugin_path, remove_vibe_plugin, try_setup_vibe_plugin,
    verify_vibe_plugin_installed,
};

use std::io::Write;

use serde_json::{Value, json};

use crate::db::{HcomDb, InstanceRow};
use crate::hooks::{DeliveryAck, HookPayload, common};
use crate::instance_binding;
use crate::instance_lifecycle as lifecycle;
use crate::instances;
use crate::log;
use crate::shared::context::HcomContext;
use crate::shared::{ST_ACTIVE, ST_BLOCKED, ST_LISTENING};

use config::VIBE_HOOK_COMMANDS;

const HCOM_TRIGGER: &str = "<hcom>";
/// In `tool_error` when the user refused the call at the approval prompt.
const DENIED_ERROR: &str = "Tool execution denied";

fn resolve_instance(db: &HcomDb, ctx: &HcomContext, payload: &HookPayload) -> Option<InstanceRow> {
    instance_binding::resolve_instance_from_binding(
        db,
        payload.session_id.as_deref(),
        ctx.process_id.as_deref(),
    )
    .filter(|instance| instance.tool == "vibe")
}

fn update_position(db: &HcomDb, ctx: &HcomContext, payload: &HookPayload, instance_name: &str) {
    let mut updates = serde_json::Map::new();
    if let Some(session_id) = payload.session_id.as_ref().filter(|s| !s.is_empty()) {
        updates.insert("session_id".into(), Value::String(session_id.clone()));
    }
    if let Some(path) = payload.transcript_path.as_ref().filter(|s| !s.is_empty()) {
        updates.insert("transcript_path".into(), Value::String(path.clone()));
    }
    let cwd = payload
        .raw
        .get("cwd")
        .and_then(Value::as_str)
        .unwrap_or_else(|| ctx.cwd.to_str().unwrap_or(""));
    if !cwd.is_empty() {
        updates.insert("directory".into(), Value::String(cwd.to_string()));
    }
    if !updates.is_empty() {
        instances::update_instance_position(db, instance_name, &updates);
    }
}

/// Bind the hook's session to the launching process and record its position.
/// Returns the instance name. Refuses a process that belongs to another tool.
///
/// `create_if_unbound` lets a fresh session with no binding left start a new
/// identity, as Claude's SessionStart does. A live launch always keeps its
/// process binding, so only `session_start` passes it: without it the shared
/// bind requires that binding in its transaction, so after `hcom stop` the
/// running process does not rejoin from its next tool or prompt hook.
fn bind_session(
    db: &HcomDb,
    ctx: &HcomContext,
    payload: &HookPayload,
    create_if_unbound: bool,
) -> Option<String> {
    let session_id = payload
        .session_id
        .as_deref()
        .filter(|sid| !sid.is_empty())?;
    let process_id = ctx.process_id.as_deref()?;
    let instance_name = match instance_binding::bind_session_to_process_for_tool(
        db,
        session_id,
        Some(process_id),
        "vibe",
        // Compaction keeps the session id, so another id is another conversation.
        instance_binding::SessionChange::NewConversation,
        create_if_unbound,
    ) {
        instance_binding::ToolCheckedBind::Bound(name) => name,
        instance_binding::ToolCheckedBind::Rejected
        | instance_binding::ToolCheckedBind::Unbound => return None,
    };
    // Keep exactly one session bound to the instance.
    let _ = db.rebind_instance_session(&instance_name, session_id);
    instance_binding::capture_and_store_launch_context(db, &instance_name);
    update_position(db, ctx, payload, &instance_name);
    crate::runtime_env::set_terminal_title(&instance_name);
    crate::relay::worker::try_spawn_worker();
    Some(instance_name)
}

/// The instance for a post-start hook, binding lazily when `session_start`
/// was missed or the session changed without one. Never creates an identity,
/// and only binds a process that is still attached: `hcom stop` drops the
/// process binding, and binding again would hand the stopped process to
/// whoever owns its session now (e.g. a replacement started by `hcom r`).
///
/// Tool hooks also fire for subagents, which share the launcher's env. A
/// subagent names its parent session, but so does a fork, so `None` is returned
/// only when such a tool call comes from a session other than the bound one.
fn resolved_instance(db: &HcomDb, ctx: &HcomContext, payload: &HookPayload) -> Option<InstanceRow> {
    let incoming = payload.session_id.as_deref().filter(|sid| !sid.is_empty());
    let mut instance = resolve_instance(db, ctx, payload);
    let stale = match (&instance, incoming) {
        (Some(inst), Some(sid)) => inst.session_id.as_deref() != Some(sid),
        (None, _) => true,
        _ => false,
    };
    if stale {
        if maybe_subagent_tool_call(payload) {
            return None;
        }
        let name = bind_session(db, ctx, payload, false)?;
        lifecycle::set_status(db, &name, ST_LISTENING, "start", Default::default());
        instance = db.get_instance_full(&name).ok().flatten();
    }
    let instance = instance?;
    update_position(db, ctx, payload, &instance.name);
    Some(instance)
}

fn maybe_subagent_tool_call(payload: &HookPayload) -> bool {
    matches!(payload.hook_name.as_str(), "pre_tool" | "post_tool")
        && payload
            .raw
            .get("parent_session_id")
            .and_then(Value::as_str)
            .is_some_and(|sid| !sid.is_empty())
}

fn context_output(text: &str) -> Value {
    json!({ "hook_specific_output": { "additional_context": text } })
}

/// Bind and go idle. The bootstrap goes out from `pre_agent`, ahead of the
/// messages: Vibe would add context from here after them.
fn handle_sessionstart(db: &HcomDb, ctx: &HcomContext, payload: &HookPayload) {
    let Some(instance_name) = bind_session(db, ctx, payload, true) else {
        return;
    };
    lifecycle::set_status(
        db,
        &instance_name,
        ST_LISTENING,
        "start",
        Default::default(),
    );
    common::notify_hook_instance_with_db(db, &instance_name);
}

/// Every user turn (typed, positional, queued, or the PTY wake): mark active
/// and attach the bootstrap (once) and pending messages.
fn handle_preagent(
    db: &HcomDb,
    ctx: &HcomContext,
    payload: &HookPayload,
) -> (Value, Option<DeliveryAck>) {
    let Some(instance) = resolved_instance(db, ctx, payload) else {
        return (json!({}), None);
    };
    let prompt = payload
        .raw
        .get("prompt")
        .and_then(Value::as_str)
        .unwrap_or("");
    let status_context = if prompt.trim() == HCOM_TRIGGER {
        "trigger"
    } else {
        "prompt"
    };
    lifecycle::set_status(
        db,
        &instance.name,
        ST_ACTIVE,
        status_context,
        Default::default(),
    );
    let bootstrap = common::inject_bootstrap_once(db, ctx, &instance.name, &instance, "vibe");
    let pending = common::prepare_pending_messages(db, &instance.name);
    let text = match (&bootstrap, &pending) {
        (Some(boot), Some(p)) => Some(format!("{boot}\n\n{}", p.formatted)),
        (Some(boot), None) => Some(boot.clone()),
        (None, Some(p)) => Some(p.formatted.clone()),
        (None, None) => None,
    };
    match text {
        Some(text) => (context_output(&text), pending.map(|p| p.ack)),
        None => (json!({}), None),
    }
}

fn handle_pretool(db: &HcomDb, ctx: &HcomContext, payload: &HookPayload) -> Value {
    if let Some(instance) = resolved_instance(db, ctx, payload) {
        common::update_tool_status(
            db,
            &instance.name,
            "vibe",
            &payload.tool_name,
            &payload.tool_input,
        );
    }
    json!({})
}

/// A tool call finished: deliver pending messages mid-turn. A finished call
/// (denied ones included) also means a pending approval was answered, so
/// leave `blocked`.
///
/// Failed calls (`tool_status: failure`, e.g. a denied approval) get no
/// messages: Vibe keeps their error outside the result content, and context
/// appended to such a result replaces what the model sees, so the model would
/// lose the error (verified 3.1.4). Messages wait for the next successful call
/// or the idle wake after the turn.
fn handle_posttool(
    db: &HcomDb,
    ctx: &HcomContext,
    payload: &HookPayload,
) -> (Value, Option<DeliveryAck>) {
    let Some(instance) = resolved_instance(db, ctx, payload) else {
        return (json!({}), None);
    };
    // Calls run in parallel: another one finishing answers nothing.
    let answered = instance.status_detail.is_empty() || instance.status_detail == payload.tool_name;
    if instance.status == ST_BLOCKED && instance.status_context == "approval" && answered {
        let denied = payload
            .raw
            .get("tool_error")
            .and_then(Value::as_str)
            .is_some_and(|error| error.contains(DENIED_ERROR));
        let answer = if denied { "denied" } else { "approved" };
        lifecycle::set_status(
            db,
            &instance.name,
            ST_ACTIVE,
            &format!("{answer}:{}", payload.tool_name),
            Default::default(),
        );
    }
    if payload.raw.get("tool_status").and_then(Value::as_str) == Some("failure") {
        return (json!({}), None);
    }
    match common::prepare_pending_messages(db, &instance.name) {
        Some(prepared) => (context_output(&prepared.formatted), Some(prepared.ack)),
        None => (json!({}), None),
    }
}

/// Vibe sends `turn_completed` only once no queued turn, approval or question
/// is left, so it marks the agent idle; the PTY wake then delivers anything
/// that arrived after the last tool call.
///
/// Vibe does not wait for these hooks, so one can arrive after a session switch.
fn handle_notification(db: &HcomDb, ctx: &HcomContext, payload: &HookPayload) -> Value {
    let Some(instance) = resolve_instance(db, ctx, payload)
        .filter(|instance| instance.session_id == payload.session_id)
    else {
        return json!({});
    };
    match payload.notification_type.as_deref() {
        Some("turn_completed" | "turn_failed") => {
            lifecycle::set_status(db, &instance.name, ST_LISTENING, "", Default::default());
            common::notify_hook_instance_with_db(db, &instance.name);
        }
        Some("approval_requested" | "question_asked") => {
            let detail = payload
                .raw
                .get("tool_name")
                .and_then(Value::as_str)
                .unwrap_or("");
            lifecycle::set_status(
                db,
                &instance.name,
                ST_BLOCKED,
                "approval",
                lifecycle::StatusUpdate {
                    detail,
                    ..Default::default()
                },
            );
        }
        _ => {}
    }
    json!({})
}

/// Vibe quit. When it only switches sessions (`clear`, or `other` for `/resume`
/// and a rewind), the next `session_start` retires this name and carries its
/// settings over. A session that is no longer the instance's own must not stop it.
fn handle_sessionend(db: &HcomDb, ctx: &HcomContext, payload: &HookPayload) -> Value {
    let Some(instance) = resolve_instance(db, ctx, payload) else {
        return json!({});
    };
    let reason = payload
        .raw
        .get("reason")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    if matches!(reason, "clear" | "other") {
        return json!({});
    }
    let incoming = payload.session_id.as_deref().filter(|sid| !sid.is_empty());
    if incoming.is_some() && incoming != instance.session_id.as_deref() {
        log::log_warn(
            "hooks",
            "vibe.sessionend_ignored",
            &format!(
                "instance={} incoming_session_id={} bound_session_id={} reason={reason}",
                instance.name,
                incoming.unwrap_or(""),
                instance.session_id.as_deref().unwrap_or(""),
            ),
        );
        return json!({});
    }
    common::finalize_session(db, &instance.name, reason, None);
    json!({})
}

fn hook_type_for_command(hook_name: &str) -> &'static str {
    VIBE_HOOK_COMMANDS
        .iter()
        .find(|(_, command, _)| *command == hook_name)
        .map(|(hook_type, _, _)| *hook_type)
        .unwrap_or("unknown")
}

fn route(
    db: &HcomDb,
    ctx: &HcomContext,
    hook_name: &str,
    payload: &HookPayload,
) -> (Value, Option<DeliveryAck>) {
    match hook_name {
        "vibe-sessionstart" => {
            handle_sessionstart(db, ctx, payload);
            (json!({}), None)
        }
        "vibe-preagent" => handle_preagent(db, ctx, payload),
        "vibe-pretool" => (handle_pretool(db, ctx, payload), None),
        "vibe-posttool" => handle_posttool(db, ctx, payload),
        "vibe-notification" => (handle_notification(db, ctx, payload), None),
        "vibe-sessionend" => (handle_sessionend(db, ctx, payload), None),
        _ => (json!({}), None),
    }
}

/// Whether hcom launched this Vibe. The plugin is off elsewhere, but a user can
/// turn it on in their own config.
fn launched_by_hcom(ctx: &HcomContext) -> bool {
    common::hook_gate_check(ctx) && ctx.raw_env.get("HCOM_TOOL").map(String::as_str) == Some("vibe")
}

pub fn dispatch_vibe_hook(hook_name: &str) -> i32 {
    let raw: Value = match serde_json::from_reader(std::io::stdin().lock()) {
        Ok(value) => value,
        Err(err) => {
            log::log_warn(
                "hooks",
                "vibe.parse_error",
                &format!("hook={hook_name} err={err}"),
            );
            return 0;
        }
    };
    // Vibe runs a plugin's hooks in the plugin's directory; the payload has the
    // session's. Moving there also makes the recorded git branch the session's.
    if let Some(cwd) = raw.get("cwd").and_then(Value::as_str) {
        let _ = std::env::set_current_dir(cwd);
    }
    let ctx = HcomContext::from_os();
    if !launched_by_hcom(&ctx) {
        return 0;
    }
    let db = match HcomDb::open() {
        Ok(db) => db,
        Err(err) => {
            log::log_warn(
                "hooks",
                "vibe.db_error",
                &format!("hook={hook_name} err={err}"),
            );
            return 0;
        }
    };
    let payload = HookPayload::from_vibe(hook_type_for_command(hook_name), raw);
    let (output, delivery_ack) =
        common::dispatch_with_panic_guard("vibe", hook_name, (json!({}), None), || {
            route(&db, &ctx, hook_name, &payload)
        });
    // Empty stdout is Vibe's pass-through.
    if output.as_object().is_some_and(|o| o.is_empty()) {
        return 0;
    }
    let mut stdout = std::io::stdout().lock();
    if serde_json::to_writer(&mut stdout, &output).is_ok()
        && stdout.flush().is_ok()
        && let Some(ack) = delivery_ack.as_ref()
    {
        common::commit_delivery_ack(&db, ack);
    }
    0
}
