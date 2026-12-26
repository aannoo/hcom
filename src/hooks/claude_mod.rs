//! Native Claude wakes (default delivery). Classic hooks own the queue and acknowledgements.

use std::path::PathBuf;
use std::time::Duration;

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::db::HcomDb;
use crate::hooks::runtime;
use crate::shared::context::HcomContext;
use crate::shared::time::now_epoch_f64;

/// Longest one poll process waits for a wake. Every event that needs the mod
/// (mail, turning idle, a session switch, a stop) wakes it, so this only sets
/// how often an idle session starts a new process.
const MAX_WAIT: Duration = Duration::from_secs(60);
/// Wait for a mod that passes no `--wait`: one loaded before an hcom upgrade
/// still stops its polls after 30 s.
const DEFAULT_WAIT: Duration = Duration::from_secs(10);
/// How often an ownerless poll looks for an owner.
const UNOWNED_CHECK: Duration = Duration::from_secs(if cfg!(test) { 0 } else { 2 });
// Allow `MAX_WAIT`, SQLite contention, and process startup to complete.
const HEALTH_TIMEOUT: f64 = 100.0;
/// Time after SessionStart binds the session for the mod to load and first poll.
const CONNECT_GRACE: Duration = Duration::from_secs(15);
/// Launch env and `claude_delivery` config values; the launch freezes one.
pub const DELIVERY_ENV: &str = "HCOM_CLAUDE_DELIVERY";
const INJECT_HINT: &str = "hcom config claude_delivery inject";

/// Whether this process was launched with native (mod) delivery.
pub fn launched_native() -> bool {
    std::env::var(DELIVERY_ENV).as_deref() == Ok("native")
}

/// There is no automatic PTY fallback; every failure names the opt-out instead.
fn opt_out(name: &str) -> String {
    format!(
        "messages stay queued until a prompt is typed in Claude; to use inject delivery: \
         {INJECT_HINT}, then hcom kill {name} and hcom r {name}"
    )
}

/// Managed `disableSideloadFlags` makes Claude exit at startup on hcom's
/// `--plugin-dir`. Recognized from Claude's own message, which covers every
/// managed source (files, MDM, server-managed) without reading any of them.
pub fn launch_failure_hint(output: &str) -> Option<String> {
    sideload_hint(launched_native(), output)
}

fn sideload_hint(native: bool, output: &str) -> Option<String> {
    // The screen tail wraps long lines, so match the unwrapped text.
    let unwrapped: String = output.chars().filter(|c| !c.is_whitespace()).collect();
    (native && unwrapped.contains("disableSideloadFlags")).then(|| {
        format!(
            "hcom: Claude's managed settings (disableSideloadFlags) block the --plugin-dir \
             that native delivery needs. Switch to inject delivery: {INJECT_HINT}"
        )
    })
}

#[derive(Serialize, Deserialize)]
struct ModState {
    name: String,
    /// Time of the last fully successful poll cycle; 0 until the first one.
    checked_at: f64,
    error: Option<String>,
    submission_failed: bool,
    // Survives module reloads: never enqueue repeated wakes without hook progress.
    attempted_cursor: Option<i64>,
    #[serde(default)]
    attempted_at: Option<f64>,
    /// First load for this session; the first cycle may wait up to WAIT.
    #[serde(default)]
    started_at: f64,
}

pub fn session_prefix(session: &str) -> String {
    format!("claude_mod:{session}:")
}

fn key(session: &str, process: &str) -> String {
    format!("{}{process}", session_prefix(session))
}

fn state(db: &HcomDb, session: &str, process: &str) -> Result<Option<ModState>> {
    db.kv_get(&key(session, process))?
        .map(|value| serde_json::from_str(&value).map_err(Into::into))
        .transpose()
}

fn log(event: &str, session: &str, process: &str, name: &str, detail: &str) {
    crate::log::log_with_fields(
        if event.contains("failed") || event.contains("unavailable") {
            "WARN"
        } else {
            "INFO"
        },
        "hooks",
        event,
        detail,
        &[
            ("session_id", session),
            ("process_id", process),
            ("instance", name),
        ],
    );
}

