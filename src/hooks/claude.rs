//! Claude Code hook handler, settings management, and subagent lifecycle.
//!
//! Claude lifecycle, tool, failure, permission, and subagent hooks.

use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::{Context, Result, bail};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::LazyLock;

use crate::bootstrap;
use crate::config::HcomConfig;
use crate::db::{HcomDb, InstanceRow};
use crate::hooks::common;
use crate::hooks::family;
use crate::hooks::runtime::{self, LaunchCtx, PerRunAdapter, RuntimeInjection};
use crate::hooks::{DeliveryAck, HookPayload};
use crate::instance_binding;
use crate::instance_lifecycle as lifecycle;
use crate::instance_names;
use crate::instances;
use crate::log;
use crate::messages;
use crate::paths;
use crate::shared::context::HcomContext;
use crate::shared::{ST_ACTIVE, ST_BLOCKED, ST_INACTIVE, ST_LISTENING};

const HOOK_SESSIONSTART: &str = "sessionstart";
const HOOK_USERPROMPTSUBMIT: &str = "userpromptsubmit";
const HOOK_PRE: &str = "pre";
const HOOK_POST: &str = "post";
const HOOK_POST_FAILURE: &str = "post-failure";
const HOOK_NOTIFY: &str = "notify";
const HOOK_PERMISSION_REQUEST: &str = "permission-request";
const HOOK_PERMISSION_DENIED: &str = "permission-denied";
const HOOK_SUBAGENT_START: &str = "subagent-start";
const HOOK_SUBAGENT_STOP: &str = "subagent-stop";
const HOOK_SESSIONEND: &str = "sessionend";
const HOOK_STOP_FAILURE: &str = "stop-failure";
const HOOK_POLL: &str = "poll";

fn is_subagent_tool(tool_name: &str) -> bool {
    matches!(tool_name, "Agent" | "Task")
}

fn is_shell_tool(tool_name: &str) -> bool {
    matches!(tool_name, "Bash" | "PowerShell")
}

