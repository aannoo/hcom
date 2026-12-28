//! Instance lifecycle state machine and launch failure handling.

use std::process::Command;
use std::sync::Mutex;
use std::time::Instant;

use crate::db::{HcomDb, InstanceRow};
use crate::shared::time::{now_epoch_f64, now_epoch_i64};
use crate::shared::{ST_ACTIVE, ST_BLOCKED, ST_INACTIVE, ST_LAUNCHING, ST_LISTENING};

/// Parameters for `set_status` beyond the core name/status/context triplet.
#[derive(Debug, Default)]
pub struct StatusUpdate<'a> {
    pub detail: &'a str,
    pub msg_ts: &'a str,
    /// Tool-reported name of the tool call active when this write happened
    /// (e.g. "Bash", "Edit"). Empty when not applicable/available.
    pub tool_name: &'a str,
    /// Tool-reported id of the tool call active when this write happened
    /// (Claude's `tool_use_id`). Empty when not applicable/available.
    pub tool_use_id: &'a str,
}

/// Max time between instance creation and session binding before launch is considered failed.
pub const LAUNCH_PLACEHOLDER_TIMEOUT: i64 = 30;

/// Heartbeat timeout with active TCP listener (PTY, hooks with notify).
/// 35s = 30s hook polling interval + 5s buffer.
pub const HEARTBEAT_THRESHOLD_TCP: i64 = 35;

/// Heartbeat timeout without TCP listener (adhoc instances).
pub const HEARTBEAT_THRESHOLD_NO_TCP: i64 = 10;

/// Heartbeat slack for instances parked in a non-listening status (2 min).
///
/// `status_time` only advances on hook traffic, so an instance left `active`
/// across a long tool call — or a system sleep — can carry an hours-old status
/// while its delivery loop is healthy; there the heartbeat is the only real
/// liveness signal. [`HEARTBEAT_THRESHOLD_TCP`] is sized for the *listening*
/// path and leaves only 5s over the 30s poll, which a scheduler hiccup on wake
/// eats easily. 4x the poll interval instead, so a couple of missed polls can't
/// fake death.
pub const ACTIVE_HEARTBEAT_GRACE: i64 = 120;

/// Heartbeat age when last_stop is missing (marker for unreliable data).
pub const UNKNOWN_HEARTBEAT_AGE: i64 = 999999;

/// Max time without status update before marking inactive (5 min).
pub const STATUS_ACTIVITY_TIMEOUT: i64 = 300;

/// How long placeholder instances can exist before cleanup (2 min).
pub const CLEANUP_PLACEHOLDER_THRESHOLD: i64 = 120;

/// Grace period after sleep/wake before resuming stale cleanup (60s).
pub const WAKE_GRACE_PERIOD: f64 = 60.0;

/// Remote device stale threshold (90s without push).
const REMOTE_DEVICE_STALE_THRESHOLD: f64 = 90.0;

/// Window for showing recently stopped instances (10 minutes).
pub const RECENTLY_STOPPED_WINDOW: f64 = 600.0;

/// Return type for `get_instance_status()` with structured status metadata.
#[derive(Debug, Clone)]
pub struct ComputedStatus {
    pub status: String,
    pub age_string: String,
    pub description: String,
    pub age_seconds: i64,
    /// Simple context key (e.g., "stale", "killed", "timeout").
    pub context: String,
}

pub use crate::shared::time::format_age;

// Tracks wall-clock vs monotonic-clock drift to detect system sleep.
// On macOS, Instant (mach_absolute_time) does not advance during sleep,
// but SystemTime (gettimeofday) does. Large drift means the system just woke.
struct WakeState {
    last_mono: Option<Instant>,
    last_wall: f64,
    grace_until_mono: Option<Instant>,
}

static WAKE_STATE: Mutex<WakeState> = Mutex::new(WakeState {
    last_mono: None,
    last_wall: 0.0,
    grace_until_mono: None,
});

/// Clear the process-local wake state so a test can drive the first-call path.
#[cfg(test)]
pub(crate) fn reset_wake_state_for_test() {
    if let Ok(mut state) = WAKE_STATE.lock() {
        state.last_mono = None;
        state.last_wall = 0.0;
        state.grace_until_mono = None;
    }
}

/// Detect sleep/wake via wall-vs-monotonic drift and report whether grace is active.
///
/// Process-local: the drift comparison needs an earlier sample taken by *this*
/// process, so a one-shot CLI can never detect a wake this way — its first call
/// only seeds the state and reports false. Short-lived callers want
/// [`is_in_wake_grace_shared`] instead.
pub fn is_in_wake_grace() -> bool {
    wake_grace(None, false)
}

/// Wake-grace check for short-lived processes.
///
/// Reads the window published by the long-lived delivery loops
/// (`_wake_grace_until`), falling back to a gap in their liveness beacon
/// (`_wake_last_wall`) for the sub-second race where a CLI runs after the wake
/// but before any loop has noticed it.
///
/// Never publishes the beacon. A one-shot that wrote `_wake_last_wall` would
/// make every infrequent invocation look like a wake to the next one, and
/// cleanup would grace itself into never running. The one write it does make is
/// `_wake_beacon_armed`, recording that a given beacon value has already been
/// graced so a frozen beacon cannot suppress cleanup indefinitely.
pub fn is_in_wake_grace_shared(db: &crate::db::HcomDb) -> bool {
    wake_grace(Some(db), false)
}

/// Wake-grace check for long-lived loops, which also publishes the shared state
/// that [`is_in_wake_grace_shared`] reads.
///
/// Call it every liveness refresh: the beacon write is what tells short-lived processes that
/// a loop is running and up to date, and the drift branch is what arms the grace
/// window for them the instant this process observes a wake.
pub fn is_in_wake_grace_publishing(db: &crate::db::HcomDb) -> bool {
    wake_grace(Some(db), true)
}

fn wake_grace(db: Option<&crate::db::HcomDb>, publish: bool) -> bool {
    let now_mono = Instant::now();
    let now_wall = now_epoch_f64();

    let mut state = match WAKE_STATE.lock() {
        Ok(s) => s,
        Err(_) => return false,
    };

    // Only the read-only callers consult the shared state, and they consult it
    // on every call: they are one-shots that ask once or twice per process, and
    // keying this off "first call in this process" made the answer depend on
    // whoever happened to touch WAKE_STATE first. Publishing callers are
    // long-lived loops that detect drift from their own samples.
    if !publish && let Some(db) = db {
        let mut extend_grace = |deadline: Instant| {
            if state
                .grace_until_mono
                .is_none_or(|existing| deadline > existing)
            {
                state.grace_until_mono = Some(deadline);
            }
        };

        // Beacon gap: the backstop for the race where a one-shot runs after a
        // wake but before any loop has republished. A gap means either the
        // machine was asleep or no loop is running, and one reading cannot tell
        // those apart — so arm at most once per distinct beacon value. A live
        // loop advances the beacon within a poll, closing the gap on its own; a
        // frozen beacon (last loop exited, stale value left behind) therefore
        // grants exactly one grace, then never again.
        //
        // No upper bound on the gap. Being spent-once is what keeps a frozen
        // beacon from suppressing cleanup, so capping the age would only punch
        // a hole in the protection at the sleeps most likely to happen —
        // overnight ones, where the gap is hours and the wake is real.
        if let Ok(Some(persisted_wall)) = db.kv_get("_wake_last_wall")
            && let Ok(last_wall) = persisted_wall.parse::<f64>()
        {
            let wall_elapsed = now_wall - last_wall;
            let already_armed = db
                .kv_get("_wake_beacon_armed")
                .ok()
                .flatten()
                .is_some_and(|armed| armed == persisted_wall);
            if wall_elapsed > 30.0 && !already_armed {
                crate::log::log_info(
                    "cleanup",
                    "sleep_wake_detected",
                    &format!(
                        "drift={:.0}s (cross-process), grace={:.0}s",
                        wall_elapsed, WAKE_GRACE_PERIOD
                    ),
                );
                // Marks this beacon value as spent. Not a beacon write: it
                // never makes a later invocation read a wake that did not
                // happen, which is the reason one-shots must not publish
                // `_wake_last_wall` itself.
                let _ = db.kv_set("_wake_beacon_armed", Some(&persisted_wall));
                extend_grace(now_mono + std::time::Duration::from_secs_f64(WAKE_GRACE_PERIOD));
            }
        }

        // An explicit window from a loop that already saw the wake. Read
        // independently of the beacon: a window that was published must still
        // be honored when the beacon is missing (fresh db, after `hcom reset`),
        // and it must never shorten a grace the beacon already granted.
        if let Ok(Some(grace_until)) = db.kv_get("_wake_grace_until")
            && let Ok(grace_wall) = grace_until.parse::<f64>()
            && now_wall < grace_wall
        {
            let remaining = grace_wall - now_wall;
            extend_grace(now_mono + std::time::Duration::from_secs_f64(remaining));
        }
    }

    if let Some(last_mono) = state.last_mono {
        let mono_elapsed = now_mono.duration_since(last_mono).as_secs_f64();
        let wall_elapsed = now_wall - state.last_wall;
        let drift = wall_elapsed - mono_elapsed;

        if drift > 30.0 {
            crate::log::log_info(
                "cleanup",
                "sleep_wake_detected",
                &format!("drift={:.0}s, grace={:.0}s", drift, WAKE_GRACE_PERIOD),
            );
            let grace_deadline = now_mono + std::time::Duration::from_secs_f64(WAKE_GRACE_PERIOD);
            state.grace_until_mono = Some(grace_deadline);
        }
    }

    // Publish whatever grace is still running, not only on the call that saw the
    // drift: that call's write can be rolled back with its scope, and the next
    // call sees no drift. The deadline is the original one, so repeating this
    // never extends the window.
    if publish
        && let Some(db) = db
        && let Some(deadline) = state.grace_until_mono
        && deadline > now_mono
    {
        let grace_wall = now_wall + deadline.duration_since(now_mono).as_secs_f64();
        // Another process may have published a later window; only ever extend.
        // The caller holds the write scope, so this read-then-write is not raced.
        let stored = db
            .kv_get("_wake_grace_until")
            .ok()
            .flatten()
            .and_then(|v| v.parse::<f64>().ok());
        if stored.is_none_or(|s| grace_wall > s) {
            let _ = db.kv_set("_wake_grace_until", Some(&grace_wall.to_string()));
        }
    }

    state.last_mono = Some(now_mono);
    state.last_wall = now_wall;

    if publish && let Some(db) = db {
        let _ = db.kv_set("_wake_last_wall", Some(&now_wall.to_string()));
    }

    match state.grace_until_mono {
        Some(deadline) => now_mono < deadline,
        None => false,
    }
}

