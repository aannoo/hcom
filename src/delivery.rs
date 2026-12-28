//! PTY message delivery loop — injects messages via TCP, verifies via cursor advance.

#[path = "delivery/antigravity.rs"]
mod antigravity;
pub(crate) mod codex;
pub(crate) mod grok;

use std::io::Write;
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::config::Config;
use crate::db::HcomDb;
use crate::instance_lifecycle as lifecycle;
use crate::log::{log_error, log_info, log_warn};
use crate::notify::NotifyServer;
use crate::pty::inject::InjectAddr;
use crate::shared::time::now_epoch_f64;
use crate::shared::{ST_ACTIVE, ST_BLOCKED, ST_INACTIVE, ST_LISTENING};
use crate::tool::Tool;

/// Wakes the PTY proxy after the delivery thread changes title state.
///
/// The proxy remains the sole writer to the terminal. This callback only
/// interrupts its I/O poll so it can serialize the new OSC title promptly.
pub type TitleWake = Arc<dyn Fn() + Send + Sync>;

/// Whether the wrapped child exited because hcom killed it (vs. closed on its
/// own). Set by the PTY proxy (Unix) and read here during delivery cleanup to
/// choose the exit status context. Lives here rather than in `pty` so the
/// delivery loop compiles on platforms without the PTY wrapper.
pub static EXIT_WAS_KILLED: AtomicBool = AtomicBool::new(false);

/// How the wrapped child exited: its code and, for a failure, the last screen
/// lines. Set by the PTY proxy before it stops delivery, so cleanup can say why
/// a tool that crashed after launch went away instead of a bare "closed".
static CHILD_EXIT: Mutex<Option<(i32, Option<String>)>> = Mutex::new(None);

pub fn record_child_exit(exit_code: i32, tail: Option<String>) {
    let tail = tail.filter(|_| exit_code != 0);
    if let Ok(mut exit) = CHILD_EXIT.lock() {
        *exit = Some((exit_code, tail));
    }
}

/// Safely truncate a string to at most `max_chars` characters.
/// Unlike byte slicing `&s[..n]`, this won't panic on multi-byte UTF-8.
pub(crate) fn truncate_chars(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

/// Build full display name: "{tag}-{name}" if tag exists, else "{name}".
fn full_display_name(db: &HcomDb, name: &str) -> String {
    match db.get_instance_tag(name) {
        Some(tag) => format!("{}-{}", tag, name),
        None => name.to_string(),
    }
}

/// Check process binding and update current_name if it changed.
/// Returns true if the name changed.
pub(crate) fn refresh_binding(
    db: &HcomDb,
    process_id: &str,
    current_name: &mut String,
    shared_name: &Option<Arc<std::sync::RwLock<String>>>,
) {
    if process_id.is_empty() {
        return;
    }
    match db.get_process_binding(process_id) {
        Ok(Some(new_name)) if new_name != *current_name => {
            log_info(
                "native",
                "delivery.binding_refresh",
                &format!("Instance name changed: {} -> {}", current_name, new_name),
            );
            if let Err(e) = db.migrate_notify_endpoints(current_name, &new_name) {
                log_warn(
                    "native",
                    "delivery.migrate_endpoints_fail",
                    &format!("{}", e),
                );
            }
            if let Err(e) = db.update_tcp_mode(&new_name, true) {
                log_warn("native", "delivery.update_tcp_mode_fail", &format!("{}", e));
            }
            if let Some(shared) = shared_name
                && let Ok(mut s) = shared.write()
            {
                *s = full_display_name(db, &new_name);
            }
            *current_name = new_name;
        }
        Ok(_) => {}
        Err(e) => {
            log_error(
                "native",
                "delivery.binding_refresh",
                &format!("DB error checking process binding: {}", e),
            );
        }
    }
}

/// Refresh both delivery-local and PTY-shared status from the database.
pub(crate) fn refresh_status(
    db: &HcomDb,
    current_name: &str,
    current_status: &mut String,
    shared_status: &Option<Arc<std::sync::RwLock<String>>>,
) -> bool {
    let new_status = match db.get_status(current_name) {
        Ok(Some((status, _))) => status,
        Ok(None) => "stopped".to_string(),
        Err(e) => {
            log_error(
                "native",
                "delivery.status_check",
                &format!("DB error getting status: {}", e),
            );
            // Fail closed: don't inject into a PTY whose state we can't verify.
            "stopped".to_string()
        }
    };
    let local_changed = new_status != *current_status;
    let mut shared_changed = false;
    if let Some(shared) = shared_status
        && let Ok(mut status) = shared.write()
        && *status != new_status
    {
        *status = new_status.clone();
        shared_changed = true;
    }
    *current_status = new_status;
    local_changed || shared_changed
}

fn refresh_status_and_wake(
    db: &HcomDb,
    current_name: &str,
    current_status: &mut String,
    shared_status: &Option<Arc<std::sync::RwLock<String>>>,
    title_wake: &Option<TitleWake>,
) {
    if refresh_status(db, current_name, current_status, shared_status)
        && let Some(wake) = title_wake
    {
        wake();
    }
}

/// Refresh shared display name (picks up tag changes at runtime).
pub(crate) fn refresh_display_name(
    db: &HcomDb,
    current_name: &str,
    shared_name: &Option<Arc<std::sync::RwLock<String>>>,
) {
    if let Some(shared) = shared_name {
        let new_display = full_display_name(db, current_name);
        if let Ok(mut s) = shared.write()
            && *s != new_display
        {
            *s = new_display;
        }
    }
}

/// Inputs for one delivery-loop title refresh.
///
/// Bundling these lets `refresh_title_state` stay one call inside an already
/// hot loop without exploding the function signature.
struct TitleRefresh<'a> {
    db: &'a HcomDb,
    process_id: &'a str,
    current_name: &'a mut String,
    current_status: &'a mut String,
    shared_name: &'a Option<Arc<std::sync::RwLock<String>>>,
    shared_status: &'a Option<Arc<std::sync::RwLock<String>>>,
    title_wake: &'a Option<TitleWake>,
    tool: &'a str,
    host_label: &'a mut host_label::HostLabel,
}

/// Refresh OSC title state and push a matching label to terminals that expose
/// a programmatic label API (currently only herdr).
fn refresh_title_state(args: TitleRefresh<'_>) {
    let TitleRefresh {
        db,
        process_id,
        current_name,
        current_status,
        shared_name,
        shared_status,
        title_wake,
        tool,
        host_label,
    } = args;
    refresh_binding(db, process_id, current_name, shared_name);
    refresh_status_and_wake(db, current_name, current_status, shared_status, title_wake);
    refresh_display_name(db, current_name, shared_name);
    host_label.sync(db, current_name, current_status, tool);
}

/// Mirror the OSC 1/2 title into the terminal's own label API for terminals
/// whose chrome doesn't render OSC titles. Currently only herdr; add a
/// `Backend` variant and a `resolve` arm to support another.
mod host_label {
    #[cfg(unix)]
    use std::time::Duration;

    use crate::db::HcomDb;
    use crate::identity;
    use crate::shared::format_pane_title;

    /// Long enough to absorb a slow herdr server tick, short enough that a
    /// dead socket doesn't visibly stall the delivery loop.
    #[cfg(unix)]
    const SOCKET_TIMEOUT: Duration = Duration::from_millis(200);

    /// A run of this many consecutive transient socket failures (with no
    /// intervening success) disables the backend, as a safety valve against a
    /// wedged-but-connectable socket. Set high enough that ordinary
    /// busy-at-startup EAGAIN churn — several ops per tick during pane creation
    /// — doesn't trip it; any single success resets the count. herdr actually
    /// *exiting* is caught immediately by the connect-failure (Unreachable)
    /// path, so this only guards the rare "socket alive but server stuck" case.
    const MAX_CONSECUTIVE_FAILURES: u32 = 10;

    /// Per-loop state: which backend (if any) we resolved at startup, and the
    /// last label we successfully pushed (for dedupe). A connect failure (herdr
    /// exited) drops the backend immediately; transient I/O only skips the
    /// current op and retries next tick, so a momentary EAGAIN no longer
    /// permanently kills label updates (issue #102, F1).
    pub(super) struct HostLabel {
        backend: Option<Backend>,
        last_pushed: Option<String>,
        /// Consecutive transient socket failures since the last success; any
        /// success resets it. See [`MAX_CONSECUTIVE_FAILURES`].
        consecutive_failures: u32,
    }

    enum Backend {
        Herdr {
            socket_path: String,
            pane_id: String,
        },
    }

    impl HostLabel {
        pub(super) fn resolve() -> Self {
            // `last_pushed` starts unset so the first delivery-loop iteration
            // *always* pushes a styled label. The built-in herdr preset opens
            // the pane via `tab create --label {instance_name}`, so herdr's
            // initial label is the bare instance name; the styled
            // `◉ luna [claude]` label only appears once we push it. Seeding
            // from HCOM_PANE_TITLE (which a custom template might or might
            // not have applied) would silently skip that first push and leave
            // the pane stuck on the bare name until a later status change.
            Self {
                backend: Backend::resolve(),
                last_pushed: None,
                consecutive_failures: 0,
            }
        }

        pub(super) fn sync(&mut self, db: &HcomDb, name: &str, status: &str, tool: &str) {
            if self.backend.is_none() {
                return;
            }

            // Styled visual label via `pane.rename`, deduped on the last pushed
            // string. On failure `last_pushed` stays unset so it retries next tick.
            //
            // That label is all hcom tells herdr. herdr identifies the agent from
            // the `HERDR_AGENT` hint the launcher puts on `hcom pty`, and owns its
            // state (screen detection / its own integrations): hcom state reports
            // get silently dropped once herdr's integration registers a session,
            // freezing the pane on hcom's first state (issue #156). No
            // `agent.rename` either: the tab label already carries the hcom name,
            // and herdr's sidebar shows an agent name in place of the tool.
            let label = pane_title_label(db, name, status, tool);
            if !label.is_empty()
                && self.last_pushed.as_deref() != Some(label.as_str())
                && self.send(|backend| backend.push(&label))
            {
                self.last_pushed = Some(label);
            }
        }

        /// Run one socket op against the backend, taking it so we can drop it on
        /// failure without holding a borrow across the I/O call. Returns whether
        /// the op *applied* (herdr answered with success). The backend is only
        /// disabled (dropped) when herdr is unreachable, or after a run of
        /// transient failures — a single EAGAIN/timeout just skips this op and
        /// retries next tick, and a semantic `Rejected` keeps the healthy
        /// backend so the caller can retry (issue #102, F1).
        fn send<F>(&mut self, op: F) -> bool
        where
            F: FnOnce(&Backend) -> Result<(), SocketError>,
        {
            let Some(backend) = self.backend.take() else {
                return false;
            };
            match op(&backend) {
                Ok(()) => {
                    self.consecutive_failures = 0;
                    self.backend = Some(backend);
                    true
                }
                Err(SocketError::Rejected(msg)) => {
                    // herdr is alive and answered "no" (e.g. the pane is gone or
                    // not ready yet). Keep the backend and let the
                    // caller retry; this isn't a connectivity problem.
                    self.consecutive_failures = 0;
                    crate::log::log_info(
                        "host_label",
                        "op_rejected",
                        &format!("{}: {msg}", backend.kind()),
                    );
                    self.backend = Some(backend);
                    false
                }
                Err(SocketError::Transient(msg)) => {
                    self.consecutive_failures = self.consecutive_failures.saturating_add(1);
                    if self.consecutive_failures >= MAX_CONSECUTIVE_FAILURES {
                        crate::log::log_info(
                            "host_label",
                            "disabling_after_transient",
                            &format!(
                                "{}: {msg} ({} consecutive)",
                                backend.kind(),
                                self.consecutive_failures
                            ),
                        );
                        // Drop the backend (leave self.backend = None).
                    } else {
                        self.backend = Some(backend);
                    }
                    false
                }
                Err(SocketError::Unreachable(msg)) => {
                    crate::log::log_info(
                        "host_label",
                        "disabling_unreachable",
                        &format!("{}: {msg}", backend.kind()),
                    );
                    // Drop the backend (leave self.backend = None).
                    false
                }
            }
        }
    }

    impl Backend {
        fn resolve() -> Option<Self> {
            if std::env::var("HERDR_ENV").ok().as_deref() == Some("1") {
                let socket_path = std::env::var("HERDR_SOCKET_PATH")
                    .ok()
                    .filter(|s| !s.is_empty())?;
                let pane_id = std::env::var("HERDR_PANE_ID")
                    .ok()
                    .filter(|s| !s.is_empty())?;
                return Some(Backend::Herdr {
                    socket_path,
                    pane_id,
                });
            }
            None
        }

        fn kind(&self) -> &'static str {
            match self {
                Backend::Herdr { .. } => "herdr",
            }
        }

        /// Push a visual label via `pane.rename` (herdr's manual pane label).
        fn push(&self, label: &str) -> Result<(), SocketError> {
            match self {
                Backend::Herdr {
                    socket_path,
                    pane_id,
                } => {
                    let request = serde_json::json!({
                        "id": "hcom:pane:rename",
                        "method": "pane.rename",
                        "params": { "pane_id": pane_id, "label": label },
                    });
                    send_unix_request(socket_path, &request)
                }
            }
        }
    }

    /// Build the same label hcom writes into OSC 1/2 (`◉ tag-luna [claude]`).
    fn pane_title_label(db: &HcomDb, name: &str, status: &str, tool: &str) -> String {
        let display = identity::get_display_name(db, name);
        format_pane_title(status, &display, tool)
    }

    /// Outcome of one socket round-trip, classified so the caller can react
    /// correctly instead of failing closed on every hiccup (issue #102, F1).
    ///
    /// `Transient`/`Rejected` are only produced by the `#[cfg(unix)]`
    /// round-trip; on non-unix the stub yields `Unreachable`, so allow the
    /// otherwise-unconstructed variants there.
    #[cfg_attr(not(unix), allow(dead_code))]
    enum SocketError {
        /// herdr is unreachable (connect failed, or the connection dropped
        /// mid-request). Treated as fatal — the backend is disabled.
        Unreachable(String),
        /// Transient I/O against a live-looking socket (EAGAIN / timeout /
        /// interrupt). herdr is likely just busy; skip this op and retry next
        /// tick. Only a run of these disables the backend.
        Transient(String),
        /// herdr received the request and answered with a JSON `error` (e.g. a
        /// pane id it doesn't know yet). The socket is healthy; only this op
        /// didn't apply, so we neither disable the backend nor record the op as
        /// done — we retry next tick.
        Rejected(String),
    }

    #[cfg(unix)]
    fn send_unix_request(
        socket_path: &str,
        request: &serde_json::Value,
    ) -> Result<(), SocketError> {
        use std::io::{BufRead, BufReader, ErrorKind, Write};
        use std::os::unix::net::UnixStream;

        // A read/write error against an already-connected socket: EAGAIN /
        // timeout / interrupt are transient (retry), anything else means herdr
        // dropped the connection (fatal).
        fn classify_io(stage: &str, e: &std::io::Error) -> SocketError {
            match e.kind() {
                ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted => {
                    SocketError::Transient(format!("{stage}: {e}"))
                }
                _ => SocketError::Unreachable(format!("{stage}: {e}")),
            }
        }

        let mut stream = UnixStream::connect(socket_path)
            .map_err(|e| SocketError::Unreachable(format!("connect: {socket_path}: {e}")))?;
        let _ = stream.set_read_timeout(Some(SOCKET_TIMEOUT));
        let _ = stream.set_write_timeout(Some(SOCKET_TIMEOUT));
        writeln!(stream, "{request}").map_err(|e| classify_io("write", &e))?;
        let mut response = String::new();
        BufReader::new(&stream)
            .read_line(&mut response)
            .map_err(|e| classify_io("read", &e))?;

        classify_response(&response)
    }

    /// Inspect herdr's one-line JSON response. A top-level `error` field means a
    /// semantic rejection; a `result` (or any other parseable body) is success.
    /// An empty line means herdr closed the connection without answering —
    /// treated as unreachable.
    #[cfg(unix)]
    fn classify_response(response: &str) -> Result<(), SocketError> {
        let trimmed = response.trim();
        if trimmed.is_empty() {
            return Err(SocketError::Unreachable("empty response".into()));
        }
        match serde_json::from_str::<serde_json::Value>(trimmed) {
            Ok(val) => match val.get("error") {
                Some(err) => {
                    let msg = err
                        .get("message")
                        .and_then(|m| m.as_str())
                        .unwrap_or("rejected");
                    Err(SocketError::Rejected(msg.to_string()))
                }
                None => Ok(()),
            },
            // A non-empty but unparseable line: herdr answered with something, so
            // it's alive — be lenient and count it as success rather than
            // wedging retries on a body we mostly don't read anyway.
            Err(_) => Ok(()),
        }
    }

    #[cfg(not(unix))]
    fn send_unix_request(
        _socket_path: &str,
        _request: &serde_json::Value,
    ) -> Result<(), SocketError> {
        Err(SocketError::Unreachable(
            "unix sockets unavailable on this platform".into(),
        ))
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::shared::ST_LISTENING;
        use serial_test::serial;

        #[test]
        #[serial]
        fn pane_title_label_skips_when_tool_empty() {
            let (_dir, _hcom_dir, _home, _guard) = crate::hooks::test_helpers::isolated_test_env();
            let db = crate::db::HcomDb::open().unwrap();

            assert_eq!(pane_title_label(&db, "luna", ST_LISTENING, ""), "");
        }

        #[test]
        #[serial]
        fn resolve_does_not_seed_last_pushed_from_pane_title_env() {
            // The built-in herdr preset opens the pane via `tab create --label
            // {instance_name}`, so herdr's initial tab label is the bare name
            // (e.g. `luna`). Seeding `last_pushed` from HCOM_PANE_TITLE would
            // silently swallow the first push and leave the pane stuck on
            // `luna` until the next status transition.
            // SAFETY: test is #[serial].
            unsafe {
                std::env::set_var("HCOM_PANE_TITLE", "\u{25c9} luna [claude]");
            }
            let label = HostLabel::resolve();
            // SAFETY: clear before assert so a panic doesn't leak env.
            unsafe {
                std::env::remove_var("HCOM_PANE_TITLE");
            }
            assert!(
                label.last_pushed.is_none(),
                "last_pushed must start unset so the first delivery-loop \
                 iteration always pushes a styled label"
            );
        }

        #[cfg(unix)]
        #[test]
        fn classify_response_distinguishes_error_success_and_closed() {
            // A JSON `error` envelope is a semantic rejection (herdr alive but
            // said no) — keep the backend, retry the op (issue #102, F1).
            let err = r#"{"id":"hcom:pane:rename","error":{"code":"pane_not_found","message":"pane w1:p1 not found"}}"#;
            match classify_response(err) {
                Err(SocketError::Rejected(msg)) => assert!(msg.contains("not found")),
                _ => panic!("expected Rejected for an error envelope"),
            }

            // A `result` envelope is success — the op applied.
            let ok = r#"{"id":"hcom:pane:rename","result":{"type":"pane_renamed"}}"#;
            assert!(classify_response(ok).is_ok());

            // A non-empty but unparseable line: herdr answered, so treat as Ok
            // rather than wedging retries on a body we don't read.
            assert!(classify_response("not json at all\n").is_ok());

            // An empty line means herdr closed the connection without a reply.
            assert!(matches!(
                classify_response("   \n"),
                Err(SocketError::Unreachable(_))
            ));
        }
    }
}

