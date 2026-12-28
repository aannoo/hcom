//! Portable PTY orchestration shared by the Unix poll loop (`super`) and the
//! Windows ConPTY proxy (`super::win`).
//!
//! These were originally methods on the Unix `Proxy`. They were lifted to free
//! functions taking explicit parameters (every `self.X` became an argument) so
//! the Windows proxy can drive the exact same delivery-thread startup, approval
//! publishing, screen-state refresh, title escaping, and launch-failure
//! finalization. The bodies are byte-for-byte the Unix originals apart from the
//! `self.X` → parameter substitution; the Unix correctness rests on that.

use std::sync::atomic::{AtomicBool, AtomicU16, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, RwLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::Result;

use crate::config::Config;
use crate::db::HcomDb;
use crate::delivery::{
    APPROVAL_SCRAPE_CLEAR_MS, DeliveryState, ScreenState, ToolConfig, approval_scrape_cleared,
    latch_scraped_approval, run_delivery_loop,
};
use crate::log::{log_error, log_info, log_warn};
use crate::notify::NotifyServer;
use crate::shared::{ST_ACTIVE, ST_BLOCKED};
use crate::tool::Tool;

use super::PtyTarget;
use super::screen::ScreenTracker;

/// User-activity cooldown applied uniformly across tools (0.5s). Dim detection
/// enables this for Claude.
pub(super) const USER_ACTIVITY_COOLDOWN_MS: u64 = 500;

/// A launch whose tool hasn't shown its ready pattern this long after spawn
/// logs where startup got to, while it is still running.
const STARTUP_NOT_READY_AFTER: Duration = Duration::from_secs(15);

/// Output chunks after spawn that are logged individually with a preview.
const STARTUP_TRACED_CHUNKS: usize = 8;

/// Log the PTY child's spawn, the first entry of a launch's startup timeline.
pub(super) fn log_spawned(
    instance: Option<&str>,
    child_pid: Option<u32>,
    spawn_took: Duration,
    command: &str,
) {
    log_info(
        "pty",
        "startup.spawned",
        &format!(
            "instance={} hcom_pid={} child_pid={} spawn_ms={} command={command}",
            instance.unwrap_or("-"),
            std::process::id(),
            child_pid.map_or_else(|| "-".to_string(), |p| p.to_string()),
            spawn_took.as_millis(),
        ),
    );
}

/// Startup timeline for a launched agent, logged to hcom.log so a launch that
/// never binds shows how far it got: spawn, the first output chunks (with a
/// preview, so terminal setup can be told apart from the tool's own output),
/// and, if the ready pattern is slow to appear, where output stood by then.
///
/// On Windows the ConPTY's first output is its own cursor query (`ESC[6n`),
/// which the reader answers when headless; that reply is logged too.
pub(super) struct StartupTrace {
    spawned_at: Instant,
    instance: String,
    chunks: usize,
    bytes: usize,
    last_output_ms: Option<u128>,
    #[cfg(windows)]
    dsr_answered: bool,
    not_ready_logged: bool,
}

impl StartupTrace {
    pub(super) fn new(spawned_at: Instant, instance: Option<&str>) -> Self {
        Self {
            spawned_at,
            instance: instance.unwrap_or("-").to_string(),
            chunks: 0,
            bytes: 0,
            last_output_ms: None,
            #[cfg(windows)]
            dsr_answered: false,
            not_ready_logged: false,
        }
    }

    fn ms(&self) -> u128 {
        self.spawned_at.elapsed().as_millis()
    }

    pub(super) fn on_output(&mut self, data: &[u8]) {
        self.chunks += 1;
        self.bytes += data.len();
        self.last_output_ms = Some(self.ms());
        if self.chunks <= STARTUP_TRACED_CHUNKS {
            log_info(
                "pty",
                "startup.output",
                &format!(
                    "instance={} ms={} chunk={} bytes={} preview={}",
                    self.instance,
                    self.ms(),
                    self.chunks,
                    data.len(),
                    preview(data)
                ),
            );
        }
    }

    #[cfg(windows)]
    pub(super) fn on_dsr_answered(&mut self) {
        if !self.dsr_answered {
            self.dsr_answered = true;
            log_info(
                "pty",
                "startup.dsr_answered",
                &format!("instance={} ms={}", self.instance, self.ms()),
            );
        }
    }

    /// Call while the ready pattern hasn't been seen; logs once.
    pub(super) fn check_not_ready(&mut self) {
        if self.not_ready_logged || self.spawned_at.elapsed() < STARTUP_NOT_READY_AFTER {
            return;
        }
        self.not_ready_logged = true;
        #[cfg(windows)]
        let dsr = format!(" dsr_answered={}", self.dsr_answered);
        #[cfg(not(windows))]
        let dsr = "";
        log_info(
            "pty",
            "startup.not_ready",
            &format!(
                "instance={} ms={} chunks={} bytes={} last_output_ms={}{dsr}",
                self.instance,
                self.ms(),
                self.chunks,
                self.bytes,
                self.last_output_ms
                    .map_or_else(|| "-".to_string(), |m| m.to_string()),
            ),
        );
    }
}

/// First bytes of an output chunk, with control bytes escaped, for logs.
fn preview(data: &[u8]) -> String {
    const MAX: usize = 48;
    let mut out = data[..data.len().min(MAX)].escape_ascii().to_string();
    if data.len() > MAX {
        out.push_str("...");
    }
    out
}

/// Update shared delivery state from screen tracker.
///
/// `publish` is the caller's approval-status publisher (it owns the
/// `instance_name`/`current_status` plumbing); it is invoked on the approval
/// edge exactly as the Unix proxy invoked `self.publish_approval_status`.
pub(super) fn update_delivery_state(
    screen_state: &Arc<RwLock<ScreenState>>,
    screen: &ScreenTracker,
    target: &PtyTarget,
    launch_phase_active: &Arc<AtomicBool>,
    publish: &dyn Fn(bool),
) {
    let mut approval_changed = None;
    if let Ok(mut state) = screen_state.write() {
        state.ready = screen.is_ready();
        // Cursor and Codex can briefly erase their approval surfaces during
        // redraws (Codex does this on focus changes). Latch positive detection
        // until the scrape stays negative (or output goes quiet on a negative
        // frame) so a partial frame cannot clear blocked status.
        let scrape_latched_tool = matches!(
            target.known_tool(),
            Some(Tool::Codex | Tool::Genie | Tool::Cursor)
        );
        let scraped_approval = match target.known_tool() {
            Some(Tool::Codex | Tool::Genie) => {
                screen.is_waiting_approval() || screen.is_codex_approval_visible()
            }
            Some(Tool::Cursor) => screen.is_cursor_approval_visible(),
            _ => false,
        };
        let now = Instant::now();
        state.approval_scrape_negative_since = if scraped_approval {
            None
        } else {
            Some(state.approval_scrape_negative_since.unwrap_or(now))
        };
        state.approval_scrape_latched = latch_scraped_approval(
            state.approval_scrape_latched,
            scraped_approval,
            screen.is_output_stable(APPROVAL_SCRAPE_CLEAR_MS)
                || approval_scrape_cleared(state.approval_scrape_negative_since, now),
        );
        let approval = (scrape_latched_tool && state.approval_scrape_latched)
            || (target.name() == "antigravity" && screen.is_antigravity_approval_visible());
        if approval != state.approval {
            approval_changed = Some(approval);
        }
        state.approval = approval;
        let input_text = screen.get_input_box_text(target.name());
        let new_prompt_empty = input_text.as_ref().is_some_and(|t| t.is_empty());
        // Stamp submit-edge cooldown when input transitions from a known
        // non-empty value to empty or briefly undetected. Guards against
        // the race where the delivery gate sees `prompt_empty + listening`
        // in the gap before the tool's UserPromptSubmit hook flips status
        // to active. Requiring a previously-known non-empty input avoids
        // stamping on the initial false->true edge at startup.
        if super::prompt_submit_observed(state.input_text.as_deref(), input_text.as_deref()) {
            state.last_prompt_submit = Some(Instant::now());
        }
        state.prompt_empty = new_prompt_empty;
        state.input_text = input_text;
        // Defer injection while another view may have focus (Claude's subagent
        // navigator or `←` session switcher, a Codex side chat) — the wake trigger
        // would land in that view's input box, not the session's root prompt.
        state.nav_overlay = match target.known_tool() {
            Some(Tool::Claude) => {
                screen.is_claude_subagent_nav_visible()
                    || screen.is_claude_session_switcher_visible()
            }
            Some(Tool::Codex | Tool::Genie) => screen.is_codex_side_chat_visible(),
            _ => false,
        };
        state.menu_since = (matches!(target.known_tool(), Some(Tool::Claude))
            && screen.is_claude_menu_visible())
        .then(|| state.menu_since.unwrap_or(now));
        // hcom's own trigger can stay in the input box: Claude puts back a bare
        // wake its hook blocked, Codex can drop an Enter pressed during startup.
        // The gate must not mistake it for a user draft.
        state.leftover_wake = match target.known_tool() {
            Some(Tool::Claude) => screen.is_claude_leftover_wake(),
            Some(Tool::Codex | Tool::Genie) => screen.is_codex_leftover_wake(),
            _ => false,
        };
        state.startup_loading = matches!(target.known_tool(), Some(Tool::Codex | Tool::Genie))
            && launch_phase_active.load(Ordering::Acquire)
            && screen.is_codex_startup_loading();
        // visible_tail is only consumed by the launch-blocked heuristic;
        // skip the screen walk + allocation once launch phase is over.
        state.visible_tail = if launch_phase_active.load(Ordering::Acquire) {
            screen.visible_tail(5, 500)
        } else {
            None
        };
        state.last_output = screen.last_output_instant();
        state.cols = screen.cols();
        state.before_cursor = screen.text_before_cursor();
    }

    if let Some(approval) = approval_changed {
        publish(approval);
    }
}

/// Clear a pending approval answered by an injected keystroke.
///
/// Only acts when approval is currently showing, so routine message
/// injection (approval already false) is a no-op and never falsely stamps
/// user-active state. Cursor and Codex approvals clear only when the prompt
/// leaves the screen, so they are excluded here,
/// matching the interactive stdin handler.
///
/// Returns `true` when the approval was cleared; the caller is then responsible
/// for clearing the tracker's approval (`screen.clear_approval()` on Unix, an
/// atomic request consumed by the reader thread on Windows).
pub(super) fn clear_injected_approval_state(
    target: &PtyTarget,
    screen_state: &Arc<RwLock<ScreenState>>,
    publish: &dyn Fn(bool),
) -> bool {
    if matches!(target.name(), "cursor" | "codex" | "genie") {
        return false;
    }
    let approval_cleared = match screen_state.write() {
        Ok(mut state) if state.approval => {
            state.approval = false;
            true
        }
        _ => false,
    };
    if approval_cleared {
        publish(false);
        return true;
    }
    false
}

/// Record a genuine user keystroke against the shared delivery state.
///
/// Genuine keystrokes answering a title-detected approval clear it immediately.
/// Cursor and Codex approvals clear only when the prompt leaves the screen.
///
/// Returns `true` only when a standing approval was actually cleared — matching
/// `clear_injected_approval_state`. The Unix caller ignores this and clears its
/// tracker inline for tools other than Cursor and Codex. The Windows caller
/// uses it to gate the tracker-clear atomic it consumes, so input with no approval
/// showing does not wipe the OSC scrape buffer (`output_buffer`) and lose an
/// approval edge that arrives in the same window.
pub(super) fn note_user_keystroke(
    target: &PtyTarget,
    screen_state: &Arc<RwLock<ScreenState>>,
    publish: &dyn Fn(bool),
) -> bool {
    let screen_authoritative = matches!(target.name(), "cursor" | "codex" | "genie");
    let mut approval_cleared = false;
    if let Ok(mut state) = screen_state.write() {
        state.last_user_input = Instant::now();
        if !screen_authoritative {
            approval_cleared = state.approval;
            state.approval = false;
        }
    }
    if approval_cleared {
        publish(false);
    }
    approval_cleared
}

/// Count text typed by `hcom term inject` as user activity. The gate reads the
/// composer off the screen, so without this a wake sent before the text is drawn
/// is appended to it. hcom's own wakes use the same port and must not hold up
/// their own Enter.
pub(super) fn note_injected_text(screen_state: &Arc<RwLock<ScreenState>>, text: &str) {
    let typed = text.chars().any(|c| !c.is_control());
    if typed
        && !text.starts_with(crate::delivery::WAKE_TRIGGER)
        && let Ok(mut state) = screen_state.write()
    {
        state.last_user_input = Instant::now();
    }
}

/// Publish PTY approval edges independently of the delivery queue.
///
/// Approval is agent state: `hcom list` must report it even when no message
/// is pending. Clearing is guarded by the PTY-owned context so lifecycle
/// hooks that already moved the agent to active are never overwritten.
pub(super) fn publish_approval_status(
    approval: bool,
    instance_name_cfg: Option<&str>,
    current_status: &Arc<RwLock<String>>,
) {
    let Ok(db) = HcomDb::open() else {
        log_warn(
            "native",
            "pty.approval_status_open_failed",
            "Failed to open database for PTY approval status",
        );
        return;
    };

    let config = Config::get();
    // A launched PTY speaks only for its current binding; after a stop the
    // configured name may belong to a resumed launch.
    let instance_name = match config.process_id.as_deref() {
        Some(process_id) => db.get_process_binding(process_id).ok().flatten(),
        None => instance_name_cfg
            .map(str::to_string)
            .or(config.instance_name),
    };
    let Some(instance_name) = instance_name.filter(|name| !name.is_empty()) else {
        return;
    };

    let current = match db.get_instance_full(&instance_name) {
        Ok(row) => row,
        Err(error) => {
            log_warn(
                "native",
                "pty.approval_status_failed",
                &format!(
                    "Failed to read status for approval={} on {}: {}",
                    approval, instance_name, error
                ),
            );
            return;
        }
    };
    let already_blocked = current
        .as_ref()
        .is_some_and(|row| row.status == ST_BLOCKED && row.status_context == "pty:approval");

    // Resolve the approval edge to publish: block on the rising edge, release
    // on the falling edge, and stay silent when the row already matches.
    // Answering a dialog hands control back to the running turn (the approved
    // tool runs, or the model reacts to the denial), so release to active; the
    // tool's turn-end hook sets listening. Releasing to listening let the PTY
    // gate inject a wake mid-turn.
    let edge = if approval {
        (!already_blocked).then_some((ST_BLOCKED, "pty:approval"))
    } else {
        already_blocked.then_some((ST_ACTIVE, "pty:approval_cleared"))
    };
    let Some((status, context)) = edge else {
        // No transition to publish. Still reflect a standing block in the
        // PTY-owned shared status so `hcom list` stays consistent.
        if already_blocked && let Ok(mut shared_status) = current_status.write() {
            *shared_status = ST_BLOCKED.to_string();
        }
        return;
    };

    // Write the instance row, then log a paired status event. The bare
    // `set_status` leaves `status_detail` (the gated-command preview) intact,
    // while the explicit event keeps the block/release visible to the events
    // table, `events sub`, and the TUI — mirroring how the sibling
    // launch_blocked path pairs a row write with its own emitted event.
    // Without the event, the row updates silently and event consumers never
    // see the approval gate (Codex's only PTY-driven block path).
    if let Err(error) = db.set_status(&instance_name, status, context) {
        log_warn(
            "native",
            "pty.approval_status_failed",
            &format!(
                "Failed to publish approval={} for {}: {}",
                approval, instance_name, error
            ),
        );
        return;
    }

    let position = current.as_ref().map(|row| row.last_event_id).unwrap_or(0);
    let detail = current
        .as_ref()
        .map(|row| row.status_detail.as_str())
        .unwrap_or("");
    let mut data = serde_json::json!({
        "status": status,
        "context": context,
        "position": position,
    });
    if !detail.is_empty() {
        data["detail"] = serde_json::json!(detail);
    }
    if let Err(error) = db.log_event("status", &instance_name, &data) {
        log_warn(
            "native",
            "pty.approval_status_event_failed",
            &format!(
                "Failed to emit approval status event ({}) for {}: {}",
                context, instance_name, error
            ),
        );
    }

    if let Ok(mut shared_status) = current_status.write() {
        *shared_status = status.to_string();
    }
}

/// Outcome of [`start_delivery_thread`].
///
/// `Result::Err` (distinct from every variant here) is an up-front init failure:
/// the spawned thread already returned, so the attempt is safely **retryable**.
pub(super) enum DeliveryStart {
    /// Init succeeded (DB opened, notify server created). Join the handle at
    /// shutdown.
    Started(JoinHandle<()>),
    /// No instance name (delivery disabled). No thread was spawned.
    Disabled,
    /// The thread was spawned but its init result was not observed within the
    /// timeout (or the init channel disconnected). It is detached and may still
    /// be initializing, so it MUST be joined at shutdown and MUST NOT be retried
    /// — a retry would spawn a *second* delivery thread alongside it (there is no
    /// singleton guard in `run_delivery_loop`) and double-deliver.
    Pending(JoinHandle<()>, mpsc::Receiver<Result<()>>),
}

/// Start the delivery thread (and transcript watcher for Codex).
///
/// Returns [`DeliveryStart::Started`] when the delivery thread initialized
/// successfully (DB opened, notify server created), [`DeliveryStart::Disabled`]
/// when there is no instance name, and [`DeliveryStart::Pending`] when the thread
/// was spawned but its init result timed out / the channel disconnected (the
/// thread is detached and still live; non-retryable). Returns `Err` only on an
/// up-front init failure, where no thread is left running — that case is
/// retryable and the caller maps it to a launch failure.
#[allow(clippy::too_many_arguments)]
pub(super) fn start_delivery_thread(
    instance_name_cfg: Option<&str>,
    running: Arc<AtomicBool>,
    delivery_state: Arc<RwLock<ScreenState>>,
    launch_phase_active: Arc<AtomicBool>,
    inject_port: u16,
    target: PtyTarget,
    notify_port: Arc<AtomicU16>,
    current_name: Arc<RwLock<String>>,
    current_status: Arc<RwLock<String>>,
    title_wake: Option<crate::delivery::TitleWake>,
    grok_acp: Option<crate::delivery::grok::Launch>,
) -> Result<DeliveryStart> {
    let instance_name = match instance_name_cfg {
        Some(name) => name.to_string(),
        None => {
            // Try to get from environment (fallback for testing without explicit config)
            Config::get().instance_name.unwrap_or_default()
        }
    };

    if instance_name.is_empty() {
        // No instance name - skip delivery (hybrid mode or testing)
        crate::log::log_warn(
            "native",
            "delivery.skip.no_instance_name",
            "No instance name - delivery disabled. Set config.instance_name or HCOM_INSTANCE_NAME env var.",
        );
        return Ok(DeliveryStart::Disabled);
    }

    // Create oneshot channel for init result
    let (init_tx, init_rx) = mpsc::channel();

    let handle = std::thread::spawn(move || {
        log_info(
            "native",
            "delivery.start",
            &format!("Starting delivery thread for {}", instance_name),
        );

        // Initialize delivery components with dependency injection
        let (mut db, notify) = match super::initialize_delivery_components(
            &instance_name,
            HcomDb::open,
            NotifyServer::new,
        ) {
            Ok((db, notify)) => {
                log_info(
                    "native",
                    "delivery.init.success",
                    &format!("Initialized delivery for {}", instance_name),
                );
                // Store port for shutdown wakeup
                notify_port.store(notify.port(), Ordering::Release);
                log_info(
                    "native",
                    "notify.registered",
                    &format!("Registered notify port {}", notify.port()),
                );
                // Register inject port for screen queries
                if let Err(e) = db.register_inject_port(&instance_name, inject_port) {
                    log_warn(
                        "native",
                        "inject.register_fail",
                        &format!("Failed to register inject port: {}", e),
                    );
                }

                // Signal successful initialization to parent
                let _ = init_tx.send(Ok(()));

                (db, notify)
            }
            Err(e) => {
                log_error(
                    "native",
                    "delivery.init.fail",
                    &format!("Failed to initialize delivery: {}", e),
                );
                let _ = init_tx.send(Err(e));
                return;
            }
        };

        // Create delivery state wrapper
        let state = DeliveryState {
            screen: delivery_state,
            grok_acp,
            launch_phase_active,
            inject_port,
            user_activity_cooldown_ms: USER_ACTIVITY_COOLDOWN_MS,
        };

        // Get tool config
        let mut config = ToolConfig::for_tool(target.delivery_tool());
        // Native Claude delivery is only usable once the mod polls, and a poll
        // only registers its plugin endpoint after SessionStart bound the
        // session. The prompt draws before either, so the screen alone would
        // report ready for a launch that cannot receive messages yet (or ever,
        // when Claude does not load the mod).
        if config.tool == "claude" && crate::hooks::claude_mod::launched_native() {
            config.launch_ready_on_plugin_bind = true;
        }

        // Run delivery loop (pass shared state for main loop's OSC override)
        run_delivery_loop(
            running,
            &mut db,
            &notify,
            &state,
            &instance_name,
            &config,
            Some(current_name),
            Some(current_status),
            title_wake,
        );

        log_info(
            "native",
            "delivery.stop",
            &format!("Delivery thread stopped for {}", instance_name),
        );
    });

    // Wait for initialization result (with timeout to avoid blocking forever)
    match init_rx.recv_timeout(Duration::from_secs(5)) {
        Ok(Ok(())) => {
            log_info(
                "native",
                "delivery.init.success",
                "Delivery thread initialized successfully",
            );
            Ok(DeliveryStart::Started(handle))
        }
        Ok(Err(e)) => {
            log_error(
                "native",
                "delivery.init.fail",
                &format!("Delivery thread init failed: {}", e),
            );
            Err(e)
        }
        Err(mpsc::RecvTimeoutError::Timeout) => {
            log_error(
                "native",
                "delivery.init.timeout",
                "Delivery thread init timed out after 5s",
            );
            // Detached thread is still running; keep the handle so shutdown can
            // join it, and flag as non-retryable (Pending).
            Ok(DeliveryStart::Pending(handle, init_rx))
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            log_error(
                "native",
                "delivery.init.disconnect",
                "Delivery thread init channel disconnected",
            );
            // Sender dropped without sending: thread returned/panicked, possibly
            // after partial registration. Non-retryable like a timeout; keep the
            // handle so shutdown can join it.
            Ok(DeliveryStart::Pending(handle, init_rx))
        }
    }
}

/// Decide whether the delivery coordinator should start delivery this tick.
///
/// Pure helper so the decision is host-testable (the coordinator itself needs a
/// live ConPTY). Start once the tool is ready, once the start-timeout has
/// elapsed, or when we are shutting down.
///
/// The shutdown trigger only fires after the child has already exited — `run()`
/// flips `running` false only once the reader has hit EOF and been joined — so
/// there is no live child left to inject into and the delivery loop's `while
/// running` body runs zero iterations (its `register_notify_port` never runs).
/// This final start therefore exists so init-time registration (DB open, notify
/// server, inject-port registration) and the loop's post-loop cleanup get a
/// chance to run and settle the final DB status, not to hand an in-flight `hcom
/// deliver` a live consumer.
#[cfg_attr(not(windows), allow(dead_code))]
pub(super) fn should_start_delivery(
    ready: bool,
    elapsed: Duration,
    timeout: Duration,
    shutting_down: bool,
) -> bool {
    ready || elapsed > timeout || shutting_down
}

/// Leading-edge throttle for the `hcom term` screen snapshot the reader renders.
///
/// Rendering `get_screen_dump` costs ~150µs on a wide screen, so refreshing it on
/// every ConPTY chunk would burn measurable CPU (and steal reader time from
/// draining the pipe) under heavy output. Cap it at one render per `throttle`;
/// any chunk skipped here is marked dirty and picked up by a single trailing-edge
/// refresh once output goes quiet (see the reader loop's debounce). Pure so the
/// decision is host-testable.
#[cfg_attr(not(windows), allow(dead_code))]
pub(super) fn should_refresh_snapshot(since_last_snapshot: Duration, throttle: Duration) -> bool {
    since_last_snapshot >= throttle
}

/// Finalize a launch failure once the child has exited before binding.
///
/// `tail` is the screen's visible tail (the Unix caller passes
/// `self.screen.visible_tail(8, 1000)`); kept as a parameter so the function
/// stays free of any tracker reference.
pub(super) fn finalize_launch_failure_after_exit(
    instance_name_cfg: Option<&str>,
    tail: Option<&str>,
    launch_phase_active: &Arc<AtomicBool>,
    elapsed: Duration,
    exit_code: i32,
) {
    // Fast fail with the fix: shown in the terminal and in the launch failure.
    let hint = tail
        .filter(|_| exit_code != 0)
        .and_then(crate::hooks::claude_mod::launch_failure_hint);
    let tail_with_hint;
    let tail = match &hint {
        Some(hint) => {
            eprint!("\r\n{hint}\r\n");
            tail_with_hint = format!("{}\n{hint}", tail.unwrap_or_default());
            Some(tail_with_hint.as_str())
        }
        None => tail,
    };

    let Some(instance_name) = instance_name_cfg else {
        return;
    };

    let Ok(mut db) = HcomDb::open() else {
        return;
    };
    finalize_launch_failure_with_db(
        &mut db,
        instance_name,
        tail,
        launch_phase_active,
        elapsed,
        exit_code,
        std::env::var("HCOM_LAUNCHED").as_deref() == Ok("1"),
    );
}

/// How long after spawn a crash still counts as a failed launch.
const EARLY_CRASH_WINDOW: Duration = Duration::from_secs(60);

fn finalize_launch_failure_with_db(
    db: &mut HcomDb,
    instance_name: &str,
    tail: Option<&str>,
    launch_phase_active: &Arc<AtomicBool>,
    elapsed: Duration,
    exit_code: i32,
    launched: bool,
) {
    let instance = db.get_instance_full(instance_name).ok().flatten();
    // The tool can receive SIGTERM without the PTY wrapper receiving it.
    // In that case EXIT_WAS_KILLED stays false, and kill may already have
    // deleted the row. Use the launch's event cursor to recognize its stop
    // without confusing a previous incarnation's kill with a resume failure.
    // HCOM_LAUNCH_EVENT_ID is a resume's inherited message cursor, older than
    // that kill, so it only serves as a fallback for launchers predating
    // HCOM_LAUNCH_START_EVENT_ID.
    let launch_event_id = ["HCOM_LAUNCH_START_EVENT_ID", "HCOM_LAUNCH_EVENT_ID"]
        .iter()
        .find_map(|key| std::env::var(key).ok()?.parse::<i64>().ok());
    if instance
        .as_ref()
        .is_some_and(|instance| instance.status_context == "exit:killed")
        || launch_was_killed(db, instance_name, launch_event_id)
    {
        launch_phase_active.store(false, Ordering::Release);
        return;
    }

    // Unbound placeholder: the tool never reported a session.
    let unbound = instance.as_ref().is_some_and(|inst| {
        inst.session_id.is_none()
            && inst.status_context == "new"
            && (inst.status == crate::shared::ST_INACTIVE || inst.status == "pending")
    });
    // Never ready: covers a bound or already-stopped row too, e.g. a resume
    // (row pre-seeded with the prior session id) whose tool rejects the
    // session, or Claude's SessionEnd deleting the row before exit.
    let never_ready = launch_phase_active.load(Ordering::Acquire) && launched;
    // Ready means bound and accepting input, not that a model turn worked. A
    // tool that dies on its first request has still failed to launch for
    // whoever spawned it. Signal exits from a user quitting don't count.
    let crashed_after_ready = launched
        && !never_ready
        && elapsed < EARLY_CRASH_WINDOW
        && !matches!(exit_code, 0 | 129 | 130 | 143);
    if !unbound && !never_ready && !crashed_after_ready {
        return;
    }

    let elapsed_secs = elapsed.as_secs();
    let (mut fallback, reason) = if unbound {
        (
            format!("exited {elapsed_secs}s after spawn before binding (exit code {exit_code})"),
            "exited_before_bind",
        )
    } else if never_ready {
        (
            format!("exited {elapsed_secs}s after spawn before ready (exit code {exit_code})"),
            "exited_before_ready",
        )
    } else {
        (
            format!("crashed {elapsed_secs}s after spawn, after ready (exit code {exit_code})"),
            "exited_after_ready",
        )
    };
    if let Some(tail) = tail {
        fallback.push_str("\nPTY output:\n");
        fallback.push_str(tail);
    }
    let detail = match instance.as_ref().filter(|_| unbound) {
        Some(instance) => match crate::instance_lifecycle::finalize_launch_failure_detail(
            db,
            instance,
            Some(&fallback),
        ) {
            Some(detail) => detail,
            None => return,
        },
        None => fallback,
    };
    let _ = db.emit_launch_failed_event(
        instance_name,
        crate::shared::ST_INACTIVE,
        "launch_failed",
        reason,
        &detail,
    );
    launch_phase_active.store(false, Ordering::Release);

    let process_id = std::env::var("HCOM_PROCESS_ID").unwrap_or_default();
    // A bound row that never got ready is stopped here (snapshot kept, so
    // `hcom r` still works): a child this quick exits before the delivery
    // thread starts, so its cleanup never runs, and Claude's SessionEnd defers
    // to this path.
    if !unbound
        && instance.is_some()
        && crate::delivery::instance_owns_process_binding(db, &process_id, instance_name)
    {
        crate::delivery::cleanup_deleted_instance(db, instance_name);
    }
    if !process_id.is_empty() {
        let _ = db.delete_process_binding(&process_id);
    }
}

fn launch_was_killed(db: &HcomDb, name: &str, launch_event_id: Option<i64>) -> bool {
    let Some(launch_event_id) = launch_event_id else {
        return false;
    };
    db.conn()
        .query_row(
            "SELECT EXISTS(
                SELECT 1 FROM events WHERE type = 'life' AND instance = ?1 AND id > ?2
                  AND json_extract(data, '$.action') = 'stopped'
                  AND json_extract(data, '$.reason') = 'killed'
            )",
            rusqlite::params![name, launch_event_id],
            |row| row.get(0),
        )
        .unwrap_or(false)
}