/// Compute the current status from stored fields and heartbeat.
pub fn get_instance_status(data: &InstanceRow, db: &HcomDb) -> ComputedStatus {
    let status = &data.status;
    let status_time = data.status_time;
    let status_context = &data.status_context;
    let wake_grace = is_in_wake_grace();
    let now = now_epoch_i64();

    if status_context == "new" && (status == ST_INACTIVE || status == "pending") {
        let created_at = data.created_at as i64;
        let age = if created_at > 0 { now - created_at } else { 0 };
        if age < LAUNCH_PLACEHOLDER_TIMEOUT {
            return ComputedStatus {
                status: ST_LAUNCHING.to_string(),
                age_string: if age > 0 {
                    format_age(age)
                } else {
                    String::new()
                },
                description: "launching".to_string(),
                age_seconds: age,
                context: "new".to_string(),
            };
        }

        let detail = get_or_finalize_launch_failure_detail(db, data)
            .or_else(|| extract_launch_failure_detail(data))
            .unwrap_or_else(|| "launch probably failed - check logs or hcom list -v".to_string());
        return ComputedStatus {
            status: ST_INACTIVE.to_string(),
            age_string: format_age(age),
            description: detail,
            age_seconds: age,
            context: "launch_failed".to_string(),
        };
    }

    let mut current_status = status.to_string();
    let mut current_context = status_context.to_string();
    let mut age = if status_time > 0 {
        now - status_time
    } else {
        0
    };
    if status_time == 0 {
        let created_at = data.created_at as i64;
        if created_at > 0 {
            age = now - created_at;
        }
    }

    if current_status == ST_LISTENING {
        let last_stop = data.last_stop;
        let is_remote = data.origin_device_id.is_some();

        if is_remote {
            age = 0;
        } else {
            let heartbeat_age = if last_stop > 0 {
                now - last_stop
            } else if status_time > 0 {
                now - status_time
            } else {
                UNKNOWN_HEARTBEAT_AGE
            };

            let has_tcp = data.tcp_mode != 0 || db.has_notify_endpoint(&data.name);
            let threshold = if has_tcp {
                HEARTBEAT_THRESHOLD_TCP
            } else {
                HEARTBEAT_THRESHOLD_NO_TCP
            };

            if heartbeat_age > threshold {
                if wake_grace {
                    age = 0;
                } else {
                    current_status = ST_INACTIVE.to_string();
                    current_context = "stale:listening".to_string();
                    age = heartbeat_age;
                }
            } else {
                age = 0;
            }
        }
    } else if current_status != ST_INACTIVE {
        let status_age = if status_time > 0 {
            now - status_time
        } else {
            let created_at = data.created_at as i64;
            if created_at > 0 { now - created_at } else { 0 }
        };

        if status_age > STATUS_ACTIVITY_TIMEOUT && data.origin_device_id.is_none() {
            let last_stop = data.last_stop;
            if last_stop > 0 && (now - last_stop) < ACTIVE_HEARTBEAT_GRACE {
                // Fresh heartbeat means the process is alive even if the status is old.
            } else if wake_grace {
                // Grace: heartbeat should refresh after wake.
            } else {
                let prev = current_status.clone();
                current_status = ST_INACTIVE.to_string();
                current_context = format!("stale:{prev}");
                age = status_age;
            }
        }
    }

    let description = get_status_description(&current_status, &current_context);
    let description = if data.tool == "adhoc" && current_status == ST_INACTIVE {
        if let Some(rest) = description.strip_prefix("inactive: ") {
            rest.to_string()
        } else if description == "inactive" {
            String::new()
        } else {
            description
        }
    } else {
        description
    };

    let simple_context = if current_context.contains(':') {
        let (prefix, suffix) = current_context.split_once(':').unwrap();
        if prefix == "exit" {
            suffix.to_string()
        } else {
            prefix.to_string()
        }
    } else {
        current_context.clone()
    };

    ComputedStatus {
        status: current_status,
        age_string: format_age(age),
        description,
        age_seconds: age,
        context: simple_context,
    }
}

pub(crate) fn get_or_finalize_launch_failure_detail(
    db: &HcomDb,
    data: &InstanceRow,
) -> Option<String> {
    finalize_launch_failure_detail(db, data, None)
}

pub(crate) fn get_launch_blocker_detail(data: &InstanceRow) -> Option<String> {
    extract_launch_failure_detail(data)
}

pub(crate) fn finalize_launch_failure_detail(
    db: &HcomDb,
    data: &InstanceRow,
    fallback_detail: Option<&str>,
) -> Option<String> {
    if data.status_context == "launch_failed" && !data.status_detail.is_empty() {
        return Some(data.status_detail.clone());
    }

    if data.status_context != "new" || (data.status != ST_INACTIVE && data.status != "pending") {
        return if data.status_context == "launch_failed" {
            extract_launch_failure_detail(data)
                .or_else(|| fallback_detail.map(ToString::to_string))
                .or_else(|| (!data.status_detail.is_empty()).then(|| data.status_detail.clone()))
        } else {
            None
        };
    }

    if fallback_detail.is_none() {
        let created_at = data.created_at as i64;
        let age = if created_at > 0 {
            now_epoch_i64() - created_at
        } else {
            0
        };
        if age < LAUNCH_PLACEHOLDER_TIMEOUT {
            return None;
        }
    }

    let created_at = data.created_at as i64;
    let age = if created_at > 0 {
        (now_epoch_i64() - created_at).max(0)
    } else {
        0
    };
    // Name what the pid actually is. For a background launch this is the
    // wrapper shell hcom spawned, not the tool: the tool is its grandchild, and
    // a wrapper that is alive says nothing about whether the tool ever started.
    // The old wording ("process alive Ns, never bound") read as "the tool is
    // running but won't bind" and sent a Windows launch-chain stall investigation
    // after the tool instead of the chain.
    let process_state = data.pid.and_then(|pid| {
        let alive = crate::sys::process::is_alive(pid as u32);
        let what = if data.background != 0 {
            "launcher process"
        } else {
            "process"
        };
        alive.then(|| format!("{what} (pid {pid}) alive {age}s, never bound"))
    });
    let mut detail = fallback_detail
        .map(ToString::to_string)
        .or(process_state)
        .unwrap_or_else(|| format!("exited before binding (observed after {age}s)"));
    if !detail.contains("PTY output:")
        && let Some(evidence) = extract_launch_failure_detail(data)
        && !detail.contains(&evidence)
    {
        detail.push('\n');
        detail.push_str(&evidence);
    }

    let mut updates = serde_json::Map::new();
    updates.insert("status".into(), serde_json::json!(ST_INACTIVE));
    updates.insert("status_time".into(), serde_json::json!(now_epoch_i64()));
    updates.insert("status_context".into(), serde_json::json!("launch_failed"));
    updates.insert("status_detail".into(), serde_json::json!(detail.clone()));
    crate::instances::update_instance_position(db, &data.name, &updates);

    let mut event_data = serde_json::json!({
        "status": ST_INACTIVE,
        "context": "launch_failed",
        "position": data.last_event_id,
        "detail": detail.clone(),
    });
    if detail.is_empty() {
        event_data.as_object_mut().map(|obj| obj.remove("detail"));
    }
    let _ = db.log_event("status", &data.name, &event_data);

    Some(detail)
}

fn extract_launch_failure_detail(data: &InstanceRow) -> Option<String> {
    if !data.background_log_file.is_empty()
        && let Some(tail) = read_launch_log_tail(&data.background_log_file)
    {
        return Some(format!("PTY output:\n{tail}"));
    }

    let info = crate::terminal::resolve_terminal_info(
        data.terminal_preset_effective.as_deref(),
        data.launch_context.as_deref(),
    );

    match info.preset_name.as_str() {
        "tmux" | "tmux-split" => capture_tmux_launch_failure(&info.pane_id, &data.tool),
        _ => None,
    }
}

pub(crate) fn read_launch_log_tail(path: &str) -> Option<String> {
    let content = std::fs::read_to_string(path).ok()?;
    let mut lines: Vec<&str> = content
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    if lines.is_empty() {
        return None;
    }
    if lines.len() > 8 {
        lines = lines.split_off(lines.len() - 8);
    }
    let mut tail = lines.join("\n");
    if tail.chars().count() > 1000 {
        tail = tail.chars().rev().take(1000).collect::<String>();
        tail = tail.chars().rev().collect();
        tail.insert_str(0, "...");
    }
    Some(tail)
}

fn capture_tmux_launch_failure(pane_id: &str, tool: &str) -> Option<String> {
    if pane_id.is_empty() {
        return None;
    }

    let output = Command::new("tmux")
        .args(["capture-pane", "-p", "-t", pane_id])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }

    parse_tmux_launch_failure_output(&String::from_utf8_lossy(&output.stdout), tool)
}

fn add_tmux_server_remediation(detail: &str) -> String {
    if !detail.contains("Operation not permitted") {
        return detail.to_string();
    }
    format!(
        "{detail} Fully reset tmux first (`tmux kill-server`), then start a fresh tmux server with approval/escalation (for example: `tmux new-session -d -s hcom-external`), then retry."
    )
}

fn parse_tmux_launch_failure_output(captured: &str, _tool: &str) -> Option<String> {
    let mut warning: Option<String> = None;

    for line in captured.lines().rev() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.starts_with("Error:") {
            return Some(add_tmux_server_remediation(trimmed));
        }
        if warning.is_none() && trimmed.starts_with("WARNING:") {
            warning = Some(add_tmux_server_remediation(trimmed));
        }
    }

    warning
}

/// Build a human-readable status description from status and context tokens.
pub fn get_status_description(status: &str, context: &str) -> String {
    match status {
        ST_ACTIVE => {
            if let Some(sender) = context.strip_prefix("deliver:") {
                format!("active: msg from {sender}")
            } else if let Some(tool) = context.strip_prefix("tool:") {
                format!("active: {tool}")
            } else if let Some(tool) = context.strip_prefix("approved:") {
                format!("active: approved {tool}")
            } else if let Some(tool) = context.strip_prefix("denied:") {
                format!("active: denied {tool}")
            } else if context == "resuming" {
                "resuming...".to_string()
            } else if context.is_empty() {
                "active".to_string()
            } else {
                format!("active: {context}")
            }
        }
        ST_LISTENING => {
            if context == "tui:not-ready" {
                "listening: blocked".to_string()
            } else if context == "tui:not-idle" {
                "listening: waiting for idle".to_string()
            } else if context == "tui:user-active" {
                "listening: user typing".to_string()
            } else if context == "tui:output-unstable" {
                "listening: output streaming".to_string()
            } else if context == "tui:prompt-has-text" {
                "listening: uncommitted text".to_string()
            } else if let Some(reason) = context.strip_prefix("tui:") {
                format!("listening: {}", reason.replace('-', " "))
            } else if context == "suspended" {
                "listening: suspended".to_string()
            } else {
                "listening".to_string()
            }
        }
        ST_BLOCKED => {
            if context == "pty:approval" || context == "approval" {
                "blocked: approval pending".to_string()
            } else if context.is_empty() {
                "blocked: permission needed".to_string()
            } else {
                format!("blocked: {context}")
            }
        }
        ST_INACTIVE => {
            if context.starts_with("stale:") {
                "inactive: stale".to_string()
            } else if let Some(reason) = context.strip_prefix("exit:") {
                format!("inactive: {reason}")
            } else if context == "subagent:dormant" {
                "inactive: dormant subagent".to_string()
            } else if context == "unknown" {
                "inactive: unknown".to_string()
            } else if context.is_empty() {
                "inactive".to_string()
            } else {
                format!("inactive: {context}")
            }
        }
        _ => "unknown".to_string(),
    }
}

