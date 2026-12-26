use std::io::{Read as _, Write as _};
use std::time::Instant;

use serde_json::{Value, json};

use crate::db::{HcomDb, InstanceRow};
use crate::hooks::{HookPayload, HookResult, common};
use crate::instance_binding;
use crate::instance_lifecycle as lifecycle;
use crate::instances;
use crate::log;
use crate::shared::context::HcomContext;
use crate::shared::{ST_ACTIVE, ST_BLOCKED, ST_LISTENING};

use super::config::kimi_config_dir;

fn resolve_instance(db: &HcomDb, ctx: &HcomContext, payload: &HookPayload) -> Option<InstanceRow> {
    instance_binding::resolve_instance_from_binding(
        db,
        payload.session_id.as_deref(),
        ctx.process_id.as_deref(),
    )
}

/// Kimi fires turn, tool and permission events inside subagents too, under the
/// main agent's session id.
fn from_subagent(payload: &HookPayload) -> bool {
    payload
        .raw
        .get("agent_id")
        .and_then(Value::as_str)
        .is_some_and(|id| id != "main")
}

/// Resolve a Kimi session's transcript file.
///
/// Kimi stores each session's wire log at:
/// ```text
///   $KIMI_CODE_HOME/sessions/wd_<dir>_<hash>/<session_id>/agents/main/wire.jsonl
/// ```
/// The working-directory bucket (`wd_*`) is unknown here, so scan the buckets
/// for the one containing this session. `session_id` already carries the
/// `session_` prefix (matching the on-disk directory name).
pub fn derive_kimi_transcript_path(session_id: &str) -> Option<String> {
    let base = kimi_config_dir().join("sessions");
    if !base.exists() {
        return None;
    }
    let entries = std::fs::read_dir(&base).ok()?;
    for entry in entries.flatten() {
        let wd = entry.path();
        if !wd.is_dir() {
            continue;
        }
        let candidate = wd
            .join(session_id)
            .join("agents")
            .join("main")
            .join("wire.jsonl");
        if candidate.exists() {
            return Some(candidate.to_string_lossy().to_string());
        }
    }
    None
}