// This is deliberately a protocol detector, not a security boundary. A
// standalone hcom command token anywhere in a child shell command is enough to
// instrument it. Bias toward false positives: adding actor identity to a
// command that merely mentions hcom is harmless, while missing a wrapped hcom
// invocation can silently attribute it to the shared root Claude session.
static RE_HCOM_COMMAND_TOKEN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?m)(?:^|[\s;&|('"`])(?:\$\{?HCOM\}?|(?:[^\s;&|()'"`]+/)*hcom)(?:$|[\s;&|)('"`])"#,
    )
    .unwrap()
});

fn visibly_invokes_hcom(command: &str) -> bool {
    RE_HCOM_COMMAND_TOKEN.is_match(command)
}

fn child_visibly_invokes_hcom(payload: &HookPayload) -> bool {
    payload
        .raw
        .get("agent_id")
        .and_then(Value::as_str)
        .is_some_and(|agent_id| !agent_id.is_empty())
        && is_shell_tool(&payload.tool_name)
        && payload
            .tool_input
            .get("command")
            .and_then(Value::as_str)
            .is_some_and(visibly_invokes_hcom)
}

fn powershell_single_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

/// Handle a Claude hook — entry point from router.
///
/// Reads JSON from stdin, builds context, dispatches to appropriate handler.
/// Returns exit code (0 = success/non-participant, 2 = message delivered).
///
pub fn dispatch_claude_hook(hook_type: &str) -> i32 {
    let start = Instant::now();

    // Read stdin JSON
    let mut input = Vec::new();
    if let Err(e) = std::io::stdin().read_to_end(&mut input) {
        log::log_error(
            "hooks",
            "claude.stdin_error",
            &format!("hook={} err={}", hook_type, e),
        );
        return 0;
    }

    let raw: Value = match serde_json::from_slice(&input) {
        Ok(v) => v,
        Err(e) => {
            log::log_error(
                "hooks",
                "claude.parse_error",
                &format!("hook={} err={}", hook_type, e),
            );
            return 0;
        }
    };

    // Open DB (includes schema migration/compat check)
    let db = match HcomDb::open() {
        Ok(db) => db,
        Err(e) => {
            log::log_warn(
                "hooks",
                "claude.db_error",
                &format!("hook={} err={}", hook_type, e),
            );
            return 0;
        }
    };

    let ctx = HcomContext::from_os();
    let mut payload = HookPayload::from_claude(raw);

    // Per-run hooks only load in hcom launches, which always set
    // HCOM_PROCESS_ID. Anything else (a leftover global hook, a manual run) is
    // not an hcom participant: stay silent.
    if ctx.process_id.is_none() {
        return 0;
    }

    let (exit_code, stdout, delivery_ack, timing) = common::dispatch_with_panic_guard(
        "claude",
        hook_type,
        (0, String::new(), None, DispatchTiming::default()),
        || route_claude_hook(&db, &ctx, hook_type, &mut payload),
    );

    // Output result
    if !stdout.is_empty() {
        let mut writer = std::io::stdout().lock();
        if let Err(e) = write_hook_output(&db, &mut writer, &stdout, delivery_ack.as_ref()) {
            log::log_error(
                "hooks",
                "claude.stdout_error",
                &format!("hook={} err={}", hook_type, e),
            );
        }
    }

    let total_ms = start.elapsed().as_secs_f64() * 1000.0;
    let tool_name = payload.tool_name.as_str();
    log::log_info(
        "hooks",
        "claude.dispatch.timing",
        &timing.format(hook_type, tool_name, exit_code, total_ms),
    );

    exit_code
}

fn write_hook_output(
    db: &HcomDb,
    writer: &mut impl std::io::Write,
    stdout: &str,
    delivery_ack: Option<&DeliveryAck>,
) -> std::io::Result<()> {
    writer.write_all(stdout.as_bytes())?;
    writer.flush()?;
    if let Some(ack) = delivery_ack {
        common::commit_delivery_ack(db, ack);
    }
    Ok(())
}

/// A wake is only ever the exact `<hcom>` marker.  In particular, do not
/// consume a user's draft when terminal injection and typing overlap.
fn is_bare_hcom_wake(payload: &HookPayload) -> bool {
    payload
        .raw
        .get("prompt")
        .and_then(Value::as_str)
        .is_some_and(|prompt| prompt.trim() == "<hcom>")
}

/// Prevent an injected wake with no accompanying context from reaching Claude.
/// Claude displays `reason` to the user without adding it to model context.
fn block_bare_hcom_wake(reason: &str) -> (i32, String, Option<DeliveryAck>) {
    let output = serde_json::json!({
        "decision": "block",
        "reason": reason,
        "suppressOriginalPrompt": true,
    });
    (0, output.to_string(), None)
}

fn block_unroutable_bare_hcom_wake() -> (i32, String, Option<DeliveryAck>) {
    // A delivery race, session switch, stale/missing binding, conflicting
    // identity evidence, or a wake landing in a subagent view can all arrive
    // here. None of the available signals can tell those apart reliably
    // (launch environment is replayed by Claude), so say so explicitly.
    block_bare_hcom_wake(
        "hcom received a wake but could not prepare delivery context for this Claude session. Another hook may already have delivered the message, or session attribution may have failed (for example, a switched or unbound session). No action is needed unless you were expecting a message; then return to the agent's main session or retry with `hcom kill <name> && hcom r <name>`. To join this session to hcom, run `hcom start`.",
    )
}

/// Per-stage timing collected during dispatch,
#[derive(Default)]
struct DispatchTiming {
    init_ms: Option<f64>,
    session_ms: Option<f64>,
    resolve_ms: Option<f64>,
    bind_ms: Option<f64>,
    handler_ms: Option<f64>,
    subagent_check_ms: Option<f64>,
    task_ms: Option<f64>,
    instance: Option<String>,
    context: Option<&'static str>,
    result: Option<&'static str>,
}

impl DispatchTiming {
    /// Format timing fields as key=value pairs for log line.
    fn format(&self, hook_type: &str, tool_name: &str, exit_code: i32, total_ms: f64) -> String {
        let instance = self.instance.as_deref();
        let mut parts = vec![format!("hook={}", hook_type)];
        if !tool_name.is_empty() {
            parts.push(format!("tool={}", tool_name));
        }
        if let Some(name) = instance {
            parts.push(format!("instance={}", name));
        }
        if let Some(v) = self.init_ms {
            parts.push(format!("init_ms={:.2}", v));
        }
        if let Some(v) = self.session_ms {
            parts.push(format!("session_ms={:.2}", v));
        }
        if let Some(v) = self.resolve_ms {
            parts.push(format!("resolve_ms={:.2}", v));
        }
        if let Some(v) = self.bind_ms {
            parts.push(format!("bind_ms={:.2}", v));
        }
        if let Some(v) = self.handler_ms {
            parts.push(format!("handler_ms={:.2}", v));
        }
        if let Some(v) = self.subagent_check_ms {
            parts.push(format!("subagent_check_ms={:.2}", v));
        }
        if let Some(v) = self.task_ms {
            parts.push(format!("task_ms={:.2}", v));
        }
        parts.push(format!("total_ms={:.2}", total_ms));
        parts.push(format!("exit_code={}", exit_code));
        if let Some(ctx) = self.context {
            parts.push(format!("context={}", ctx));
        }
        if let Some(r) = self.result {
            parts.push(format!("result={}", r));
        }
        parts.join(" ")
    }
}

/// Core dispatcher — routes to appropriate handler.
///
/// Returns (exit_code, stdout_string, deferred delivery ack, timing).
fn route_claude_hook(
    db: &HcomDb,
    ctx: &HcomContext,
    hook_type: &str,
    payload: &mut HookPayload,
) -> (i32, String, Option<DeliveryAck>, DispatchTiming) {
    let dispatch_start = Instant::now();
    let mut timing = DispatchTiming::default();

    // Ensure directories and init DB
    if !paths::ensure_hcom_directories() {
        return (0, String::new(), None, timing);
    }

    timing.init_ms = Some(dispatch_start.elapsed().as_secs_f64() * 1000.0);

    // Correct session_id (fork bug workaround)
    let session_start = Instant::now();
    let use_fork_env_session = should_use_fork_env_session_id(db, ctx, &payload.raw);
    let session_id = get_real_session_id(
        &payload.raw,
        ctx.claude_env_file.as_deref(),
        use_fork_env_session,
    );

    // Update payload in place so downstream handlers don't need another raw clone.
    payload.session_id = Some(session_id.clone());
    if let Some(obj) = payload.raw.as_object_mut() {
        obj.insert("session_id".into(), Value::String(session_id.clone()));
    }
    timing.session_ms = Some(session_start.elapsed().as_secs_f64() * 1000.0);

    // SessionStart — no instance resolution needed
    if hook_type == HOOK_SESSIONSTART {
        let handler_start = Instant::now();
        let result = handle_sessionstart(
            db,
            ctx,
            &session_id,
            payload.transcript_path.as_deref(),
            &payload.raw,
        );
        timing.handler_ms = Some(handler_start.elapsed().as_secs_f64() * 1000.0);
        return (result.0, result.1, None, timing);
    }

    // Claude identifies the hook's actor with agent_id. All actors share the
    // root session_id. Actor routing must therefore happen before any lifecycle handling.
    let raw_agent_id = payload
        .raw
        .get("agent_id")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    if let Some(agent_id) = raw_agent_id {
        // Every Claude subagent carries agent_id on its hooks regardless of
        // whether its root ever ran `hcom start` — that's a property of
        // Claude's hook schema, not of hcom participation. Act only if the
        // shared session_id actually has an hcom root binding; otherwise this
        // whole branch (including the `hcom start --name ...` hint at
        // SubagentStart) must be a silent no-op, same as any other
        // nonparticipant hook.
        let root_name = match db.get_session_binding(&session_id) {
            Ok(Some(root_name)) => root_name,
            Ok(None) => {
                if hook_type == HOOK_PRE && child_visibly_invokes_hcom(payload) {
                    let output = serde_json::json!({
                        "hookSpecificOutput": {
                            "hookEventName": "PreToolUse",
                            "permissionDecision": "deny",
                            "permissionDecisionReason":
                                "This Claude subagent cannot join hcom before its parent. Run `hcom start` in the parent Claude session first, then spawn a new subagent.",
                        }
                    });
                    return (0, output.to_string(), None, timing);
                }
                if hook_type == HOOK_USERPROMPTSUBMIT && is_bare_hcom_wake(payload) {
                    let (code, stdout, ack) = block_unroutable_bare_hcom_wake();
                    return (code, stdout, ack, timing);
                }
                return (0, String::new(), None, timing);
            }
            Err(_) => {
                if hook_type == HOOK_USERPROMPTSUBMIT && is_bare_hcom_wake(payload) {
                    let (code, stdout, ack) = block_unroutable_bare_hcom_wake();
                    return (code, stdout, ack, timing);
                }
                return (0, String::new(), None, timing);
            }
        };
        let (validated_root, _, root_is_primary) = common::init_hook_context(
            db,
            ctx,
            &session_id,
            payload.transcript_path.as_deref().unwrap_or(""),
        );
        if validated_root.as_deref() != Some(root_name.as_str()) || !root_is_primary {
            if matches!(
                hook_type,
                HOOK_POST | HOOK_POST_FAILURE | HOOK_PERMISSION_DENIED
            ) {
                revoke_shell_actor_for_hook(db, &session_id, payload, Some(&agent_id));
            }
            timing.result = Some("historical_session");
            log::log_warn(
                "hooks",
                "claude.historical_subagent_hook_rejected",
                &format!(
                    "hook={} session_id={} root={}",
                    hook_type, session_id, root_name
                ),
            );
            if hook_type == HOOK_USERPROMPTSUBMIT && is_bare_hcom_wake(payload) {
                let (code, stdout, ack) = block_unroutable_bare_hcom_wake();
                return (code, stdout, ack, timing);
            }
            return (0, String::new(), None, timing);
        }
        let subagent_check_start = Instant::now();
        let (exit_code, stdout, delivery_ack) = route_subagent_actor_hook(
            db,
            hook_type,
            payload,
            &agent_id,
            &session_id,
            &root_name,
            &mut timing,
        );
        timing.subagent_check_ms = Some(subagent_check_start.elapsed().as_secs_f64() * 1000.0);
        return (exit_code, stdout, delivery_ack, timing);
    }

    // ---- Root/main-thread hook (no agent_id) from here on ----

    // Capability revocation is keyed by (session_id, tool_use_id) alone, so it
    // must not depend on identity resolution: a hook we cannot attribute would
    // otherwise leave the shell actor's `hcom send` capability granted forever.
    if matches!(
        hook_type,
        HOOK_POST | HOOK_POST_FAILURE | HOOK_PERMISSION_DENIED
    ) {
        revoke_shell_actor_for_hook(db, &session_id, payload, None);
    }

    let tool_name = payload.tool_name.as_str();
    // Resolve parent instance
    let resolve_start = Instant::now();
    let (instance_name, updates, _is_matched_resume) = common::init_hook_context(
        db,
        ctx,
        &session_id,
        payload.transcript_path.as_deref().unwrap_or(""),
    );
    timing.resolve_ms = Some(resolve_start.elapsed().as_secs_f64() * 1000.0);

    // Participation requires a trusted session/process binding. Shell output
    // can quote another participant's marker and is not identity evidence.
    let Some(ref instance_name) = instance_name else {
        timing.result = Some("no_instance");
        if hook_type == HOOK_USERPROMPTSUBMIT && is_bare_hcom_wake(payload) {
            let (code, stdout, ack) = block_unroutable_bare_hcom_wake();
            return (code, stdout, ack, timing);
        }
        return (0, String::new(), None, timing);
    };

    let instance_data = match db.get_instance_full(instance_name) {
        Ok(Some(data)) => data,
        _ => {
            timing.result = Some("no_instance_data");
            if hook_type == HOOK_USERPROMPTSUBMIT && is_bare_hcom_wake(payload) {
                let (code, stdout, ack) = block_unroutable_bare_hcom_wake();
                return (code, stdout, ack, timing);
            }
            return (0, String::new(), None, timing);
        }
    };

    let is_primary_generation = instance_data.session_id.as_deref() == Some(session_id.as_str());
    if !is_primary_generation {
        timing.instance = Some(instance_name.clone());
        timing.result = Some("historical_session");
        log::log_warn(
            "hooks",
            "claude.historical_root_hook_rejected",
            &format!(
                "hook={} session_id={} instance={} primary_session={:?}",
                hook_type, session_id, instance_name, instance_data.session_id
            ),
        );
        if hook_type == HOOK_SESSIONEND {
            let handler_start = Instant::now();
            let (code, stdout) =
                handle_sessionend(db, instance_name, &session_id, &payload.raw, &updates);
            timing.handler_ms = Some(handler_start.elapsed().as_secs_f64() * 1000.0);
            return (code, stdout, None, timing);
        }
        if hook_type == HOOK_USERPROMPTSUBMIT && is_bare_hcom_wake(payload) {
            let (code, stdout, ack) = block_unroutable_bare_hcom_wake();
            return (code, stdout, ack, timing);
        }
        return (0, String::new(), None, timing);
    }

    // Claude's transcript, where usage is read from, doesn't have this.
    if let Some(window) = payload
        .raw
        .pointer("/context_window/context_window_size")
        .and_then(Value::as_u64)
        && instance_data.context_window() != Some(window)
    {
        let _ = db.set_context_window(instance_name, window);
    }

    if hook_type == HOOK_PRE && is_subagent_tool(tool_name) {
        let task_start = Instant::now();
        common::update_tool_status(db, instance_name, "claude", tool_name, &payload.tool_input);
        timing.task_ms = Some(task_start.elapsed().as_secs_f64() * 1000.0);
        return (0, String::new(), None, timing);
    }
    if hook_type == HOOK_POST && is_subagent_tool(tool_name) {
        let task_start = Instant::now();
        let stdout = end_task(db, instance_name, &payload.raw).unwrap_or_default();
        timing.task_ms = Some(task_start.elapsed().as_secs_f64() * 1000.0);
        return (0, stdout, None, timing);
    }

    if hook_type == HOOK_USERPROMPTSUBMIT {
        // A missing completion hook is uncertain lifecycle, not identity.
        // Only mark old child rows stale for display; never delete or reroute them.
        mark_stale_subagents(db, &session_id);
        // Fall through to parent handler for PTY message delivery
    }

    // Dispatch to handler
    timing.instance = Some(instance_name.clone());
    let handler_start = Instant::now();
    let (exit_code, stdout, delivery_ack) = match hook_type {
        HOOK_PRE => {
            let (code, stdout) = handle_pretooluse(db, payload, instance_name, &session_id, None);
            (code, stdout, None)
        }
        HOOK_POST => handle_posttooluse(db, ctx, payload, instance_name, &instance_data, &updates),
        HOOK_POST_FAILURE => {
            let (code, stdout) = handle_tool_failure(db, payload, instance_name, &session_id, None);
            (code, stdout, None)
        }
        HOOK_PERMISSION_DENIED => {
            let (code, stdout) =
                handle_permission_denied(db, payload, instance_name, &session_id, None);
            (code, stdout, None)
        }
        HOOK_STOP_FAILURE => {
            let (code, stdout) = handle_stop_failure(db, payload, instance_name);
            (code, stdout, None)
        }
        HOOK_POLL => {
            reap_finished_subagents(db, &session_id, &payload.raw);
            handle_poll(db, ctx, instance_name, &instance_data)
        }
        HOOK_NOTIFY => {
            let (code, stdout) = handle_notify(db, payload, instance_name, &updates);
            (code, stdout, None)
        }
        HOOK_PERMISSION_REQUEST => {
            let (code, stdout) = handle_permission_request(db, payload, instance_name, &updates);
            (code, stdout, None)
        }
        HOOK_USERPROMPTSUBMIT => {
            handle_userpromptsubmit(db, ctx, payload, instance_name, &updates, &instance_data)
        }
        HOOK_SESSIONEND => {
            let (code, stdout) =
                handle_sessionend(db, instance_name, &session_id, &payload.raw, &updates);
            (code, stdout, None)
        }
        _ => (0, String::new(), None),
    };
    timing.handler_ms = Some(handler_start.elapsed().as_secs_f64() * 1000.0);

    (exit_code, stdout, delivery_ack, timing)
}

/// Route a hook whose payload carries a non-empty `agent_id` — i.e. one that
/// fired inside a subagent's own execution context. Claude's verified
/// `agent_id`, not parent display state, is the actor signal.
///
/// Returns (exit_code, stdout, delivery_ack).
fn route_subagent_actor_hook(
    db: &HcomDb,
    hook_type: &str,
    payload: &HookPayload,
    agent_id: &str,
    session_id: &str,
    root_name: &str,
    timing: &mut DispatchTiming,
) -> (i32, String, Option<DeliveryAck>) {
    timing.context = Some("subagent");

    if matches!(
        hook_type,
        HOOK_POST | HOOK_POST_FAILURE | HOOK_PERMISSION_DENIED
    ) {
        revoke_shell_actor_for_hook(db, session_id, payload, Some(agent_id));
    }

    if hook_type == HOOK_SUBAGENT_START {
        return handle_subagent_start(db, payload, agent_id, session_id, root_name, timing);
    }

    // SubagentStop resolves its own row and handles a missing row safely.
    if hook_type == HOOK_SUBAGENT_STOP {
        return subagent_stop(db, session_id, &payload.raw);
    }

    // Every other subagent hook requires a known actor row. A missing row is
    // not proof that the hook belongs to the root, so fail closed.
    let Ok(Some(subagent_instance)) = db.get_instance_by_agent_id(agent_id) else {
        timing.result = Some("unknown_subagent_actor");
        // Without a capability the CLI would fall back to the shared process
        // binding and act as the root.
        if hook_type == HOOK_PRE && child_visibly_invokes_hcom(payload) {
            let output = serde_json::json!({
                "hookSpecificOutput": {
                    "hookEventName": "PreToolUse",
                    "permissionDecision": "deny",
                    "permissionDecisionReason":
                        "This Claude subagent has no hcom identity, so hcom commands are blocked. Continue without hcom.",
                }
            });
            return (0, output.to_string(), None);
        }
        return (0, String::new(), None);
    };
    refresh_subagent_last_seen(db, &subagent_instance);

    let tool_name = payload.tool_name.as_str();

    // A subagent's own Agent/Task calls just update its status; the child it
    // spawns still attaches to the root (see `handle_subagent_start`), not to
    // this acting subagent.
    if hook_type == HOOK_PRE && is_subagent_tool(tool_name) {
        common::update_tool_status(
            db,
            &subagent_instance,
            "claude",
            tool_name,
            &payload.tool_input,
        );
        return (0, String::new(), None);
    }
    if hook_type == HOOK_POST && is_subagent_tool(tool_name) {
        let stdout = end_task(db, &subagent_instance, &payload.raw).unwrap_or_default();
        return (0, stdout, None);
    }

    match hook_type {
        HOOK_PRE => {
            let (code, stdout) =
                handle_pretooluse(db, payload, &subagent_instance, session_id, Some(agent_id));
            (code, stdout, None)
        }
        HOOK_POST => {
            revoke_shell_actor_for_hook(db, session_id, payload, Some(agent_id));
            if is_shell_tool(tool_name) {
                subagent_posttooluse(db, &subagent_instance)
            } else {
                (0, String::new(), None)
            }
        }
        HOOK_POST_FAILURE => {
            let (code, stdout) =
                handle_tool_failure(db, payload, &subagent_instance, session_id, Some(agent_id));
            (code, stdout, None)
        }
        HOOK_PERMISSION_DENIED => {
            let (code, stdout) = handle_permission_denied(
                db,
                payload,
                &subagent_instance,
                session_id,
                Some(agent_id),
            );
            (code, stdout, None)
        }
        HOOK_STOP_FAILURE => {
            let (code, stdout) = handle_stop_failure(db, payload, &subagent_instance);
            (code, stdout, None)
        }
        HOOK_PERMISSION_REQUEST => {
            let (code, stdout) =
                handle_permission_request(db, payload, &subagent_instance, &Default::default());
            (code, stdout, None)
        }
        HOOK_USERPROMPTSUBMIT if is_bare_hcom_wake(payload) => block_unroutable_bare_hcom_wake(),
        _ => (0, String::new(), None),
    }
}

fn handle_subagent_start(
    db: &HcomDb,
    payload: &HookPayload,
    agent_id: &str,
    session_id: &str,
    root_name: &str,
    timing: &mut DispatchTiming,
) -> (i32, String, Option<DeliveryAck>) {
    let agent_type = payload
        .raw
        .get("agent_type")
        .and_then(|value| value.as_str())
        .unwrap_or("");

    // Every subagent — however deeply Claude nests it in its own hierarchy —
    // attaches directly to the root hcom instance. Claude's hook schema gives
    // no reliable way to correlate a nested Agent/Task call with the specific
    // child that issued it (the same prompt_id can be reused by an
    // interleaved sibling, see history of this function), so root attribution
    // is the only thing knowable without guessing.
    let effective_agent_type = if agent_type.is_empty() {
        "task"
    } else {
        agent_type
    };
    let Some(name) = ensure_subagent_row(db, root_name, session_id, agent_id, effective_agent_type)
    else {
        timing.result = Some("subagent_row_allocation_failed");
        return (0, String::new(), None);
    };
    refresh_subagent_last_seen(db, &name);

    let stdout = build_subagent_start_output(&payload.raw, root_name)
        .and_then(|output| serde_json::to_string(&output).ok())
        .unwrap_or_default();
    (0, stdout, None)
}

/// Return the session id carried directly by the hook payload.
fn hook_payload_session_id(raw: &Value) -> &str {
    let hook_session_id = raw
        .get("session_id")
        .or_else(|| raw.get("sessionId"))
        .and_then(|value| value.as_str())
        .unwrap_or("");
    if !hook_session_id.is_empty() {
        return hook_session_id;
    }
    raw.get("session")
        .and_then(|session| {
            session
                .get("session_id")
                .or_else(|| session.get("sessionId"))
                .and_then(|value| value.as_str())
        })
        .unwrap_or("")
}

fn session_id_from_claude_env_file(env_file: Option<&str>) -> Option<String> {
    let path = Path::new(env_file?);
    let parts: Vec<&str> = path
        .components()
        .filter_map(|component| component.as_os_str().to_str())
        .collect();
    let index = parts.iter().position(|part| *part == "session-env")?;
    let candidate = *parts.get(index + 1)?;
    (candidate.len() == 36
        && candidate
            .chars()
            .filter(|character| *character == '-')
            .count()
            == 4)
        .then(|| candidate.to_string())
}

fn is_fresh_claude_process_placeholder(
    db: &HcomDb,
    process_session_id: Option<&str>,
    process_owner: Option<&str>,
    expected_session_id: Option<&str>,
) -> bool {
    process_session_id.is_none()
        && process_owner.is_some_and(|owner| {
            db.get_instance_full(owner)
                .ok()
                .flatten()
                .is_some_and(|instance| {
                    let resumed_generation = expected_session_id.is_some_and(|session_id| {
                        instance.session_id.as_deref() == Some(session_id)
                    });
                    (instance.session_id.is_none() || resumed_generation)
                        && (resumed_generation
                            || instances::is_launching_placeholder(&instance)
                            || (instance.status == ST_BLOCKED
                                && instance.status_context == "launch_blocked")
                            // Delivery gates (`tui:*`) annotate a listening row
                            // in place, so they can replace the launch context
                            // while Claude is still booting.
                            || (instance.status == ST_LISTENING
                                && (matches!(
                                    instance.status_context.as_str(),
                                    "start" | "ready_observed" | "launch_blocked_cleared"
                                ) || instance.status_context.starts_with("tui:"))))
                })
        })
}

/// `HCOM_IS_FORK` is persistent session environment, so it cannot by itself
/// authorize replacing the hook payload's session id. The env-file workaround
/// is allowed for the original fresh hcom-fork placeholder, or on later
/// non-SessionStart hooks only when this exact worker is already bound to the
/// env-file generation.
fn should_use_fork_env_session_id(db: &HcomDb, ctx: &HcomContext, raw: &Value) -> bool {
    if !ctx.is_fork {
        return false;
    }
    let Some(env_session_id) = session_id_from_claude_env_file(ctx.claude_env_file.as_deref())
    else {
        return false;
    };
    let Some(process_id) = ctx.process_id.as_deref() else {
        return false;
    };
    let Ok(Some((process_session_id, process_owner))) = db.get_process_binding_full(process_id)
    else {
        return false;
    };
    let fresh_placeholder = is_fresh_claude_process_placeholder(
        db,
        process_session_id.as_deref(),
        Some(process_owner.as_str()),
        None,
    );
    let source = raw.get("source").and_then(Value::as_str).unwrap_or("");
    if matches!(source, "fork" | "startup" | "resume") {
        return fresh_placeholder;
    }
    process_session_id.as_deref() == Some(env_session_id.as_str())
}

/// Get the effective session id, applying Claude Code's `--fork-session`
/// workaround only after the worker binding proves the env file belongs to
/// this launch/generation.
fn get_real_session_id(
    raw: &Value,
    env_file: Option<&str>,
    allow_fork_env_override: bool,
) -> String {
    let hook_session_id = hook_payload_session_id(raw);
    if allow_fork_env_override && let Some(candidate) = session_id_from_claude_env_file(env_file) {
        log::log_info(
            "hooks",
            "get_real_session_id.from_env_file",
            &format!(
                "candidate={} hook_session_id={}",
                candidate, hook_session_id
            ),
        );
        return candidate;
    }
    hook_session_id.to_string()
}

/// Handle SessionStart: bind session, inject bootstrap.
fn handle_sessionstart(
    db: &HcomDb,
    ctx: &HcomContext,
    session_id: &str,
    transcript_path: Option<&str>,
    raw: &Value,
) -> (i32, String) {
    let poll_port = ctx
        .process_id
        .as_deref()
        .and_then(|process| db.get_process_binding(process).ok().flatten())
        .and_then(|name| db.get_notify_endpoint_port(&name, "plugin"));
    let result = bind_sessionstart(db, ctx, session_id, transcript_path, raw);
    // The mod's poll may still be waiting for the previous session in this
    // process; it only polls for the new one once it returns.
    if let Some(port) = poll_port {
        crate::notify::wake_ports(&[port], crate::notify::WAKE_TARGETED_MS);
    }
    // Print mode has no PTY delivery loop to observe readiness. A successful
    // binding and bootstrap is its readiness signal, including resume/fork.
    if ctx.is_launched
        && !ctx.is_pty_mode
        && !result.1.is_empty()
        && let Some(batch_id) = ctx.launch_batch_id.as_deref()
        && let Ok(Some(name)) = db.get_session_binding(session_id)
        && !common::launch_reached_ready(db, &name, batch_id)
        && let Err(error) = db.emit_ready_event(&name, ST_LISTENING, "start")
    {
        log::log_warn(
            "hooks",
            "sessionstart.ready_event_fail",
            &format!("instance={name} batch_id={batch_id} err={error}"),
        );
    }
    result
}

fn bind_sessionstart(
    db: &HcomDb,
    ctx: &HcomContext,
    session_id: &str,
    transcript_path: Option<&str>,
    raw: &Value,
) -> (i32, String) {
    let source = raw.get("source").and_then(Value::as_str).unwrap_or("");
    // Per-run hooks only load in hcom launches, so both are always present;
    // stay silent rather than guess if a payload arrives without them.
    let Some(process_id) = ctx.process_id.as_deref() else {
        return (0, String::new());
    };
    if session_id.is_empty() {
        return (0, String::new());
    }

    // Compaction keeps the session and process, so the existing binding is
    // enough: re-inject the bootstrap without loading lineage evidence.
    if source == "compact"
        && let Some(output) = handle_compact_recovery(db, ctx, session_id, process_id)
    {
        log::log_info(
            "hooks",
            "sessionstart.compact_recovery",
            &format!("session_id={session_id} process_id={process_id}"),
        );
        return (0, serde_json::to_string(&output).unwrap_or_default());
    }

    let transcript_path = transcript_path.unwrap_or("");
    let evidence = match common::load_claude_identity_evidence(
        db,
        process_id,
        session_id,
        transcript_path,
        |evidence| {
            let fresh_process_placeholder = is_fresh_claude_process_placeholder(
                db,
                evidence.process_session_id.as_deref(),
                evidence.process_owner.as_deref(),
                Some(session_id),
            );
            should_scan_sessionstart_lineage(
                ctx.is_fork && fresh_process_placeholder,
                source,
                evidence.session_owner.is_some(),
                evidence.validated_session_owner.is_some(),
                evidence.owners_disagree,
            )
        },
    ) {
        Ok(evidence) => evidence,
        Err(error) => {
            log::log_warn(
                "hooks",
                "sessionstart.identity_evidence_error",
                &format!(
                    "source={} session_id={} transcript_path={} process_id={:?} err={} mutated=false",
                    source, session_id, transcript_path, process_id, error
                ),
            );
            return (0, String::new());
        }
    };
    let fresh_process_placeholder = is_fresh_claude_process_placeholder(
        db,
        evidence.process_session_id.as_deref(),
        evidence.process_owner.as_deref(),
        Some(session_id),
    );
    let fresh_hcom_fork_launch = ctx.is_fork && fresh_process_placeholder;
    let native_lineage_source = matches!(source, "fork" | "startup" | "resume");

    log::log_info(
        "hooks",
        "sessionstart.entry",
        &format!(
            "source={} session_id={} transcript_path={} process_id={:?} process_binding={:?} process_owner={:?} process_session_id={:?} session_owner={:?} validated_session_owner={:?} transcript_owners={:?} hcom_is_fork={} fresh_process_placeholder={} fresh_hcom_fork_launch={}",
            source,
            session_id,
            transcript_path,
            process_id,
            evidence.process_binding,
            evidence.process_owner,
            evidence.process_session_id,
            evidence.session_owner,
            evidence.validated_session_owner,
            evidence.lineage,
            ctx.is_fork,
            fresh_process_placeholder,
            fresh_hcom_fork_launch,
        ),
    );

    // `/branch` ends the old conversation before it starts the new one. A fork
    // that starts while this process's conversation is still live runs in a
    // background process: that conversation, moved there, or a `/fork` copy.
    let background_fork = source == "fork"
        && evidence.session_owner.is_none()
        && evidence.process_owner.is_some()
        && !fresh_process_placeholder;
    let moved_owner = background_fork
        .then(|| moved_to_background(db, &evidence, session_id))
        .flatten();
    if background_fork && moved_owner.is_none() {
        // The copy's transcript names the same ancestor, but the original is
        // still on screen and keeps its name.
        log::log_info(
            "hooks",
            "sessionstart.background_copy",
            &format!(
                "session_id={session_id} process_owner={:?} mutated=false",
                evidence.process_owner
            ),
        );
        return (0, String::new());
    }

    // Resolve the selected owner and log vocabulary first; the mutation and
    // bootstrap workflow below is intentionally shared by cache and lineage.
    let selected_owner = if let Some(owner) = moved_owner {
        Some((
            owner,
            "sessionstart.background_bind_failed",
            "sessionstart.moved_to_background",
        ))
    } else if let Some(owner) = evidence.validated_session_owner.as_deref() {
        Some((
            owner,
            "sessionstart.validated_bind_failed",
            "sessionstart.validated_identity_selected",
        ))
    } else if evidence.lineage_scanned {
        match &evidence.lineage {
            common::TranscriptOwnerResolution::Owner(owner) => Some((
                owner.as_str(),
                "sessionstart.lineage_bind_failed",
                "sessionstart.identity_selected",
            )),
            common::TranscriptOwnerResolution::Ambiguous(owners) => {
                log::log_warn(
                    "hooks",
                    "sessionstart.identity_ambiguous",
                    &format!(
                        "session_id={} source={} transcript_path={} process_id={} process_owner={:?} session_owner={:?} transcript_owners={:?} mutated=false",
                        session_id,
                        source,
                        transcript_path,
                        process_id,
                        evidence.process_owner,
                        evidence.session_owner,
                        owners,
                    ),
                );
                return (0, String::new());
            }
            common::TranscriptOwnerResolution::Unknown
                if native_lineage_source && !fresh_process_placeholder =>
            {
                log::log_warn(
                    "hooks",
                    "sessionstart.lineage_unknown",
                    &format!(
                        "session_id={} source={} transcript_path={} process_id={} process_owner={:?} process_session={:?} fresh_process_placeholder={} mutated=false",
                        session_id,
                        source,
                        transcript_path,
                        process_id,
                        evidence.process_owner,
                        evidence.process_session_id,
                        fresh_process_placeholder,
                    ),
                );
                return (0, String::new());
            }
            common::TranscriptOwnerResolution::Unknown => None,
        }
    } else {
        None
    };

    // Never promote another running conversation from a picker selection.
    if source == "resume" && ctx.is_launched && ctx.is_pty_mode {
        let ours = evidence.process_owner.as_deref();
        if ours.is_none()
            || evidence
                .session_owner
                .as_deref()
                .is_some_and(|name| Some(name) != ours)
            || selected_owner.is_some_and(|(name, _, _)| Some(name) != ours)
        {
            log::log_warn(
                "hooks",
                "sessionstart.resume_conflict",
                "different or missing process owner",
            );
            return (0, String::new());
        }
    }

    if let Some((owner, bind_failed_event, selected_event)) = selected_owner {
        if let Err(error) = bind_lineage_owner(
            db,
            owner,
            session_id,
            transcript_path,
            process_id,
            evidence.process_owner.as_deref(),
        ) {
            log::log_error(
                "hooks",
                bind_failed_event,
                &format!(
                    "session_id={} source={} owner={} err={} mutated=false",
                    session_id, source, owner, error
                ),
            );
            return (0, String::new());
        }
        if moved_owner.is_some() {
            remember_background_job(db, ctx, session_id);
        }
        log::log_info(
            "hooks",
            selected_event,
            &format!(
                "session_id={} source={} final_owner={} mutated=true",
                session_id, source, owner
            ),
        );
        crate::relay::worker::try_spawn_worker();
        return bootstrap_for_existing_owner(db, ctx, owner);
    }

    let result_output = match bind_and_bootstrap(
        db,
        ctx,
        session_id,
        transcript_path,
        process_id,
        source == "resume",
    ) {
        Ok(result) => result,
        Err(error) => {
            log::log_error(
                "hooks",
                "bind.fail",
                &format!("hook=sessionstart err={}", error),
            );
            return (0, String::new());
        }
    };

    crate::relay::worker::try_spawn_worker();
    let stdout = result_output
        .map(|value| serde_json::to_string(&value).unwrap_or_default())
        .unwrap_or_default();
    (0, stdout)
}

/// The owner of this process, when Claude moved its conversation to `session_id`.
///
/// `←` and `/background` continue the conversation in a background process under
/// a new session id. That process inherits our environment and reports a fork,
/// as a `/fork` copy does; only a move is recorded in the old transcript.
fn moved_to_background<'a>(
    db: &HcomDb,
    evidence: &'a common::ClaudeIdentityEvidence,
    session_id: &str,
) -> Option<&'a str> {
    let owner = evidence.process_owner.as_deref()?;
    let old_session = evidence.process_session_id.as_deref()?;
    let row = db.get_instance_full(owner).ok()??;
    (row.session_id.as_deref() == Some(old_session)
        && transcript_continues_in(&row.transcript_path, session_id))
    .then_some(owner)
}

/// How to stop the background process that a conversation moved to.
#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct BackgroundJob {
    id: String,
    /// `CLAUDE_CONFIG_DIR`, when the agent runs with one.
    config_dir: Option<String>,
}

pub(super) fn background_job_key(session_id: &str) -> String {
    format!("claude_background:{session_id}")
}

/// Claude names each background session's own directory in `CLAUDE_JOB_DIR`; its
/// last part is the id `claude stop` takes. Only called for a move: an agent
/// launched from inside a background session inherits its launcher's value.
fn remember_background_job(db: &HcomDb, ctx: &HcomContext, session_id: &str) {
    let Some(id) = ctx
        .raw_env
        .get("CLAUDE_JOB_DIR")
        .and_then(|dir| std::path::Path::new(dir).file_name()?.to_str())
    else {
        return;
    };
    let job = BackgroundJob {
        id: id.to_string(),
        config_dir: ctx.raw_env.get("CLAUDE_CONFIG_DIR").cloned(),
    };
    if let Ok(json) = serde_json::to_string(&job)
        && let Err(error) = db.kv_set(&background_job_key(session_id), Some(&json))
    {
        log::log_warn("hooks", "claude.background_job", &error.to_string());
    }
}

pub(crate) fn background_job(db: &HcomDb, session_id: &str) -> Option<BackgroundJob> {
    let json = db.kv_get(&background_job_key(session_id)).ok()??;
    serde_json::from_str(&json).ok()
}

impl BackgroundJob {
    /// Stop the process. It belongs to Claude's supervisor, so ending the agent's
    /// terminal leaves it running. The error says what is left to do.
    pub(crate) fn stop(&self) -> Result<(), String> {
        let program = crate::terminal::which_bin("claude").unwrap_or_else(|| "claude".into());
        let mut command = std::process::Command::new(program);
        command.args(["stop", &self.id]);
        if let Some(dir) = &self.config_dir {
            command.env("CLAUDE_CONFIG_DIR", dir);
        }
        crate::sys::process::run_quietly(command, std::time::Duration::from_secs(15)).map_err(
            |error| {
                format!(
                    "its Claude background session may still be running ({error:#}). Stop it with: claude stop {}",
                    self.id
                )
            },
        )
    }
}

/// Whether the end of a Claude transcript says it continues in `session_id`.
fn transcript_continues_in(transcript_path: &str, session_id: &str) -> bool {
    use std::io::{Read, Seek, SeekFrom};
    const TAIL: u64 = 256 * 1024;
    let read_tail = || -> std::io::Result<Vec<u8>> {
        let mut file = std::fs::File::open(transcript_path)?;
        let len = file.metadata()?.len();
        file.seek(SeekFrom::Start(len.saturating_sub(TAIL)))?;
        let mut tail = Vec::new();
        file.take(TAIL).read_to_end(&mut tail)?;
        Ok(tail)
    };
    let Ok(tail) = read_tail() else {
        return false;
    };
    // The newest record decides: a conversation can move more than once.
    String::from_utf8_lossy(&tail)
        .lines()
        .rev()
        .filter(|line| line.contains("continued-in"))
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find(|record| record["type"] == "continued-in")
        .is_some_and(|record| record["continuedInSessionId"] == session_id)
}

fn bind_lineage_owner(
    db: &HcomDb,
    owner: &str,
    session_id: &str,
    transcript_path: &str,
    process_id: &str,
    process_owner: Option<&str>,
) -> Result<(), String> {
    match db.attach_claude_generation(
        owner,
        session_id,
        transcript_path,
        process_id,
        process_owner,
    ) {
        Ok(true) => {
            log::log_info(
                "hooks",
                "sessionstart.stale_process_binding_deleted",
                &format!("process_id={} selected_owner={}", process_id, owner),
            );
        }
        Ok(false) if process_owner != Some(owner) => {
            log::log_info(
                "hooks",
                "sessionstart.foreign_process_binding_preserved",
                &format!(
                    "process_id={} process_owner={:?} selected_owner={}",
                    process_id, process_owner, owner
                ),
            );
        }
        Ok(false) => {}
        Err(error) => return Err(error.to_string()),
    }

    lifecycle::set_status(db, owner, ST_LISTENING, "start", Default::default());
    Ok(())
}

fn bootstrap_for_existing_owner(db: &HcomDb, ctx: &HcomContext, owner: &str) -> (i32, String) {
    if db.get_instance_full(owner).ok().flatten().is_none() {
        return (0, String::new());
    }
    let bootstrap_text = bootstrap::get_bootstrap(db, ctx, owner, "claude");
    let output = serde_json::json!({
        "hookSpecificOutput": {
            "hookEventName": "SessionStart",
            "additionalContext": bootstrap_text,
        }
    });
    (0, serde_json::to_string(&output).unwrap_or_default())
}

fn should_scan_sessionstart_lineage(
    fresh_hcom_fork_launch: bool,
    source: &str,
    has_session_owner: bool,
    has_validated_session_owner: bool,
    owners_disagree: bool,
) -> bool {
    !fresh_hcom_fork_launch
        && !has_validated_session_owner
        && (matches!(source, "fork" | "startup" | "resume")
            || !has_session_owner
            || owners_disagree)
}

/// Handle compaction recovery (source=compact).
fn handle_compact_recovery(
    db: &HcomDb,
    ctx: &HcomContext,
    session_id: &str,
    process_id: &str,
) -> Option<Value> {
    let instance_name = db
        .get_session_binding(session_id)
        .ok()
        .flatten()
        .or_else(|| instance_binding::resolve_process_binding(db, Some(process_id)))?;

    db.get_instance_full(&instance_name).ok()??;
    let bootstrap = bootstrap::get_bootstrap(db, ctx, &instance_name, "claude");

    Some(serde_json::json!({
        "hookSpecificOutput": {
            "hookEventName": "SessionStart",
            "additionalContext": bootstrap,
        }
    }))
}

// Check and bind under one writer lock. In particular, do not fall back
// to orphan creation after a bind failure or a competing resume.
fn bind_picker(db: &HcomDb, process: &str, session: &str) -> anyhow::Result<String> {
    db.with_immediate_transaction(|tx| {
        let (sid, owner) = db
            .get_process_binding_full(process)?
            .ok_or_else(|| anyhow::anyhow!("missing picker process"))?;
        anyhow::ensure!(sid.as_deref().is_none_or(|id| id == session));
        let Some(placeholder) = db.get_instance_full(&owner)? else {
            anyhow::bail!("missing picker owner");
        };
        anyhow::ensure!(
            db.get_session_binding(session)?
                .is_none_or(|name| name == owner)
        );
        let foreign: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM instances WHERE session_id=?1 AND name<>?2)",
            rusqlite::params![session, owner],
            |row| row.get(0),
        )?;
        anyhow::ensure!(!foreign, "conversation already open");
        let stopped = db.find_stopped_event_by_session_id(session)?;
        if let Some((name, _)) = &stopped {
            anyhow::ensure!(
                name == &owner || db.get_instance_full(name)?.is_none(),
                "former address in use"
            );
        }
        let bound = instance_binding::bind_session_to_process(db, session, Some(process))
            .ok_or_else(|| anyhow::anyhow!("picker binding failed"))?;
        // Recreating the row starts at the launch cursor, which can be far
        // behind. Start where the placeholder does: at the switch. For a return
        // in this PTY, go back to the old cursor instead, so a request that was
        // queued before the switch is still delivered.
        if let Some((name, event)) = stopped
            && name == bound
            && name != owner
        {
            tx.execute(
                "UPDATE instances SET last_event_id = COALESCE(
                    (SELECT json_extract(data, '$.snapshot.last_event_id') FROM events
                      WHERE id=?1 AND instance=?2
                        AND json_extract(data, '$.reason') IN ('exit:clear', 'exit:resume')
                        AND json_extract(data, '$.snapshot.pid')=instances.pid
                        AND json_extract(data, '$.snapshot.tool')='claude'
                        AND json_type(data, '$.snapshot.last_event_id')='integer'
                        AND json_extract(data, '$.snapshot.last_event_id') BETWEEN 0 AND ?1),
                    ?4)
                 WHERE name=?2 AND session_id=?3",
                rusqlite::params![event, bound, session, placeholder.last_event_id],
            )?;
        }
        Ok(bound)
    })
}

/// Bind session to process and inject bootstrap for hcom-launched instances.
fn bind_and_bootstrap(
    db: &HcomDb,
    ctx: &HcomContext,
    session_id: &str,
    transcript_path: &str,
    process_id: &str,
    resume: bool,
) -> Result<Option<Value>, String> {
    let mut instance_name = if resume && ctx.is_launched && ctx.is_pty_mode {
        Some(bind_picker(db, process_id, session_id).map_err(|err| err.to_string())?)
    } else {
        instance_binding::bind_session_to_process(db, session_id, Some(process_id))
    };

    // Orphaned PTY: process_id exists but no binding (e.g., after /clear)
    if instance_name.is_none() {
        instance_name = instance_binding::create_orphaned_pty_identity(
            db,
            session_id,
            Some(process_id),
            "claude",
        );
        log::log_info(
            "hooks",
            "sessionstart.orphan_created",
            &format!("instance={:?} process_id={}", instance_name, process_id),
        );
    }

    let instance_name = instance_name.ok_or("no instance after bind")?;
    let instance = db
        .get_instance_full(&instance_name)
        .map_err(|e| e.to_string())?
        .ok_or("instance not found after bind")?;

    db.attach_claude_generation(
        &instance_name,
        session_id,
        transcript_path,
        process_id,
        Some(&instance_name),
    )
    .map_err(|error| error.to_string())?;

    // Capture launch context
    instance_binding::capture_and_store_launch_context(db, &instance_name);

    lifecycle::set_status(
        db,
        &instance_name,
        ST_LISTENING,
        "start",
        Default::default(),
    );

    crate::runtime_env::set_terminal_title(&instance_name);

    let is_resume = instance.name_announced != 0;
    let bootstrap_text = bootstrap::get_bootstrap(db, ctx, &instance_name, "claude");

    let result = serde_json::json!({
        "hookSpecificOutput": {
            "hookEventName": "SessionStart",
            "additionalContext": bootstrap_text,
        }
    });

    if !is_resume {
        let mut updates = serde_json::Map::new();
        updates.insert("name_announced".into(), serde_json::json!(true));
        instances::update_instance_position(db, &instance_name, &updates);
        paths::increment_flag_counter("instance_count");
    }

    Ok(Some(result))
}

/// PostToolUse Task: deliver freeze-period messages for `instance_name` — the
/// acting instance's own row.
///
/// Returns Option<String> — JSON stdout if messages were delivered.
/// Dispatcher writes this to stdout before returning exit code.
fn end_task(db: &HcomDb, instance_name: &str, raw: &Value) -> Option<String> {
    // Since Claude Code 2.1.198, Agent/Task calls background by default: this
    // PostToolUse fires immediately with tool_response.status="async_launched"
    // when the call is merely dispatched to the background, not when the
    // subagent actually finishes. Treating that as completion would emit a
    // false "Subagents have finished and are no longer active" summary and
    // advance last_event_id before the subagent's freeze window is over, so
    // skip delivery rather than assume anything about how/when completion is
    // reported — root-scoped messages still flow through the root's own
    // interleaved PostToolUse hooks regardless (see route_claude_hook).
    let is_async_launch = raw
        .get("tool_response")
        .and_then(|v| v.get("status"))
        .and_then(|v| v.as_str())
        == Some("async_launched");
    if is_async_launch {
        return None;
    }

    let instance_data = match db.get_instance_full(instance_name) {
        Ok(Some(data)) => data,
        _ => return None,
    };

    let freeze_event_id = instance_data.last_event_id;
    let (last_event_id, stdout) = deliver_freeze_messages(db, instance_name, freeze_event_id);

    let mut updates = serde_json::Map::new();
    updates.insert("last_event_id".into(), serde_json::json!(last_event_id));
    instances::update_instance_position(db, instance_name, &updates);

    stdout
}

/// Deliver messages from Task freeze period.
///
/// Returns (last_event_id, Option<stdout_json>). Caller writes stdout.
fn deliver_freeze_messages(
    db: &HcomDb,
    instance_name: &str,
    freeze_event_id: i64,
) -> (i64, Option<String>) {
    let events = match db.get_events_since(freeze_event_id, Some("message"), None) {
        Ok(events) => events,
        Err(_) => return (freeze_event_id, None),
    };

    if events.is_empty() {
        return (freeze_event_id, None);
    }

    let last_id = events
        .iter()
        .filter_map(|e| e.get("id").and_then(|v| v.as_i64()))
        .max()
        .unwrap_or(freeze_event_id);

    // Get subagents for message filtering
    let subagent_rows: Vec<(String, Option<String>)> = db
        .conn()
        .prepare("SELECT name, agent_id FROM instances WHERE parent_name = ?")
        .and_then(|mut stmt| {
            stmt.query_map(rusqlite::params![instance_name], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
            })
            .map(|rows| rows.filter_map(|r| r.ok()).collect())
        })
        .unwrap_or_default();

    let subagent_names: Vec<&str> = subagent_rows.iter().map(|(n, _)| n.as_str()).collect();

    // Filter messages
    let mut subagent_msgs: Vec<Value> = Vec::new();
    let mut parent_msgs: Vec<Value> = Vec::new();

    for event in &events {
        let event_data = match event.get("data") {
            Some(d) => d,
            None => continue,
        };
        let sender_name = event_data
            .get("from")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let timestamp = event
            .get("timestamp")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let text = event_data
            .get("text")
            .and_then(|v| v.as_str())
            .unwrap_or("");

        let msg = serde_json::json!({
            "timestamp": timestamp,
            "from": sender_name,
            "message": text,
        });

        if subagent_names.contains(&sender_name) {
            subagent_msgs.push(msg);
        } else if !subagent_names.is_empty()
            && subagent_names.iter().any(|name| {
                match messages::should_deliver_message(event_data, name, sender_name) {
                    Ok(v) => v,
                    Err(e) => {
                        log::log_warn(
                            "hooks",
                            "claude.should_deliver_message",
                            &format!("target={} sender={} err={}", name, sender_name, e),
                        );
                        false
                    }
                }
            })
        {
            if !subagent_msgs.contains(&msg) {
                subagent_msgs.push(msg);
            }
        } else {
            match messages::should_deliver_message(event_data, instance_name, sender_name) {
                Ok(true) => parent_msgs.push(msg),
                Ok(false) => {}
                Err(e) => {
                    log::log_warn(
                        "hooks",
                        "claude.should_deliver_message",
                        &format!("target={} sender={} err={}", instance_name, sender_name, e),
                    );
                }
            }
        }
    }

    let mut all_relevant: Vec<Value> = Vec::new();
    all_relevant.extend(subagent_msgs);
    all_relevant.extend(parent_msgs);
    all_relevant.sort_by(|a, b| {
        let ta = a.get("timestamp").and_then(|v| v.as_str()).unwrap_or("");
        let tb = b.get("timestamp").and_then(|v| v.as_str()).unwrap_or("");
        ta.cmp(tb)
    });

    if all_relevant.is_empty() {
        return (last_id, None);
    }

    let formatted: Vec<String> = all_relevant
        .iter()
        .map(|m| {
            format!(
                "{}: {}",
                m.get("from").and_then(|v| v.as_str()).unwrap_or("?"),
                m.get("message").and_then(|v| v.as_str()).unwrap_or("")
            )
        })
        .collect();

    let subagent_list = if subagent_rows.is_empty() {
        "none".to_string()
    } else {
        subagent_rows
            .iter()
            .map(|(name, agent_id)| {
                if let Some(aid) = agent_id {
                    format!("{} (agent_id: {})", name, aid)
                } else {
                    name.clone()
                }
            })
            .collect::<Vec<_>>()
            .join(", ")
    };

    let summary = format!(
        "[Task tool completed - Message history during Task tool]\n\
         Subagents: {}\n\
         The following {} message(s) occurred:\n\n\
         {}\n\n\
         [End of message history. Subagents have finished and are no longer active.]",
        subagent_list,
        all_relevant.len(),
        formatted.join("\n"),
    );

    let output = serde_json::json!({
        "systemMessage": "[Task subagent messages shown to instance]",
        "hookSpecificOutput": {
            "hookEventName": "PostToolUse",
            "additionalContext": summary,
        },
    });

    (
        last_id,
        Some(serde_json::to_string(&output).unwrap_or_default()),
    )
}

/// Resolve the tool use id shared by PreToolUse and its terminal hook.
fn tool_use_id(payload: &HookPayload) -> Option<&str> {
    payload
        .raw
        .get("tool_use_id")
        .and_then(|value| value.as_str())
        .filter(|value| !value.is_empty())
}

/// PreToolUse: status tracking plus a verified actor capability for shell tools.
fn handle_pretooluse(
    db: &HcomDb,
    payload: &HookPayload,
    instance_name: &str,
    session_id: &str,
    agent_id: Option<&str>,
) -> (i32, String) {
    let tool_name = payload.tool_name.as_str();
    let tool_input = &payload.tool_input;

    // Skip status update for Claude's internal memory operations.
    if tool_name == "Edit" || tool_name == "Write" {
        let detail = family::extract_tool_detail("claude", tool_name, tool_input);
        if detail.contains("session-memory/") {
            return (0, String::new());
        }
    }

    common::update_tool_status(db, instance_name, "claude", tool_name, tool_input);

    if !is_shell_tool(tool_name) {
        return (0, String::new());
    }

    // Root shell commands already resolve through the Claude session/process
    // binding. Only an in-process subagent needs a capability to distinguish
    // it from the root that owns the shared session.
    let Some(agent_id) = agent_id else {
        return (0, String::new());
    };

    // Only hcom invocations need actor identity. Every other shell command is
    // left byte-for-byte untouched; its hook event is already attributed by
    // Claude's agent_id.
    let (Some(tool_use_id), Some(command)) = (
        tool_use_id(payload),
        tool_input.get("command").and_then(|value| value.as_str()),
    ) else {
        return (0, String::new());
    };
    if !visibly_invokes_hcom(command) {
        return (0, String::new());
    }

    // Thread a verified actor capability into this visible hcom command so the
    // CLI resolves the exact child. If issuance fails, run uninstrumented and
    // let the CLI's normal explicit-name rules produce the actionable error.

    let token = match db.issue_claude_actor_capability(
        session_id,
        tool_use_id,
        Some(agent_id),
        instance_name,
    ) {
        Ok(token) => token,
        Err(error) => {
            log::log_error(
                "hooks",
                "claude.actor.issue_failed",
                &format!(
                    "session_id={} tool_use_id={} actor={} err={}",
                    session_id, tool_use_id, instance_name, error
                ),
            );
            return (0, String::new());
        }
    };

    let mut updated_input = tool_input.clone();
    let Some(object) = updated_input.as_object_mut() else {
        return (0, String::new());
    };
    let command = if tool_name == "PowerShell" {
        format!(
            "$env:{} = {}; $env:{} = {}\n{}",
            crate::claude_actor::ENV_VAR,
            powershell_single_quote(&token),
            crate::claude_actor::SESSION_ENV_VAR,
            powershell_single_quote(session_id),
            command
        )
    } else {
        let token = crate::tools::args_common::shell_quote(&token);
        let actor_session = crate::tools::args_common::shell_quote(session_id);
        format!(
            "export {}={} {}={}\n{}",
            crate::claude_actor::ENV_VAR,
            token,
            crate::claude_actor::SESSION_ENV_VAR,
            actor_session,
            command
        )
    };
    object.insert("command".into(), Value::String(command));

    let output = serde_json::json!({
        "hookSpecificOutput": {
            "hookEventName": "PreToolUse",
            "updatedInput": updated_input,
        }
    });
    (0, serde_json::to_string(&output).unwrap_or_default())
}

fn revoke_shell_actor_for_hook(
    db: &HcomDb,
    session_id: &str,
    payload: &HookPayload,
    agent_id: Option<&str>,
) {
    if !is_shell_tool(&payload.tool_name) {
        return;
    }
    let Some(tool_use_id) = tool_use_id(payload) else {
        return;
    };
    if let Err(error) = db.revoke_claude_actor_capability(session_id, tool_use_id, agent_id) {
        log::log_warn(
            "hooks",
            "claude.actor.revoke_failed",
            &format!(
                "session_id={} tool_use_id={} err={}",
                session_id, tool_use_id, error
            ),
        );
    }
}

fn handle_tool_failure(
    db: &HcomDb,
    payload: &HookPayload,
    instance_name: &str,
    session_id: &str,
    agent_id: Option<&str>,
) -> (i32, String) {
    revoke_shell_actor_for_hook(db, session_id, payload, agent_id);
    let error = payload
        .raw
        .get("error")
        .and_then(|value| value.as_str())
        .unwrap_or("tool failed");
    lifecycle::set_status(
        db,
        instance_name,
        ST_ACTIVE,
        &format!("tool_failed:{}", payload.tool_name),
        lifecycle::StatusUpdate {
            detail: error,
            tool_name: &payload.tool_name,
            tool_use_id: tool_use_id(payload).unwrap_or(""),
            ..Default::default()
        },
    );
    (0, String::new())
}

fn handle_permission_denied(
    db: &HcomDb,
    payload: &HookPayload,
    instance_name: &str,
    session_id: &str,
    agent_id: Option<&str>,
) -> (i32, String) {
    revoke_shell_actor_for_hook(db, session_id, payload, agent_id);
    let reason = payload
        .raw
        .get("reason")
        .and_then(|value| value.as_str())
        .unwrap_or("permission denied");
    lifecycle::set_status(
        db,
        instance_name,
        ST_BLOCKED,
        &format!("denied:{}", payload.tool_name),
        lifecycle::StatusUpdate {
            detail: reason,
            tool_name: &payload.tool_name,
            tool_use_id: tool_use_id(payload).unwrap_or(""),
            ..Default::default()
        },
    );
    (0, String::new())
}

fn handle_stop_failure(db: &HcomDb, payload: &HookPayload, instance_name: &str) -> (i32, String) {
    let error = payload
        .raw
        .get("error")
        .and_then(|value| value.as_str())
        .unwrap_or("unknown");
    let detail = payload
        .raw
        .get("error_details")
        .and_then(|value| value.as_str())
        .unwrap_or(error);
    lifecycle::set_status(
        db,
        instance_name,
        ST_INACTIVE,
        &format!("failure:{}", error),
        lifecycle::StatusUpdate {
            detail,
            ..Default::default()
        },
    );
    (0, String::new())
}

/// Parent PostToolUse: bootstrap, messages.
fn handle_posttooluse(
    db: &HcomDb,
    ctx: &HcomContext,
    payload: &HookPayload,
    instance_name: &str,
    instance_data: &InstanceRow,
    updates: &serde_json::Map<String, Value>,
) -> (i32, String, Option<DeliveryAck>) {
    let tool_name = payload.tool_name.as_str();
    let mut outputs: Vec<Value> = Vec::new();
    let mut delivery_ack = None;

    // Clear blocked status if tool completed
    if instance_data.status == ST_BLOCKED {
        lifecycle::set_status(
            db,
            instance_name,
            ST_ACTIVE,
            &format!("approved:{}", tool_name),
            lifecycle::StatusUpdate {
                tool_name,
                tool_use_id: tool_use_id(payload).unwrap_or(""),
                ..Default::default()
            },
        );
    }

    // Shell-specific: persist updates and check bootstrap
    if is_shell_tool(tool_name) {
        if !updates.is_empty() {
            instances::update_instance_position(db, instance_name, updates);
        }
        if let Some(output) = inject_bootstrap_if_needed(db, ctx, instance_name, instance_data) {
            outputs.push(output);
        }
    }

    // Message delivery for ALL tools (parent only)
    if let Some((output, ack)) = get_posttooluse_messages(db, instance_name) {
        outputs.push(output);
        delivery_ack = Some(ack);
    }

    if !outputs.is_empty() {
        let combined = combine_posttooluse_outputs(&outputs);
        return (
            0,
            serde_json::to_string(&combined).unwrap_or_default(),
            delivery_ack,
        );
    }

    (0, String::new(), None)
}

/// Defensive fallback bootstrap injection at PostToolUse.
fn inject_bootstrap_if_needed(
    db: &HcomDb,
    ctx: &HcomContext,
    instance_name: &str,
    instance_data: &InstanceRow,
) -> Option<Value> {
    let bootstrap = common::inject_bootstrap_once(db, ctx, instance_name, instance_data, "claude")?;

    paths::increment_flag_counter("instance_count");

    Some(serde_json::json!({
        "systemMessage": "[HCOM info shown to instance]",
        "hookSpecificOutput": {
            "hookEventName": "PostToolUse",
            "additionalContext": bootstrap,
        },
    }))
}

/// Check for unread messages to deliver at PostToolUse.
fn get_posttooluse_messages(db: &HcomDb, instance_name: &str) -> Option<(Value, DeliveryAck)> {
    let prepared = common::prepare_pending_messages(db, instance_name)?;
    let model_context =
        common::format_messages_json_for_instance(db, &prepared.messages, instance_name);

    // Claude needs user-facing display in addition to model context
    let user_display =
        common::format_hook_messages_for_instance(db, &prepared.messages, instance_name);

    Some((
        serde_json::json!({
            "systemMessage": user_display,
            "hookSpecificOutput": {
                "hookEventName": "PostToolUse",
                "additionalContext": model_context,
            },
        }),
        prepared.ack,
    ))
}

/// Combine multiple PostToolUse outputs with \n\n---\n\n separator.
fn combine_posttooluse_outputs(outputs: &[Value]) -> Value {
    if outputs.len() == 1 {
        return outputs[0].clone();
    }

    let system_msgs: Vec<&str> = outputs
        .iter()
        .filter_map(|o| o.get("systemMessage").and_then(|v| v.as_str()))
        .collect();
    let combined_system = if system_msgs.is_empty() {
        None
    } else {
        Some(system_msgs.join(" + "))
    };

    let contexts: Vec<&str> = outputs
        .iter()
        .filter_map(|o| {
            o.get("hookSpecificOutput")
                .and_then(|h| h.get("additionalContext"))
                .and_then(|v| v.as_str())
        })
        .collect();
    let combined_context = contexts.join("\n\n---\n\n");

    let mut result = serde_json::json!({
        "hookSpecificOutput": {
            "hookEventName": "PostToolUse",
            "additionalContext": combined_context,
        }
    });

    if let Some(sys) = combined_system {
        result
            .as_object_mut()
            .unwrap()
            .insert("systemMessage".into(), Value::String(sys));
    }

    result
}

/// Poll hook: message delivery when Claude goes idle.
fn handle_poll(
    db: &HcomDb,
    ctx: &HcomContext,
    instance_name: &str,
    instance_data: &InstanceRow,
) -> (i32, String, Option<DeliveryAck>) {
    log::log_info(
        "hooks",
        "stop.enter",
        &format!(
            "instance={} is_headless={} pty_mode={}",
            instance_name, ctx.is_background, ctx.is_pty_mode
        ),
    );

    // PTY mode: exit immediately, PTY wrapper handles injection
    if ctx.is_pty_mode {
        lifecycle::set_status(db, instance_name, ST_LISTENING, "", Default::default());
        common::notify_hook_instance_with_db(db, instance_name);
        return (0, String::new(), None);
    }

    // Non-PTY: poll for messages
    let wait_timeout = instance_data.wait_timeout;
    let timeout = wait_timeout.unwrap_or_else(HcomConfig::effective_timeout);

    // Persist effective timeout
    let mut updates = serde_json::Map::new();
    updates.insert("wait_timeout".into(), serde_json::json!(timeout));
    instances::update_instance_position(db, instance_name, &updates);

    let result = common::poll_messages(db, instance_name, timeout as u64, ctx.is_background);

    if result.timed_out {
        lifecycle::set_status(
            db,
            instance_name,
            ST_INACTIVE,
            "exit:timeout",
            Default::default(),
        );
    }

    let stdout = result
        .output
        .map(|v| serde_json::to_string(&v).unwrap_or_default())
        .unwrap_or_default();
    // Always exit 0: Claude ignores stdout JSON on exit 2 for Stop, so a
    // delivered message must go out as exit 0 + decision:block, with the ack
    // committed by write_hook_output only after that stdout is flushed.
    (0, stdout, result.ack)
}

/// Parent UserPromptSubmit: fallback bootstrap, PTY mode message delivery.
fn handle_userpromptsubmit(
    db: &HcomDb,
    ctx: &HcomContext,
    payload: &HookPayload,
    instance_name: &str,
    updates: &serde_json::Map<String, Value>,
    instance_data: &InstanceRow,
) -> (i32, String, Option<DeliveryAck>) {
    let name_announced = instance_data.name_announced != 0;
    let mut contexts = Vec::new();
    let mut system_message = None;
    let mut delivery_ack = None;

    // Persist updates
    if !updates.is_empty() {
        instances::update_instance_position(db, instance_name, updates);
    }

    // Bootstrap fallback (rarely fires). Do not return early: a resumed PTY can
    // have both an unannounced bootstrap and pending messages on its first wake.
    if !name_announced
        && ctx.is_launched
        && let Some(bootstrap_text) =
            common::inject_bootstrap_once(db, ctx, instance_name, instance_data, "claude")
    {
        contexts.push(bootstrap_text);
        paths::increment_flag_counter("instance_count");
    }

    // PTY mode: deliver messages
    if ctx.is_pty_mode
        && let Some(prepared) = common::prepare_pending_messages(db, instance_name)
    {
        let user_display =
            common::format_hook_messages_for_instance(db, &prepared.messages, instance_name);
        let model_context =
            common::format_messages_json_for_instance(db, &prepared.messages, instance_name);

        system_message = Some(user_display);
        contexts.push(model_context);
        delivery_ack = Some(prepared.ack);
    }

    if !contexts.is_empty() {
        let mut output = serde_json::json!({
            "hookSpecificOutput": {
                "hookEventName": "UserPromptSubmit",
                "additionalContext": contexts.join("\n\n---\n\n"),
            },
        });
        if let Some(message) = system_message {
            output
                .as_object_mut()
                .unwrap()
                .insert("systemMessage".into(), Value::String(message));
        }
        if delivery_ack.is_none() {
            lifecycle::set_status(db, instance_name, ST_ACTIVE, "prompt", Default::default());
        }
        return (
            0,
            serde_json::to_string(&output).unwrap_or_default(),
            delivery_ack,
        );
    }

    // Another hook already delivered the batch this wake was sent for. A
    // blocked prompt runs no turn and no Stop follows, so leave the status:
    // listening after Stop, the turn's own status for a prompt queued mid-turn.
    if is_bare_hcom_wake(payload) {
        return block_bare_hcom_wake(
            "This hcom wake arrived after another hook handled the queued delivery. Nothing is pending; no action is needed.",
        );
    }
    lifecycle::set_status(db, instance_name, ST_ACTIVE, "prompt", Default::default());
    (0, String::new(), None)
}

/// Parent PermissionRequest: mark instance blocked immediately on approval UI.
fn handle_permission_request(
    db: &HcomDb,
    payload: &HookPayload,
    instance_name: &str,
    updates: &serde_json::Map<String, Value>,
) -> (i32, String) {
    if !updates.is_empty() {
        instances::update_instance_position(db, instance_name, updates);
    }

    let detail = family::extract_tool_detail("claude", &payload.tool_name, &payload.tool_input);
    lifecycle::set_status(
        db,
        instance_name,
        ST_BLOCKED,
        "approval",
        lifecycle::StatusUpdate {
            detail: &detail,
            tool_name: &payload.tool_name,
            tool_use_id: tool_use_id(payload).unwrap_or(""),
            ..Default::default()
        },
    );
    (0, String::new())
}

/// Parent Notification: map Claude notification types to hcom lifecycle state.
fn handle_notify(
    db: &HcomDb,
    payload: &HookPayload,
    instance_name: &str,
    updates: &serde_json::Map<String, Value>,
) -> (i32, String) {
    if !updates.is_empty() {
        instances::update_instance_position(db, instance_name, updates);
    }

    let message = payload
        .raw
        .get("message")
        .and_then(|v| v.as_str())
        .unwrap_or("");

    match payload.notification_type.as_deref() {
        Some("idle_prompt") => {
            lifecycle::set_status(db, instance_name, ST_LISTENING, "", Default::default());
            common::notify_hook_instance_with_db(db, instance_name);
            return (0, String::new());
        }
        Some("permission_prompt") => {
            // PermissionRequest owns blocked state and carries tool detail.
            return (0, String::new());
        }
        Some("elicitation_dialog") => {
            lifecycle::set_status(
                db,
                instance_name,
                ST_BLOCKED,
                "approval",
                Default::default(),
            );
            return (0, String::new());
        }
        Some("auth_success") => return (0, String::new()),
        Some(other) => {
            log::log_warn(
                "hooks",
                "claude.notify.unknown_type",
                &format!("instance={} notification_type={}", instance_name, other),
            );
        }
        None => {}
    }

    // Back-compat fallback for older Claude payloads that only include free-form text.
    if message == "Claude is waiting for your input" {
        lifecycle::set_status(db, instance_name, ST_LISTENING, "", Default::default());
        common::notify_hook_instance_with_db(db, instance_name);
        return (0, String::new());
    }
    if message.starts_with("Claude needs your permission") {
        lifecycle::set_status(
            db,
            instance_name,
            ST_BLOCKED,
            "approval",
            Default::default(),
        );
        return (0, String::new());
    }
    (0, String::new())
}

/// Parent SessionEnd: finalize session and stop instance.
fn handle_sessionend(
    db: &HcomDb,
    instance_name: &str,
    session_id: &str,
    raw: &Value,
    updates: &serde_json::Map<String, Value>,
) -> (i32, String) {
    let reason = raw
        .get("reason")
        .and_then(|v| v.as_str())
        .unwrap_or("unknown");

    let is_primary = db
        .get_instance_full(instance_name)
        .ok()
        .flatten()
        .and_then(|instance| instance.session_id)
        .as_deref()
        == Some(session_id);
    if !is_primary {
        log::log_warn(
            "hooks",
            "sessionend.historical_ignored",
            &format!(
                "instance={} incoming_session_id={} reason={} primary_mutation=false",
                instance_name, session_id, reason
            ),
        );
        cleanup_sessionend_scoped_state(db, session_id);
        return (0, String::new());
    }

    // Claude fires SessionEnd even when it dies at startup (e.g. a rejected
    // `--resume`). For an hcom PTY launch that never became ready, leave the
    // row to the PTY exit path: it records launch_failed with Claude's own
    // output, then stops the row. Stopping it here first would hand launch
    // waiters a bare `exit:other` instead. `/clear` comes from a running Claude
    // and always ends the identity: only the launched name has a ready event,
    // so without this check later clears would keep their name.
    if !matches!(reason, "clear" | "resume")
        && std::env::var("HCOM_PTY_MODE").as_deref() == Ok("1")
        && std::env::var("HCOM_LAUNCHED").as_deref() == Ok("1")
        && let Ok(batch_id) = std::env::var("HCOM_LAUNCH_BATCH_ID")
        && !common::launch_reached_ready(db, instance_name, &batch_id)
    {
        log::log_info(
            "hooks",
            "sessionend.deferred_to_pty",
            &format!("instance={instance_name} reason={reason} launch not ready"),
        );
        instances::update_instance_position(db, instance_name, updates);
        cleanup_sessionend_scoped_state(db, session_id);
        return (0, String::new());
    }

    // `/clear`, `/resume` and `/branch` end one conversation while Claude keeps
    // running. Hand its process, terminal and settings to a placeholder that the
    // next SessionStart binds.
    let handoff = (matches!(reason, "clear" | "resume")
        && std::env::var("HCOM_PTY_MODE").as_deref() == Ok("1")
        && std::env::var("HCOM_LAUNCHED").as_deref() == Ok("1"))
    .then(|| {
        let process = std::env::var("HCOM_PROCESS_ID").ok()?;
        let (sid, owner) = db.get_process_binding_full(&process).ok()??;
        let old = db.get_instance_full(instance_name).ok()??;
        let pid = u32::try_from(old.pid?).ok()?;
        let identity = old.pid_identity()?;
        (sid.as_deref() == Some(session_id)
            && owner == instance_name
            && old.status_context != "exit:killed"
            && crate::db::observe_pid_identity(pid).ok()?? == identity)
            .then_some((process, old, pid, identity))
    })
    .flatten();
    let outcome = common::finalize_session(
        db,
        instance_name,
        reason,
        if updates.is_empty() {
            None
        } else {
            Some(updates)
        },
    );

    if let Some((process, old, pid, identity)) = handoff
        && outcome == common::StopOutcome::Stopped
    {
        let result = crate::instance_names::with_name_generation_lock(db, || {
            db.with_immediate_transaction(|tx| {
                anyhow::ensure!(db.get_process_binding_full(&process)?.is_none());
                // Fresh conversations start here. Returning identities are
                // recreated separately and recover their own consumed cursor.
                let boundary = db.get_last_event_id();
                // Initialize a new row directly. A pre-reserved row would skip
                // the timeout and hint fields in the initializer.
                let name = crate::instance_names::allocate_unreserved_name(db)?;
                anyhow::ensure!(instance_binding::initialize_instance_in_position_file(
                    db,
                    &name,
                    None,
                    None,
                    None,
                    None,
                    None,
                    Some("claude"),
                    old.background != 0,
                    old.tag.as_deref(),
                    old.wait_timeout,
                    old.subagent_timeout,
                    old.hints.as_deref(),
                    Some(&old.directory),
                ));
                anyhow::ensure!(
                    tx.execute(
                        "UPDATE instances SET last_event_id=?1, launch_args=?2,
                            background_log_file=?3 WHERE name=?4",
                        rusqlite::params![boundary, old.launch_args, old.background_log_file, name]
                    )? == 1
                );
                if let Some(context) = &old.launch_context {
                    db.store_launch_context(&name, context)?;
                }
                db.update_instance_pid_with_identity(&name, pid, Some(&identity))?;
                db.set_process_binding(&process, "", &name)?;
                Ok(name)
            })
        });
        log::log_info("hooks", "sessionend.handoff", &format!("{result:?}"));
    }
    cleanup_sessionend_scoped_state(db, session_id);

    (0, String::new())
}

fn cleanup_sessionend_scoped_state(db: &HcomDb, session_id: &str) {
    let _ = db.kv_delete_prefix(&super::claude_mod::session_prefix(session_id));
    // The lineage validation cache is per session generation and nothing else
    // ever deletes it, so an ended generation would leak a kv row forever. A
    // generation that comes back is re-validated by its next SessionStart.
    if let Err(error) = db.clear_claude_session_validation(session_id) {
        log::log_warn(
            "hooks",
            "sessionend.validation_cache_cleanup_failed",
            &format!("session_id={} err={}", session_id, error),
        );
    }

    if let Err(error) = db.revoke_claude_actor_capabilities_for_session(session_id) {
        log::log_warn(
            "hooks",
            "sessionend.actor_cleanup_failed",
            &format!("session_id={} err={}", session_id, error),
        );
    }

    // Root session is over: no further SubagentStop invocations can fire for
    // it (see `subagent_stop_inflight_key`). Inflight stop records are
    // transient and self-recover when their owning process dies, but
    // sweeping them here avoids retaining unreachable session data.
    let prefix = subagent_stop_inflight_prefix(session_id);
    if let Err(e) = db.kv_delete_prefix(&prefix) {
        log::log_warn(
            "hooks",
            "sessionend.kv_cleanup_failed",
            &format!(
                "kind=subagent_stop_inflight session_id={} err={}",
                session_id, e
            ),
        );
    }
}

/// Refresh a child row's last-seen lease without changing its identity or
/// lifecycle ownership. Every hook emitted inside a child calls this.
fn refresh_subagent_last_seen(db: &HcomDb, instance_name: &str) {
    let _ = db.conn().execute(
        "UPDATE instances SET last_seen = ?
         WHERE name = ? AND parent_name IS NOT NULL",
        rusqlite::params![crate::shared::time::now_epoch_i64(), instance_name],
    );
}

/// Mark quiet child rows stale for display only. Staleness never authorizes
/// routing and never blocks start, stop, send, or listen.
fn mark_stale_subagents(db: &HcomDb, session_id: &str) {
    let timeout = db
        .get_session_binding(session_id)
        .ok()
        .flatten()
        .and_then(|name| db.get_instance_full(&name).ok().flatten())
        .and_then(|row| row.subagent_timeout)
        .unwrap_or_else(|| HcomConfig::load(None).subagent_timeout);
    let cutoff = crate::shared::time::now_epoch_i64().saturating_sub(timeout.saturating_mul(2));

    let _ = db.conn().execute(
        "UPDATE instances
         SET status = ?, status_context = 'subagent:stale',
             status_detail = 'No recent child hook; lifecycle uncertain'
         WHERE parent_session_id = ?
           AND last_seen > 0 AND last_seen < ?
           AND status_context != 'subagent:stale'",
        rusqlite::params![ST_INACTIVE, session_id, cutoff],
    );
}

/// Background task types that never host a subagent. Any other type, including
/// ones Claude Code adds later, may still be running children.
const AGENT_FREE_TASK_TYPES: &[&str] = &["shell", "monitor", "MCP task"];

/// True when a root Stop proves no child of this session can still be running.
///
/// A foreground child holds the root's tool call open, so the root cannot
/// reach Stop while one runs; background children and workflow agents are
/// listed in `background_tasks`. A missing array means Claude could not read
/// its task registry, which proves nothing.
fn no_children_can_run(stop_raw: &Value) -> bool {
    let Some(tasks) = stop_raw.get("background_tasks").and_then(Value::as_array) else {
        return false;
    };
    tasks.iter().all(|task| {
        task.get("type")
            .and_then(Value::as_str)
            .is_some_and(|t| AGENT_FREE_TASK_TYPES.contains(&t))
    })
}

/// Root Stop: delete child rows whose SubagentStop never came. When a workflow
/// run is stopped, Claude can skip SubagentStop for its agents (or send it after
/// the run is gone, which then finds no row), so without this their rows live
/// until the root session ends.
fn reap_finished_subagents(db: &HcomDb, session_id: &str, stop_raw: &Value) {
    if !no_children_can_run(stop_raw) {
        return;
    }
    let names: Vec<String> = match db
        .conn()
        .prepare("SELECT name FROM instances WHERE parent_session_id = ?")
        .and_then(|mut stmt| {
            stmt.query_map(rusqlite::params![session_id], |row| row.get(0))?
                .collect()
        }) {
        Ok(names) => names,
        Err(e) => {
            log::log_warn(
                "hooks",
                "subagent.reap_query_failed",
                &format!("session_id={session_id} err={e}"),
            );
            return;
        }
    };
    if names.is_empty() {
        return;
    }
    for name in &names {
        if let common::StopOutcome::RetryableError(error) =
            common::stop_instance(db, name, "subagent", "orphaned")
        {
            log::log_warn(
                "hooks",
                "subagent.reap_failed",
                &format!("name={name} err={error}"),
            );
        }
    }
    log::log_info(
        "hooks",
        "subagent.reaped",
        &format!("session_id={session_id} count={}", names.len()),
    );
}

/// SubagentStart: surface agent_id and root parent to subagent.
fn build_subagent_start_output(raw: &Value, root_name: &str) -> Option<Value> {
    let agent_id = raw.get("agent_id").and_then(|v| v.as_str())?;
    if agent_id.is_empty() {
        return None;
    }

    let hcom_cmd = crate::runtime_env::build_hcom_command();
    let additional_context = format!(
        "Your agent ID: {agent_id}\n\
         Your hcom parent: {root_name}\n\
         To use hcom, first run: {hcom_cmd} start --name {agent_id}"
    );

    Some(serde_json::json!({
        "hookSpecificOutput": {
            "hookEventName": "SubagentStart",
            "additionalContext": additional_context,
        }
    }))
}

/// Allocate (or adopt) an `instances` row for this subagent at SubagentStart,
/// so it's visible in the TUI and addressable by `hcom send` without any
/// change to the subagent's own context. The row stays dormant
/// (status_context=`subagent:dormant`, name_announced=0) until SubagentStop
/// activates it or the subagent runs `hcom start --name <agent_id>`.
///
/// Idempotent: calls into `allocate_subagent_instance`, which returns the
/// existing row's name if one already exists for this agent_id.
///
/// `parent_instance` (the row's `parent_name`) is always the root hcom
/// instance — every subagent, at any depth Claude nests it, attaches
/// directly to root; see `handle_subagent_start`. `root_session_id` is
/// always the real Claude session_id (the root's own), never a subagent's,
/// because subagent rows never get their own `session_id` (see
/// `allocate_subagent_instance`) — it is the only value the
/// `parent_session_id` FK column (`REFERENCES instances(session_id)`) can
/// ever validly point at.
/// Allocate this subagent's `instances` row and return its stable name.
fn ensure_subagent_row(
    db: &HcomDb,
    parent_instance: &str,
    root_session_id: &str,
    agent_id: &str,
    agent_type: &str,
) -> Option<String> {
    let parent_data = match db.get_instance_full(parent_instance) {
        Ok(Some(data)) => data,
        _ => return None,
    };
    let parent_tag = parent_data.tag.as_deref();

    let alloc = instance_names::SubagentAllocation {
        agent_id,
        agent_type,
        parent_name: parent_instance,
        parent_session_id: Some(root_session_id),
        parent_tag,
        status: ST_INACTIVE,
        status_context: Some("subagent:dormant"),
    };

    match instance_names::allocate_subagent_instance(db, &alloc) {
        Ok(name) => {
            log::log_info(
                "hooks",
                "subagent.row.ensured",
                &format!(
                    "name={} parent={} agent_id={} type={}",
                    name, parent_instance, agent_id, agent_type
                ),
            );
            Some(name)
        }
        Err(e) => {
            log::log_warn(
                "hooks",
                "subagent.row.alloc_failed",
                &format!("agent_id={} err={}", agent_id, e),
            );
            None
        }
    }
}

/// Deterministic, bounded fingerprint of a raw hook payload for use inside a
/// SQLite key. Payloads can carry unbounded fields (e.g. a transcript
/// excerpt), so the payload itself must never be embedded directly into a
/// key — hash it instead. Not for cryptographic use, just content-addressing
/// two invocations as "the same bytes" or not.
fn hash_raw_payload(raw: &Value) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(raw.to_string().as_bytes());
    let hash = hasher.finalize();
    hash.iter().map(|b| format!("{b:02x}")).take(16).collect()
}

/// kv-table key claiming exactly-once processing for *one specific*
/// SubagentStop invocation — not the agent_id alone, and not `prompt_id`
/// alone either. Claude legitimately re-fires SubagentStop for the same
/// agent_id (and, as far as we've established, possibly the same
/// `prompt_id` too — SubagentStop is explicitly designed to fire again after
/// a `decision:"block"` delivery within the same agent prompt/continuation,
/// and we have not confirmed Claude changes `prompt_id` for that re-fire) across the
/// message-poll loop and on resume, so a claim keyed on either alone risks
/// wrongly suppressing a later, genuinely different stop. The full raw
/// payload is hashed instead: two hook registrations firing the *identical*
/// event (e.g. hcom installed in both global and repo Claude settings, seen
/// live) produce byte-identical stdin and collapse onto the same key, while
/// any real difference between invocations (delivered message content,
/// background/transcript state) changes the hash and gets its own key.
/// `prompt_id` is folded in only as a readable, non-load-bearing component.
fn subagent_stop_inflight_key(root_session_id: &str, agent_id: &str, raw: &Value) -> String {
    let prompt_id = raw.get("prompt_id").and_then(|v| v.as_str()).unwrap_or("");
    format!(
        "subagent_stop_inflight:{root_session_id}:{agent_id}:{prompt_id}:{}",
        hash_raw_payload(raw)
    )
}

/// kv-table key prefix covering every SubagentStop claim for one root
/// session. See `handle_sessionend`.
fn subagent_stop_inflight_prefix(root_session_id: &str) -> String {
    format!("subagent_stop_inflight:{root_session_id}:")
}

/// Transient claim that prevents concurrent duplicate SubagentStop hooks from
/// polling or tearing down the same actor at the same time. Persisting the PID
/// plus its start identity makes a claim recoverable after SIGKILL without
/// mistaking a reused PID for the original owner.
#[derive(Deserialize, Serialize)]
struct SubagentStopOwner {
    owner_token: String,
    pid: u32,
    process_start: String,
}

struct SubagentStopClaim<'a> {
    db: &'a HcomDb,
    key: String,
    value: String,
}

enum SubagentStopClaimResult<'a> {
    Acquired(SubagentStopClaim<'a>),
    Duplicate,
    RetryableError(String),
}

impl<'a> SubagentStopClaim<'a> {
    fn acquire(
        db: &'a HcomDb,
        root_session_id: &str,
        agent_id: &str,
        raw: &Value,
    ) -> SubagentStopClaimResult<'a> {
        let key = subagent_stop_inflight_key(root_session_id, agent_id, raw);
        let pid = std::process::id();
        let process_start = match crate::sys::process::identity(pid) {
            Some(identity) => identity,
            None => {
                log::log_warn(
                    "hooks",
                    "subagent_stop.claim_identity_failed",
                    &format!("pid={pid}"),
                );
                return SubagentStopClaimResult::RetryableError(
                    "could not identify the stop-hook process".to_string(),
                );
            }
        };
        let owner = SubagentStopOwner {
            owner_token: uuid::Uuid::new_v4().to_string(),
            pid,
            process_start,
        };
        let value = match serde_json::to_string(&owner) {
            Ok(value) => value,
            Err(e) => {
                return SubagentStopClaimResult::RetryableError(format!(
                    "could not encode stop ownership: {e}"
                ));
            }
        };

        // A claim can disappear or change between INSERT, read, and stale-owner
        // replacement. Retry those benign CAS races locally before asking
        // Claude to keep the subagent alive and invoke SubagentStop again.
        for _ in 0..3 {
            match db.conn().execute(
                "INSERT OR IGNORE INTO kv (key, value) VALUES (?, ?)",
                rusqlite::params![key, value],
            ) {
                Ok(1) => {
                    return SubagentStopClaimResult::Acquired(Self { db, key, value });
                }
                Ok(_) => {}
                Err(e) => {
                    log::log_warn(
                        "hooks",
                        "subagent_stop.claim_insert_failed",
                        &format!("key={key} err={e}"),
                    );
                    return SubagentStopClaimResult::RetryableError(format!(
                        "could not write stop ownership: {e}"
                    ));
                }
            }

            let old_value = match db.kv_get(&key) {
                Ok(Some(value)) => value,
                Ok(None) => continue,
                Err(e) => {
                    log::log_warn(
                        "hooks",
                        "subagent_stop.claim_read_failed",
                        &format!("key={key} err={e}"),
                    );
                    return SubagentStopClaimResult::RetryableError(format!(
                        "could not read stop ownership: {e}"
                    ));
                }
            };
            if serde_json::from_str::<SubagentStopOwner>(&old_value)
                .is_ok_and(|old| crate::sys::process::has_identity(old.pid, &old.process_start))
            {
                return SubagentStopClaimResult::Duplicate;
            }

            // Replace a dead owner's record only if it is still the exact
            // value we inspected. Another contender may recover it first.
            match db.conn().execute(
                "UPDATE kv SET value = ? WHERE key = ? AND value = ?",
                rusqlite::params![value, key, old_value],
            ) {
                Ok(1) => {
                    return SubagentStopClaimResult::Acquired(Self { db, key, value });
                }
                Ok(_) => continue,
                Err(e) => {
                    log::log_warn(
                        "hooks",
                        "subagent_stop.claim_replace_failed",
                        &format!("key={key} err={e}"),
                    );
                    return SubagentStopClaimResult::RetryableError(format!(
                        "could not replace stale stop ownership: {e}"
                    ));
                }
            }
        }

        SubagentStopClaimResult::RetryableError(
            "stop ownership changed repeatedly during acquisition".to_string(),
        )
    }
}

impl Drop for SubagentStopClaim<'_> {
    fn drop(&mut self) {
        let _ = self.db.conn().execute(
            "DELETE FROM kv WHERE key = ? AND value = ?",
            rusqlite::params![self.key, self.value],
        );
    }
}

/// SubagentStop: message polling using agent_id, cleanup on exit.
///
/// Always exits 0: Claude ignores stdout JSON on exit 2 for SubagentStop
/// (stderr-only feedback), so `decision:"block"` must go out as exit 0 for
/// Claude to see the delivered message and keep the subagent alive.
fn block_subagent_stop(error: impl std::fmt::Display) -> (i32, String, Option<DeliveryAck>) {
    let output = serde_json::json!({
        "decision": "block",
        "reason": format!("hcom could not finish SubagentStop: {error}. Please stop again."),
    });
    (0, output.to_string(), None)
}

fn subagent_stop(
    db: &HcomDb,
    root_session_id: &str,
    raw: &Value,
) -> (i32, String, Option<DeliveryAck>) {
    let agent_id = match raw.get("agent_id").and_then(|v| v.as_str()) {
        Some(id) if !id.is_empty() => id,
        _ => return (0, String::new(), None),
    };

    // Claim before reading the row. Otherwise duplicate hook processes can all
    // observe the row, wait for the first claim to be released, and then each
    // perform a second teardown against their stale copy of that row.
    let _stop_claim = match SubagentStopClaim::acquire(db, root_session_id, agent_id, raw) {
        SubagentStopClaimResult::Acquired(claim) => claim,
        SubagentStopClaimResult::Duplicate => return (0, String::new(), None),
        SubagentStopClaimResult::RetryableError(error) => return block_subagent_stop(error),
    };

    // Query subagent instance by agent_id
    let row: Option<(String, String, Option<String>, i64)> = match db.conn().query_row(
        "SELECT name, transcript_path, parent_name, name_announced \
             FROM instances WHERE agent_id = ?",
        rusqlite::params![agent_id],
        |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(1)?.unwrap_or_default(),
                row.get::<_, Option<String>>(2)?,
                row.get::<_, Option<i64>>(3)?.unwrap_or(0),
            ))
        },
    ) {
        Ok(row) => Some(row),
        Err(rusqlite::Error::QueryReturnedNoRows) => None,
        Err(e) => return block_subagent_stop(format!("could not read subagent state: {e}")),
    };

    let Some((subagent_name, existing_transcript, parent_name, name_announced)) = row else {
        return (0, String::new(), None);
    };
    refresh_subagent_last_seen(db, &subagent_name);

    // Store transcript_path if not already set
    if existing_transcript.is_empty()
        && let Some(tp) = raw.get("agent_transcript_path").and_then(|v| v.as_str())
        && !tp.is_empty()
    {
        let mut updates = serde_json::Map::new();
        updates.insert("transcript_path".into(), Value::String(tp.to_string()));
        instances::update_instance_position(db, &subagent_name, &updates);
    }

    // Idle gate: a dormant subagent (never opted in via `hcom start`, never
    // had a message delivered) only wakes for *direct* mentions. Broadcasts
    // are visible to its row but are not enough to keep it alive — that
    // would break the "no message in → no keep-alive" contract, since
    // SubagentStart now puts every subagent in the broadcast recipient set.
    let dormant = name_announced == 0;
    let has_direct = dormant && db.has_direct_unread(&subagent_name);
    if dormant && !has_direct {
        lifecycle::set_status(
            db,
            &subagent_name,
            ST_INACTIVE,
            "exit:idle",
            Default::default(),
        );
        match common::stop_instance(db, &subagent_name, "subagent", "idle") {
            common::StopOutcome::RetryableError(error) => return block_subagent_stop(error),
            common::StopOutcome::Stopped | common::StopOutcome::AlreadyStopped => {}
        }
        return (0, String::new(), None);
    }

    // Activation: dormant + a direct mention pending. Build the bootstrap
    // text now but DO NOT flip `name_announced` yet — only mark the row
    // announced once `poll_messages` actually returns a delivery. Otherwise
    // a transient poll failure (orphan stdin closed, row deleted mid-loop)
    // would burn the one-shot bootstrap with nothing to show for it.
    let activation_bootstrap = if dormant {
        let parent_display = match parent_name.as_deref() {
            Some(s) if !s.is_empty() => s,
            _ => {
                log::log_warn(
                    "hooks",
                    "subagent.activation.parent_missing",
                    &format!("name={subagent_name} agent_id={agent_id}"),
                );
                ""
            }
        };
        let bs = bootstrap::get_subagent_bootstrap(&subagent_name, parent_display);
        if bs.is_empty() { None } else { Some(bs) }
    } else {
        None
    };

    // Resolve timeout: parent override > global config
    let timeout = parent_name
        .as_ref()
        .and_then(|pn| db.get_instance_full(pn).ok().flatten())
        .and_then(|pd| pd.subagent_timeout)
        .unwrap_or_else(|| HcomConfig::load(None).subagent_timeout) as u64;

    let mut result = common::poll_messages(db, &subagent_name, timeout, false);

    // On first-activation delivery, prepend the subagent bootstrap to the
    // `reason` field so Claude injects both as a single user message on the
    // subagent's next turn. `name_announced` is only flipped once the caller
    // commits `result.ack` after this stdout is actually flushed — if
    // delivery never lands (crash, orphan, timeout) the bootstrap is
    // preserved for the next SubagentStop instead of being burned.
    let stdout = match (&result.output, activation_bootstrap.as_deref()) {
        (Some(Value::Object(obj)), Some(bs)) => {
            let mut munged = obj.clone();
            let existing_reason = munged
                .get("reason")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let combined = if existing_reason.is_empty() {
                bs.to_string()
            } else {
                format!("{bs}\n\n{existing_reason}")
            };
            munged.insert("reason".into(), Value::String(combined));
            if let Some(ack) = result.ack.as_mut() {
                ack.mark_announced = true;
            }
            serde_json::to_string(&Value::Object(munged)).unwrap_or_default()
        }
        (Some(v), _) => serde_json::to_string(v).unwrap_or_default(),
        (None, _) => String::new(),
    };

    if !result.delivered {
        let reason = if result.timed_out {
            "timeout"
        } else {
            "task_completed"
        };
        lifecycle::set_status(
            db,
            &subagent_name,
            ST_INACTIVE,
            &format!("exit:{}", reason),
            Default::default(),
        );
        match common::stop_instance(db, &subagent_name, "subagent", reason) {
            common::StopOutcome::RetryableError(error) => return block_subagent_stop(error),
            common::StopOutcome::Stopped | common::StopOutcome::AlreadyStopped => {}
        }
    }

    // Always exit 0: Claude consumes decision:block stdout only on exit 0.
    // The dispatcher commits this deferred ack after stdout is flushed.
    (0, stdout, result.ack)
}

/// Subagent PostToolUse: message delivery for subagents running hcom commands.
///
/// Returns (exit_code, stdout).
fn subagent_posttooluse(db: &HcomDb, subagent_name: &str) -> (i32, String, Option<DeliveryAck>) {
    if db.get_instance_full(subagent_name).ok().flatten().is_none() {
        return (0, String::new(), None);
    }

    // Message delivery
    let Some(prepared) = common::prepare_pending_messages(db, subagent_name) else {
        return (0, String::new(), None);
    };
    let formatted =
        common::format_messages_json_for_instance(db, &prepared.messages, subagent_name);

    let output = serde_json::json!({
        "hookSpecificOutput": {
            "hookEventName": "PostToolUse",
            "additionalContext": formatted,
        }
    });
    (
        0,
        serde_json::to_string(&output).unwrap_or_default(),
        Some(prepared.ack),
    )
}

//
// Per-run hook settings, plus cleanup of hooks older hcom wrote to settings.json.

use super::common::SAFE_HCOM_COMMANDS;

/// Hook configuration: (hook_type, matcher, command_suffix, timeout_secs).
/// Single source of truth — all hook properties derived from this.
const CLAUDE_HOOK_CONFIGS: &[(&str, &str, &str, Option<u64>)] = &[
    ("SessionStart", "", "sessionstart", None),
    ("UserPromptSubmit", "", "userpromptsubmit", None),
    (
        "PreToolUse",
        "Bash|PowerShell|Agent|Task|Write|Edit",
        "pre",
        None,
    ),
    ("PostToolUse", "", "post", Some(86400)),
    ("PostToolUseFailure", "", "post-failure", None),
    ("Stop", "", "poll", Some(86400)),
    ("StopFailure", "", "stop-failure", None),
    ("PermissionRequest", "", "permission-request", None),
    ("PermissionDenied", "", "permission-denied", None),
    ("SubagentStart", "", "subagent-start", None),
    ("SubagentStop", "", "subagent-stop", Some(86400)),
    ("Notification", "", "notify", None),
    ("SessionEnd", "", "sessionend", None),
];

/// Hook command suffixes for pattern detection.
const CLAUDE_HOOK_COMMANDS: &[&str] = &[
    "sessionstart",
    "userpromptsubmit",
    "pre",
    "post",
    "post-failure",
    "poll",
    "stop-failure",
    "permission-request",
    "permission-denied",
    "subagent-start",
    "subagent-stop",
    "notify",
    "sessionend",
];

/// Claude hook types for cleanup iteration.
const CLAUDE_HOOK_TYPES: &[&str] = &[
    "SessionStart",
    "UserPromptSubmit",
    "PreToolUse",
    "PostToolUse",
    "PostToolUseFailure",
    "Stop",
    "StopFailure",
    "PermissionRequest",
    "PermissionDenied",
    "SubagentStart",
    "SubagentStop",
    "Notification",
    "SessionEnd",
];

pub static PER_RUN: PerRunAdapter = PerRunAdapter {
    prepare: prepare_per_run,
    cleanup_legacy: cleanup_legacy_per_run,
    ensure_permissions: None,
    managed_value_flags: &["--settings", "--plugin-dir"],
    strip_legacy_args: None,
};

fn effective_settings_path(ctx: &LaunchCtx) -> PathBuf {
    ctx.path_var("CLAUDE_CONFIG_DIR")
        .unwrap_or_else(|| ctx.home().join(".claude"))
        .join("settings.json")
}

pub(crate) fn caller_settings(value: &str, cwd: &Path) -> Result<Value> {
    let source = if value.trim_start().starts_with('{') {
        value.to_string()
    } else {
        std::fs::read_to_string(cwd.join(value))
            .with_context(|| format!("Cannot read caller --settings file {value}"))?
    };
    let settings: Value = serde_json::from_str(&source)
        .with_context(|| format!("Invalid JSON in caller --settings {value}"))?;
    if !settings.is_object() {
        bail!("Caller --settings must contain a JSON object: {value}");
    }
    Ok(settings)
}

pub(crate) fn object_field<'a>(
    settings: &'a mut Value,
    field: &str,
) -> Result<&'a mut serde_json::Map<String, Value>> {
    let obj = settings.as_object_mut().expect("validated settings object");
    if !obj.contains_key(field) {
        obj.insert(field.to_string(), serde_json::json!({}));
    }
    obj.get_mut(field)
        .and_then(Value::as_object_mut)
        .with_context(|| format!("Caller --settings field '{field}' must be an object"))
}

fn merge_per_run_settings(settings: &mut Value, auto_approve: bool) -> Result<()> {
    let hooks = object_field(settings, "hooks")?;
    for &(event, matcher, command, timeout) in CLAUDE_HOOK_CONFIGS {
        let entries = hooks.entry(event).or_insert_with(|| serde_json::json!([]));
        let entries = entries
            .as_array_mut()
            .with_context(|| format!("Caller --settings hooks.{event} must be an array"))?;
        let mut hook = build_hook_entry(command);
        if let Some(seconds) = timeout {
            hook["timeout"] = serde_json::json!(seconds);
        }
        let mut group = serde_json::json!({"hooks": [hook]});
        if !matcher.is_empty() {
            group["matcher"] = Value::String(matcher.to_string());
        }
        entries.push(group);
    }
    // Each message hcom delivers through Stop/SubagentStop is one more block;
    // past Claude's default cap of 8 in a row (reset only by a tool call), it
    // ends the turn and drops the message hcom has already handed over.
    object_field(settings, "env")?
        .entry("CLAUDE_CODE_STOP_HOOK_BLOCK_CAP")
        .or_insert_with(|| Value::String("0".to_string()));
    if auto_approve {
        let permissions = object_field(settings, "permissions")?;
        let allow = permissions
            .entry("allow")
            .or_insert_with(|| serde_json::json!([]));
        let allow = allow
            .as_array_mut()
            .context("Caller --settings permissions.allow must be an array")?;
        for pattern in build_claude_permissions() {
            if !allow.iter().any(|entry| entry.as_str() == Some(&pattern)) {
                allow.push(Value::String(pattern));
            }
        }
    }
    Ok(())
}

/// Claude uses the last `--settings` and replaces earlier ones wholesale, so the
/// caller's last value is merged with hcom's and passed as the only one.
/// `--settings` hooks follow the same workspace-trust gate as settings-file
/// hooks: in an untrusted folder none run until the user accepts the prompt.
fn prepare_per_run(ctx: &LaunchCtx) -> Result<RuntimeInjection> {
    let mut args = ctx.args.clone();
    let values = runtime::take_flag_values(&mut args, &["--settings"]);
    let mut settings = match values.last() {
        Some(value) => caller_settings(value, &ctx.cwd)?,
        None => serde_json::json!({}),
    };
    merge_per_run_settings(&mut settings, ctx.auto_approve)?;
    // Freeze one delivery mode in both the wrapper and Claude. Caller settings
    // cannot accidentally select a different transport from the wrapper.
    // Print sessions deliver through hooks; skip a mod they would never run.
    let print = ctx.args.iter().any(|arg| arg == "-p" || arg == "--print");
    let native = !print
        && ctx
            .var(super::claude_mod::DELIVERY_ENV)
            .unwrap_or(crate::config::DEFAULT_DELIVERY)
            == "native";
    let mode = if native { "native" } else { "inject" };
    let mut injected_env = vec![(
        super::claude_mod::DELIVERY_ENV.to_string(),
        mode.to_string(),
    )];
    if native {
        let command = serde_json::to_string(&crate::runtime_env::get_hcom_prefix())?;
        injected_env.push(("HCOM_MOD_COMMAND".into(), command));
    }
    let env = object_field(&mut settings, "env")?;
    env.remove("HCOM_MOD_COMMAND");
    for (key, value) in &injected_env {
        env.insert(key.clone(), Value::String(value.clone()));
    }
    let json = serde_json::to_vec(&settings)?;
    let path = runtime::publish_file("claude", "settings.json", &json)
        .context("Cannot publish Claude runtime settings")?;
    runtime::insert_before_separator(
        &mut args,
        [
            "--settings".to_string(),
            path.to_string_lossy().into_owned(),
        ],
    );
    if native {
        let mod_path = super::claude_mod::publish()?;
        runtime::insert_before_separator(
            &mut args,
            [
                "--plugin-dir".to_string(),
                mod_path.to_string_lossy().into_owned(),
            ],
        );
    }
    Ok(RuntimeInjection {
        args,
        env: injected_env,
    })
}

/// Claude's shared background daemon keeps the environment of whichever
/// session started it, so a session moved there by /background or the agent
/// view would run hooks and `hcom` as that other launch. Settings `env` is
/// re-applied per session, so pin this launch's hcom identity there.
pub(crate) fn pin_launch_environment(
    args: &mut Vec<String>,
    env: &std::collections::HashMap<String, String>,
    pty: bool,
) -> Result<()> {
    let values = runtime::take_flag_values(args, &["--settings"]);
    let path = values.last().context("Claude runtime settings missing")?;
    let mut settings: Value = serde_json::from_slice(&std::fs::read(path)?)?;
    let settings_env = object_field(&mut settings, "env")?;
    for key in [
        "HCOM_DIR",
        "HCOM_PROCESS_ID",
        "HCOM_INSTANCE_NAME",
        "HCOM_LAUNCHED",
        "HCOM_LAUNCHED_BY",
        "HCOM_LAUNCH_BATCH_ID",
        "HCOM_TAG",
        "HCOM_DEV_ROOT",
    ] {
        // Clear values inherited from whichever launch started the supervisor.
        settings_env.insert(
            key.to_string(),
            Value::String(env.get(key).cloned().unwrap_or_default()),
        );
    }
    settings_env.insert(
        "HCOM_PTY_MODE".to_string(),
        Value::String(if pty { "1" } else { "0" }.to_string()),
    );
    settings_env.insert(
        "HCOM_IS_FORK".to_string(),
        Value::String(
            env.get("HCOM_IS_FORK")
                .cloned()
                .unwrap_or_else(|| "0".to_string()),
        ),
    );
    let path = runtime::publish_file("claude", "settings.json", &serde_json::to_vec(&settings)?)?;
    runtime::insert_before_separator(
        args,
        [
            "--settings".to_string(),
            path.to_string_lossy().into_owned(),
        ],
    );
    Ok(())
}

/// Older hcom wrote hooks into the effective settings.json, or into
/// `<HCOM_DIR parent>/.claude/settings.json` under a project-local HCOM_DIR.
fn cleanup_legacy_per_run(ctx: &LaunchCtx) -> Result<()> {
    let effective = effective_settings_path(ctx);
    let legacy = crate::runtime_env::legacy_tool_config_root()
        .map(|root| root.join(".claude").join("settings.json"))
        .filter(|path| *path != effective);
    runtime::collect_errors(
        std::iter::once(effective)
            .chain(legacy)
            .filter_map(|path| remove_hooks_at(&path).err())
            .collect(),
    )
}

// Static regexes for hot-path hook command detection
static RE_HCOM_COMMANDS: LazyLock<Regex> = LazyLock::new(|| {
    let pattern = CLAUDE_HOOK_COMMANDS.join("|");
    Regex::new(&format!(r"\bhcom\s+({})\b", pattern)).unwrap()
});
static RE_HCOM_CLAUDE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\bhcom\s+claude-").unwrap());
static RE_UVX_HCOM: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\buvx\s+hcom\s+claude-").unwrap());
static RE_HCOM_ACTIVE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\bHCOM_ACTIVE.*hcom\.py").unwrap());
static RE_HCOM_PY_COMMANDS: LazyLock<Regex> = LazyLock::new(|| {
    let pattern = CLAUDE_HOOK_COMMANDS.join("|");
    Regex::new(&format!(r#"hcom\.py["']?\s+({})\b"#, pattern)).unwrap()
});
static RE_SH_HCOM: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"sh\s+-c.*hcom").unwrap());

/// Exec-form hook entry: Claude spawns the hcom prefix directly with `args`, so
/// there is no shell quoting, no PowerShell/Git Bash difference on Windows,
/// and paths with spaces stay one argument.
fn build_hook_entry(cmd_suffix: &str) -> Value {
    let mut argv = crate::runtime_env::get_hcom_prefix();
    let command = argv.remove(0);
    argv.push(cmd_suffix.to_string());
    serde_json::json!({"type": "command", "command": command, "args": argv})
}

/// Format a single Claude permission pattern: `Bash(prefix cmd:*)`.
fn format_claude_permission(prefix: &str, cmd: &str) -> String {
    let suffix = if cmd.starts_with('-') { "" } else { ":*" };
    format!("Bash({} {}{})", prefix, cmd, suffix)
}

/// Format a single Claude permission pattern for the PowerShell tool:
/// `PowerShell(prefix cmd:*)`.
///
/// Claude Code uses the Bash tool on Windows when Git for Windows is present,
/// and falls back to a separate PowerShell tool (same rule syntax as Bash)
/// otherwise, so both patterns are installed to cover either case.
fn format_claude_powershell_permission(prefix: &str, cmd: &str) -> String {
    let suffix = if cmd.starts_with('-') { "" } else { ":*" };
    format!("PowerShell({} {}{})", prefix, cmd, suffix)
}

/// Build permission patterns for installation using detected prefix.
fn build_claude_permissions() -> Vec<String> {
    let prefix = crate::runtime_env::build_hcom_command();
    let mut patterns: Vec<String> = SAFE_HCOM_COMMANDS
        .iter()
        .map(|cmd| format_claude_permission(&prefix, cmd))
        .chain(
            SAFE_HCOM_COMMANDS
                .iter()
                .map(|cmd| format_claude_powershell_permission(&prefix, cmd)),
        )
        .collect();
    patterns.extend(claude_actor_permission_patterns());
    patterns
}

/// Permission rules for the trusted actor prelude injected into subagent
/// shell calls. Claude parses compound commands at shell boundaries, so these
/// rules cover only the environment-setting statements; every original
/// command remains subject to its own normal allow/ask/deny decision.
fn claude_actor_permission_patterns() -> Vec<String> {
    vec![
        format!(
            "Bash(export {}=* {}=*)",
            crate::claude_actor::ENV_VAR,
            crate::claude_actor::SESSION_ENV_VAR
        ),
        format!("PowerShell($env:{} = *)", crate::claude_actor::ENV_VAR),
        format!(
            "PowerShell($env:{} = *)",
            crate::claude_actor::SESSION_ENV_VAR
        ),
    ]
}

/// Legacy commands that were once in SAFE_HCOM_COMMANDS or auto-approved.
/// Kept here so removal cleans up permissions from older installs.
const LEGACY_HCOM_COMMANDS: &[&str] = &["daemon"];

/// Build ALL permission patterns (both "hcom" and "uvx hcom" prefixes) for removal.
fn build_all_claude_permission_patterns() -> Vec<String> {
    let mut patterns = Vec::new();
    for prefix in &["hcom", "uvx hcom"] {
        for cmd in SAFE_HCOM_COMMANDS.iter().chain(LEGACY_HCOM_COMMANDS.iter()) {
            patterns.push(format_claude_permission(prefix, cmd));
            patterns.push(format_claude_powershell_permission(prefix, cmd));
        }
    }
    patterns.extend(claude_actor_permission_patterns());
    // Older hcom wrote the flag form with a `:*` suffix.
    for prefix in &["hcom", "uvx hcom"] {
        patterns.push(format!("Bash({prefix} --new-terminal:*)"));
    }
    patterns
}

/// Check if a hook command string matches any hcom hook pattern.
fn is_hcom_hook_command(command: &str) -> bool {
    let prefixed: Vec<String> = CLAUDE_HOOK_COMMANDS
        .iter()
        .map(|suffix| format!("claude-{suffix}"))
        .collect();
    let prefixed: Vec<&str> = prefixed.iter().map(String::as_str).collect();
    if crate::hooks::runtime::is_hcom_command(command, CLAUDE_HOOK_COMMANDS)
        || crate::hooks::runtime::is_hcom_command(command, &prefixed)
    {
        return true;
    }
    // Env var patterns: ${HCOM} or %HCOM%
    if command.contains("${HCOM}")
        || command.contains("$HCOM")
        || command.contains("%HCOM%")
        || command.contains("${HCOM:-")
    {
        return true;
    }

    // Standard patterns: hcom <hook_command>
    if RE_HCOM_COMMANDS.is_match(command) {
        return true;
    }

    // Tool prefix pattern: hcom claude-
    if RE_HCOM_CLAUDE.is_match(command) {
        return true;
    }

    // uvx pattern: uvx hcom claude-
    if RE_UVX_HCOM.is_match(command) {
        return true;
    }

    // Legacy patterns
    if RE_HCOM_ACTIVE.is_match(command) {
        return true;
    }
    if command.contains(r#"IF "%HCOM_ACTIVE%""#) {
        return true;
    }
    if RE_HCOM_PY_COMMANDS.is_match(command) {
        return true;
    }
    if RE_SH_HCOM.is_match(command) {
        return true;
    }

    false
}

/// Remove all hcom hooks from a Claude settings dictionary (in-place).
///
/// Scans all hook types and removes hooks whose command matches hcom patterns.
/// Also removes HCOM from env and hcom permission patterns from permissions.allow.
/// Returns true if any hooks/env/permissions were removed.
fn remove_hcom_hooks_from_settings(settings: &mut Value) -> bool {
    let mut removed_any = false;

    let obj = match settings.as_object_mut() {
        Some(o) => o,
        None => return false,
    };

    // Process each hook type (if hooks section exists)
    if let Some(hooks) = obj.get_mut("hooks").and_then(|v| v.as_object_mut()) {
        for event in CLAUDE_HOOK_TYPES {
            let event_matchers = match hooks.get_mut(*event) {
                Some(v) => v,
                None => continue,
            };

            let matchers = match event_matchers.as_array_mut() {
                Some(a) => a,
                None => {
                    // Malformed event value (not a list) — skip and preserve
                    continue;
                }
            };

            let mut updated_matchers = Vec::new();
            for matcher in matchers.iter() {
                let matcher_obj = match matcher.as_object() {
                    Some(o) => o,
                    None => {
                        // Malformed matcher — preserve as-is
                        updated_matchers.push(matcher.clone());
                        continue;
                    }
                };

                let hooks_field = match matcher_obj.get("hooks") {
                    Some(v) => match v.as_array() {
                        Some(a) => a,
                        None => {
                            // Malformed hooks field — preserve
                            updated_matchers.push(matcher.clone());
                            continue;
                        }
                    },
                    None => {
                        // No hooks field — preserve matcher
                        updated_matchers.push(matcher.clone());
                        continue;
                    }
                };

                // Filter out hcom hooks
                let non_hcom_hooks: Vec<&Value> = hooks_field
                    .iter()
                    .filter(|hook| {
                        let command = hook.get("command").and_then(|v| v.as_str()).unwrap_or("");
                        !is_hcom_hook_command(command)
                    })
                    .collect();

                if non_hcom_hooks.len() < hooks_field.len() {
                    removed_any = true;
                }

                // Only keep matcher if it has non-hcom hooks remaining
                if !non_hcom_hooks.is_empty() {
                    let mut matcher_copy = matcher.clone();
                    matcher_copy["hooks"] =
                        Value::Array(non_hcom_hooks.into_iter().cloned().collect());
                    updated_matchers.push(matcher_copy);
                }
                // If all hooks were hcom, drop the entire matcher
            }

            if updated_matchers.is_empty() {
                hooks.remove(*event);
            } else {
                hooks.insert(event.to_string(), Value::Array(updated_matchers));
            }
        }
        if hooks.is_empty() {
            obj.remove("hooks");
        }
    }

    // Remove HCOM from env section
    if let Some(env) = obj.get_mut("env").and_then(|v| v.as_object_mut()) {
        if env.remove("HCOM").is_some() {
            removed_any = true;
        }
        if env.is_empty() {
            obj.remove("env");
        }
    }

    // Remove hcom permission patterns
    if let Some(perms) = obj.get_mut("permissions").and_then(|v| v.as_object_mut()) {
        if let Some(allow) = perms.get_mut("allow").and_then(|v| v.as_array_mut()) {
            let all_patterns = build_all_claude_permission_patterns();
            let original_len = allow.len();
            allow.retain(|p| {
                let s = p.as_str().unwrap_or("");
                !all_patterns.iter().any(|pat| pat == s)
            });
            if allow.len() < original_len {
                removed_any = true;
            }
            if allow.is_empty() {
                perms.remove("allow");
            }
        }
        if perms.is_empty() {
            obj.remove("permissions");
        }
    }

    removed_any
}

/// Remove hcom's hooks, `env.HCOM` and allow patterns from one settings file.
/// A missing file is fine; an unreadable or malformed one is an error (left
/// untouched), and the file is only rewritten when something was removed.
/// Returns whether anything was removed.
fn remove_hooks_at(path: &Path) -> Result<bool> {
    if !crate::runtime_env::hook_cleanup_allowed(path) {
        return Ok(false);
    }
    let unreadable = || runtime::LegacyFile::read(path, runtime::FIX_REMOVE_HCOM_HOOKS);
    let source = match std::fs::read_to_string(path) {
        Ok(source) => source,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error).with_context(unreadable),
    };
    let mut settings: Value = serde_json::from_str(&source).with_context(unreadable)?;
    if !settings.is_object() {
        return Err(anyhow::anyhow!("must contain a JSON object")).with_context(unreadable);
    }
    if !remove_hcom_hooks_from_settings(&mut settings) {
        return Ok(false);
    }
    let json = serde_json::to_string_pretty(&settings)?;
    paths::atomic_write_io(path, &json)
        .with_context(|| runtime::LegacyFile::write(path, runtime::FIX_REMOVE_HCOM_HOOKS))?;
    Ok(true)
}

/// Remove hcom hooks from Claude settings. Returns whether anything was removed.
///
/// Cleans ~/.claude, $CLAUDE_CONFIG_DIR and legacy `<HCOM_DIR parent>/.claude`.
/// Only removes hcom-specific hooks, not the whole file.
pub fn remove_claude_hooks() -> Result<bool> {
    runtime::sweep(
        crate::runtime_env::tool_config_cleanup_dirs(".claude", "CLAUDE_CONFIG_DIR"),
        |dir| remove_hooks_at(&dir.join("settings.json")),
    )
}

#[cfg(test)]
mod tests {
    #[test]
    fn per_run_settings_merge_preserves_caller_values() {
        let mut settings = serde_json::json!({
            "hooks": {"SessionStart": [{"hooks": [{"type": "command", "command": "caller"}]}]},
            "env": {"CALLER": "yes"},
            "permissions": {"allow": ["Bash(caller:*)"]},
            "custom": 42
        });
        super::merge_per_run_settings(&mut settings, true).unwrap();
        assert_eq!(
            settings["hooks"]["SessionStart"][0]["hooks"][0]["command"],
            "caller"
        );
        assert_eq!(
            settings["hooks"]["SessionStart"].as_array().unwrap().len(),
            2
        );
        assert_eq!(settings["env"]["CALLER"], "yes");
        assert!(settings["env"].get("HCOM").is_none());
        assert_eq!(settings["env"]["CLAUDE_CODE_STOP_HOOK_BLOCK_CAP"], "0");
        assert_eq!(
            settings["hooks"]["SessionStart"][1]["hooks"][0]["args"]
                .as_array()
                .unwrap()
                .last()
                .unwrap(),
            "sessionstart"
        );
        assert_eq!(settings["permissions"]["allow"][0], "Bash(caller:*)");
        assert_eq!(settings["custom"], 42);
    }

    #[test]
    #[serial]
    fn each_claude_launch_pins_its_own_supervisor_environment() {
        // Publishing settings reads HCOM_DIR, which parallel tests also change.
        let (dir, _hcom_dir, _test_home, _guard) = isolated_test_env();
        let source = dir.path().join("settings.json");
        std::fs::write(
            &source,
            serde_json::json!({
                "env": {"CALLER": "kept", "HCOM_PROCESS_ID": "stale", "HCOM_TAG": "stale"},
                "hooks": {"Stop": [{"hooks": [{"command": "caller-hook"}]}]},
            })
            .to_string(),
        )
        .unwrap();
        for process in ["process-one", "process-two"] {
            let mut args = vec![
                "--settings".to_string(),
                source.to_string_lossy().into_owned(),
            ];
            let env = std::collections::HashMap::from([
                ("HCOM_PROCESS_ID".to_string(), process.to_string()),
                ("HCOM_DIR".to_string(), "/tmp/launch-db".to_string()),
                ("HCOM_TAG".to_string(), format!("tag-{process}")),
            ]);
            pin_launch_environment(&mut args, &env, true).unwrap();
            let settings: Value =
                serde_json::from_slice(&std::fs::read(&args[1]).unwrap()).unwrap();
            assert_eq!(settings["env"]["HCOM_PROCESS_ID"], process);
            assert_eq!(settings["env"]["HCOM_DIR"], "/tmp/launch-db");
            assert_eq!(settings["env"]["HCOM_TAG"], format!("tag-{process}"));
            assert_eq!(settings["env"]["HCOM_PTY_MODE"], "1");
            assert_eq!(settings["env"]["HCOM_IS_FORK"], "0");
            assert_eq!(settings["env"]["HCOM_DEV_ROOT"], "");
            assert_eq!(settings["env"]["CALLER"], "kept");
            assert_eq!(
                settings["hooks"]["Stop"][0]["hooks"][0]["command"],
                "caller-hook"
            );
        }
    }

    #[test]
    fn per_run_settings_rejects_invalid_caller_shapes() {
        assert!(super::caller_settings("{invalid", std::path::Path::new(".")).is_err());
        let mut settings = serde_json::json!({"hooks": {"SessionStart": "bad"}});
        assert!(super::merge_per_run_settings(&mut settings, false).is_err());
        let mut settings = serde_json::json!({"permissions": {"allow": "bad"}});
        assert!(super::merge_per_run_settings(&mut settings, true).is_err());
    }

    #[test]
    fn per_run_uses_last_settings_value_before_separator() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("caller.json");
        std::fs::write(&path, r#"{"custom":"from-file"}"#).unwrap();
        let mut args = vec![
            "--settings={broken".to_string(),
            "--settings".to_string(),
            path.to_string_lossy().into_owned(),
            "--".to_string(),
            "--settings=prompt-text".to_string(),
        ];
        let values = super::runtime::take_flag_values(&mut args, &["--settings"]);
        assert_eq!(values.len(), 2);
        assert_eq!(
            super::caller_settings(values.last().unwrap(), dir.path()).unwrap()["custom"],
            "from-file"
        );
        assert_eq!(args, ["--", "--settings=prompt-text"]);
    }

    #[test]
    fn per_run_cleanup_resolves_relative_config_dir_from_launch_cwd() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rel-claude").join("settings.json");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            serde_json::json!({"env": {"HCOM": "hcom"}}).to_string(),
        )
        .unwrap();
        let ctx = super::LaunchCtx {
            tool: crate::tool::Tool::Claude,
            env: [("CLAUDE_CONFIG_DIR".to_string(), "rel-claude".to_string())].into(),
            cwd: dir.path().to_path_buf(),
            args: Vec::new(),
            auto_approve: false,
        };
        super::cleanup_legacy_per_run(&ctx).unwrap();
        let settings: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert!(settings["env"].get("HCOM").is_none());
    }

    #[test]
    fn per_run_cleanup_uses_effective_claude_dir() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("claude");
        std::fs::create_dir(&config).unwrap();
        let path = config.join("settings.json");
        std::fs::write(&path, serde_json::json!({
            "hooks": {"SessionStart": [{"hooks": [{"type": "command", "command": "hcom sessionstart"}]}]},
            "env": {"HCOM": "hcom", "CALLER": "yes"}
        }).to_string()).unwrap();
        let ctx = super::LaunchCtx {
            tool: crate::tool::Tool::Claude,
            env: [(
                "CLAUDE_CONFIG_DIR".to_string(),
                config.to_string_lossy().into_owned(),
            )]
            .into(),
            cwd: dir.path().to_path_buf(),
            args: Vec::new(),
            auto_approve: false,
        };
        super::cleanup_legacy_per_run(&ctx).unwrap();
        let settings: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert!(
            settings.get("hooks").is_none(),
            "emptied hooks object is dropped"
        );
        assert_eq!(settings["env"]["CALLER"], "yes");
        assert!(settings["env"].get("HCOM").is_none());
    }
    use super::*;

    fn make_test_db() -> (tempfile::TempDir, HcomDb) {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test.db");
        let db = HcomDb::open_raw(&db_path).unwrap();
        db.init_db().unwrap();
        (dir, db)
    }

    fn make_delivery_test_db() -> (tempfile::TempDir, HcomDb) {
        let (dir, db) = make_test_db();
        db.conn()
            .execute(
                "INSERT INTO instances (name, tool, status, status_context, status_time, created_at, last_event_id)
                 VALUES ('nova', 'claude', 'listening', 'start', 0, 0, 0)",
                [],
            )
            .unwrap();
        db.conn()
            .execute(
                "INSERT INTO events (type, timestamp, instance, data)
                 VALUES ('message', '2026-01-01T00:00:00Z', 'luna', '{\"from\":\"luna\",\"text\":\"hello\",\"scope\":\"broadcast\"}')",
                [],
            )
            .unwrap();
        (dir, db)
    }

    fn delivery_cursor(db: &HcomDb) -> i64 {
        db.conn()
            .query_row(
                "SELECT last_event_id FROM instances WHERE name = 'nova'",
                [],
                |row| row.get(0),
            )
            .unwrap()
    }

    struct FailingWriter;

    impl std::io::Write for FailingWriter {
        fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
            Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "test write failure",
            ))
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn hcom_fork_skips_copied_transcript_lineage() {
        assert!(!should_scan_sessionstart_lineage(
            true, "fork", false, false, true,
        ));
    }

    #[test]
    fn inherited_hcom_fork_flag_does_not_skip_native_switch_lineage() {
        assert!(should_scan_sessionstart_lineage(
            false, "startup", true, false, false,
        ));
    }

    #[test]
    #[serial]
    fn compact_reinjects_bootstrap_and_unlaunched_sessionstart_is_silent() {
        crate::config::Config::init();
        let (_dir, hcom_dir, _test_home, _guard) = isolated_test_env();
        let db = HcomDb::open_raw(&hcom_dir.join("test.db")).unwrap();
        db.init_db().unwrap();
        db.conn()
            .execute(
                "INSERT INTO instances
                 (name, session_id, tool, status, status_context, status_time, created_at, last_event_id)
                 VALUES ('nora', 'sess-nora', 'claude', 'listening', 'start', 0, 0, 0)",
                [],
            )
            .unwrap();
        bind_validated_session(&db, "sess-nora", "nora");
        db.set_process_binding("process-nora", "sess-nora", "nora")
            .unwrap();
        let raw = serde_json::json!({"source": "compact", "session_id": "sess-nora"});

        let mut env = std::collections::HashMap::new();
        env.insert(
            "HCOM_DIR".to_string(),
            hcom_dir.to_string_lossy().to_string(),
        );
        let unlaunched = HcomContext::from_env(&env, PathBuf::from("/tmp"));
        assert_eq!(
            handle_sessionstart(&db, &unlaunched, "sess-nora", None, &raw),
            (0, String::new())
        );

        env.insert("HCOM_PROCESS_ID".to_string(), "process-nora".to_string());
        env.insert("HCOM_LAUNCHED".to_string(), "1".to_string());
        let ctx = HcomContext::from_env(&env, PathBuf::from("/tmp"));
        let (code, out) = handle_sessionstart(&db, &ctx, "sess-nora", None, &raw);
        assert_eq!(code, 0);
        let out: Value = serde_json::from_str(&out).unwrap();
        let context = out["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap();
        assert!(context.contains("nora"), "got: {context}");
    }

    #[test]
    #[serial]
    fn inherited_hcom_fork_env_native_switch_uses_validated_ancestry() {
        crate::config::Config::init();
        let (_dir, hcom_dir, _test_home, _guard) = isolated_test_env();
        let db = HcomDb::open_raw(&hcom_dir.join("test.db")).unwrap();
        db.init_db().unwrap();
        for (name, session_id) in [("kolo", "sess-fork"), ("lava", "sess-lava")] {
            db.conn()
                .execute(
                    "INSERT INTO instances
                     (name, session_id, tool, status, status_context, status_time, created_at, last_event_id)
                     VALUES (?1, ?2, 'claude', 'listening', 'start', 0, 0, 0)",
                    rusqlite::params![name, session_id],
                )
                .unwrap();
            bind_validated_session(&db, session_id, name);
        }
        db.set_process_binding("process-restored", "sess-lava", "lava")
            .unwrap();

        let transcript = hcom_dir.join("fork-origin-switch.jsonl");
        std::fs::write(
            &transcript,
            "{\"sessionId\":\"sess-new\",\"message\":{\"session_id\":\"sess-fork\"}}\n",
        )
        .unwrap();
        let mut env = std::collections::HashMap::new();
        env.insert("HCOM_IS_FORK".to_string(), "1".to_string());
        env.insert(
            "HCOM_PROCESS_ID".to_string(),
            "process-restored".to_string(),
        );
        env.insert(
            "HCOM_DIR".to_string(),
            hcom_dir.to_string_lossy().to_string(),
        );
        let ctx = HcomContext::from_env(&env, PathBuf::from("/tmp"));
        let raw = serde_json::json!({
            "source": "startup",
            "session_id": "sess-new",
            "transcript_path": transcript.to_string_lossy(),
        });

        let _ = handle_sessionstart(&db, &ctx, "sess-new", transcript.to_str(), &raw);

        assert_eq!(
            db.get_session_binding("sess-new").unwrap().as_deref(),
            Some("kolo")
        );
        assert_eq!(
            db.get_session_binding("sess-fork").unwrap().as_deref(),
            Some("kolo"),
            "promoting the new generation must preserve the ancestor alias"
        );
        assert_eq!(
            db.get_instance_full("kolo")
                .unwrap()
                .unwrap()
                .session_id
                .as_deref(),
            Some("sess-new")
        );
        assert_eq!(
            db.get_process_binding_full("process-restored").unwrap(),
            Some((Some("sess-lava".to_string()), "lava".to_string()))
        );
        assert_eq!(
            db.get_instance_full("lava")
                .unwrap()
                .unwrap()
                .status_context,
            "start"
        );

        let second_transcript = hcom_dir.join("fork-origin-switch-2.jsonl");
        std::fs::write(
            &second_transcript,
            "{\"sessionId\":\"sess-new-2\",\"message\":{\"session_id\":\"sess-fork\"}}\n",
        )
        .unwrap();
        let second_raw = serde_json::json!({
            "source": "startup",
            "session_id": "sess-new-2",
            "transcript_path": second_transcript.to_string_lossy(),
        });
        let _ = handle_sessionstart(
            &db,
            &ctx,
            "sess-new-2",
            second_transcript.to_str(),
            &second_raw,
        );
        assert_eq!(
            db.get_session_binding("sess-new-2").unwrap().as_deref(),
            Some("kolo"),
            "a second switch may only carry the original copied ancestor"
        );
        assert_eq!(
            db.get_instance_full("kolo")
                .unwrap()
                .unwrap()
                .session_id
                .as_deref(),
            Some("sess-new-2")
        );
    }

    #[test]
    #[serial]
    fn fresh_hcom_fork_placeholder_does_not_adopt_parent_ancestry() {
        crate::config::Config::init();
        let (_dir, hcom_dir, _test_home, _guard) = isolated_test_env();
        let db = HcomDb::open_raw(&hcom_dir.join("test.db")).unwrap();
        db.init_db().unwrap();
        db.conn()
            .execute(
                "INSERT INTO instances
                 (name, session_id, tool, status, status_context, status_time, created_at, last_event_id)
                 VALUES ('niza', 'sess-parent', 'claude', 'listening', 'start', 0, 0, 0)",
                [],
            )
            .unwrap();
        bind_validated_session(&db, "sess-parent", "niza");
        db.conn()
            .execute(
                "INSERT INTO instances
                 (name, tool, status, status_context, status_time, created_at, last_event_id)
                 VALUES ('kolo', 'claude', 'inactive', 'new', 0, 1, 0)",
                [],
            )
            .unwrap();
        db.set_process_binding("process-fork", "", "kolo").unwrap();

        let transcript = hcom_dir.join("hcom-fork-launch.jsonl");
        std::fs::write(
            &transcript,
            "{\"sessionId\":\"sess-child\",\"message\":{\"session_id\":\"sess-parent\"}}\n",
        )
        .unwrap();
        let mut env = std::collections::HashMap::new();
        env.insert("HCOM_IS_FORK".to_string(), "1".to_string());
        env.insert("HCOM_PROCESS_ID".to_string(), "process-fork".to_string());
        env.insert("HCOM_LAUNCHED".to_string(), "1".to_string());
        env.insert(
            "HCOM_DIR".to_string(),
            hcom_dir.to_string_lossy().to_string(),
        );
        let ctx = HcomContext::from_env(&env, PathBuf::from("/tmp"));
        let raw = serde_json::json!({
            "source": "startup",
            "session_id": "sess-child",
            "transcript_path": transcript.to_string_lossy(),
        });

        let _ = handle_sessionstart(&db, &ctx, "sess-child", transcript.to_str(), &raw);

        assert_eq!(
            db.get_session_binding("sess-child").unwrap().as_deref(),
            Some("kolo")
        );
        assert_eq!(
            db.get_session_binding("sess-parent").unwrap().as_deref(),
            Some("niza")
        );
        assert_eq!(
            db.get_validated_claude_session_owner("sess-child")
                .unwrap()
                .as_deref(),
            Some("kolo")
        );
    }

    #[test]
    #[serial]
    fn fresh_standard_launch_bootstraps_and_validates_placeholder() {
        crate::config::Config::init();
        let (_dir, hcom_dir, _test_home, _guard) = isolated_test_env();
        let db = HcomDb::open_raw(&hcom_dir.join("test.db")).unwrap();
        db.init_db().unwrap();
        db.conn()
            .execute(
                "INSERT INTO instances
                 (name, tool, status, status_context, status_time, created_at, last_event_id)
                 VALUES ('nova', 'claude', 'inactive', 'new', 0, 0, 0)",
                [],
            )
            .unwrap();
        db.set_process_binding("process-fresh", "", "nova").unwrap();

        let transcript = hcom_dir.join("fresh-start.jsonl");
        std::fs::write(&transcript, "").unwrap();
        let mut env = std::collections::HashMap::new();
        env.insert("HCOM_PROCESS_ID".to_string(), "process-fresh".to_string());
        env.insert("HCOM_LAUNCHED".to_string(), "1".to_string());
        env.insert(
            "HCOM_DIR".to_string(),
            hcom_dir.to_string_lossy().to_string(),
        );
        let ctx = HcomContext::from_env(&env, PathBuf::from("/tmp"));
        let raw = serde_json::json!({
            "source": "startup",
            "session_id": "sess-fresh",
            "transcript_path": transcript.to_string_lossy(),
        });

        let _ = handle_sessionstart(&db, &ctx, "sess-fresh", transcript.to_str(), &raw);

        assert_eq!(
            db.get_session_binding("sess-fresh").unwrap().as_deref(),
            Some("nova")
        );
        assert_eq!(
            db.get_validated_claude_session_owner("sess-fresh")
                .unwrap()
                .as_deref(),
            Some("nova")
        );
        assert_eq!(
            db.get_process_binding_full("process-fresh").unwrap(),
            Some((Some("sess-fresh".to_string()), "nova".to_string()))
        );
    }

    #[test]
    #[serial]
    fn launch_blocked_placeholder_binds_on_sessionstart() {
        crate::config::Config::init();
        let (_dir, hcom_dir, _test_home, _guard) = isolated_test_env();
        let db = HcomDb::open_raw(&hcom_dir.join("test.db")).unwrap();
        db.init_db().unwrap();
        db.conn()
            .execute(
                "INSERT INTO instances
                 (name, tool, status, status_context, status_time, created_at, last_event_id)
                 VALUES ('nova', 'claude', 'blocked', 'launch_blocked', 0, 0, 0)",
                [],
            )
            .unwrap();
        db.set_process_binding("process-blocked", "", "nova")
            .unwrap();

        let transcript = hcom_dir.join("launch-blocked-start.jsonl");
        std::fs::write(&transcript, "").unwrap();
        let mut env = std::collections::HashMap::new();
        env.insert("HCOM_PROCESS_ID".to_string(), "process-blocked".to_string());
        env.insert("HCOM_LAUNCHED".to_string(), "1".to_string());
        env.insert(
            "HCOM_DIR".to_string(),
            hcom_dir.to_string_lossy().to_string(),
        );
        let ctx = HcomContext::from_env(&env, PathBuf::from("/tmp"));
        let raw = serde_json::json!({
            "source": "startup",
            "session_id": "sess-blocked",
            "transcript_path": transcript.to_string_lossy(),
        });

        let _ = handle_sessionstart(
            &db,
            &ctx,
            "sess-blocked",
            raw["transcript_path"].as_str(),
            &raw,
        );

        assert_eq!(
            db.get_session_binding("sess-blocked").unwrap().as_deref(),
            Some("nova")
        );
        assert_eq!(
            db.get_validated_claude_session_owner("sess-blocked")
                .unwrap()
                .as_deref(),
            Some("nova")
        );
    }

    #[test]
    #[serial]
    fn delivery_gate_on_booting_launch_still_binds_on_sessionstart() {
        crate::config::Config::init();
        let (_dir, hcom_dir, _test_home, _guard) = isolated_test_env();
        let db = HcomDb::open_raw(&hcom_dir.join("test.db")).unwrap();
        db.init_db().unwrap();
        // A gate status written while Claude was still booting replaced "start".
        db.conn()
            .execute(
                "INSERT INTO instances
                 (name, tool, status, status_context, status_time, created_at, last_event_id)
                 VALUES ('nova', 'claude', 'listening', 'tui:mod-unavailable', 0, 0, 0)",
                [],
            )
            .unwrap();
        db.set_process_binding("process-gated", "", "nova").unwrap();

        let transcript = hcom_dir.join("gated-start.jsonl");
        std::fs::write(&transcript, "").unwrap();
        let mut env = std::collections::HashMap::new();
        env.insert("HCOM_PROCESS_ID".to_string(), "process-gated".to_string());
        env.insert("HCOM_LAUNCHED".to_string(), "1".to_string());
        env.insert(
            "HCOM_DIR".to_string(),
            hcom_dir.to_string_lossy().to_string(),
        );
        let ctx = HcomContext::from_env(&env, PathBuf::from("/tmp"));
        let raw = serde_json::json!({
            "source": "startup",
            "session_id": "sess-gated",
            "transcript_path": transcript.to_string_lossy(),
        });

        let _ = handle_sessionstart(
            &db,
            &ctx,
            "sess-gated",
            raw["transcript_path"].as_str(),
            &raw,
        );

        assert_eq!(
            db.get_validated_claude_session_owner("sess-gated")
                .unwrap()
                .as_deref(),
            Some("nova")
        );
    }

    #[test]
    fn resumed_generation_with_fresh_process_binding_is_fresh() {
        let (_dir, db) = make_test_db();
        db.conn()
            .execute(
                "INSERT INTO instances
                 (name, session_id, tool, status, status_context, status_time, created_at, last_event_id)
                 VALUES ('nova', 'sess-resume', 'claude', 'pending', 'new', 0, 0, 0)",
                [],
            )
            .unwrap();
        db.set_process_binding("process-resume", "", "nova")
            .unwrap();

        assert!(is_fresh_claude_process_placeholder(
            &db,
            None,
            Some("nova"),
            Some("sess-resume"),
        ));
        assert!(!is_fresh_claude_process_placeholder(
            &db,
            None,
            Some("nova"),
            None,
        ));
    }

    #[test]
    #[serial]
    fn unknown_native_startup_without_process_row_is_rejected() {
        crate::config::Config::init();
        let (_dir, hcom_dir, _test_home, _guard) = isolated_test_env();
        let db = HcomDb::open_raw(&hcom_dir.join("test.db")).unwrap();
        db.init_db().unwrap();
        db.conn()
            .execute(
                "INSERT INTO instances
                 (name, session_id, tool, status, status_context, status_time, created_at, last_event_id)
                 VALUES ('niza', 'sess-old', 'claude', 'listening', 'start', 0, 0, 0)",
                [],
            )
            .unwrap();
        bind_validated_session(&db, "sess-old", "niza");

        let mut env = std::collections::HashMap::new();
        env.insert("HCOM_PROCESS_ID".to_string(), "process-gone".to_string());
        env.insert(
            "HCOM_DIR".to_string(),
            hcom_dir.to_string_lossy().to_string(),
        );
        let ctx = HcomContext::from_env(&env, PathBuf::from("/tmp"));
        let raw = serde_json::json!({
            "source": "startup",
            "session_id": "sess-ephemeral",
            "transcript_path": hcom_dir.join("missing.jsonl").to_string_lossy(),
        });

        let _ = handle_sessionstart(
            &db,
            &ctx,
            "sess-ephemeral",
            raw["transcript_path"].as_str(),
            &raw,
        );

        assert_eq!(db.get_session_binding("sess-ephemeral").unwrap(), None);
        assert_eq!(db.get_process_binding("process-gone").unwrap(), None);
        assert_eq!(
            db.get_instance_full("niza")
                .unwrap()
                .unwrap()
                .session_id
                .as_deref(),
            Some("sess-old")
        );
    }

    #[test]
    #[serial]
    fn switched_lineage_removes_process_only_stale_binding_without_blocking_unrelated_status() {
        crate::config::Config::init();
        let (_dir, hcom_dir, _test_home, _guard) = isolated_test_env();
        let db = HcomDb::open_raw(&hcom_dir.join("test.db")).unwrap();
        db.init_db().unwrap();
        db.conn()
            .execute(
                "INSERT INTO instances
                 (name, session_id, tool, status, status_context, status_time, created_at, last_event_id)
                 VALUES ('niza', 'sess-old', 'claude', 'listening', 'start', 0, 0, 0)",
                [],
            )
            .unwrap();
        bind_validated_session(&db, "sess-old", "niza");
        db.conn()
            .execute(
                "INSERT INTO instances
                 (name, tool, status, status_context, status_time, created_at, last_event_id)
                 VALUES ('stale', 'claude', 'inactive', 'exit:old', 0, 1, 0)",
                [],
            )
            .unwrap();
        db.set_process_binding("process-stale", "", "stale")
            .unwrap();

        let transcript = hcom_dir.join("stale-process-switch.jsonl");
        std::fs::write(
            &transcript,
            "{\"sessionId\":\"sess-new\",\"message\":{\"session_id\":\"sess-old\"}}\n",
        )
        .unwrap();
        let mut env = std::collections::HashMap::new();
        env.insert("HCOM_PROCESS_ID".to_string(), "process-stale".to_string());
        env.insert(
            "HCOM_DIR".to_string(),
            hcom_dir.to_string_lossy().to_string(),
        );
        let ctx = HcomContext::from_env(&env, PathBuf::from("/tmp"));
        let raw = serde_json::json!({
            "source": "startup",
            "session_id": "sess-new",
            "transcript_path": transcript.to_string_lossy(),
        });

        let _ = handle_sessionstart(&db, &ctx, "sess-new", transcript.to_str(), &raw);

        assert_eq!(db.get_process_binding("process-stale").unwrap(), None);
        assert_eq!(
            db.get_instance_full("stale")
                .unwrap()
                .unwrap()
                .status_context,
            "exit:old"
        );
        assert_eq!(
            db.get_session_binding("sess-new").unwrap().as_deref(),
            Some("niza")
        );
    }

    #[test]
    fn native_switch_or_unbound_session_scans_lineage() {
        assert!(should_scan_sessionstart_lineage(
            false, "startup", true, false, false,
        ));
        assert!(should_scan_sessionstart_lineage(
            false, "clear", false, false, false,
        ));
    }

    #[test]
    fn settled_matching_session_skips_lineage_scan() {
        assert!(!should_scan_sessionstart_lineage(
            false, "clear", true, true, false,
        ));
    }

    #[test]
    fn inherited_fork_flag_cannot_override_native_switch_session_id() {
        let (dir, db) = make_test_db();
        db.conn()
            .execute(
                "INSERT INTO instances
                 (name, session_id, tool, status, status_context, status_time, created_at)
                 VALUES ('lava', 'sess-lava', 'claude', 'listening', 'start', 0, 0)",
                [],
            )
            .unwrap();
        db.set_session_binding("sess-lava", "lava").unwrap();
        db.set_process_binding("process-restored", "sess-lava", "lava")
            .unwrap();
        let env_file = dir
            .path()
            .join(".claude/session-env/12345678-1234-1234-1234-123456789012/hook-1.sh");
        let mut env = std::collections::HashMap::new();
        env.insert("HCOM_IS_FORK".to_string(), "1".to_string());
        env.insert(
            "HCOM_PROCESS_ID".to_string(),
            "process-restored".to_string(),
        );
        env.insert(
            "CLAUDE_ENV_FILE".to_string(),
            env_file.to_string_lossy().to_string(),
        );
        let ctx = HcomContext::from_env(&env, PathBuf::from("/tmp"));
        let raw = serde_json::json!({
            "source": "startup",
            "session_id": "87654321-4321-4321-4321-210987654321"
        });

        assert!(!should_use_fork_env_session_id(&db, &ctx, &raw));
        assert_eq!(
            get_real_session_id(&raw, ctx.claude_env_file.as_deref(), false),
            "87654321-4321-4321-4321-210987654321"
        );
    }

    #[test]
    fn fresh_fork_placeholder_may_use_env_file_session_id() {
        let (dir, db) = make_test_db();
        db.conn()
            .execute(
                "INSERT INTO instances
                 (name, tool, status, status_context, status_time, created_at)
                 VALUES ('kolo', 'claude', 'inactive', 'new', 0, 0)",
                [],
            )
            .unwrap();
        db.set_process_binding("process-fork", "", "kolo").unwrap();
        let env_file = dir
            .path()
            .join(".claude/session-env/12345678-1234-1234-1234-123456789012/hook-1.sh");
        let mut env = std::collections::HashMap::new();
        env.insert("HCOM_IS_FORK".to_string(), "1".to_string());
        env.insert("HCOM_PROCESS_ID".to_string(), "process-fork".to_string());
        env.insert(
            "CLAUDE_ENV_FILE".to_string(),
            env_file.to_string_lossy().to_string(),
        );
        let ctx = HcomContext::from_env(&env, PathBuf::from("/tmp"));
        let raw = serde_json::json!({
            "source": "startup",
            "session_id": "parent-session"
        });

        assert!(should_use_fork_env_session_id(&db, &ctx, &raw));
        assert_eq!(
            get_real_session_id(&raw, ctx.claude_env_file.as_deref(), true),
            "12345678-1234-1234-1234-123456789012"
        );
    }

    #[test]
    fn test_get_real_session_id_normal() {
        let raw = serde_json::json!({"session": {"session_id": "abc-123"}});
        assert_eq!(get_real_session_id(&raw, None, false), "abc-123");
    }

    #[test]
    fn test_get_real_session_id_fork() {
        crate::config::Config::init(); // log_info needs Config
        let raw = serde_json::json!({"session": {"session_id": "old-parent-id"}});
        let env_file =
            "/home/user/.claude/session-env/12345678-1234-1234-1234-123456789012/hook-1.sh";
        assert_eq!(
            get_real_session_id(&raw, Some(env_file), true),
            "12345678-1234-1234-1234-123456789012"
        );
    }

    #[test]
    fn test_get_real_session_id_non_fork_ignores_env() {
        let raw = serde_json::json!({"session": {"session_id": "correct-id"}});
        let env_file = "/home/user/.claude/session-env/wrong-id-from-env-file-path/hook-1.sh";
        // is_fork=false, so env_file should be ignored
        assert_eq!(
            get_real_session_id(&raw, Some(env_file), false),
            "correct-id"
        );
    }

    #[test]
    fn test_subagent_start_with_agent_id() {
        let raw = serde_json::json!({"agent_id": "agent-uuid-123"});
        let result = build_subagent_start_output(&raw, "nova");
        assert!(result.is_some());
        let output = result.unwrap();
        let ctx = output["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap();
        assert!(ctx.contains("agent-uuid-123"));
        assert!(ctx.contains("nova"));
    }

    #[test]
    fn test_subagent_start_no_agent_id() {
        let raw = serde_json::json!({});
        assert!(build_subagent_start_output(&raw, "nova").is_none());
    }

    #[test]
    fn test_subagent_start_empty_agent_id() {
        let raw = serde_json::json!({"agent_id": ""});
        assert!(build_subagent_start_output(&raw, "nova").is_none());
    }

    #[test]
    fn test_posttooluse_delivery_commits_after_output_write() {
        let (_dir, db) = make_delivery_test_db();
        let (output, ack) = get_posttooluse_messages(&db, "nova").unwrap();
        let system_message = output["systemMessage"].as_str().unwrap();
        assert!(system_message.contains("luna"));
        assert!(system_message.contains("nova"));
        assert!(system_message.contains("hello"));
        let ctx = output["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap();
        assert!(ctx.contains("luna"));
        assert!(ctx.contains("hello"));

        assert_eq!(delivery_cursor(&db), 0);
        let stdout = serde_json::to_string(&output).unwrap();
        let mut writer = Vec::new();
        write_hook_output(&db, &mut writer, &stdout, Some(&ack)).unwrap();

        assert_eq!(writer, stdout.as_bytes());
        assert_eq!(delivery_cursor(&db), ack.last_event_id);
    }

    #[test]
    fn test_posttooluse_delivery_write_failure_keeps_message_unread() {
        let (_dir, db) = make_delivery_test_db();
        let (output, ack) = get_posttooluse_messages(&db, "nova").unwrap();
        let stdout = serde_json::to_string(&output).unwrap();

        let error = write_hook_output(&db, &mut FailingWriter, &stdout, Some(&ack)).unwrap_err();

        assert_eq!(error.kind(), std::io::ErrorKind::BrokenPipe);
        assert_eq!(delivery_cursor(&db), 0);
        assert_eq!(db.get_unread_messages("nova").len(), 1);
    }

    #[test]
    fn test_combine_posttooluse_single() {
        let output = serde_json::json!({
            "systemMessage": "test msg",
            "hookSpecificOutput": {
                "hookEventName": "PostToolUse",
                "additionalContext": "context1",
            }
        });
        let combined = combine_posttooluse_outputs(std::slice::from_ref(&output));
        assert_eq!(combined, output);
    }

    #[test]
    fn test_combine_posttooluse_multiple() {
        let o1 = serde_json::json!({
            "systemMessage": "msg1",
            "hookSpecificOutput": {
                "hookEventName": "PostToolUse",
                "additionalContext": "ctx1",
            }
        });
        let o2 = serde_json::json!({
            "systemMessage": "msg2",
            "hookSpecificOutput": {
                "hookEventName": "PostToolUse",
                "additionalContext": "ctx2",
            }
        });
        let combined = combine_posttooluse_outputs(&[o1, o2]);
        assert_eq!(
            combined["hookSpecificOutput"]["additionalContext"],
            "ctx1\n\n---\n\nctx2"
        );
        assert_eq!(combined["systemMessage"], "msg1 + msg2");
    }

    #[test]
    #[serial]
    fn passive_markers_cannot_adopt_pending_identity() {
        crate::config::Config::init();
        let (_dir, _guard, db) = make_isolated_delivery_test_db();
        let ctx = make_ctx();
        for tool in ["claude", "codex", "gemini"] {
            db.conn()
                .execute(
                    "UPDATE instances SET session_id = NULL, tool = ? WHERE name = 'nova'",
                    [tool],
                )
                .unwrap();
            for command in ["ps -eo pid,command", "hcom transcript nova", "hcom start"] {
                let transcript = _dir.path().join("passive.jsonl");
                std::fs::write(&transcript, "[hcom:nova]").unwrap();
                let mut payload = HookPayload::from_claude(serde_json::json!({
                    "session_id": "unjoined-session",
                    "transcript_path": transcript,
                    "tool_name": "Bash",
                    "tool_input": {"command": command},
                    "tool_response": {"stdout": "[hcom:nova]"}
                }));
                let (code, stdout, ack, _) = route_claude_hook(&db, &ctx, HOOK_POST, &mut payload);
                assert_eq!(code, 0);
                assert!(stdout.is_empty());
                assert!(ack.is_none());
                assert!(
                    db.get_session_binding("unjoined-session")
                        .unwrap()
                        .is_none()
                );
                let row = db.get_instance_full("nova").unwrap().unwrap();
                assert!(row.session_id.is_none());
                assert_eq!(row.tool, tool);
                assert_eq!(delivery_cursor(&db), 0);
                assert_eq!(db.get_unread_messages("nova").len(), 1);
            }
        }
    }

    #[test]
    fn test_is_hcom_hook_command() {
        assert!(is_hcom_hook_command(
            r#"& 'C:\Program Files\hcom.exe' claude-sessionstart"#
        ));
        assert!(is_hcom_hook_command(r#""C:/dev/hcom.exe" post"#));
        assert!(!is_hcom_hook_command("other-hcom.exe post"));
        assert!(!is_hcom_hook_command(
            r#"echo "hcom.exe claude-sessionstart""#
        ));
        assert!(is_hcom_hook_command("${HCOM} sessionstart"));
        assert!(is_hcom_hook_command("${HCOM} post"));
        assert!(is_hcom_hook_command("hcom sessionstart"));
        assert!(is_hcom_hook_command("hcom post"));
        assert!(is_hcom_hook_command("uvx hcom claude-notify"));
        assert!(!is_hcom_hook_command("echo hello"));
        assert!(!is_hcom_hook_command(""));
    }

    #[test]
    fn test_is_hcom_hook_command_legacy() {
        assert!(is_hcom_hook_command("HCOM_ACTIVE=1 hcom.py sessionstart"));
        assert!(is_hcom_hook_command("sh -c 'hcom something'"));
    }

    #[test]
    fn test_build_hook_entry_uses_exec_form() {
        let hook = build_hook_entry("poll");
        let mut argv = vec![hook["command"].as_str().unwrap().to_string()];
        argv.extend(
            hook["args"]
                .as_array()
                .unwrap()
                .iter()
                .map(|arg| arg.as_str().unwrap().to_string()),
        );
        let mut expected = crate::runtime_env::get_hcom_prefix();
        expected.push("poll".to_string());
        assert_eq!(argv, expected);
    }

    #[test]
    fn test_remove_hcom_hooks_empty() {
        let mut settings = serde_json::json!({});
        assert!(!remove_hcom_hooks_from_settings(&mut settings));
    }

    #[test]
    fn test_remove_hcom_hooks_no_hooks_section() {
        let mut settings = serde_json::json!({"env": {"FOO": "bar"}});
        assert!(!remove_hcom_hooks_from_settings(&mut settings));
    }

    #[test]
    fn test_remove_hcom_hooks_with_hcom() {
        let mut settings = serde_json::json!({
            "hooks": {
                "SessionStart": [{
                    "hooks": [{
                        "type": "command",
                        "command": "${HCOM} sessionstart"
                    }]
                }]
            },
            "env": {"HCOM": "hcom"},
        });
        assert!(remove_hcom_hooks_from_settings(&mut settings));
        // SessionStart should be removed entirely
        assert!(settings["hooks"].get("SessionStart").is_none());
        // HCOM env should be removed
        assert!(settings.get("env").is_none());
    }

    #[test]
    fn test_remove_hcom_hooks_preserves_non_hcom() {
        let mut settings = serde_json::json!({
            "hooks": {
                "PostToolUse": [{
                    "hooks": [
                        {"type": "command", "command": "${HCOM} post"},
                        {"type": "command", "command": "echo custom hook"},
                    ]
                }]
            }
        });
        assert!(remove_hcom_hooks_from_settings(&mut settings));
        // Matcher should be preserved with only the custom hook
        let matchers = settings["hooks"]["PostToolUse"].as_array().unwrap();
        assert_eq!(matchers.len(), 1);
        let hooks = matchers[0]["hooks"].as_array().unwrap();
        assert_eq!(hooks.len(), 1);
        assert_eq!(hooks[0]["command"], "echo custom hook");
    }

    #[test]
    fn test_remove_hcom_permissions() {
        let mut settings = serde_json::json!({
            "hooks": {},
            "permissions": {
                "allow": [
                    "Bash(hcom send:*)",
                    "Bash(custom:*)",
                ]
            }
        });
        remove_hcom_hooks_from_settings(&mut settings);
        let allow = settings["permissions"]["allow"].as_array().unwrap();
        assert_eq!(allow.len(), 1);
        assert_eq!(allow[0], "Bash(custom:*)");
    }

    #[test]
    fn test_claude_hook_configs_count() {
        assert_eq!(CLAUDE_HOOK_CONFIGS.len(), 13);
        assert_eq!(CLAUDE_HOOK_TYPES.len(), 13);
        assert_eq!(CLAUDE_HOOK_COMMANDS.len(), 13);
    }

    #[test]
    fn test_format_claude_permission() {
        assert_eq!(
            format_claude_permission("hcom", "send"),
            "Bash(hcom send:*)"
        );
        assert_eq!(
            format_claude_permission("hcom", "--help"),
            "Bash(hcom --help)"
        );
        assert_eq!(
            format_claude_permission("uvx hcom", "list"),
            "Bash(uvx hcom list:*)"
        );
    }

    #[test]
    fn test_format_claude_powershell_permission() {
        assert_eq!(
            format_claude_powershell_permission("hcom", "send"),
            "PowerShell(hcom send:*)"
        );
        assert_eq!(
            format_claude_powershell_permission("hcom", "--help"),
            "PowerShell(hcom --help)"
        );
        assert_eq!(
            format_claude_powershell_permission("uvx hcom", "list"),
            "PowerShell(uvx hcom list:*)"
        );
    }

    #[test]
    fn test_build_claude_permissions() {
        let perms = build_claude_permissions();
        assert!(!perms.is_empty());
        // Both shell variants are installed for every safe command, plus the
        // three actor-prelude statements used only by Claude subagents.
        assert_eq!(perms.len(), SAFE_HCOM_COMMANDS.len() * 2 + 3);
        assert_eq!(
            perms.iter().filter(|p| p.starts_with("Bash(")).count(),
            SAFE_HCOM_COMMANDS.len() + 1
        );
        assert_eq!(
            perms
                .iter()
                .filter(|p| p.starts_with("PowerShell("))
                .count(),
            SAFE_HCOM_COMMANDS.len() + 2
        );
        assert!(
            perms
                .iter()
                .any(|p| { p == "Bash(export HCOM_CLAUDE_ACTOR=* HCOM_CLAUDE_ACTOR_SESSION=*)" })
        );
        // All should start with "Bash(" or "PowerShell("
        for p in &perms {
            assert!(
                p.starts_with("Bash(") || p.starts_with("PowerShell("),
                "bad permission: {}",
                p
            );
        }
    }

    #[test]
    fn test_build_all_claude_permission_patterns() {
        let patterns = build_all_claude_permission_patterns();
        // Both hcom prefixes and shell variants, plus actor-prelude cleanup.
        let expected = (SAFE_HCOM_COMMANDS.len() + LEGACY_HCOM_COMMANDS.len()) * 2 * 2 + 3 + 2;
        assert_eq!(patterns.len(), expected);
        assert!(patterns.iter().any(|p| p.contains("hcom send")));
        assert!(patterns.iter().any(|p| p == "PowerShell(hcom send:*)"));
        assert!(patterns.iter().any(|p| p == "PowerShell(uvx hcom send:*)"));
        assert!(patterns.iter().any(|p| p.contains("uvx hcom send")));
        // Legacy commands included for removal
        assert!(patterns.iter().any(|p| p.contains("hcom daemon")));
    }

    #[test]
    fn test_remove_hooks_from_nonexistent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nonexistent.json");
        assert!(!remove_hooks_at(&path).unwrap());
    }

    #[test]
    fn test_remove_hooks_from_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");

        let settings = serde_json::json!({
            "hooks": {
                "SessionStart": [{
                    "hooks": [{"type": "command", "command": "${HCOM} sessionstart"}]
                }]
            },
            "env": {"HCOM": "hcom"},
            "other_key": "preserved"
        });
        std::fs::write(&path, serde_json::to_string_pretty(&settings).unwrap()).unwrap();

        assert!(remove_hooks_at(&path).unwrap());

        // Verify hooks are gone but other_key preserved
        let content = std::fs::read_to_string(&path).unwrap();
        let result: Value = serde_json::from_str(&content).unwrap();
        assert!(result["hooks"].get("SessionStart").is_none());
        assert_eq!(result["other_key"], "preserved");
    }

    use crate::hooks::test_helpers::{EnvGuard, isolated_test_env};
    use serial_test::serial;

    fn claude_test_env() -> (tempfile::TempDir, PathBuf, PathBuf, EnvGuard) {
        let (dir, _hcom_dir, test_home, guard) = isolated_test_env();
        let settings_path = test_home.join(".claude").join("settings.json");
        (dir, test_home, settings_path, guard)
    }

    fn read_json(path: &Path) -> Value {
        let content = std::fs::read_to_string(path).unwrap();
        serde_json::from_str(&content).unwrap()
    }

    /// Independent verification: no hcom hooks in Claude settings JSON.
    fn independently_verify_no_hcom_hooks_claude(settings: &Value) -> Vec<String> {
        let mut violations = Vec::new();
        let hooks = match settings.get("hooks").and_then(|v| v.as_object()) {
            Some(h) => h,
            None => return violations,
        };
        let hcom_patterns = ["hcom", "HCOM", "${HCOM}"];
        for (hook_type, matchers_val) in hooks {
            let matchers = match matchers_val.as_array() {
                Some(a) => a,
                None => continue,
            };
            for (i, matcher) in matchers.iter().enumerate() {
                let hooks_arr = match matcher.get("hooks").and_then(|v| v.as_array()) {
                    Some(a) => a,
                    None => continue,
                };
                for (j, hook) in hooks_arr.iter().enumerate() {
                    let command = hook.get("command").and_then(|v| v.as_str()).unwrap_or("");
                    if hcom_patterns.iter().any(|p| command.contains(p)) {
                        violations.push(format!("{hook_type}[{i}].hooks[{j}]: command={command}"));
                    }
                }
            }
        }
        violations
    }

    /// Shell-form command older hcom wrote into settings.json.
    fn legacy_hook_command(cmd_suffix: &str) -> String {
        format!(
            "cmd=${{HCOM:-hcom}}; command -v \"${{cmd%% *}}\" >/dev/null 2>&1 && exec $cmd {cmd_suffix} || exit 0"
        )
    }

    /// Independent verification: expected hcom hooks present.
    fn independently_verify_hcom_hooks_present_claude(
        settings: &Value,
        expected: &[(&str, &str)], // (hook_type, command_substring)
    ) -> Vec<String> {
        let mut missing = Vec::new();
        let hooks = match settings.get("hooks").and_then(|v| v.as_object()) {
            Some(h) => h,
            None => {
                return expected
                    .iter()
                    .map(|(ht, _)| format!("{ht}: hooks dict missing"))
                    .collect();
            }
        };
        for &(hook_type, cmd_suffix) in expected {
            let expected_full = legacy_hook_command(cmd_suffix);
            let matchers = match hooks.get(hook_type).and_then(|v| v.as_array()) {
                Some(a) => a,
                None => {
                    missing.push(format!("{hook_type}: not present"));
                    continue;
                }
            };
            let mut found = false;
            for matcher in matchers {
                if let Some(hook_list) = matcher.get("hooks").and_then(|v| v.as_array()) {
                    for hook in hook_list {
                        if let Some(cmd) = hook.get("command").and_then(|v| v.as_str())
                            && cmd == expected_full
                        {
                            found = true;
                            break;
                        }
                    }
                }
                if found {
                    break;
                }
            }
            if !found {
                missing.push(format!(
                    "{hook_type}: expected exact command '{expected_full}', not found"
                ));
            }
        }
        missing
    }

    #[test]
    #[serial]
    fn test_remove_claude_only_removes_hcom() {
        let (_dir, _test_home, settings_path, _guard) = claude_test_env();

        std::fs::create_dir_all(settings_path.parent().unwrap()).unwrap();
        // Mixed hcom + user hooks in same type
        let settings = serde_json::json!({
            "hooks": {
                "PostToolUse": [{
                    "hooks": [
                        {"type": "command", "command": "${HCOM} post"},
                        {"type": "command", "command": "echo user hook", "name": "my-logger"},
                    ]
                }]
            }
        });
        std::fs::write(
            &settings_path,
            serde_json::to_string_pretty(&settings).unwrap(),
        )
        .unwrap();

        assert!(remove_hooks_at(&settings_path).unwrap());

        let updated = read_json(&settings_path);
        // User hook should remain
        let post_hooks = updated["hooks"]["PostToolUse"].as_array().unwrap();
        assert_eq!(post_hooks.len(), 1);
        let hooks_list = post_hooks[0]["hooks"].as_array().unwrap();
        assert_eq!(hooks_list.len(), 1);
        assert_eq!(hooks_list[0]["command"], "echo user hook");

        // No hcom hooks
        let violations = independently_verify_no_hcom_hooks_claude(&updated);
        assert!(violations.is_empty(), "hcom hooks remain: {violations:?}");

        drop(_guard);
    }

    #[test]
    #[serial]
    fn test_claude_legacy_remove_roundtrip() {
        let (_dir, _test_home, settings_path, _guard) = claude_test_env();

        std::fs::create_dir_all(settings_path.parent().unwrap()).unwrap();
        let user_settings = serde_json::json!({
            "env": {"MY_VAR": "test"},
            "permissions": {"deny": ["dangerous"]},
        });
        std::fs::write(
            &settings_path,
            serde_json::to_string_pretty(&user_settings).unwrap(),
        )
        .unwrap();

        // Plant a legacy install (same shape older hcom wrote).
        let mut legacy = user_settings.clone();
        merge_per_run_settings(&mut legacy, true).unwrap();
        for groups in legacy["hooks"].as_object_mut().unwrap().values_mut() {
            for group in groups.as_array_mut().unwrap() {
                for hook in group["hooks"].as_array_mut().unwrap() {
                    let suffix = hook["args"].as_array().unwrap().last().unwrap().clone();
                    *hook = serde_json::json!({
                        "type": "command",
                        "command": legacy_hook_command(suffix.as_str().unwrap()),
                    });
                }
            }
        }
        let env = legacy["env"].as_object_mut().unwrap();
        env.remove("CLAUDE_CODE_STOP_HOOK_BLOCK_CAP");
        env.insert("HCOM".into(), serde_json::json!("hcom"));
        std::fs::write(&settings_path, legacy.to_string()).unwrap();
        let after_setup = read_json(&settings_path);
        let expected = vec![
            ("PostToolUse", "post"),
            ("Stop", "poll"),
            ("PermissionRequest", "permission-request"),
            ("Notification", "notify"),
        ];
        let missing = independently_verify_hcom_hooks_present_claude(&after_setup, &expected);
        assert!(
            missing.is_empty(),
            "legacy install missing hooks: {missing:?}"
        );

        // Remove
        assert!(remove_hooks_at(&settings_path).unwrap());
        let after_remove = read_json(&settings_path);
        let violations = independently_verify_no_hcom_hooks_claude(&after_remove);
        assert!(
            violations.is_empty(),
            "after remove, hcom hooks still present: {violations:?}"
        );

        // User data preserved
        assert_eq!(after_remove["env"]["MY_VAR"], "test");
        assert_eq!(
            after_remove["permissions"]["deny"],
            serde_json::json!(["dangerous"])
        );
        assert!(after_remove["permissions"].get("allow").is_none());
        assert!(after_remove["env"].get("HCOM").is_none());

        drop(_guard);
    }

    #[test]
    fn test_remove_leaves_malformed_settings_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        std::fs::write(&path, "{broken").unwrap();
        assert!(remove_hooks_at(&path).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{broken");
    }

    #[test]
    fn test_remove_tolerates_odd_hooks_shapes_and_skips_noop_writes() {
        for hooks in [
            Value::Null,
            Value::String("string".into()),
            serde_json::json!([]),
            serde_json::json!({"PreToolUse": "not_a_list"}),
            serde_json::json!({"PreToolUse": [null, "string", 123]}),
            serde_json::json!({"PreToolUse": [{"matcher": "*", "hooks": "not_a_list"}]}),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("settings.json");
            let source = serde_json::json!({"hooks": hooks, "env": {"MY_VAR": "test"}}).to_string();
            std::fs::write(&path, &source).unwrap();
            remove_hooks_at(&path).unwrap();
            assert_eq!(std::fs::read_to_string(&path).unwrap(), source);
        }
    }

    // ---- Hook-actor routing (raw.agent_id is authoritative) ----
    //
    // These are dispatcher-level tests: they drive `route_claude_hook` itself
    // (the function `dispatch_claude_hook` calls after reading stdin), not the
    // individual handler functions, because the bug class here is a routing
    // bug — which branch a given hook payload falls into — not a bug inside
    // any one handler. They need `isolated_test_env()` because
    // `route_claude_hook` exercises real log::log_info call sites (spawn ownership,
    // sessionstart and lifecycle handlers), which resolve the hcom log path
    // through the global `Config`; without isolation that would touch the
    // real `~/.hcom` of whatever machine runs the test.

    /// Hook context of an hcom-launched Claude (per-run hooks always carry
    /// HCOM_PROCESS_ID). The process is unbound, so identity comes from the
    /// session binding each test sets up.
    fn make_ctx() -> HcomContext {
        let env = std::collections::HashMap::from([(
            "HCOM_PROCESS_ID".to_string(),
            "process-test".to_string(),
        )]);
        HcomContext::from_env(&env, PathBuf::from("/tmp"))
    }

    fn make_isolated_test_db() -> (tempfile::TempDir, EnvGuard, HcomDb) {
        let (dir, hcom_dir, _test_home, guard) = isolated_test_env();
        let db = HcomDb::open_raw(&hcom_dir.join("test.db")).unwrap();
        db.init_db().unwrap();
        (dir, guard, db)
    }

    /// Bind like a launched Claude: session plus `make_ctx`'s process token.
    fn bind_validated_session(db: &HcomDb, session_id: &str, instance_name: &str) {
        if db.get_process_binding("process-test").unwrap().is_none() {
            db.set_process_binding("process-test", session_id, instance_name)
                .unwrap();
        }
        db.set_session_binding(session_id, instance_name).unwrap();
        db.mark_claude_session_validated(session_id, instance_name)
            .unwrap();
    }

    #[test]
    #[serial]
    fn sessionstart_print_launch_signals_current_batch_ready_once() {
        let (_dir, _guard, db) = make_isolated_test_db();
        db.conn()
            .execute(
                "INSERT INTO instances (name, session_id, tool, status, status_context, created_at)
                 VALUES ('nova', 'sess-print', 'claude', 'inactive', 'new', 1)",
                [],
            )
            .unwrap();
        db.set_process_binding("print-process", "sess-print", "nova")
            .unwrap();
        bind_validated_session(&db, "sess-print", "nova");
        db.log_event(
            "life",
            "nova",
            &serde_json::json!({"action": "ready", "batch_id": "old"}),
        )
        .unwrap();
        db.log_event(
            "life",
            "launcher",
            &serde_json::json!({
                "action": "batch_launched", "batch_id": "print-batch",
                "launched": 1, "instances": ["nova"]
            }),
        )
        .unwrap();

        struct BatchEnv(Option<std::ffi::OsString>);
        impl Drop for BatchEnv {
            fn drop(&mut self) {
                // SAFETY: this test is serialized and holds EnvGuard.
                unsafe {
                    match &self.0 {
                        Some(value) => std::env::set_var("HCOM_LAUNCH_BATCH_ID", value),
                        None => std::env::remove_var("HCOM_LAUNCH_BATCH_ID"),
                    }
                }
            }
        }
        let _batch_env = BatchEnv(std::env::var_os("HCOM_LAUNCH_BATCH_ID"));
        // SAFETY: this test is serialized and BatchEnv restores the variable.
        unsafe { std::env::set_var("HCOM_LAUNCH_BATCH_ID", "print-batch") };
        let env = std::collections::HashMap::from([
            ("HCOM_LAUNCHED".into(), "1".into()),
            ("HCOM_PROCESS_ID".into(), "print-process".into()),
            ("HCOM_LAUNCH_BATCH_ID".into(), "print-batch".into()),
        ]);
        let mut ctx = HcomContext::from_env(&env, PathBuf::from("/tmp"));
        let raw = serde_json::json!({"source": "startup"});

        // A PTY launch still waits for the delivery loop's readiness gate.
        ctx.is_pty_mode = true;
        let (_, stdout) = handle_sessionstart(&db, &ctx, "sess-print", None, &raw);
        assert!(!stdout.is_empty());
        assert!(!common::launch_reached_ready(&db, "nova", "print-batch"));

        ctx.is_pty_mode = false;
        // Missing identity/bootstrap must not claim readiness.
        assert!(handle_sessionstart(&db, &ctx, "", None, &raw).1.is_empty());
        assert!(!common::launch_reached_ready(&db, "nova", "print-batch"));

        for source in ["startup", "resume", "compact"] {
            let (_, stdout) = handle_sessionstart(
                &db,
                &ctx,
                "sess-print",
                None,
                &serde_json::json!({"source": source}),
            );
            assert!(!stdout.is_empty());
        }
        let ready_count: i64 = db
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM events WHERE type = 'life'
             AND json_extract(data, '$.action') = 'ready'
             AND json_extract(data, '$.batch_id') = 'print-batch'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(ready_count, 1);
        let result = crate::core::launch_status::wait_for_launch(&db, None, Some("print-batch"), 0);
        assert_eq!(
            result.status,
            crate::core::launch_status::LaunchStatus::Ready
        );
        assert_eq!(result.ready, Some(1));
    }

    #[test]
    #[serial]
    fn test_root_bash_pretooluse_does_not_inject_actor_capability() {
        crate::config::Config::init();
        let (_dir, _guard, db) = make_isolated_test_db();
        db.conn()
            .execute(
                "INSERT INTO instances
                 (name, session_id, tool, status, status_time, last_seen, created_at)
                 VALUES ('nova', 'sess-1', 'claude', 'active', 0, 0, 0)",
                [],
            )
            .unwrap();

        let raw = serde_json::json!({
            "session_id": "sess-1",
            "tool_name": "Bash",
            "tool_use_id": "toolu-1",
            "tool_input": {"command": "hcom list"},
        });
        let payload = HookPayload::from_claude(raw);
        let (_, stdout) = handle_pretooluse(&db, &payload, "nova", "sess-1", None);
        assert!(
            stdout.is_empty(),
            "root command must remain byte-for-byte intact"
        );
        let capabilities: i64 = db
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM claude_actor_capabilities",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(capabilities, 0);
    }

    #[test]
    fn test_hcom_command_detection_biases_toward_instrumentation() {
        for command in [
            "hcom list",
            "PATH=/tmp/bin hcom list",
            "echo ready && hcom send @nova -- hi",
            "printf data | hcom events",
            "/opt/hcom/bin/hcom list | head",
            "uvx hcom list",
            "$HCOM list",
            "${HCOM} list",
            "timeout 5 hcom list",
            "bash -c 'hcom list'",
            "echo hcom list",
            "printf 'run hcom list later'",
            "rg hcom src",
        ] {
            assert!(
                visibly_invokes_hcom(command),
                "expected hcom token to trigger instrumentation: {command}"
            );
        }

        for command in [
            "git status",
            "./script-containing-hcom-in-its-name",
            "echo hcommunication",
            "rg hook-comms src",
            "node tool.js",
        ] {
            assert!(
                !visibly_invokes_hcom(command),
                "non-hcom token must not trigger instrumentation: {command}"
            );
        }
    }

    #[test]
    #[serial]
    fn test_subagent_non_hcom_shell_command_is_not_modified() {
        crate::config::Config::init();
        let (_dir, _guard, db) = make_isolated_test_db();
        db.conn()
            .execute(
                "INSERT INTO instances
                 (name, session_id, tool, status, status_time, last_seen, created_at)
                 VALUES ('nova', 'sess-1', 'claude', 'active', 0, 0, 0)",
                [],
            )
            .unwrap();
        db.conn()
            .execute(
                "INSERT INTO instances
                 (name, parent_session_id, parent_name, agent_id, tool, status,
                  status_time, last_seen, created_at)
                 VALUES ('nova_task_1', 'sess-1', 'nova', 'agent-1', 'claude',
                         'active', 0, 0, 0)",
                [],
            )
            .unwrap();

        let raw = serde_json::json!({
            "session_id": "sess-1",
            "agent_id": "agent-1",
            "tool_name": "Bash",
            "tool_use_id": "toolu-ordinary",
            "tool_input": {"command": "node -e 'console.log(42)'"},
        });
        let payload = HookPayload::from_claude(raw);
        let (_, stdout) =
            handle_pretooluse(&db, &payload, "nova_task_1", "sess-1", Some("agent-1"));
        assert!(
            stdout.is_empty(),
            "non-hcom command must remain byte-for-byte untouched"
        );
        let capabilities: i64 = db
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM claude_actor_capabilities",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(capabilities, 0);
    }

    #[test]
    #[serial]
    fn test_subagent_bash_pretooluse_injects_stable_actor_capability_and_failure_revokes_it() {
        crate::config::Config::init();
        let (_dir, _guard, db) = make_isolated_test_db();
        db.conn()
            .execute(
                "INSERT INTO instances
                 (name, session_id, tool, status, status_time, last_seen, created_at)
                 VALUES ('nova', 'sess-1', 'claude', 'active', 0, 0, 0)",
                [],
            )
            .unwrap();
        db.conn()
            .execute(
                "INSERT INTO instances
                 (name, parent_session_id, parent_name, agent_id, tool, status,
                  status_time, last_seen, created_at)
                 VALUES ('nova_task_1', 'sess-1', 'nova', 'agent-1', 'claude',
                         'active', 0, 0, 0)",
                [],
            )
            .unwrap();

        let raw = serde_json::json!({
            "session_id": "sess-1",
            "agent_id": "agent-1",
            "tool_name": "Bash",
            "tool_use_id": "toolu-1",
            "tool_input": {"command": "hcom list | head"},
        });
        let payload = HookPayload::from_claude(raw);
        let (_, first) = handle_pretooluse(&db, &payload, "nova_task_1", "sess-1", Some("agent-1"));
        let (_, second) =
            handle_pretooluse(&db, &payload, "nova_task_1", "sess-1", Some("agent-1"));
        assert_eq!(
            first, second,
            "duplicate hook delivery must reuse one token"
        );

        let output: Value = serde_json::from_str(&first).unwrap();
        let command = output["hookSpecificOutput"]["updatedInput"]["command"]
            .as_str()
            .unwrap();
        let prefix = format!("export {}=", crate::claude_actor::ENV_VAR);
        assert!(command.starts_with(&prefix));
        assert!(command.contains(&format!("{}=sess-1", crate::claude_actor::SESSION_ENV_VAR)));
        assert!(command.ends_with("\nhcom list | head"));
        let token = command
            .strip_prefix(&prefix)
            .unwrap()
            .split_whitespace()
            .next()
            .unwrap();
        assert_eq!(
            db.resolve_claude_actor_capability(token, "sess-1").unwrap(),
            Some("nova_task_1".to_string())
        );

        let failure_raw = serde_json::json!({
            "session_id": "sess-1",
            "agent_id": "agent-1",
            "tool_name": "Bash",
            "tool_use_id": "toolu-1",
            "tool_input": {"command": "hcom list | head"},
            "error": "failed",
        });
        let failure = HookPayload::from_claude(failure_raw);
        handle_tool_failure(&db, &failure, "nova_task_1", "sess-1", Some("agent-1"));
        assert_eq!(
            db.resolve_claude_actor_capability(token, "sess-1").unwrap(),
            None
        );
    }

    #[test]
    #[serial]
    fn test_powershell_pretooluse_injects_and_revokes_actor_capability() {
        crate::config::Config::init();
        let (_dir, _guard, db) = make_isolated_test_db();
        db.conn()
            .execute(
                "INSERT INTO instances
                 (name, session_id, tool, status, status_time, last_seen, created_at)
                 VALUES ('nova', 'sess-1', 'claude', 'active', 0, 0, 0)",
                [],
            )
            .unwrap();
        db.conn()
            .execute(
                "INSERT INTO instances
                 (name, parent_session_id, parent_name, agent_id, tool, status,
                  status_time, last_seen, created_at)
                 VALUES ('nova_task_1', 'sess-1', 'nova', 'agent-1', 'claude',
                         'active', 0, 0, 0)",
                [],
            )
            .unwrap();

        let raw = serde_json::json!({
            "session_id": "sess-1",
            "agent_id": "agent-1",
            "tool_name": "PowerShell",
            "tool_use_id": "toolu-ps-1",
            "tool_input": {"command": "hcom list"},
        });
        let payload = HookPayload::from_claude(raw);
        let (_, stdout) =
            handle_pretooluse(&db, &payload, "nova_task_1", "sess-1", Some("agent-1"));
        let output: Value = serde_json::from_str(&stdout).unwrap();
        let command = output["hookSpecificOutput"]["updatedInput"]["command"]
            .as_str()
            .unwrap();
        let prefix = format!("$env:{} = '", crate::claude_actor::ENV_VAR);
        assert!(command.starts_with(&prefix));
        assert!(command.contains(&format!(
            "$env:{} = 'sess-1'",
            crate::claude_actor::SESSION_ENV_VAR
        )));
        assert!(command.ends_with("\nhcom list"));
        let token = command
            .strip_prefix(&prefix)
            .unwrap()
            .split('\'')
            .next()
            .unwrap();
        assert_eq!(
            db.resolve_claude_actor_capability(token, "sess-1").unwrap(),
            Some("nova_task_1".to_string())
        );

        let failure_raw = serde_json::json!({
            "session_id": "sess-1",
            "agent_id": "agent-1",
            "tool_name": "PowerShell",
            "tool_use_id": "toolu-ps-1",
            "tool_input": {"command": "hcom list"},
            "error": "failed",
        });
        let failure = HookPayload::from_claude(failure_raw);
        handle_tool_failure(&db, &failure, "nova_task_1", "sess-1", Some("agent-1"));
        assert_eq!(
            db.resolve_claude_actor_capability(token, "sess-1").unwrap(),
            None
        );
    }

    #[test]
    #[serial]
    fn context_window_follows_the_main_agent_and_survives_a_context_refresh() {
        crate::config::Config::init();
        let (_dir, _guard, db) = make_isolated_test_db();
        db.conn()
            .execute(
                "INSERT INTO instances
                 (name, session_id, tool, status, status_time, last_seen, created_at)
                 VALUES ('nova', 'sess-1', 'claude', 'active', 0, 0, 0)",
                [],
            )
            .unwrap();
        bind_validated_session(&db, "sess-1", "nova");
        insert_subagent_row(&db, "nova_task_1", "sub-agent-1", "nova", "sess-1");
        let after_hook = |extra: Value| {
            let mut raw = serde_json::json!({
                "session_id": "sess-1", "tool_name": "Edit", "tool_input": {},
            });
            raw.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            let mut payload = HookPayload::from_claude(raw);
            let _ = route_claude_hook(&db, &make_ctx(), HOOK_PRE, &mut payload);
            db.get_instance_full("nova")
                .unwrap()
                .unwrap()
                .context_window()
        };
        let window =
            |size: u64| serde_json::json!({"context_window": {"context_window_size": size}});

        assert_eq!(after_hook(serde_json::json!({})), None);
        assert_eq!(after_hook(window(200_000)), Some(200_000));
        let mut subagent = window(1_000);
        subagent["agent_id"] = "sub-agent-1".into();
        assert_eq!(
            after_hook(subagent),
            Some(200_000),
            "a subagent's own model"
        );
        assert_eq!(after_hook(window(1_000_000)), Some(1_000_000));

        crate::instance_binding::capture_and_store_launch_context(&db, "nova");
        assert_eq!(after_hook(serde_json::json!({})), Some(1_000_000));
    }

    #[test]
    #[serial]
    fn test_agent_pretooluse_updates_status_without_creating_child_state() {
        crate::config::Config::init();
        let (_dir, _guard, db) = make_isolated_test_db();
        db.conn()
            .execute(
                "INSERT INTO instances
                 (name, session_id, tool, status, status_time, last_seen, created_at)
                 VALUES ('nova', 'sess-1', 'claude', 'active', 0, 0, 0)",
                [],
            )
            .unwrap();
        bind_validated_session(&db, "sess-1", "nova");

        let raw = serde_json::json!({
            "session_id": "sess-1",
            "prompt_id": "prompt-1",
            "tool_name": "Agent",
            "tool_input": {"prompt": "do work"},
        });
        let mut payload = HookPayload::from_claude(raw);
        let _ = route_claude_hook(&db, &make_ctx(), HOOK_PRE, &mut payload);

        let child_count: i64 = db
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM instances WHERE parent_name IS NOT NULL",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            child_count, 0,
            "PreToolUse alone must not create child lifecycle state"
        );
        let root = db.get_instance_full("nova").unwrap().unwrap();
        assert_eq!(root.status, ST_ACTIVE);
        assert_eq!(root.status_context, "tool:Agent");
    }

    #[test]
    #[serial]
    fn test_stale_child_remains_addressable_and_subagent_start_revives_same_row() {
        crate::config::Config::init();
        let (_dir, _guard, db) = make_isolated_test_db();
        db.conn()
            .execute(
                "INSERT INTO instances
                 (name, session_id, tool, status, status_time, last_seen,
                  subagent_timeout, created_at)
                 VALUES ('nova', 'sess-1', 'claude', 'active', 0, 0, 1, 0)",
                [],
            )
            .unwrap();
        db.conn()
            .execute(
                "INSERT INTO instances
                 (name, parent_session_id, parent_name, agent_id, tool, status,
                  status_context, status_time, last_seen, created_at)
                 VALUES ('nova_task_1', 'sess-1', 'nova', 'agent-1', 'claude',
                         'active', 'tool:Bash', 1, 1, 0)",
                [],
            )
            .unwrap();
        bind_validated_session(&db, "sess-1", "nova");

        mark_stale_subagents(&db, "sess-1");
        let stale = db.get_instance_full("nova_task_1").unwrap().unwrap();
        assert_eq!(stale.status_context, "subagent:stale");

        let token = db
            .issue_claude_actor_capability("sess-1", "tool-1", Some("agent-1"), "nova_task_1")
            .unwrap();
        assert_eq!(
            db.resolve_claude_actor_capability(&token, "sess-1")
                .unwrap(),
            Some("nova_task_1".to_string()),
            "display staleness must not affect verified actor identity"
        );

        let revived = ensure_subagent_row(&db, "nova", "sess-1", "agent-1", "task").unwrap();
        assert_eq!(revived, "nova_task_1");
        let revived_row = db.get_instance_full(&revived).unwrap().unwrap();
        assert_eq!(revived_row.status_context, "subagent:dormant");
        assert!(revived_row.last_seen > 1);
    }

    /// Same fixture as `make_delivery_test_db` (instance 'nova' + a pending
    /// broadcast message from 'luna'), but under `isolated_test_env()` so
    /// dispatcher-level tests that log are safe to run.
    fn make_isolated_delivery_test_db() -> (tempfile::TempDir, EnvGuard, HcomDb) {
        let (dir, guard, db) = make_isolated_test_db();
        db.conn()
            .execute(
                "INSERT INTO instances (name, session_id, tool, status, status_context, status_time, created_at, last_event_id)
                 VALUES ('nova', 'sess-1', 'claude', 'listening', 'start', 0, 0, 0)",
                [],
            )
            .unwrap();
        db.conn()
            .execute(
                "INSERT INTO events (type, timestamp, instance, data)
                 VALUES ('message', '2026-01-01T00:00:00Z', 'luna', '{\"from\":\"luna\",\"text\":\"hello\",\"scope\":\"broadcast\"}')",
                [],
            )
            .unwrap();
        (dir, guard, db)
    }

    /// `root_session_id` matches what real `ensure_subagent_row`-created rows
    /// carry as `parent_session_id` — always the true root session_id — so
    /// fixtures built with this helper look the same as a real row would.
    fn insert_subagent_row(
        db: &HcomDb,
        name: &str,
        agent_id: &str,
        parent_name: &str,
        root_session_id: &str,
    ) {
        db.conn()
            .execute(
                "INSERT INTO instances (name, tool, status, status_context, status_time, created_at, last_event_id, agent_id, parent_name, parent_session_id)
                 VALUES (?, 'claude', 'active', 'subagent', 0, 0, 0, ?, ?, ?)",
                rusqlite::params![name, agent_id, parent_name, root_session_id],
            )
            .unwrap();
    }

    #[test]
    #[serial]
    fn test_first_resumed_pty_wake_combines_bootstrap_and_pending_delivery() {
        crate::config::Config::init();
        let (dir, _guard, db) = make_isolated_delivery_test_db();
        let mut env = std::collections::HashMap::new();
        env.insert("HCOM_LAUNCHED".to_string(), "1".to_string());
        env.insert("HCOM_PTY_MODE".to_string(), "1".to_string());
        env.insert(
            "HCOM_DIR".to_string(),
            dir.path().join(".hcom").to_string_lossy().into_owned(),
        );
        let ctx = HcomContext::from_env(&env, dir.path().to_path_buf());
        let payload = HookPayload::from_claude(serde_json::json!({
            "session_id": "sess-1",
            "prompt": "<hcom>",
        }));
        let instance = db.get_instance_full("nova").unwrap().unwrap();
        assert_eq!(instance.name_announced, 0);

        let (exit_code, stdout, ack) = handle_userpromptsubmit(
            &db,
            &ctx,
            &payload,
            "nova",
            &serde_json::Map::new(),
            &instance,
        );

        assert_eq!(exit_code, 0);
        assert!(
            stdout.contains("hello"),
            "pending message missing: {stdout}"
        );
        assert!(
            stdout.contains("--name nova"),
            "bootstrap identity missing: {stdout}"
        );
        let ack = ack.expect("pending message must be acknowledged with the combined output");
        assert_eq!(delivery_cursor(&db), 0, "ack must remain deferred");
        common::commit_delivery_ack(&db, &ack);
        assert!(delivery_cursor(&db) > 0);
        assert_eq!(
            db.get_instance_full("nova")
                .unwrap()
                .unwrap()
                .name_announced,
            1
        );
    }

    #[test]
    #[serial]
    fn test_userpromptsubmit_only_blocks_an_exact_bare_wake_when_nothing_is_pending() {
        crate::config::Config::init();
        let (_dir, _guard, db) = make_isolated_test_db();
        db.conn()
            .execute(
                "INSERT INTO instances (name, session_id, tool, status, status_context, status_time, created_at, last_event_id, name_announced)
                 VALUES ('nova', 'sess-1', 'claude', 'listening', 'start', 0, 0, 0, 1)",
                [],
            )
            .unwrap();
        let ctx = make_ctx();
        let instance = db.get_instance_full("nova").unwrap().unwrap();

        for prompt in ["ordinary user prompt", "<hcom> user draft"] {
            let payload = HookPayload::from_claude(serde_json::json!({ "prompt": prompt }));
            let (_code, stdout, ack) = handle_userpromptsubmit(
                &db,
                &ctx,
                &payload,
                "nova",
                &serde_json::Map::new(),
                &instance,
            );
            assert!(stdout.is_empty(), "prompt must pass through: {prompt}");
            assert!(ack.is_none());
        }

        let payload = HookPayload::from_claude(serde_json::json!({ "prompt": " \n<hcom>\t" }));
        let (_code, stdout, ack) = handle_userpromptsubmit(
            &db,
            &ctx,
            &payload,
            "nova",
            &serde_json::Map::new(),
            &instance,
        );
        let output: Value = serde_json::from_str(&stdout).unwrap();
        assert_eq!(output["decision"], "block");
        assert_eq!(output["suppressOriginalPrompt"], true);
        assert!(
            output["reason"]
                .as_str()
                .unwrap()
                .contains("Nothing is pending")
        );
        assert!(ack.is_none());
    }

    /// Hook context of a PTY-launched Claude whose name is already announced.
    fn make_pty_ctx() -> HcomContext {
        let env = std::collections::HashMap::from([
            ("HCOM_PROCESS_ID".to_string(), "process-test".to_string()),
            ("HCOM_PTY_MODE".to_string(), "1".to_string()),
        ]);
        HcomContext::from_env(&env, PathBuf::from("/tmp"))
    }

    fn insert_broadcast_from_luna(db: &HcomDb, text: &str) {
        let data = serde_json::json!({"from": "luna", "text": text, "scope": "broadcast"});
        db.conn()
            .execute(
                "INSERT INTO events (type, timestamp, instance, data)
                 VALUES ('message', '2026-01-01T00:00:00Z', 'luna', ?)",
                [data.to_string()],
            )
            .unwrap();
    }

    /// Claude's screen sitting at an empty, settled prompt.
    fn idle_prompt_delivery_state() -> crate::delivery::DeliveryState {
        let settled = Instant::now()
            .checked_sub(std::time::Duration::from_secs(30))
            .unwrap();
        let screen = crate::delivery::ScreenState {
            ready: true,
            prompt_empty: true,
            input_text: Some(String::new()),
            last_user_input: settled,
            last_output: settled,
            ..Default::default()
        };
        crate::delivery::DeliveryState {
            screen: std::sync::Arc::new(std::sync::RwLock::new(screen)),
            grok_acp: None,
            launch_phase_active: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            inject_port: 0,
            user_activity_cooldown_ms: 3000,
        }
    }

    fn userpromptsubmit_wake(db: &HcomDb, ctx: &HcomContext) -> (i32, String, Option<DeliveryAck>) {
        userpromptsubmit_prompt(db, ctx, "<hcom>")
    }

    fn userpromptsubmit_prompt(
        db: &HcomDb,
        ctx: &HcomContext,
        prompt: &str,
    ) -> (i32, String, Option<DeliveryAck>) {
        let payload = HookPayload::from_claude(serde_json::json!({
            "session_id": "sess-1",
            "prompt": prompt,
        }));
        let instance = db.get_instance_full("nova").unwrap().unwrap();
        handle_userpromptsubmit(
            db,
            ctx,
            &payload,
            "nova",
            &serde_json::Map::new(),
            &instance,
        )
    }

    /// Regression: the PTY typed `<hcom>` just as a
    /// background task's notification started a turn, so Claude queued it.
    /// That turn's hook delivered the batch, and the queued wake came in right
    /// after Stop with nothing pending. Blocking it left the row `active`, so
    /// no turn ran, no Stop followed, and the PTY gate held every later message
    /// at `not_idle` (4.5 minutes, 10 unread, until a manual wake).
    #[test]
    #[serial]
    fn test_blocked_bare_wake_stays_idle_so_the_next_message_wakes_it() {
        crate::config::Config::init();
        let (_dir, _guard, db) = make_isolated_test_db();
        db.conn()
            .execute(
                "INSERT INTO instances (name, session_id, tool, status, status_context, status_time, created_at, last_event_id, name_announced)
                 VALUES ('nova', 'sess-1', 'claude', 'active', 'tool:Bash', 0, 0, 0, 1)",
                [],
            )
            .unwrap();
        let ctx = make_pty_ctx();

        // The turn ends.
        let instance = db.get_instance_full("nova").unwrap().unwrap();
        handle_poll(&db, &ctx, "nova", &instance);
        assert!(db.is_idle("nova"));

        // The leftover wake is blocked, and the row stays as Stop left it.
        let (_code, stdout, ack) = userpromptsubmit_wake(&db, &ctx);
        let output: Value = serde_json::from_str(&stdout).unwrap();
        assert_eq!(output["decision"], "block");
        assert!(ack.is_none());
        assert_eq!(
            db.get_status("nova").unwrap(),
            Some((ST_LISTENING.to_string(), String::new()))
        );

        // A new message: the PTY gate must let a wake through.
        insert_broadcast_from_luna(&db, "turn 6");
        assert!(db.has_pending("nova"));
        let gate = crate::delivery::evaluate_gate(
            &crate::delivery::ToolConfig::claude(),
            &idle_prompt_delivery_state(),
            db.is_idle("nova"),
        );
        assert!(gate.safe, "PTY gate held the wake: {}", gate.reason);

        // That wake delivers the message.
        let (_code, stdout, ack) = userpromptsubmit_wake(&db, &ctx);
        assert!(stdout.contains("turn 6"), "message not delivered: {stdout}");
        common::commit_delivery_ack(&db, &ack.expect("delivery must be acknowledged"));
        assert!(!db.has_pending("nova"));
    }

    /// Claude's screen once it has put a blocked `<hcom>` back into its input
    /// box, under a typical footer, published the way the PTY proxy does it.
    fn leftover_wake_delivery_state(inject_port: u16) -> crate::delivery::DeliveryState {
        let patterns: Vec<String> = crate::tool::Tool::Claude
            .ready_patterns()
            .iter()
            .map(|p| p.to_string())
            .collect();
        let mut screen =
            crate::pty::screen::ScreenTracker::new_with_instance(24, 80, &patterns, None);
        let border = "\u{2500}".repeat(80);
        screen.process(
            format!(
                "{border}\r\n\u{276F} <hcom>\r\n{border}\r\n  \u{23F5}\u{23F5} bypass permissions on \u{B7} 1 shell, 1 monitor \u{B7} \u{2190} 1 agent\r\n"
            )
            .as_bytes(),
        );
        let input_text = screen.get_input_box_text("claude");
        assert_eq!(input_text.as_deref(), Some("<hcom>"));
        let settled = Instant::now()
            .checked_sub(std::time::Duration::from_secs(30))
            .unwrap();
        crate::delivery::DeliveryState {
            screen: std::sync::Arc::new(std::sync::RwLock::new(crate::delivery::ScreenState {
                ready: screen.is_ready(),
                prompt_empty: screen.is_prompt_empty("claude"),
                input_text,
                leftover_wake: screen.is_claude_leftover_wake(),
                last_user_input: settled,
                last_output: settled,
                ..Default::default()
            })),
            grok_acp: None,
            launch_phase_active: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            inject_port,
            user_activity_cooldown_ms: 3000,
        }
    }

    /// Stands in for Claude Code on the PTY: records every write the delivery
    /// loop makes, types text into the box, and on Enter submits the box to
    /// the real UserPromptSubmit hook. Returns the writes, the hook's output,
    /// and whether anything was still pending right after the delivery.
    fn spawn_fake_claude(
        listener: std::net::TcpListener,
        screen: std::sync::Arc<std::sync::RwLock<crate::delivery::ScreenState>>,
        db_path: PathBuf,
        running: std::sync::Arc<std::sync::atomic::AtomicBool>,
        notify_port: u16,
    ) -> std::thread::JoinHandle<(Vec<String>, String, bool)> {
        use std::io::Read;
        std::thread::spawn(move || {
            let db = HcomDb::open_raw(&db_path).unwrap();
            let ctx = make_pty_ctx();
            listener.set_nonblocking(true).unwrap();
            let mut writes = Vec::new();
            let mut delivered = String::new();
            let mut pending_after = true;
            let deadline = Instant::now() + std::time::Duration::from_secs(20);
            while delivered.is_empty() && Instant::now() < deadline {
                let mut stream = match listener.accept() {
                    Ok((stream, _)) => stream,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(std::time::Duration::from_millis(10));
                        continue;
                    }
                    Err(e) => panic!("fake Claude accept failed: {e}"),
                };
                stream.set_nonblocking(false).unwrap();
                let mut bytes = String::new();
                stream.read_to_string(&mut bytes).unwrap();
                writes.push(bytes.clone());
                let mut s = screen.write().unwrap();
                let in_box = s.input_text.clone().unwrap_or_default();
                if bytes == "\r" {
                    // Enter clears the box and submits what it held.
                    s.input_text = Some(String::new());
                    s.prompt_empty = true;
                    s.leftover_wake = false;
                    drop(s);
                    let (_code, stdout, ack) = userpromptsubmit_prompt(&db, &ctx, &in_box);
                    if let Some(ack) = ack {
                        common::commit_delivery_ack(&db, &ack);
                    }
                    pending_after = db.has_pending("nova");
                    delivered = stdout;
                } else {
                    // Typed text lands beside whatever the box held.
                    s.input_text = Some(in_box + &bytes);
                    s.prompt_empty = false;
                    s.leftover_wake = false;
                }
            }
            running.store(false, std::sync::atomic::Ordering::Release);
            let _ = std::net::TcpStream::connect(("127.0.0.1", notify_port));
            (writes, delivered, pending_after)
        })
    }

    /// Regression: with the blocked bare wake kept idle (previous test),
    /// Claude still put the blocked `<hcom>` back into its input
    /// box. The next message woke the PTY loop, but the gate read hcom's own
    /// trigger as a user draft: "Gate blocked: prompt_has_text" for 90 s,
    /// nothing typed, until an outside monitor started a turn. Replays Stop,
    /// the blocked wake, the token left in the box and a new message, then
    /// runs the real delivery loop against a fake Claude.
    #[test]
    #[serial]
    fn test_leftover_wake_in_the_prompt_is_submitted_with_enter_alone() {
        crate::config::Config::init();
        let (dir, _guard, mut db) = make_isolated_test_db();
        db.conn()
            .execute(
                "INSERT INTO instances (name, session_id, tool, status, status_context, status_time, created_at, last_event_id, name_announced)
                 VALUES ('nova', 'sess-1', 'claude', 'active', 'tool:Bash', 0, 0, 0, 1)",
                [],
            )
            .unwrap();
        // The loop resolves its name through this process's binding, if any.
        if let Some(process_id) = crate::config::Config::get().process_id {
            db.set_process_binding(&process_id, "sess-1", "nova")
                .unwrap();
        }
        let ctx = make_pty_ctx();

        // The turn ends, then a bare wake with nothing pending is blocked.
        let instance = db.get_instance_full("nova").unwrap().unwrap();
        handle_poll(&db, &ctx, "nova", &instance);
        let (_code, stdout, ack) = userpromptsubmit_wake(&db, &ctx);
        let output: Value = serde_json::from_str(&stdout).unwrap();
        assert_eq!(output["decision"], "block");
        assert!(ack.is_none());
        assert!(db.is_idle("nova"));

        // Claude puts the blocked prompt back into its box. (`ready` is false
        // under this footer whatever the box holds; Claude does not gate on it.)
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let state = leftover_wake_delivery_state(listener.local_addr().unwrap().port());
        {
            let screen = state.screen.read().unwrap();
            assert!(!screen.prompt_empty && screen.leftover_wake && !screen.ready);
        }

        // A message arrives; the gate submits the leftover instead of guarding it.
        insert_broadcast_from_luna(&db, "turn 7");
        assert!(db.has_pending("nova"));
        let config = crate::delivery::ToolConfig::claude();
        let gate = crate::delivery::evaluate_gate(&config, &state, db.is_idle("nova"));
        assert!(
            gate.submits_leftover(),
            "gate held the wake: {}",
            gate.reason
        );

        // The PTY loop presses Enter on it, and the hook delivers the message.
        let notify = crate::notify::NotifyServer::new().unwrap();
        let running = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
        let fake_claude = spawn_fake_claude(
            listener,
            state.screen.clone(),
            dir.path().join(".hcom").join("test.db"),
            running.clone(),
            notify.port(),
        );
        crate::delivery::run_delivery_loop(
            running, &mut db, &notify, &state, "nova", &config, None, None, None,
        );
        let (writes, delivered, pending_after) = fake_claude.join().unwrap();

        assert_eq!(writes, ["\r"], "the loop must press Enter alone");
        assert!(delivered.contains("turn 7"), "not delivered: {delivered}");
        assert!(!pending_after);
    }

    /// Claude also fires UserPromptSubmit for a prompt queued during a turn.
    /// Blocking a bare wake there must not mark the busy agent idle.
    #[test]
    #[serial]
    fn test_blocked_bare_wake_mid_turn_keeps_the_turn_active() {
        crate::config::Config::init();
        let (_dir, _guard, db) = make_isolated_test_db();
        db.conn()
            .execute(
                "INSERT INTO instances (name, session_id, tool, status, status_context, status_time, created_at, last_event_id, name_announced)
                 VALUES ('nova', 'sess-1', 'claude', 'active', 'tool:Bash', 0, 0, 0, 1)",
                [],
            )
            .unwrap();

        let (_code, stdout, ack) = userpromptsubmit_wake(&db, &make_pty_ctx());

        let output: Value = serde_json::from_str(&stdout).unwrap();
        assert_eq!(output["decision"], "block");
        assert!(ack.is_none());
        assert_eq!(
            db.get_status("nova").unwrap(),
            Some((ST_ACTIVE.to_string(), "tool:Bash".to_string()))
        );
    }

    /// Property: a subagent-context hook whose row *does* resolve, but which
    /// doesn't match any actionable branch (e.g. an ordinary Edit tool call),
    /// stays a silent no-op rather than falling through to parent handling.
    #[test]
    #[serial]
    fn test_subagent_hook_unrelated_tool_stays_silent() {
        crate::config::Config::init();
        let (_dir, _guard, db) = make_isolated_test_db();
        db.conn()
            .execute(
                "INSERT INTO instances (name, session_id, tool, status, status_context, status_time, created_at, last_event_id)
                 VALUES ('nova', 'sess-1', 'claude', 'listening', 'start', 0, 0, 0)",
                [],
            )
            .unwrap();
        bind_validated_session(&db, "sess-1", "nova");
        insert_subagent_row(&db, "nova_task_1", "sub-agent-1", "nova", "sess-1");

        let raw = serde_json::json!({
            "session_id": "sess-1",
            "agent_id": "sub-agent-1",
            "tool_name": "Edit",
            "tool_input": {"file_path": "/tmp/x"},
        });
        let mut payload = HookPayload::from_claude(raw);
        let ctx = make_ctx();
        let (exit_code, stdout, ack, _timing) =
            route_claude_hook(&db, &ctx, HOOK_POST, &mut payload);

        assert_eq!(exit_code, 0);
        assert!(stdout.is_empty());
        assert!(ack.is_none());
    }

    /// Property: stopping a nested native parent must recursively tear down its
    /// own children. Native subagent rows carry session_id=NULL and inherit the
    /// root session as parent_session_id, so the session-keyed teardown cascade
    /// never links a nested parent to its children — only parent_name does.
    /// Without the parent_name cascade, stopping parent A would delete A while
    /// its child B stayed alive, reparented to a reusable name.
    #[test]
    #[serial]
    fn test_stop_nested_parent_cascades_to_children() {
        crate::config::Config::init();
        let (_dir, _guard, db) = make_isolated_test_db();
        db.conn()
            .execute(
                "INSERT INTO instances (name, session_id, tool, status, status_context, status_time, created_at, last_event_id)
                 VALUES ('nova', 'sess-1', 'claude', 'listening', 'start', 0, 0, 0)",
                [],
            )
            .unwrap();
        bind_validated_session(&db, "sess-1", "nova");
        // A is a native subagent of root nova; B is a native subagent of A.
        // Both share the root session as parent_session_id and have no session
        // of their own (session_id=NULL, as insert_subagent_row leaves it).
        insert_subagent_row(&db, "nova_a_1", "agent-a", "nova", "sess-1");
        insert_subagent_row(&db, "nova_a_1_b_1", "agent-b", "nova_a_1", "sess-1");

        crate::hooks::stop_instance(&db, "nova_a_1", "test", "task_completed");

        assert!(
            db.get_instance_by_agent_id("agent-a").unwrap().is_none(),
            "nested parent A must be torn down"
        );
        assert!(
            db.get_instance_by_agent_id("agent-b").unwrap().is_none(),
            "child B must be cascaded, not orphaned with parent_name=A"
        );
        assert!(
            db.get_instance_full("nova").unwrap().is_some(),
            "the still-live root must not be touched"
        );
    }

    /// Conflicting structured identity must fail closed before
    /// UserPromptSubmit prepares or acknowledges any pending queue.
    #[test]
    #[serial]
    fn test_ambiguous_userpromptsubmit_does_not_consume_messages() {
        crate::config::Config::init();
        let (_dir, hcom_dir, _test_home, _guard) = isolated_test_env();
        let db = HcomDb::open_raw(&hcom_dir.join("test.db")).unwrap();
        db.init_db().unwrap();
        db.conn()
            .execute(
                "INSERT INTO instances
                 (name, session_id, transcript_path, tool, status, status_context, status_time, created_at, last_event_id)
                 VALUES
                 ('niza', 'sess-original', '/tmp/niza.jsonl', 'claude', 'listening', 'start', 0, 0, 0),
                 ('lava', 'sess-poisoned', '/tmp/lava.jsonl', 'claude', 'listening', 'start', 0, 0, 0)",
                [],
            )
            .unwrap();
        bind_validated_session(&db, "sess-original", "niza");
        db.set_session_binding("sess-poisoned", "lava").unwrap();
        db.set_process_binding("process-restored", "sess-original", "niza")
            .unwrap();
        db.conn()
            .execute(
                r#"INSERT INTO events (type, timestamp, instance, data)
                 VALUES ('message', '2026-01-01T00:00:00Z', 'sender',
                         '{"from":"sender","text":"secret","scope":"broadcast"}')"#,
                [],
            )
            .unwrap();

        let transcript = hcom_dir.join("poisoned.jsonl");
        std::fs::write(
            &transcript,
            "{\"message\":{\"session_id\":\"sess-original\"}}\n",
        )
        .unwrap();
        let mut env = std::collections::HashMap::new();
        env.insert(
            "HCOM_DIR".to_string(),
            hcom_dir.to_string_lossy().to_string(),
        );
        env.insert("CLAUDECODE".to_string(), "1".to_string());
        env.insert(
            "HCOM_PROCESS_ID".to_string(),
            "process-restored".to_string(),
        );
        env.insert("HCOM_PTY_MODE".to_string(), "1".to_string());
        let ctx = HcomContext::from_env(&env, PathBuf::from("/tmp"));
        let raw = serde_json::json!({
            "session_id": "sess-poisoned",
            "transcript_path": transcript,
            "prompt": "<hcom>"
        });
        let mut payload = HookPayload::from_claude(raw);

        let (exit_code, stdout, ack, timing) =
            route_claude_hook(&db, &ctx, HOOK_USERPROMPTSUBMIT, &mut payload);

        assert_eq!(exit_code, 0);
        let output: Value = serde_json::from_str(&stdout).unwrap();
        assert_eq!(output["decision"], "block");
        assert_eq!(output["suppressOriginalPrompt"], true);
        assert!(
            output["reason"]
                .as_str()
                .unwrap()
                .contains("could not prepare delivery context")
        );
        assert!(ack.is_none());
        assert_eq!(timing.result, Some("no_instance"));
        assert_eq!(db.get_cursor("niza"), 0);
        assert_eq!(db.get_cursor("lava"), 0);
        assert_eq!(
            db.get_instance_full("niza").unwrap().unwrap().status,
            ST_LISTENING
        );
        assert_eq!(
            db.get_instance_full("lava").unwrap().unwrap().status,
            ST_LISTENING
        );
    }

    /// Property: PostToolUse for the Agent/Task tool fires with
    /// `tool_response.status == "async_launched"` when Claude merely
    /// dispatched the call to the background (default since Claude Code
    /// 2.1.198) — this is not completion, so it must not deliver a
    /// "Subagents have finished" summary and must not advance the delivery
    /// cursor. Foreground completion is covered separately by
    /// `test_task_posttooluse_foreground_completed_delivers`.
    #[test]
    #[serial]
    fn test_task_posttooluse_async_launch_skips_delivery() {
        crate::config::Config::init();
        let (_dir, _guard, db) = make_isolated_delivery_test_db();
        bind_validated_session(&db, "sess-1", "nova");
        let ctx = make_ctx();

        let raw_async = serde_json::json!({
            "session_id": "sess-1",
            "tool_name": "Agent",
            "tool_response": {"status": "async_launched"},
        });
        let mut payload_async = HookPayload::from_claude(raw_async);
        let (_exit_code, stdout_async, ack_async, _timing) =
            route_claude_hook(&db, &ctx, HOOK_POST, &mut payload_async);
        assert!(
            stdout_async.is_empty(),
            "async_launched must not be treated as Task completion, got: {stdout_async}"
        );
        assert!(ack_async.is_none());
        assert_eq!(
            delivery_cursor(&db),
            0,
            "async_launched must not advance the delivery cursor"
        );
    }

    /// Property: a foreground (synchronous, non-backgrounded) Agent/Task
    /// PostToolUse — no `async_launched` status — is a genuine completion and
    /// must deliver freeze-period messages normally. Independent of the
    /// async_launched test above: this is not "the same call, later", it's
    /// the separately-exercised foreground path.
    #[test]
    #[serial]
    fn test_task_posttooluse_foreground_completed_delivers() {
        crate::config::Config::init();
        let (_dir, _guard, db) = make_isolated_delivery_test_db();
        bind_validated_session(&db, "sess-1", "nova");
        let ctx = make_ctx();

        let raw_done = serde_json::json!({
            "session_id": "sess-1",
            "tool_name": "Agent",
            "tool_response": {"status": "completed"},
        });
        let mut payload_done = HookPayload::from_claude(raw_done);
        let (_exit_code, stdout_done, _ack, _timing) =
            route_claude_hook(&db, &ctx, HOOK_POST, &mut payload_done);
        assert!(
            stdout_done.contains("hello"),
            "a foreground Task completion must deliver freeze messages, got: {stdout_done}"
        );
        assert!(delivery_cursor(&db) > 0);
    }

    /// Property: Bash PostToolUse delivery uses Claude's verified `agent_id`,
    /// never a caller-controlled `--name` embedded in the command text.
    #[test]
    #[serial]
    fn test_subagent_bash_post_routes_verified_actor_not_command_name() {
        crate::config::Config::init();
        let (_dir, _guard, db) = make_isolated_test_db();
        db.conn()
            .execute(
                "INSERT INTO instances (name, session_id, tool, status, status_context, status_time, created_at, last_event_id)
                 VALUES ('nova', 'sess-1', 'claude', 'listening', 'start', 0, 0, 0)",
                [],
            )
            .unwrap();
        bind_validated_session(&db, "sess-1", "nova");
        insert_subagent_row(&db, "nova_task_1", "agent-a", "nova", "sess-1");
        insert_subagent_row(&db, "nova_task_2", "agent-b", "nova", "sess-1");
        // A direct mention pending for subagent B's inbox only.
        db.conn()
            .execute(
                "INSERT INTO events (type, timestamp, instance, data)
                 VALUES ('message', '2026-01-01T00:00:00Z', 'luna', '{\"from\":\"luna\",\"text\":\"secret for b\",\"scope\":\"mentions\",\"mentions\":[\"nova_task_2\"]}')",
                [],
            )
            .unwrap();
        let ctx = make_ctx();

        // Hook fires inside subagent A's own context (agent_id=agent-a), while
        // the command text names B. Hook delivery must still use A.
        let raw_spoof = serde_json::json!({
            "session_id": "sess-1",
            "agent_id": "agent-a",
            "tool_name": "Bash",
            "tool_input": {"command": "hcom send --name agent-b -- hi"},
        });
        let mut payload_spoof = HookPayload::from_claude(raw_spoof);
        let (exit_code, stdout, ack, _timing) =
            route_claude_hook(&db, &ctx, HOOK_POST, &mut payload_spoof);
        assert_eq!(exit_code, 0);
        assert!(
            stdout.is_empty(),
            "verified actor A must not receive actor B's inbox, got: {stdout}"
        );
        assert!(ack.is_none());

        // Actor B receives B's message regardless of command parsing.
        let raw_ok = serde_json::json!({
            "session_id": "sess-1",
            "agent_id": "agent-b",
            "tool_name": "Bash",
            "tool_input": {"command": "hcom send --name agent-b -- hi"},
        });
        let mut payload_ok = HookPayload::from_claude(raw_ok);
        let (_exit_code, stdout_ok, ack_ok, _timing) =
            route_claude_hook(&db, &ctx, HOOK_POST, &mut payload_ok);
        assert!(
            stdout_ok.contains("secret for b"),
            "verified actor B must receive its own inbox, got: {stdout_ok}"
        );
        assert!(ack_ok.is_some());
    }

    /// Property: every Claude subagent carries `agent_id` on its hooks
    /// regardless of whether its root ever ran `hcom start` — that's a
    /// property of Claude's hook schema, not of hcom participation.
    /// SubagentStart must stay a silent no-op (no `hcom start --name ...`
    /// hint and no allocated row) when the shared
    /// session_id has no hcom root binding at all.
    #[test]
    #[serial]
    fn test_subagent_start_nonparticipant_root_stays_silent() {
        crate::config::Config::init();
        let (_dir, _guard, db) = make_isolated_test_db();
        // No session binding: "sess-1" is not an hcom participant.

        let raw = serde_json::json!({
            "session_id": "sess-1",
            "agent_id": "child-1",
            "agent_type": "general",
        });
        let mut payload = HookPayload::from_claude(raw);
        let ctx = make_ctx();
        let (exit_code, stdout, ack, _timing) =
            route_claude_hook(&db, &ctx, HOOK_SUBAGENT_START, &mut payload);

        assert_eq!(exit_code, 0);
        assert!(
            stdout.is_empty(),
            "nonparticipant SubagentStart must not inject an hcom hint, got: {stdout}"
        );
        assert!(ack.is_none());
        assert!(
            db.get_instance_by_agent_id("child-1").unwrap().is_none(),
            "nonparticipant SubagentStart must not allocate an instances row"
        );
    }

    #[test]
    #[serial]
    fn test_nonparticipant_child_hcom_is_denied_but_other_shell_is_silent() {
        crate::config::Config::init();
        let (_dir, _guard, db) = make_isolated_test_db();
        let ctx = make_ctx();

        let hcom_raw = serde_json::json!({
            "session_id": "sess-1",
            "agent_id": "child-1",
            "tool_name": "Bash",
            "tool_use_id": "tool-hcom",
            "tool_input": {"command": "hcom start"},
        });
        let mut hcom_payload = HookPayload::from_claude(hcom_raw);
        let (exit_code, stdout, ack, _timing) =
            route_claude_hook(&db, &ctx, HOOK_PRE, &mut hcom_payload);
        assert_eq!(exit_code, 0);
        assert!(ack.is_none());
        let output: Value = serde_json::from_str(&stdout).unwrap();
        assert_eq!(output["hookSpecificOutput"]["permissionDecision"], "deny");
        assert!(
            output["hookSpecificOutput"]["permissionDecisionReason"]
                .as_str()
                .unwrap()
                .contains("parent Claude session")
        );

        let ordinary_raw = serde_json::json!({
            "session_id": "sess-1",
            "agent_id": "child-1",
            "tool_name": "Bash",
            "tool_use_id": "tool-ordinary",
            "tool_input": {"command": "git status"},
        });
        let mut ordinary_payload = HookPayload::from_claude(ordinary_raw);
        let (exit_code, stdout, ack, _timing) =
            route_claude_hook(&db, &ctx, HOOK_PRE, &mut ordinary_payload);
        assert_eq!(exit_code, 0);
        assert!(stdout.is_empty());
        assert!(ack.is_none());
    }

    #[test]
    #[serial]
    fn test_unknown_child_hcom_is_denied_instead_of_acting_as_root() {
        crate::config::Config::init();
        let (_dir, _guard, db) = make_isolated_test_db();
        db.conn()
            .execute(
                "INSERT INTO instances (name, session_id, tool, status, status_time, created_at)
                 VALUES ('nova', 'sess-1', 'claude', 'active', 0, 0)",
                [],
            )
            .unwrap();
        bind_validated_session(&db, "sess-1", "nova");

        let raw = serde_json::json!({
            "session_id": "sess-1",
            "agent_id": "never-started",
            "tool_name": "Bash",
            "tool_use_id": "tool-hcom",
            "tool_input": {"command": "hcom send @luna -- hi"},
        });
        let mut payload = HookPayload::from_claude(raw);
        let (_, stdout, _, _) = route_claude_hook(&db, &make_ctx(), HOOK_PRE, &mut payload);
        let output: Value = serde_json::from_str(&stdout).unwrap();
        assert_eq!(output["hookSpecificOutput"]["permissionDecision"], "deny");
    }

    #[test]
    fn test_only_agent_free_background_tasks_prove_children_finished() {
        let stop = |tasks: Value| serde_json::json!({"background_tasks": tasks});
        assert!(no_children_can_run(&stop(serde_json::json!([]))));
        assert!(no_children_can_run(&stop(
            serde_json::json!([{"type": "shell"}, {"type": "monitor"}])
        )));
        assert!(!no_children_can_run(&stop(
            serde_json::json!([{"type": "workflow"}])
        )));
        assert!(!no_children_can_run(&stop(
            serde_json::json!([{"type": "subagent"}])
        )));
        assert!(!no_children_can_run(&stop(
            serde_json::json!([{"type": "something new"}])
        )));
        // No registry snapshot proves nothing.
        assert!(!no_children_can_run(&serde_json::json!({})));
    }

    #[test]
    #[serial]
    fn test_root_stop_reaps_children_only_when_none_can_run() {
        crate::config::Config::init();
        let (_dir, _guard, db) = make_isolated_test_db();
        db.conn()
            .execute_batch(
                "INSERT INTO instances (name, session_id, tool, status, status_time, created_at)
                 VALUES ('nova', 'sess-1', 'claude', 'active', 0, 0);
                 INSERT INTO instances (name, parent_session_id, parent_name, agent_id, tool,
                                        status, status_context, status_time, created_at)
                 VALUES ('nova_task_1', 'sess-1', 'nova', 'a1', 'claude', 'inactive',
                         'subagent:stale', 0, 0),
                        ('nova_task_2', 'sess-1', 'nova', 'a2', 'claude', 'active',
                         'tool:Bash', 0, 0);",
            )
            .unwrap();
        let children = |db: &HcomDb| -> i64 {
            db.conn()
                .query_row(
                    "SELECT COUNT(*) FROM instances WHERE parent_session_id = 'sess-1'",
                    [],
                    |row| row.get(0),
                )
                .unwrap()
        };

        reap_finished_subagents(
            &db,
            "sess-1",
            &serde_json::json!({"background_tasks": [{"type": "workflow"}]}),
        );
        assert_eq!(children(&db), 2, "a running workflow may own these rows");

        reap_finished_subagents(&db, "sess-1", &serde_json::json!({"background_tasks": []}));
        assert_eq!(children(&db), 0);
        assert!(db.get_instance_full("nova").unwrap().is_some());
    }

    /// Property: a SubagentStart with no `prompt_id` field at all (Claude
    /// Code < 2.1.196, where this correlation doesn't exist on the wire)
    /// must still attach to root — the pre-2.1.196 legacy behavior, not
    /// nested-spawn support.
    #[test]
    #[serial]
    fn test_subagent_start_without_prompt_id_uses_legacy_root_attribution() {
        crate::config::Config::init();
        let (_dir, _guard, db) = make_isolated_test_db();
        db.conn()
            .execute(
                "INSERT INTO instances (name, session_id, tool, status, status_context, status_time, created_at, last_event_id)
                 VALUES ('nova', 'sess-1', 'claude', 'listening', 'start', 0, 0, 0)",
                [],
            )
            .unwrap();
        bind_validated_session(&db, "sess-1", "nova");

        let raw = serde_json::json!({
            "session_id": "sess-1",
            "agent_id": "agent-legacy",
            "agent_type": "general",
        });
        let mut payload = HookPayload::from_claude(raw);
        let ctx = make_ctx();
        let _ = route_claude_hook(&db, &ctx, HOOK_SUBAGENT_START, &mut payload);

        let name = db
            .get_instance_by_agent_id("agent-legacy")
            .unwrap()
            .unwrap();
        let row = db.get_instance_full(&name).unwrap().unwrap();
        assert_eq!(row.parent_name.as_deref(), Some("nova"));
    }

    /// Property: multiple children spawned in parallel by one actor within
    /// one turn share the same `prompt_id`. If an earlier sibling's own
    /// Task/Agent PostToolUse completes *before* a later sibling's
    /// SubagentStart arrives, the second sibling must still attach cleanly to
    /// root — completion of one sibling must not disturb the other's
    /// attribution, since both always resolve to root regardless of
    /// prompt_id bookkeeping.
    #[test]
    #[serial]
    fn test_parallel_siblings_survive_interleaved_sibling_completion() {
        crate::config::Config::init();
        let (_dir, _guard, db) = make_isolated_test_db();
        db.conn()
            .execute(
                "INSERT INTO instances (name, session_id, tool, status, status_context, status_time, created_at, last_event_id)
                 VALUES ('nova', 'sess-1', 'claude', 'listening', 'start', 0, 0, 0)",
                [],
            )
            .unwrap();
        bind_validated_session(&db, "sess-1", "nova");
        let ctx = make_ctx();

        // Root issues (what will become) two parallel Task calls in one
        // turn — Claude stamps both with the same prompt_id.
        let raw_pre = serde_json::json!({
            "session_id": "sess-1",
            "prompt_id": "p1",
            "tool_name": "Task",
            "tool_input": {"prompt": "spawn two parallel helpers"},
        });
        let mut payload_pre = HookPayload::from_claude(raw_pre);
        let _ = route_claude_hook(&db, &ctx, HOOK_PRE, &mut payload_pre);

        // First sibling starts.
        let raw_start1 = serde_json::json!({
            "session_id": "sess-1",
            "agent_id": "agent-1",
            "agent_type": "general",
            "prompt_id": "p1",
        });
        let mut payload_start1 = HookPayload::from_claude(raw_start1);
        let _ = route_claude_hook(&db, &ctx, HOOK_SUBAGENT_START, &mut payload_start1);

        // That Task tool_use's own PostToolUse completes — interleaved
        // *before* the second sibling's SubagentStart arrives.
        let raw_post = serde_json::json!({
            "session_id": "sess-1",
            "prompt_id": "p1",
            "tool_name": "Task",
            "tool_response": {"status": "completed"},
        });
        let mut payload_post = HookPayload::from_claude(raw_post);
        let _ = route_claude_hook(&db, &ctx, HOOK_POST, &mut payload_post);

        // Second sibling starts, same shared prompt_id.
        let raw_start2 = serde_json::json!({
            "session_id": "sess-1",
            "agent_id": "agent-2",
            "agent_type": "general",
            "prompt_id": "p1",
        });
        let mut payload_start2 = HookPayload::from_claude(raw_start2);
        let _ = route_claude_hook(&db, &ctx, HOOK_SUBAGENT_START, &mut payload_start2);

        let name1 = db.get_instance_by_agent_id("agent-1").unwrap().unwrap();
        let name2 = db.get_instance_by_agent_id("agent-2").unwrap();
        assert!(
            name2.is_some(),
            "the second sibling must still resolve its owner after the first sibling's PostToolUse completed"
        );
        let row1 = db.get_instance_full(&name1).unwrap().unwrap();
        let row2 = db.get_instance_full(&name2.unwrap()).unwrap().unwrap();
        assert_eq!(row1.parent_name.as_deref(), Some("nova"));
        assert_eq!(
            row2.parent_name.as_deref(),
            Some("nova"),
            "both siblings must attach to the same true owner despite the interleaved completion"
        );
    }

    // ---- Resumed-agent correlation ----

    /// Property: a resumed subagent — Claude re-firing SubagentStart for a
    /// previously-known `agent_id` under a *new* `prompt_id` — must reattach
    /// to root, not fail closed. Sequential: the original subagent fully
    /// spawns and stops (row deleted) before the resume fires.
    #[test]
    #[serial]
    fn test_resumed_agent_id_reattaches_to_root_after_original_stopped() {
        crate::config::Config::init();
        let (_dir, _guard, db) = make_isolated_test_db();
        db.conn()
            .execute(
                "INSERT INTO instances (name, session_id, tool, status, status_context, status_time, created_at, last_event_id)
                 VALUES ('nova', 'sess-1', 'claude', 'listening', 'start', 0, 0, 0)",
                [],
            )
            .unwrap();
        bind_validated_session(&db, "sess-1", "nova");
        let ctx = make_ctx();

        // Original spawn.
        let raw_pre = serde_json::json!({
            "session_id": "sess-1",
            "prompt_id": "p1",
            "tool_name": "Task",
            "tool_input": {"prompt": "do a thing"},
        });
        let mut payload_pre = HookPayload::from_claude(raw_pre);
        let _ = route_claude_hook(&db, &ctx, HOOK_PRE, &mut payload_pre);

        let raw_start = serde_json::json!({
            "session_id": "sess-1",
            "agent_id": "agent-x",
            "agent_type": "general",
            "prompt_id": "p1",
        });
        let mut payload_start = HookPayload::from_claude(raw_start);
        let _ = route_claude_hook(&db, &ctx, HOOK_SUBAGENT_START, &mut payload_start);
        let original_name = db.get_instance_by_agent_id("agent-x").unwrap().unwrap();
        assert_eq!(
            db.get_instance_full(&original_name)
                .unwrap()
                .unwrap()
                .parent_name
                .as_deref(),
            Some("nova")
        );

        // It stops (dormant + no direct message => immediate idle stop).
        let raw_stop = serde_json::json!({
            "session_id": "sess-1",
            "agent_id": "agent-x",
            "prompt_id": "p1",
        });
        let mut payload_stop = HookPayload::from_claude(raw_stop);
        let _ = route_claude_hook(&db, &ctx, HOOK_SUBAGENT_STOP, &mut payload_stop);
        assert!(
            db.get_instance_by_agent_id("agent-x").unwrap().is_none(),
            "row must be gone after stop"
        );

        // Resume: same agent_id, new prompt_id, no PreToolUse for it.
        let raw_resume = serde_json::json!({
            "session_id": "sess-1",
            "agent_id": "agent-x",
            "agent_type": "general",
            "prompt_id": "p2",
        });
        let mut payload_resume = HookPayload::from_claude(raw_resume);
        let _ = route_claude_hook(&db, &ctx, HOOK_SUBAGENT_START, &mut payload_resume);

        let resumed_name = db.get_instance_by_agent_id("agent-x").unwrap();
        assert!(resumed_name.is_some(), "resume must not fail closed");
        let resumed_name = resumed_name.unwrap();
        assert_eq!(
            resumed_name, original_name,
            "resume must preserve the same hcom child identity"
        );
        let resumed_row = db.get_instance_full(&resumed_name).unwrap().unwrap();
        assert_eq!(
            resumed_row.parent_name.as_deref(),
            Some("nova"),
            "resume must reattach to root"
        );
    }

    /// Property: the resumed subagent's next PostToolUse must resolve its
    /// identity (not the reported `unknown_subagent_actor` fail-closed path)
    /// once resume has reattached it — otherwise `hcom list`/`send` can't see
    /// a subagent Claude's own TUI still shows as live.
    #[test]
    #[serial]
    fn test_resumed_agent_posttooluse_resolves_actor_not_unknown() {
        crate::config::Config::init();
        let (_dir, _guard, db) = make_isolated_test_db();
        db.conn()
            .execute(
                "INSERT INTO instances (name, session_id, tool, status, status_context, status_time, created_at, last_event_id)
                 VALUES ('nova', 'sess-1', 'claude', 'listening', 'start', 0, 0, 0)",
                [],
            )
            .unwrap();
        bind_validated_session(&db, "sess-1", "nova");
        let ctx = make_ctx();

        let raw_resume = serde_json::json!({
            "session_id": "sess-1",
            "agent_id": "agent-x",
            "agent_type": "general",
            "prompt_id": "p2",
        });
        let mut payload_resume = HookPayload::from_claude(raw_resume);
        let _ = route_claude_hook(&db, &ctx, HOOK_SUBAGENT_START, &mut payload_resume);
        assert!(db.get_instance_by_agent_id("agent-x").unwrap().is_some());

        let raw_post = serde_json::json!({
            "session_id": "sess-1",
            "agent_id": "agent-x",
            "tool_name": "Read",
            "tool_input": {},
        });
        let mut payload_post = HookPayload::from_claude(raw_post);
        let (exit_code, _stdout, _ack, timing) =
            route_claude_hook(&db, &ctx, HOOK_POST, &mut payload_post);
        assert_eq!(exit_code, 0);
        assert_ne!(
            timing.result,
            Some("unknown_subagent_actor"),
            "the resumed agent's own row must resolve, not fail closed as unknown"
        );
    }

    /// Property: concurrent duplicate hook delivery (the other live finding)
    /// combined with a resume must still converge on the one true owner —
    /// no split attribution, no lost row allocation.
    #[test]
    #[serial]
    fn test_concurrent_resumed_subagent_start_resolves_to_same_owner() {
        crate::config::Config::init();
        let (_dir, hcom_dir, _test_home, _guard) = isolated_test_env();
        let db_path = hcom_dir.join("test.db");
        let db = HcomDb::open_raw(&db_path).unwrap();
        db.init_db().unwrap();
        db.conn()
            .execute(
                "INSERT INTO instances (name, session_id, tool, status, status_context, status_time, created_at, last_event_id)
                 VALUES ('nova', 'sess-1', 'claude', 'listening', 'start', 0, 0, 0)",
                [],
            )
            .unwrap();
        bind_validated_session(&db, "sess-1", "nova");

        let n = 4;
        let handles: Vec<_> = (0..n)
            .map(|_| {
                let path = db_path.clone();
                std::thread::spawn(move || {
                    let db = HcomDb::open_raw(&path).unwrap();
                    let ctx = make_ctx();
                    let raw = serde_json::json!({
                        "session_id": "sess-1",
                        "agent_id": "agent-x",
                        "agent_type": "general",
                        "prompt_id": "p-resume",
                    });
                    let mut payload = HookPayload::from_claude(raw);
                    route_claude_hook(&db, &ctx, HOOK_SUBAGENT_START, &mut payload)
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }

        let name = db.get_instance_by_agent_id("agent-x").unwrap();
        assert!(
            name.is_some(),
            "concurrent resumed SubagentStart must not fail closed"
        );
        let row = db.get_instance_full(&name.unwrap()).unwrap().unwrap();
        assert_eq!(row.parent_name.as_deref(), Some("nova"));
    }

    // ---- Duplicate hook delivery idempotency (SubagentStop) ----

    fn expect_stop_claim<'a>(result: SubagentStopClaimResult<'a>) -> SubagentStopClaim<'a> {
        match result {
            SubagentStopClaimResult::Acquired(claim) => claim,
            SubagentStopClaimResult::Duplicate => panic!("expected claim, got duplicate"),
            SubagentStopClaimResult::RetryableError(error) => {
                panic!("expected claim, got retryable error: {error}")
            }
        }
    }

    /// Property: the claim key must collapse a byte-identical duplicate
    /// invocation, but must NOT collapse a same-`prompt_id` invocation whose
    /// payload actually differs (SubagentStop legitimately re-fires within
    /// one prompt/continuation after an exit_code=2 delivery — we have not
    /// established Claude changes `prompt_id` for that re-fire), and must
    /// not collapse a genuinely different `prompt_id` either.
    #[test]
    fn test_subagent_stop_inflight_key_semantics() {
        let raw = serde_json::json!({"agent_id": "a1", "prompt_id": "p1", "x": 1});
        let raw_dup = serde_json::json!({"agent_id": "a1", "prompt_id": "p1", "x": 1});
        assert_eq!(
            subagent_stop_inflight_key("sess-1", "a1", &raw),
            subagent_stop_inflight_key("sess-1", "a1", &raw_dup),
            "byte-identical payloads must collapse to the same key"
        );

        let raw_same_prompt_diff_payload =
            serde_json::json!({"agent_id": "a1", "prompt_id": "p1", "x": 2});
        assert_ne!(
            subagent_stop_inflight_key("sess-1", "a1", &raw),
            subagent_stop_inflight_key("sess-1", "a1", &raw_same_prompt_diff_payload),
            "same prompt_id with different payload content must not collapse"
        );

        let raw_diff_prompt = serde_json::json!({"agent_id": "a1", "prompt_id": "p2", "x": 1});
        assert_ne!(
            subagent_stop_inflight_key("sess-1", "a1", &raw),
            subagent_stop_inflight_key("sess-1", "a1", &raw_diff_prompt),
            "different prompt_id must not collapse"
        );
    }

    /// Property: while a claim is held, an identical repeat loses (concurrency
    /// guard), and a same-prompt-but-different payload gets its own claim.
    #[test]
    #[serial]
    fn test_claim_subagent_stop_collapses_duplicate_invocation() {
        crate::config::Config::init();
        let (_dir, _guard, db) = make_isolated_test_db();
        let raw = serde_json::json!({"agent_id": "agent-x", "prompt_id": "p1"});
        let _first_claim =
            expect_stop_claim(SubagentStopClaim::acquire(&db, "sess-1", "agent-x", &raw));
        assert!(
            matches!(
                SubagentStopClaim::acquire(&db, "sess-1", "agent-x", &raw),
                SubagentStopClaimResult::Duplicate
            ),
            "duplicate identical invocation must not re-claim while held"
        );

        let raw_different_payload =
            serde_json::json!({"agent_id": "agent-x", "prompt_id": "p1", "note": "different"});
        let _different_claim = expect_stop_claim(SubagentStopClaim::acquire(
            &db,
            "sess-1",
            "agent-x",
            &raw_different_payload,
        ));
    }

    /// The claim is a transient concurrency guard, not a session-long
    /// tombstone. Two distinct SubagentStop invocations can carry identical
    /// payloads. While one is
    /// in-flight the identical duplicate must lose (concurrency dedup), but
    /// once `SubagentStopClaim` releases it, a later identical stop must be able
    /// to re-claim and be processed — not suppressed forever.
    #[test]
    #[serial]
    fn test_stop_claim_released_lets_later_identical_stop_reclaim() {
        crate::config::Config::init();
        let (_dir, _guard, db) = make_isolated_test_db();
        let raw = serde_json::json!({
            "agent_id": "agent-x",
            "prompt_id": "p1",
            "last_assistant_message": "Done.",
        });
        let key = subagent_stop_inflight_key("sess-1", "agent-x", &raw);

        let first_claim =
            expect_stop_claim(SubagentStopClaim::acquire(&db, "sess-1", "agent-x", &raw));
        assert!(
            matches!(
                SubagentStopClaim::acquire(&db, "sess-1", "agent-x", &raw),
                SubagentStopClaimResult::Duplicate
            ),
            "a concurrent duplicate still in-flight must lose the claim"
        );
        drop(first_claim);
        assert!(
            db.kv_get(&key).unwrap().is_none(),
            "guard drop must release the claim key"
        );
        let _later_claim =
            expect_stop_claim(SubagentStopClaim::acquire(&db, "sess-1", "agent-x", &raw));
    }

    #[test]
    #[serial]
    fn test_stop_claim_atomically_replaces_dead_owner() {
        crate::config::Config::init();
        let (_dir, _guard, db) = make_isolated_test_db();
        let raw = serde_json::json!({"agent_id": "agent-x", "prompt_id": "p1"});
        let key = subagent_stop_inflight_key("sess-1", "agent-x", &raw);
        let dead_owner = serde_json::to_string(&SubagentStopOwner {
            owner_token: "crashed-owner".to_string(),
            pid: u32::MAX,
            process_start: "dead-process".to_string(),
        })
        .unwrap();
        db.kv_set(&key, Some(&dead_owner)).unwrap();

        let claim = expect_stop_claim(SubagentStopClaim::acquire(&db, "sess-1", "agent-x", &raw));
        let replacement = db.kv_get(&key).unwrap().unwrap();
        assert_ne!(replacement, dead_owner);
        assert_eq!(replacement, claim.value);
    }

    #[test]
    #[serial]
    fn test_stop_claim_drop_deletes_only_its_own_token() {
        crate::config::Config::init();
        let (_dir, _guard, db) = make_isolated_test_db();
        let raw = serde_json::json!({"agent_id": "agent-x", "prompt_id": "p1"});
        let key = subagent_stop_inflight_key("sess-1", "agent-x", &raw);
        let claim = expect_stop_claim(SubagentStopClaim::acquire(&db, "sess-1", "agent-x", &raw));

        let replacement = r#"{"owner_token":"replacement","pid":1,"process_start":"other"}"#;
        db.kv_set(&key, Some(replacement)).unwrap();
        drop(claim);
        assert_eq!(
            db.kv_get(&key).unwrap().as_deref(),
            Some(replacement),
            "an old guard must not delete a newer owner's token"
        );
    }

    #[test]
    #[serial]
    fn test_stop_claim_error_blocks_subagent_stop_for_retry() {
        crate::config::Config::init();
        let (_dir, _guard, db) = make_isolated_test_db();
        db.conn().execute("DROP TABLE kv", []).unwrap();
        let raw = serde_json::json!({"agent_id": "agent-x", "prompt_id": "p1"});

        let (exit_code, stdout, _ack) = subagent_stop(&db, "sess-1", &raw);
        assert_eq!(exit_code, 0, "JSON decisions are processed only on exit 0");
        let output: Value = serde_json::from_str(&stdout).unwrap();
        assert_eq!(output["decision"], "block");
        assert!(
            output["reason"]
                .as_str()
                .is_some_and(|reason| reason.contains("Please stop again")),
            "the blocking decision must tell Claude to retry SubagentStop"
        );
    }

    #[test]
    #[serial]
    fn test_post_claim_read_error_blocks_subagent_stop_for_retry() {
        crate::config::Config::init();
        let (_dir, _guard, db) = make_isolated_test_db();
        db.conn()
            .execute(
                "INSERT INTO instances
                 (name, session_id, tool, status, status_context, status_time, created_at)
                 VALUES ('nova', 'sess-1', 'claude', 'listening', 'start', 0, 1)",
                [],
            )
            .unwrap();
        insert_subagent_row(&db, "nova_task_1", "agent-x", "nova", "sess-1");
        db.conn()
            .execute(
                "UPDATE instances SET transcript_path = x'80' WHERE agent_id = 'agent-x'",
                [],
            )
            .unwrap();
        let raw = serde_json::json!({"agent_id": "agent-x", "prompt_id": "p1"});

        let (exit_code, stdout, _ack) = subagent_stop(&db, "sess-1", &raw);
        assert_eq!(exit_code, 0);
        let output: Value = serde_json::from_str(&stdout).unwrap();
        assert_eq!(output["decision"], "block");
        assert_eq!(
            db.get_instance_by_agent_id("agent-x").unwrap().as_deref(),
            Some("nova_task_1")
        );
        assert!(db.get_instance_full("nova_task_1").is_err());
    }

    #[test]
    #[serial]
    fn test_stop_finalization_error_keeps_child_row_retryable() {
        crate::config::Config::init();
        let (_dir, _guard, db) = make_isolated_test_db();
        db.conn()
            .execute(
                "INSERT INTO instances
                 (name, session_id, tool, status, status_context, status_time, created_at)
                 VALUES ('nova', 'sess-1', 'claude', 'listening', 'start', 0, 1)",
                [],
            )
            .unwrap();
        insert_subagent_row(&db, "nova_task_1", "agent-x", "nova", "sess-1");
        db.conn()
            .execute_batch(
                "CREATE TRIGGER reject_child_stop BEFORE INSERT ON events
                 WHEN NEW.type = 'life' AND NEW.instance = 'nova_task_1'
                 BEGIN SELECT RAISE(ABORT, 'injected stop failure'); END;",
            )
            .unwrap();
        let raw = serde_json::json!({"agent_id": "agent-x", "prompt_id": "p1"});

        let (exit_code, stdout, _ack) = subagent_stop(&db, "sess-1", &raw);
        assert_eq!(exit_code, 0);
        let output: Value = serde_json::from_str(&stdout).unwrap();
        assert_eq!(output["decision"], "block");
        assert!(db.get_instance_by_agent_id("agent-x").unwrap().is_some());
    }

    /// `subagent_stop` must release its claim so it cannot outlive the
    /// invocation. Uses
    /// a zero timeout so the poll returns immediately without blocking.
    #[test]
    #[serial]
    fn test_subagent_stop_releases_its_claim_on_completion() {
        crate::config::Config::init();
        let (_dir, _guard, db) = make_isolated_test_db();
        db.conn()
            .execute(
                "INSERT INTO instances (name, session_id, tool, status, status_context, status_time, created_at, last_event_id, subagent_timeout)
                 VALUES ('nova', 'sess-1', 'claude', 'listening', 'start', 0, 0, 0, 0)",
                [],
            )
            .unwrap();
        // name_announced=1 -> skip the dormant idle gate and go straight to the
        // poll, which returns immediately (timeout 0) with no message.
        insert_subagent_row(&db, "nova_task_1", "agent-x", "nova", "sess-1");
        db.conn()
            .execute(
                "UPDATE instances SET name_announced = 1 WHERE name = 'nova_task_1'",
                [],
            )
            .unwrap();

        let raw = serde_json::json!({
            "session_id": "sess-1",
            "agent_id": "agent-x",
            "prompt_id": "p1",
            "last_assistant_message": "Done.",
        });
        let _ = subagent_stop(&db, "sess-1", &raw);

        assert!(
            db.kv_get(&subagent_stop_inflight_key("sess-1", "agent-x", &raw))
                .unwrap()
                .is_none(),
            "subagent_stop must not leave its claim behind as a permanent tombstone"
        );
    }

    /// Property: `subagent_stop` must check the claim *before* the idle gate
    /// and before `poll_messages` — a duplicate invocation must skip all
    /// processing, not just the final teardown. This is what the live
    /// teardown-window failure traced back to: with duplicate hook
    /// registrations, one invocation could receive a delivered message
    /// (exit_code=2) while the other, unclaimed, independently timed out and
    /// deleted the row out from under it.
    #[test]
    #[serial]
    fn test_subagent_stop_skips_all_processing_when_already_claimed() {
        crate::config::Config::init();
        let (_dir, _guard, db) = make_isolated_test_db();
        db.conn()
            .execute(
                "INSERT INTO instances (name, session_id, tool, status, status_context, status_time, created_at, last_event_id)
                 VALUES ('nova', 'sess-1', 'claude', 'listening', 'start', 0, 0, 0)",
                [],
            )
            .unwrap();
        insert_subagent_row(&db, "nova_task_1", "agent-x", "nova", "sess-1");

        let raw = serde_json::json!({
            "session_id": "sess-1",
            "agent_id": "agent-x",
            "prompt_id": "p1",
        });
        // Simulate a concurrent duplicate having already claimed this exact
        // invocation (and still in-flight, so the claim is unreleased).
        let _existing_claim =
            expect_stop_claim(SubagentStopClaim::acquire(&db, "sess-1", "agent-x", &raw));

        let (exit_code, stdout, _ack) = subagent_stop(&db, "sess-1", &raw);
        assert_eq!(exit_code, 0);
        assert!(stdout.is_empty());
        assert!(
            db.get_instance_by_agent_id("agent-x").unwrap().is_some(),
            "an already-claimed duplicate must not delete the row"
        );
        let stopped_events: i64 = db
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM events WHERE type = 'life'
                 AND json_extract(data, '$.action') = 'stopped'
                 AND json_extract(data, '$.snapshot.agent_id') = 'agent-x'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            stopped_events, 0,
            "an already-claimed duplicate must not log a second life.stopped event"
        );
    }

    /// Property: genuinely concurrent duplicate SubagentStop hook delivery
    /// (separate DB connections, as separate hook processes would be) for
    /// the same dormant subagent must produce exactly one teardown — one
    /// life.stopped event, one row deletion — not one per invocation.
    #[test]
    #[serial]
    fn test_concurrent_duplicate_subagent_stop_produces_one_teardown() {
        crate::config::Config::init();
        let (_dir, hcom_dir, _test_home, _guard) = isolated_test_env();
        let db_path = hcom_dir.join("test.db");
        let db = HcomDb::open_raw(&db_path).unwrap();
        db.init_db().unwrap();
        db.conn()
            .execute(
                "INSERT INTO instances (name, session_id, tool, status, status_context, status_time, created_at, last_event_id)
                 VALUES ('nova', 'sess-1', 'claude', 'listening', 'start', 0, 0, 0)",
                [],
            )
            .unwrap();
        insert_subagent_row(&db, "nova_task_1", "agent-x", "nova", "sess-1");

        let n = 4;
        let handles: Vec<_> = (0..n)
            .map(|_| {
                let path = db_path.clone();
                std::thread::spawn(move || {
                    let db = HcomDb::open_raw(&path).unwrap();
                    // Identical payload from every "duplicate hook registration".
                    let raw = serde_json::json!({
                        "session_id": "sess-1",
                        "agent_id": "agent-x",
                        "prompt_id": "p1",
                    });
                    subagent_stop(&db, "sess-1", &raw)
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }

        assert!(
            db.get_instance_by_agent_id("agent-x").unwrap().is_none(),
            "the subagent must end up stopped exactly like a single invocation would"
        );
        let stopped_events: i64 = db
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM events WHERE type = 'life'
                 AND json_extract(data, '$.action') = 'stopped'
                 AND json_extract(data, '$.snapshot.agent_id') = 'agent-x'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            stopped_events, 1,
            "concurrent duplicate delivery must log exactly one life.stopped event, not {n}"
        );
    }

    /// Only the launched name ever gets a ready event, so the second `/clear`
    /// must not be mistaken for a launch that died at startup.
    #[test]
    #[serial]
    fn every_clear_starts_a_new_identity() {
        use crate::hooks::test_helpers::EnvVarGuard;
        crate::config::Config::init();
        let (_dir, _guard, db) = make_isolated_test_db();
        let _pty = EnvVarGuard::set("HCOM_PTY_MODE", "1");
        let _launched = EnvVarGuard::set("HCOM_LAUNCHED", "1");
        let _batch = EnvVarGuard::set("HCOM_LAUNCH_BATCH_ID", "current");
        let mut ctx = make_ctx();
        ctx.is_launched = true;
        ctx.is_pty_mode = true;
        let process = ctx.process_id.clone().unwrap();
        db.conn()
            .execute(
                "INSERT INTO instances (name, session_id, tool, status, status_context, created_at)
                 VALUES ('nova', 'sess-0', 'claude', 'listening', 'start', 1)",
                [],
            )
            .unwrap();
        bind_validated_session(&db, "sess-0", "nova");
        db.set_process_binding(&process, "sess-0", "nova").unwrap();
        db.log_event(
            "life",
            "nova",
            &serde_json::json!({"action": "ready", "batch_id": "current"}),
        )
        .unwrap();

        let mut names = vec!["nova".to_string()];
        for (from, to) in [("sess-0", "sess-1"), ("sess-1", "sess-2")] {
            let old = names.last().unwrap().clone();
            handle_sessionend(
                &db,
                &old,
                from,
                &serde_json::json!({"reason": "clear"}),
                &serde_json::Map::new(),
            );
            assert!(db.get_instance_full(&old).unwrap().is_none());
            handle_sessionstart(&db, &ctx, to, None, &serde_json::json!({"source": "clear"}));
            let new = db.get_session_binding(to).unwrap().expect("bound");
            assert_eq!(
                db.get_process_binding(&process).unwrap().as_ref(),
                Some(&new)
            );
            assert!(!names.contains(&new), "{new} reused after {names:?}");
            names.push(new);
        }
    }

    #[test]
    #[serial]
    fn sessionend_defers_until_current_launch_is_ready() {
        let (_dir, _guard, db) = make_isolated_test_db();
        db.conn()
            .execute(
                "INSERT INTO instances (name, session_id, tool, status, status_context, created_at)
             VALUES ('nova', 'sess-1', 'claude', 'inactive', 'new', 1)",
                [],
            )
            .unwrap();
        db.log_event(
            "life",
            "nova",
            &serde_json::json!({"action": "ready", "batch_id": "old"}),
        )
        .unwrap();

        struct LaunchEnv(Vec<(&'static str, Option<std::ffi::OsString>)>);
        impl Drop for LaunchEnv {
            fn drop(&mut self) {
                for (key, value) in &self.0 {
                    // SAFETY: this test is serialized.
                    unsafe {
                        match value {
                            Some(value) => std::env::set_var(key, value),
                            None => std::env::remove_var(key),
                        }
                    }
                }
            }
        }
        let _launch_env = LaunchEnv(
            ["HCOM_PTY_MODE", "HCOM_LAUNCHED", "HCOM_LAUNCH_BATCH_ID"]
                .into_iter()
                .map(|key| (key, std::env::var_os(key)))
                .collect(),
        );
        // SAFETY: this test is serialized; LaunchEnv restores these variables.
        unsafe {
            std::env::set_var("HCOM_PTY_MODE", "1");
            std::env::set_var("HCOM_LAUNCHED", "1");
            std::env::set_var("HCOM_LAUNCH_BATCH_ID", "current");
        }
        let raw = serde_json::json!({"reason": "other"});
        let updates = serde_json::Map::from_iter([(
            "transcript_path".into(),
            serde_json::json!("/tmp/deferred-session.jsonl"),
        )]);
        handle_sessionend(&db, "nova", "sess-1", &raw, &updates);
        let instance = db.get_instance_full("nova").unwrap().unwrap();
        assert_eq!(instance.transcript_path, "/tmp/deferred-session.jsonl");
        let stopped: i64 = db
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM events WHERE json_extract(data, '$.action') = 'stopped'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(stopped, 0);
        db.log_event(
            "life",
            "nova",
            &serde_json::json!({"action": "ready", "batch_id": "current"}),
        )
        .unwrap();
        handle_sessionend(&db, "nova", "sess-1", &raw, &serde_json::Map::new());
        assert!(db.get_instance_full("nova").unwrap().is_none());
    }

    #[test]
    #[serial]
    fn native_picker_rebinds_on_repeated_switches() {
        use crate::hooks::test_helpers::EnvVarGuard;
        crate::config::Config::init();
        let (_dir, _guard, db) = make_isolated_test_db();
        let _pty = EnvVarGuard::set("HCOM_PTY_MODE", "1");
        let _launched = EnvVarGuard::set("HCOM_LAUNCHED", "1");
        let _proc = EnvVarGuard::set("HCOM_PROCESS_ID", "process-test");
        let _batch = EnvVarGuard::set("HCOM_LAUNCH_BATCH_ID", "initial");
        let _cursor = EnvVarGuard::set("HCOM_LAUNCH_EVENT_ID", "0");
        let _terminal = EnvVarGuard::remove([
            "TMUX",
            "TMUX_PANE",
            "KITTY_WINDOW_ID",
            "WEZTERM_PANE",
            "ZELLIJ_PANE_ID",
        ]);
        let mut ctx = make_ctx();
        ctx.is_launched = true;
        ctx.is_pty_mode = true;
        let pid = std::process::id();
        let identity = crate::db::observe_pid_identity(pid).unwrap().unwrap();
        db.conn().execute_batch(
            "INSERT INTO instances (name, session_id, tool, status, status_time, created_at, last_event_id, tag)
             VALUES ('nova', 'first', 'claude', 'listening', 0, 0, 0, 'dev');"
        ).unwrap();
        db.update_instance_pid_with_identity("nova", pid, Some(&identity))
            .unwrap();
        db.conn()
            .execute(
                "UPDATE instances SET wait_timeout=123, subagent_timeout=456, hints='picker test',
                launch_args='[\"--model\",\"haiku\"]' WHERE name='nova'",
                [],
            )
            .unwrap();
        db.store_launch_context("nova", r#"{"terminal_id":"kitty-99","pane_id":"kitty-99"}"#)
            .unwrap();
        bind_validated_session(&db, "first", "nova");
        db.log_event(
            "life",
            "nova",
            &serde_json::json!({"action":"ready","batch_id":"initial"}),
        )
        .unwrap();
        let consumed = db
            .log_event(
                "message",
                "peer",
                &serde_json::json!({"text":"read","mentions":["nova"]}),
            )
            .unwrap();
        db.conn()
            .execute(
                "UPDATE instances SET last_event_id=?1 WHERE name='nova'",
                [consumed],
            )
            .unwrap();
        db.log_event(
            "message",
            "peer",
            &serde_json::json!({"text":"queued","mentions":["nova"]}),
        )
        .unwrap();
        let mut owner = String::from("nova");
        let broadcast = db
            .log_event(
                "message",
                "peer",
                &serde_json::json!({"text":"old broadcast"}),
            )
            .unwrap();
        for (from, to) in [("first", "second"), ("second", "first")] {
            handle_sessionend(
                &db,
                &owner,
                from,
                &serde_json::json!({"reason":"resume"}),
                &serde_json::Map::new(),
            );
            assert!(db.get_instance_full(&owner).unwrap().is_none());
            handle_sessionstart(&db, &ctx, to, None, &serde_json::json!({"source":"resume"}));
            owner = db
                .get_session_binding(to)
                .unwrap()
                .expect("resumed session");
            let row = db.get_instance_full(&owner).unwrap().unwrap();
            if to == "second" {
                assert!(
                    row.last_event_id >= broadcast,
                    "fresh conversation replays earlier broadcasts"
                );
            }
            assert_eq!(row.wait_timeout, Some(123));
            assert_eq!(row.subagent_timeout, Some(456));
            assert_eq!(row.hints.as_deref(), Some("picker test"));
            assert_eq!(
                row.launch_args.as_deref(),
                Some(r#"["--model","haiku"]"#),
                "a later hcom r needs them"
            );
            let launch: serde_json::Value =
                serde_json::from_str(row.launch_context.as_deref().unwrap()).unwrap();
            assert_eq!(launch["pane_id"], "kitty-99");
            assert_eq!(launch["terminal_id"], "kitty-99");
            assert_eq!(row.pid_identity().as_ref(), Some(&identity));
            assert_eq!(row.tag.as_deref(), Some("dev"));
            assert_eq!(
                db.get_process_binding("process-test").unwrap(),
                Some(owner.clone())
            );
        }
        assert_eq!(owner, "nova");
        assert_eq!(
            db.get_instance_full(&owner).unwrap().unwrap().last_event_id,
            consumed
        );
    }

    /// Every new conversation in one Claude process gets a new name, and going
    /// back to an earlier one restores its own. `/branch` ends the old
    /// conversation with reason=resume and starts the new one with source=fork.
    #[test]
    #[serial]
    fn conversations_keep_their_own_identity_across_clear_branch_and_resume() {
        use crate::hooks::test_helpers::EnvVarGuard;
        crate::config::Config::init();
        let (dir, _guard, db) = make_isolated_test_db();
        let _pty = EnvVarGuard::set("HCOM_PTY_MODE", "1");
        let _launched = EnvVarGuard::set("HCOM_LAUNCHED", "1");
        let _batch = EnvVarGuard::remove(["HCOM_LAUNCH_BATCH_ID"]);
        let _proc = EnvVarGuard::set("HCOM_PROCESS_ID", "process-test");
        let mut ctx = make_ctx();
        ctx.is_launched = true;
        ctx.is_pty_mode = true;
        let pid = std::process::id();
        let identity = crate::db::observe_pid_identity(pid).unwrap().unwrap();
        db.conn()
            .execute_batch(
                "INSERT INTO instances (name, session_id, tool, status, status_time, created_at, last_event_id, tag, launch_args, background, background_log_file)
                 VALUES ('nova', 'original', 'claude', 'listening', 0, 0, 0, 'dev', '[\"--model\",\"haiku\"]', 1, '/tmp/nova.log');",
            )
            .unwrap();
        db.update_instance_pid_with_identity("nova", pid, Some(&identity))
            .unwrap();
        bind_validated_session(&db, "original", "nova");
        let transcript = dir.path().join("branch.jsonl");
        std::fs::write(&transcript, "{\"sessionId\":\"original\"}\n").unwrap();

        let switch = |owner: &str, from: &str, to: &str, reason: &str, source: &str| {
            handle_sessionend(
                &db,
                owner,
                from,
                &serde_json::json!({"reason": reason}),
                &serde_json::Map::new(),
            );
            assert!(db.get_instance_full(owner).unwrap().is_none());
            handle_sessionstart(
                &db,
                &ctx,
                to,
                transcript.to_str(),
                &serde_json::json!({"source": source}),
            );
            let name = db.get_session_binding(to).unwrap().expect("bound session");
            assert_eq!(
                db.get_process_binding("process-test").unwrap().as_ref(),
                Some(&name)
            );
            let row = db.get_instance_full(&name).unwrap().unwrap();
            assert_eq!(row.pid_identity().as_ref(), Some(&identity));
            assert_eq!(row.tag.as_deref(), Some("dev"));
            assert_eq!(row.launch_args.as_deref(), Some(r#"["--model","haiku"]"#));
            assert_eq!(
                (row.background, row.background_log_file.as_str()),
                (1, "/tmp/nova.log")
            );
            name
        };
        db.log_event(
            "message",
            "peer",
            &serde_json::json!({"text":"queued before /clear","mentions":["nova"],"scope":"mentions"}),
        )
        .unwrap();
        let cleared = switch("nova", "original", "cleared", "clear", "clear");
        assert_ne!(cleared, "nova");
        assert!(!db.has_pending(&cleared));
        let branch = switch(&cleared, "cleared", "branched", "resume", "fork");
        assert!(branch != "nova" && branch != cleared);
        assert_eq!(
            switch(&branch, "branched", "original", "resume", "resume"),
            "nova"
        );
        assert!(db.has_pending("nova"));
        assert_eq!(
            switch("nova", "original", "cleared", "resume", "resume"),
            cleared
        );
    }

    /// An identity stopped in another terminal comes back at the switch point,
    /// not at the event this PTY was launched at.
    #[test]
    #[serial]
    fn picker_restores_another_ptys_identity_without_replaying_broadcasts() {
        use crate::hooks::test_helpers::EnvVarGuard;
        crate::config::Config::init();
        let (_dir, _guard, db) = make_isolated_test_db();
        let _cursor = EnvVarGuard::set("HCOM_LAUNCH_EVENT_ID", "0");
        db.conn()
            .execute_batch(
                "INSERT INTO instances (name, session_id, tool, status, status_time, created_at, last_event_id, pid)
                 VALUES ('nova', 'target', 'claude', 'listening', 0, 0, 0, 111);",
            )
            .unwrap();
        db.log_event(
            "message",
            "peer",
            &serde_json::json!({"text":"old broadcast"}),
        )
        .unwrap();
        common::stop_instance(&db, "nova", "test", "killed");
        let boundary = db.get_last_event_id();
        db.conn()
            .execute(
                "INSERT INTO instances (name, tool, status, status_context, status_time, created_at, last_event_id, pid)
                 VALUES ('luna', 'claude', 'inactive', 'new', 0, 0, ?1, 222)",
                [boundary],
            )
            .unwrap();
        db.set_process_binding("picker", "", "luna").unwrap();
        assert_eq!(bind_picker(&db, "picker", "target").unwrap(), "nova");
        assert!(!db.has_pending("nova"));
        assert_eq!(
            db.get_instance_full("nova").unwrap().unwrap().last_event_id,
            boundary
        );
    }

    #[test]
    #[serial]
    fn picker_does_not_replace_a_foreign_owner() {
        crate::config::Config::init();
        let (_dir, _guard, db) = make_isolated_test_db();
        db.conn().execute_batch(
            "INSERT INTO instances (name, session_id, tool, status, status_time, created_at, last_event_id)
             VALUES ('nova', 'target', 'claude', 'listening', 0, 0, 0),
                    ('luna', NULL, 'claude', 'listening', 0, 0, 0);"
        ).unwrap();
        db.set_process_binding("picker", "", "luna").unwrap();
        db.set_process_binding("live", "target", "nova").unwrap();
        assert!(bind_picker(&db, "picker", "target").is_err());
        bind_validated_session(&db, "target", "nova");
        assert!(bind_picker(&db, "picker", "target").is_err());
        assert!(bind_picker(&db, "gone", "other").is_err());
        assert!(bind_picker(&db, "live", "other").is_err());
        assert_eq!(
            db.get_session_binding("target").unwrap().as_deref(),
            Some("nova")
        );
        assert_eq!(bind_picker(&db, "picker", "other").unwrap(), "luna");
    }

    /// A delayed SessionEnd from a historical Claude session must not finalize
    /// or overwrite the newer primary generation.
    #[test]
    #[serial]
    fn test_historical_sessionend_preserves_current_primary_generation() {
        crate::config::Config::init();
        let (_dir, _guard, db) = make_isolated_test_db();
        db.conn()
            .execute(
                "INSERT INTO instances
                 (name, session_id, transcript_path, tool, status, status_context, status_time, created_at, last_event_id)
                 VALUES ('nova', 'sess-new', '/tmp/new.jsonl', 'claude', 'listening', 'start', 0, 0, 0)",
                [],
            )
            .unwrap();
        bind_validated_session(&db, "sess-new", "nova");
        bind_validated_session(&db, "sess-old", "nova");

        let stop_raw = serde_json::json!({"agent_id": "agent-x", "prompt_id": "p1"});
        let old_stop_key = subagent_stop_inflight_key("sess-old", "agent-x", &stop_raw);
        db.kv_set(&old_stop_key, Some("1")).unwrap();

        let raw = serde_json::json!({
            "session_id": "sess-old",
            "transcript_path": "/tmp/old.jsonl",
            "reason": "clear"
        });
        let mut payload = HookPayload::from_claude(raw);
        let ctx = make_ctx();
        let _ = route_claude_hook(&db, &ctx, HOOK_SESSIONEND, &mut payload);

        let instance = db.get_instance_full("nova").unwrap().unwrap();
        assert_eq!(instance.session_id.as_deref(), Some("sess-new"));
        assert_eq!(instance.transcript_path, "/tmp/new.jsonl");
        assert_eq!(instance.status, ST_LISTENING);
        assert_eq!(
            db.get_session_binding("sess-new").unwrap().as_deref(),
            Some("nova")
        );
        assert_eq!(
            db.get_session_binding("sess-old").unwrap().as_deref(),
            Some("nova")
        );
        assert_eq!(db.kv_get(&old_stop_key).unwrap(), None);

        let stopped_events: i64 = db
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM events
                 WHERE type = 'life'
                   AND json_extract(data, '$.action') = 'stopped'
                   AND instance = 'nova'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(stopped_events, 0);
    }

    #[test]
    #[serial]
    fn historical_subagent_completion_revokes_actor_capability() {
        crate::config::Config::init();
        let (_dir, _guard, db) = make_isolated_test_db();
        db.conn()
            .execute(
                "INSERT INTO instances
                 (name, session_id, tool, status, status_context, status_time, created_at, last_event_id)
                 VALUES ('nova', 'sess-new', 'claude', 'listening', 'start', 0, 0, 0)",
                [],
            )
            .unwrap();
        bind_validated_session(&db, "sess-new", "nova");
        bind_validated_session(&db, "sess-old", "nova");
        db.conn()
            .execute(
                "INSERT INTO instances
                 (name, parent_session_id, parent_name, agent_id, tool, status, status_time, created_at)
                 VALUES ('nova_task_1', 'sess-new', 'nova', 'agent-1', 'claude', 'active', 0, 1)",
                [],
            )
            .unwrap();
        let token = db
            .issue_claude_actor_capability("sess-old", "toolu-old", Some("agent-1"), "nova_task_1")
            .unwrap();

        let raw = serde_json::json!({
            "session_id": "sess-old",
            "agent_id": "agent-1",
            "tool_name": "Bash",
            "tool_use_id": "toolu-old",
            "tool_input": {"command": "hcom list"},
            "tool_response": {"stdout": "done"},
        });
        let mut payload = HookPayload::from_claude(raw);
        let ctx = make_ctx();
        let _ = route_claude_hook(&db, &ctx, HOOK_POST, &mut payload);

        let remaining: i64 = db
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM claude_actor_capabilities WHERE token = ?",
                rusqlite::params![token],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(remaining, 0);
    }

    #[test]
    #[serial]
    fn test_historical_root_hooks_are_rejected_before_dispatch() {
        crate::config::Config::init();
        let (_dir, _guard, db) = make_isolated_test_db();
        db.conn()
            .execute(
                "INSERT INTO instances
                 (name, session_id, transcript_path, tool, status, status_context, status_time, created_at, last_event_id)
                 VALUES ('nova', 'sess-new', '/tmp/new.jsonl', 'claude', 'listening', 'start', 0, 0, 0)",
                [],
            )
            .unwrap();
        bind_validated_session(&db, "sess-new", "nova");
        bind_validated_session(&db, "sess-old", "nova");
        db.conn()
            .execute(
                r#"INSERT INTO events (type, timestamp, instance, data)
                 VALUES ('message', '2026-01-01T00:00:00Z', 'sender',
                         '{"from":"sender","text":"secret","scope":"broadcast"}')"#,
                [],
            )
            .unwrap();

        let ctx = make_ctx();
        for (hook_type, raw) in [
            (
                HOOK_USERPROMPTSUBMIT,
                serde_json::json!({
                    "session_id": "sess-old",
                    "transcript_path": "/tmp/old.jsonl"
                }),
            ),
            (
                HOOK_PRE,
                serde_json::json!({
                    "session_id": "sess-old",
                    "transcript_path": "/tmp/old.jsonl",
                    "tool_name": "Bash",
                    "tool_input": {"command": "echo old"}
                }),
            ),
            (
                HOOK_POST,
                serde_json::json!({
                    "session_id": "sess-old",
                    "transcript_path": "/tmp/old.jsonl",
                    "tool_name": "Write",
                    "tool_response": {"ok": true}
                }),
            ),
        ] {
            let mut payload = HookPayload::from_claude(raw);
            let (_, stdout, ack, timing) = route_claude_hook(&db, &ctx, hook_type, &mut payload);
            assert!(stdout.is_empty());
            assert!(ack.is_none());
            assert_eq!(timing.result, Some("historical_session"));
        }

        let instance = db.get_instance_full("nova").unwrap().unwrap();
        assert_eq!(instance.session_id.as_deref(), Some("sess-new"));
        assert_eq!(instance.transcript_path, "/tmp/new.jsonl");
        assert_eq!(instance.status, ST_LISTENING);
        assert_eq!(instance.last_event_id, 0);
    }

    /// Property: SessionEnd sweeps subagent_stop_inflight entries — only for
    /// its own session.
    #[test]
    #[serial]
    fn test_sessionend_cleans_stop_inflight_keys() {
        crate::config::Config::init();
        let (_dir, _guard, db) = make_isolated_test_db();
        db.conn()
            .execute(
                "INSERT INTO instances (name, session_id, tool, status, status_context, status_time, created_at, last_event_id)
                 VALUES ('nova', 'sess-1', 'claude', 'listening', 'start', 0, 0, 0)",
                [],
            )
            .unwrap();
        bind_validated_session(&db, "sess-1", "nova");
        let ctx = make_ctx();

        let stop_raw = serde_json::json!({"agent_id": "agent-x", "prompt_id": "p1"});
        db.kv_set(
            &subagent_stop_inflight_key("sess-1", "agent-x", &stop_raw),
            Some("1"),
        )
        .unwrap();
        db.kv_set(
            &subagent_stop_inflight_key("sess-other", "agent-x", &stop_raw),
            Some("1"),
        )
        .unwrap();

        let raw = serde_json::json!({"session_id": "sess-1", "reason": "clear"});
        let mut payload = HookPayload::from_claude(raw);
        let _ = route_claude_hook(&db, &ctx, HOOK_SESSIONEND, &mut payload);

        assert!(
            db.kv_get(&subagent_stop_inflight_key("sess-1", "agent-x", &stop_raw))
                .unwrap()
                .is_none()
        );
        assert_eq!(
            db.kv_get(&subagent_stop_inflight_key(
                "sess-other",
                "agent-x",
                &stop_raw
            ))
            .unwrap(),
            Some("1".to_string()),
            "a different session's stop-claim keys must survive"
        );
    }

    #[test]
    #[serial]
    fn a_conversation_moved_to_the_background_keeps_its_name() {
        crate::config::Config::init();
        let (_dir, hcom_dir, _test_home, _guard) = isolated_test_env();
        let db = HcomDb::open_raw(&hcom_dir.join("test.db")).unwrap();
        db.init_db().unwrap();
        let transcript = hcom_dir.join("sess-1.jsonl");
        db.conn()
            .execute(
                "INSERT INTO instances
                 (name, session_id, tool, status, status_context, status_time, created_at, transcript_path)
                 VALUES ('nora', 'sess-1', 'claude', 'listening', '', 0, 0, ?1)",
                [transcript.to_str().unwrap()],
            )
            .unwrap();
        bind_validated_session(&db, "sess-1", "nora");
        db.set_process_binding("process-nora", "sess-1", "nora")
            .unwrap();
        let env = [
            ("HCOM_PROCESS_ID", "process-nora".to_string()),
            ("HCOM_LAUNCHED", "1".to_string()),
            ("HCOM_DIR", hcom_dir.to_string_lossy().to_string()),
            ("CLAUDE_JOB_DIR", "/home/.claude/jobs/5e55".to_string()),
        ]
        .map(|(key, value)| (key.to_string(), value))
        .into_iter()
        .collect();
        let ctx = HcomContext::from_env(&env, PathBuf::from("/tmp"));
        let fork = |session: &str| {
            let raw = serde_json::json!({"source": "fork", "session_id": session});
            // Both kinds start with the old conversation's history.
            let history = hcom_dir.join(format!("{session}.jsonl"));
            std::fs::write(&history, "{\"sessionId\":\"sess-1\"}\n").unwrap();
            handle_sessionstart(&db, &ctx, session, history.to_str(), &raw);
            db.get_instance_full("nora").unwrap().unwrap().session_id
        };
        let moved = |session: &str| {
            format!(
                "{{\"type\":\"continued-in\",\"sessionId\":\"sess-1\",\"continuedInSessionId\":\"{session}\"}}\n{{\"type\":\"last-prompt\"}}\n"
            )
        };

        // `/fork` starts a copy and leaves no record.
        std::fs::write(&transcript, "{\"type\":\"user\"}\n").unwrap();
        assert_eq!(fork("sess-copy").as_deref(), Some("sess-1"));
        // An earlier move, then a copy.
        std::fs::write(&transcript, moved("sess-earlier")).unwrap();
        assert_eq!(fork("sess-copy").as_deref(), Some("sess-1"));

        let job = |session: &str| db.kv_get(&background_job_key(session)).unwrap();
        assert!(
            job("sess-copy").is_none(),
            "killing nora must not stop a copy"
        );

        std::fs::write(&transcript, moved("sess-2")).unwrap();
        assert_eq!(fork("sess-2").as_deref(), Some("sess-2"));
        assert!(job("sess-2").unwrap().contains(r#""id":"5e55""#));
        assert_eq!(
            db.get_process_binding_full("process-nora").unwrap(),
            Some((Some("sess-2".to_string()), "nora".to_string()))
        );
    }
}