/// Set instance status with timestamp and log the status-change event.
/// Best-effort: a failed write is logged, not returned.
pub fn set_status(
    db: &HcomDb,
    instance_name: &str,
    status: &str,
    context: &str,
    upd: StatusUpdate<'_>,
) {
    if let Err(e) = try_set_status(db, instance_name, status, context, upd) {
        crate::log::log_error(
            "core",
            "db.error",
            &format!("set_status: {instance_name} - {e}"),
        );
    }
}

/// [`set_status`] for callers that must report whether the status was stored.
pub fn try_set_status(
    db: &HcomDb,
    instance_name: &str,
    status: &str,
    context: &str,
    upd: StatusUpdate<'_>,
) -> anyhow::Result<()> {
    let StatusUpdate {
        detail,
        msg_ts,
        tool_name,
        tool_use_id,
    } = upd;

    // Row update and status event commit together: one write lock and sync
    // per hook instead of two. Wake and subscriptions run after commit so
    // woken readers see both.
    let committed = db.with_write_scope(|| {
        let current_data = db.get_instance_full(instance_name)?;
        let now = now_epoch_i64();
        let mut updates = serde_json::Map::new();
        updates.insert("status".into(), serde_json::json!(status));
        updates.insert("status_time".into(), serde_json::json!(now));
        updates.insert("status_context".into(), serde_json::json!(context));
        updates.insert("status_detail".into(), serde_json::json!(detail));

        if status == ST_LISTENING {
            updates.insert("last_stop".into(), serde_json::json!(now));
        }

        let old_status = current_data.as_ref().map(|d| d.status.as_str());
        let status_changed = old_status != Some(status);

        db.update_instance_fields(instance_name, &updates)?;

        let position = current_data.as_ref().map(|d| d.last_event_id).unwrap_or(0);
        let mut data = serde_json::json!({
            "status": status,
            "context": context,
            "position": position,
        });
        if !detail.is_empty() {
            data["detail"] = serde_json::json!(detail);
        }
        if !msg_ts.is_empty() {
            data["msg_ts"] = serde_json::json!(msg_ts);
        }
        if let Some(session_id) = current_data.as_ref().and_then(|d| d.session_id.as_deref()) {
            data["session"] = serde_json::json!(session_id);
        }
        if let Some(agent_id) = current_data.as_ref().and_then(|d| d.agent_id.as_deref()) {
            data["agent_id"] = serde_json::json!(agent_id);
        }
        if !tool_name.is_empty() {
            data["tool_name"] = serde_json::json!(tool_name);
        }
        if !tool_use_id.is_empty() {
            data["tool_use_id"] = serde_json::json!(tool_use_id);
        }
        // Best-effort like the row update: a failed event must not roll it back.
        let event = db
            .insert_event_row("status", instance_name, &data, None)
            .ok()
            .map(|id| (id, data));
        Ok((status_changed, event))
    });

    let (status_changed, event) = committed?;
    if status_changed {
        crate::notify::wake(db, instance_name, crate::notify::WakeKind::DELIVERY_LOOPS);
    }
    if let Some((event_id, data)) = event {
        db.after_event_logged(event_id, "status", instance_name, &data);
    }
    Ok(())
}

/// Delete placeholder instances that have been launching too long.
pub fn cleanup_stale_placeholders(db: &HcomDb) -> i32 {
    let mut deleted = 0;
    let now = now_epoch_f64();

    if let Ok(instances) = db.iter_instances_full() {
        for data in &instances {
            if !crate::instances::is_launching_placeholder(data) {
                continue;
            }
            let created_at = data.created_at;
            if created_at > 0.0 && (now - created_at) > CLEANUP_PLACEHOLDER_THRESHOLD as f64 {
                crate::hooks::common::stop_placeholder_instance(
                    db,
                    &data.name,
                    "system",
                    "stale_cleanup",
                );
                deleted += 1;
            }
        }
    }
    deleted
}

/// Minimum spacing between opportunistic dead-process sweeps (see
/// [`reap_dead_processes_throttled`]).
const DEAD_PROCESS_SWEEP_INTERVAL_SECS: f64 = 30.0;
const DEAD_PROCESS_SWEEP_KV: &str = "_dead_process_sweep_at";
const ORPHAN_ENDPOINT_GRACE_SECS: f64 = 60.0;

/// What a row's stored process identity says about its process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrackedProcess {
    /// The recorded process incarnation is still running.
    Alive,
    /// It was gone and the row has been stopped (snapshot written, row deleted).
    Reaped,
    /// It was gone but the row couldn't be stopped.
    ReapFailed(String),
    /// Nothing to verify: remote, launching, or no stored identity.
    Unverifiable,
}

/// Check `data`'s tracked process and stop the row if that process is
/// verifiably gone (its PID is dead or now belongs to a different process
/// incarnation). The stored status is deliberately ignored: several paths
/// mark a live process `inactive` (soft-finalize, StopFailure), so only the
/// identity can tell. Rows without a stored identity are left to the
/// clock-based cleanup: plain liveness can't rule out PID reuse. So are rows
/// recorded in another PID namespace than the caller's (see
/// [`InstanceRow::pid_in_foreign_namespace`]).
pub fn reap_if_process_gone(db: &HcomDb, data: &InstanceRow) -> TrackedProcess {
    if data.status == ST_LAUNCHING
        || crate::instances::is_launching_placeholder(data)
        || data.origin_device_id.is_some()
    {
        return TrackedProcess::Unverifiable;
    }
    // A PID recorded in another PID namespace means nothing here, so neither
    // does the check below: a caller in its own namespace (a sandboxed tool
    // such as Codex running hcom) sees none of the host's PIDs and would read
    // every live host process as gone. This comes before any identity
    // comparison: a matching or mismatching identity is no evidence either.
    if data.pid_in_foreign_namespace() {
        return TrackedProcess::Unverifiable;
    }
    let (Some(pid), Some(expected_identity)) = (
        data.pid.and_then(|pid| u32::try_from(pid).ok()),
        data.pid_identity(),
    ) else {
        return TrackedProcess::Unverifiable;
    };
    let current_identity = crate::sys::process::identity(pid);
    let original_process_gone = match current_identity.as_deref() {
        Some(current) => current != expected_identity,
        None => !crate::sys::process::is_alive(pid),
    };
    if !original_process_gone {
        return TrackedProcess::Alive;
    }

    crate::log::log_info(
        "cleanup",
        "process_identity_gone",
        &format!(
            "instance={} pid={} expected={} current={}",
            data.name,
            pid,
            expected_identity,
            current_identity.as_deref().unwrap_or("<gone>")
        ),
    );
    // Guarded by the inspected incarnation: never signals, and loses to any
    // concurrent rebind of the row to a new process.
    use crate::hooks::common::StopOutcome;
    match crate::hooks::common::stop_instance_if_pid_identity(
        db,
        &data.name,
        "system",
        "process_exit",
        pid,
        &expected_identity,
    ) {
        StopOutcome::Stopped => TrackedProcess::Reaped,
        // Someone else stopped it, or a new process claimed the row meanwhile.
        StopOutcome::AlreadyStopped => match db.get_instance_full(&data.name) {
            Ok(None) => TrackedProcess::Reaped,
            Ok(Some(current)) => reap_if_process_gone(db, &current),
            Err(e) => TrackedProcess::ReapFailed(e.to_string()),
        },
        StopOutcome::RetryableError(e) => TrackedProcess::ReapFailed(e),
    }
}

/// Stop every local instance whose tracked process is verifiably gone.
/// Identity-only: no clock inference, so it is safe during wake grace.
/// Returns the number stopped, or `None` if instances couldn't be listed.
fn reap_dead_processes(db: &HcomDb) -> Option<i32> {
    let instances = db.iter_instances_full().ok()?;
    Some(
        instances
            .iter()
            .filter(|data| reap_if_process_gone(db, data) == TrackedProcess::Reaped)
            .count() as i32,
    )
}

/// Stop dead-process rows (see [`reap_if_process_gone`]) at most once per interval across all hcom
/// processes. Cheap enough for every CLI command: one KV read in the common
/// case, and after a reboot or crash the first command clears the dead rows.
pub fn reap_dead_processes_throttled(db: &HcomDb) -> i32 {
    let now = crate::shared::time::now_epoch_f64();
    let last = db
        .kv_get(DEAD_PROCESS_SWEEP_KV)
        .ok()
        .flatten()
        .and_then(|v| v.parse::<f64>().ok())
        .unwrap_or(0.0);
    // A last-sweep time in the future means the clock moved backwards.
    if last <= now && now - last < DEAD_PROCESS_SWEEP_INTERVAL_SECS {
        return 0;
    }
    let Some(reaped) = reap_dead_processes(db) else {
        // Enumeration failed: leave the stamp so the next command retries.
        return 0;
    };
    let _ = db.prune_orphan_endpoints(ORPHAN_ENDPOINT_GRACE_SECS);
    // Stamp only a completed sweep; an interrupted one is retried next time.
    // Concurrent duplicate sweeps are harmless (every stop is guarded).
    let _ = db.kv_set(DEAD_PROCESS_SWEEP_KV, Some(&now.to_string()));
    reaped
}