/// The bare wake typed into a tool whose hooks show the delivery themselves.
pub(crate) const WAKE_TRIGGER: &str = "<hcom>";

/// Human-readable descriptions for gate block reasons.
pub(crate) fn gate_block_detail(reason: &str) -> &'static str {
    match reason {
        "not_idle" => "waiting for idle status",
        "user_active" => "user is typing",
        "submit_settle" => "waiting for prompt submit to settle",
        "not_ready" => "prompt not visible",
        "output_unstable" => "output still streaming",
        "prompt_has_text" => "uncommitted text in prompt",
        "approval" => "waiting for user approval",
        "nav_overlay" => "waiting for a side chat, subagent view or session switcher to close",
        _ => "blocked",
    }
}

/// Build PTY wake text for tools whose delivery path is not human-visible.
///
/// Claude and Codex inject the plain `<hcom>` trigger because their hooks show
/// the full message in the TUI. Gemini, Antigravity, and OpenCode bootstrap
/// need a human-visible prompt line, but it must stay prompt-safe: metadata only,
/// no message body, no `@` autocomplete triggers, and no wrapping. If the compact
/// preview will not fit the current input width, use the same minimal trigger.
pub(crate) fn build_wake_inject_text(db: &HcomDb, recipient: &str, max_len: usize) -> String {
    let messages = db.get_unread_messages(recipient);
    if messages.is_empty() {
        return "<hcom>".to_string();
    }

    let recipient_display = sanitize_wake_preview_part(&full_display_name(db, recipient));
    let first_line = format_wake_message_line(db, &messages[0], &recipient_display);
    let inner = if messages.len() == 1 {
        first_line
    } else {
        format!("[{} new messages] | {}", messages.len(), first_line)
    };
    let preview = format!("<hcom>{inner}</hcom>");

    if preview.chars().count() > max_len || preview.contains('@') {
        "<hcom>".to_string()
    } else {
        preview
    }
}

fn sanitize_wake_preview_part(text: &str) -> String {
    let without_tags = strip_hcom_wrapper_tags(text);
    without_tags
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .replace('@', "")
}

fn wake_message_prefix(msg: &crate::db::Message) -> String {
    let prefix = match (&msg.intent, &msg.thread) {
        (Some(i), Some(t)) => format!("{}:{}", i, sanitize_wake_preview_part(t)),
        (Some(i), None) => sanitize_wake_preview_part(i),
        (None, Some(t)) => format!("thread:{}", sanitize_wake_preview_part(t)),
        (None, None) => "new message".to_string(),
    };
    let id_ref = msg
        .event_id
        .map(|id| format!(" #{}", id))
        .unwrap_or_default();
    format!("[{}{}]", prefix, id_ref)
}

/// Strip tag-like sequences that could break the PTY `<hcom>...</hcom>` wrapper.
fn strip_hcom_wrapper_tags(text: &str) -> String {
    let mut s = text.to_string();
    for tag in ["</hcom>", "<hcom>"] {
        loop {
            let lower = s.to_lowercase();
            if let Some(i) = lower.find(tag) {
                s.replace_range(i..i + tag.len(), "");
            } else {
                break;
            }
        }
    }
    s
}

fn format_wake_message_line(
    db: &HcomDb,
    msg: &crate::db::Message,
    recipient_display: &str,
) -> String {
    let envelope = wake_message_prefix(msg);
    let sender_display = sanitize_wake_preview_part(&full_display_name(db, &msg.from));
    format!("{envelope} {sender_display} -> {recipient_display}")
}

/// Tool-specific configuration for delivery gate.
///
/// ## Status Semantics
///
/// - `status="blocked"` - Permission prompt showing. Set by:
///   - Claude/Gemini: hooks detect approval prompt
///   - Codex: PTY detects OSC9 escape sequence (primary mechanism, no hooks)
/// - `status="active"` - Agent processing. Messages not delivering is normal, no alert.
/// - `status="listening"` - Agent idle. Can show status_context for delivery issues.
///
/// ## Gate Logic
///
/// The gate answers one question: "If we inject a single line + Enter right now,
/// will it land as a fresh user turn without clobbering an approval prompt,
/// a running command, or the user's typing?"
///
/// NOTE: Gate check order determines gate.reason, but status updates check
/// screen.approval directly so Codex OSC9 works even when agent is active.
///
/// Gate checks are evaluated in order (fails fast):
/// 1. `require_idle` - DB status must be "listening" (set by hooks after turn completes).
///    Claude/Gemini hooks also set status="blocked" on approval which fails this check.
/// 2. `block_on_approval` - No pending approval prompt (OSC9 detection in PTY).
/// 3. `block_on_user_activity` - No keystrokes within cooldown (default 0.5s, 3s for Claude).
/// 4. Submit-settle cooldown - Do not inject during the short screen/hook race after submit.
/// 5. `require_ready_prompt` - Ready pattern visible on screen (e.g., "? for shortcuts").
///    Pattern hidden when user has uncommitted text or is in a submenu (slash menu).
///    Note: Claude hides this in accept-edits mode, so Claude disables this check.
/// 6. `require_prompt_empty` - Check if prompt has no user text.
///    Claude-specific: Uses VT100 dim attribute detection to distinguish placeholder text
///    (dim) from user input (not dim). Implemented in screen.rs get_claude_input_text().
///    A Claude or Codex box holding only a leftover `<hcom>` wake is submitted with Enter
///    rather than waited on (`ScreenState::leftover_wake`).
#[derive(Clone)]
pub struct ToolConfig {
    /// Tool name (claude, gemini, codex)
    pub tool: String,
    /// Require DB status == ST_LISTENING before inject
    pub require_idle: bool,
    /// Require ready pattern visible on screen
    pub require_ready_prompt: bool,
    /// Require prompt to be empty (no user text)
    pub require_prompt_empty: bool,
    /// Block if user is actively typing
    pub block_on_user_activity: bool,
    /// Block if approval prompt detected
    pub block_on_approval: bool,
    /// Whether the launch-readiness gate (separate from the delivery gate)
    /// requires the on-screen ready pattern. Decoupled from
    /// `require_ready_prompt` so tools can disable runtime delivery gates and
    /// still demand the ready pattern at launch time (opencode).
    pub launch_requires_ready: bool,
    /// Launch readiness is proven by the plugin's extension bind rather than the
    /// on-screen ready pattern. See [`GatesSpec::launch_ready_on_plugin_bind`];
    /// the PTY runtime also sets it for native Claude delivery (the mod's poll).
    pub launch_ready_on_plugin_bind: bool,
}

impl ToolConfig {
    /// Build a `ToolConfig` from the per-tool [`IntegrationSpec.gates`].
    ///
    /// Gate booleans (and their rationale) live in `integration_spec.rs`.
    pub fn for_tool(tool: crate::tool::Tool) -> Self {
        let g = &tool.spec().gates;
        Self {
            tool: tool.as_str().to_string(),
            require_idle: g.require_idle,
            require_ready_prompt: g.require_ready_prompt,
            require_prompt_empty: g.require_prompt_empty,
            block_on_user_activity: g.block_on_user_activity,
            block_on_approval: g.block_on_approval,
            launch_requires_ready: g.launch_requires_ready,
            launch_ready_on_plugin_bind: g.launch_ready_on_plugin_bind,
        }
    }

    // Per-tool constructors retained as test helpers.
    #[cfg(test)]
    pub fn claude() -> Self {
        Self::for_tool(crate::tool::Tool::Claude)
    }
    #[cfg(test)]
    pub fn gemini() -> Self {
        Self::for_tool(crate::tool::Tool::Gemini)
    }
    #[cfg(test)]
    pub fn codex() -> Self {
        Self::for_tool(crate::tool::Tool::Codex)
    }
    #[cfg(test)]
    pub fn opencode() -> Self {
        Self::for_tool(crate::tool::Tool::OpenCode)
    }
    #[cfg(test)]
    pub fn antigravity() -> Self {
        Self::for_tool(crate::tool::Tool::Antigravity)
    }
    #[cfg(test)]
    pub fn cursor() -> Self {
        Self::for_tool(crate::tool::Tool::Cursor)
    }
    #[cfg(test)]
    pub fn copilot() -> Self {
        Self::for_tool(crate::tool::Tool::Copilot)
    }
    #[cfg(test)]
    pub fn qoder() -> Self {
        Self::for_tool(crate::tool::Tool::Qoder)
    }
}

/// Gate evaluation result
pub struct GateResult {
    pub safe: bool,
    pub reason: &'static str,
}

/// Gate reason for an open gate whose prompt already holds a leftover wake.
const REASON_LEFTOVER_WAKE: &str = "leftover_wake";

impl GateResult {
    /// The prompt already holds only a leftover `<hcom>` wake: deliver by
    /// pressing Enter on it rather than typing another one beside it.
    pub fn submits_leftover(&self) -> bool {
        self.safe && self.reason == REASON_LEFTOVER_WAKE
    }
}

/// Shared state for delivery thread
pub struct DeliveryState {
    pub screen: Arc<std::sync::RwLock<ScreenState>>,
    /// Grok's native ACP transport; set for every hcom-launched Grok.
    pub grok_acp: Option<grok::Launch>,
    /// True while the launch outcome is still Pending. Cleared once any
    /// terminal outcome (ready/failed/blocked) fires, so the PTY proxy can
    /// stop computing launch-only signals (e.g. `visible_tail`).
    pub launch_phase_active: Arc<AtomicBool>,
    pub inject: InjectAddr,
    pub user_activity_cooldown_ms: u64,
}

/// Terminal state of a single launch from the PTY delivery loop's perspective.
///
/// At most one terminal outcome (Ready/Failed/Blocked) is ever recorded per
/// loop. The Pending → terminal transition gates `maybe_emit_launch_blocked`
/// and the PTY-side `visible_tail` computation via `launch_phase_active`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LaunchOutcome {
    Pending,
    Ready,
    Failed,
    Blocked,
}

impl LaunchOutcome {
    fn is_pending(&self) -> bool {
        matches!(self, LaunchOutcome::Pending)
    }
}

/// Drive the launch-outcome state machine for one tick.
///
/// - Pending: emit Ready if screen is good, else maybe emit Blocked.
/// - Blocked: only emit Ready (recovery from launch_blocked, e.g. user
///   accepted agy's trust-folder prompt). Never re-block once cleared.
/// - Ready/Failed: terminal, no-op.
fn drive_launch_outcome(
    db: &HcomDb,
    state: &DeliveryState,
    current_name: &str,
    current_status: &str,
    config: &ToolConfig,
    launch_outcome: &mut LaunchOutcome,
) {
    match *launch_outcome {
        LaunchOutcome::Pending => {
            if launch_ready_observed(db, current_name, config, state) {
                emit_launch_ready_once(db, state, current_name, launch_outcome);
            } else {
                maybe_emit_launch_blocked(
                    db,
                    state,
                    current_name,
                    current_status,
                    config,
                    launch_outcome,
                );
            }
        }
        LaunchOutcome::Blocked => {
            if launch_ready_observed(db, current_name, config, state) {
                emit_launch_ready_once(db, state, current_name, launch_outcome);
            }
        }
        LaunchOutcome::Ready | LaunchOutcome::Failed => {}
    }
}

/// Screen state snapshot for gate checks
#[derive(Clone)]
pub struct ScreenState {
    pub ready: bool,
    pub approval: bool,
    pub prompt_empty: bool,
    pub input_text: Option<String>,
    pub visible_tail: Option<String>,
    pub last_user_input: Instant,
    /// Timestamp of last output (for stability-based recovery)
    pub last_output: Instant,
    /// Terminal width in columns
    pub cols: u16,
    /// See [`crate::pty::screen::ScreenTracker::text_before_cursor`].
    pub before_cursor: Option<String>,
    /// Set when input_text transitions from non-empty to empty or temporarily
    /// undetected, i.e. a prompt was likely just submitted. The DB-side
    /// `status=active` update from the tool's UserPromptSubmit hook lags this
    /// screen-visible transition by a few hundred milliseconds, so the delivery
    /// gate must wait out that window or it will double-deliver: once via the
    /// hook (after the user's prompt runs) and once via PTY inject (during the
    /// race window where the gate sees
    /// `listening` + `prompt_empty`). See `SUBMIT_SETTLE_COOLDOWN_MS`.
    pub last_prompt_submit: Option<Instant>,
    /// Latched Cursor/Codex approval signal. Their TUI redraws can briefly erase
    /// both the dialog and title, which would flicker `approval` false while the
    /// prompt is still up. Latch true on any positive detection and only clear
    /// once the scrape has stayed negative. Antigravity keeps its immediate
    /// scrape. See `APPROVAL_SCRAPE_CLEAR_MS`.
    pub approval_scrape_latched: bool,
    /// When the approval scrape last turned negative (`None` while positive).
    pub approval_scrape_negative_since: Option<Instant>,
    /// A Claude TUI overlay is focused whose input box is NOT the current
    /// session's root prompt — the subagent navigator (a human may be typing
    /// into a subagent's box) or the `←` session switcher (input box is a
    /// new-session creator). Both share the parent's single PTY, so injecting the
    /// wake trigger would land in the wrong box; the gate defers while this is
    /// set (see `ScreenTracker::is_claude_subagent_nav_visible` /
    /// `is_claude_session_switcher_visible`). Also set while a Codex `/btw` side
    /// chat shows its composer (`is_codex_side_chat_visible`).
    pub nav_overlay: bool,
    /// Since when a Claude menu has covered the prompt (see
    /// `ScreenTracker::is_claude_menu_visible`).
    pub menu_since: Option<Instant>,
    /// The input box holds only a leftover `<hcom>` wake on one row: Claude put
    /// back a bare wake its hook blocked with nothing pending, or Codex dropped
    /// an Enter pressed during startup but kept the text (see
    /// `ScreenTracker::is_claude_leftover_wake` and `is_codex_leftover_wake`).
    /// It is hcom's own trigger, not a draft, so the gate submits it with Enter
    /// instead of waiting for an empty prompt that never comes.
    pub leftover_wake: bool,
    /// Codex is still starting with nothing to answer (see
    /// `ScreenTracker::is_codex_startup_loading`); the launch-blocked heuristic
    /// waits it out rather than reading a quiet loading screen as settled.
    pub startup_loading: bool,
}

impl Default for ScreenState {
    fn default() -> Self {
        Self {
            ready: false,
            approval: false,
            prompt_empty: false,
            input_text: None,
            visible_tail: None,
            last_user_input: Instant::now(),
            last_output: Instant::now(),
            cols: 80,
            before_cursor: None,
            last_prompt_submit: None,
            approval_scrape_latched: false,
            approval_scrape_negative_since: None,
            nav_overlay: false,
            menu_since: None,
            leftover_wake: false,
            startup_loading: false,
        }
    }
}

/// Window after an observed prompt-submit during which the delivery gate refuses
/// to inject. Covers the lag between the screen-visible input clear and the tool
/// hook's `status=active` update. Tuned from PTY test traces where the gap was
/// about 1s; round up for headroom.
pub(crate) const SUBMIT_SETTLE_COOLDOWN_MS: u64 = 1500;

/// Pause between seeing injected text in the composer and pressing Enter. A TUI
/// can take text and an Enter that arrive together for a paste: Codex drops the
/// Enter for 120 ms, Qoder submits the text twice. One pause for every tool,
/// because hcom can't know which others do this, or start to.
pub(crate) const PRE_ENTER_SETTLE: Duration = Duration::from_millis(250);

/// How long a negative approval scrape must hold before it clears the latched
/// signal. Redraw bursts (cursor's approval prompt animating its selection /
/// spinner, Codex on focus changes) emit partial frames that scrape as "no
/// approval"; the next full frame shows the prompt again and restarts the wait,
/// so the gate keeps reporting `approval`, not `prompt_has_text`.
///
/// The wait is measured on the scrape, not on quiet output: a TUI that never
/// stops redrawing (Codex's /voice meters, an animated status line) would
/// otherwise hold an answered approval forever.
pub(crate) const APPROVAL_SCRAPE_CLEAR_MS: u64 = 400;

/// Whether a negative approval scrape has held for `APPROVAL_SCRAPE_CLEAR_MS`.
pub(crate) fn approval_scrape_cleared(negative_since: Option<Instant>, now: Instant) -> bool {
    negative_since.is_some_and(|t| {
        now.saturating_duration_since(t) >= Duration::from_millis(APPROVAL_SCRAPE_CLEAR_MS)
    })
}

/// Latch decision for screen-scraped approval (Cursor, Codex). A partial-render
/// frame mid-redraw scrapes as "no approval"; holding the previous latch through
/// such transient false reads keeps the gate reporting `approval` instead of
/// falling through to `prompt_has_text`. The latch only clears once `settled`
/// confirms the prompt has genuinely left the screen.
pub(crate) fn latch_scraped_approval(prev: bool, scraped: bool, settled: bool) -> bool {
    if scraped {
        true
    } else if settled {
        false
    } else {
        prev
    }
}

impl DeliveryState {
    /// Check if user is actively typing (within cooldown)
    fn is_user_active(&self) -> bool {
        let screen = self.screen.read().unwrap();
        screen.last_user_input.elapsed().as_millis() < self.user_activity_cooldown_ms as u128
    }

    /// Check if user is actively typing using existing screen guard (avoids double lock)
    fn is_user_active_with_guard(&self, screen: &ScreenState) -> bool {
        screen.last_user_input.elapsed().as_millis() < self.user_activity_cooldown_ms as u128
    }
}