/// Surface mod health without changing the transport or consuming any messages.
pub fn report_health(db: &HcomDb, process: &str, name: &str) -> Result<()> {
    let Some(row) = db.get_instance_full(name)? else {
        return Ok(());
    };
    // Active/blocked hook status already explains why idle delivery is waiting.
    if !db.is_idle(name) {
        return Ok(());
    }
    // The mod can only connect once SessionStart binds this process's session,
    // and a slow Claude boot can take longer than any fixed grace. Writing a
    // gate status before then also replaces the launch status SessionStart
    // needs to recognise the fresh launch.
    let Some((session, bound_at)) = db.get_process_session_since(process)? else {
        return Ok(());
    };
    if row.session_id.as_deref() != Some(session.as_str()) {
        return Ok(());
    }
    let session = session.as_str();
    let current = state(db, session, process)?;
    let (context, detail) = match current.as_ref() {
        // Error first: a mod that fails every cycle never refreshes checked_at.
        Some(s) if s.error.is_some() => (
            "tui:mod-failed",
            format!(
                "mod error: {}; {}",
                s.error.as_deref().unwrap(),
                opt_out(name)
            ),
        ),
        // A new session (/clear, /resume) has not finished its first wait yet.
        Some(s) if s.checked_at == 0.0 && s.started_at + HEALTH_TIMEOUT >= now_epoch_f64() => {
            ("", String::new())
        }
        Some(s) if s.checked_at == 0.0 || s.checked_at + HEALTH_TIMEOUT < now_epoch_f64() => (
            "tui:mod-unavailable",
            format!(
                "Claude mod {}; check hcom.log; {}",
                if s.checked_at == 0.0 {
                    "has not completed a poll"
                } else {
                    "stopped polling"
                },
                opt_out(name)
            ),
        ),
        None if bound_at + CONNECT_GRACE.as_secs_f64() >= now_epoch_f64() => ("", String::new()),
        None => (
            "tui:mod-unavailable",
            format!(
                "Claude mod never connected (Claude Code older than 2.1.287, \
                 allowManagedModsOnly, or mods switched off by Anthropic); {}",
                opt_out(name)
            ),
        ),
        Some(s) if db.has_pending(name) && s.attempted_cursor == Some(db.get_cursor(name)) => {
            if s.attempted_at.is_some_and(|at| now_epoch_f64() - at > 10.0) {
                (
                    "tui:mod-unacknowledged",
                    format!(
                        "Claude has not acknowledged the mod wake (a menu may be open); {}",
                        opt_out(name)
                    ),
                )
            } else {
                (
                    "tui:mod-waiting",
                    "mod wake queued; waiting for Claude to accept it".into(),
                )
            }
        }
        Some(_) if db.has_pending(name) => (
            "tui:mod-waiting",
            "waiting for the mod to submit a wake".into(),
        ),
        Some(_) => ("", String::new()),
    };
    // These verdicts compare wall-clock times, which run on while the machine
    // sleeps. After a wake, keep the last verdict until the mod had time to poll.
    if matches!(context, "tui:mod-unavailable" | "tui:mod-unacknowledged")
        && crate::instance_lifecycle::is_in_wake_grace_shared(db)
    {
        return Ok(());
    }
    let detail = detail.as_str();
    if context.is_empty() && !row.status_context.starts_with("tui:mod-") {
        return Ok(());
    }
    if row.status_context != context || row.status_detail != detail {
        // The row may have left listening since is_idle; don't log a no-op.
        let applied = if context.is_empty() {
            db.clear_gate_status(name, &row.status_context)?;
            true
        } else {
            db.set_gate_status(name, context, detail)?
        };
        if !applied {
            return Ok(());
        }
        let event = if context.is_empty() {
            "claude.mod_ready".to_string()
        } else {
            format!(
                "claude.{}",
                context.trim_start_matches("tui:").replace('-', "_")
            )
        };
        log(&event, session, process, name, detail);
    }
    Ok(())
}

pub fn publish() -> Result<PathBuf> {
    Ok(runtime::publish_dir(
        "claude-mod",
        &[
            (
                ".claude-plugin/plugin.json",
                include_bytes!("../claude_mod/.claude-plugin/plugin.json"),
            ),
            (
                "hooks/hooks.json",
                include_bytes!("../claude_mod/hooks/hooks.json"),
            ),
            (
                "hooks/register.js",
                include_bytes!("../claude_mod/hooks/register.js"),
            ),
        ],
    )?)
}

pub fn dispatch(args: &[String]) -> (i32, String) {
    match poll(args) {
        Ok(value) => (0, value.to_string()),
        Err(error) => {
            crate::log::log_warn("hooks", "claude.mod_poll_failed", &error.to_string());
            (
                1,
                serde_json::json!({"error": error.to_string()}).to_string(),
            )
        }
    }
}

fn poll(args: &[String]) -> Result<serde_json::Value> {
    let ctx = HcomContext::from_os();
    let session = args
        .windows(2)
        .find(|pair| pair[0] == "--session-id")
        .map(|pair| pair[1].as_str())
        .ok_or_else(|| anyhow::anyhow!("Missing --session-id"))?;
    let Some(process) = ctx.process_id.as_deref() else {
        return Ok(serde_json::json!({"wake": false}));
    };
    let mut db = HcomDb::open()?;
    // Everything this process commits (ModState, plugin endpoint, gate status,
    // heartbeat) is rebuilt on the next cycle; no message, cursor or ack.
    db.relax_commit_sync();
    if let Some(event) = args
        .windows(2)
        .find(|pair| pair[0] == "--event")
        .map(|pair| pair[1].as_str())
    {
        let detail = args
            .windows(2)
            .find(|pair| pair[0] == "--detail")
            .map(|pair| pair[1].as_str())
            .unwrap_or("");
        record_report(&db, session, process, event, detail)?;
        if let Some(name) = validated_owner(&db, session, process)? {
            crate::notify::wake(&db, &name, &[crate::notify::WakeKind::Plugin]);
        }
        return Ok(serde_json::json!({"wake": false}));
    }

    // The JS side allows 30 s beyond the wait it asks for, or 30 s in all when
    // it asks for none: room for up to 8 s on each of the two write locks.
    db.set_busy_timeout(8000)?;
    let observe = args.iter().any(|arg| arg == "--observe");
    let wait = args
        .windows(2)
        .find(|pair| pair[0] == "--wait")
        .and_then(|pair| pair[1].parse().ok())
        .map_or(DEFAULT_WAIT, |secs| Duration::from_secs(secs).min(MAX_WAIT));
    if !wait_for_owner(&mut db, session, process, wait)? {
        return Ok(serde_json::json!({"wake": false}));
    }
    poll_cycle(&mut db, session, process, observe, |notify| {
        notify.wait(wait);
    })
}