/// Delete instances that have been inactive too long.
/// Three tiers: exit contexts (1 min), stale (1 hr), other inactive (12 hr).
pub fn cleanup_stale_instances(
    db: &HcomDb,
    max_stale_seconds: i64,
    max_inactive_seconds: i64,
) -> i32 {
    // Short-lived callers dominate this path (it runs from `hcom list`), and
    // they cannot detect a wake on their own — see is_in_wake_grace_shared.
    // Wake grace only suppresses clock-based inference below; a stored process
    // identity mismatch is direct evidence that the original process is gone.
    let in_wake_grace = is_in_wake_grace_shared(db);
    if !in_wake_grace {
        cleanup_stale_remote_instances(db);
    }

    let mut deleted = 0;

    if let Ok(instances) = db.iter_instances_full() {
        for data in &instances {
            // Direct evidence beats clock inference, even inside wake grace.
            match reap_if_process_gone(db, data) {
                TrackedProcess::Reaped => {
                    deleted += 1;
                    continue;
                }
                TrackedProcess::ReapFailed(_) => continue,
                TrackedProcess::Alive | TrackedProcess::Unverifiable => {}
            }

            if in_wake_grace {
                continue;
            }

            let computed = get_instance_status(data, db);

            if computed.status != ST_INACTIVE {
                continue;
            }

            let context = &computed.context;
            let age = computed.age_seconds;

            let reason = if matches!(
                context.as_str(),
                "killed" | "closed" | "timeout" | "interrupted" | "session_switch"
            ) && age > 60
            {
                "exit_cleanup"
            } else if context == "stale" && max_stale_seconds > 0 && age > max_stale_seconds {
                "stale_cleanup"
            } else if max_inactive_seconds > 0 && age > max_inactive_seconds {
                "inactive_cleanup"
            } else {
                continue;
            };

            // Staleness is a clock inference, not an observed death: a wedged
            // heartbeat (system sleep, a starved delivery loop) is
            // indistinguishable from an exited tool by timestamps alone. Losing
            // that bet is unrecoverable for the session — the row and both
            // bindings are deleted, and every later hook resolves to
            // no_instance with no path back — so let the clock lose to a live
            // PID. Exit contexts are exempt: those record an end that was
            // observed, not inferred.
            //
            // Rows with a stored pid_identity already had PID reuse ruled out
            // above. For legacy rows without one, a recycled PID can keep a dead
            // row listed. That costs a stale line in `hcom list`; the opposite
            // mistake costs a running agent.
            //
            // A PID recorded in another PID namespace can't be probed from here
            // at all (a sandboxed caller sees none of the host's processes), so
            // the clock must lose there too.
            if reason != "exit_cleanup" && data.pid.is_some() && data.pid_in_foreign_namespace() {
                crate::log::log_info(
                    "cleanup",
                    "skip_foreign_pid_namespace",
                    &format!(
                        "instance={} reason={} context={} age={}s",
                        data.name, reason, context, age
                    ),
                );
                continue;
            }
            if reason != "exit_cleanup"
                && let Some(pid) = data.pid
                && crate::sys::process::is_alive(pid as u32)
            {
                crate::log::log_info(
                    "cleanup",
                    "skip_live_pid",
                    &format!(
                        "instance={} reason={} context={} age={}s pid={}",
                        data.name, reason, context, age, pid
                    ),
                );
                continue;
            }

            let stop_outcome = if reason != "exit_cleanup"
                && let Some(pid) = data.pid.and_then(|pid| u32::try_from(pid).ok())
                && let Some(identity) = data.pid_identity()
            {
                crate::hooks::common::stop_instance_if_pid_identity(
                    db, &data.name, "system", reason, pid, &identity,
                )
            } else {
                crate::hooks::common::stop_instance(db, &data.name, "system", reason)
            };
            if stop_outcome == crate::hooks::common::StopOutcome::Stopped {
                deleted += 1;
            }
        }
    }

    deleted
}