/// Evaluate gate conditions for message injection.
///
/// Returns whether it's safe to inject AND the reason if not.
/// NOTE: This only determines injection safety. Status updates (setting "blocked")
/// happen separately in the delivery loop by checking screen.approval directly.
///
/// Check order determines gate.reason but NOT status behavior:
/// 1. require_idle - if agent active, reason="not_idle"
/// 2. approval - if approval showing, reason="approval"
/// 3. block_on_user_activity - if user recently typed, reason="user_active"
/// 4. submit-settle cooldown - if prompt just submitted, reason="submit_settle"
/// 5. require_ready_prompt - if prompt not visible, reason="not_ready"
/// 6. require_prompt_empty - if prompt has user text, reason="prompt_has_text",
///    unless it is only a leftover `<hcom>` wake (Claude, Codex): then the gate opens
///    with reason="leftover_wake" and the loop presses Enter alone
///
/// The delivery loop checks screen.approval directly for status="blocked",
/// so Codex OSC9 detection works even when agent is active (gate returns "not_idle").
pub(crate) fn evaluate_gate(
    config: &ToolConfig,
    state: &DeliveryState,
    is_idle: bool,
) -> GateResult {
    let screen = state.screen.read().unwrap();

    // Check idle FIRST - if agent is busy, that's normal, don't alert
    if config.require_idle && !is_idle {
        return GateResult {
            safe: false,
            reason: "not_idle",
        };
    }
    // Approval check only runs if agent is idle (passed require_idle)
    if config.block_on_approval && screen.approval {
        return GateResult {
            safe: false,
            reason: "approval",
        };
    }
    if config.block_on_user_activity && state.is_user_active_with_guard(&screen) {
        return GateResult {
            safe: false,
            reason: "user_active",
        };
    }
    // A Claude nav overlay (subagent navigator or `←` session switcher) or a
    // Codex side chat may be focused: the wake trigger writes to the shared
    // stdin, which the tool routes to the focused view — not the root prompt.
    // Defer, or the box-emptiness checks below would scrape that view's box and
    // pass. Only ever set for those two, so no config flag is needed.
    if screen.nav_overlay {
        return GateResult {
            safe: false,
            reason: "nav_overlay",
        };
    }
    // Submit-edge cooldown: after the screen shows the input clearing, the
    // tool's hook hasn't yet flipped DB status to active. Without this,
    // `require_idle + prompt_empty` both look true and we double-inject. Only
    // applies to tools that gate on idleness; bootstrap-style paths (opencode)
    // run with `require_idle=false` and skip this entirely.
    if config.require_idle
        && let Some(submit_at) = screen.last_prompt_submit
        && submit_at.elapsed().as_millis() < SUBMIT_SETTLE_COOLDOWN_MS as u128
    {
        return GateResult {
            safe: false,
            reason: "submit_settle",
        };
    }
    if config.require_ready_prompt && !screen.ready {
        return GateResult {
            safe: false,
            reason: "not_ready",
        };
    }
    if config.require_prompt_empty && !screen.prompt_empty {
        // Our own `<hcom>`, alone in the box (put back after Claude's hook
        // blocked a bare wake, or kept when Codex dropped a startup Enter), is
        // not a draft to protect: treating it as one
        // held every later message at `prompt_has_text`.
        // Submitting it hands the pending batch to the UserPromptSubmit hook.
        if screen.leftover_wake {
            return GateResult {
                safe: true,
                reason: REASON_LEFTOVER_WAKE,
            };
        }
        return GateResult {
            safe: false,
            reason: "prompt_has_text",
        };
    }

    GateResult {
        safe: true,
        reason: "ok",
    }
}

fn launch_ready_observed(
    db: &HcomDb,
    name: &str,
    config: &ToolConfig,
    state: &DeliveryState,
) -> bool {
    let screen = state.screen.read().unwrap();
    if config.block_on_approval && screen.approval {
        return false;
    }
    // Copilot's SessionStart hook binds the real CLI session after startup and
    // only after the initial prompt has completed. That binding is authoritative
    // readiness evidence even when newer Copilot versions omit or redraw the
    // historical "/ commands" footer before the screen scraper observes it.
    if config.tool == "copilot" && db.has_session(name) {
        return true;
    }
    // A plugin that bound its session (a kind='plugin' notify endpoint) proves
    // both that the tool is up and that hcom can deliver, whatever the screen shows.
    if db.has_notify_endpoint_kind(name, "plugin") {
        return true;
    }
    if config.launch_ready_on_plugin_bind {
        // For Pi, OMP, Hermes and native Claude nothing else counts: their chrome
        // is configurable, and a broken extension can still render it, so
        // requiring the bind makes a dead extension block.
        return false;
    }
    if config.launch_requires_ready && !screen.ready {
        return false;
    }
    if config.require_prompt_empty && !screen.prompt_empty {
        return false;
    }
    true
}

/// Mark launch phase complete: clears the shared flag so the PTY proxy can
/// stop publishing launch-only signals.
fn mark_launch_phase_complete(
    state: &DeliveryState,
    outcome: &mut LaunchOutcome,
    next: LaunchOutcome,
) {
    *outcome = next;
    state.launch_phase_active.store(false, Ordering::Release);
}

/// The turn or approval prompt a hook reported while the tool was starting.
/// Launch bookkeeping must not replace it with `listening`.
fn hook_status(db: &HcomDb, name: &str) -> Option<&'static str> {
    let (status, context) = db.get_status(name).ok().flatten()?;
    match status.as_str() {
        ST_ACTIVE => Some(ST_ACTIVE),
        ST_BLOCKED if context != "launch_blocked" => Some(ST_BLOCKED),
        _ => None,
    }
}

fn emit_launch_ready_once(
    db: &HcomDb,
    state: &DeliveryState,
    current_name: &str,
    outcome: &mut LaunchOutcome,
) {
    // Allow Pending → Ready (first readiness) and Blocked → Ready (recovery,
    // e.g. user accepted agy's trust-folder prompt after launch_blocked fired).
    // Ready/Failed are terminal and re-fire is a no-op.
    let was_blocked = matches!(outcome, LaunchOutcome::Blocked);
    if !outcome.is_pending() && !was_blocked {
        return;
    }
    let context = if was_blocked {
        "launch_blocked_cleared"
    } else {
        "ready_observed"
    };
    let status = hook_status(db, current_name).unwrap_or(ST_LISTENING);
    if status == ST_LISTENING
        && let Err(e) = db.set_status(current_name, ST_LISTENING, context)
    {
        log_warn(
            "native",
            "delivery.launch_ready_status_fail",
            &format!("Failed to mark launch ready for {}: {}", current_name, e),
        );
        return;
    }
    if let Err(e) = db.emit_ready_event(current_name, status, context) {
        log_warn(
            "native",
            "delivery.launch_ready_event_fail",
            &format!("Failed to emit launch ready for {}: {}", current_name, e),
        );
        return;
    }
    mark_launch_phase_complete(state, outcome, LaunchOutcome::Ready);
}

fn emit_launch_failed_if_needed(
    db: &HcomDb,
    state: &DeliveryState,
    current_name: &str,
    outcome: &mut LaunchOutcome,
    reason: &str,
) {
    if !outcome.is_pending()
        || !state.launch_phase_active.load(Ordering::Acquire)
        || std::env::var("HCOM_LAUNCHED").as_deref() != Ok("1")
    {
        return;
    }
    let detail = "launch failed: readiness was never observed before the PTY delivery loop exited";
    if let Err(e) =
        db.emit_launch_failed_event(current_name, ST_INACTIVE, "launch_failed", reason, detail)
    {
        log_warn(
            "native",
            "delivery.launch_failed_event_fail",
            &format!("Failed to emit launch_failed for {}: {}", current_name, e),
        );
    }
    mark_launch_phase_complete(state, outcome, LaunchOutcome::Failed);
}

fn emit_launch_blocked_once(
    db: &HcomDb,
    state: &DeliveryState,
    current_name: &str,
    outcome: &mut LaunchOutcome,
    detail: &str,
) {
    if !outcome.is_pending() || std::env::var("HCOM_LAUNCHED").as_deref() != Ok("1") {
        return;
    }

    if let Err(e) = db.set_status(current_name, ST_BLOCKED, "launch_blocked") {
        log_warn(
            "native",
            "delivery.launch_blocked_status_fail",
            &format!(
                "Failed to set launch_blocked status for {}: {}",
                current_name, e
            ),
        );
        return;
    }

    if let Err(e) = db.emit_launch_blocked_event(
        current_name,
        ST_BLOCKED,
        "launch_blocked",
        "screen_settled_not_ready",
        detail,
    ) {
        log_warn(
            "native",
            "delivery.launch_blocked_event_fail",
            &format!("Failed to emit launch_blocked for {}: {}", current_name, e),
        );
    }
    mark_launch_phase_complete(state, outcome, LaunchOutcome::Blocked);
}

fn maybe_emit_launch_blocked(
    db: &HcomDb,
    state: &DeliveryState,
    current_name: &str,
    current_status: &str,
    config: &ToolConfig,
    outcome: &mut LaunchOutcome,
) {
    // Plugin-driven tools bind their extension slightly after the TUI settles;
    // give that bind a generous grace so a slow-but-valid launch is not
    // transient-blocked (drive_launch_outcome would recover it to Ready, but the
    // spurious blocked event is noisy). A genuinely dead extension still blocks
    // once the grace elapses with no kind='plugin' endpoint.
    const SETTLE_THRESHOLD: Duration = Duration::from_millis(1500);
    const PLUGIN_BIND_GRACE: Duration = Duration::from_secs(10);
    // OpenCode and Kilo are ready on either signal, but started with a prompt they
    // never show the ready pattern, so only the bind is left to wait for.
    let awaits_bind =
        config.launch_ready_on_plugin_bind || matches!(config.tool.as_str(), "opencode" | "kilo");
    let settle_threshold = if awaits_bind {
        PLUGIN_BIND_GRACE
    } else {
        SETTLE_THRESHOLD
    };

    if !outcome.is_pending() || current_status == ST_ACTIVE {
        return;
    }

    let screen = state.screen.read().unwrap();
    if screen.startup_loading {
        return;
    }
    let tail_text = screen.visible_tail.as_deref().unwrap_or("");
    // Gemini's animated startup banner keeps emitting output for ~60s, defeating
    // the settle heuristic. Its trust prompt is distinctive — fire immediately
    // when it appears rather than waiting for the banner animation to stop.
    let trust_prompt_visible = tail_text.contains("Do you trust the files in this folder?");
    if !trust_prompt_visible && screen.last_output.elapsed() < settle_threshold {
        return;
    }
    let Some(tail) = screen
        .visible_tail
        .as_deref()
        .filter(|s| !s.trim().is_empty())
    else {
        return;
    };

    let reason = if config.launch_ready_on_plugin_bind {
        "screen settled but the hcom plugin never connected"
    } else {
        "screen settled before readiness"
    };
    let detail = format!(
        "launch blocked: {reason}; run `hcom term {}`\n{}",
        current_name, tail
    );
    drop(screen);
    emit_launch_blocked_once(db, state, current_name, outcome, &detail);
}

/// Inject text to PTY via TCP (text only, no Enter).
/// Strips all C0 control chars (0x00-0x1F) except tab. This blocks ESC (0x1B),
/// so ANSI escape sequences cannot pass through.
pub(crate) fn inject_text(inject: &InjectAddr, text: &str) -> bool {
    let safe_text: String = text
        .chars()
        .filter(|c| *c >= ' ' || *c == '\t') // >= 0x20 or tab; blocks ESC, NULL, BEL, etc.
        .collect();

    !safe_text.is_empty() && send_to_pty(inject, safe_text.as_bytes())
}

/// Inject Enter key to PTY via TCP
pub(crate) fn inject_enter(inject: &InjectAddr) -> bool {
    send_to_pty(inject, b"\r")
}

fn send_to_pty(inject: &InjectAddr, text: &[u8]) -> bool {
    TcpStream::connect(("127.0.0.1", inject.port))
        .is_ok_and(|mut stream| stream.write_all(&inject.text_request(text)).is_ok())
}

/// How long a side chat or draft must block typing before the wake goes through
/// Codex's own queue.
const CODEX_QUEUE_AFTER: Duration = Duration::from_secs(2);

/// Codex looks for messages queued by another process every 10 s.
const CODEX_QUEUE_PICKUP: Duration = Duration::from_secs(15);

fn bound_session(db: &HcomDb, name: &str) -> Option<String> {
    db.get_instance_full(name)
        .ok()
        .flatten()?
        .session_id
        .filter(|id| !id.is_empty())
}

/// How long a menu must stay open before the agent counts as blocked: a user
/// passing through `/model` is not worth an event.
const MENU_BLOCKED_AFTER: Duration = Duration::from_secs(5);
const MENU_CONTEXT: &str = "tui:menu-open";

/// Report an idle Claude whose prompt is covered by a menu as blocked. Claude
/// runs no hook for a menu it opens itself (`/rate-limit-options`) and holds
/// every submission until it is answered, so `listening` would be wrong.
fn publish_menu_status(db: &HcomDb, state: &DeliveryState, name: &str) {
    // The trust dialog at startup looks the same. Until a session is bound the
    // status marks the row as a launch, which SessionStart needs to bind it.
    if bound_session(db, name).is_none() {
        return;
    }
    let since = state.screen.read().ok().and_then(|s| s.menu_since);
    let Ok(Some((status, context))) = db.get_status(name) else {
        return;
    };
    let (status, context, detail) = match since {
        Some(at) if status == ST_LISTENING && at.elapsed() >= MENU_BLOCKED_AFTER => {
            (ST_BLOCKED, MENU_CONTEXT, "a menu is open in Claude")
        }
        None if status == ST_BLOCKED && context == MENU_CONTEXT => {
            // Not a `tui:` context: the TUI draws those as blocked.
            (ST_LISTENING, "", "")
        }
        _ => return,
    };
    let position = db.get_cursor(name);
    let mut data = serde_json::json!({
        "status": status, "context": context, "position": position,
    });
    if !detail.is_empty() {
        data["detail"] = serde_json::json!(detail);
    }
    if let Err(e) = db
        .set_status(name, status, context)
        .and_then(|()| db.log_event("status", name, &data).map(|_| ()))
    {
        log_warn(
            "native",
            "delivery.menu_status_fail",
            &format!("{name}: {e}"),
        );
    }
}

/// Fixed retry delay between gate-blocked delivery attempts.
/// TCP notify handles the fast path (instant wake on status change);
/// this is the fallback polling interval for missed notifications.
/// Initial retry delay: 0.25s.
const RETRY_DELAY: Duration = Duration::from_millis(250);

/// Timeout for phase 1 (text render verification).
const PHASE1_TIMEOUT: Duration = Duration::from_secs(10);

/// Classify the prompt text relative to the text injected by this delivery attempt.
///
/// Only an exact match grants submit authority. A substring match is deliberately
/// classified as mixed because pressing Enter would also submit unrelated text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PromptOwnership {
    Exclusive,
    Mixed,
    Other,
}

fn prompt_ownership(input_text: Option<&str>, injected_text: &str) -> PromptOwnership {
    match input_text {
        Some(input) if !injected_text.is_empty() && input == injected_text => {
            PromptOwnership::Exclusive
        }
        Some(input) if !injected_text.is_empty() && input.contains(injected_text) => {
            PromptOwnership::Mixed
        }
        _ => PromptOwnership::Other,
    }
}