/// Returns at once when hcom owns the session. Otherwise nothing can notify this
/// poll, so it watches for a binding and returns false when one appears or
/// `wait` ends. A background copy or a killed agent's session stays unowned for
/// good, and starting a process for each look would never stop.
fn wait_for_owner(db: &mut HcomDb, session: &str, process: &str, wait: Duration) -> Result<bool> {
    if validated_owner(db, session, process)?.is_some() {
        return Ok(true);
    }
    // The mod asks for one session: after /clear or /resume it must ask again.
    let binding = db.get_process_binding_full(process)?;
    let deadline = std::time::Instant::now() + wait;
    loop {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            return Ok(false);
        }
        std::thread::sleep(left.min(UNOWNED_CHECK));
        db.reconnect_if_stale();
        if db.get_process_binding_full(process)? != binding
            || validated_owner(db, session, process)?.is_some()
        {
            return Ok(false);
        }
    }
}

/// Wake the mod's poll when it has a wake to claim. The delivery loop calls this
/// every pass: status changes wake that loop but not the poll, which would
/// otherwise sleep out its wait after Stop.
pub fn wake_if_due(db: &HcomDb, process: &str, name: &str) -> Result<()> {
    if !db.has_pending(name) {
        return Ok(());
    }
    if let Some((Some(session), owner)) = db.get_process_binding_full(process)?
        && owner == name
        && let Some(current) = state(db, &session, process)?
        && wake_due(db, name, &current)
    {
        crate::notify::wake(db, name, &[crate::notify::WakeKind::Plugin]);
    }
    Ok(())
}

/// One poll cycle with two write locks: lock 1 loads the state, refreshes the
/// heartbeat and registers the plugin endpoint; lock 2 drops the endpoint and
/// completes the cycle in `finish`. Never hold a lock across `wait`.
fn poll_cycle(
    db: &mut HcomDb,
    session: &str,
    process: &str,
    observe: bool,
    wait: impl FnOnce(&crate::notify::NotifyServer),
) -> Result<serde_json::Value> {
    let notify = crate::notify::NotifyServer::new()?;
    let Some(current) = db.with_write_scope(|| {
        let Some(current) = load(db, session, process)? else {
            return Ok(None);
        };
        db.update_heartbeat(&current.name)?;
        db.upsert_notify_endpoint(&current.name, "plugin", notify.port())?;
        Ok(Some(current))
    })?
    else {
        return Ok(serde_json::json!({"wake": false}));
    };
    // The first cycle, and the first one after a failed poll or a system sleep,
    // finish at once so health does not take a whole wait to turn good.
    let settled = current.checked_at + HEALTH_TIMEOUT >= now_epoch_f64()
        && (current.error.is_none() || current.submission_failed);
    if observe || (settled && !wake_due(db, &current.name, &current)) {
        wait(&notify);
    }
    db.reconnect_if_stale();
    let finished = db.with_write_scope(|| {
        db.conn().execute(
            "DELETE FROM notify_endpoints WHERE instance = ?1 AND kind = 'plugin' AND port = ?2",
            rusqlite::params![current.name, notify.port()],
        )?;
        // Last step: a claimed wake is only committed with the healthy cycle.
        // The endpoint DELETE commits even when `finish` fails, as before.
        Ok(finish(db, session, process, !observe))
    })?;
    Ok(serde_json::json!({"wake": finished?}))
}

/// Records a mod report. Reports never count as a successful cycle, so they
/// neither refresh liveness nor clear an error.
fn record_report(
    db: &HcomDb,
    session: &str,
    process: &str,
    event: &str,
    detail: &str,
) -> Result<()> {
    db.with_write_scope(|| {
        let Some(mut current) = load(db, session, process)? else {
            log(&format!("claude.mod_{event}"), session, process, "", detail);
            return Ok(());
        };
        // Claude holds a submitted wake until the session is idle. When a turn
        // delivered the batch first (load() just saw the cursor move), the
        // hook blocks the late wake as having nothing pending: no failure.
        if event == "submission-failed" && current.attempted_cursor.is_none() {
            log(
                "claude.mod_stale_wake",
                session,
                process,
                &current.name,
                detail,
            );
            return report_health(db, process, &current.name);
        }
        if event == "submission-failed" || (event == "poll-failed" && !current.submission_failed) {
            current.error = Some(detail.chars().take(1000).collect());
            current.submission_failed = event == "submission-failed";
            db.kv_set(
                &key(session, process),
                Some(&serde_json::to_string(&current)?),
            )?;
        }
        log(
            &format!("claude.mod_{event}"),
            session,
            process,
            &current.name,
            detail,
        );
        report_health(db, process, &current.name)
    })
}