fn cleanup_stale_remote_instances(db: &HcomDb) {
    let now = now_epoch_f64();
    let sync_map: std::collections::HashMap<String, String> = db
        .kv_prefix("relay_sync_time_")
        .unwrap_or_default()
        .into_iter()
        .collect();

    if let Ok(instances) = db.iter_instances_full() {
        let device_ids: std::collections::HashSet<String> = instances
            .iter()
            .filter_map(|d| d.origin_device_id.clone())
            .collect();

        for device_id in device_ids {
            let sync_val = sync_map.get(&format!("relay_sync_time_{device_id}"));
            let sync_time: f64 = sync_val.and_then(|s| s.parse().ok()).unwrap_or(0.0);
            if sync_time > 0.0 && (now - sync_time) <= REMOTE_DEVICE_STALE_THRESHOLD {
                continue;
            }
            if let Err(e) = db.conn().execute(
                "DELETE FROM instances WHERE origin_device_id = ?",
                rusqlite::params![device_id],
            ) {
                crate::log::log_warn("cleanup", "remote_stale_cleanup_fail", &e.to_string());
            } else {
                crate::log::log_info(
                    "cleanup",
                    "remote_device_stale",
                    crate::relay::device_id_prefix(&device_id),
                );
            }
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::path::PathBuf;

    fn setup_test_db() -> (HcomDb, PathBuf) {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(0);

        let temp_dir = std::env::temp_dir();
        let test_id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let db_path = temp_dir.join(format!(
            "test_instance_lifecycle_{}_{}.db",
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

    /// `WAKE_STATE` is process-global, so a test that arms grace would leak it
    /// into any reaper test running beside it. Serialize the ones that care.
    static WAKE_TEST_LOCK: Mutex<()> = Mutex::new(());

    pub(crate) fn wake_test_guard() -> std::sync::MutexGuard<'static, ()> {
        let guard = WAKE_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        reset_wake_state_for_test();
        guard
    }

    /// A PID above every platform's pid_max, so it names no live process.
    const DEAD_PID: i64 = 4_194_305;

    /// Insert an instance parked in `active` with a stale status clock — the
    /// shape a launched agent has when its heartbeat froze (system sleep).
    fn insert_stale_active(db: &HcomDb, name: &str, status_age: i64, heartbeat_age: i64, pid: i64) {
        let now = now_epoch_i64();
        db.conn()
            .execute(
                "INSERT INTO instances
                    (name, tool, status, status_context, status_time, last_stop, created_at, pid, tcp_mode)
                 VALUES (?, 'claude', ?, 'tool:Bash', ?, ?, ?, ?, 1)",
                rusqlite::params![
                    name,
                    ST_ACTIVE,
                    now - status_age,
                    now - heartbeat_age,
                    (now - status_age) as f64,
                    pid,
                ],
            )
            .unwrap();
    }

    fn instance_exists(db: &HcomDb, name: &str) -> bool {
        db.get_instance_full(name).unwrap().is_some()
    }

    #[test]
    fn test_cleanup_spares_stale_instance_with_live_pid() {
        let _guard = wake_test_guard();
        let (db, path) = setup_test_db();

        // Our own PID is unambiguously alive.
        insert_stale_active(&db, "alive", 3700, 2400, std::process::id() as i64);

        let deleted = cleanup_stale_instances(&db, 3600, 3600);

        assert_eq!(deleted, 0, "a live process must never be unlinked");
        assert!(instance_exists(&db, "alive"));
        cleanup(path);
    }

    #[test]
    fn test_cleanup_reaps_recycled_pid_before_stale_timeout() {
        let _guard = wake_test_guard();
        let (db, path) = setup_test_db();

        let pid = std::process::id() as i64;
        insert_stale_active(&db, "recycled", 1, 1, pid);
        db.conn()
            .execute(
                "UPDATE instances
                 SET launch_context = '{\"pid_identity\":\"different-process-incarnation\"}'
                 WHERE name = 'recycled'",
                [],
            )
            .unwrap();

        let deleted = cleanup_stale_instances(&db, 3600, 3600);

        assert_eq!(deleted, 1);
        assert!(!instance_exists(&db, "recycled"));
        cleanup(path);
    }

    #[test]
    fn test_cleanup_spares_launch_placeholder_with_dead_provisional_pid() {
        let _guard = wake_test_guard();
        let (db, path) = setup_test_db();
        let now = now_epoch_i64();
        db.conn()
            .execute(
                "INSERT INTO instances
                    (name, tool, status, status_context, status_time, created_at, pid, launch_context)
                 VALUES ('launching', 'codex', 'pending', 'new', ?, ?, ?, ?)",
                rusqlite::params![
                    now,
                    now as f64,
                    DEAD_PID,
                    r#"{"pid_identity":"provisional-launcher"}"#
                ],
            )
            .unwrap();

        let deleted = cleanup_stale_instances(&db, 3600, 3600);

        assert_eq!(deleted, 0);
        assert!(
            instance_exists(&db, "launching"),
            "startup cleanup must not retire a launch placeholder before PTY binding"
        );
        cleanup(path);
    }

    #[test]
    fn test_cleanup_reaps_identity_mismatch_during_wake_grace() {
        let _guard = wake_test_guard();
        let (db, path) = setup_test_db();

        let pid = std::process::id() as i64;
        insert_stale_active(&db, "rebooted", 1, 1, pid);
        db.conn()
            .execute(
                "UPDATE instances
                 SET launch_context = '{\"pid_identity\":\"previous-boot-process\"}'
                 WHERE name = 'rebooted'",
                [],
            )
            .unwrap();
        let grace_until = now_epoch_f64() + WAKE_GRACE_PERIOD;
        db.kv_set("_wake_grace_until", Some(&grace_until.to_string()))
            .unwrap();

        let deleted = cleanup_stale_instances(&db, 3600, 3600);

        assert_eq!(deleted, 1, "process identity is stronger than wake grace");
        assert!(!instance_exists(&db, "rebooted"));
        reset_wake_state_for_test();
        cleanup(path);
    }

    #[test]
    fn test_cleanup_spares_matching_process_identity() {
        let _guard = wake_test_guard();
        let (db, path) = setup_test_db();

        let pid = std::process::id();
        insert_stale_active(&db, "same-process", 3700, 3700, pid as i64);
        db.update_instance_pid("same-process", pid).unwrap();

        let deleted = cleanup_stale_instances(&db, 3600, 3600);

        assert_eq!(deleted, 0);
        assert!(instance_exists(&db, "same-process"));
        cleanup(path);
    }

    fn insert_with_identity(db: &HcomDb, name: &str, pid: u32, identity: &str) {
        insert_stale_active(db, name, 0, 0, pid as i64);
        db.update_instance_pid_with_identity(name, pid, Some(identity))
            .unwrap();
    }

    #[test]
    fn test_throttled_sweep_reaps_once_per_interval() {
        let _guard = wake_test_guard();
        let (db, path) = setup_test_db();
        let pid = std::process::id();

        // Fresh heartbeat: only the identity mismatch can retire these rows.
        insert_with_identity(&db, "first", pid, "previous-boot-process");
        assert_eq!(reap_dead_processes_throttled(&db), 1);
        assert!(!instance_exists(&db, "first"));

        insert_with_identity(&db, "second", pid, "previous-boot-process");
        assert_eq!(
            reap_dead_processes_throttled(&db),
            0,
            "a sweep inside the interval must be skipped"
        );
        assert!(instance_exists(&db, "second"));

        // A last-sweep stamp from the future (clock moved back) doesn't block.
        db.kv_set(
            DEAD_PROCESS_SWEEP_KV,
            Some(&(now_epoch_f64() + 3600.0).to_string()),
        )
        .unwrap();
        assert_eq!(reap_dead_processes_throttled(&db), 1);
        assert!(!instance_exists(&db, "second"));
        cleanup(path);
    }

    #[test]
    fn test_sweep_reaps_dead_process_marked_inactive() {
        let _guard = wake_test_guard();
        let (db, path) = setup_test_db();
        let pid = std::process::id();
        // StopFailure and soft-finalize mark a row inactive without stopping it.
        insert_with_identity(&db, "failed", pid, "previous-boot-process");
        db.set_status("failed", ST_INACTIVE, "failure:model_not_found")
            .unwrap();
        insert_stale_active(&db, "live", 0, 0, pid as i64);
        db.update_instance_pid("live", pid).unwrap();
        db.set_status("live", ST_INACTIVE, "exit:turn_end").unwrap();

        assert_eq!(reap_dead_processes(&db), Some(1));
        assert!(!instance_exists(&db, "failed"));
        assert!(instance_exists(&db, "live"), "a live process is kept");
        cleanup(path);
    }

    #[test]
    fn test_sweep_retires_virtual_children_with_dead_parent() {
        let _guard = wake_test_guard();
        let (db, path) = setup_test_db();
        let pid = std::process::id();
        let set_parent = |child: &str, column: &str, value: &str| {
            db.conn()
                .execute(
                    &format!("UPDATE instances SET {column} = ? WHERE name = ?"),
                    rusqlite::params![value, child],
                )
                .unwrap();
        };

        // Crashed root with a native subagent (no process of its own) and a
        // session subagent: both ran inside the dead process.
        insert_with_identity(&db, "root", pid, "previous-boot-process");
        set_parent("root", "session_id", "root-session");
        insert_stale_active(&db, "root_task_1", 0, 0, 0);
        db.conn()
            .execute(
                "UPDATE instances SET pid = NULL WHERE name = 'root_task_1'",
                [],
            )
            .unwrap();
        set_parent("root_task_1", "parent_name", "root");
        insert_stale_active(&db, "root_task_2", 0, 0, 0);
        db.conn()
            .execute(
                "UPDATE instances SET pid = NULL WHERE name = 'root_task_2'",
                [],
            )
            .unwrap();
        set_parent("root_task_2", "parent_session_id", "root-session");

        // A child with its own live process may outlive its parent.
        insert_with_identity(&db, "other", pid, "previous-boot-process");
        insert_stale_active(&db, "spawned", 0, 0, pid as i64);
        db.update_instance_pid("spawned", pid).unwrap();
        set_parent("spawned", "parent_name", "other");

        assert_eq!(reap_dead_processes(&db), Some(1));
        assert!(!instance_exists(&db, "root"));
        assert!(!instance_exists(&db, "root_task_1"));
        assert!(!instance_exists(&db, "root_task_2"));
        assert!(
            instance_exists(&db, "other"),
            "deferred behind a live child"
        );
        assert!(instance_exists(&db, "spawned"));
        cleanup(path);
    }

    #[test]
    fn test_sweep_leaves_rows_without_identity_to_clock_cleanup() {
        let _guard = wake_test_guard();
        let (db, path) = setup_test_db();
        insert_stale_active(&db, "legacy", 0, 0, DEAD_PID);

        assert_eq!(reap_dead_processes(&db), Some(0));
        assert!(instance_exists(&db, "legacy"));
        cleanup(path);
    }

    /// A namespace link no Linux kernel hands out (namespace inodes are large),
    /// so it can never be the PID namespace this test process runs in.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    const FOREIGN_PID_NAMESPACE: &str = "pid:[1]";

    /// The PID namespace this test thread pretends to run in. Forced rather
    /// than read, because some Android kernels have no `/proc/self/ns/pid`.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    const OWN_PID_NAMESPACE: &str = "pid:[4026531836]";

    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn force_own_pid_namespace() -> crate::sys::process::test_pid_namespace::Forced {
        crate::sys::process::test_pid_namespace::force(OWN_PID_NAMESPACE)
    }

    /// A fresh `active` row whose launch context records `pid_identity` and,
    /// when given, the PID namespace the identity was observed from. Written
    /// directly so the namespace is exactly the fixture's, not the writer's.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn insert_with_pid_namespace(
        db: &HcomDb,
        name: &str,
        pid: i64,
        identity: &str,
        pid_namespace: Option<&str>,
    ) {
        insert_stale_active(db, name, 0, 0, pid);
        let mut ctx = serde_json::json!({ "pid_identity": identity });
        if let Some(ns) = pid_namespace {
            ctx["pid_namespace"] = serde_json::json!(ns);
        }
        db.conn()
            .execute(
                "UPDATE instances SET launch_context = ? WHERE name = ?",
                rusqlite::params![ctx.to_string(), name],
            )
            .unwrap();
    }

    /// Reasons of the `stopped` life events logged for `name`.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn stop_reasons(db: &HcomDb, name: &str) -> Vec<String> {
        let mut stmt = db
            .conn()
            .prepare("SELECT data FROM events WHERE type = 'life' AND instance = ? ORDER BY id")
            .unwrap();
        stmt.query_map(rusqlite::params![name], |row| row.get::<_, String>(0))
            .unwrap()
            .map(|data| serde_json::from_str::<serde_json::Value>(&data.unwrap()).unwrap())
            .filter(|data| data["action"] == "stopped")
            .map(|data| data["reason"].as_str().unwrap_or_default().to_string())
            .collect()
    }

    /// A caller in another PID namespace (a sandboxed tool calling hcom) sees
    /// none of the host's PIDs: the recorded process looks gone to it while it
    /// still runs. It must leave the row alone instead of stopping it.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn test_reap_skips_dead_pid_recorded_in_foreign_pid_namespace() {
        let _guard = wake_test_guard();
        let (db, path) = setup_test_db();
        insert_with_pid_namespace(
            &db,
            "host-agent",
            DEAD_PID,
            "linux:host-boot:12345",
            Some(FOREIGN_PID_NAMESPACE),
        );
        let row = db.get_instance_full("host-agent").unwrap().unwrap();

        assert_eq!(
            reap_if_process_gone(&db, &row),
            TrackedProcess::Unverifiable,
            "a PID recorded in another PID namespace can't be checked from here"
        );
        assert!(instance_exists(&db, "host-agent"), "row must survive");
        assert!(stop_reasons(&db, "host-agent").is_empty(), "no stop event");
        cleanup(path);
    }

    /// Same caller, but its own namespace happens to hold a different process
    /// under the recorded PID: the identity mismatch says nothing about the
    /// process the row tracks.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn test_reap_skips_identity_mismatch_recorded_in_foreign_pid_namespace() {
        let _guard = wake_test_guard();
        let (db, path) = setup_test_db();
        insert_with_pid_namespace(
            &db,
            "host-agent",
            std::process::id() as i64,
            "linux:host-boot:12345",
            Some(FOREIGN_PID_NAMESPACE),
        );
        let row = db.get_instance_full("host-agent").unwrap().unwrap();

        assert_eq!(
            reap_if_process_gone(&db, &row),
            TrackedProcess::Unverifiable
        );
        assert!(instance_exists(&db, "host-agent"), "row must survive");
        assert!(stop_reasons(&db, "host-agent").is_empty(), "no stop event");
        cleanup(path);
    }

    /// The namespace check comes before the identity comparison: even when
    /// the recorded identity matches a live process here, a PID recorded in
    /// another namespace is no evidence about that process.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn test_reap_skips_matching_identity_recorded_in_foreign_pid_namespace() {
        let _guard = wake_test_guard();
        let (db, path) = setup_test_db();
        let pid = std::process::id();
        let identity =
            crate::sys::process::identity(pid).expect("test needs its own process identity");
        insert_with_pid_namespace(
            &db,
            "host-agent",
            pid as i64,
            &identity,
            Some(FOREIGN_PID_NAMESPACE),
        );
        let row = db.get_instance_full("host-agent").unwrap().unwrap();

        assert_eq!(
            reap_if_process_gone(&db, &row),
            TrackedProcess::Unverifiable,
            "a matching identity must not turn the row into Alive"
        );
        assert!(instance_exists(&db, "host-agent"), "row must survive");
        assert!(stop_reasons(&db, "host-agent").is_empty(), "no stop event");
        cleanup(path);
    }

    /// The namespace check must not weaken reaping where the PID is meaningful.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn test_reap_stops_dead_pid_recorded_in_own_pid_namespace() {
        let _guard = wake_test_guard();
        let (db, path) = setup_test_db();
        let _own = force_own_pid_namespace();
        insert_with_pid_namespace(
            &db,
            "exited",
            DEAD_PID,
            "exited-process",
            Some(OWN_PID_NAMESPACE),
        );
        let row = db.get_instance_full("exited").unwrap().unwrap();

        assert_eq!(reap_if_process_gone(&db, &row), TrackedProcess::Reaped);
        assert!(!instance_exists(&db, "exited"));
        assert_eq!(
            stop_reasons(&db, "exited"),
            vec!["process_exit".to_string()]
        );
        cleanup(path);
    }

    /// Rows written before `pid_namespace` existed keep the 0.7.31 behaviour:
    /// a gone PID is reaped, whatever namespace the caller runs in.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn test_reap_stops_dead_pid_of_legacy_row_without_pid_namespace() {
        let _guard = wake_test_guard();
        let (db, path) = setup_test_db();
        insert_with_pid_namespace(&db, "legacy", DEAD_PID, "exited-process", None);
        let row = db.get_instance_full("legacy").unwrap().unwrap();

        assert_eq!(reap_if_process_gone(&db, &row), TrackedProcess::Reaped);
        assert!(!instance_exists(&db, "legacy"));
        assert_eq!(
            stop_reasons(&db, "legacy"),
            vec!["process_exit".to_string()]
        );
        cleanup(path);
    }

    /// The router's periodic sweep runs in whatever process calls hcom, so it
    /// must spare foreign-namespace rows while still reaping its own.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn test_throttled_sweep_spares_row_from_foreign_pid_namespace() {
        let _guard = wake_test_guard();
        let (db, path) = setup_test_db();
        let _own = force_own_pid_namespace();
        insert_with_pid_namespace(
            &db,
            "host-agent",
            DEAD_PID,
            "linux:host-boot:12345",
            Some(FOREIGN_PID_NAMESPACE),
        );
        insert_with_pid_namespace(
            &db,
            "exited",
            DEAD_PID,
            "exited-process",
            Some(OWN_PID_NAMESPACE),
        );

        assert_eq!(reap_dead_processes_throttled(&db), 1);
        assert!(instance_exists(&db, "host-agent"), "foreign row kept");
        assert!(stop_reasons(&db, "host-agent").is_empty());
        assert!(!instance_exists(&db, "exited"), "own dead row reaped");
        cleanup(path);
    }

    /// `hcom list` cleanup: same contract as the sweep.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn test_cleanup_spares_row_from_foreign_pid_namespace() {
        let _guard = wake_test_guard();
        let (db, path) = setup_test_db();
        let _own = force_own_pid_namespace();
        insert_with_pid_namespace(
            &db,
            "host-agent",
            DEAD_PID,
            "linux:host-boot:12345",
            Some(FOREIGN_PID_NAMESPACE),
        );
        insert_with_pid_namespace(
            &db,
            "exited",
            DEAD_PID,
            "exited-process",
            Some(OWN_PID_NAMESPACE),
        );

        let deleted = cleanup_stale_instances(&db, 3600, 3600);

        assert_eq!(deleted, 1);
        assert!(instance_exists(&db, "host-agent"), "foreign row kept");
        assert!(stop_reasons(&db, "host-agent").is_empty());
        assert!(!instance_exists(&db, "exited"), "own dead row reaped");
        cleanup(path);
    }

    /// A caller that can't read its own PID namespace can't tell whether a
    /// recorded one is its own, so it leaves such a row alone; rows that never
    /// recorded a namespace keep being reaped.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn test_reap_skips_row_with_pid_namespace_when_own_namespace_is_unreadable() {
        let _guard = wake_test_guard();
        let (db, path) = setup_test_db();
        insert_with_pid_namespace(
            &db,
            "recorded",
            DEAD_PID,
            "exited-process",
            Some(OWN_PID_NAMESPACE),
        );
        insert_with_pid_namespace(&db, "legacy", DEAD_PID, "exited-process", None);
        let recorded = db.get_instance_full("recorded").unwrap().unwrap();
        let legacy = db.get_instance_full("legacy").unwrap().unwrap();

        let _unreadable = crate::sys::process::test_pid_namespace::force_unreadable();

        assert_eq!(
            reap_if_process_gone(&db, &recorded),
            TrackedProcess::Unverifiable,
            "an unreadable own namespace can't confirm the recorded one"
        );
        assert!(instance_exists(&db, "recorded"), "row must survive");
        assert!(stop_reasons(&db, "recorded").is_empty(), "no stop event");
        assert_eq!(reap_if_process_gone(&db, &legacy), TrackedProcess::Reaped);
        cleanup(path);
    }

    /// The clock-based cleanup lets a live PID win over staleness; for a PID
    /// recorded in another namespace it can't probe liveness, so the row stays.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn test_cleanup_clock_spares_stale_row_from_foreign_pid_namespace() {
        let _guard = wake_test_guard();
        let (db, path) = setup_test_db();
        insert_stale_active(&db, "host-agent", 3700, 3700, DEAD_PID);
        // The namespace is stored beside the identity, as a writer does.
        db.conn()
            .execute(
                "UPDATE instances SET launch_context = ? WHERE name = 'host-agent'",
                rusqlite::params![
                    serde_json::json!({
                        "pid_identity": "linux:host-boot:12345",
                        "pid_namespace": FOREIGN_PID_NAMESPACE,
                    })
                    .to_string()
                ],
            )
            .unwrap();
        insert_stale_active(&db, "legacy", 3700, 3700, DEAD_PID);

        let deleted = cleanup_stale_instances(&db, 3600, 3600);

        assert_eq!(deleted, 1);
        assert!(instance_exists(&db, "host-agent"), "foreign row kept");
        assert!(stop_reasons(&db, "host-agent").is_empty());
        assert!(!instance_exists(&db, "legacy"), "legacy dead row reaped");
        cleanup(path);
    }

    #[test]
    fn test_instance_pid_reused() {
        let _guard = wake_test_guard();
        let (db, path) = setup_test_db();
        let pid = std::process::id();
        let row = |name: &str| db.get_instance_full(name).unwrap().unwrap();

        insert_stale_active(&db, "mine", 0, 0, pid as i64);
        db.update_instance_pid("mine", pid).unwrap();
        assert!(!row("mine").pid_reused(pid));

        insert_with_identity(&db, "reused", pid, "previous-boot-process");
        let reused = row("reused");
        assert!(reused.pid_reused(pid));
        // Decided from the snapshot: deleting the row doesn't change it.
        db.delete_instance("reused").unwrap();
        assert!(reused.pid_reused(pid));

        // Gone is not reused: its group/pane may still need cleanup.
        insert_with_identity(&db, "gone", DEAD_PID as u32, "exited-process");
        assert!(!row("gone").pid_reused(DEAD_PID as u32));

        // No stored identity: can't tell, behave as before identities existed.
        insert_stale_active(&db, "legacy", 0, 0, pid as i64);
        assert!(!row("legacy").pid_reused(pid));
        cleanup(path);
    }

    /// A headless runner whose group leader died must still have its group
    /// signalled on stop, or the children it left behind run on unowned.
    #[cfg(unix)]
    #[test]
    fn test_stop_signals_group_of_dead_headless_leader() {
        use std::io::BufRead;
        use std::os::unix::process::CommandExt;
        let _guard = wake_test_guard();
        let (db, path) = setup_test_db();

        let mut leader = std::process::Command::new("sh")
            .args(["-c", "sleep 30 & echo $!; exit 0"])
            .stdout(std::process::Stdio::piped())
            .process_group(0)
            .spawn()
            .unwrap();
        let leader_pid = leader.id();
        let mut line = String::new();
        std::io::BufReader::new(leader.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        let child_pid: u32 = line.trim().parse().unwrap();
        leader.wait().unwrap();
        assert!(crate::sys::process::is_alive(child_pid));

        insert_with_identity(&db, "runner", leader_pid, "exited-leader");
        db.conn()
            .execute(
                "UPDATE instances SET background = 1 WHERE name = 'runner'",
                [],
            )
            .unwrap();

        crate::hooks::common::stop_instance(&db, "runner", "test", "killed");

        // The orphaned child is reaped by PID 1; where that is slow (minimal
        // containers) a terminated child lingers as a zombie, which kill(0)
        // still reports. Count a zombie as gone.
        let running = |pid: u32| {
            crate::sys::process::is_alive(pid)
                && std::process::Command::new("ps")
                    .args(["-o", "stat=", "-p", &pid.to_string()])
                    .output()
                    .map(|o| {
                        !String::from_utf8_lossy(&o.stdout)
                            .trim_start()
                            .starts_with('Z')
                    })
                    .unwrap_or(true)
        };
        let mut child_gone = false;
        for _ in 0..30 {
            if !running(child_pid) {
                child_gone = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        if !child_gone {
            unsafe { libc::kill(child_pid as i32, libc::SIGKILL) };
        }
        assert!(
            child_gone,
            "surviving child of a dead leader was not signalled"
        );
        cleanup(path);
    }

    /// A headless row whose PID now belongs to an unrelated process must be
    /// stopped without signalling that process's group.
    #[cfg(unix)]
    #[test]
    fn test_stop_does_not_signal_reused_headless_pid() {
        use std::os::unix::process::CommandExt;
        let _guard = wake_test_guard();
        let (db, path) = setup_test_db();

        let mut bystander = std::process::Command::new("sleep")
            .arg("30")
            .process_group(0)
            .spawn()
            .unwrap();
        let pid = bystander.id();
        insert_with_identity(&db, "ghost", pid, "previous-boot-process");
        db.conn()
            .execute(
                "UPDATE instances SET background = 1 WHERE name = 'ghost'",
                [],
            )
            .unwrap();

        crate::hooks::common::stop_instance(&db, "ghost", "test", "killed");

        std::thread::sleep(std::time::Duration::from_millis(200));
        let still_running = bystander.try_wait().unwrap().is_none();
        let _ = bystander.kill();
        let _ = bystander.wait();
        assert!(still_running, "stop signalled a process it doesn't own");
        assert!(!instance_exists(&db, "ghost"));
        cleanup(path);
    }

    #[test]
    fn test_cleanup_reaps_stale_instance_with_dead_pid() {
        let _guard = wake_test_guard();
        let (db, path) = setup_test_db();

        insert_stale_active(&db, "dead", 3700, 2400, DEAD_PID);

        let deleted = cleanup_stale_instances(&db, 3600, 3600);

        assert_eq!(deleted, 1);
        assert!(!instance_exists(&db, "dead"));
        cleanup(path);
    }

    #[test]
    fn test_cleanup_reaps_every_expired_instance_in_one_pass() {
        let _guard = wake_test_guard();
        let (db, path) = setup_test_db();

        insert_stale_active(&db, "dead1", 3700, 3700, DEAD_PID);
        insert_stale_active(&db, "dead2", 3800, 3800, DEAD_PID);
        insert_stale_active(&db, "dead3", 3900, 3900, DEAD_PID);

        let deleted = cleanup_stale_instances(&db, 3600, 3600);

        assert_eq!(deleted, 3, "one pass should not leave expired rows behind");
        cleanup(path);
    }

    #[test]
    fn test_cleanup_honors_wake_grace_published_by_another_process() {
        let _guard = wake_test_guard();
        let (db, path) = setup_test_db();

        insert_stale_active(&db, "sleeper", 3700, 2400, DEAD_PID);

        // What a delivery loop writes the moment it observes a wake.
        let grace_until = now_epoch_f64() + WAKE_GRACE_PERIOD;
        db.kv_set("_wake_grace_until", Some(&grace_until.to_string()))
            .unwrap();

        let deleted = cleanup_stale_instances(&db, 3600, 3600);

        assert_eq!(deleted, 0, "cleanup must yield to a published wake window");
        assert!(instance_exists(&db, "sleeper"));

        reset_wake_state_for_test();
        cleanup(path);
    }

    #[test]
    fn test_beacon_gap_grace_arms_once_per_beacon_value() {
        let _guard = wake_test_guard();
        let (db, path) = setup_test_db();

        insert_stale_active(&db, "dead", 3700, 3700, DEAD_PID);

        // A beacon frozen by the last delivery loop exiting: the gap sits in
        // the wake range but no wake is coming.
        let frozen = now_epoch_f64() - 120.0;
        db.kv_set("_wake_last_wall", Some(&frozen.to_string()))
            .unwrap();

        assert_eq!(
            cleanup_stale_instances(&db, 3600, 3600),
            0,
            "first sighting of a beacon gap should still grace"
        );
        assert!(instance_exists(&db, "dead"));

        // A later `hcom list` is a fresh process, so it starts from a clean
        // WAKE_STATE and re-reads the same unchanged beacon.
        reset_wake_state_for_test();

        assert_eq!(
            cleanup_stale_instances(&db, 3600, 3600),
            1,
            "an unchanged beacon must not keep suppressing cleanup"
        );
        assert!(!instance_exists(&db, "dead"));

        reset_wake_state_for_test();
        cleanup(path);
    }

    #[test]
    fn test_beacon_gap_grace_covers_sleeps_longer_than_an_hour() {
        let _guard = wake_test_guard();
        let (db, path) = setup_test_db();

        // No PID, so the liveness gate cannot protect this row — the beacon is
        // the only thing standing between an overnight sleep and a reclaim.
        insert_stale_active(&db, "adopted", 7300, 7300, DEAD_PID);
        db.conn()
            .execute(
                "UPDATE instances SET pid = NULL WHERE name = 'adopted'",
                rusqlite::params![],
            )
            .unwrap();

        let slept_two_hours = now_epoch_f64() - 7200.0;
        db.kv_set("_wake_last_wall", Some(&slept_two_hours.to_string()))
            .unwrap();

        assert_eq!(
            cleanup_stale_instances(&db, 3600, 3600),
            0,
            "a multi-hour sleep is still a wake worth gracing"
        );
        assert!(instance_exists(&db, "adopted"));

        reset_wake_state_for_test();
        cleanup(path);
    }

    #[test]
    fn liveness_worst_age_meets_consumers() {
        let _guard = wake_test_guard();
        let (db, path) = setup_test_db();
        let now = now_epoch_i64();
        let worst = crate::delivery::LIVENESS_WORST_AGE_SECS;

        // Heartbeat: a listening pty seat (tcp_mode=1) at the worst age stays listening.
        let listening = |age: i64| InstanceRow {
            name: "seat".into(),
            status: ST_LISTENING.into(),
            status_time: now - 3600,
            last_stop: now - age,
            tcp_mode: 1,
            ..default_instance()
        };
        let ok = get_instance_status(&listening(worst), &db);
        assert_eq!(ok.status, ST_LISTENING);
        let stale = get_instance_status(&listening(36), &db);
        assert_eq!(stale.status, ST_INACTIVE, "negative control: 36 s is stale");
        assert_eq!(stale.context, "stale");

        // Beacon: a gap of the worst age does not arm the wake grace.
        db.kv_set(
            "_wake_last_wall",
            Some(&(now_epoch_f64() - worst as f64).to_string()),
        )
        .unwrap();
        assert!(!is_in_wake_grace_shared(&db));
        reset_wake_state_for_test();
        db.kv_set(
            "_wake_last_wall",
            Some(&(now_epoch_f64() - 31.0).to_string()),
        )
        .unwrap();
        assert!(
            is_in_wake_grace_shared(&db),
            "negative control: 31 s arms the grace"
        );

        // Orphan prune: endpoint rows refreshed at the worst age survive.
        let seed = |age: f64| {
            db.conn()
                .execute("DELETE FROM notify_endpoints", [])
                .unwrap();
            for kind in ["pty", "inject"] {
                db.conn()
                    .execute(
                        "INSERT INTO notify_endpoints (instance, kind, port, updated_at)
                         VALUES ('ghost', ?1, 4000, ?2)",
                        rusqlite::params![kind, now_epoch_f64() - age],
                    )
                    .unwrap();
            }
        };
        seed(worst as f64);
        assert_eq!(
            db.prune_orphan_endpoints(ORPHAN_ENDPOINT_GRACE_SECS)
                .unwrap(),
            0
        );
        seed(61.0);
        assert_eq!(
            db.prune_orphan_endpoints(ORPHAN_ENDPOINT_GRACE_SECS)
                .unwrap(),
            2,
            "negative control: 61 s old orphans are pruned"
        );
        cleanup(path);
    }

    #[test]
    fn test_publishing_wake_grace_leaves_state_a_one_shot_can_read() {
        let _guard = wake_test_guard();
        let (db, path) = setup_test_db();

        is_in_wake_grace_publishing(&db);

        assert!(
            db.kv_get("_wake_last_wall").unwrap().is_some(),
            "long-lived loops must publish the liveness beacon"
        );
        cleanup(path);
    }

    #[test]
    fn test_wake_grace_republished_after_rolled_back_publish() {
        let _guard = wake_test_guard();
        let (db, path) = setup_test_db();

        // Make the next sample look like a wake: 100 s of wall clock passed
        // against ~0 s of monotonic time.
        {
            let mut state = WAKE_STATE.lock().unwrap();
            state.last_mono = Some(Instant::now());
            state.last_wall = now_epoch_f64() - 100.0;
        }

        // The refresh that observes the wake is rolled back.
        let rolled_back: anyhow::Result<()> = db.with_write_scope(|| {
            assert!(is_in_wake_grace_publishing(&db));
            anyhow::bail!("commit failed")
        });
        assert!(rolled_back.is_err());
        assert!(
            db.kv_get("_wake_grace_until").unwrap().is_none(),
            "the failed scope must not have persisted the window"
        );

        // The in-memory deadline survives the rollback; capture it as wall time.
        let deadline_wall = {
            let state = WAKE_STATE.lock().unwrap();
            let deadline = state.grace_until_mono.expect("grace armed in memory");
            now_epoch_f64()
                + deadline
                    .saturating_duration_since(Instant::now())
                    .as_secs_f64()
        };

        // Long enough that a restarted window would be detectably later.
        std::thread::sleep(std::time::Duration::from_millis(1500));

        // The retry sees no drift of its own but must still publish the window.
        db.with_write_scope(|| {
            is_in_wake_grace_publishing(&db);
            Ok(())
        })
        .unwrap();
        let published: f64 = db
            .kv_get("_wake_grace_until")
            .unwrap()
            .expect("remaining grace is republished")
            .parse()
            .unwrap();
        assert!(
            (published - deadline_wall).abs() < 0.5,
            "deadline is not extended: published {published}, original {deadline_wall}"
        );
        cleanup(path);
    }

    #[test]
    fn test_wake_grace_publish_never_shortens_stored_window() {
        let _guard = wake_test_guard();
        let (db, path) = setup_test_db();

        // This process's in-memory deadline: ~WAKE_GRACE_PERIOD from now.
        {
            let mut state = WAKE_STATE.lock().unwrap();
            state.last_mono = Some(Instant::now());
            state.last_wall = now_epoch_f64() - 100.0;
        }
        db.with_write_scope(|| {
            is_in_wake_grace_publishing(&db);
            Ok(())
        })
        .unwrap();

        // Another process stored a later deadline; a publish must not lower it.
        let later = now_epoch_f64() + WAKE_GRACE_PERIOD + 30.0;
        db.kv_set("_wake_grace_until", Some(&later.to_string()))
            .unwrap();
        db.with_write_scope(|| {
            is_in_wake_grace_publishing(&db);
            Ok(())
        })
        .unwrap();
        let stored: f64 = db
            .kv_get("_wake_grace_until")
            .unwrap()
            .unwrap()
            .parse()
            .unwrap();
        assert!((stored - later).abs() < 1e-6, "later window was lowered");

        // An earlier stored deadline is raised to this process's later one.
        let earlier = now_epoch_f64() + 5.0;
        db.kv_set("_wake_grace_until", Some(&earlier.to_string()))
            .unwrap();
        db.with_write_scope(|| {
            is_in_wake_grace_publishing(&db);
            Ok(())
        })
        .unwrap();
        let stored: f64 = db
            .kv_get("_wake_grace_until")
            .unwrap()
            .unwrap()
            .parse()
            .unwrap();
        assert!(
            stored > earlier + 30.0,
            "later in-memory window not published"
        );
        cleanup(path);
    }

    #[test]
    fn test_shared_wake_grace_never_publishes() {
        let _guard = wake_test_guard();
        let (db, path) = setup_test_db();

        is_in_wake_grace_shared(&db);

        assert!(
            db.kv_get("_wake_last_wall").unwrap().is_none(),
            "a one-shot writing the beacon would grace every later invocation"
        );
        cleanup(path);
    }

    #[test]
    fn test_active_status_survives_heartbeat_gap_within_grace() {
        let _guard = wake_test_guard();
        let (db, path) = setup_test_db();
        let now = now_epoch_i64();

        let data = InstanceRow {
            name: "busy".into(),
            status: ST_ACTIVE.into(),
            status_context: "tool:Bash".into(),
            status_time: now - 3700,
            last_stop: now - (ACTIVE_HEARTBEAT_GRACE - 20),
            tcp_mode: 1,
            ..default_instance()
        };

        let computed = get_instance_status(&data, &db);

        assert_eq!(
            computed.status, ST_ACTIVE,
            "a heartbeat inside the grace window still proves life"
        );
        cleanup(path);
    }

    #[test]
    fn test_active_status_goes_stale_past_heartbeat_grace() {
        let _guard = wake_test_guard();
        let (db, path) = setup_test_db();
        let now = now_epoch_i64();

        let data = InstanceRow {
            name: "gone".into(),
            status: ST_ACTIVE.into(),
            status_context: "tool:Bash".into(),
            status_time: now - 3700,
            last_stop: now - (ACTIVE_HEARTBEAT_GRACE + 60),
            tcp_mode: 1,
            ..default_instance()
        };

        let computed = get_instance_status(&data, &db);

        assert_eq!(computed.status, ST_INACTIVE);
        assert_eq!(computed.context, "stale");
        cleanup(path);
    }

    fn default_instance() -> InstanceRow {
        InstanceRow {
            name: String::new(),
            session_id: None,
            parent_session_id: None,
            parent_name: None,
            agent_id: None,
            tag: None,
            last_event_id: 0,
            last_stop: 0,
            status: ST_INACTIVE.into(),
            status_time: 0,
            last_seen: 0,
            status_context: String::new(),
            status_detail: String::new(),
            directory: String::new(),
            created_at: 0.0,
            transcript_path: String::new(),
            tool: "claude".into(),
            background: 0,
            background_log_file: String::new(),
            tcp_mode: 0,
            wait_timeout: None,
            subagent_timeout: None,
            hints: None,
            origin_device_id: None,
            pid: None,
            launch_args: None,
            terminal_preset_requested: None,
            terminal_preset_effective: None,
            launch_context: None,
            name_announced: 0,
            idle_since: None,
        }
    }

    #[test]
    fn test_status_launching_new() {
        let (db, path) = setup_test_db();
        let now = now_epoch_i64();

        let data = InstanceRow {
            name: "test".into(),
            status: ST_INACTIVE.into(),
            status_context: "new".into(),
            created_at: now as f64,
            ..default_instance()
        };

        let result = get_instance_status(&data, &db);
        assert_eq!(result.status, ST_LAUNCHING);
        assert_eq!(result.context, "new");
        cleanup(path);
    }

    #[test]
    fn test_status_launch_failed() {
        let (db, path) = setup_test_db();
        let now = now_epoch_i64();

        let data = InstanceRow {
            name: "test".into(),
            status: ST_INACTIVE.into(),
            status_context: "new".into(),
            created_at: (now - LAUNCH_PLACEHOLDER_TIMEOUT - 1) as f64,
            ..default_instance()
        };

        let result = get_instance_status(&data, &db);
        assert_eq!(result.status, ST_INACTIVE);
        assert_eq!(result.context, "launch_failed");
        cleanup(path);
    }

    #[test]
    fn test_set_status_logs_duplicate_status_events() {
        let (db, path) = setup_test_db();
        let mut row = serde_json::Map::new();
        row.insert("name".into(), serde_json::json!("luna"));
        row.insert("tool".into(), serde_json::json!("claude"));
        row.insert("status".into(), serde_json::json!(ST_LISTENING));
        row.insert("status_context".into(), serde_json::json!(""));
        row.insert("status_detail".into(), serde_json::json!(""));
        row.insert("status_time".into(), serde_json::json!(1));
        row.insert("last_stop".into(), serde_json::json!(0));
        row.insert("created_at".into(), serde_json::json!(1.0));
        db.save_instance_named("luna", &row).unwrap();

        set_status(&db, "luna", ST_LISTENING, "", Default::default());
        set_status(&db, "luna", ST_LISTENING, "", Default::default());

        let event_count: i64 = db
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM events WHERE type = 'status' AND instance = 'luna'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(event_count, 2);

        cleanup(path);
    }

    #[test]
    fn test_finalize_launch_failure_detail_uses_fallback() {
        let (db, path) = setup_test_db();
        let now = now_epoch_i64();

        let mut row = serde_json::Map::new();
        row.insert("name".into(), serde_json::json!("test"));
        row.insert("status".into(), serde_json::json!(ST_INACTIVE));
        row.insert("status_context".into(), serde_json::json!("new"));
        row.insert(
            "created_at".into(),
            serde_json::json!((now - LAUNCH_PLACEHOLDER_TIMEOUT - 1) as f64),
        );
        row.insert("status_time".into(), serde_json::json!(0));
        row.insert("tool".into(), serde_json::json!("codex"));
        db.save_instance_named("test", &row).unwrap();

        let data = InstanceRow {
            name: "test".into(),
            status: ST_INACTIVE.into(),
            status_context: "new".into(),
            created_at: (now - LAUNCH_PLACEHOLDER_TIMEOUT - 1) as f64,
            ..default_instance()
        };

        let detail = finalize_launch_failure_detail(
            &db,
            &data,
            Some("process exited before startup completed (exit code 1)"),
        );
        assert_eq!(
            detail.as_deref(),
            Some("process exited before startup completed (exit code 1)")
        );

        let stored = db.get_instance_full("test").unwrap().unwrap();
        assert_eq!(stored.status_context, "launch_failed");
        assert_eq!(
            stored.status_detail,
            "process exited before startup completed (exit code 1)"
        );
        cleanup(path);
    }

    #[test]
    fn test_finalize_launch_failure_detail_leaves_fresh_placeholder_launching() {
        let (db, path) = setup_test_db();
        let now = now_epoch_i64();

        let mut row = serde_json::Map::new();
        row.insert("name".into(), serde_json::json!("test"));
        row.insert("status".into(), serde_json::json!(ST_INACTIVE));
        row.insert("status_context".into(), serde_json::json!("new"));
        row.insert("created_at".into(), serde_json::json!(now as f64));
        row.insert("status_time".into(), serde_json::json!(0));
        row.insert("tool".into(), serde_json::json!("codex"));
        db.save_instance_named("test", &row).unwrap();

        let data = InstanceRow {
            name: "test".into(),
            status: ST_INACTIVE.into(),
            status_context: "new".into(),
            created_at: now as f64,
            ..default_instance()
        };

        let detail = finalize_launch_failure_detail(&db, &data, None);
        assert_eq!(detail, None);

        let stored = db.get_instance_full("test").unwrap().unwrap();
        assert_eq!(stored.status_context, "new");
        cleanup(path);
    }

    #[test]
    fn test_parse_tmux_launch_failure_output_prefers_error() {
        let captured = "\
Starting Codex...
WARNING: proceeding, even though we could not update PATH: Operation not permitted (os error 1)
Error: Operation not permitted (os error 1)
";

        let result = parse_tmux_launch_failure_output(captured, "codex");
        assert_eq!(
            result.as_deref(),
            Some(
                "Error: Operation not permitted (os error 1) Fully reset tmux first (`tmux kill-server`), then start a fresh tmux server with approval/escalation (for example: `tmux new-session -d -s hcom-external`), then retry."
            )
        );
    }

    #[test]
    fn test_parse_tmux_launch_failure_output_falls_back_to_warning() {
        let captured = "\
Starting Codex...
WARNING: proceeding, even though we could not update PATH: Operation not permitted (os error 1)
";

        let result = parse_tmux_launch_failure_output(captured, "codex");
        assert_eq!(
            result.as_deref(),
            Some(
                "WARNING: proceeding, even though we could not update PATH: Operation not permitted (os error 1) Fully reset tmux first (`tmux kill-server`), then start a fresh tmux server with approval/escalation (for example: `tmux new-session -d -s hcom-external`), then retry."
            )
        );
    }

    #[test]
    fn test_status_listening_fresh_heartbeat() {
        let (db, path) = setup_test_db();
        let now = now_epoch_i64();

        let data = InstanceRow {
            name: "test".into(),
            status: ST_LISTENING.into(),
            status_time: now - 5,
            last_stop: now - 2,
            tcp_mode: 1,
            ..default_instance()
        };

        let result = get_instance_status(&data, &db);
        assert_eq!(result.status, ST_LISTENING);
        assert_eq!(result.age_string, "now");
        cleanup(path);
    }

    #[test]
    fn test_status_listening_stale_heartbeat() {
        let _guard = wake_test_guard();
        let (db, path) = setup_test_db();
        let now = now_epoch_i64();

        let data = InstanceRow {
            name: "test".into(),
            status: ST_LISTENING.into(),
            status_time: now - 100,
            last_stop: now - 100,
            tcp_mode: 1,
            ..default_instance()
        };

        let result = get_instance_status(&data, &db);
        assert_eq!(result.status, ST_INACTIVE);
        assert!(
            result.context.starts_with("stale"),
            "context should be stale, got: {}",
            result.context
        );
        cleanup(path);
    }

    #[test]
    fn test_status_active_stale_activity() {
        let _guard = wake_test_guard();
        let (db, path) = setup_test_db();
        let now = now_epoch_i64();

        let data = InstanceRow {
            name: "test".into(),
            status: ST_ACTIVE.into(),
            status_context: "tool:Bash".into(),
            status_time: now - STATUS_ACTIVITY_TIMEOUT - 10,
            last_stop: 0,
            ..default_instance()
        };

        let result = get_instance_status(&data, &db);
        assert_eq!(result.status, ST_INACTIVE);
        assert!(result.context.starts_with("stale"));
        cleanup(path);
    }

    #[test]
    fn test_status_remote_instance_trusted() {
        let (db, path) = setup_test_db();
        let now = now_epoch_i64();

        let data = InstanceRow {
            name: "test".into(),
            status: ST_LISTENING.into(),
            status_time: now - 100,
            last_stop: 0,
            origin_device_id: Some("device-abc".into()),
            ..default_instance()
        };

        let result = get_instance_status(&data, &db);
        assert_eq!(result.status, ST_LISTENING);
        cleanup(path);
    }

    #[test]
    fn test_status_descriptions() {
        assert_eq!(
            get_status_description(ST_ACTIVE, "tool:Bash"),
            "active: Bash"
        );
        assert_eq!(
            get_status_description(ST_ACTIVE, "deliver:luna"),
            "active: msg from luna"
        );
        assert_eq!(get_status_description(ST_ACTIVE, ""), "active");
        assert_eq!(get_status_description(ST_LISTENING, ""), "listening");
        assert_eq!(
            get_status_description(ST_LISTENING, "tui:not-ready"),
            "listening: blocked"
        );
        assert_eq!(
            get_status_description(ST_BLOCKED, ""),
            "blocked: permission needed"
        );
        assert_eq!(
            get_status_description(ST_INACTIVE, "stale:listening"),
            "inactive: stale"
        );
        assert_eq!(
            get_status_description(ST_INACTIVE, "exit:timeout"),
            "inactive: timeout"
        );
    }

    #[test]
    fn test_cleanup_stale_placeholders_deletes_old() {
        crate::config::Config::init();
        let (db, path) = setup_test_db();

        let old_time = now_epoch_f64() - 200.0;
        let mut data = serde_json::Map::new();
        data.insert("name".into(), serde_json::json!("stale"));
        data.insert("status".into(), serde_json::json!("pending"));
        data.insert("status_context".into(), serde_json::json!("new"));
        data.insert("created_at".into(), serde_json::json!(old_time));
        db.save_instance_named("stale", &data).unwrap();

        let deleted = cleanup_stale_placeholders(&db);
        assert_eq!(deleted, 1);
        assert!(db.get_instance_full("stale").unwrap().is_none());
        let placeholder: i64 = db
            .conn()
            .query_row(
                "SELECT COALESCE(json_extract(data, '$.placeholder'), 0)
                 FROM events
                 WHERE type = 'life' AND instance = 'stale'
                 ORDER BY id DESC LIMIT 1",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(placeholder, 1);

        cleanup(path);
    }

    #[test]
    fn test_cleanup_stale_placeholders_keeps_fresh() {
        crate::config::Config::init();
        let (db, path) = setup_test_db();

        let now = now_epoch_f64();
        let mut data = serde_json::Map::new();
        data.insert("name".into(), serde_json::json!("fresh"));
        data.insert("status".into(), serde_json::json!("pending"));
        data.insert("status_context".into(), serde_json::json!("new"));
        data.insert("created_at".into(), serde_json::json!(now));
        db.save_instance_named("fresh", &data).unwrap();

        let deleted = cleanup_stale_placeholders(&db);
        assert_eq!(deleted, 0);
        assert!(db.get_instance_full("fresh").unwrap().is_some());

        cleanup(path);
    }

    #[test]
    fn test_cleanup_stale_placeholders_skips_non_placeholder() {
        crate::config::Config::init();
        let (db, path) = setup_test_db();

        let old_time = now_epoch_f64() - 200.0;
        let mut data = serde_json::Map::new();
        data.insert("name".into(), serde_json::json!("real"));
        data.insert("session_id".into(), serde_json::json!("sess-1"));
        data.insert("status".into(), serde_json::json!("pending"));
        data.insert("status_context".into(), serde_json::json!("new"));
        data.insert("created_at".into(), serde_json::json!(old_time));
        db.save_instance_named("real", &data).unwrap();

        let deleted = cleanup_stale_placeholders(&db);
        assert_eq!(deleted, 0);
        assert!(db.get_instance_full("real").unwrap().is_some());

        cleanup(path);
    }
}