/// This session's terminal-title mode. Inside herdr it is always `Off`: herdr's
/// chrome shows the label hcom pushes via `pane.rename`, while the OSC title
/// only feeds herdr's agent detection, whose title rules expect the tool's own
/// title (e.g. Claude's leading spinner) — a `▶ name -` prefix hides it.
pub(super) fn session_title_mode() -> crate::shared::TitleMode {
    if std::env::var("HERDR_ENV").as_deref() == Ok("1") {
        return crate::shared::TitleMode::Off;
    }
    crate::shared::TitleMode::from_config(&crate::config::HcomConfig::load(None).title_mode)
}

/// Build the OSC 1/2 title-set escape for `name`/`status` under `tool_name`.
///
/// - [`TitleMode::Label`] → `◉ luna [claude]` (hcom's status label only).
/// - [`TitleMode::Combined`] → `◉ luna - ⠋ Working` — hcom's `{icon} name` plus
///   the wrapped tool's live title after ` - ` (dropping the `[tool]` tag). The
///   child text is already sanitized upstream by `ScreenTracker` (control/escape
///   bytes stripped, whitespace collapsed, length bounded) so it cannot break
///   out of the OSC we wrap it in.
///
/// [`TitleMode::Off`] never reaches here — the caller skips writing entirely and
/// lets the tool's own title pass through — so it falls back to the label.
pub(super) fn build_title_escape(
    name: &str,
    status: &str,
    tool_name: &str,
    mode: crate::shared::TitleMode,
    child_title: Option<&str>,
) -> String {
    let title = match mode {
        crate::shared::TitleMode::Combined => {
            crate::shared::format_pane_title_combined(status, name, child_title)
        }
        _ => crate::shared::format_pane_title(status, name, tool_name),
    };
    format!("\x1b]1;{}\x07\x1b]2;{}\x07", title, title)
}