// Short write scopes serialize overlapping polls after a module reload. Never
// hold a database lock while waiting on TCP or on Claude's prompt submission.
// Loading records hook progress only; health changes belong to finish().
fn load(db: &HcomDb, session: &str, process: &str) -> Result<Option<ModState>> {
    db.with_write_scope(|| {
        // Only root hooks establish ownership; mod arguments cannot bind a session.
        let Some(name) = validated_owner(db, session, process)? else {
            return Ok(None);
        };
        let mut current = state(db, session, process)?
            .filter(|l| l.name == name)
            .unwrap_or(ModState {
                name,
                checked_at: 0.0,
                error: None,
                submission_failed: false,
                attempted_cursor: None,
                attempted_at: None,
                started_at: now_epoch_f64(),
            });
        if current
            .attempted_cursor
            .is_some_and(|cursor| cursor != db.get_cursor(&current.name))
        {
            log(
                "claude.mod_acknowledged",
                session,
                process,
                &current.name,
                "hook advanced the message cursor",
            );
            current.attempted_cursor = None;
            current.attempted_at = None;
            // Hook progress proves Claude accepts prompts again; the error
            // itself stays until a full poll cycle succeeds.
            current.submission_failed = false;
        }
        db.kv_set(
            &key(session, process),
            Some(&serde_json::to_string(&current)?),
        )?;
        Ok(Some(current))
    })
}

/// Completes a poll cycle atomically: claims a due wake, marks the mod healthy,
/// and clears a poll error. Any failure rolls all of it back.
fn finish(db: &HcomDb, session: &str, process: &str, claim: bool) -> Result<bool> {
    db.with_write_scope(|| {
        // /resume, /clear, stop, or reset can happen while the listener waits.
        let state_key = key(session, process);
        let Some(mut current) = load(db, session, process)? else {
            db.kv_set(&state_key, None)?;
            return Ok(false);
        };
        let name = current.name.clone();
        if current.checked_at == 0.0 {
            log(
                "claude.mod_connected",
                session,
                process,
                &name,
                "native delivery connected",
            );
        }
        current.checked_at = now_epoch_f64();
        if !current.submission_failed {
            current.error = None;
        }
        let wake = claim && wake_due(db, &name, &current);
        if wake {
            current.attempted_cursor = Some(db.get_cursor(&name));
            current.attempted_at = Some(now_epoch_f64());
            log(
                "claude.mod_wake_requested",
                session,
                process,
                &name,
                "native wake requested; queue awaits hook acknowledgement",
            );
        }
        db.kv_set(&state_key, Some(&serde_json::to_string(&current)?))?;
        report_health(db, process, &name)?;
        Ok(wake)
    })
}

fn wake_due(db: &HcomDb, name: &str, current: &ModState) -> bool {
    !current.submission_failed
        && db.is_idle(name)
        && db.has_pending(name)
        && current.attempted_cursor != Some(db.get_cursor(name))
}