/// Ownership of the prompt before an Enter (first or retry). A leftover wake is
/// only ours while the scrape still sees it alone on one row: the prompt row
/// keeps reading `<hcom>` after the user adds a second line, so text alone
/// cannot tell the leftover from a draft that starts with it.
fn submit_ownership(screen: &ScreenState, injected_text: &str, leftover: bool) -> PromptOwnership {
    match prompt_ownership(screen.input_text.as_deref(), injected_text) {
        PromptOwnership::Exclusive if leftover && !screen.leftover_wake => PromptOwnership::Mixed,
        ownership => ownership,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase1Decision {
    Rendered,
    MixedPrompt,
    Waiting,
    TimedOut,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VerifyTimeoutDecision {
    DeliveredWithoutCursor,
    Retry,
    FastFail,
    Reset,
}

fn verify_timeout_decision(
    tool: Option<Tool>,
    has_pending: bool,
    inject_attempt: u32,
) -> VerifyTimeoutDecision {
    if !has_pending {
        return VerifyTimeoutDecision::DeliveredWithoutCursor;
    }
    if matches!(tool, Some(Tool::Claude)) {
        return VerifyTimeoutDecision::FastFail;
    }
    if inject_attempt < 3 {
        VerifyTimeoutDecision::Retry
    } else {
        VerifyTimeoutDecision::Reset
    }
}

/// Decide phase-1 state from one screen snapshot. Ownership checks intentionally
/// precede the deadline so a complete render observed at the boundary succeeds.
fn phase1_decision(
    input_text: Option<&str>,
    injected_text: &str,
    elapsed: Duration,
) -> Phase1Decision {
    match prompt_ownership(input_text, injected_text) {
        PromptOwnership::Exclusive => Phase1Decision::Rendered,
        PromptOwnership::Mixed => Phase1Decision::MixedPrompt,
        PromptOwnership::Other if elapsed > PHASE1_TIMEOUT => Phase1Decision::TimedOut,
        PromptOwnership::Other => Phase1Decision::Waiting,
    }
}

/// Timeout for phase 2 (text clear verification).
const PHASE2_TIMEOUT: Duration = Duration::from_secs(2);

/// Overall verification timeout for cursor advance.
const VERIFY_TIMEOUT: Duration = Duration::from_secs(10);

/// Start an OpenCode/Kilo session for mail that arrived before one existed. The
/// plugin creates the session and shows it in the TUI when woken on its
/// `session_start` port. OpenCode 2's plugin cannot show one, so it registers no
/// port, and a body-free wake typed into the TUI starts the session instead.
/// Returns the wake if one was typed; the caller submits it. A plugin wake is
/// repeated each pass until it binds.
fn start_plugin_session(db: &HcomDb, state: &DeliveryState, name: &str) -> Option<TypedWake> {
    use crate::notify::WakeKind;
    if db.has_notify_endpoint_kind(name, WakeKind::SessionStart.as_str()) {
        crate::notify::wake(db, name, &[WakeKind::SessionStart]);
        log_info(
            "native",
            "delivery.session_start_wake",
            &format!("{}: asked the plugin to start a session", name),
        );
        return None;
    }
    let cols = {
        let screen = state.screen.read().ok()?;
        // No cursor: a dialog has focus and would get the text.
        screen.before_cursor.as_ref()?;
        screen.cols
    };
    // Taken first: the user may type right after the wake.
    let typed_at = Instant::now();
    let input_box_width = (cols as usize).saturating_sub(15).max(10);
    let text = build_wake_inject_text(db, name, input_box_width);
    if !inject_text(&state.inject, &text) {
        return None;
    }
    log_info(
        "native",
        "delivery.bootstrap_inject",
        &format!(
            "Bootstrap inject for {}: '{}'",
            name,
            truncate_chars(&text, 40)
        ),
    );
    Some(TypedWake {
        text,
        typed_at,
        last_enter: None,
        stuck_since: None,
        blocked: false,
    })
}

/// OpenCode draws its composer seconds before its agents have loaded on a slow
/// start, and ignores Enter until then, leaving the typed wake in the composer.
/// Press Enter again this often while it stays there.
const TYPED_WAKE_ENTER_INTERVAL: Duration = Duration::from_secs(5);

/// Stop pressing Enter on a typed wake after this long.
const TYPED_WAKE_TIMEOUT: Duration = Duration::from_secs(60);

/// How long a typed wake may be stuck before the agent shows as blocked. Longer
/// than an accepted wake takes to bind its session.
const TYPED_WAKE_BLOCKED_AFTER: Duration = Duration::from_secs(10);

/// A wake typed into the TUI to start its first session.
struct TypedWake {
    text: String,
    typed_at: Instant,
    last_enter: Option<Instant>,
    stuck_since: Option<Instant>,
    blocked: bool,
}

impl TypedWake {
    /// The composer has focus and ends with the wake. The wake can also be
    /// readable behind a dialog, but then the cursor is hidden or elsewhere.
    fn in_composer(&self, screen: &ScreenState) -> bool {
        // A long wake wraps between words, so its last row may hold only the last.
        let last_word = self.text.rsplit(' ').next().unwrap_or(&self.text);
        screen
            .before_cursor
            .as_deref()
            .is_some_and(|before| before.ends_with(last_word))
    }

    /// Once the user types, the composer is theirs and Enter could submit a draft.
    fn user_typed(&self, screen: &ScreenState) -> bool {
        screen.last_user_input > self.typed_at
    }

    fn wants_enter(&self, screen: &ScreenState, now: Instant) -> bool {
        self.in_composer(screen)
            && !self.user_typed(screen)
            && now.duration_since(self.typed_at) <= TYPED_WAKE_TIMEOUT
            && self
                .last_enter
                .is_none_or(|at| now.duration_since(at) >= TYPED_WAKE_ENTER_INTERVAL)
    }

    /// Why the wake cannot start a session right now, if it cannot.
    fn stuck(&self, screen: &ScreenState, now: Instant) -> Option<&'static str> {
        if screen.before_cursor.is_none() {
            Some("dialog open")
        } else if self.user_typed(screen) {
            None
        } else if !self.in_composer(screen) {
            Some("dialog open")
        } else if now.duration_since(self.typed_at) > TYPED_WAKE_TIMEOUT {
            Some("message not sent")
        } else {
            None
        }
    }

    /// Submit the wake if the composer still holds it, and show the agent as
    /// blocked while something else is in the way.
    fn drive(&mut self, db: &HcomDb, state: &DeliveryState, name: &str) {
        let now = Instant::now();
        let (enter, stuck) = match state.screen.read() {
            Ok(screen) => (self.wants_enter(&screen, now), self.stuck(&screen, now)),
            Err(_) => return,
        };
        if enter {
            inject_enter(&state.inject);
            if self.last_enter.replace(now).is_some() {
                log_info(
                    "native",
                    "delivery.bootstrap_enter_retry",
                    &format!("{name}: no session yet, pressed Enter again"),
                );
            }
        }
        let Some(reason) = stuck else {
            self.stuck_since = None;
            if std::mem::take(&mut self.blocked) {
                lifecycle::set_status(db, name, ST_LISTENING, "", Default::default());
            }
            return;
        };
        let since = *self.stuck_since.get_or_insert(now);
        if !self.blocked && now.duration_since(since) >= TYPED_WAKE_BLOCKED_AFTER {
            self.blocked = true;
            let detail = format!("waiting to start its first session; run `hcom term {name}`");
            log_warn(
                "native",
                "delivery.bootstrap_blocked",
                &format!("{name}: {reason}, {detail}"),
            );
            lifecycle::set_status(
                db,
                name,
                ST_BLOCKED,
                reason,
                lifecycle::StatusUpdate {
                    detail: &detail,
                    ..Default::default()
                },
            );
        }
    }
}

/// How long to wait in idle state before checking again.
const IDLE_WAIT: Duration = Duration::from_secs(30);

/// How long messages may sit pending at an idle Copilot with extension
/// delivery before the PTY loop logs that the extension is not delivering.
const EXTENSION_STALL_WARN: Duration = Duration::from_secs(20);

/// Log (once per episode) when a Copilot launched with extension delivery has
/// messages pending while idle, which only the extension can deliver. Says
/// whether the extension ever registered, which separates "Copilot did not
/// load it" from "it loaded but is not delivering".
fn watch_extension_stall(db: &HcomDb, name: &str, since: &mut Option<Instant>, warned: &mut bool) {
    if !(db.has_pending(name) && db.is_idle(name)) {
        *since = None;
        *warned = false;
        return;
    }
    let started = *since.get_or_insert_with(Instant::now);
    if *warned || started.elapsed() < EXTENSION_STALL_WARN {
        return;
    }
    *warned = true;
    let detail = match db.get_notify_endpoint_port(name, "plugin") {
        None => "the hcom Copilot extension never registered; check `/extensions` in Copilot \
                 and its logs (~/.copilot/logs), or `hcom config copilot_delivery inject`"
            .to_string(),
        Some(port) => {
            let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
            if TcpStream::connect_timeout(&addr, Duration::from_millis(200)).is_ok() {
                format!(
                    "the hcom Copilot extension answers on port {port} but has not delivered; \
                     look for plugin.copilot_* events in hcom.log"
                )
            } else {
                format!(
                    "the hcom Copilot extension stopped (port {port} refused); Copilot restarts \
                     extensions on /clear, or check `/extensions`"
                )
            }
        }
    };
    log_warn(
        "native",
        "delivery.copilot_extension_stalled",
        &format!(
            "{name}: messages pending {}s while idle; {detail}",
            started.elapsed().as_secs()
        ),
    );
}

/// Maximum number of Enter-key retries during phase 2 (text clear).
const MAX_ENTER_ATTEMPTS: u32 = 3;

/// Re-publish a liveness refresh at most this often (seconds).
const LIVENESS_REFRESH_SECS: f64 = 10.0;
/// Floor on the spacing between two refreshes; also dedupes a post-wait refresh
/// from the pre-wait one of the next pass.
const LIVENESS_MIN_SPACING_SECS: f64 = 0.5;
/// Longest stretch an inject delivery attempt runs without a refresh chance:
/// PHASE1 + MAX_ENTER_ATTEMPTS x PHASE2 + VERIFY.
const INJECT_PHASES_MAX: Duration = Duration::from_secs(26);
/// Worst age of a liveness signal the loop can produce on the native path: the
/// 10 s throttle, one 1 s loop pass and one failed (5 s busy) attempt. Must stay
/// below every consumer: wake beacon 30 s, TCP heartbeat 35 s, orphan prune 60 s.
pub(crate) const LIVENESS_WORST_AGE_SECS: i64 = 16;
const _: () = assert!(LIVENESS_WORST_AGE_SECS < 30);

/// Wait between passes of the plugin-mode loop.
fn plugin_wait(awaiting_ready: bool, claude_mod: bool) -> Duration {
    if awaiting_ready {
        Duration::from_millis(250)
    } else if claude_mod {
        Duration::from_secs(1)
    } else {
        IDLE_WAIT
    }
}

/// Throttled liveness writes for a long-lived delivery loop.
///
/// One refresh publishes every signal the loop owes the rest of the system:
/// the wake beacon (and drift window) that short-lived processes read, the
/// instance heartbeat, and the pty/inject endpoints. They share one write
/// transaction on a loop-owned side connection (`synchronous=NORMAL`: nothing
/// it commits is a message, cursor or ack) so the delivery connection stays
/// FULL. A one-shot like `hcom list` reaps stale instances but cannot detect a
/// sleep on its own, so the beacon must travel with the heartbeat.
///
/// A refresh is written when forced (first call, after `invalidate`, name/port
/// change, pty endpoint row missing, wall clock behind) or when the last
/// successful one is older than `max(10 s - next_gap, 0.5 s)`, where `next_gap`
/// is the longest time until the loop gets another chance. The stamp is taken
/// only on a commit whose heartbeat matched a row, so a failure retries.
#[derive(Default)]
struct LivenessRefresh {
    side: Option<HcomDb>,
    last_ok: Option<f64>,
    key: Option<(String, u16, u16)>,
}

fn open_side() -> Option<HcomDb> {
    // open() runs any schema migration, which therefore commits FULL.
    match HcomDb::open() {
        Ok(mut db) => {
            db.relax_commit_sync();
            Some(db)
        }
        Err(e) => {
            log_warn(
                "native",
                "delivery.liveness_open_fail",
                &format!("Liveness side connection unavailable: {e}"),
            );
            None
        }
    }
}

impl LivenessRefresh {
    fn open() -> Self {
        Self {
            side: open_side(),
            ..Default::default()
        }
    }

    #[cfg(test)]
    fn with_side(side: Option<HcomDb>) -> Self {
        Self {
            side,
            ..Default::default()
        }
    }

    fn due(&self, key: (&str, u16, u16), now: f64, next_gap: Duration) -> bool {
        let Some(last) = self.last_ok else {
            return true;
        };
        if self
            .key
            .as_ref()
            .is_none_or(|(n, p, i)| (n.as_str(), *p, *i) != key)
        {
            return true;
        }
        if now < last {
            return true;
        }
        let spacing =
            (LIVENESS_REFRESH_SECS - next_gap.as_secs_f64()).max(LIVENESS_MIN_SPACING_SECS);
        now - last >= spacing
    }

    /// Force the next `refresh` to write (DB replaced, ownership regained).
    fn invalidate(&mut self) {
        self.last_ok = None;
    }

    fn refresh(
        &mut self,
        db: &HcomDb,
        name: &str,
        notify_port: u16,
        inject: &InjectAddr,
        next_gap: Duration,
        now: f64,
    ) {
        // Read on the delivery connection; a missing row (DB reset, recreated
        // instance) forces a write.
        let endpoint_ok = db.get_notify_endpoint_port(name, "pty") == Some(notify_port);
        if endpoint_ok && !self.due((name, notify_port, inject.port), now, next_gap) {
            return;
        }
        // Reopen only when a write is due.
        if self.side.is_none() && !cfg!(test) {
            self.side = open_side();
        }
        if let Some(side) = self.side.as_mut() {
            side.reconnect_if_stale();
        }
        // No side connection: fall back to the FULL delivery connection, never skip.
        let w = self.side.as_ref().unwrap_or(db);
        let result = w.with_write_scope(|| {
            crate::instance_lifecycle::is_in_wake_grace_publishing(w);
            w.update_heartbeat(name)?;
            let alive = w.conn().changes() > 0;
            w.refresh_pty_endpoints(name, notify_port, inject)?;
            Ok(alive)
        });
        match result {
            Ok(true) => {
                self.last_ok = Some(now);
                self.key = Some((name.to_string(), notify_port, inject.port));
            }
            // Instance row missing: retry on the next pass.
            Ok(false) => {}
            Err(e) => log_warn(
                "native",
                "delivery.heartbeat_fail",
                &format!("Failed to refresh liveness: {e}"),
            ),
        }
    }
}

/// Delivery state machine for the native PTY path (Claude/Gemini/Codex/Antigravity).
///
/// OpenCode bypasses this entirely — it early-returns with its own loop
/// inside `run_delivery_loop`.
/// - `Pending`: evaluates gate + idle checks, performs text injection
/// - `WaitTextRender`: confirms injected text appeared in the prompt, sends Enter on match
/// - `WaitTextClear`: verifies prompt cleared after Enter, retries Enter on timeout
/// - `VerifyCursor`: waits for hook-side cursor advance (falls back to has_pending==false)
/// - `WakeUnacknowledged`: Claude accepted the wake but its hook did not consume
///   pending messages; automatic reinjection stays latched until hook-side
///   progress, a subsequent session-switcher cycle, or a process restart
///
/// Non-Claude failed verification returns to `Pending`; success goes to `Idle`
/// or `Pending` (if more queued).
#[derive(Debug, Clone, Copy, PartialEq)]
enum State {
    Idle,
    Pending,
    WaitTextRender,
    WaitTextClear,
    VerifyCursor,
    WakeUnacknowledged,
}

/// A running `hcom listen` is a quiet tool call, not a missed turn end; it
/// delivers itself, so stability-based status recovery must leave it alone.
pub(crate) fn in_listen(db: &HcomDb, name: &str) -> bool {
    db.has_notify_endpoint_kind(name, "listen")
        || db.has_notify_endpoint_kind(name, "listen_filter")
}

/// Run the delivery loop — surfaces out-of-band hcom messages into the tool's
/// conversation by injecting text at a safe prompt state.
///
/// This is the main delivery thread function. It:
/// 1. Waits for messages (notify-driven)
/// 2. Evaluates gate conditions
/// 3. Injects text and verifies delivery
/// 4. Retries with backoff on failure
///
/// The optional `shared_name` and `shared_status` Arcs are updated on rebind/status change
/// to keep the main PTY loop's OSC title override in sync.
#[allow(clippy::too_many_arguments)] // Tracked: hook-comms-8vs (refactor delivery loop)
pub fn run_delivery_loop(
    running: Arc<AtomicBool>,
    db: &mut HcomDb,
    notify: &NotifyServer,
    state: &DeliveryState,
    instance_name: &str,
    config: &ToolConfig,
    shared_name: Option<Arc<std::sync::RwLock<String>>>,
    shared_status: Option<Arc<std::sync::RwLock<String>>>,
    title_wake: Option<TitleWake>,
) {
    // Resolve authoritative instance name from process binding.
    // The instance_name parameter is a fallback - the binding is the source of truth
    // because it can change (e.g., Claude session resume switches to canonical instance).
    let process_id = Config::get().process_id.unwrap_or_default();
    let mut current_name = if !process_id.is_empty() {
        match db.get_process_binding(&process_id) {
            Ok(Some(name)) => name,
            Ok(None) => instance_name.to_string(),
            Err(e) => {
                log_error(
                    "native",
                    "delivery.init",
                    &format!(
                        "DB error getting process binding: {} - using instance_name",
                        e
                    ),
                );
                instance_name.to_string()
            }
        }
    } else {
        instance_name.to_string()
    };

    log_info(
        "native",
        "delivery.init",
        &format!(
            "Delivery loop starting: name={}, process_id={}, tool={}, require_idle={}",
            current_name, process_id, config.tool, config.require_idle
        ),
    );

    // This choice is frozen in the launch environment, never mod health.
    let claude_mod = config.tool == "claude" && crate::hooks::claude_mod::launched_native();
    let copilot_extension =
        config.tool == "copilot" && crate::hooks::copilot::extension_delivery_enabled();
    let mut launch_outcome = LaunchOutcome::Pending;

    // Set initial listening status AFTER resolving authoritative name. This is
    // runtime state only; launch readiness is emitted explicitly below after
    // the delivery loop observes a usable screen state.
    if hook_status(db, &current_name).is_none()
        && let Err(e) = db.set_status(&current_name, "listening", "start")
    {
        log_error(
            "native",
            "delivery.status.fail",
            &format!("Failed to set initial status: {}", e),
        );
    }

    // Set tcp_mode flag to indicate native PTY is handling delivery.
    // Also re-asserted on every heartbeat (self-heals after DB reset/instance recreation).
    if let Err(e) = db.update_tcp_mode(&current_name, true) {
        log_warn(
            "native",
            "delivery.tcp_mode_fail",
            &format!("Failed to set tcp_mode: {}", e),
        );
    } else {
        log_info(
            "native",
            "delivery.tcp_mode",
            &format!("Set tcp_mode=true for {}", current_name),
        );
    }

    // Set shared display name for PTY title (tag-name or just name)
    if let Some(ref shared) = shared_name
        && let Ok(mut s) = shared.write()
    {
        *s = full_display_name(db, &current_name);
    }

    // Resolve once: only delivery-loop iterations push labels, so a single
    // backend handle (or None) is captured at startup. First iteration will
    // push the initial label, subsequent iterations only push on change.
    let mut host_label = host_label::HostLabel::resolve();

    // Plugin tools (OpenCode, Kilo, Pi, OMP, Hermes): the plugin delivers once it
    // has a session. Pi, OMP and Hermes bind theirs at startup; OpenCode and Kilo
    // create one on the first prompt, so mail that waits before then needs a
    // session started.
    use crate::tool::Tool;
    use std::str::FromStr;
    if let Some(launch) = state.grok_acp.as_ref() {
        grok::run(
            launch,
            &running,
            db,
            notify,
            state,
            &process_id,
            &mut current_name,
            config,
            &shared_name,
            &shared_status,
            &title_wake,
            &mut host_label,
            &mut launch_outcome,
        );
    } else if let Ok(tool) = Tool::from_str(&config.tool)
        && (matches!(
            tool,
            Tool::OpenCode | Tool::Kilo | Tool::Pi | Tool::Omp | Tool::Hermes
        ) || claude_mod
            || copilot_extension)
    {
        let mut liveness = LivenessRefresh::open();
        log_info(
            "native",
            "delivery.plugin_mode",
            &format!(
                "Plugin mode for {}: the plugin handles delivery (tool={}, claude_mod={}, copilot_extension={})",
                current_name, config.tool, claude_mod, copilot_extension
            ),
        );
        // Only OpenCode and Kilo need a first session started; a Claude mod or
        // Copilot extension never bootstraps by typing into the terminal.
        let mut session_started = !matches!(tool, Tool::OpenCode | Tool::Kilo);
        // Mail sent before this thread registered its notify port never wakes
        // it, so the first pass checks for pending mail without waiting.
        let mut first_pass = true;
        // Mail is waiting for the TUI to come up; poll its screen.
        let mut awaiting_ready = false;
        let mut typed_wake: Option<TypedWake> = None;
        let mut stall_since: Option<Instant> = None;
        let mut stall_warned = false;

        // Status tracking for terminal title updates
        let mut current_status = ST_LISTENING.to_string();

        while running.load(Ordering::Acquire) {
            refresh_title_state(TitleRefresh {
                db,
                process_id: &process_id,
                current_name: &mut current_name,
                current_status: &mut current_status,
                shared_name: &shared_name,
                shared_status: &shared_status,
                title_wake: &title_wake,
                tool: &config.tool,
                host_label: &mut host_label,
            });
            // Stopped (or mid session switch): the name may now belong to
            // another launch, so leave its row, endpoints and terminal alone.
            if !instance_owns_process_binding(db, &process_id, &current_name) {
                liveness.invalidate();
                notify.wait(RETRY_DELAY);
                db.reconnect_if_stale();
                continue;
            }
            drive_launch_outcome(
                db,
                state,
                &current_name,
                &current_status,
                config,
                &mut launch_outcome,
            );
            if config.tool == "claude" {
                publish_menu_status(db, state, &current_name);
            }

            // report_health waits for SessionStart and the mod's connect grace.
            if claude_mod
                && let Err(error) =
                    crate::hooks::claude_mod::report_health(db, &process_id, &current_name)
            {
                log_warn("native", "claude.mod_health_failed", &error.to_string());
            }
            // Wait for notify or timeout. Native Claude monitoring also
            // notices a missing/failed mod, so it checks every second.
            let launching = matches!(
                launch_outcome,
                LaunchOutcome::Pending | LaunchOutcome::Blocked
            );
            if !std::mem::take(&mut first_pass) {
                notify.wait(plugin_wait(awaiting_ready || launching, claude_mod));
            }
            if !running.load(Ordering::Acquire) {
                break;
            }
            // A stop + resume may have happened during the wait.
            if !instance_owns_process_binding(db, &process_id, &current_name) {
                continue;
            }
            if copilot_extension {
                watch_extension_stall(db, &current_name, &mut stall_since, &mut stall_warned);
            }

            // The user typed first, or the session was resumed.
            if !session_started && db.has_session(&current_name) {
                session_started = true;
                log_info(
                    "native",
                    "delivery.session_exists",
                    &format!("{}: session exists, plugin handles delivery", current_name),
                );
            }
            awaiting_ready = false;
            if !session_started && db.has_pending(&current_name) {
                if typed_wake.is_none() && state.screen.read().is_ok_and(|s| s.ready) {
                    typed_wake = start_plugin_session(db, state, &current_name);
                }
                if let Some(wake) = &mut typed_wake {
                    wake.drive(db, state, &current_name);
                }
                awaiting_ready = typed_wake.is_some()
                    || state
                        .screen
                        .read()
                        .is_ok_and(|s| !s.ready || s.before_cursor.is_none());
            }

            // Detect hcom reset / DB file replacement, and reconnect if needed
            if db.reconnect_if_stale().is_some() {
                liveness.invalidate();
            }

            // Escape fires no Stop hook, so status stays "active" and the mod
            // never wakes. Same recovery as PTY delivery, plus a visible prompt.
            if claude_mod && db.has_pending(&current_name) {
                let quiet_prompt = state.screen.read().is_ok_and(|s| {
                    s.ready && !s.approval && s.last_output.elapsed() > Duration::from_secs(10)
                });
                if quiet_prompt
                    && !in_listen(db, &current_name)
                    && matches!(db.get_status(&current_name), Ok(Some((s, _))) if s == ST_ACTIVE)
                {
                    match db.set_status(&current_name, ST_LISTENING, "pty:recovered") {
                        Ok(()) => log_info(
                            "native",
                            "delivery.recovered",
                            "Status recovered: prompt visible, output stable 10s, active -> listening",
                        ),
                        Err(e) => log_warn("native", "delivery.set_status_fail", &e.to_string()),
                    }
                }
            }
            if claude_mod
                && let Err(error) =
                    crate::hooks::claude_mod::wake_if_due(db, &process_id, &current_name)
            {
                log_warn("native", "claude.mod_wake_failed", &error.to_string());
            }

            // Heartbeat + port re-registration, throttled
            liveness.refresh(
                db,
                &current_name,
                notify.port(),
                &state.inject,
                plugin_wait(awaiting_ready || launching, claude_mod),
                now_epoch_f64(),
            );
        }
    } else {
        // Active delivery mode (existing state machine)

        // State machine
        let mut delivery_state = State::Pending; // Start pending to check immediately
        let mut attempt: u32 = 0;
        let mut inject_attempt: u32 = 0;
        let mut enter_attempt: u32 = 0;
        let mut injected_text = String::new();
        let mut submitting_leftover = false;
        let mut phase_started_at = Instant::now();
        let mut cursor_before: i64 = 0;
        // Gate block tracking for TUI status updates
        let mut block_since: Option<Instant> = None;
        let mut last_block_context: String = String::new();
        let mut liveness = LivenessRefresh::open();
        // Batch last handed to Codex's own queue, and when.
        let mut codex_queued: Option<(String, i64, Instant)> = None;

        // Status tracking for terminal title updates
        let mut current_status = ST_LISTENING.to_string();

        while running.load(Ordering::Acquire) {
            refresh_title_state(TitleRefresh {
                db,
                process_id: &process_id,
                current_name: &mut current_name,
                current_status: &mut current_status,
                shared_name: &shared_name,
                shared_status: &shared_status,
                title_wake: &title_wake,
                tool: &config.tool,
                host_label: &mut host_label,
            });
            // Stopped (or mid session switch): the name may now belong to
            // another launch, so leave its row, endpoints and terminal alone.
            if !instance_owns_process_binding(db, &process_id, &current_name) {
                delivery_state = State::Idle;
                liveness.invalidate();
                notify.wait(RETRY_DELAY);
                db.reconnect_if_stale();
                continue;
            }
            drive_launch_outcome(
                db,
                state,
                &current_name,
                &current_status,
                config,
                &mut launch_outcome,
            );
            if config.tool == "claude" {
                publish_menu_status(db, state, &current_name);
            }

            match delivery_state {
                State::Idle => {
                    // Capture wall clock before wait to detect system sleep
                    let wall_before = crate::shared::time::now_epoch_i64() as u64;

                    // SessionEnd can wake us before SessionStart binds the new name.
                    let unbound = !process_id.is_empty()
                        && matches!(db.get_process_binding(&process_id), Ok(None));
                    let idle_wait = if unbound
                        || matches!(
                            launch_outcome,
                            LaunchOutcome::Pending | LaunchOutcome::Blocked
                        ) {
                        RETRY_DELAY
                    } else {
                        IDLE_WAIT
                    };
                    // Session switches create a new identity before it has
                    // endpoints: the key change forces a write here.
                    liveness.refresh(
                        db,
                        &current_name,
                        notify.port(),
                        &state.inject,
                        idle_wait,
                        now_epoch_f64(),
                    );
                    let notified = notify.wait(idle_wait);

                    if !running.load(Ordering::Acquire) {
                        log_info(
                            "native",
                            "delivery.shutdown",
                            "Running flag cleared, exiting loop",
                        );
                        break;
                    }

                    // Detect sleep/wake: wall clock jumped more than expected for IDLE_WAIT
                    let wall_after = crate::shared::time::now_epoch_i64() as u64;
                    let wall_elapsed = wall_after.saturating_sub(wall_before);
                    if wall_elapsed > 45 {
                        log_info(
                            "native",
                            "delivery.sleep_wake",
                            &format!(
                                "System sleep detected for {}: wall clock jumped {}s during 30s poll",
                                current_name, wall_elapsed
                            ),
                        );
                    }

                    // Detect hcom reset / DB file replacement, and reconnect if needed
                    if db.reconnect_if_stale().is_some() {
                        liveness.invalidate();
                    }

                    // A stop + resume may have happened during the wait.
                    if !instance_owns_process_binding(db, &process_id, &current_name) {
                        continue;
                    }

                    // Heartbeat (also re-asserts tcp_mode=true), wake state and
                    // endpoint re-registration (self-heals after DB reset).
                    liveness.refresh(
                        db,
                        &current_name,
                        notify.port(),
                        &state.inject,
                        INJECT_PHASES_MAX,
                        now_epoch_f64(),
                    );

                    // Check for pending messages
                    let has_pending = db.has_pending(&current_name);
                    if has_pending {
                        log_info(
                            "native",
                            "delivery.wake",
                            &format!(
                                "Woke up (notified={}) with pending messages for {}",
                                notified, current_name
                            ),
                        );
                        delivery_state = State::Pending;
                    } else if notified {
                        // Woke by notification but no pending messages — log for diagnostics
                        log_info(
                            "native",
                            "delivery.wake_no_pending",
                            &format!(
                                "Woke up (notified=true) but no pending messages for {}",
                                current_name
                            ),
                        );
                    }
                }

                State::Pending => {
                    // Check if still pending
                    if !db.has_pending(&current_name) {
                        log_info(
                            "native",
                            "delivery.no_pending",
                            &format!("No pending messages for {}", current_name),
                        );
                        delivery_state = State::Idle;
                        attempt = 0;
                        continue;
                    }

                    // Evaluate gate
                    let is_idle = if config.require_idle {
                        db.is_idle(&current_name)
                    } else {
                        true
                    };

                    let gate = evaluate_gate(config, state, is_idle);

                    // Queued a moment ago: give Codex time to pick it up before
                    // typing a second wake for the same batch.
                    if gate.safe
                        && codex_queued.as_ref().is_some_and(|(name, cursor, at)| {
                            *name == current_name
                                && *cursor == db.get_cursor(&current_name)
                                && at.elapsed() < CODEX_QUEUE_PICKUP
                        })
                    {
                        notify.wait(RETRY_DELAY);
                        continue;
                    }

                    if gate.safe {
                        log_info(
                            "native",
                            "delivery.gate_pass",
                            &format!("Gate passed, injecting to port {}", state.inject.port),
                        );

                        // Snapshot cursor before injection
                        cursor_before = db.get_cursor(&current_name);

                        // Re-check pending immediately before inject
                        if !db.has_pending(&current_name) {
                            delivery_state = State::Idle;
                            attempt = 0;
                            inject_attempt = 0;
                            continue;
                        }

                        // The prompt already holds our `<hcom>`: type nothing and
                        // let the render phase see it as this attempt's text. It
                        // re-checks ownership, approval and typing from a fresh
                        // snapshot before the Enter, then verifies as usual.
                        if gate.submits_leftover() {
                            log_info(
                                "native",
                                "delivery.leftover_wake",
                                "Prompt holds only a leftover wake; submitting it with Enter",
                            );
                            injected_text = WAKE_TRIGGER.to_string();
                            submitting_leftover = true;
                            phase_started_at = Instant::now();
                            enter_attempt = 0;
                            delivery_state = State::WaitTextRender;
                            continue;
                        }

                        // Claude/Codex hooks show the full delivery in the TUI, so
                        // they only need a trigger. Gemini-style paths use a
                        // compact, prompt-safe preview for human visibility.
                        use crate::tool::Tool;
                        use std::str::FromStr;

                        let parsed_tool = Tool::from_str(&config.tool).ok();
                        let cols = state.screen.read().map(|s| s.cols).unwrap_or(80);
                        let input_box_width = (cols as usize).saturating_sub(15).max(10);
                        let text = match parsed_tool {
                            Some(Tool::Claude) | Some(Tool::Codex) | Some(Tool::Cursor)
                            | Some(Tool::Kimi) | Some(Tool::Copilot) | Some(Tool::Qoder)
                            | Some(Tool::Vibe) | Some(Tool::Pi) | Some(Tool::Omp) => {
                                WAKE_TRIGGER.to_string()
                            }
                            _ => build_wake_inject_text(db, &current_name, input_box_width),
                        };

                        if inject_text(&state.inject, &text) {
                            log_info(
                                "native",
                                "delivery.injected",
                                &format!(
                                    "Injected '{}' (len={}, inject_attempt={})",
                                    truncate_chars(&text, 40),
                                    text.len(),
                                    inject_attempt
                                ),
                            );
                            injected_text = text;
                            submitting_leftover = false;
                            phase_started_at = Instant::now();
                            enter_attempt = 0;
                            delivery_state = State::WaitTextRender;
                            continue; // Skip retry delay - now in WaitTextRender phase
                        } else {
                            log_warn("native", "delivery.inject_fail", "TCP inject failed");
                            attempt += 1;
                        }
                    } else {
                        // Gate blocked - refresh liveness so we don't go stale while
                        // waiting (DB status is still "listening" until the message is
                        // delivered and hooks fire). This path can hold for a long time
                        // behind an approval prompt, so it publishes wake state too.
                        liveness.refresh(
                            db,
                            &current_name,
                            notify.port(),
                            &state.inject,
                            INJECT_PHASES_MAX,
                            now_epoch_f64(),
                        );

                        // Log gate failure
                        if attempt == 0 || attempt.is_multiple_of(5) {
                            let screen = state.screen.read().unwrap();
                            log_info(
                                "native",
                                "delivery.gate_blocked",
                                &format!(
                                    "Gate blocked: {} (attempt={}, ready={}, approval={}, user_active={})",
                                    gate.reason,
                                    attempt,
                                    screen.ready,
                                    screen.approval,
                                    state.is_user_active()
                                ),
                            );
                        }

                        // Track when blocking started
                        if block_since.is_none() {
                            block_since = Some(Instant::now());
                        }

                        // Typing is unsafe for as long as the user keeps a side
                        // chat or a draft open; Codex can take the wake by thread.
                        if config.tool == "codex"
                            && matches!(gate.reason, "nav_overlay" | "prompt_has_text")
                            && block_since.is_some_and(|since| since.elapsed() >= CODEX_QUEUE_AFTER)
                        {
                            let cursor = db.get_cursor(&current_name);
                            let tried = codex_queued.as_ref().is_some_and(|(name, at, _)| {
                                *name == current_name && *at == cursor
                            });
                            // Checked after the cursor is read: the batch may have just
                            // been delivered.
                            if !tried
                                && db.has_pending(&current_name)
                                && let Some(thread) = bound_session(db, &current_name)
                            {
                                match codex::queue_wake(&thread) {
                                    Ok(()) => log_info(
                                        "native",
                                        "delivery.codex_queued",
                                        &format!("{current_name}: {}, queued a wake", gate.reason),
                                    ),
                                    Err(e) => log_warn(
                                        "native",
                                        "delivery.codex_queue_failed",
                                        &format!("{current_name}: {e:#}"),
                                    ),
                                }
                                codex_queued = Some((current_name.clone(), cursor, Instant::now()));
                            }
                        }

                        let approval_showing = {
                            let screen = state.screen.read().unwrap();
                            screen.approval
                        };
                        // Codex Stop/Interrupt hooks own idle status; quiet
                        // terminal output can still mean active work.
                        if config.tool != "codex" && !approval_showing && gate.reason == "not_idle"
                        {
                            // Stability-based recovery: if status stuck "active" but output stable 10s,
                            // or stale PTY approval was left behind after the PTY cleared,
                            // flip back to listening.
                            // NOTE: stability tracking has false positives from escape sequences,
                            // but still useful for true idle detection when no data arrives at all.
                            match db.get_status(&current_name) {
                                Ok(Some((status, _))) if status == ST_ACTIVE => {
                                    let screen = state.screen.read().unwrap();
                                    let stable_10s =
                                        screen.last_output.elapsed().as_millis() > 10000;
                                    drop(screen);
                                    if stable_10s && !in_listen(db, &current_name) {
                                        if let Err(e) = db.set_status(
                                            &current_name,
                                            "listening",
                                            "pty:recovered",
                                        ) {
                                            log_warn(
                                                "native",
                                                "delivery.set_status_fail",
                                                &format!("Failed to set recovered status: {}", e),
                                            );
                                        }
                                        log_info(
                                            "native",
                                            "delivery.recovered",
                                            &format!(
                                                "Status recovered: output stable 10s, {} -> listening",
                                                status
                                            ),
                                        );
                                        attempt = 0;
                                        continue;
                                    }
                                }
                                Ok(Some(_)) | Ok(None) => {
                                    // Status not "active" or not found - skip recovery
                                }
                                Err(e) => {
                                    log_error(
                                        "native",
                                        "delivery.recovery_check",
                                        &format!("DB error checking status: {}", e),
                                    );
                                }
                            }
                            // Fall through to TUI status update
                            if let Some(since) = block_since
                                && since.elapsed().as_secs_f64() >= 2.0
                            {
                                let context = "tui:not-idle".to_string();
                                if context != last_block_context {
                                    match db.set_gate_status(
                                        &current_name,
                                        &context,
                                        "waiting for idle status",
                                    ) {
                                        Ok(true) => last_block_context = context,
                                        Ok(false) => {}
                                        Err(e) => log_warn(
                                            "native",
                                            "delivery.gate_status_fail",
                                            &format!("{e}"),
                                        ),
                                    }
                                }
                            }
                        } else if let Some(since) = block_since {
                            // After 2 seconds of blocking, update TUI status context
                            if since.elapsed().as_secs_f64() >= 2.0 {
                                let context = format!("tui:{}", gate.reason.replace('_', "-"));
                                if context != last_block_context {
                                    let detail = gate_block_detail(gate.reason);
                                    match db.set_gate_status(&current_name, &context, detail) {
                                        Ok(true) => last_block_context = context,
                                        Ok(false) => {}
                                        Err(e) => log_warn(
                                            "native",
                                            "delivery.gate_status_fail",
                                            &format!("{e}"),
                                        ),
                                    }
                                }
                            }
                        }

                        attempt += 1;
                    }

                    // Fixed 1s poll — TCP notify handles the fast path
                    if attempt > 0 {
                        let notified = notify.wait(RETRY_DELAY);
                        if notified {
                            attempt = 0;
                        }
                    }
                }

                State::WaitTextRender => {
                    let elapsed = phase_started_at.elapsed();

                    // Inspect the latest screen before applying the deadline. This
                    // avoids rejecting a render that completed at the timeout edge.
                    let screen = state.screen.read().unwrap();
                    let input_text = screen.input_text.clone();
                    let ready = screen.ready;
                    drop(screen);

                    // Debug: log what we see at start and every 500ms
                    if elapsed.as_millis() < 50 || elapsed.as_millis() % 500 < 50 {
                        log_info(
                            "native",
                            "delivery.phase1_poll",
                            &format!(
                                "t={}ms input={:?} want={} ready={}",
                                elapsed.as_millis(),
                                input_text.as_deref().unwrap_or("None"),
                                truncate_chars(&injected_text, 25),
                                ready
                            ),
                        );
                    }

                    match phase1_decision(input_text.as_deref(), &injected_text, elapsed) {
                        Phase1Decision::Rendered => {
                            log_info(
                                "native",
                                "delivery.text_rendered",
                                "Injected text exclusively owns the input box",
                            );

                            std::thread::sleep(PRE_ENTER_SETTLE);

                            // Re-check all submit hazards from one fresh snapshot.
                            // The prompt can change between render detection and Enter.
                            let user_active = state.is_user_active();
                            let screen = state.screen.read().unwrap();
                            let approval = screen.approval;
                            let ownership =
                                submit_ownership(&screen, &injected_text, submitting_leftover);
                            drop(screen);

                            if ownership != PromptOwnership::Exclusive {
                                log_warn(
                                    "native",
                                    "delivery.prompt_ownership_lost",
                                    "Prompt changed before Enter; refusing automatic submission",
                                );
                                delivery_state = State::Pending;
                                inject_attempt += 1;
                                attempt += 1;
                                continue;
                            }

                            delivery_state = State::WaitTextClear;
                            phase_started_at = Instant::now();
                            enter_attempt = 0;

                            if !user_active && !approval {
                                log_info("native", "delivery.send_enter", "Sending Enter key");
                                inject_enter(&state.inject);
                            } else if approval {
                                log_info(
                                    "native",
                                    "delivery.enter_blocked",
                                    "Enter blocked by approval prompt",
                                );
                            } else {
                                log_info(
                                    "native",
                                    "delivery.enter_blocked",
                                    "Enter blocked by user activity",
                                );
                            }
                            continue;
                        }
                        Phase1Decision::MixedPrompt => {
                            log_warn(
                                "native",
                                "delivery.mixed_prompt",
                                concat!(
                                    "Injected text is mixed with unrelated prompt text; ",
                                    "refusing automatic submission"
                                ),
                            );
                            delivery_state = State::Pending;
                            inject_attempt += 1;
                            attempt += 1;
                            continue;
                        }
                        Phase1Decision::TimedOut => {
                            log_warn(
                                "native",
                                "delivery.phase1_timeout",
                                &format!(
                                    "Text render timeout after {:?}, inject_attempt={}",
                                    elapsed, inject_attempt
                                ),
                            );
                            delivery_state = State::Pending;
                            inject_attempt += 1;
                            attempt += 1;
                            continue;
                        }
                        Phase1Decision::Waiting => {}
                    }

                    std::thread::sleep(Duration::from_millis(10));
                }

                State::WaitTextClear => {
                    let elapsed = phase_started_at.elapsed();

                    // Check if text cleared (prompt is empty)
                    let screen = state.screen.read().unwrap();
                    let input_text = screen.input_text.clone();
                    let text_cleared = input_text.as_ref().map(|t| t.is_empty()).unwrap_or(false);
                    drop(screen);

                    if text_cleared {
                        // Text cleared - verify cursor advance
                        log_info(
                            "native",
                            "delivery.text_cleared",
                            "Input box cleared, verifying cursor",
                        );
                        delivery_state = State::VerifyCursor;
                        phase_started_at = Instant::now();
                        continue;
                    }

                    if elapsed > PHASE2_TIMEOUT {
                        if enter_attempt < MAX_ENTER_ATTEMPTS {
                            // Retry Enter with backoff
                            let user_active = state.is_user_active();
                            let screen = state.screen.read().unwrap();
                            let approval = screen.approval;
                            let ownership =
                                submit_ownership(&screen, &injected_text, submitting_leftover);
                            drop(screen);

                            if ownership != PromptOwnership::Exclusive {
                                log_warn(
                                    "native",
                                    "delivery.prompt_ownership_lost",
                                    concat!(
                                        "Prompt changed before Enter retry; ",
                                        "refusing automatic submission"
                                    ),
                                );
                                delivery_state = State::Pending;
                                inject_attempt += 1;
                                attempt += 1;
                                continue;
                            }

                            let can_send = !user_active && !approval;
                            if can_send {
                                log_info(
                                    "native",
                                    "delivery.retry_enter",
                                    &format!(
                                        "Retrying Enter (attempt={}, input_text={:?})",
                                        enter_attempt, input_text
                                    ),
                                );
                                inject_enter(&state.inject);
                                enter_attempt += 1;
                                phase_started_at = Instant::now();
                                let backoff = Duration::from_millis(200 * (1 << enter_attempt));
                                std::thread::sleep(backoff);
                            } else {
                                log_info(
                                    "native",
                                    "delivery.enter_retry_blocked",
                                    &format!("Enter retry blocked (user_active={})", user_active),
                                );
                                // An approval can stay up for long: check again
                                // after another timeout, and keep the heartbeat fresh.
                                phase_started_at = Instant::now();
                                liveness.refresh(
                                    db,
                                    &current_name,
                                    notify.port(),
                                    &state.inject,
                                    INJECT_PHASES_MAX,
                                    now_epoch_f64(),
                                );
                            }
                            continue;
                        }

                        // Max retries - go back to pending
                        log_warn(
                            "native",
                            "delivery.phase2_max_retries",
                            &format!(
                                "Max Enter retries ({}) reached, going back to pending",
                                MAX_ENTER_ATTEMPTS
                            ),
                        );
                        delivery_state = State::Pending;
                        inject_attempt += 1;
                        attempt += 1;
                        continue;
                    }

                    std::thread::sleep(Duration::from_millis(10));
                }

                State::VerifyCursor => {
                    let elapsed = phase_started_at.elapsed();

                    // Check if cursor advanced (hook processed messages)
                    let current_cursor = db.get_cursor(&current_name);
                    if current_cursor > cursor_before {
                        // Success! Clear gate block status
                        if !last_block_context.is_empty() {
                            if let Err(e) = db.clear_gate_status(&current_name, &last_block_context)
                            {
                                log_warn("native", "delivery.gate_clear_fail", &format!("{}", e));
                            }
                            last_block_context.clear();
                        }
                        block_since = None;

                        log_info(
                            "native",
                            "delivery.success",
                            &format!(
                                "Cursor advanced {} -> {}, delivery successful",
                                cursor_before, current_cursor
                            ),
                        );
                        if db.has_pending(&current_name) {
                            log_info(
                                "native",
                                "delivery.more_pending",
                                "More messages pending, continuing",
                            );
                            delivery_state = State::Pending;
                        } else {
                            log_info(
                                "native",
                                "delivery.complete",
                                "All messages delivered, going idle",
                            );
                            delivery_state = State::Idle;
                        }
                        attempt = 0;
                        inject_attempt = 0;
                        continue;
                    }

                    if elapsed > VERIFY_TIMEOUT {
                        inject_attempt += 1;
                        let has_pending = db.has_pending(&current_name);
                        let parsed_tool = Tool::from_str(&config.tool).ok();
                        let decision =
                            verify_timeout_decision(parsed_tool, has_pending, inject_attempt);
                        log_warn(
                            "native",
                            "delivery.verify_timeout",
                            &format!(
                                "Cursor verify timeout (before={}, current={}, inject_attempt={}, decision={:?})",
                                cursor_before, current_cursor, inject_attempt, decision
                            ),
                        );

                        match decision {
                            VerifyTimeoutDecision::DeliveredWithoutCursor => {
                                // Cursor advance is the primary proof, but "no
                                // pending rows" is also sufficient — avoids
                                // wedging when hook delivery succeeded but
                                // cursor bookkeeping did not advance.
                                if !last_block_context.is_empty() {
                                    if let Err(e) =
                                        db.clear_gate_status(&current_name, &last_block_context)
                                    {
                                        log_warn(
                                            "native",
                                            "delivery.gate_clear_fail",
                                            &format!("{}", e),
                                        );
                                    }
                                    last_block_context.clear();
                                }
                                block_since = None;
                                log_info(
                                    "native",
                                    "delivery.success_no_cursor",
                                    "Messages gone despite cursor not advancing - delivery successful",
                                );
                                delivery_state = State::Idle;
                                attempt = 0;
                                inject_attempt = 0;
                                continue;
                            }
                            VerifyTimeoutDecision::Retry => {
                                log_info(
                                    "native",
                                    "delivery.retry",
                                    &format!(
                                        "Retrying delivery (inject_attempt={})",
                                        inject_attempt
                                    ),
                                );
                                delivery_state = State::Pending;
                                attempt += 1;
                                continue;
                            }
                            VerifyTimeoutDecision::FastFail => {
                                let context = "tui:wake-unacknowledged".to_string();
                                let detail = "delivery paused; kill and resume this agent to retry";
                                if let Err(e) = db.set_gate_status(&current_name, &context, detail)
                                {
                                    log_warn(
                                        "native",
                                        "delivery.gate_status_fail",
                                        &format!("{}", e),
                                    );
                                }
                                last_block_context = context;
                                block_since = Some(Instant::now());
                                log_warn(
                                    "native",
                                    "delivery.wake_unacknowledged",
                                    &format!(
                                        "Claude wake was not acknowledged for {}; leaving messages pending and stopping automatic retries",
                                        current_name
                                    ),
                                );
                                delivery_state = State::WakeUnacknowledged;
                                attempt = 0;
                                continue;
                            }
                            VerifyTimeoutDecision::Reset => {
                                log_warn(
                                    "native",
                                    "delivery.failed",
                                    &format!(
                                        "Delivery failed after {} attempts, resetting",
                                        inject_attempt
                                    ),
                                );
                                delivery_state = State::Pending;
                                attempt = 0;
                            }
                        }
                    }

                    std::thread::sleep(Duration::from_millis(10));
                }

                State::WakeUnacknowledged => {
                    // Keep the delivery loop and its endpoints alive, but do not
                    // submit another prompt. A valid hook from the bound Claude
                    // session consumes the pending rows and/or advances the
                    // cursor, which safely rearms delivery for anything newer.
                    notify.wait(IDLE_WAIT);
                    if !running.load(Ordering::Acquire) {
                        break;
                    }

                    if db.reconnect_if_stale().is_some() {
                        liveness.invalidate();
                    }
                    liveness.refresh(
                        db,
                        &current_name,
                        notify.port(),
                        &state.inject,
                        IDLE_WAIT,
                        now_epoch_f64(),
                    );

                    let current_cursor = db.get_cursor(&current_name);
                    let has_pending = db.has_pending(&current_name);
                    if current_cursor > cursor_before || !has_pending {
                        if let Err(e) = db.clear_gate_status(&current_name, &last_block_context) {
                            log_warn("native", "delivery.gate_clear_fail", &format!("{}", e));
                        }
                        last_block_context.clear();
                        block_since = None;
                        attempt = 0;
                        inject_attempt = 0;
                        delivery_state = if has_pending {
                            State::Pending
                        } else {
                            State::Idle
                        };
                        log_info(
                            "native",
                            "delivery.wake_rearmed",
                            &format!(
                                "Claude delivery rearmed for {} (cursor {} -> {}, pending={})",
                                current_name, cursor_before, current_cursor, has_pending
                            ),
                        );
                    }
                }
            }
        }
    } // end active delivery mode else block

    // Cleanup on exit — tear down PTY and stop instance
    log_info(
        "native",
        "delivery.cleanup",
        &format!("Cleaning up instance {}", current_name),
    );

    emit_launch_failed_if_needed(
        db,
        state,
        &current_name,
        &mut launch_outcome,
        "ready_never_observed",
    );

    let owns_instance = instance_owns_process_binding(db, &process_id, &current_name);

    if matches!(
        Tool::from_str(&config.tool),
        Ok(Tool::Antigravity | Tool::Omp)
    ) {
        antigravity::cleanup_antigravity_pty_exit(db, &current_name, &process_id, owns_instance);
    } else {
        cleanup_pty_exit_default(db, &current_name, &process_id, owns_instance);
    }
}

/// True when this delivery thread's process_id still owns `current_name`.
pub(crate) fn instance_owns_process_binding(
    db: &HcomDb,
    process_id: &str,
    current_name: &str,
) -> bool {
    if process_id.is_empty() {
        return true;
    }
    match db.get_process_binding(process_id) {
        Ok(Some(bound_name)) => bound_name == current_name,
        Ok(None) => false,
        Err(_) => false,
    }
}

/// Hard PTY exit cleanup: inactive status, life event, delete instance row.
///
/// Publishes through the same atomic delete gate as `stop_instance`, so a
/// concurrent `hcom kill` and this cleanup produce exactly one stopped event.
pub(crate) fn cleanup_deleted_instance(db: &mut HcomDb, current_name: &str) {
    let child_exit = CHILD_EXIT.lock().ok().and_then(|exit| exit.clone());
    finalize_pty_stop(db, current_name, child_exit);
}

fn finalize_pty_stop(
    db: &mut HcomDb,
    current_name: &str,
    child_exit: Option<(i32, Option<String>)>,
) {
    let skip = |why: &str| {
        log_info(
            "native",
            "delivery.cleanup_skipped",
            &format!("Skipping PTY stop event for {current_name} because {why}"),
        );
    };
    let inst = match db.get_instance_full(current_name) {
        Ok(Some(inst)) => inst,
        Ok(None) => return skip("the instance row is already gone"),
        Err(e) => {
            log_error(
                "native",
                "delivery.cleanup",
                &format!("DB error loading instance {current_name}: {e}"),
            );
            return;
        }
    };
    let snapshot = db.get_instance_snapshot(current_name).ok().flatten();

    // `hcom kill` records exit:killed + its initiator before signalling.
    let kill_recorded = inst.status_context == "exit:killed";
    let was_killed = kill_recorded || EXIT_WAS_KILLED.load(std::sync::atomic::Ordering::Acquire);
    let (exit_context, exit_reason) = if was_killed {
        ("exit:killed", "killed")
    } else {
        ("exit:closed", "closed")
    };
    let by = if kill_recorded && !inst.status_detail.is_empty() {
        inst.status_detail.clone()
    } else {
        "pty".to_string()
    };
    if !kill_recorded && let Err(e) = db.set_status(current_name, "inactive", exit_context) {
        log_warn(
            "native",
            "delivery.set_status_fail",
            &format!("Failed to set inactive status: {}", e),
        );
    }

    // Subscriptions are removed by finalize_instance_stop, which first saves
    // them into the snapshot for `hcom r`.
    let mut event_data = serde_json::json!({
        "action": "stopped",
        "by": by,
        "reason": exit_reason,
    });
    if !was_killed && let Some((exit_code, tail)) = child_exit {
        event_data["exit_code"] = exit_code.into();
        if let Some(tail) = tail {
            event_data["output"] = tail.into();
        }
    }
    if let Some(snapshot) = snapshot {
        event_data["snapshot"] = snapshot;
    }
    // Hermes's plugin outlives this process: it must learn now, not on its next
    // poll, that the agent is gone. The stop deletes the ports.
    let wake_ports = crate::notify::snapshot_wake_ports(db, current_name);
    match db.finalize_instance_stop(
        current_name,
        inst.created_at,
        inst.session_id.as_deref(),
        inst.agent_id.as_deref(),
        &event_data,
    ) {
        Ok(true) => crate::notify::wake_ports(&wake_ports, crate::notify::WAKE_TARGETED_MS),
        Ok(false) => skip("another stop finalized it first"),
        Err(e) => log_warn(
            "native",
            "delivery.life_event_fail",
            &format!("Failed to finalize stop for {current_name}: {e}"),
        ),
    }
}

/// Log why PTY exit cleanup was skipped when this thread no longer owns the instance.
pub(crate) fn log_pty_cleanup_skipped(db: &HcomDb, current_name: &str) {
    let reason = if db
        .get_status(current_name)
        .ok()
        .flatten()
        .is_some_and(|(status, _)| status == ST_INACTIVE)
    {
        "instance inactive (soft-finalize); process binding cleared or reassigned"
    } else {
        "name reassigned to new process"
    };
    log_info(
        "native",
        "delivery.cleanup_skipped",
        &format!("Skipping instance cleanup for {current_name} — {reason}"),
    );
}

fn cleanup_pty_exit_default(
    db: &mut HcomDb,
    current_name: &str,
    process_id: &str,
    owns_instance: bool,
) {
    if owns_instance {
        cleanup_deleted_instance(db, current_name);
    } else {
        log_pty_cleanup_skipped(db, current_name);
    }

    if !process_id.is_empty()
        && let Err(e) = db.delete_process_binding(process_id)
    {
        log_warn("native", "delivery.cleanup_binding_fail", &format!("{}", e));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Helper: create DeliveryState with given screen state
    fn make_state(screen: ScreenState, cooldown_ms: u64) -> DeliveryState {
        DeliveryState {
            grok_acp: None,
            screen: Arc::new(std::sync::RwLock::new(screen)),
            launch_phase_active: Arc::new(AtomicBool::new(true)),
            inject: InjectAddr::default(),
            user_activity_cooldown_ms: cooldown_ms,
        }
    }

    /// Helper: screen state where everything is safe for injection
    fn safe_screen() -> ScreenState {
        ScreenState {
            ready: true,
            approval: false,
            prompt_empty: true,
            input_text: None,
            visible_tail: None,
            last_user_input: Instant::now() - Duration::from_secs(10),
            last_output: Instant::now() - Duration::from_secs(10),
            cols: 80,
            before_cursor: None,
            last_prompt_submit: None,
            approval_scrape_latched: false,
            approval_scrape_negative_since: None,
            nav_overlay: false,
            menu_since: None,
            leftover_wake: false,
            startup_loading: false,
        }
    }

    // ── liveness throttle ─────────────────────────────────────────

    use crate::db::ConnSettings;
    use std::sync::atomic::AtomicUsize;

    const PROD: ConnSettings = ConnSettings {
        busy_timeout_ms: 5000,
        relaxed_sync: false,
        no_sync: false,
    };
    const T0: f64 = 1_700_000_000.0;
    const NP: u16 = 4001;
    const IP: u16 = 4002;
    const GAP: Duration = Duration::from_secs(1);

    struct LiveFx {
        _dir: tempfile::TempDir,
        path: std::path::PathBuf,
        delivery: HcomDb,
    }

    fn live_fx() -> LiveFx {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("live.db");
        let delivery = HcomDb::open_raw_with(&path, PROD).unwrap();
        delivery.init_db().unwrap();
        for name in ["halo", "halo2"] {
            delivery
                .conn()
                .execute(
                    "INSERT INTO instances
                     (name, tool, status, status_context, status_time, created_at)
                     VALUES (?1, 'claude', 'listening', 'start', 0, 0)",
                    [name],
                )
                .unwrap();
        }
        LiveFx {
            _dir: dir,
            path,
            delivery,
        }
    }

    fn relaxed_side(path: &std::path::Path, busy_ms: u32) -> HcomDb {
        let mut side = HcomDb::open_raw_with(
            path,
            ConnSettings {
                busy_timeout_ms: busy_ms,
                ..PROD
            },
        )
        .unwrap();
        side.relax_commit_sync();
        side
    }

    fn addr(port: u16) -> InjectAddr {
        InjectAddr { port, token: None }
    }

    fn commits(n: &Arc<AtomicUsize>) -> usize {
        n.load(Ordering::SeqCst)
    }

    #[test]
    fn liveness_due_rule() {
        let mut lr = LivenessRefresh::default();
        let key = ("halo", NP, IP);
        assert!(lr.due(key, T0, GAP), "first call is always due");
        lr.last_ok = Some(T0);
        lr.key = Some(("halo".into(), NP, IP));
        let due = |since: f64, gap: Duration| lr.due(key, T0 + since, gap);
        let ms = Duration::from_millis;
        let s = Duration::from_secs;
        assert!(due(9.0, s(1)));
        assert!(due(9.75, ms(250)));
        assert!(due(1.0, s(30)));
        assert!(due(0.6, s(26)));
        assert!(!due(8.5, s(1)), "negative control");
        assert!(!due(9.5, ms(250)), "negative control");
        assert!(!due(0.4, s(30)), "negative control");
        assert!(lr.due(("other", NP, IP), T0 + 1.0, GAP), "key change");
        assert!(lr.due(key, T0 - 1.0, GAP), "wall clock behind");
        assert_eq!(
            INJECT_PHASES_MAX,
            PHASE1_TIMEOUT + PHASE2_TIMEOUT * MAX_ENTER_ATTEMPTS + VERIFY_TIMEOUT
        );
    }

    #[test]
    fn liveness_commits_once_per_window() {
        let _guard = crate::instance_lifecycle::tests::wake_test_guard();
        let fx = live_fx();
        let mut side = relaxed_side(&fx.path, 5000);
        let n = side.count_commits();
        let mut lr = LivenessRefresh::with_side(Some(side));
        for k in 0..60 {
            let t = T0 + k as f64;
            lr.refresh(&fx.delivery, "halo", NP, &addr(IP), GAP, t);
            lr.refresh(&fx.delivery, "halo", NP, &addr(IP), GAP, t + 0.5);
        }
        // Old code: 4 autocommits per pass x 60 passes = 240.
        assert_eq!(commits(&n), 7, "k = 0, 9, 18, 27, 36, 45, 54");
    }

    #[test]
    fn liveness_forced_refresh() {
        let _guard = crate::instance_lifecycle::tests::wake_test_guard();
        // Each case primes a commit at T0, then calls once at T0+1.
        let run = |case: &str| -> usize {
            let fx = live_fx();
            let mut side = relaxed_side(&fx.path, 5000);
            let n = side.count_commits();
            let mut lr = LivenessRefresh::with_side(Some(side));
            lr.refresh(&fx.delivery, "halo", NP, &addr(IP), GAP, T0);
            assert_eq!(commits(&n), 1);
            let (mut name, mut ip) = ("halo", IP);
            match case {
                "name" => name = "halo2",
                "inject" => ip = IP + 1,
                "row" => {
                    fx.delivery.delete_notify_endpoint("halo", "pty").unwrap();
                }
                "invalidate" => lr.invalidate(),
                _ => {}
            }
            lr.refresh(&fx.delivery, name, NP, &addr(ip), GAP, T0 + 1.0);
            commits(&n) - 1
        };
        for case in ["name", "inject", "row", "invalidate"] {
            assert_eq!(run(case), 1, "{case} forces a write");
        }
        assert_eq!(run("unchanged"), 0, "negative control");
    }

    #[test]
    fn liveness_failure_retries() {
        let _guard = crate::instance_lifecycle::tests::wake_test_guard();
        let fx = live_fx();
        let mut side = relaxed_side(&fx.path, 50);
        let n = side.count_commits();
        let mut lr = LivenessRefresh::with_side(Some(side));

        let blocker = HcomDb::open_raw_with(&fx.path, PROD).unwrap();
        blocker.conn().execute_batch("BEGIN IMMEDIATE").unwrap();
        lr.refresh(&fx.delivery, "halo", NP, &addr(IP), GAP, T0);
        assert_eq!(commits(&n), 0);
        assert!(lr.last_ok.is_none(), "a busy failure takes no stamp");
        blocker.conn().execute_batch("ROLLBACK").unwrap();

        lr.refresh(&fx.delivery, "halo", NP, &addr(IP), GAP, T0 + 1.0);
        assert_eq!(commits(&n), 1);
        assert_eq!(lr.last_ok, Some(T0 + 1.0));

        // Missing instance row: the commit lands but nothing is stamped.
        let mut lr = LivenessRefresh::with_side(Some(relaxed_side(&fx.path, 50)));
        lr.refresh(&fx.delivery, "ghost", NP, &addr(IP), GAP, T0 + 2.0);
        assert!(lr.last_ok.is_none());
    }

    #[test]
    fn liveness_side_connection_is_relaxed() {
        let _guard = crate::instance_lifecycle::tests::wake_test_guard();
        let mut fx = live_fx();
        let mut side = relaxed_side(&fx.path, 5000);
        let side_n = side.count_commits();
        let delivery_n = fx.delivery.count_commits();
        let sync = |db: &HcomDb| -> i64 {
            db.conn()
                .query_row("PRAGMA synchronous", [], |r| r.get(0))
                .unwrap()
        };
        assert_eq!((sync(&side), sync(&fx.delivery)), (1, 2));
        let mut lr = LivenessRefresh::with_side(Some(side));
        lr.refresh(&fx.delivery, "halo", NP, &addr(IP), GAP, T0);
        assert_eq!((commits(&side_n), commits(&delivery_n)), (1, 0));

        // Without a side connection the write falls back to the FULL delivery
        // connection: liveness is never skipped.
        let mut lr = LivenessRefresh::with_side(None);
        lr.refresh(&fx.delivery, "halo", NP, &addr(IP), GAP, T0);
        assert_eq!(commits(&delivery_n), 1);
    }

    #[test]
    fn status_refresh_repairs_codex_approval_cache_divergence() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test.db");
        let db = HcomDb::open_raw(&db_path).unwrap();
        db.init_db().unwrap();
        db.conn()
            .execute(
                "INSERT INTO instances
                 (name, tool, status, status_context, status_time, created_at)
                 VALUES ('halo', 'codex', 'active', 'tool:Bash', 0, 0)",
                [],
            )
            .unwrap();

        let shared_status = Arc::new(std::sync::RwLock::new(ST_BLOCKED.to_string()));
        let wake_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let wake_count_for_callback = wake_count.clone();
        let title_wake: TitleWake = Arc::new(move || {
            wake_count_for_callback.fetch_add(1, Ordering::Relaxed);
        });
        // Codex approval detection updates the PTY-owned shared status directly.
        // The delivery loop's private cache can therefore still say active when
        // the approval clears and the database returns to active.
        let mut current_status = ST_ACTIVE.to_string();

        refresh_status_and_wake(
            &db,
            "halo",
            &mut current_status,
            &Some(shared_status.clone()),
            &Some(title_wake.clone()),
        );

        assert_eq!(current_status, ST_ACTIVE);
        assert_eq!(*shared_status.read().unwrap(), ST_ACTIVE);
        assert_eq!(wake_count.load(Ordering::Relaxed), 1);

        // A context/detail-only status event does not change the title icon and
        // must not create redundant proxy wakeups.
        refresh_status_and_wake(
            &db,
            "halo",
            &mut current_status,
            &Some(shared_status),
            &Some(title_wake),
        );
        assert_eq!(wake_count.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn pty_cleanup_does_not_log_stop_after_instance_already_deleted() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test.db");
        let mut db = HcomDb::open_raw(&db_path).unwrap();
        db.init_db().unwrap();
        db.conn()
            .execute(
                "INSERT INTO instances (name, tool, status, status_context, status_time, created_at)
                 VALUES ('buli', 'pi', 'active', 'running', 0, 0)",
                [],
            )
            .unwrap();

        let snapshot = db.get_instance_snapshot("buli").unwrap();
        db.log_life_event("buli", "stopped", "samu", "killed", snapshot)
            .unwrap();
        db.delete_instance("buli").unwrap();

        cleanup_deleted_instance(&mut db, "buli");

        let events: Vec<(String, String)> = db
            .conn()
            .prepare(
                "SELECT json_extract(data, '$.by'), json_extract(data, '$.reason')
                 FROM events
                 WHERE type = 'life'
                   AND instance = 'buli'
                   AND json_extract(data, '$.action') = 'stopped'
                 ORDER BY id",
            )
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .map(|row| row.unwrap())
            .collect();

        assert_eq!(events, vec![("samu".to_string(), "killed".to_string())]);
    }

    #[test]
    fn pty_stop_records_child_exit_code_and_output_unless_killed() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = HcomDb::open_raw(&dir.path().join("test.db")).unwrap();
        db.init_db().unwrap();
        for name in ["crsh", "kild"] {
            db.conn()
                .execute(
                    "INSERT INTO instances (name, tool, status, status_context, status_time, created_at)
                     VALUES (?1, 'pi', 'active', 'running', 0, 0)",
                    [name],
                )
                .unwrap();
        }
        db.mark_killed("kild", "samu").unwrap();
        let exit = Some((1, Some("TypeError: boom".to_string())));
        finalize_pty_stop(&mut db, "crsh", exit.clone());
        finalize_pty_stop(&mut db, "kild", exit);

        let stop = |name: &str| -> (String, Option<i64>, Option<String>) {
            db.conn()
                .query_row(
                    "SELECT json_extract(data, '$.reason'), json_extract(data, '$.exit_code'),
                            json_extract(data, '$.output')
                     FROM events WHERE type = 'life' AND instance = ?1
                       AND json_extract(data, '$.action') = 'stopped'",
                    [name],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .unwrap()
        };
        assert_eq!(
            stop("crsh"),
            ("closed".into(), Some(1), Some("TypeError: boom".into()))
        );
        assert_eq!(stop("kild"), ("killed".into(), None, None));
    }

    #[test]
    fn pty_exit_wakes_a_plugin_that_outlives_the_process() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = crate::db::HcomDb::open_at(&dir.path().join("test.db")).unwrap();
        db.conn()
            .execute(
                "INSERT INTO instances (name, tool, status, created_at)
                 VALUES ('herm', 'hermes', 'active', 1.0)",
                [],
            )
            .unwrap();
        let plugin = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        plugin.set_nonblocking(true).unwrap();
        let port = plugin.local_addr().unwrap().port();
        db.upsert_notify_endpoint("herm", "plugin", port).unwrap();

        finalize_pty_stop(&mut db, "herm", None);

        assert!(db.get_instance_full("herm").unwrap().is_none());
        assert!(plugin.accept().is_ok(), "woken after the row was deleted");
    }

    #[test]
    fn pty_cleanup_keeps_kill_reason_and_initiator_with_single_stop_event() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test.db");
        let mut db = HcomDb::open_raw(&db_path).unwrap();
        db.init_db().unwrap();
        db.conn()
            .execute(
                "INSERT INTO instances (name, tool, status, status_context, status_time, created_at)
                 VALUES ('kiro', 'codex', 'active', 'running', 0, 0)",
                [],
            )
            .unwrap();
        // `hcom kill` records the reason before signalling; the PTY cleanup
        // can then win the race without having seen the signal itself.
        db.mark_killed("kiro", "samu").unwrap();

        cleanup_deleted_instance(&mut db, "kiro");
        // The kill path's own finalize loses the gate and logs nothing.
        crate::hooks::common::stop_instance(&db, "kiro", "samu", "killed");

        let stops: Vec<(String, String)> = db
            .conn()
            .prepare(
                "SELECT json_extract(data, '$.by'), json_extract(data, '$.reason') FROM events
                 WHERE type = 'life' AND instance = 'kiro'
                   AND json_extract(data, '$.action') = 'stopped'",
            )
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .map(|row| row.unwrap())
            .collect();
        assert_eq!(stops, vec![("samu".to_string(), "killed".to_string())]);
        assert!(db.get_instance_full("kiro").unwrap().is_none());
    }

    #[test]
    fn soft_stopped_instance_survives_pty_exit_cleanup() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test.db");
        let mut db = HcomDb::open_raw(&db_path).unwrap();
        db.init_db().unwrap();
        db.conn()
            .execute(
                "INSERT INTO instances (name, tool, status, status_context, status_time, created_at, session_id)
                 VALUES ('luna', 'omp', 'inactive', 'exit:turn_end', 0, 0, 'sid-soft')",
                [],
            )
            .unwrap();
        db.set_process_binding("pid-soft", "sid-soft", "luna")
            .unwrap();

        antigravity::cleanup_antigravity_pty_exit(&mut db, "luna", "pid-soft", true);

        assert!(db.get_instance_full("luna").unwrap().is_some());
        assert_eq!(
            db.get_status("luna").unwrap().map(|(s, _)| s),
            Some(ST_INACTIVE.to_string())
        );
    }

    // ---- phase-1 ownership tests ----

    #[test]
    fn phase1_timeout_is_ten_seconds() {
        assert_eq!(PHASE1_TIMEOUT, Duration::from_secs(10));
    }

    #[test]
    fn phase1_complete_render_wins_at_deadline() {
        assert_eq!(
            phase1_decision(
                Some("<hcom>"),
                "<hcom>",
                PHASE1_TIMEOUT + Duration::from_millis(1),
            ),
            Phase1Decision::Rendered,
        );
    }

    #[test]
    fn phase1_rejects_user_text_after_injected_text() {
        assert_eq!(
            phase1_decision(Some("<hcom> user draft"), "<hcom>", Duration::ZERO),
            Phase1Decision::MixedPrompt,
        );
    }

    #[test]
    fn phase1_rejects_user_text_before_injected_text() {
        assert_eq!(
            phase1_decision(Some("user draft <hcom>"), "<hcom>", Duration::ZERO),
            Phase1Decision::MixedPrompt,
        );
    }

    #[test]
    fn phase1_rejects_mixed_prompt_after_activity_cooldown() {
        assert_eq!(
            phase1_decision(
                Some("<hcom> user draft"),
                "<hcom>",
                Duration::from_millis(501),
            ),
            Phase1Decision::MixedPrompt,
        );
    }

    #[test]
    fn claude_fast_fails_after_first_unacknowledged_wake() {
        assert_eq!(
            verify_timeout_decision(Some(Tool::Claude), true, 1),
            VerifyTimeoutDecision::FastFail
        );
    }

    #[test]
    fn claude_accepts_consumed_queue_without_cursor_advance() {
        assert_eq!(
            verify_timeout_decision(Some(Tool::Claude), false, 1),
            VerifyTimeoutDecision::DeliveredWithoutCursor
        );
    }

    #[test]
    fn non_claude_keeps_existing_verify_retry_contract() {
        assert_eq!(
            verify_timeout_decision(Some(Tool::Codex), true, 1),
            VerifyTimeoutDecision::Retry
        );
        assert_eq!(
            verify_timeout_decision(Some(Tool::Codex), true, 3),
            VerifyTimeoutDecision::Reset
        );
    }

    #[test]
    fn phase1_unrelated_text_times_out_normally() {
        assert_eq!(
            phase1_decision(
                Some("user draft"),
                "<hcom>",
                PHASE1_TIMEOUT + Duration::from_millis(1),
            ),
            Phase1Decision::TimedOut,
        );
    }

    #[test]
    fn submit_authority_requires_exact_prompt_ownership() {
        assert_eq!(
            prompt_ownership(Some("<hcom>"), "<hcom>"),
            PromptOwnership::Exclusive,
        );
        assert_eq!(
            prompt_ownership(Some("<hcom> user draft"), "<hcom>"),
            PromptOwnership::Mixed,
        );
        assert_eq!(
            prompt_ownership(Some("user draft"), "<hcom>"),
            PromptOwnership::Other,
        );
    }

    // ---- evaluate_gate tests ----

    #[test]
    fn gate_all_conditions_pass() {
        let config = ToolConfig::claude();
        let state = make_state(safe_screen(), 500);
        let result = evaluate_gate(&config, &state, true);
        assert!(result.safe);
        assert_eq!(result.reason, "ok");
    }

    #[test]
    fn gate_blocks_when_not_idle() {
        let config = ToolConfig::claude();
        let state = make_state(safe_screen(), 500);
        let result = evaluate_gate(&config, &state, false);
        assert!(!result.safe);
        assert_eq!(result.reason, "not_idle");
    }

    #[test]
    fn gate_blocks_on_approval() {
        let config = ToolConfig::claude();
        let mut screen = safe_screen();
        screen.approval = true;
        let state = make_state(screen, 500);
        let result = evaluate_gate(&config, &state, true);
        assert!(!result.safe);
        assert_eq!(result.reason, "approval");
    }

    #[test]
    fn antigravity_config_allows_ready_footer_with_placeholder_text() {
        let config = ToolConfig::antigravity();
        assert!(config.require_ready_prompt);
        assert!(config.require_prompt_empty);
        assert!(!config.block_on_user_activity);
    }

    #[test]
    fn gate_antigravity_blocks_prompt_text() {
        let config = ToolConfig::antigravity();
        let mut screen = safe_screen();
        screen.prompt_empty = false;
        screen.input_text = Some("uncommitted".to_string());
        let state = make_state(screen, 500);
        let result = evaluate_gate(&config, &state, true);
        assert!(!result.safe);
        assert_eq!(result.reason, "prompt_has_text");
    }

    #[test]
    fn gate_blocks_on_user_activity() {
        let config = ToolConfig::claude();
        let mut screen = safe_screen();
        screen.last_user_input = Instant::now(); // just typed
        let state = make_state(screen, 500);
        let result = evaluate_gate(&config, &state, true);
        assert!(!result.safe);
        assert_eq!(result.reason, "user_active");
    }

    #[test]
    fn gate_blocks_while_nav_overlay_open() {
        // A Claude nav overlay (subagent view or session switcher) is focused:
        // the box-emptiness checks would otherwise scrape the overlay's (empty)
        // input box and pass, landing the wake trigger in the wrong box.
        let config = ToolConfig::claude();
        let mut screen = safe_screen(); // ready + prompt_empty: would pass otherwise
        screen.nav_overlay = true;
        let state = make_state(screen, 500);
        let result = evaluate_gate(&config, &state, true);
        assert!(!result.safe);
        assert_eq!(result.reason, "nav_overlay");
    }

    #[test]
    fn gate_blocks_during_submit_settle_window() {
        let config = ToolConfig::codex();
        let mut screen = safe_screen();
        screen.last_prompt_submit = Some(Instant::now());
        let state = make_state(screen, 500);
        let result = evaluate_gate(&config, &state, true);
        assert!(
            !result.safe,
            "gate must block during submit-settle window to prevent racing hook delivery"
        );
        assert_eq!(result.reason, "submit_settle");
    }

    #[test]
    fn gate_passes_after_submit_settle_expires() {
        let config = ToolConfig::codex();
        let mut screen = safe_screen();
        screen.last_prompt_submit =
            Some(Instant::now() - Duration::from_millis(SUBMIT_SETTLE_COOLDOWN_MS + 100));
        let state = make_state(screen, 500);
        let result = evaluate_gate(&config, &state, true);
        assert!(result.safe);
        assert_eq!(result.reason, "ok");
    }

    #[test]
    fn gate_skips_submit_settle_when_idle_not_required() {
        // OpenCode bootstrap path runs with require_idle=false. The hook-vs-PTY
        // race that submit_settle guards against can't happen there, so the
        // cooldown shouldn't apply.
        let config = ToolConfig::opencode();
        let mut screen = safe_screen();
        screen.last_prompt_submit = Some(Instant::now());
        let state = make_state(screen, 500);
        let result = evaluate_gate(&config, &state, true);
        assert!(result.safe);
    }

    #[test]
    fn gate_blocks_when_not_ready_for_gemini() {
        let config = ToolConfig::gemini();
        let mut screen = safe_screen();
        screen.ready = false;
        let state = make_state(screen, 500);
        let result = evaluate_gate(&config, &state, true);
        assert!(!result.safe);
        assert_eq!(result.reason, "not_ready");
    }

    #[test]
    fn gate_claude_skips_ready_check() {
        // Claude has require_ready_prompt=false
        let config = ToolConfig::claude();
        let mut screen = safe_screen();
        screen.ready = false;
        let state = make_state(screen, 500);
        let result = evaluate_gate(&config, &state, true);
        assert!(result.safe);
    }

    #[test]
    fn gate_blocks_on_prompt_text_for_claude() {
        let config = ToolConfig::claude();
        let mut screen = safe_screen();
        screen.prompt_empty = false;
        let state = make_state(screen, 500);
        let result = evaluate_gate(&config, &state, true);
        assert!(!result.safe);
        assert_eq!(result.reason, "prompt_has_text");
    }

    /// Claude's prompt as the PTY scrape reports it: `text` typed in the box,
    /// with `leftover_wake` as `ScreenTracker::is_claude_leftover_wake` sets it.
    fn claude_prompt(text: &str, leftover_wake: bool) -> ScreenState {
        ScreenState {
            prompt_empty: text.is_empty(),
            input_text: Some(text.to_string()),
            leftover_wake,
            ..safe_screen()
        }
    }

    #[test]
    fn gate_submits_a_leftover_wake_but_never_a_draft() {
        let config = ToolConfig::claude();

        // Only our own wake in the box: open, and press Enter on it.
        let state = make_state(claude_prompt("<hcom>", true), 500);
        let result = evaluate_gate(&config, &state, true);
        assert!(result.safe, "leftover wake held: {}", result.reason);
        assert!(result.submits_leftover());
        assert_eq!(result.reason, "leftover_wake");

        // A draft that merely starts with the wake stays protected.
        let state = make_state(claude_prompt("<hcom> hi", false), 500);
        let result = evaluate_gate(&config, &state, true);
        assert!(!result.safe);
        assert!(!result.submits_leftover());
        assert_eq!(result.reason, "prompt_has_text");

        // An empty box takes the normal typed wake.
        let state = make_state(claude_prompt("", false), 500);
        let result = evaluate_gate(&config, &state, true);
        assert!(result.safe);
        assert!(!result.submits_leftover());
        assert_eq!(result.reason, "ok");
    }

    #[test]
    fn gate_leftover_wake_still_waits_for_idle_and_the_user() {
        // The leftover only stands in for an empty prompt; every earlier gate
        // (idle, approval, typing, overlays, submit settle) still applies.
        let config = ToolConfig::claude();
        let gate = |screen: ScreenState, idle: bool| {
            let result = evaluate_gate(&config, &make_state(screen, 500), idle);
            assert!(!result.safe, "{}: gate opened", result.reason);
            assert!(!result.submits_leftover(), "{}", result.reason);
            result.reason
        };
        assert_eq!(gate(claude_prompt("<hcom>", true), false), "not_idle");

        type Tweak = fn(&mut ScreenState);
        let tweaks: [(&str, Tweak); 4] = [
            ("approval", |s| s.approval = true),
            ("user_active", |s| s.last_user_input = Instant::now()),
            ("nav_overlay", |s| s.nav_overlay = true),
            ("submit_settle", |s| {
                s.last_prompt_submit = Some(Instant::now())
            }),
        ];
        for (reason, tweak) in tweaks {
            let mut screen = claude_prompt("<hcom>", true);
            tweak(&mut screen);
            assert_eq!(gate(screen, true), reason);
        }
    }

    #[test]
    fn leftover_wake_is_rendered_text_for_the_submit_phase() {
        // The loop hands the leftover to the render phase as this attempt's
        // text, so the usual exclusive-ownership check guards the Enter.
        assert_eq!(
            phase1_decision(Some("<hcom>"), WAKE_TRIGGER, Duration::ZERO),
            Phase1Decision::Rendered
        );
        assert_eq!(
            phase1_decision(Some("<hcom> hi"), WAKE_TRIGGER, Duration::ZERO),
            Phase1Decision::MixedPrompt
        );
    }

    #[test]
    fn leftover_wake_enter_needs_the_leftover_to_still_hold() {
        // After the gate opened on a leftover, the user adds a second line:
        // the prompt row still reads `<hcom>`, but the scrape no longer sees a
        // lone wake. Neither the first Enter nor a retry may submit it.
        let draft = claude_prompt("<hcom>", false);
        assert_eq!(
            submit_ownership(&draft, WAKE_TRIGGER, true),
            PromptOwnership::Mixed
        );
        assert_eq!(
            submit_ownership(&claude_prompt("<hcom>", true), WAKE_TRIGGER, true),
            PromptOwnership::Exclusive
        );
        // A wake hcom typed itself keeps the usual text check.
        assert_eq!(
            submit_ownership(&draft, WAKE_TRIGGER, false),
            PromptOwnership::Exclusive
        );
    }

    fn open_ready_test_db() -> (tempfile::TempDir, HcomDb) {
        let dir = tempfile::tempdir().unwrap();
        let db = HcomDb::open_raw(&dir.path().join("test.db")).unwrap();
        db.init_db().unwrap();
        (dir, db)
    }

    #[test]
    fn launch_ready_observed_follows_tool_gate_shape() {
        let (_dir, db) = open_ready_test_db();
        let n = "toli";
        let mut screen = safe_screen();
        screen.ready = false;
        screen.prompt_empty = true;

        let state = make_state(screen.clone(), 500);
        assert!(launch_ready_observed(&db, n, &ToolConfig::codex(), &state));
        assert!(launch_ready_observed(&db, n, &ToolConfig::claude(), &state));
        assert!(!launch_ready_observed(
            &db,
            n,
            &ToolConfig::opencode(),
            &state
        ));
        assert!(!launch_ready_observed(
            &db,
            n,
            &ToolConfig::cursor(),
            &state
        ));

        let state = make_state(screen.clone(), 500);
        assert!(!launch_ready_observed(
            &db,
            n,
            &ToolConfig::gemini(),
            &state
        ));

        screen.ready = true;
        let state = make_state(screen.clone(), 500);
        assert!(launch_ready_observed(
            &db,
            n,
            &ToolConfig::opencode(),
            &state
        ));
        assert!(launch_ready_observed(&db, n, &ToolConfig::cursor(), &state));

        screen.prompt_empty = false;
        let state = make_state(screen, 500);
        assert!(!launch_ready_observed(&db, n, &ToolConfig::codex(), &state));
        assert!(!launch_ready_observed(
            &db,
            n,
            &ToolConfig::cursor(),
            &state
        ));
    }

    #[test]
    fn pi_family_launch_ready_requires_plugin_bind_not_screen() {
        // Pi/OMP readiness is bind-driven: a rendered/ready screen must NOT be
        // enough, and a kind='plugin' notify endpoint must flip it ready even
        // with no on-screen marker.
        for tool in [crate::tool::Tool::Pi, crate::tool::Tool::Omp] {
            assert_plugin_bind_readiness(tool);
        }
    }

    fn assert_plugin_bind_readiness(tool: crate::tool::Tool) {
        let (_dir, db) = open_ready_test_db();
        let config = ToolConfig::for_tool(tool);
        assert!(config.launch_ready_on_plugin_bind, "{tool:?}");
        assert!(tool.ready_patterns().is_empty(), "{tool:?}");

        let mut screen = safe_screen();
        screen.ready = true; // empty pattern => is_ready() always true
        screen.prompt_empty = true;
        let state = make_state(screen, 500);

        // No plugin endpoint yet -> not ready despite the "ready" screen.
        assert!(!launch_ready_observed(&db, "vupo", &config, &state));

        // A pty endpoint (registered at launch, before the extension binds) must
        // not count as readiness.
        db.upsert_notify_endpoint("vupo", "pty", 4001).unwrap();
        assert!(!launch_ready_observed(&db, "vupo", &config, &state));

        // The extension bind is the authoritative signal.
        db.upsert_notify_endpoint("vupo", "plugin", 4002).unwrap();
        assert!(launch_ready_observed(&db, "vupo", &config, &state));
    }

    #[test]
    fn opencode_launch_is_ready_from_the_home_screen_or_the_plugin_bind() {
        let (_dir, db) = open_ready_test_db();
        let config = ToolConfig::opencode();
        let mut screen = safe_screen();

        // No session yet, so no plugin bind: the home screen is the only signal.
        screen.ready = true;
        let state = make_state(screen.clone(), 500);
        assert!(launch_ready_observed(&db, "vupo", &config, &state));

        // A launch that opens in a session (--prompt, resume) shows no placeholder.
        screen.ready = false;
        let state = make_state(screen, 500);
        assert!(!launch_ready_observed(&db, "vupo", &config, &state));
        db.upsert_notify_endpoint("vupo", "plugin", 4002).unwrap();
        assert!(launch_ready_observed(&db, "vupo", &config, &state));
    }

    fn typed_wake(text: &str) -> TypedWake {
        TypedWake {
            text: text.to_string(),
            typed_at: Instant::now(),
            last_enter: None,
            stuck_since: None,
            blocked: false,
        }
    }

    #[test]
    fn typed_wake_presses_enter_until_accepted_or_the_user_types() {
        let mut wake = typed_wake("<hcom>[request #18] rave -> zeno</hcom>");
        let at = |secs| wake.typed_at + Duration::from_secs(secs);
        let (t0, t4, t5, t61) = (at(0), at(4), at(5), at(61));
        let mut screen = ScreenState {
            last_user_input: t0,
            before_cursor: Some("  \u{2503}  ".into()),
            ..Default::default()
        };
        assert!(!wake.wants_enter(&screen, t0), "not rendered yet");

        // Wrapped onto a second row.
        screen.before_cursor = Some("  \u{2503}  zeno</hcom>".into());
        assert!(wake.wants_enter(&screen, t0));
        wake.last_enter = Some(t0);
        assert!(!wake.wants_enter(&screen, t4));
        assert!(wake.wants_enter(&screen, t5), "slow start dropped it");
        assert_eq!(wake.stuck(&screen, t5), None);
        assert!(!wake.wants_enter(&screen, t61));
        assert_eq!(wake.stuck(&screen, t61), Some("message not sent"));

        screen.last_user_input = t4;
        assert!(!wake.wants_enter(&screen, t5));
        assert_eq!(wake.stuck(&screen, t5), None);
    }

    /// OpenCode's sign-in dialog opens the browser on Enter.
    #[test]
    fn typed_wake_never_presses_enter_into_a_dialog() {
        let wake = typed_wake("<hcom>");
        let later = wake.typed_at + Duration::from_secs(5);
        // No input (cursor hidden), and an input of its own.
        for before_cursor in [None, Some("   Search ".to_string())] {
            let screen = ScreenState {
                last_user_input: wake.typed_at,
                before_cursor,
                ..Default::default()
            };
            assert!(!wake.wants_enter(&screen, later));
            assert_eq!(wake.stuck(&screen, later), Some("dialog open"));
        }
    }

    /// Started with a prompt, OpenCode never shows "Ask anything": the screen
    /// settles seconds before the plugin binds, which is not a blocked launch.
    #[test]
    #[serial_test::serial]
    fn settled_opencode_screen_waits_for_the_plugin() {
        let _env = crate::hooks::test_helpers::isolated_test_env();
        // SAFETY: serial test; the guard restores the environment.
        unsafe { std::env::set_var("HCOM_LAUNCHED", "1") };
        let (_dir, db) = open_ready_test_db();
        db.conn()
            .execute(
                "INSERT INTO instances (name, tool, created_at) VALUES ('mira', 'opencode', 0)",
                [],
            )
            .unwrap();
        let outcome_after = |tool: crate::tool::Tool, settled_secs: u64| {
            let mut screen = safe_screen();
            screen.ready = false;
            screen.visible_tail = Some("Thinking".into());
            screen.last_output = Instant::now() - Duration::from_secs(settled_secs);
            let mut outcome = LaunchOutcome::Pending;
            drive_launch_outcome(
                &db,
                &make_state(screen, 500),
                "mira",
                ST_LISTENING,
                &ToolConfig::for_tool(tool),
                &mut outcome,
            );
            outcome
        };
        for tool in [crate::tool::Tool::OpenCode, crate::tool::Tool::Kilo] {
            assert_eq!(outcome_after(tool, 3), LaunchOutcome::Pending, "{tool:?}");
            assert_eq!(outcome_after(tool, 11), LaunchOutcome::Blocked, "{tool:?}");
        }
        let agy = crate::tool::Tool::Antigravity;
        assert_eq!(outcome_after(agy, 3), LaunchOutcome::Blocked);
    }

    /// Hooks can report a turn or an approval before the launch counts as ready.
    #[test]
    fn launch_ready_keeps_the_status_a_hook_reported() {
        let (_dir, db) = open_ready_test_db();
        db.conn()
            .execute(
                "INSERT INTO instances (name, tool, created_at) VALUES ('mira', 'copilot', 0)",
                [],
            )
            .unwrap();
        let state = make_state(safe_screen(), 500);
        for (status, context, expected) in [
            (ST_BLOCKED, "approval", (ST_BLOCKED, "approval")),
            (ST_ACTIVE, "tool:Bash", (ST_ACTIVE, "tool:Bash")),
            (
                ST_BLOCKED,
                "launch_blocked",
                (ST_LISTENING, "ready_observed"),
            ),
            ("pending", "new", (ST_LISTENING, "ready_observed")),
        ] {
            db.set_status("mira", status, context).unwrap();
            let mut outcome = LaunchOutcome::Pending;
            emit_launch_ready_once(&db, &state, "mira", &mut outcome);
            assert_eq!(outcome, LaunchOutcome::Ready);
            let (status, context) = db.get_status("mira").unwrap().unwrap();
            assert_eq!((status.as_str(), context.as_str()), expected);
        }
    }

    #[test]
    fn copilot_session_binding_satisfies_launch_readiness() {
        let (_dir, db) = open_ready_test_db();
        db.conn()
            .execute(
                "INSERT INTO instances (name, tool, session_id, created_at)
                 VALUES ('mira', 'copilot', 'copilot-session-1', 0)",
                [],
            )
            .unwrap();
        let mut screen = safe_screen();
        screen.ready = false;
        screen.prompt_empty = false;
        let state = make_state(screen, 500);

        assert!(launch_ready_observed(
            &db,
            "mira",
            &ToolConfig::for_tool(crate::tool::Tool::Copilot),
            &state
        ));
    }

    #[test]
    fn gate_gemini_skips_prompt_empty_check() {
        // Gemini has require_prompt_empty=false
        let config = ToolConfig::gemini();
        let mut screen = safe_screen();
        screen.prompt_empty = false;
        let state = make_state(screen, 500);
        let result = evaluate_gate(&config, &state, true);
        assert!(result.safe);
    }

    #[test]
    fn gate_fail_fast_order() {
        // When multiple gates fail, first one wins
        let config = ToolConfig::gemini();
        let mut screen = safe_screen();
        screen.approval = true;
        screen.ready = false;
        let state = make_state(screen, 500);
        // not idle + approval + not ready → not_idle wins
        let result = evaluate_gate(&config, &state, false);
        assert_eq!(result.reason, "not_idle");
    }

    // ---- Screen-scraped approval latch ----

    #[test]
    fn latch_holds_through_transient_false_scrape() {
        // A positive scrape latches true regardless of prior state.
        assert!(latch_scraped_approval(false, true, false));
        assert!(latch_scraped_approval(false, true, true));
        // Latched true survives a transient false scrape while output is still
        // churning (a partial-render frame, not a real dismissal).
        assert!(latch_scraped_approval(true, false, false));
        // Once output settles and the scrape is still false, the prompt has
        // genuinely left the screen -> clear.
        assert!(!latch_scraped_approval(true, false, true));
        // Never spuriously latches from a clean idle state.
        assert!(!latch_scraped_approval(false, false, false));
        assert!(!latch_scraped_approval(false, false, true));
    }

    // ---- Lookup functions ----

    #[test]
    fn gate_block_detail_known_reasons() {
        assert_eq!(gate_block_detail("not_idle"), "waiting for idle status");
        assert_eq!(gate_block_detail("approval"), "waiting for user approval");
        assert_eq!(
            gate_block_detail("submit_settle"),
            "waiting for prompt submit to settle"
        );
        assert_eq!(
            gate_block_detail("nav_overlay"),
            "waiting for a side chat, subagent view or session switcher to close"
        );
        assert_eq!(gate_block_detail("unknown"), "blocked");
    }

    // ---- ToolConfig ----

    #[test]
    fn tool_config_for_adhoc_uses_adhoc_identity_and_gates() {
        let config = ToolConfig::for_tool(crate::tool::Tool::Adhoc);
        let gates = &crate::tool::Tool::Adhoc.spec().gates;
        assert_eq!(config.tool, "adhoc");
        assert_eq!(config.require_idle, gates.require_idle);
        assert_eq!(config.require_ready_prompt, gates.require_ready_prompt);
        assert_eq!(config.require_prompt_empty, gates.require_prompt_empty);
        assert_eq!(config.block_on_user_activity, gates.block_on_user_activity);
        assert_eq!(config.block_on_approval, gates.block_on_approval);
        assert_eq!(config.launch_requires_ready, gates.launch_requires_ready);
    }

    #[test]
    fn tool_configs_match_expected_differences() {
        let claude = ToolConfig::claude();
        let gemini = ToolConfig::gemini();
        let codex = ToolConfig::codex();

        // Claude: no ready_prompt, yes prompt_empty
        assert!(!claude.require_ready_prompt);
        assert!(claude.require_prompt_empty);

        // Gemini: yes ready_prompt, no prompt_empty
        assert!(gemini.require_ready_prompt);
        assert!(!gemini.require_prompt_empty);

        // Codex: composer glyph must be visible (a modal over it is not_ready)
        assert!(codex.require_ready_prompt);
        assert!(codex.require_prompt_empty);

        // All require idle
        assert!(claude.require_idle);
        assert!(gemini.require_idle);
        assert!(codex.require_idle);

        // Copilot: footer-gated ready prompt + empty-prompt + approval gating.
        let copilot = ToolConfig::copilot();
        assert!(copilot.require_idle);
        assert!(copilot.require_ready_prompt);
        assert!(copilot.require_prompt_empty);
        assert!(copilot.block_on_user_activity);
        assert!(copilot.block_on_approval);

        // Qoder: same gates as Copilot. Its composer stays on screen while busy,
        // so the ready markers only prove the TUI is up; idle comes from hooks.
        let qoder = ToolConfig::qoder();
        assert!(qoder.require_idle);
        assert!(qoder.require_ready_prompt);
        assert!(qoder.require_prompt_empty);
        assert!(qoder.block_on_user_activity);
        assert!(qoder.block_on_approval);
        assert!(qoder.launch_requires_ready);
    }

    #[test]
    fn wake_inject_includes_prompt_safe_metadata_only() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("hcom.db");
        let db = HcomDb::open_at(&db_path).unwrap();
        db.conn()
            .execute(
                "INSERT INTO instances (name, status, status_context, created_at, last_event_id)
                 VALUES ('keno', 'listening', '', 1.0, 0)",
                [],
            )
            .unwrap();
        let data = serde_json::json!({
            "from": "life",
            "text": "ping. Always reply to @life, not @bigboss.",
            "scope": "mentions",
            "mentions": ["keno"],
            "intent": "request",
            "thread": "hcom-routing-test",
        });
        db.conn()
            .execute(
                "INSERT INTO events (type, timestamp, instance, data)
                 VALUES ('message', '2026-05-25T12:00:00Z', 'keno', ?1)",
                rusqlite::params![data.to_string()],
            )
            .unwrap();

        let text = build_wake_inject_text(&db, "keno", 120);
        assert!(text.starts_with("<hcom>"), "text={text}");
        assert!(text.ends_with("</hcom>"), "text={text}");
        assert!(text.contains("life"), "text={text}");
        assert!(text.contains("request"), "text={text}");
        assert!(!text.contains('@'));
        assert!(!text.contains("Always reply"));
    }

    #[test]
    fn wake_inject_falls_back_to_minimal_trigger_when_preview_would_wrap() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("hcom.db");
        let db = HcomDb::open_at(&db_path).unwrap();
        db.conn()
            .execute(
                "INSERT INTO instances (name, status, status_context, created_at, last_event_id)
                 VALUES ('keno', 'listening', '', 1.0, 0)",
                [],
            )
            .unwrap();
        let data = serde_json::json!({
            "from": "life",
            "text": "short",
            "scope": "mentions",
            "mentions": ["keno"],
            "intent": "request",
            "thread": "a-thread-name-that-is-too-wide-for-the-input",
        });
        db.conn()
            .execute(
                "INSERT INTO events (type, timestamp, instance, data)
                 VALUES ('message', '2026-05-25T12:00:00Z', 'keno', ?1)",
                rusqlite::params![data.to_string()],
            )
            .unwrap();

        assert_eq!(build_wake_inject_text(&db, "keno", 24), "<hcom>");
    }

    #[test]
    fn an_open_menu_blocks_an_idle_claude_until_it_closes() {
        let (_dir, db) = {
            let dir = tempfile::tempdir().unwrap();
            let db = HcomDb::open_raw(&dir.path().join("test.db")).unwrap();
            db.init_db().unwrap();
            (dir, db)
        };
        db.conn()
            .execute(
                "INSERT INTO instances (name, tool, status, status_context, created_at)
                 VALUES ('nova', 'claude', 'listening', '', 0)",
                [],
            )
            .unwrap();
        let state = make_state(safe_screen(), 0);
        let status = || db.get_status("nova").unwrap().unwrap();
        let menu = |since: Option<Instant>| {
            state.screen.write().unwrap().menu_since = since;
            publish_menu_status(&db, &state, "nova");
        };
        let open = Instant::now() - MENU_BLOCKED_AFTER;

        // The trust dialog, before SessionStart: the launch status must stay.
        db.set_status("nova", ST_LISTENING, "start").unwrap();
        menu(Some(open));
        menu(None);
        assert_eq!(status(), (ST_LISTENING.into(), "start".into()));
        db.conn()
            .execute("UPDATE instances SET session_id = 'sess-1'", [])
            .unwrap();

        menu(Some(Instant::now()));
        assert_eq!(status().0, ST_LISTENING, "a menu just opened");
        menu(Some(open));
        assert_eq!(status(), (ST_BLOCKED.into(), MENU_CONTEXT.into()));
        menu(None);
        assert_eq!(status(), (ST_LISTENING.into(), String::new()));

        // Hooks own every other status.
        for (owned, context) in [
            (ST_ACTIVE, "prompt"),
            (ST_INACTIVE, "failure:rate_limit"),
            (ST_BLOCKED, "pty:approval"),
        ] {
            db.set_status("nova", owned, context).unwrap();
            menu(Some(open));
            menu(None);
            assert_eq!(status(), (owned.into(), context.into()));
        }
    }
}