/// Build minimal launch_context JSON from env vars available in the PTY process.
/// Captures process_id and late-bound terminal metadata needed by kill.
/// The start hook captures the full context (git_branch, tty, env snapshot) later.
///
/// Portable: every operation here (`env::var`, `fs::read_to_string`, `thread::sleep`)
/// works identically on Windows. `TMUX_PANE`/`ZELLIJ_PANE_ID`/`KITTY_WINDOW_ID` simply
/// won't be set there — kitty and the multiplexers have no native Windows build — so
/// those fields degrade to absent, same as on Unix outside of tmux/zellij/kitty.
/// `WEZTERM_PANE` is meaningful on Windows too, since WezTerm is natively cross-platform.
pub(super) fn build_early_launch_context() -> String {
    use serde_json::{Map, Value};

    let mut ctx = Map::new();

    if let Ok(pid) = std::env::var("HCOM_PROCESS_ID")
        && !pid.is_empty()
    {
        ctx.insert("process_id".into(), Value::String(pid));
    }

    // Kitty socket path for close-on-kill (needed when launching from outside kitty)
    if let Ok(listen) = std::env::var("KITTY_LISTEN_ON")
        && !listen.is_empty()
    {
        ctx.insert("kitty_listen_on".into(), Value::String(listen));
    }

    // A selected preset defines the pane-ID namespace. Never pair its close
    // command with an ID inherited from another backend.
    let launched_preset = std::env::var("HCOM_LAUNCHED_PRESET")
        .ok()
        .filter(|preset| !preset.is_empty());
    if let Some(preset) = launched_preset.as_deref()
        && let Some(var) = crate::config::get_merged_preset_pane_id_env(preset)
        && let Ok(val) = std::env::var(&var)
        && !val.is_empty()
    {
        ctx.insert("pane_id".into(), Value::String(val));
    }

    // Legacy fallback for launches that predate effective-preset propagation.
    if launched_preset.is_none() {
        let pane_id_vars: &[&str] = &[
            "WEZTERM_PANE",
            "TMUX_PANE",
            "KITTY_WINDOW_ID",
            "ZELLIJ_PANE_ID",
        ];
        for &var in pane_id_vars {
            if let Ok(val) = std::env::var(var)
                && !val.is_empty()
            {
                ctx.insert("pane_id".into(), Value::String(val));
                break;
            }
        }
    }

    // Read terminal_id from temp file written by parent's launch stdout capture.
    // This is the ID returned by `kitten @ launch` (or similar) and serves as
    // fallback for pane_id when the terminal env var isn't available.
    //
    // Race condition: parent writes this file after `kitten @ launch` returns
    // (~500ms after child starts), but we run within ~10-100ms of spawn.
    // Retry with backoff only when pane_id not already captured from env vars
    // (tmux/wezterm set env vars directly, no file needed).
    if let Some(process_id) = ctx.get("process_id").and_then(|v| v.as_str()) {
        let id_file = crate::paths::hcom_dir()
            .join(".tmp")
            .join("terminal_ids")
            .join(process_id);
        let needs_id = !ctx.contains_key("pane_id");
        let max_attempts: usize = if needs_id { 10 } else { 1 };
        let mut terminal_id_value = String::new();

        for attempt in 0..max_attempts {
            if let Ok(contents) = std::fs::read_to_string(&id_file) {
                let trimmed = contents.trim().to_string();
                if !trimmed.is_empty() {
                    terminal_id_value = trimmed;
                    break;
                }
            }
            if attempt + 1 < max_attempts {
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
        }

        if !terminal_id_value.is_empty() {
            ctx.insert(
                "terminal_id".into(),
                Value::String(terminal_id_value.clone()),
            );
            if !ctx.contains_key("pane_id") {
                ctx.insert("pane_id".into(), Value::String(terminal_id_value));
            }
        }
        // Don't delete the file here — capture_context in the SessionStart hook
        // reads it to persist terminal_id into DB launch_context. If we delete
        // early, the hook finds exists=false and terminal_id is lost from DB.
    }

    Value::Object(ctx).to_string()
}

/// A query the ConPTY sends its terminal at startup. In headless mode there is
/// no outer terminal to answer, so the reader replies on the child's behalf:
/// an unanswered cursor-position query hangs startup (#1), and an unanswered
/// DA1 stalls the bundled ConPTY for seconds.
#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum TerminalQuery {
    /// `ESC[6n`
    CursorPosition,
    /// `ESC[c` / `ESC[0c`
    PrimaryDeviceAttributes,
}