fn validated_owner(db: &HcomDb, session: &str, process: &str) -> Result<Option<String>> {
    let Some((bound_session, name)) = db.get_process_binding_full(process)? else {
        return Ok(None);
    };
    if bound_session.as_deref() != Some(session)
        || db.get_validated_claude_session_owner(session)?.as_deref() != Some(&name)
    {
        return Ok(None);
    }
    Ok(db
        .get_instance_full(&name)?
        .filter(|row| row.tool == "claude" && row.session_id.as_deref() == Some(session))
        .map(|_| name))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn database() -> (tempfile::TempDir, HcomDb) {
        let dir = tempfile::tempdir().unwrap();
        let db = HcomDb::open_raw(&dir.path().join("hcom.db")).unwrap();
        db.init_db().unwrap();
        db.conn().execute(
            "INSERT INTO instances (name, tool, session_id, status, created_at) VALUES ('nova', 'claude', 'session-1', 'listening', 0)", [],
        ).unwrap();
        db.set_session_binding("session-1", "nova").unwrap();
        db.set_process_binding("process-1", "session-1", "nova")
            .unwrap();
        (dir, db)
    }

    #[test]
    fn sideload_refusal_names_inject_delivery_only_for_native_launches() {
        let output = "--plugin-dir is disabled by your organization's managed settings \
                      (disableSideloadFlags)";
        assert!(sideload_hint(true, output).unwrap().contains(INJECT_HINT));
        assert!(sideload_hint(true, "settings (disableSideloa\ndFlags)").is_some());
        assert!(sideload_hint(false, output).is_none());
        assert!(sideload_hint(true, "Error: unknown option").is_none());
    }

    #[test]
    fn submission_failure_stays_visible_and_never_claims_another_wake() {
        let (_dir, db) = database();
        db.mark_claude_session_validated("session-1", "nova")
            .unwrap();
        finish(&db, "session-1", "process-1", false).unwrap();
        let mut current = load(&db, "session-1", "process-1").unwrap().unwrap();
        current.submission_failed = true;
        current.error = Some("submission denied".into());
        db.kv_set(
            &key("session-1", "process-1"),
            Some(&serde_json::to_string(&current).unwrap()),
        )
        .unwrap();
        // A healthy cycle does not hide a submission failure.
        finish(&db, "session-1", "process-1", false).unwrap();
        let row = db.get_instance_full("nova").unwrap().unwrap();
        assert_eq!(row.status_context, "tui:mod-failed");
        assert!(row.status_detail.contains("submission denied"));
        assert!(row.status_detail.contains("hcom kill nova and hcom r nova"));
        assert!(!finish(&db, "session-1", "process-1", true).unwrap());
    }

    #[test]
    fn hook_progress_clears_a_submission_failure() {
        let (_dir, db) = database();
        db.mark_claude_session_validated("session-1", "nova")
            .unwrap();
        for _ in 0..2 {
            db.conn().execute(
                "INSERT INTO events (type,timestamp,instance,data) VALUES ('message','2026-01-01T00:00:00Z','luna','{\"from\":\"luna\",\"text\":\"hello\",\"scope\":\"broadcast\"}')", [],
            ).unwrap();
        }
        finish(&db, "session-1", "process-1", false).unwrap();
        assert!(finish(&db, "session-1", "process-1", true).unwrap());
        let mut current = state(&db, "session-1", "process-1").unwrap().unwrap();
        current.submission_failed = true;
        current.error = Some("wake dropped".into());
        db.kv_set(
            &key("session-1", "process-1"),
            Some(&serde_json::to_string(&current).unwrap()),
        )
        .unwrap();
        // The user's own prompt delivers through the hook.
        db.advance_instance_cursor("nova", 1).unwrap();
        let current = load(&db, "session-1", "process-1").unwrap().unwrap();
        assert!(!current.submission_failed);
        // The error stays visible until a whole poll cycle succeeds.
        assert!(current.error.is_some());
        assert!(finish(&db, "session-1", "process-1", true).unwrap());
        assert_eq!(
            state(&db, "session-1", "process-1").unwrap().unwrap().error,
            None
        );
    }

    #[test]
    fn a_late_wake_dropped_after_the_hook_delivered_is_not_a_failure() {
        let (_dir, db) = database();
        db.mark_claude_session_validated("session-1", "nova")
            .unwrap();
        db.conn().execute(
            "INSERT INTO events (type,timestamp,instance,data) VALUES ('message','2026-01-01T00:00:00Z','luna','{\"from\":\"luna\",\"text\":\"hello\",\"scope\":\"broadcast\"}')", [],
        ).unwrap();
        finish(&db, "session-1", "process-1", false).unwrap();
        assert!(finish(&db, "session-1", "process-1", true).unwrap());
        // A turn Claude started on its own delivers the batch while the wake
        // waits; the wake then comes in with nothing pending and is blocked.
        db.advance_instance_cursor("nova", 1).unwrap();
        record_report(
            &db,
            "session-1",
            "process-1",
            "submission-failed",
            "wake dropped",
        )
        .unwrap();
        let current = state(&db, "session-1", "process-1").unwrap().unwrap();
        assert!(!current.submission_failed);
        assert_eq!(current.error, None);
        assert_eq!(
            db.get_instance_full("nova")
                .unwrap()
                .unwrap()
                .status_context,
            ""
        );
        // The next message still gets a wake.
        db.conn().execute(
            "INSERT INTO events (type,timestamp,instance,data) VALUES ('message','2026-01-01T00:00:01Z','luna','{\"from\":\"luna\",\"text\":\"again\",\"scope\":\"broadcast\"}')", [],
        ).unwrap();
        assert!(finish(&db, "session-1", "process-1", true).unwrap());
    }

    #[test]
    fn a_dropped_wake_still_awaiting_its_hook_is_a_failure() {
        let (_dir, db) = database();
        db.mark_claude_session_validated("session-1", "nova")
            .unwrap();
        db.conn().execute(
            "INSERT INTO events (type,timestamp,instance,data) VALUES ('message','2026-01-01T00:00:00Z','luna','{\"from\":\"luna\",\"text\":\"hello\",\"scope\":\"broadcast\"}')", [],
        ).unwrap();
        finish(&db, "session-1", "process-1", false).unwrap();
        assert!(finish(&db, "session-1", "process-1", true).unwrap());
        record_report(
            &db,
            "session-1",
            "process-1",
            "submission-failed",
            "wake dropped",
        )
        .unwrap();
        assert!(
            state(&db, "session-1", "process-1")
                .unwrap()
                .unwrap()
                .submission_failed
        );
        assert_eq!(
            db.get_instance_full("nova")
                .unwrap()
                .unwrap()
                .status_context,
            "tui:mod-failed"
        );
    }

    #[test]
    fn poll_errors_clear_only_after_a_full_successful_cycle() {
        let (_dir, db) = database();
        db.mark_claude_session_validated("session-1", "nova")
            .unwrap();
        finish(&db, "session-1", "process-1", false).unwrap();
        let mut current = load(&db, "session-1", "process-1").unwrap().unwrap();
        current.error = Some("notify bind failed".into());
        db.kv_set(
            &key("session-1", "process-1"),
            Some(&serde_json::to_string(&current).unwrap()),
        )
        .unwrap();
        // The start of the next cycle, which then fails again, keeps the error.
        load(&db, "session-1", "process-1").unwrap();
        report_health(&db, "process-1", "nova").unwrap();
        let row = db.get_instance_full("nova").unwrap().unwrap();
        assert_eq!(row.status_context, "tui:mod-failed");
        assert!(row.status_detail.contains("notify bind failed"));
        // A late failure in finish rolls back instead of clearing the error.
        db.conn()
            .execute_batch("CREATE TRIGGER fail_health BEFORE UPDATE ON instances BEGIN SELECT RAISE(ABORT, 'disk'); END;")
            .unwrap();
        assert!(finish(&db, "session-1", "process-1", false).is_err());
        assert!(
            state(&db, "session-1", "process-1")
                .unwrap()
                .unwrap()
                .error
                .is_some()
        );
        db.conn().execute_batch("DROP TRIGGER fail_health").unwrap();
        finish(&db, "session-1", "process-1", false).unwrap();
        assert_eq!(
            state(&db, "session-1", "process-1").unwrap().unwrap().error,
            None
        );
        assert_eq!(
            db.get_instance_full("nova")
                .unwrap()
                .unwrap()
                .status_context,
            ""
        );
    }

    #[test]
    fn health_diagnostics_preserve_active_status() {
        let (_dir, db) = database();
        db.set_status("nova", "active", "tool").unwrap();
        report_health(&db, "process-1", "nova").unwrap();
        assert_eq!(
            db.get_instance_full("nova")
                .unwrap()
                .unwrap()
                .status_context,
            "tool"
        );
    }

    #[test]
    fn mod_cannot_establish_session_ownership() {
        let (_dir, db) = database();
        assert_eq!(
            validated_owner(&db, "session-1", "process-1").unwrap(),
            None
        );
        db.mark_claude_session_validated("session-1", "nova")
            .unwrap();
        assert_eq!(
            validated_owner(&db, "session-1", "process-1")
                .unwrap()
                .as_deref(),
            Some("nova")
        );
        assert_eq!(
            validated_owner(&db, "session-2", "process-1").unwrap(),
            None
        );
        assert_eq!(
            validated_owner(&db, "session-1", "process-2").unwrap(),
            None
        );
    }

    fn age_process_binding(db: &HcomDb) {
        db.conn()
            .execute(
                "UPDATE process_bindings SET updated_at = updated_at - ? WHERE process_id = 'process-1'",
                [CONNECT_GRACE.as_secs_f64() + 1.0],
            )
            .unwrap();
    }

    #[test]
    fn health_waits_for_sessionstart_without_touching_launch_status() {
        let (_dir, db) = database();
        db.conn()
            .execute_batch(
                "UPDATE instances SET session_id = NULL, status_context = 'start' WHERE name = 'nova';
                 UPDATE process_bindings SET session_id = NULL, updated_at = 0;",
            )
            .unwrap();
        // A slow Claude boot: no session yet, long after the launch started.
        report_health(&db, "process-1", "nova").unwrap();
        let row = db.get_instance_full("nova").unwrap().unwrap();
        assert_eq!(row.status_context, "start");
        assert_eq!(row.status_detail, "");
    }

    #[test]
    fn a_newly_bound_session_gets_the_connect_grace() {
        let _guard = crate::instance_lifecycle::tests::wake_test_guard();
        let (_dir, db) = database();
        report_health(&db, "process-1", "nova").unwrap();
        assert_eq!(
            db.get_instance_full("nova")
                .unwrap()
                .unwrap()
                .status_context,
            ""
        );
        age_process_binding(&db);
        report_health(&db, "process-1", "nova").unwrap();
        assert_eq!(
            db.get_instance_full("nova")
                .unwrap()
                .unwrap()
                .status_context,
            "tui:mod-unavailable"
        );
    }

    #[test]
    fn unavailable_mod_is_visible_without_changing_status_or_cursor() {
        let _guard = crate::instance_lifecycle::tests::wake_test_guard();
        let (_dir, db) = database();
        age_process_binding(&db);
        report_health(&db, "process-1", "nova").unwrap();
        let row = db.get_instance_full("nova").unwrap().unwrap();
        assert_eq!(row.status_context, "tui:mod-unavailable");
        assert!(row.status_detail.contains("hcom kill nova and hcom r nova"));
        assert_eq!(row.status, "listening");
        assert_eq!(db.get_cursor("nova"), 0);
        db.mark_claude_session_validated("session-1", "nova")
            .unwrap();
        finish(&db, "session-1", "process-1", false).unwrap();
        report_health(&db, "process-1", "nova").unwrap();
        assert_eq!(
            db.get_instance_full("nova")
                .unwrap()
                .unwrap()
                .status_context,
            ""
        );
    }

    #[test]
    fn a_new_session_gets_one_wait_before_it_is_reported_unavailable() {
        let _guard = crate::instance_lifecycle::tests::wake_test_guard();
        let (_dir, db) = database();
        db.mark_claude_session_validated("session-1", "nova")
            .unwrap();
        let mut current = load(&db, "session-1", "process-1").unwrap().unwrap();
        report_health(&db, "process-1", "nova").unwrap();
        assert_eq!(
            db.get_instance_full("nova")
                .unwrap()
                .unwrap()
                .status_context,
            ""
        );
        current.started_at -= HEALTH_TIMEOUT + 1.0;
        db.kv_set(
            &key("session-1", "process-1"),
            Some(&serde_json::to_string(&current).unwrap()),
        )
        .unwrap();
        report_health(&db, "process-1", "nova").unwrap();
        let row = db.get_instance_full("nova").unwrap().unwrap();
        assert_eq!(row.status_context, "tui:mod-unavailable");
        assert!(row.status_detail.contains("has not completed a poll"));
    }

    #[test]
    fn a_system_sleep_is_not_reported_as_a_dead_mod() {
        let _guard = crate::instance_lifecycle::tests::wake_test_guard();
        let (_dir, mut db) = database();
        db.mark_claude_session_validated("session-1", "nova")
            .unwrap();
        finish(&db, "session-1", "process-1", false).unwrap();
        let mut current = state(&db, "session-1", "process-1").unwrap().unwrap();
        current.checked_at -= 3600.0;
        db.kv_set(
            &key("session-1", "process-1"),
            Some(&serde_json::to_string(&current).unwrap()),
        )
        .unwrap();
        let context = |db: &HcomDb| {
            db.get_instance_full("nova")
                .unwrap()
                .unwrap()
                .status_context
        };
        let wake_window = |db: &HcomDb, end: f64| {
            db.kv_set("_wake_grace_until", Some(&end.to_string()))
                .unwrap();
        };

        wake_window(&db, now_epoch_f64() + 60.0);
        report_health(&db, "process-1", "nova").unwrap();
        assert_eq!(context(&db), "", "just woke");

        // Still silent once the grace is over: the mod really is gone.
        crate::instance_lifecycle::reset_wake_state_for_test();
        wake_window(&db, now_epoch_f64() - 1.0);
        report_health(&db, "process-1", "nova").unwrap();
        assert_eq!(context(&db), "tui:mod-unavailable");

        // Another sleep neither clears nor repeats a standing verdict.
        wake_window(&db, now_epoch_f64() + 60.0);
        report_health(&db, "process-1", "nova").unwrap();
        assert_eq!(context(&db), "tui:mod-unavailable");

        // The first poll after the gap reports back without waiting.
        let mut waited = false;
        poll_cycle(&mut db, "session-1", "process-1", false, |_| waited = true).unwrap();
        assert!(!waited);
        assert_eq!(context(&db), "");
    }

    #[test]
    fn wake_claim_keeps_messages_queued_and_rearms_only_after_hook_progress() {
        let (_dir, db) = database();
        let mut current = ModState {
            name: "nova".into(),
            checked_at: now_epoch_f64(),
            error: None,
            submission_failed: false,
            attempted_cursor: None,
            attempted_at: None,
            started_at: 0.0,
        };
        assert!(!wake_due(&db, "nova", &current));
        for _ in 0..2 {
            db.conn().execute(
                "INSERT INTO events (type,timestamp,instance,data) VALUES ('message','2026-01-01T00:00:00Z','luna','{\"from\":\"luna\",\"text\":\"hello\",\"scope\":\"broadcast\"}')", [],
            ).unwrap();
        }
        assert!(wake_due(&db, "nova", &current));
        current.attempted_cursor = Some(db.get_cursor("nova"));
        assert!(db.has_pending("nova"));
        assert!(!wake_due(&db, "nova", &current));
        // The hook, rather than successful prompt submission, confirms delivery.
        db.advance_instance_cursor("nova", 1).unwrap();
        assert!(wake_due(&db, "nova", &current));
        db.set_status("nova", "active", "tool").unwrap();
        assert!(!wake_due(&db, "nova", &current));
    }

    #[test]
    fn overlapping_polls_claim_one_wake_and_reload_preserves_the_claim() {
        let (dir, db) = database();
        db.mark_claude_session_validated("session-1", "nova")
            .unwrap();
        db.conn().execute(
            "INSERT INTO events (type,timestamp,instance,data) VALUES ('message','2026-01-01T00:00:00Z','luna','{\"from\":\"luna\",\"text\":\"hello\",\"scope\":\"broadcast\"}')", [],
        ).unwrap();
        finish(&db, "session-1", "process-1", false).unwrap();
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        let threads: Vec<_> = (0..2)
            .map(|_| {
                let path = dir.path().join("hcom.db");
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    let db = HcomDb::open_raw(&path).unwrap();
                    barrier.wait();
                    finish(&db, "session-1", "process-1", true).unwrap()
                })
            })
            .collect();
        let claims = threads
            .into_iter()
            .map(|t| t.join().unwrap())
            .filter(|claimed| *claimed)
            .count();
        assert_eq!(claims, 1);
        finish(&db, "session-1", "process-1", false).unwrap();
        assert!(!finish(&db, "session-1", "process-1", true).unwrap());
        assert!(db.has_pending("nova"));
    }

    fn commits(n: &std::sync::Arc<std::sync::atomic::AtomicUsize>) -> usize {
        n.load(std::sync::atomic::Ordering::SeqCst)
    }

    #[test]
    fn poll_cycle_takes_two_write_locks() {
        let (_dir, mut db) = database();
        db.mark_claude_session_validated("session-1", "nova")
            .unwrap();
        db.conn().execute(
            "INSERT INTO events (type,timestamp,instance,data) VALUES ('message','2026-01-01T00:00:00Z','luna','{\"from\":\"luna\",\"text\":\"hello\",\"scope\":\"broadcast\"}')", [],
        ).unwrap();
        let n = db.count_commits();
        // Mail pending and the instance idle: a wake is due, so no wait.
        let out = poll_cycle(&mut db, "session-1", "process-1", false, |_| {}).unwrap();
        assert_eq!(commits(&n), 2);
        assert_eq!(out, serde_json::json!({"wake": true}));
        assert!(!db.has_notify_endpoint_kind("nova", "plugin"));
        assert!(db.get_instance_full("nova").unwrap().unwrap().last_stop > 0);

        // Counter calibration: one report scope is one commit.
        let before = commits(&n);
        record_report(&db, "session-1", "process-1", "submission-failed", "x").unwrap();
        assert_eq!(commits(&n) - before, 1);
    }

    #[test]
    fn poll_waits_only_when_there_is_nothing_to_report() {
        let (_dir, mut db) = database();
        let cycle = |db: &mut HcomDb, session: &str| {
            let mut waited = false;
            poll_cycle(db, session, "process-1", false, |_| waited = true).unwrap();
            waited
        };
        db.mark_claude_session_validated("session-1", "nova")
            .unwrap();
        assert!(!cycle(&mut db, "session-1"), "first cycle");
        assert!(cycle(&mut db, "session-1"));

        // A poll failure clears on the next cycle, without a wait.
        record_report(&db, "session-1", "process-1", "poll-failed", "x").unwrap();
        assert!(!cycle(&mut db, "session-1"));
        assert!(cycle(&mut db, "session-1"));

        // A submission failure stays until hook progress, so it must not spin.
        record_report(&db, "session-1", "process-1", "submission-failed", "x").unwrap();
        assert!(cycle(&mut db, "session-1"));
    }

    #[test]
    fn ownerless_poll_waits_until_a_session_is_bound() {
        let (dir, mut db) = database();
        let path = dir.path().join("hcom.db");
        let owner = |db: &mut HcomDb, session: &str, wait_ms: u64| {
            let started = std::time::Instant::now();
            let owned =
                wait_for_owner(db, session, "process-1", Duration::from_millis(wait_ms)).unwrap();
            (owned, started.elapsed())
        };
        // Not validated by a root hook yet: holds its process for the whole wait.
        let (owned, took) = owner(&mut db, "session-1", 100);
        assert!(!owned && took >= Duration::from_millis(100));

        let later = |change: fn(&HcomDb)| {
            let path = path.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(50));
                change(&HcomDb::open_raw(&path).unwrap());
            })
        };
        let bind = later(|db| {
            db.mark_claude_session_validated("session-1", "nova")
                .unwrap();
        });
        let (owned, took) = owner(&mut db, "session-1", 20_000);
        bind.join().unwrap();
        assert!(!owned && took < Duration::from_secs(10));
        assert!(owner(&mut db, "session-1", 20_000).0, "owned: no wait");

        // The process moved on to another session: this poll asks for a stale one.
        let switch = later(|db| {
            db.set_process_binding("process-1", "session-3", "nova")
                .unwrap();
        });
        let (owned, took) = owner(&mut db, "session-2", 20_000);
        switch.join().unwrap();
        assert!(!owned && took < Duration::from_secs(10));
    }

    #[test]
    fn wake_if_due_reaches_a_waiting_poll_until_it_claims() {
        let (_dir, db) = database();
        db.mark_claude_session_validated("session-1", "nova")
            .unwrap();
        finish(&db, "session-1", "process-1", false).unwrap();
        let notify = crate::notify::NotifyServer::new().unwrap();
        db.upsert_notify_endpoint("nova", "plugin", notify.port())
            .unwrap();
        let woken = || {
            wake_if_due(&db, "process-1", "nova").unwrap();
            notify.wait(Duration::from_millis(50))
        };
        assert!(!woken(), "no mail");
        db.set_status("nova", "active", "tool").unwrap();
        db.conn().execute(
            "INSERT INTO events (type,timestamp,instance,data) VALUES ('message','2026-01-01T00:00:00Z','luna','{\"from\":\"luna\",\"text\":\"hello\",\"scope\":\"broadcast\"}')", [],
        ).unwrap();
        assert!(!woken(), "busy");
        db.set_status("nova", "listening", "").unwrap();
        assert!(woken());
        assert!(finish(&db, "session-1", "process-1", true).unwrap());
        assert!(!woken(), "already claimed");
    }

    #[test]
    fn finish_failure_still_drops_plugin_endpoint() {
        let (dir, mut db) = database();
        db.mark_claude_session_validated("session-1", "nova")
            .unwrap();
        let state_key = key("session-1", "process-1");
        let path = dir.path().join("hcom.db");
        let result = poll_cycle(&mut db, "session-1", "process-1", true, |_| {
            let other = HcomDb::open_raw(&path).unwrap();
            other
                .conn()
                .execute_batch(
                    "CREATE TRIGGER fail_state BEFORE INSERT ON kv
                     WHEN NEW.key LIKE 'claude_mod:%'
                     BEGIN SELECT RAISE(ABORT, 'disk'); END;",
                )
                .unwrap();
        });
        assert!(result.is_err());
        assert!(!db.has_notify_endpoint_kind("nova", "plugin"));
        // Lock 1 stored the state; the failed finish left it as lock 1 wrote it.
        let stored = db.kv_get(&state_key).unwrap().unwrap();
        let parsed: ModState = serde_json::from_str(&stored).unwrap();
        assert_eq!(parsed.checked_at, 0.0, "finish never completed");
    }
}