fn update_position(db: &HcomDb, ctx: &HcomContext, payload: &HookPayload, instance_name: &str) {
    let mut updates = serde_json::Map::new();
    if let Some(session_id) = payload.session_id.as_ref().filter(|s| !s.is_empty()) {
        updates.insert("session_id".into(), Value::String(session_id.clone()));
        if let Some(tp) = derive_kimi_transcript_path(session_id) {
            updates.insert("transcript_path".into(), Value::String(tp));
        }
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

pub(crate) fn handle_sessionstart(
    db: &HcomDb,
    ctx: &HcomContext,
    payload: &HookPayload,
) -> HookResult {
    // Persistent hooks also fire in plain runs; stay out of those.
    if ctx.process_id.is_none() {
        return hook_noop();
    }

    let session_id = match payload.session_id.as_deref() {
        Some(sid) => sid,
        None => return hook_noop(),
    };

    let env_tool = ctx.raw_env.get("HCOM_TOOL").cloned();
    if env_tool.as_deref().is_some_and(|tool| tool != "kimi") {
        log::log_warn(
            "hooks",
            "kimi.sessionstart.tool_env_refused",
            &format!(
                "session_id={} process_id={:?} env_tool={:?}",
                session_id, ctx.process_id, env_tool
            ),
        );
        return hook_noop();
    }

    let bind = instance_binding::bind_session_to_process_for_tool(
        db,
        session_id,
        ctx.process_id.as_deref(),
        "kimi",
        instance_binding::SessionChange::NewConversation,
        true,
    );

    log::log_info(
        "hooks",
        "kimi.sessionstart.bind",
        &format!(
            "instance={:?} session_id={} process_id={:?}",
            bind, session_id, ctx.process_id,
        ),
    );

    let instance_name = match bind {
        instance_binding::ToolCheckedBind::Bound(name) => name,
        instance_binding::ToolCheckedBind::Rejected => return hook_noop(),
        instance_binding::ToolCheckedBind::Unbound => return hook_noop(),
    };

    instance_binding::capture_and_store_launch_context(db, &instance_name);
    update_position(db, ctx, payload, &instance_name);

    lifecycle::set_status(
        db,
        &instance_name,
        ST_LISTENING,
        "start",
        Default::default(),
    );

    crate::runtime_env::set_terminal_title(&instance_name);
    crate::relay::worker::try_spawn_worker();

    // Kimi holds the first turn until this hook answers, and gives the context to
    // the model without showing it.
    let bootstrap = match db.get_instance_full(&instance_name) {
        Ok(Some(instance)) => {
            common::inject_bootstrap_once(db, ctx, &instance_name, &instance, "kimi")
        }
        _ => None,
    };
    HookResult::Allow {
        additional_context: bootstrap,
        system_message: None,
        delivery_ack: None,
    }
}

fn handle_userpromptsubmit(db: &HcomDb, ctx: &HcomContext, payload: &HookPayload) -> HookResult {
    let instance = match resolve_instance(db, ctx, payload) {
        Some(inst) => inst,
        None => return hook_noop(),
    };
    let instance_name = &instance.name;
    update_position(db, ctx, payload, instance_name);

    // Normally announced at SessionStart already. After a compaction, again.
    let bootstrap =
        common::inject_bootstrap_once(db, ctx, instance_name, &instance, &instance.tool);
    let pending = common::prepare_pending_messages(db, instance_name);
    if pending.is_none() {
        lifecycle::set_status(db, instance_name, ST_ACTIVE, "prompt", Default::default());
    }
    let (messages, delivery_ack) = pending.map(|p| (p.formatted, p.ack)).unzip();
    HookResult::Allow {
        additional_context: bootstrap,
        system_message: messages,
        delivery_ack,
    }
}

fn handle_pretooluse(db: &HcomDb, _ctx: &HcomContext, payload: &HookPayload) -> HookResult {
    let instance = match resolve_instance(db, _ctx, payload) {
        Some(inst) => inst,
        None => return hook_noop(),
    };
    let instance_name = &instance.name;

    // A background subagent works on while the main agent idles. No Stop would
    // follow to make the main agent listen again.
    if from_subagent(payload) && instance.status == ST_LISTENING {
        return hook_noop();
    }

    crate::hooks::common::update_tool_status(
        db,
        instance_name,
        "kimi",
        &payload.tool_name,
        &payload.tool_input,
    );

    hook_noop()
}

fn handle_posttooluse(_db: &HcomDb, _ctx: &HcomContext, _payload: &HookPayload) -> HookResult {
    // Kimi treats PostToolUse as observation-only; hook output is ignored and
    // must not advance the delivery cursor — silently acking here caused vanish.
    // Delivery happens at UserPromptSubmit and Stop only.
    hook_noop()
}

/// PermissionRequest (observation-only): kimi fires this just before it blocks
/// waiting for the user to approve/reject a tool call. Mark the agent `blocked`
/// so `hcom list` reflects the stall and the delivery gate (require_idle) holds
/// off injecting until the user responds. `PermissionResult` clears it.
///
/// hcom's own `[[permission.rules]]` allow-rules mean an agent's `hcom send`
/// etc. are auto-approved and never reach an `ask` — so this only fires for
/// tool calls that genuinely need a human (mirrors claude's handle_permission_request).
fn handle_permissionrequest(db: &HcomDb, ctx: &HcomContext, payload: &HookPayload) -> HookResult {
    let instance = match resolve_instance(db, ctx, payload) {
        Some(inst) => inst,
        None => return hook_noop(),
    };
    let instance_name = &instance.name;

    let detail =
        crate::hooks::family::extract_tool_detail("kimi", &payload.tool_name, &payload.tool_input);
    lifecycle::set_status(
        db,
        instance_name,
        ST_BLOCKED,
        "approval",
        lifecycle::StatusUpdate {
            detail: &detail,
            ..Default::default()
        },
    );

    hook_noop()
}

/// PermissionResult (observation-only): kimi fires this once approval resolves.
/// In every case the agent is still mid-turn — an approved tool now runs, a
/// declined one feeds rejection back to the model — so flip out of `blocked`
/// back to `active`. The `Stop` hook sets `listening` when the turn actually
/// ends. (PermissionResult carries no tool_input, so the tool name is the best
/// available detail; mirrors claude's PostToolUse "approved:" restore.)
///
/// The payload's `decision` (`approved`/`rejected`/`cancelled`/`error`) drives a
/// decision-aware context so a declined call isn't mislabeled as approved:
/// `approved:<tool>` only when actually approved, `denied:<tool>` otherwise.
///
/// A background subagent can ask while the main agent idles. The dialog is on
/// screen, so that blocks the agent too, but no Stop follows the answer: go back
/// to listening here.
fn handle_permissionresult(db: &HcomDb, ctx: &HcomContext, payload: &HookPayload) -> HookResult {
    let instance = match resolve_instance(db, ctx, payload) {
        Some(inst) => inst,
        None => return hook_noop(),
    };
    let instance_name = &instance.name;

    if from_subagent(payload)
        && db.last_unblocked_status(instance_name).as_deref() == Some(ST_LISTENING)
    {
        lifecycle::set_status(db, instance_name, ST_LISTENING, "", Default::default());
        common::notify_hook_instance_with_db(db, instance_name);
        return hook_noop();
    }

    let decision = payload.raw.get("decision").and_then(Value::as_str);
    let verb = if decision == Some("approved") {
        "approved"
    } else {
        "denied"
    };
    lifecycle::set_status(
        db,
        instance_name,
        ST_ACTIVE,
        &format!("{verb}:{}", payload.tool_name),
        Default::default(),
    );

    hook_noop()
}

/// Esc ends the turn without Stop.
fn handle_interrupt(db: &HcomDb, ctx: &HcomContext, payload: &HookPayload) -> HookResult {
    end_turn(db, ctx, payload, "interrupted", "")
}

/// An error, such as a rejected request, ends the turn without Stop.
fn handle_stopfailure(db: &HcomDb, ctx: &HcomContext, payload: &HookPayload) -> HookResult {
    let field = |key: &str| payload.raw.get(key).and_then(Value::as_str);
    let error = field("error_type").unwrap_or("unknown");
    let detail = field("error_message").unwrap_or(error);
    end_turn(db, ctx, payload, &format!("failure:{error}"), detail)
}

/// Compaction drops what hooks added to the conversation, the bootstrap too:
/// announce the agent again with its next prompt.
fn handle_postcompact(db: &HcomDb, ctx: &HcomContext, payload: &HookPayload) -> HookResult {
    if !from_subagent(payload)
        && let Some(instance) = resolve_instance(db, ctx, payload)
    {
        let mut updates = serde_json::Map::new();
        updates.insert("name_announced".into(), json!(false));
        instances::update_instance_position(db, &instance.name, &updates);
    }
    hook_noop()
}

fn end_turn(
    db: &HcomDb,
    ctx: &HcomContext,
    payload: &HookPayload,
    context: &str,
    detail: &str,
) -> HookResult {
    if from_subagent(payload) {
        return hook_noop();
    }
    if let Some(instance) = resolve_instance(db, ctx, payload) {
        lifecycle::set_status(
            db,
            &instance.name,
            ST_LISTENING,
            context,
            lifecycle::StatusUpdate {
                detail,
                ..Default::default()
            },
        );
        common::notify_hook_instance_with_db(db, &instance.name);
    }
    hook_noop()
}

pub(crate) fn handle_stop(db: &HcomDb, ctx: &HcomContext, payload: &HookPayload) -> HookResult {
    // Blocking a subagent's Stop would give it the main agent's messages.
    if from_subagent(payload) {
        return hook_noop();
    }
    let instance = match resolve_instance(db, ctx, payload) {
        Some(inst) => inst,
        None => return hook_noop(),
    };
    let instance_name = &instance.name;

    if let Some(prepared) = common::prepare_waking_messages(db, instance_name) {
        // Defer ack to dispatch after Block stdout succeeds. Leave status
        // active — listening only on empty Stop (or PTY recovery). Stop Block
        // model visibility is the same delivery class as before; UPS remains
        // the wire-proven inject path.
        return HookResult::Block {
            reason: prepared.formatted,
            delivery_ack: Some(prepared.ack),
        };
    }

    lifecycle::set_status(db, instance_name, ST_LISTENING, "", Default::default());
    common::notify_hook_instance_with_db(db, instance_name);
    hook_noop()
}

pub(crate) fn handle_sessionend(
    db: &HcomDb,
    ctx: &HcomContext,
    payload: &HookPayload,
) -> HookResult {
    let instance = match resolve_instance(db, ctx, payload) {
        Some(inst) => inst,
        None => return hook_noop(),
    };
    let instance_name = &instance.name;

    if instance.tool != "kimi" {
        log::log_warn(
            "hooks",
            "kimi.sessionend.tool_mismatch_ignored",
            &format!(
                "instance={} tool={} payload_session_id={:?}",
                instance_name, instance.tool, payload.session_id
            ),
        );
        return hook_noop();
    }

    if let Some(incoming) = payload.session_id.as_deref()
        && let Some(primary) = instance.session_id.as_deref()
        && incoming != primary
    {
        log::log_warn(
            "hooks",
            "kimi.sessionend.historical_ignored",
            &format!(
                "instance={} incoming={} primary={}",
                instance_name, incoming, primary
            ),
        );
        return hook_noop();
    }

    // Current Kimi emits SessionEnd for a real session close (`exit` or
    // `archive`). The process is necessarily still alive while this synchronous
    // hook runs, so PID liveness cannot identify a resumable transition. A new
    // in-process session starts before the old SessionEnd and is protected by
    // the historical-session guard above.
    common::finalize_session(db, instance_name, "sessionend", None);

    hook_noop()
}

fn handle_subagentstart(_db: &HcomDb, _ctx: &HcomContext, _payload: &HookPayload) -> HookResult {
    hook_noop()
}

fn handle_subagentstop(_db: &HcomDb, _ctx: &HcomContext, _payload: &HookPayload) -> HookResult {
    hook_noop()
}

fn handle_notification(_db: &HcomDb, _ctx: &HcomContext, _payload: &HookPayload) -> HookResult {
    // Kimi treats Notification as observation-only; hook output is ignored and
    // must not advance the delivery cursor — silently acking here caused vanish.
    // Delivery happens at UserPromptSubmit and Stop only.
    hook_noop()
}

fn hook_noop() -> HookResult {
    HookResult::Allow {
        additional_context: None,
        system_message: None,
        delivery_ack: None,
    }
}

pub(crate) fn get_handler(
    hook_name: &str,
) -> Option<fn(&HcomDb, &HcomContext, &HookPayload) -> HookResult> {
    match hook_name {
        "kimi-sessionstart" => Some(handle_sessionstart),
        "kimi-userpromptsubmit" => Some(handle_userpromptsubmit),
        "kimi-pretooluse" => Some(handle_pretooluse),
        "kimi-posttooluse" => Some(handle_posttooluse),
        "kimi-permissionrequest" => Some(handle_permissionrequest),
        "kimi-permissionresult" => Some(handle_permissionresult),
        "kimi-stop" => Some(handle_stop),
        "kimi-stopfailure" => Some(handle_stopfailure),
        "kimi-interrupt" => Some(handle_interrupt),
        "kimi-postcompact" => Some(handle_postcompact),
        "kimi-sessionend" => Some(handle_sessionend),
        "kimi-subagentstart" => Some(handle_subagentstart),
        "kimi-subagentstop" => Some(handle_subagentstop),
        "kimi-notification" => Some(handle_notification),
        _ => None,
    }
}

pub fn dispatch_kimi_hook(hook_name: &str) -> i32 {
    let start = Instant::now();

    let ctx = HcomContext::from_os();

    let mut input = Vec::new();
    if let Err(e) = std::io::stdin().read_to_end(&mut input) {
        log::log_error(
            "hooks",
            "kimi.stdin_error",
            &format!("hook={} err={}", hook_name, e),
        );
        return 0;
    }

    let raw: Value = match serde_json::from_slice(&input) {
        Ok(v) => v,
        Err(e) => {
            log::log_error(
                "hooks",
                "kimi.parse_error",
                &format!("hook={} err={}", hook_name, e),
            );
            return 0;
        }
    };

    let payload = HookPayload::from_kimi(hook_name, raw);

    // Pre-gate: skip UserPromptSubmit for non-participants
    if !ctx.is_launched && hook_name == "kimi-userpromptsubmit" {
        let sid = match payload.session_id.as_deref() {
            Some(sid) => sid,
            None => return 0,
        };
        if let Ok(db) = HcomDb::open() {
            if db.get_session_binding(sid).ok().flatten().is_none() {
                return 0;
            }
        } else {
            return 0;
        }
    }

    if !crate::paths::ensure_hcom_directories() {
        return 0;
    }

    let db = match HcomDb::open() {
        Ok(db) => db,
        Err(e) => {
            log::log_error("hooks", "kimi.db.error", &format!("{}", e));
            return 0;
        }
    };

    if !common::hook_gate_check(&ctx) {
        return 0;
    }

    let handler = match get_handler(hook_name) {
        Some(h) => h,
        None => {
            log::log_error(
                "hooks",
                "kimi.dispatch.unknown",
                &format!("Unknown Kimi hook: {}", hook_name),
            );
            return 0;
        }
    };

    let result = common::dispatch_with_panic_guard(
        "kimi",
        hook_name,
        HookResult::Allow {
            additional_context: None,
            system_message: None,
            delivery_ack: None,
        },
        || handler(&db, &ctx, &payload),
    );

    let exit_code = match &result {
        HookResult::Allow { .. } => 0,
        HookResult::Block { .. } => 2,
        HookResult::UpdateInput { .. } => 0,
    };

    let output = match result {
        // Kimi shows `message` to the user, and `additionalContext` only to the
        // model.
        HookResult::Allow {
            additional_context,
            system_message,
            delivery_ack,
        } if additional_context.is_some() || system_message.is_some() => {
            let mut output = serde_json::Map::new();
            if let Some(context) = additional_context {
                output.insert("additionalContext".into(), context.into());
            }
            if let Some(message) = system_message {
                output.insert("message".into(), message.into());
            }
            Some((json!({ "hookSpecificOutput": output }), delivery_ack))
        }
        HookResult::Block {
            reason,
            delivery_ack,
        } => {
            eprintln!("{}", reason);
            Some((
                json!({
                    "hookSpecificOutput": {
                        "permissionDecision": "deny",
                        "permissionDecisionReason": reason,
                    }
                }),
                delivery_ack,
            ))
        }
        _ => None,
    };

    // Mark messages read only once stdout took them: a failed write must leave
    // them unread, and a missed ack makes the PTY loop keep re-injecting `<hcom>`.
    if let Some((output, delivery_ack)) = output {
        let mut stdout = std::io::stdout().lock();
        if writeln!(stdout, "{output}")
            .and_then(|()| stdout.flush())
            .is_ok()
            && let Some(ack) = delivery_ack
        {
            common::commit_delivery_ack(&db, &ack);
        }
    }

    let total_ms = start.elapsed().as_secs_f64() * 1000.0;
    log::log_info(
        "hooks",
        "kimi.dispatch.timing",
        &format!(
            "hook={} exit_code={} total_ms={:.2}",
            hook_name, exit_code, total_ms
        ),
    );

    exit_code
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[serial_test::serial]
    fn pretooluse_records_tool_context_even_without_detail() {
        let (_dir, hcom_dir, home, _guard) = crate::hooks::test_helpers::isolated_test_env();
        let db = HcomDb::open_at(&hcom_dir.join("hcom.db")).unwrap();
        db.save_instance_named(
            "luna",
            json!({"tool": "kimi", "created_at": 1.0, "status": "listening"})
                .as_object()
                .unwrap(),
        )
        .unwrap();
        db.rebind_session("ses-kimi", "luna").unwrap();
        db.set_process_binding("pid-kimi", "ses-kimi", "luna")
            .unwrap();
        let ctx = HcomContext::from_env(
            &std::collections::HashMap::from([("HCOM_PROCESS_ID".into(), "pid-kimi".into())]),
            home,
        );
        for (tool, input, expected_detail) in [
            ("Bash", json!({"command": "echo hello"}), "echo hello"),
            ("Unknown", json!({}), ""),
        ] {
            let payload = HookPayload::from_kimi(
                "kimi-pretooluse",
                json!({"session_id": "ses-kimi", "tool_name": tool, "tool_input": input}),
            );
            handle_pretooluse(&db, &ctx, &payload);
            let row = db.get_instance_full("luna").unwrap().unwrap();
            assert_eq!(row.status, ST_ACTIVE);
            assert_eq!(row.status_context, format!("tool:{tool}"));
            assert_eq!(row.status_detail, expected_detail);
        }
    }
}