#[cfg_attr(not(windows), allow(dead_code))]
impl TerminalQuery {
    /// Deliberately narrow: only the bare queries match. A CPR *reply*
    /// (`ESC[<r>;<c>R`), a private DSR (`ESC[?6n`), a parameterless `ESC[n`,
    /// and secondary/tertiary DA (`ESC[>c`, `ESC[=c`) must not — we only
    /// answer what we can answer correctly.
    fn parse(seq: &[u8]) -> Option<Self> {
        match seq {
            b"\x1b[6n" => Some(Self::CursorPosition),
            b"\x1b[c" | b"\x1b[0c" => Some(Self::PrimaryDeviceAttributes),
            _ => None,
        }
    }

    /// The reply a headless reader sends: cursor at the origin, and the
    /// device attributes the inbox ConPTY reports for itself.
    pub(super) fn headless_reply(self) -> &'static [u8] {
        match self {
            Self::CursorPosition => b"\x1b[1;1R",
            Self::PrimaryDeviceAttributes => b"\x1b[?61;6;7;22;23;24;28;32;42c",
        }
    }
}

/// Rebuild a DEC private mode-set (`ESC[? … h|l`), dropping only the Win32-input
/// (`9001`) and focus-reporting (`1004`) parameters and keeping every other mode
/// (#15).
///
/// The previous whole-prefix match (`starts_with(b"\x1b[?9001")`) dropped or kept
/// the entire CSI, so `ESC[?9001;25h` lost mode 25 and `ESC[?25;9001h` leaked
/// 9001 to the outer terminal. Filtering per parameter fixes both. Returns an
/// empty `Vec` when every parameter was dropped (emit nothing).
#[cfg_attr(not(windows), allow(dead_code))]
pub(super) fn filter_dec_private_modes(seq: &[u8]) -> Vec<u8> {
    let final_byte = *seq.last().unwrap();
    let params = &seq[3..seq.len() - 1];
    let kept: Vec<&[u8]> = params
        .split(|&b| b == b';')
        .filter(|p| *p != b"9001" && *p != b"1004")
        .collect();
    if kept.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(seq.len());
    out.extend_from_slice(b"\x1b[?");
    for (i, p) in kept.iter().enumerate() {
        if i > 0 {
            out.push(b';');
        }
        out.extend_from_slice(p);
    }
    out.push(final_byte);
    out
}

/// Rewrites the child's DEC private-mode **sets** so the *outer* terminal is
/// never switched into Win32 input mode (`?9001`) or focus reporting (`?1004`),
/// and notices the [`TerminalQuery`]s a headless reader must answer.
///
/// A ConPTY wrapper sits between the child and the real terminal. If the child's
/// `ESC[?9001h` reaches the outer terminal, that terminal starts encoding its
/// input — including its automatic `ESC[6n` (cursor position) reply — as Win32
/// input records. The child, which only understands a plain `ESC[15;1R`, then
/// waits forever for a reply it can parse. Stripping those mode-sets keeps the
/// outer terminal in normal VT mode so the DSR reply round-trips correctly.
///
/// The parser is stateful so sequences split across reads are handled, and every
/// other byte (including all other escape sequences) passes through unchanged.
/// Queries are still passed through: in interactive mode the real terminal
/// must see them to answer; the headless reply is gated separately in win.rs.
///
/// Lives here (rather than in `win.rs`) so its correctness-critical parsing runs
/// under the host test gate; `win.rs` owns only the headless DSR-reply write.
#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Default)]
pub(super) struct OutputModeFilter {
    state: FilterState,
    buf: Vec<u8>,
    /// Queries seen, each with its offset in the `out` buffer of the `filter`
    /// call that completed it.
    queries: Vec<(TerminalQuery, usize)>,
    pending_utf8: u8,
    /// When true (title_mode `off`), the tool's own OSC 0/1/2 titles are passed
    /// through to the terminal instead of stripped. DSR/ground-state tracking is
    /// unaffected. Default false preserves the strip-and-override behavior.
    passthrough_titles: bool,
    /// When true, cursor-position queries are held back from the terminal for
    /// the reader to answer from the console (see `set_local_cursor_reports`).
    local_cursor_reports: bool,
}

#[derive(Default, PartialEq)]
enum FilterState {
    #[default]
    Ground,
    Esc,
    Csi,
    OscStart,
    OscDigit(u8),
    StringSeq {
        strip: bool,
        saw_esc: bool,
        discarded: usize,
    },
    SingleShift,
    Nf,
}

#[cfg_attr(not(windows), allow(dead_code))]
impl OutputModeFilter {
    /// Pass the tool's own OSC 0/1/2 titles through instead of stripping them
    /// (title_mode `off`). DSR/ground-state tracking is unaffected.
    pub(super) fn set_passthrough_titles(&mut self, passthrough: bool) {
        self.passthrough_titles = passthrough;
    }

    /// Hold cursor-position queries back from the terminal; the reader answers
    /// them at the offset `take_queries` reports. Needed when the relay reads
    /// its console as input records: the console host decodes a terminal's
    /// `ESC[<r>;<c>R` reply as an F3 keypress there.
    pub(super) fn set_local_cursor_reports(&mut self, local: bool) {
        self.local_cursor_reports = local;
    }

    pub(super) fn filter(&mut self, input: &[u8], out: &mut Vec<u8>) {
        let output_start = out.len();
        for &b in input {
            match self.state {
                FilterState::Ground => {
                    if b == 0x1b {
                        self.buf.clear();
                        self.buf.push(b);
                        self.state = FilterState::Esc;
                    } else {
                        out.push(b);
                    }
                }
                FilterState::Esc => {
                    self.buf.push(b);
                    match b {
                        b'[' => self.state = FilterState::Csi,
                        b']' => self.state = FilterState::OscStart,
                        b'P' | b'^' | b'_' | b'X' => {
                            out.extend_from_slice(&self.buf);
                            self.buf.clear();
                            self.state = FilterState::StringSeq {
                                strip: false,
                                saw_esc: false,
                                discarded: 0,
                            };
                        }
                        b'N' | b'O' => {
                            out.extend_from_slice(&self.buf);
                            self.buf.clear();
                            self.state = FilterState::SingleShift;
                        }
                        0x20..=0x2f => {
                            out.extend_from_slice(&self.buf);
                            self.buf.clear();
                            self.state = FilterState::Nf;
                        }
                        _ => {
                            // A complete two-byte escape: pass through untouched.
                            out.extend_from_slice(&self.buf);
                            self.buf.clear();
                            self.state = FilterState::Ground;
                        }
                    }
                }
                FilterState::Csi => {
                    self.buf.push(b);
                    if (0x40..=0x7e).contains(&b) {
                        // Completed CSI. Notice terminal queries (passed through
                        // so the real terminal answers, unless cursor reports
                        // are answered locally), and filter DEC private
                        // mode-sets per-parameter.
                        let query = TerminalQuery::parse(&self.buf);
                        if let Some(query) = query {
                            self.queries.push((query, out.len()));
                        }
                        if query == Some(TerminalQuery::CursorPosition) && self.local_cursor_reports
                        {
                            // Held back; the reader answers it at this offset.
                        } else if self.buf.starts_with(b"\x1b[?") && matches!(b, b'h' | b'l') {
                            out.extend_from_slice(&filter_dec_private_modes(&self.buf));
                        } else {
                            out.extend_from_slice(&self.buf);
                        }
                        self.buf.clear();
                        self.state = FilterState::Ground;
                    } else if self.buf.len() > 32 {
                        // Malformed/overlong — give up filtering, emit as-is.
                        // Combined mode-sets are short, so this never trips on a
                        // legitimate `?9001`/`?1004` sequence.
                        out.extend_from_slice(&self.buf);
                        self.buf.clear();
                        self.state = FilterState::Ground;
                    }
                }
                FilterState::OscStart => {
                    self.buf.push(b);
                    if matches!(b, b'0'..=b'2') {
                        self.state = FilterState::OscDigit(b);
                    } else {
                        // Not a title OSC. Emit its prefix immediately and keep
                        // tracking until BEL/ST so title writes cannot split it.
                        out.extend_from_slice(&self.buf);
                        self.buf.clear();
                        self.state = FilterState::StringSeq {
                            strip: false,
                            saw_esc: b == 0x1b,
                            discarded: 0,
                        };
                        if b == 0x07 {
                            self.state = FilterState::Ground;
                        }
                    }
                }
                FilterState::OscDigit(_digit) => {
                    self.buf.push(b);
                    if b == b';' {
                        // Confirmed OSC 0/1/2: discard the complete title
                        // (including a terminator that may arrive in a later
                        // read) — unless title_mode `off`, where we pass the
                        // tool's own title through untouched.
                        if self.passthrough_titles {
                            out.extend_from_slice(&self.buf);
                        }
                        self.buf.clear();
                        self.state = FilterState::StringSeq {
                            strip: !self.passthrough_titles,
                            saw_esc: false,
                            discarded: 0,
                        };
                    } else {
                        // Multi-digit/non-title OSC. Preserve it while tracking
                        // its boundary for safe insertion of hcom's title.
                        out.extend_from_slice(&self.buf);
                        self.buf.clear();
                        self.state = FilterState::StringSeq {
                            strip: false,
                            saw_esc: b == 0x1b,
                            discarded: 0,
                        };
                        if b == 0x07 {
                            self.state = FilterState::Ground;
                        }
                    }
                }
                FilterState::StringSeq {
                    strip,
                    saw_esc,
                    discarded,
                } => {
                    if !strip {
                        out.push(b);
                    }
                    if b == 0x07 || (saw_esc && b == b'\\') {
                        self.state = FilterState::Ground;
                    } else if strip && discarded >= 256 {
                        // Match the Unix title filter's fail-open bound: a
                        // malformed title must not swallow unbounded real output.
                        self.state = FilterState::Ground;
                    } else {
                        self.state = FilterState::StringSeq {
                            strip,
                            saw_esc: b == 0x1b,
                            discarded: discarded + usize::from(strip),
                        };
                    }
                }
                FilterState::SingleShift => {
                    out.push(b);
                    self.state = FilterState::Ground;
                }
                FilterState::Nf => {
                    out.push(b);
                    if (0x30..=0x7e).contains(&b) {
                        self.state = FilterState::Ground;
                    }
                }
            }
        }
        // If this read contained only a stripped title OSC, retain the previous
        // UTF-8 state: no real output arrived to complete the pending character.
        if out.len() > output_start {
            self.pending_utf8 = advance_pending_utf8(self.pending_utf8, &out[output_start..]);
        }
    }

    /// The queries seen since the last call, in order, each with its offset in
    /// the `out` buffer passed to `filter`. The reader uses them to reply on
    /// the child's behalf when headless or answering cursor reports locally.
    pub(super) fn take_queries(&mut self) -> Vec<(TerminalQuery, usize)> {
        std::mem::take(&mut self.queries)
    }

    /// True when an hcom title OSC can be appended without splitting a control
    /// sequence or a multi-byte UTF-8 character.
    pub(super) fn title_write_safe(&self) -> bool {
        self.state == FilterState::Ground && self.pending_utf8 == 0
    }
}

/// Advance the number of expected UTF-8 continuation bytes across arbitrary
/// read boundaries. Invalid input resets the guard and is otherwise untouched.
fn advance_pending_utf8(mut pending: u8, data: &[u8]) -> u8 {
    for &byte in data {
        if pending > 0 && byte & 0xc0 == 0x80 {
            pending -= 1;
            continue;
        }
        pending = if byte & 0xf8 == 0xf0 {
            3
        } else if byte & 0xf0 == 0xe0 {
            2
        } else if byte & 0xe0 == 0xc0 {
            1
        } else {
            0
        };
    }
    pending
}

#[cfg(test)]
mod tests {
    #[test]
    #[serial_test::serial]
    fn intentional_kill_is_not_a_launch_failure_even_after_row_deletion() {
        let (_dir, hcom_dir, _home, _guard) = crate::hooks::test_helpers::isolated_test_env();
        let mut db = HcomDb::open_at(&hcom_dir.join("test.db")).unwrap();
        db.save_instance_named(
            "luna",
            &serde_json::Map::from_iter([
                ("tool".into(), serde_json::json!("claude")),
                ("status".into(), serde_json::json!("inactive")),
                ("status_context".into(), serde_json::json!("exit:killed")),
                ("created_at".into(), serde_json::json!(1.0)),
            ]),
        )
        .unwrap();
        let active = Arc::new(AtomicBool::new(true));
        finalize_launch_failure_with_db(
            &mut db,
            "luna",
            Some("Startup screen"),
            &active,
            Duration::from_secs(1),
            143,
            true,
        );
        assert!(!active.load(Ordering::Acquire));
        assert_eq!(db.get_last_event_id(), 0);

        let cursor = db.get_last_event_id();
        db.log_event(
            "life",
            "luna",
            &serde_json::json!({"action": "stopped", "reason": "killed"}),
        )
        .unwrap();
        db.delete_instance("luna").unwrap();
        assert!(launch_was_killed(&db, "luna", Some(cursor)));
        // A new resume begins after the earlier incarnation's kill. Its
        // real missing-session error must still be reported.
        assert!(!launch_was_killed(
            &db,
            "luna",
            Some(db.get_last_event_id())
        ));
        assert!(!launch_was_killed(&db, "nova", Some(cursor)));
        assert!(!launch_was_killed(&db, "luna", None));
    }

    #[test]
    #[serial_test::serial]
    fn resume_after_kill_still_reports_its_own_failure() {
        // `hcom kill luna` then `hcom r luna`: the resume inherits luna's
        // message cursor, which predates the kill. That old kill must not
        // swallow the resumed tool's missing-session error.
        let (_dir, hcom_dir, _home, _guard) = crate::hooks::test_helpers::isolated_test_env();
        let mut db = HcomDb::open_at(&hcom_dir.join("test.db")).unwrap();
        let resume_cursor = db.get_last_event_id();
        db.log_event(
            "life",
            "luna",
            &serde_json::json!({"action": "stopped", "by": "cli", "reason": "killed"}),
        )
        .unwrap();
        let launch_start = db.get_last_event_id();
        db.save_instance_named(
            "luna",
            &serde_json::Map::from_iter([
                ("tool".into(), serde_json::json!("pi")),
                ("session_id".into(), serde_json::json!("never-saved")),
                ("status".into(), serde_json::json!("inactive")),
                ("status_context".into(), serde_json::json!("new")),
                ("created_at".into(), serde_json::json!(1.0)),
            ]),
        )
        .unwrap();

        const KEYS: [&str; 2] = ["HCOM_LAUNCH_EVENT_ID", "HCOM_LAUNCH_START_EVENT_ID"];
        let saved: Vec<_> = KEYS.iter().map(std::env::var_os).collect();
        unsafe {
            std::env::set_var(KEYS[0], resume_cursor.to_string());
            std::env::set_var(KEYS[1], launch_start.to_string());
        }
        let active = Arc::new(AtomicBool::new(true));
        finalize_launch_failure_with_db(
            &mut db,
            "luna",
            Some("No session found matching 'never-saved'"),
            &active,
            Duration::from_secs(1),
            1,
            true,
        );
        for (key, value) in KEYS.iter().zip(saved) {
            match value {
                Some(value) => unsafe { std::env::set_var(key, value) },
                None => unsafe { std::env::remove_var(key) },
            }
        }

        let detail: String = db
            .conn()
            .query_row(
                "SELECT json_extract(data, '$.detail') FROM events
                 WHERE instance = 'luna' AND json_extract(data, '$.action') = 'launch_failed'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(detail.contains(
            "PTY output:
No session found matching 'never-saved'"
        ));
    }

    #[test]
    #[serial_test::serial]
    fn rejected_resume_records_output_and_preserves_stopped_snapshot() {
        let (_dir, hcom_dir, _home, _guard) = crate::hooks::test_helpers::isolated_test_env();
        let mut db = HcomDb::open_at(&hcom_dir.join("test.db")).unwrap();
        db.save_instance_named(
            "luna",
            &serde_json::Map::from_iter([
                ("tool".into(), serde_json::json!("claude")),
                ("session_id".into(), serde_json::json!("rejected-session")),
                ("status".into(), serde_json::json!("inactive")),
                ("status_context".into(), serde_json::json!("new")),
                ("created_at".into(), serde_json::json!(1.0)),
            ]),
        )
        .unwrap();
        let process_id = std::env::var("HCOM_PROCESS_ID").unwrap_or_default();
        if !process_id.is_empty() {
            db.set_process_binding(&process_id, "rejected-session", "luna")
                .unwrap();
        }
        let active = Arc::new(AtomicBool::new(true));
        finalize_launch_failure_with_db(
            &mut db,
            "luna",
            Some("No conversation found"),
            &active,
            Duration::from_secs(1),
            1,
            true,
        );
        assert!(!active.load(Ordering::Acquire));
        assert!(db.get_instance_full("luna").unwrap().is_none());
        let events: Vec<String> = db
            .conn()
            .prepare(
                "SELECT data FROM events WHERE type = 'life' AND instance = 'luna' ORDER BY id",
            )
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        let events: Vec<serde_json::Value> = events
            .iter()
            .map(|data| serde_json::from_str(data).unwrap())
            .collect();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0]["action"], "launch_failed");
        assert_eq!(events[0]["reason"], "exited_before_ready");
        assert!(
            events[0]["detail"]
                .as_str()
                .unwrap()
                .contains("PTY output:\nNo conversation found")
        );
        assert_eq!(events[1]["action"], "stopped");
        assert_eq!(events[1]["snapshot"]["session_id"], "rejected-session");
        if !process_id.is_empty() {
            assert!(db.get_process_binding(&process_id).unwrap().is_none());
        }
    }

    #[test]
    #[serial_test::serial]
    fn early_crash_after_ready_is_a_launch_failure_but_quit_or_late_crash_is_not() {
        let (_dir, hcom_dir, _home, _guard) = crate::hooks::test_helpers::isolated_test_env();
        let mut db = HcomDb::open_at(&hcom_dir.join("test.db")).unwrap();
        let ready = Arc::new(AtomicBool::new(false));
        let failures = |db: &HcomDb| -> Vec<(String, String)> {
            db.conn()
                .prepare(
                    "SELECT json_extract(data, '$.reason'), json_extract(data, '$.detail')
                     FROM events WHERE json_extract(data, '$.action') = 'launch_failed'",
                )
                .unwrap()
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
                .unwrap()
                .map(Result::unwrap)
                .collect()
        };
        for (exit_code, secs) in [(130, 2), (1, 120)] {
            finalize_launch_failure_with_db(
                &mut db,
                "luna",
                Some("bye"),
                &ready,
                Duration::from_secs(secs),
                exit_code,
                true,
            );
        }
        assert!(failures(&db).is_empty());

        finalize_launch_failure_with_db(
            &mut db,
            "luna",
            Some("TypeError: zlib.createZstdDecompress is not a function"),
            &ready,
            Duration::from_secs(2),
            1,
            true,
        );
        let failures = failures(&db);
        assert_eq!(failures.len(), 1);
        assert_eq!(failures[0].0, "exited_after_ready");
        assert!(
            failures[0]
                .1
                .starts_with("crashed 2s after spawn, after ready (exit code 1)")
        );
        assert!(failures[0].1.contains("PTY output:\nTypeError: zlib"));
    }

    #[test]
    #[serial_test::serial]
    fn launch_exit_after_row_deleted_still_records_failure_but_ready_exit_does_not() {
        let (_dir, hcom_dir, _home, _guard) = crate::hooks::test_helpers::isolated_test_env();
        let mut db = HcomDb::open_at(&hcom_dir.join("test.db")).unwrap();
        let active = Arc::new(AtomicBool::new(true));
        finalize_launch_failure_with_db(
            &mut db,
            "luna",
            Some("Resume rejected"),
            &active,
            Duration::from_secs(1),
            1,
            true,
        );
        assert!(!active.load(Ordering::Acquire));
        let count: i64 = db.conn().query_row(
            "SELECT COUNT(*) FROM events WHERE instance = 'luna' AND json_extract(data, '$.action') = 'launch_failed'",
            [], |row| row.get(0)).unwrap();
        assert_eq!(count, 1);
        finalize_launch_failure_with_db(
            &mut db,
            "luna",
            Some("Normal exit"),
            &active,
            Duration::from_secs(2),
            0,
            true,
        );
        let count: i64 = db
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM events WHERE instance = 'luna'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 1);
    }

    #[test]
    fn startup_preview_escapes_controls_and_truncates() {
        assert_eq!(super::preview(b"\x1b[6n\x1b[m"), r"\x1b[6n\x1b[m");
        let long = vec![b'a'; 60];
        assert_eq!(super::preview(&long), format!("{}...", "a".repeat(48)));
    }

    use super::*;
    use crate::shared::status_icon;

    #[test]
    fn should_start_delivery_on_ready() {
        // Ready alone starts delivery even well before the timeout.
        assert!(should_start_delivery(
            true,
            Duration::from_millis(1),
            Duration::from_secs(10),
            false,
        ));
    }

    #[test]
    fn should_start_delivery_on_timeout() {
        // #8 regression: not ready, but elapsed exceeded the timeout → start.
        assert!(should_start_delivery(
            false,
            Duration::from_secs(11),
            Duration::from_secs(10),
            false,
        ));
    }

    #[test]
    fn should_start_delivery_on_shutdown() {
        // Shutting down forces a final start (child already exited) so init-time
        // registration and post-loop cleanup run, even if never ready and still
        // inside the timeout.
        assert!(should_start_delivery(
            false,
            Duration::from_millis(1),
            Duration::from_secs(10),
            true,
        ));
    }

    #[test]
    fn should_not_start_delivery_before_ready_or_timeout() {
        // #8 regression: not ready and still inside the timeout window while
        // running → must NOT start yet (the old reader could start too early).
        assert!(!should_start_delivery(
            false,
            Duration::from_secs(1),
            Duration::from_secs(10),
            false,
        ));
    }

    #[test]
    fn should_refresh_snapshot_only_after_throttle_elapsed() {
        let throttle = Duration::from_millis(100);
        // Fresh chunk right after a refresh: defer (mark dirty), don't re-render.
        assert!(!should_refresh_snapshot(Duration::from_millis(0), throttle));
        assert!(!should_refresh_snapshot(
            Duration::from_millis(99),
            throttle
        ));
        // At/after the throttle window: render now (leading edge).
        assert!(should_refresh_snapshot(
            Duration::from_millis(100),
            throttle
        ));
        assert!(should_refresh_snapshot(
            Duration::from_millis(250),
            throttle
        ));
    }

    #[test]
    fn terminal_query_matches_only_bare_queries() {
        use TerminalQuery::*;
        assert_eq!(TerminalQuery::parse(b"\x1b[6n"), Some(CursorPosition));
        assert_eq!(
            TerminalQuery::parse(b"\x1b[c"),
            Some(PrimaryDeviceAttributes)
        );
        assert_eq!(
            TerminalQuery::parse(b"\x1b[0c"),
            Some(PrimaryDeviceAttributes)
        );
        // Replies, private/bare DSR, and secondary/tertiary DA must not match.
        for seq in [
            &b"\x1b[6;1R"[..],
            b"\x1b[?6n",
            b"\x1b[n",
            b"\x1b[?62;22c",
            b"\x1b[>c",
            b"\x1b[=c",
        ] {
            assert_eq!(TerminalQuery::parse(seq), None);
        }
    }

    fn filter_modes(chunks: &[&[u8]]) -> Vec<u8> {
        let mut f = OutputModeFilter::default();
        let mut out = Vec::new();
        for c in chunks {
            f.filter(c, &mut out);
        }
        out
    }

    #[test]
    fn filter_dec_private_modes_drops_only_targeted_params() {
        // Whole-prefix regression (#15): a targeted param anywhere in the list
        // must be dropped without losing the others, in either order.
        assert_eq!(filter_dec_private_modes(b"\x1b[?9001;25h"), b"\x1b[?25h");
        assert_eq!(filter_dec_private_modes(b"\x1b[?25;9001h"), b"\x1b[?25h");
        assert_eq!(
            filter_dec_private_modes(b"\x1b[?1004;2004h"),
            b"\x1b[?2004h"
        );
        assert_eq!(filter_dec_private_modes(b"\x1b[?9001;1004h"), b"");
        assert_eq!(
            filter_dec_private_modes(b"\x1b[?9001;1004;25h"),
            b"\x1b[?25h"
        );
        assert_eq!(filter_dec_private_modes(b"\x1b[?25;9001l"), b"\x1b[?25l");
    }

    #[test]
    fn output_mode_filter_drops_win32_and_focus_mode_sets() {
        // ESC[?9001h ESC[?1004h "hi" ESC[6n — mode-sets dropped, DSR passes.
        let input = b"\x1b[?9001h\x1b[?1004h hi \x1b[6n";
        assert_eq!(filter_modes(&[input]), b" hi \x1b[6n");
    }

    #[test]
    fn output_mode_filter_passes_other_sequences_and_text() {
        let input = b"\x1b[31mred\x1b[0m\x1b[2J plain";
        assert_eq!(filter_modes(&[input]), input);
    }

    #[test]
    fn output_mode_filter_keeps_other_modes_in_a_combined_set() {
        // #15: mixed sets keep non-targeted modes and drop targeted ones,
        // regardless of parameter order.
        assert_eq!(filter_modes(&[b"\x1b[?9001;25h"]), b"\x1b[?25h");
        assert_eq!(filter_modes(&[b"\x1b[?25;9001h"]), b"\x1b[?25h");
        assert_eq!(filter_modes(&[b"\x1b[4h\x1b[?25h"]), b"\x1b[4h\x1b[?25h");
    }

    #[test]
    fn output_mode_filter_handles_sequence_split_across_reads() {
        // A combined set split mid-sequence still filters per-parameter.
        assert_eq!(filter_modes(&[b"\x1b[?25;90", b"01h"]), b"\x1b[?25h");
        // The pure Win32-input set split mid-sequence is still fully dropped.
        assert_eq!(filter_modes(&[b"\x1b[?90", b"01h", b"X"]), b"X");
    }

    #[test]
    fn output_mode_filter_drops_mode_reset_too() {
        assert_eq!(filter_modes(&[b"\x1b[?9001l\x1b[?1004lY"]), b"Y");
    }

    #[test]
    fn output_mode_filter_take_queries_is_one_shot_and_ordered() {
        let mut f = OutputModeFilter::default();
        let mut out = Vec::new();
        f.filter(b"\x1b[6n\x1b[", &mut out);
        f.filter(b"c", &mut out);
        // Queries pass through to the outer terminal...
        assert_eq!(out, b"\x1b[6n\x1b[c");
        // ...and are handed out once, in order, with their output offsets.
        assert_eq!(
            f.take_queries(),
            [
                (TerminalQuery::CursorPosition, 0),
                (TerminalQuery::PrimaryDeviceAttributes, 4)
            ]
        );
        assert!(f.take_queries().is_empty());
    }

    #[test]
    fn output_mode_filter_holds_back_cursor_queries_when_answering_locally() {
        let mut f = OutputModeFilter::default();
        f.set_local_cursor_reports(true);
        let mut out = Vec::new();
        f.filter(b"ab\x1b[6ncd\x1b[c", &mut out);
        // The cursor query is withheld at offset 2; DA1 still goes out.
        assert_eq!(out, b"abcd\x1b[c");
        assert_eq!(
            f.take_queries(),
            [
                (TerminalQuery::CursorPosition, 2),
                (TerminalQuery::PrimaryDeviceAttributes, 4)
            ]
        );
    }

    #[test]
    fn output_mode_filter_strips_title_osc_split_across_reads() {
        assert_eq!(
            filter_modes(&[b"before\x1b]2;Clau", b"de Code\x07after"]),
            b"beforeafter"
        );
        assert_eq!(
            filter_modes(&[b"\x1b", b"]1", b";icon\x1b", b"\\text"]),
            b"text"
        );
    }

    #[test]
    fn output_mode_filter_passthrough_keeps_tool_title() {
        // title_mode `off`: the tool's own OSC 0/2 title must reach the terminal
        // intact, including across a read split, while DSR tracking still works.
        let mut f = OutputModeFilter::default();
        f.set_passthrough_titles(true);
        let mut out = Vec::new();
        f.filter(b"before\x1b]2;Clau", &mut out);
        f.filter(b"de Code\x07after", &mut out);
        assert_eq!(out, b"before\x1b]2;Claude Code\x07after".to_vec());
    }

    #[test]
    fn output_mode_filter_preserves_non_title_osc_and_tracks_its_boundary() {
        let chunks: &[&[u8]] = &[b"\x1b]8;;https://exam", b"ple.test\x1b\\link"];
        assert_eq!(filter_modes(chunks), chunks.concat());

        let mut f = OutputModeFilter::default();
        let mut out = Vec::new();
        f.filter(chunks[0], &mut out);
        assert!(!f.title_write_safe());
        f.filter(chunks[1], &mut out);
        assert!(f.title_write_safe());
    }

    #[test]
    fn output_mode_filter_defers_title_across_split_utf8() {
        let mut f = OutputModeFilter::default();
        let mut out = Vec::new();
        f.filter(&[0xe2], &mut out);
        assert!(!f.title_write_safe());
        f.filter(&[0x94], &mut out);
        assert!(!f.title_write_safe());
        f.filter(&[0x80], &mut out);
        assert!(f.title_write_safe());
        assert_eq!(out, "─".as_bytes());
    }

    #[test]
    fn output_mode_filter_title_only_read_preserves_pending_utf8() {
        let mut f = OutputModeFilter::default();
        let mut out = Vec::new();
        f.filter(&[0xe2, 0x94], &mut out);
        assert!(!f.title_write_safe());
        f.filter(b"\x1b]2;Claude Code\x07", &mut out);
        assert!(!f.title_write_safe());
        f.filter(&[0x80], &mut out);
        assert!(f.title_write_safe());
    }

    #[test]
    fn output_mode_filter_tracks_other_split_escape_boundaries() {
        let mut f = OutputModeFilter::default();
        let mut out = Vec::new();

        f.filter(b"\x1bPpayload", &mut out);
        assert!(!f.title_write_safe());
        f.filter(b"\x1b\\", &mut out);
        assert!(f.title_write_safe());

        f.filter(b"\x1bN", &mut out);
        assert!(!f.title_write_safe());
        f.filter(b"x", &mut out);
        assert!(f.title_write_safe());

        f.filter(b"\x1b(", &mut out);
        assert!(!f.title_write_safe());
        f.filter(b"B", &mut out);
        assert!(f.title_write_safe());

        assert_eq!(out, b"\x1bPpayload\x1b\\\x1bNx\x1b(B");
    }

    #[test]
    #[serial]
    fn session_title_mode_is_off_inside_herdr() {
        // SAFETY: tests are #[serial].
        unsafe { std::env::set_var("HERDR_ENV", "1") };
        let mode = session_title_mode();
        unsafe { std::env::remove_var("HERDR_ENV") };
        assert_eq!(mode, crate::shared::TitleMode::Off);
    }

    #[test]
    fn build_title_escape_label_mode_formats_osc_1_and_2() {
        use crate::shared::TitleMode;
        // Label mode keeps the [tool] tag; assert exact OSC framing.
        let esc = build_title_escape("alpha", "listening", "claude", TitleMode::Label, None);
        let icon = status_icon("listening");
        let title = format!("{} alpha [claude]", icon);
        assert_eq!(esc, format!("\x1b]1;{}\x07\x1b]2;{}\x07", title, title));
        assert!(esc.starts_with("\x1b]1;"));
        assert!(esc.contains("\x07\x1b]2;"));
        assert!(esc.ends_with('\x07'));
    }

    #[test]
    fn build_title_escape_uses_status_icon() {
        use crate::shared::TitleMode;
        // Different statuses must change the embedded icon.
        let listening = build_title_escape("a", "listening", "claude", TitleMode::Label, None);
        let blocked = build_title_escape("a", "blocked", "claude", TitleMode::Label, None);
        assert_ne!(listening, blocked);
    }

    #[test]
    fn build_title_escape_combined_appends_child_and_drops_tool() {
        use crate::shared::TitleMode;
        // Combined mode: `{icon} name - {child}`, no `[tool]` tag.
        let icon = status_icon("active");
        let esc = build_title_escape(
            "luna",
            "active",
            "codex",
            TitleMode::Combined,
            Some("⠋ Working"),
        );
        let title = format!("{} luna - ⠋ Working", icon);
        assert_eq!(esc, format!("\x1b]1;{}\x07\x1b]2;{}\x07", title, title));
        assert!(!esc.contains("[codex]"), "combined mode drops the tool tag");
    }

    #[test]
    fn build_title_escape_combined_without_child_is_icon_name() {
        use crate::shared::TitleMode;
        // No child title → just `{icon} name`, no dangling separator, no tag.
        let icon = status_icon("active");
        let esc = build_title_escape("luna", "active", "codex", TitleMode::Combined, None);
        let title = format!("{} luna", icon);
        assert_eq!(esc, format!("\x1b]1;{}\x07\x1b]2;{}\x07", title, title));
    }

    #[test]
    fn note_user_keystroke_cursor_is_noop_and_returns_false() {
        let target = PtyTarget::AdhocCommand("cursor".to_string());
        let state = Arc::new(RwLock::new(ScreenState {
            approval: true,
            ..ScreenState::default()
        }));
        let calls = std::cell::Cell::new(0);
        let publish = |_a: bool| calls.set(calls.get() + 1);
        // cursor name: must not clear approval, must not publish, returns false.
        let cleared = note_user_keystroke(&target, &state, &publish);
        assert!(!cleared);
        assert!(state.read().unwrap().approval, "cursor approval untouched");
        assert_eq!(calls.get(), 0, "cursor keystroke must not publish");
    }

    #[test]
    fn claude_gate_submits_only_a_lone_leftover_wake() {
        // Observed: Claude put a blocked bare `<hcom>` back into its
        // box, and the gate guarded it as a draft ("prompt_has_text") while
        // messages queued. From the screen through the published state to the
        // gate: the lone trigger is submitted, anything else is protected.
        let patterns: Vec<String> = Tool::Claude
            .ready_patterns()
            .iter()
            .map(|p| p.to_string())
            .collect();
        let config = crate::delivery::ToolConfig::claude();
        let border = "\u{2500}".repeat(80);
        let gate_for = |rows: &[&str]| {
            let mut screen = ScreenTracker::new_with_instance(24, 80, &patterns, None);
            let mut frame = format!("\x1b[2J\x1b[H{border}\r\n");
            for row in rows {
                frame.push_str(&format!("{row}\r\n"));
            }
            frame.push_str(&format!("{border}\r\n  \u{23F8} manual mode on\r\n"));
            screen.process(frame.as_bytes());
            let state = Arc::new(RwLock::new(ScreenState::default()));
            let launch = Arc::new(AtomicBool::new(false));
            let target = PtyTarget::Known(Tool::Claude);
            update_delivery_state(&state, &screen, &target, &launch, &|_| {});
            {
                let mut s = state.write().unwrap();
                s.last_user_input = Instant::now() - Duration::from_secs(30);
            }
            let delivery = crate::delivery::DeliveryState {
                screen: state,
                grok_acp: None,
                launch_phase_active: launch,
                inject_port: 0,
                user_activity_cooldown_ms: 3000,
            };
            let gate = crate::delivery::evaluate_gate(&config, &delivery, true);
            (gate.safe, gate.reason, gate.submits_leftover())
        };
        assert_eq!(
            gate_for(&["\u{276F} <hcom>"]),
            (true, "leftover_wake", true)
        );
        assert_eq!(gate_for(&["\u{276F} "]), (true, "ok", false));
        for rows in [
            &["\u{276F} <hcom> hi"][..],
            &["\u{276F} <hcom>", "  second line of a draft"],
        ] {
            assert_eq!(
                gate_for(rows),
                (false, "prompt_has_text", false),
                "{rows:?}"
            );
        }
    }

    #[test]
    fn codex_gate_submits_only_a_lone_leftover_wake() {
        let config = crate::delivery::ToolConfig::codex();
        let patterns: Vec<String> = Tool::Codex
            .ready_patterns()
            .iter()
            .map(|p| p.to_string())
            .collect();
        let gate_for = |composer: &str| {
            let mut screen = ScreenTracker::new_with_instance(24, 80, &patterns, None);
            // An earlier submitted wake above the live composer must not count.
            let frame = format!(
                "\x1b[2J\x1b[H\u{203A} <hcom>\r\n\r\n\u{2022} Understood.\r\n\r\n\
                 {composer}\r\n\r\n  GPT-6 Luna medium \u{b7} ~/work\r\n"
            );
            screen.process(frame.as_bytes());
            let state = Arc::new(RwLock::new(ScreenState::default()));
            let launch = Arc::new(AtomicBool::new(false));
            let target = PtyTarget::Known(Tool::Codex);
            update_delivery_state(&state, &screen, &target, &launch, &|_| {});
            state.write().unwrap().last_user_input = Instant::now() - Duration::from_secs(30);
            let delivery = crate::delivery::DeliveryState {
                screen: state,
                grok_acp: None,
                launch_phase_active: launch,
                inject_port: 0,
                user_activity_cooldown_ms: 3000,
            };
            let gate = crate::delivery::evaluate_gate(&config, &delivery, true);
            (gate.reason, gate.submits_leftover())
        };
        assert_eq!(gate_for("\u{203A} <hcom>"), ("leftover_wake", true));
        assert_eq!(
            gate_for("\u{203A} \x1b[2mAsk Codex to do anything\x1b[0m"),
            ("ok", false)
        );
        for draft in [
            "\u{203A} <hcom> hi",
            "\u{203A} <hcom>\r\n  second line of a draft",
        ] {
            assert_eq!(gate_for(draft), ("prompt_has_text", false), "{draft:?}");
        }
    }

    #[test]
    fn approval_clears_while_output_keeps_churning() {
        // Codex's /voice meters redraw continuously, so output is never quiet.
        // An answered approval must still clear once the scrape stays negative.
        let target = PtyTarget::Known(Tool::Codex);
        let mut screen = ScreenTracker::new_with_instance(24, 100, &[], None);
        let state = Arc::new(RwLock::new(ScreenState::default()));
        let launch = Arc::new(AtomicBool::new(false));
        let edges = std::cell::RefCell::new(Vec::new());
        let publish = |a: bool| edges.borrow_mut().push(a);
        let dialog = "\x1b[2J\x1b[H\u{203a} 1. Yes, proceed (y)\r\n  2. No (esc)\r\n\r\n  Press enter to confirm or esc to cancel\r\n";
        let idle = |screen: &mut ScreenTracker, level: char| {
            screen.process(
                format!(
                    "\x1b[2J\x1b[H voice \u{25cc} muted\r\n   mic {level}{level}{level}\r\n\r\n\u{203a} Ask Codex to do anything\r\n\r\n  ? for shortcuts\r\n"
                )
                .as_bytes(),
            )
        };
        let backdate = |state: &Arc<RwLock<ScreenState>>| {
            let mut s = state.write().unwrap();
            s.approval_scrape_negative_since =
                Some(Instant::now() - Duration::from_millis(APPROVAL_SCRAPE_CLEAR_MS));
        };

        screen.process(dialog.as_bytes());
        update_delivery_state(&state, &screen, &target, &launch, &publish);
        assert!(state.read().unwrap().approval);

        // A negative frame alone may be a partial redraw.
        idle(&mut screen, '\u{2581}');
        update_delivery_state(&state, &screen, &target, &launch, &publish);
        assert!(state.read().unwrap().approval);

        // The dialog coming back restarts the wait.
        backdate(&state);
        screen.process(dialog.as_bytes());
        update_delivery_state(&state, &screen, &target, &launch, &publish);
        assert!(
            state
                .read()
                .unwrap()
                .approval_scrape_negative_since
                .is_none()
        );
        idle(&mut screen, '\u{2582}');
        update_delivery_state(&state, &screen, &target, &launch, &publish);
        assert!(state.read().unwrap().approval);

        // Negative for the full wait while the meters still churn: clear.
        backdate(&state);
        idle(&mut screen, '\u{2583}');
        assert!(!screen.is_output_stable(APPROVAL_SCRAPE_CLEAR_MS));
        update_delivery_state(&state, &screen, &target, &launch, &publish);
        assert!(!state.read().unwrap().approval);
        assert_eq!(*edges.borrow(), vec![true, false]);
    }

    #[test]
    fn codex_input_preserves_approval_until_screen_clears() {
        let target = PtyTarget::Known(Tool::Codex);
        let state = Arc::new(RwLock::new(ScreenState {
            approval: true,
            approval_scrape_latched: true,
            ..ScreenState::default()
        }));
        let publish = |_a: bool| panic!("input must not publish an approval edge");
        for _ in 0..3 {
            assert!(!note_user_keystroke(&target, &state, &publish));
            assert!(!clear_injected_approval_state(&target, &state, &publish));
            assert!(state.read().unwrap().approval);
            assert!(state.read().unwrap().approval_scrape_latched);
        }
    }

    #[test]
    fn note_user_keystroke_clears_approval_for_non_cursor() {
        let target = PtyTarget::Known(Tool::Claude);
        let state = Arc::new(RwLock::new(ScreenState {
            approval: true,
            ..ScreenState::default()
        }));
        let calls = std::cell::Cell::new(0);
        let publish = |a: bool| {
            assert!(!a, "keystroke publishes the cleared (false) edge");
            calls.set(calls.get() + 1);
        };
        let cleared = note_user_keystroke(&target, &state, &publish);
        assert!(cleared, "a standing approval was cleared");
        assert!(!state.read().unwrap().approval, "approval cleared");
        assert_eq!(calls.get(), 1, "cleared edge published once");
    }

    #[test]
    fn note_user_keystroke_no_publish_when_not_blocked() {
        let target = PtyTarget::Known(Tool::Claude);
        let state = Arc::new(RwLock::new(ScreenState::default())); // approval=false
        let calls = std::cell::Cell::new(0);
        let publish = |_a: bool| calls.set(calls.get() + 1);
        // No approval was showing, so nothing is cleared and the Windows caller
        // must not request a tracker-clear (which would wipe the scrape buffer).
        let cleared = note_user_keystroke(&target, &state, &publish);
        assert!(
            !cleared,
            "no standing approval means no tracker clear requested"
        );
        assert_eq!(calls.get(), 0, "no edge to publish when already clear");
    }

    #[test]
    fn clear_injected_approval_state_cursor_returns_false() {
        let target = PtyTarget::AdhocCommand("cursor".to_string());
        let state = Arc::new(RwLock::new(ScreenState {
            approval: true,
            ..ScreenState::default()
        }));
        let publish = |_a: bool| panic!("cursor must not publish");
        assert!(!clear_injected_approval_state(&target, &state, &publish));
        assert!(state.read().unwrap().approval, "cursor approval untouched");
    }

    #[test]
    fn clear_injected_approval_state_clears_when_blocked() {
        let target = PtyTarget::Known(Tool::Claude);
        let state = Arc::new(RwLock::new(ScreenState {
            approval: true,
            ..ScreenState::default()
        }));
        let calls = std::cell::Cell::new(0);
        let publish = |a: bool| {
            assert!(!a);
            calls.set(calls.get() + 1);
        };
        assert!(clear_injected_approval_state(&target, &state, &publish));
        assert!(!state.read().unwrap().approval);
        assert_eq!(calls.get(), 1);
    }

    #[test]
    fn clear_injected_approval_state_noop_when_not_blocked() {
        let target = PtyTarget::Known(Tool::Claude);
        let state = Arc::new(RwLock::new(ScreenState::default()));
        let publish = |_a: bool| panic!("must not publish when nothing to clear");
        assert!(!clear_injected_approval_state(&target, &state, &publish));
    }

    // build_early_launch_context is portable (env::var/fs::read_to_string/thread::sleep
    // all work identically on Windows), so these run on every platform rather than
    // being Unix-only. Each test clears the env vars it touches before asserting so a
    // panic can't leak state into later tests; #[serial] additionally prevents these
    // from interleaving with each other.
    use serial_test::serial;

    fn clear_launch_context_env() {
        // SAFETY: tests are #[serial].
        unsafe {
            std::env::remove_var("HCOM_PROCESS_ID");
            std::env::remove_var("KITTY_LISTEN_ON");
            std::env::remove_var("WEZTERM_PANE");
            std::env::remove_var("TMUX_PANE");
            std::env::remove_var("KITTY_WINDOW_ID");
            std::env::remove_var("ZELLIJ_PANE_ID");
            std::env::remove_var("HCOM_LAUNCHED_PRESET");
            std::env::remove_var("HERDR_PANE_ID");
        }
    }

    #[test]
    #[serial]
    fn build_early_launch_context_empty_when_no_env_vars_set() {
        clear_launch_context_env();
        let json = build_early_launch_context();
        clear_launch_context_env();
        assert_eq!(json, "{}");
    }

    #[test]
    #[serial]
    fn build_early_launch_context_captures_kitty_listen_on() {
        clear_launch_context_env();
        // SAFETY: test is #[serial].
        unsafe {
            std::env::set_var("KITTY_LISTEN_ON", "unix:/tmp/kitty.sock");
        }
        let json = build_early_launch_context();
        clear_launch_context_env();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed["kitty_listen_on"], "unix:/tmp/kitty.sock");
        assert!(parsed.get("pane_id").is_none());
    }

    #[test]
    #[serial]
    fn build_early_launch_context_prefers_first_pane_id_var_in_priority_order() {
        clear_launch_context_env();
        // SAFETY: test is #[serial].
        unsafe {
            std::env::set_var("WEZTERM_PANE", "wezterm-pane");
            std::env::set_var("TMUX_PANE", "tmux-pane");
        }
        let json = build_early_launch_context();
        clear_launch_context_env();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed["pane_id"], "wezterm-pane");
    }

    #[test]
    #[serial]
    fn build_early_launch_context_ignores_multiplexer_only_vars_when_absent() {
        // TMUX_PANE/ZELLIJ_PANE_ID never being set on Windows must degrade to
        // simply absent fields, not an error — same as on Unix outside a
        // multiplexer. This is the "no platform branching needed" behavior.
        clear_launch_context_env();
        // SAFETY: test is #[serial].
        unsafe {
            std::env::set_var("KITTY_WINDOW_ID", "kitty-window-1");
        }
        let json = build_early_launch_context();
        clear_launch_context_env();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed["pane_id"], "kitty-window-1");
    }

    #[test]
    #[serial]
    fn build_early_launch_context_preset_pane_id_env_wins_over_generic_vars() {
        clear_launch_context_env();
        // SAFETY: test is #[serial].
        unsafe {
            std::env::set_var("HCOM_LAUNCHED_PRESET", "herdr");
            std::env::set_var("HERDR_PANE_ID", "w2:p1A");
            std::env::set_var("WEZTERM_PANE", "0");
        }
        let json = build_early_launch_context();
        clear_launch_context_env();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed["pane_id"], "w2:p1A");
    }

    #[test]
    #[serial]
    fn build_early_launch_context_known_preset_rejects_foreign_fallback() {
        clear_launch_context_env();
        // SAFETY: test is #[serial].
        unsafe {
            std::env::set_var("HCOM_LAUNCHED_PRESET", "herdr");
            std::env::set_var("WEZTERM_PANE", "4");
        }
        let json = build_early_launch_context();
        clear_launch_context_env();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert!(parsed.get("pane_id").is_none());
    }

    #[test]
    fn injected_text_counts_as_typing_but_a_wake_does_not() {
        let old = Instant::now() - Duration::from_secs(30);
        let marks = |text: &str| {
            let state = Arc::new(RwLock::new(ScreenState {
                last_user_input: old,
                ..Default::default()
            }));
            note_injected_text(&state, text);
            state.read().unwrap().last_user_input != old
        };
        assert!(marks("a draft"));
        for own in ["<hcom>", "<hcom>luna → nova: hi</hcom>", "\r", "\x1b"] {
            assert!(!marks(own), "{own:?}");
        }
    }
}
