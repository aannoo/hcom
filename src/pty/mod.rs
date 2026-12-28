//! PTY wrapper module - spawns child process with terminal emulation
//!
//! Components:
//! - Proxy: Main PTY loop with I/O forwarding
//! - Terminal: Raw mode and signal handling
//! - Screen: vt100-based screen tracking
//! - Inject: TCP injection server
//! - Delivery: Notify-driven message delivery (integrated)

#[cfg(windows)]
mod conpty;
mod console_input;
#[cfg(unix)]
mod forward;
pub(crate) mod inject;
#[cfg(unix)]
mod program_resume;
pub mod screen;
#[cfg(any(unix, windows))]
mod shared;
#[cfg(windows)]
mod stdout_queue;
#[cfg(unix)]
mod term_modes;
#[cfg(unix)]
mod terminal;
#[cfg(windows)]
mod trace;
mod vt_compat;
#[cfg(windows)]
mod win;

#[cfg(windows)]
pub use win::Proxy;

#[cfg(unix)]
use anyhow::{Context, Result, bail};
#[cfg(unix)]
use nix::errno::Errno;
#[cfg(unix)]
use nix::fcntl::{FcntlArg, OFlag, fcntl};
#[cfg(unix)]
use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
#[cfg(unix)]
use nix::pty::openpty;
#[cfg(unix)]
use nix::sys::signal::{Signal, kill};
#[cfg(unix)]
use nix::unistd::{Pid, pipe, read, write};
#[cfg(unix)]
use std::io;
#[cfg(unix)]
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
#[cfg(unix)]
use std::os::unix::process::CommandExt;
#[cfg(unix)]
use std::process::{Child, Command, ExitStatus};
#[cfg(unix)]
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU16, Ordering};
#[cfg(unix)]
use std::sync::{Arc, RwLock};
use std::time::Duration;
#[cfg(unix)]
use std::time::Instant;

#[cfg(unix)]
use forward::{ChildInput, InputOrigin, PendingWrite, QUEUE_LIMIT, TerminalOutput, WRITE_BATCH};
#[cfg(unix)]
use inject::InjectServer;
#[cfg(unix)]
use screen::ScreenTracker;
#[cfg(unix)]
use term_modes::TerminalModes;
#[cfg(unix)]
use terminal::TerminalGuard;

#[cfg(unix)]
use crate::delivery::ScreenState;
use crate::tool::Tool;

/// Identity of the process wrapped by the PTY.
///
/// Arbitrary commands are supported for diagnostics and tests, but they must
/// remain explicitly ad-hoc rather than inheriting a known integration's
/// behavior when their command name does not parse as a [`Tool`].
#[derive(Clone, Debug)]
pub enum PtyTarget {
    Known(Tool),
    AdhocCommand(String),
}

impl PtyTarget {
    pub fn name(&self) -> &str {
        match self {
            Self::Known(tool) => tool.as_str(),
            Self::AdhocCommand(command) => command,
        }
    }

    pub(super) fn known_tool(&self) -> Option<Tool> {
        match self {
            Self::Known(tool) => Some(*tool),
            Self::AdhocCommand(_) => None,
        }
    }

    pub(super) fn delivery_tool(&self) -> Tool {
        match self {
            Self::Known(tool) => *tool,
            Self::AdhocCommand(_) => Tool::Adhoc,
        }
    }

    pub(super) fn delivery_start_timeout(&self) -> Duration {
        Duration::from_secs(self.delivery_tool().spec().pty.delivery_start_timeout_secs)
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    pub(super) fn console_input(&self) -> crate::integration_spec::ConsoleInput {
        self.delivery_tool().spec().pty.console_input
    }
}

/// Tracks what type of incomplete escape sequence is pending on stdout.
/// Used to defer title writes until the sequence completes across read boundaries.
#[derive(Clone, Copy, PartialEq, Debug)]
#[cfg(unix)]
enum PendingEscape {
    None,
    /// Incomplete CSI (ESC [) — complete when final byte (0x40-0x7E) appears
    Csi,
    /// Incomplete string sequence (OSC 3+, DCS, PM, APC) — complete when BEL (0x07)
    /// or ST (ESC \) appears. Title OSCs (0/1/2) are stripped by TitleOscFilter.
    StringSeq,
    /// Incomplete single-shift (SS2 `ESC N` / SS3 `ESC O`) — consumes exactly one
    /// following byte; complete as soon as any byte follows.
    SingleShift,
    /// Incomplete nF escape (`ESC` + intermediate bytes 0x20-0x2F, e.g. charset
    /// designation `ESC ( B`) — complete when a final byte 0x30-0x7E appears.
    NfSeq,
}

/// Check if it's safe to write title OSC to stdout.
///
/// The title OSC (1/2) is appended right after this iteration's coalesced PTY
/// write, on the same single-threaded stdout (the delivery thread never writes
/// stdout). OSC 1/2 set only window-title metadata — they don't touch the grid
/// or cursor — so interleaving them *between complete sequences* mid-frame is
/// safe. The only corruption risk is splitting an *incomplete* sequence, which
/// these two guards rule out:
/// - `pending_utf8` — no incomplete UTF-8 multi-byte sequence
/// - `pending_escape` — buffer doesn't end inside an incomplete escape sequence
///   (CSI, OSC/DCS/PM/APC string, single-shift, or nF) — see [`has_pending_escape`]
///
/// We deliberately do *not* gate on "no PTY output this iteration": a
/// continuously-rendering TUI (e.g. pi during a turn) never yields a quiet
/// iteration, which starved status-icon title updates entirely.
#[inline]
#[cfg(unix)]
fn title_write_safe(pending_utf8: u8, pending_escape: PendingEscape) -> bool {
    pending_utf8 == 0 && pending_escape == PendingEscape::None
}

/// Detect the submit edge from input text snapshots.
///
/// The prompt can briefly become undetectable while a TUI redraws, so treat
/// non-empty -> None the same as non-empty -> empty. That preserves the
/// cooldown across a Some("text") -> None -> Some("") transition.
#[cfg(any(unix, windows))]
fn prompt_submit_observed(
    previous_input_text: Option<&str>,
    current_input_text: Option<&str>,
) -> bool {
    let had_text = previous_input_text.is_some_and(|text| !text.is_empty());
    let has_text_now = current_input_text.is_some_and(|text| !text.is_empty());
    had_text && !has_text_now
}

/// Strip terminal focus in/out events (`CSI I` = `1b 5b 49`, `CSI O` = `1b 5b 4f`)
/// from a forwarded stdin chunk. Returns `None` when there is nothing to strip,
/// so the common keystroke path does not allocate.
///
/// GitHub Copilot CLI enables focus reporting (DECSET 1004) and *pauses draining
/// its stdin on focus-out*. hcom drives copilot purely by injection, so once the
/// pane is blurred that pause silently stalls message delivery until the user
/// refocuses — and only a real terminal focus-in resumes it (an injected `CSI I`
/// does not, because while paused copilot isn't reading stdin at all). Hiding
/// focus events keeps copilot in its always-reading state, exactly like a pane
/// that was never focused. Scoped to copilot at the call site.
///
/// Terminals emit these 3-byte events atomically, so a sequence split across
/// reads is not tracked — it would pass through and cause at most one transient
/// pause, self-corrected by the next focus event.
#[cfg(unix)]
fn strip_focus_events(buf: &[u8]) -> Option<Vec<u8>> {
    if !buf.contains(&0x1b) {
        return None;
    }
    let mut found = false;
    let mut out = Vec::with_capacity(buf.len());
    let mut i = 0;
    while i < buf.len() {
        if buf[i] == 0x1b
            && i + 2 < buf.len()
            && buf[i + 1] == b'['
            && matches!(buf[i + 2], b'I' | b'O')
        {
            found = true;
            i += 3;
            continue;
        }
        out.push(buf[i]);
        i += 1;
    }
    found.then_some(out)
}

/// Check if data ends inside an incomplete escape sequence.
///
/// Scans backwards for the last ESC (0x1b) and checks whether the escape
/// sequence that starts there has a valid terminator. Returns the type of
/// pending escape for cross-chunk continuation tracking. Handles:
/// - CSI (`ESC [` ... final byte 0x40-0x7E)
/// - OSC (`ESC ]` ... BEL or ST)
/// - DCS/PM/APC (`ESC P`/`ESC ^`/`ESC _` ... ST)
///
/// Note: The TitleOscFilter eats ESC bytes it's tracking (SawEsc state),
/// so those never appear in the filtered output. This function only sees
/// ESC bytes that the filter passed through (non-title sequences).
#[inline]
#[cfg(unix)]
fn has_pending_escape(data: &[u8]) -> PendingEscape {
    if data.is_empty() {
        return PendingEscape::None;
    }

    // Scan backwards for the last ESC
    let mut esc_pos = None;
    for i in (0..data.len()).rev() {
        if data[i] == 0x1b {
            esc_pos = Some(i);
            break;
        }
    }

    let esc_pos = match esc_pos {
        Some(pos) => pos,
        None => return PendingEscape::None,
    };

    let after = &data[esc_pos + 1..];
    if after.is_empty() {
        // ESC at end — TitleOscFilter should have eaten this, but be safe
        return PendingEscape::Csi;
    }

    match after[0] {
        b'[' => {
            // CSI: complete when a final byte (0x40-0x7E) appears after params
            for &b in &after[1..] {
                if (0x40..=0x7E).contains(&b) {
                    return PendingEscape::None;
                }
            }
            PendingEscape::Csi
        }
        b']' => {
            // OSC: complete when BEL (0x07) or ST (ESC \) appears
            // TitleOscFilter strips OSC 0/1/2; this catches OSC 8+ (hyperlinks etc.)
            let content = &after[1..];
            let mut i = 0;
            while i < content.len() {
                if content[i] == 0x07 {
                    return PendingEscape::None;
                }
                if content[i] == 0x1b && i + 1 < content.len() && content[i + 1] == b'\\' {
                    return PendingEscape::None;
                }
                i += 1;
            }
            PendingEscape::StringSeq
        }
        b'P' | b'^' | b'_' | b'X' => {
            // DCS / PM / APC / SOS: terminated by ST (ESC \)
            let content = &after[1..];
            let mut i = 0;
            while i < content.len() {
                if content[i] == 0x1b && i + 1 < content.len() && content[i + 1] == b'\\' {
                    return PendingEscape::None;
                }
                i += 1;
            }
            PendingEscape::StringSeq
        }
        b'N' | b'O' => {
            // SS2 / SS3 single-shift: consume exactly one following byte
            if after.len() >= 2 {
                PendingEscape::None
            } else {
                PendingEscape::SingleShift
            }
        }
        0x20..=0x2F => {
            // nF escape (e.g. charset designation `ESC ( B`, `ESC # 8`):
            // ESC, one or more intermediate bytes 0x20-0x2F, then a final 0x30-0x7E.
            for &b in after {
                if !(0x20..=0x2F).contains(&b) {
                    // Final byte (or an aborting control) — sequence resolved
                    return PendingEscape::None;
                }
            }
            PendingEscape::NfSeq
        }
        _ => {
            // Simple 2-byte escape (ESC + final byte 0x30-0x7E) — always complete
            PendingEscape::None
        }
    }
}

/// Resolve pending escape state when a continuation chunk has no ESC byte.
///
/// When the previous read left an incomplete escape and the current chunk
/// has no new ESC, check whether a type-appropriate terminator appears:
/// - CSI: any byte in 0x40-0x7E (the final byte)
/// - StringSeq: BEL (0x07) — ST (ESC \) requires ESC, handled by caller
/// - SingleShift: any single byte completes the shift
/// - NfSeq: a final byte 0x30-0x7E
#[inline]
#[cfg(unix)]
fn resolve_pending_escape(pending: PendingEscape, data: &[u8]) -> PendingEscape {
    match pending {
        PendingEscape::None => PendingEscape::None,
        PendingEscape::Csi => {
            if data.iter().any(|&b| (0x40..=0x7E).contains(&b)) {
                PendingEscape::None
            } else {
                PendingEscape::Csi
            }
        }
        PendingEscape::StringSeq => {
            if data.contains(&0x07) {
                PendingEscape::None
            } else {
                PendingEscape::StringSeq
            }
        }
        PendingEscape::SingleShift => {
            // Any single following byte completes the shift.
            if data.is_empty() {
                PendingEscape::SingleShift
            } else {
                PendingEscape::None
            }
        }
        PendingEscape::NfSeq => {
            // Complete once a final byte (0x30-0x7E) appears.
            if data.iter().any(|&b| (0x30..=0x7E).contains(&b)) {
                PendingEscape::None
            } else {
                PendingEscape::NfSeq
            }
        }
    }
}

/// Check if buffer ends with an incomplete UTF-8 multi-byte sequence.
/// Returns the number of continuation bytes still expected (0-3).
///
/// This is used to defer writing our title OSC until the UTF-8 sequence completes,
/// preventing corruption when PTY reads split multi-byte characters.
///
/// UTF-8 encoding:
/// - 1-byte: 0xxxxxxx (0x00-0x7F) - complete
/// - 2-byte: 110xxxxx 10xxxxxx (starts 0xC0-0xDF)
/// - 3-byte: 1110xxxx 10xxxxxx 10xxxxxx (starts 0xE0-0xEF)
/// - 4-byte: 11110xxx 10xxxxxx 10xxxxxx 10xxxxxx (starts 0xF0-0xF7)
#[inline]
#[cfg(unix)]
fn pending_utf8_bytes(data: &[u8]) -> u8 {
    if data.is_empty() {
        return 0;
    }

    // Check last 1-3 bytes for incomplete multi-byte sequence start
    // Work backwards from end to find potential incomplete sequence
    let len = data.len();

    // Check if we're in the middle of a multi-byte sequence
    // by looking for a leading byte without all its continuation bytes

    // Check last byte first
    let last = data[len - 1];

    // If last byte is ASCII (< 0x80), we're complete
    if last < 0x80 {
        return 0;
    }

    // If last byte is a continuation byte (10xxxxxx), check if sequence is complete
    // by scanning backwards for the leading byte
    if (last & 0xC0) == 0x80 {
        // Count how many continuation bytes we have at the end
        let mut cont_count = 1;
        let mut pos = len - 2;
        while pos < len && (data[pos] & 0xC0) == 0x80 {
            cont_count += 1;
            if pos == 0 {
                break;
            }
            pos = pos.wrapping_sub(1);
        }

        // Find the leading byte
        if pos < len && (data[pos] & 0xC0) != 0x80 {
            let lead = data[pos];
            let expected = if (lead & 0xF8) == 0xF0 {
                3 // 4-byte sequence
            } else if (lead & 0xF0) == 0xE0 {
                2 // 3-byte sequence
            } else if (lead & 0xE0) == 0xC0 {
                1 // 2-byte sequence
            } else {
                0 // Invalid or ASCII
            };

            if cont_count < expected {
                return (expected - cont_count) as u8;
            }
        }
        return 0; // Sequence complete or invalid
    }

    // Last byte is a leading byte - check which type
    if (last & 0xF8) == 0xF0 {
        return 3; // 4-byte sequence, needs 3 more
    } else if (last & 0xF0) == 0xE0 {
        return 2; // 3-byte sequence, needs 2 more
    } else if (last & 0xE0) == 0xC0 {
        return 1; // 2-byte sequence, needs 1 more
    }

    0 // Complete or invalid
}

/// Stateful title OSC filter — strips OSC 0/1/2 (title/icon) sequences even when
/// split across read() boundaries.
///
/// Different from the old TitleEscapeFilter (removed c6bc73c2) which buffered entire
/// OSC sequences including real output to replace them inline (caused timing delays).
/// This filter only DISCARDS title bytes — real output passes through immediately.
/// Max 3 prefix bytes (ESC, ], digit) held at buffer boundary for one poll cycle.
#[derive(Clone, Copy, PartialEq)]
#[cfg(unix)]
enum TitleFilterState {
    Pass,
    SawEsc,
    SawBracket,
    /// Saw ESC ] followed by 0, 1, or 2. Waiting for ; to confirm title.
    SawDigit(u8),
    /// Inside title content. Discarding until BEL (0x07) or ST (ESC \).
    InTitle,
    /// Inside title, saw ESC. Check next byte for \ (ST terminator).
    InTitleSawEsc,
}

#[cfg(unix)]
struct TitleOscFilter {
    state: TitleFilterState,
    discard_count: usize,
}

#[cfg(unix)]
impl TitleOscFilter {
    fn new() -> Self {
        Self {
            state: TitleFilterState::Pass,
            discard_count: 0,
        }
    }

    /// Filter data, stripping title OSC sequences. Returns (filtered_output, had_title).
    #[inline]
    fn filter(&mut self, data: &[u8]) -> (Vec<u8>, bool) {
        let mut result = Vec::with_capacity(data.len());
        let mut found_title = false;

        for &byte in data {
            match self.state {
                TitleFilterState::Pass => {
                    if byte == 0x1b {
                        self.state = TitleFilterState::SawEsc;
                    } else {
                        result.push(byte);
                    }
                }
                TitleFilterState::SawEsc => {
                    if byte == b']' {
                        self.state = TitleFilterState::SawBracket;
                    } else {
                        result.push(0x1b);
                        result.push(byte);
                        self.state = TitleFilterState::Pass;
                    }
                }
                TitleFilterState::SawBracket => {
                    if byte == b'0' || byte == b'1' || byte == b'2' {
                        self.state = TitleFilterState::SawDigit(byte);
                    } else {
                        result.push(0x1b);
                        result.push(b']');
                        result.push(byte);
                        self.state = TitleFilterState::Pass;
                    }
                }
                TitleFilterState::SawDigit(digit) => {
                    if byte == b';' {
                        // Confirmed title OSC — discard until terminator
                        self.state = TitleFilterState::InTitle;
                        self.discard_count = 0;
                        found_title = true;
                    } else {
                        // Multi-digit OSC number (10, 11, etc.) or malformed — pass through
                        result.push(0x1b);
                        result.push(b']');
                        result.push(digit);
                        result.push(byte);
                        self.state = TitleFilterState::Pass;
                    }
                }
                TitleFilterState::InTitle => {
                    self.discard_count += 1;
                    if byte == 0x07 {
                        self.state = TitleFilterState::Pass;
                    } else if byte == 0x1b {
                        self.state = TitleFilterState::InTitleSawEsc;
                    } else if self.discard_count > 256 {
                        // Safety: abort on absurdly long unterminated sequence
                        self.state = TitleFilterState::Pass;
                    }
                }
                TitleFilterState::InTitleSawEsc => {
                    self.discard_count += 1;
                    if byte == b'\\' {
                        // ST terminator (ESC \)
                        self.state = TitleFilterState::Pass;
                    } else {
                        self.state = TitleFilterState::InTitle;
                    }
                }
            }
        }

        (result, found_title)
    }

    /// Flush held prefix bytes on EOF/exit.
    fn flush(&self) -> Vec<u8> {
        match self.state {
            TitleFilterState::SawEsc => vec![0x1b],
            TitleFilterState::SawBracket => vec![0x1b, b']'],
            TitleFilterState::SawDigit(d) => vec![0x1b, b']', d],
            _ => Vec::new(),
        }
    }
}

// Signal flags (set by signal handlers, checked in main loop)
#[cfg(unix)]
static SIGWINCH_RECEIVED: AtomicBool = AtomicBool::new(false);
#[cfg(unix)]
static SIGINT_RECEIVED: AtomicBool = AtomicBool::new(false);
#[cfg(unix)]
static SIGTERM_RECEIVED: AtomicBool = AtomicBool::new(false);
#[cfg(unix)]
static SIGHUP_RECEIVED: AtomicBool = AtomicBool::new(false);
/// Write end of the proxy loop's wake pipe, or -1. A flag alone is missed for a
/// whole poll timeout (10s) when the signal lands between the loop's flag check
/// and its poll, or on another thread; a byte in the pipe ends the poll.
#[cfg(unix)]
static SIGNAL_WAKE_FD: AtomicI32 = AtomicI32::new(-1);

/// Set `flag` and wake the proxy loop. Runs in signal handlers, so only
/// async-signal-safe calls, and errno is left as the interrupted code had it.
#[cfg(unix)]
fn raise(flag: &AtomicBool) {
    flag.store(true, Ordering::Release);
    let fd = SIGNAL_WAKE_FD.load(Ordering::Acquire);
    if fd >= 0 {
        let errno = Errno::last_raw();
        // A full pipe (EAGAIN) means a wake is already pending.
        unsafe { libc::write(fd, [1u8].as_ptr().cast(), 1) };
        Errno::set_raw(errno);
    }
}

// Exit reason flag lives in `delivery` so the delivery loop compiles without
// the PTY wrapper; the proxy sets it here.
#[cfg(unix)]
use crate::delivery::EXIT_WAS_KILLED;

#[cfg(unix)]
pub extern "C" fn handle_sigwinch(_: libc::c_int) {
    raise(&SIGWINCH_RECEIVED);
}

#[cfg(unix)]
pub extern "C" fn handle_sigint(_: libc::c_int) {
    raise(&SIGINT_RECEIVED);
}

#[cfg(unix)]
pub extern "C" fn handle_sigterm(_: libc::c_int) {
    raise(&SIGTERM_RECEIVED);
}

#[cfg(unix)]
extern "C" fn handle_sighup(_: libc::c_int) {
    raise(&SIGHUP_RECEIVED);
}

/// Configuration for the PTY proxy
pub struct ProxyConfig {
    /// Markers that the tool is ready (e.g. "? for shortcuts"); any one matches
    pub ready_patterns: Vec<String>,
    /// Instance name for logging and database tracking
    pub instance_name: Option<String>,
    /// Known integration or explicit ad-hoc command.
    pub target: PtyTarget,
    /// Extra environment variables to set in the child process
    pub env_vars: Vec<(String, String)>,
    pub grok_acp: Option<crate::delivery::grok::Launch>,
}

impl Default for ProxyConfig {
    fn default() -> Self {
        Self {
            ready_patterns: Tool::Claude
                .ready_patterns()
                .iter()
                .map(|p| p.to_string())
                .collect(),
            instance_name: None,
            target: PtyTarget::Known(Tool::Claude),
            env_vars: vec![],
            grok_acp: None,
        }
    }
}

/// Tells when everything an exited child wrote has been read, for a terminal
/// that a process it started still holds open, so that EOF never comes.
#[cfg(unix)]
#[derive(Default)]
struct LeftoverOutput {
    last_read: Option<Instant>,
    /// Reading stopped because the terminal can't keep up: silence since then
    /// means nothing.
    last_paused: Option<Instant>,
    read_after_exit: usize,
}

#[cfg(unix)]
impl LeftoverOutput {
    const SILENCE: Duration = Duration::from_secs(2);
    /// For a process that keeps printing.
    const LIMIT: Duration = Duration::from_secs(10);
    /// More than a PTY buffers, so the child's own output came before it.
    const LIMIT_BYTES: usize = WRITE_BATCH;

    fn read(&mut self, bytes: usize, child_exited: bool) {
        self.last_read = Some(Instant::now());
        if child_exited {
            self.read_after_exit += bytes;
        }
    }

    fn not_reading(&mut self) {
        self.last_paused = Some(Instant::now());
    }

    fn is_all_in(&self, child_exited_at: Instant, nothing_to_read: bool) -> bool {
        let reading_since = self
            .last_paused
            .map_or(child_exited_at, |at| at.max(child_exited_at));
        let silent_since = self
            .last_read
            .map_or(reading_since, |at| at.max(reading_since));
        self.read_after_exit >= Self::LIMIT_BYTES
            || nothing_to_read
                && (silent_since.elapsed() >= Self::SILENCE
                    || reading_since.elapsed() >= Self::LIMIT)
    }
}

/// PTY proxy that manages the child process and I/O forwarding
#[cfg(unix)]
pub struct Proxy {
    config: ProxyConfig,
    pty_master: OwnedFd,
    child: Child,
    terminal_guard: TerminalGuard,
    screen: ScreenTracker,
    inject_server: InjectServer,
    last_user_input: Instant,
    /// Shared delivery state (for delivery thread)
    delivery_state: Arc<RwLock<ScreenState>>,
    /// True while launch outcome is still Pending. Cleared by the delivery
    /// loop once it observes a terminal outcome so this proxy can stop
    /// computing launch-only signals (e.g. `visible_tail`).
    launch_phase_active: Arc<AtomicBool>,
    /// Running flag for delivery thread
    running: Arc<AtomicBool>,
    /// Last resize time for debouncing (fix #3)
    last_resize: Option<Instant>,
    /// The terminal changed size and the child hasn't been told yet.
    resize_pending: bool,
    /// Delivery thread handle (for cleanup on drop)
    delivery_handle: Option<std::thread::JoinHandle<()>>,
    /// Notify port for waking delivery thread on shutdown
    notify_port: Arc<AtomicU16>,
    /// Current instance name (shared with delivery thread, updated on rebind)
    current_name: Arc<RwLock<String>>,
    /// Current status (shared with delivery thread, updated on status change)
    current_status: Arc<RwLock<String>>,
    /// Read side used to interrupt the proxy poll when title state changes or a
    /// signal arrives.
    title_notify_read: OwnedFd,
    /// Write side shared with the delivery thread's title wake callback.
    title_notify_write: Arc<OwnedFd>,
    /// Startup timeline, measured from the child's spawn.
    startup_trace: shared::StartupTrace,
}

#[cfg(unix)]
impl Proxy {
    /// Spawn a new PTY process
    pub fn spawn(command: &str, args: &[&str], config: ProxyConfig) -> Result<Self> {
        let winsize = terminal::get_terminal_size()?;
        let pty = openpty(&winsize, None).context("openpty failed")?;

        // Setup raw mode and signal handlers
        let terminal_guard = TerminalGuard::new()?;
        terminal::setup_signal_handlers()?;

        // Spawn child process
        let spawn_started = Instant::now();
        let slave_fd = pty.slave.as_raw_fd();
        let master_fd = pty.master.as_raw_fd();

        // SAFETY: pre_exec closure runs in the child process after fork() but before exec().
        // All operations are async-signal-safe (setsid, ioctl, dup2, close).
        // slave_fd and master_fd are i32 (Copy), captured by value before the OwnedFds are moved.
        let mut child = unsafe {
            Command::new(command)
                .args(args)
                .envs(
                    config
                        .env_vars
                        .iter()
                        .map(|(k, v)| (k.as_str(), v.as_str())),
                )
                .env_remove(program_resume::TOKEN_ENV)
                .pre_exec(move || {
                    // Create new session
                    if libc::setsid() == -1 {
                        return Err(io::Error::last_os_error());
                    }
                    // Set controlling terminal
                    #[cfg(target_os = "linux")]
                    let tiocsctty = libc::TIOCSCTTY;
                    #[cfg(target_os = "android")]
                    let tiocsctty = libc::TIOCSCTTY as libc::c_int;
                    #[cfg(not(any(target_os = "linux", target_os = "android")))]
                    let tiocsctty = libc::TIOCSCTTY as libc::c_ulong;
                    if libc::ioctl(slave_fd, tiocsctty, 0) == -1 {
                        return Err(io::Error::last_os_error());
                    }
                    // Redirect stdio to slave
                    if libc::dup2(slave_fd, 0) == -1 {
                        return Err(io::Error::last_os_error());
                    }
                    if libc::dup2(slave_fd, 1) == -1 {
                        return Err(io::Error::last_os_error());
                    }
                    if libc::dup2(slave_fd, 2) == -1 {
                        return Err(io::Error::last_os_error());
                    }
                    // Close slave fd if it's not stdio
                    if slave_fd > 2 {
                        libc::close(slave_fd);
                    }
                    // Close master fd — child should only have the slave side.
                    // Without this, the child holds a ref to the PTY master,
                    // preventing proper SIGHUP delivery on PTY teardown.
                    libc::close(master_fd);
                    Ok(())
                })
                .spawn()
                .context("spawn failed")?
        };
        let child_pid = child.id();
        let child_identity = crate::sys::process::identity(child_pid);
        let spawned_at = Instant::now();
        shared::log_spawned(
            config.instance_name.as_deref(),
            Some(child_pid),
            spawned_at.duration_since(spawn_started),
            command,
        );
        let startup_trace = shared::StartupTrace::new(spawned_at, config.instance_name.as_deref());

        // Write PID and launch context to database for hcom kill
        if let Some(ref instance_name) = config.instance_name {
            let persist_result = (|| -> Result<()> {
                let db = crate::db::HcomDb::open()?;
                // Our unreaped child can't have been recycled, so a missing identity
                // (unobservable on this platform) just means no reuse protection.
                db.update_instance_pid_with_identity(
                    instance_name,
                    child_pid,
                    child_identity.as_deref(),
                )?;

                // Capture minimal launch context early so kill can close the terminal pane.
                // The start hook may later overwrite with richer context (git_branch, tty, env).
                let _ =
                    db.store_launch_context(instance_name, &shared::build_early_launch_context());
                Ok(())
            })();
            if let Err(error) = persist_result {
                // The child is still unreaped, so its PID (and the process group it
                // leads after setsid) can't have been reused yet.
                let _ = crate::sys::process::kill_group(child_pid);
                let _ = child.kill();
                let _ = child.wait();
                return Err(error.context("failed to persist PTY process"));
            }
        }

        // Close slave in parent
        drop(pty.slave);

        // Set master to non-blocking
        set_nonblocking(&pty.master)?;

        // Create screen tracker (with instance name for debug logging)
        let screen = ScreenTracker::new_with_instance(
            winsize.ws_row,
            winsize.ws_col,
            &config.ready_patterns,
            config.instance_name.as_deref(),
        );

        // Start injection server (port is registered to DB by delivery thread)
        let inject_server = InjectServer::new()?;

        // Initialize shared state for terminal title (updated by delivery thread).
        // Query tag from DB to show full display name (tag-name) from the start.
        let initial_display_name = {
            let base = config.instance_name.clone().unwrap_or_default();
            if base.is_empty() {
                base
            } else if let Ok(db) = crate::db::HcomDb::open() {
                match db.get_instance_tag(&base) {
                    Some(tag) => format!("{}-{}", tag, base),
                    None => base,
                }
            } else {
                base
            }
        };
        let current_name = Arc::new(RwLock::new(initial_display_name));
        let current_status = Arc::new(RwLock::new("listening".to_string()));
        let (title_notify_read, title_notify_write) = pipe().context("title notify pipe failed")?;
        set_nonblocking(&title_notify_read)?;
        set_nonblocking(&title_notify_write)?;
        SIGNAL_WAKE_FD.store(title_notify_write.as_raw_fd(), Ordering::Release);

        Ok(Self {
            config,
            pty_master: pty.master,
            child,
            terminal_guard,
            screen,
            inject_server,
            last_user_input: Instant::now(),
            delivery_state: Arc::new(RwLock::new(ScreenState::default())),
            launch_phase_active: Arc::new(AtomicBool::new(true)),
            running: Arc::new(AtomicBool::new(true)),
            last_resize: None,
            resize_pending: false,
            delivery_handle: None,
            notify_port: Arc::new(AtomicU16::new(0)),
            current_name,
            current_status,
            title_notify_read,
            title_notify_write: Arc::new(title_notify_write),
            startup_trace,
        })
    }

    /// Run the PTY proxy main loop
    pub fn run(&mut self) -> Result<i32> {
        let stdin_fd = io::stdin();
        let stdout_fd = io::stdout();
        let output_writer = TerminalOutput::new(stdout_fd.as_fd())?;
        let mut terminal_output = PendingWrite::default();
        let mut child_input = ChildInput::default();
        let mut output_eof = false;
        let mut child_exited_at: Option<Instant> = None;
        let mut leftover_output = LeftoverOutput::default();

        // Check if stdout is a TTY before writing escape sequences
        let stdout_is_tty = unsafe { libc::isatty(libc::STDOUT_FILENO) == 1 };
        let mut resume = stdout_is_tty
            .then(program_resume::ResumeReporter::from_env)
            .flatten();
        let launch_parent = self
            .terminal_guard
            .took_foreground()
            .then(nix::unistd::getppid);

        let mut buf = [0u8; 65536];
        let mut ready_signaled = false;
        let mut delivery_started = false;
        let startup_time = Instant::now();

        // Track last written title to detect changes (delivery thread updates Arcs)
        let mut last_written_name = String::new();
        let mut last_written_status = String::new();
        // Terminal-title behavior. Read once — a session's config doesn't change
        // under it. In `Off` we neither strip the tool's titles nor write our own;
        // in `Combined` we append the tool's live title (read from `self.screen`,
        // which this thread owns — no extra Arc needed).
        let title_mode = shared::session_title_mode();
        let title_enabled = title_mode != crate::shared::TitleMode::Off;
        let mut last_written_child = String::new();

        // Track incomplete UTF-8 sequences to defer title writes.
        // When PTY output ends with partial multi-byte character, writing our title OSC
        // would corrupt the UTF-8 stream. We defer until sequence completes or timeout.
        let mut pending_utf8: u8 = 0;

        // Track incomplete escape sequences across reads to defer title writes.
        // Typed by escape kind so continuation chunks check the correct terminator.
        let mut pending_escape = PendingEscape::None;

        // Stateful title OSC filter — strips tool's title sequences across read boundaries
        let mut title_filter = TitleOscFilter::new();

        // Modes the child switched on in the terminal, undone when it's gone.
        let mut terminal_modes = TerminalModes::default();
        let mut terminal_gone = false;

        // Whether to include stdin in the poll set. Set to false when stdin is a non-TTY
        // that reaches EOF (e.g. /dev/null in headless mode), to avoid busy-waiting.
        let mut poll_stdin = true;

        // Whether to skip the inject listener in the next poll iteration.
        // On macOS, a non-blocking TcpListener can keep reporting POLLIN via poll()
        // after accept() drains the queue (kqueue quirk). When accept() returns
        // WouldBlock, we exclude the listener from the next poll call so poll()
        // can block on master_fd instead of spinning. It is re-included the
        // iteration after, so at most one poll cycle of latency for new connections.
        let mut listener_backoff = false;

        // Start delivery after the integration's explicit fallback timeout if
        // its ready pattern is hidden or never appears. Ad-hoc commands use the
        // explicit Adhoc PTY profile rather than inheriting a known tool's value.
        let delivery_start_timeout = self.config.target.delivery_start_timeout();

        loop {
            // Handle signals
            self.resize_pending |= SIGWINCH_RECEIVED.swap(false, Ordering::AcqRel);
            if self.resize_pending && self.resize_wait().is_zero() {
                self.forward_winsize();
            }
            if SIGINT_RECEIVED.swap(false, Ordering::AcqRel) {
                self.forward_signal(Signal::SIGINT);
            }
            if SIGTERM_RECEIVED.swap(false, Ordering::AcqRel) {
                self.forward_signal(Signal::SIGTERM);
                EXIT_WAS_KILLED.store(true, Ordering::Release);
                break;
            }
            if SIGHUP_RECEIVED.swap(false, Ordering::AcqRel) {
                // Terminal closed - break to trigger cleanup (Drop runs)
                // Don't forward SIGHUP to child - it will get its own when terminal closes
                EXIT_WAS_KILLED.store(true, Ordering::Release);
                terminal_gone = true;
                break;
            }
            // Out of the job's process group, a signal to the job (`kill %1`,
            // `timeout`) reaches the launch script but not us. Its death
            // reparents us: go with it.
            if launch_parent.is_some_and(|parent| nix::unistd::getppid() != parent) {
                EXIT_WAS_KILLED.store(true, Ordering::Release);
                break;
            }

            // Runtime debug toggle and periodic dump. Both rate-limit themselves
            // to 5s; they run every iteration so an agent that never goes quiet
            // (poll never times out) still picks up `hcom term debug on`.
            self.screen.check_debug_flag();
            self.screen.check_periodic_dump(
                self.config.target.name(),
                self.inject_server.port(),
                "Periodic dump (main loop)",
            );

            if child_exited_at.is_none() && self.child.try_wait()?.is_some() {
                child_exited_at = Some(Instant::now());
            }
            let child_exited = child_exited_at.is_some();
            if output_writer.pump(&mut terminal_output).is_err() {
                terminal_gone = true;
                break; // Terminal closed: preserve the existing cleanup path.
            }
            if output_eof && terminal_output.is_empty() && output_writer.len() == 0 {
                break;
            }

            // Collect raw fds for polling (avoid holding borrows)
            let master_raw = self.pty_master.as_raw_fd();
            let stdin_raw = stdin_fd.as_raw_fd();
            let inject_listener_raw = self.inject_server.listener_raw_fd();

            // Build poll fds from raw values
            let master_fd = unsafe { BorrowedFd::borrow_raw(master_raw) };
            let stdin_borrowed = unsafe { BorrowedFd::borrow_raw(stdin_raw) };
            let inject_listener_fd = unsafe { BorrowedFd::borrow_raw(inject_listener_raw) };

            // Stop reading child output under terminal backpressure, while still
            // servicing input, screen requests, signals, and pending writes.
            let mut master_events = PollFlags::empty();
            if !output_eof {
                if terminal_output.len() + output_writer.len() < QUEUE_LIMIT {
                    master_events |= PollFlags::POLLIN;
                } else {
                    leftover_output.not_reading();
                }
            }
            if !child_exited && !child_input.is_empty() {
                master_events |= PollFlags::POLLOUT;
            }
            let mut poll_fds = Vec::new();
            let master_idx = if master_events.is_empty() {
                None
            } else {
                poll_fds.push(PollFd::new(master_fd, master_events));
                Some(0)
            };

            // Only include stdin in poll set while we're actively polling it.
            // When stdin is a non-TTY (e.g. /dev/null in headless mode), we stop
            // polling it to avoid busy-waiting — but we must fully remove it from
            // the poll set, not just pass empty events, because some platforms
            // (macOS) may still return immediately for a readable fd even with
            // events=0.
            let stdin_idx = if poll_stdin && !child_exited && child_input.len() < QUEUE_LIMIT {
                let idx = poll_fds.len();
                poll_fds.push(PollFd::new(stdin_borrowed, PollFlags::POLLIN));
                Some(idx)
            } else {
                None
            };
            let output_notify_idx = poll_fds.len();
            poll_fds.push(PollFd::new(output_writer.wake_fd(), PollFlags::POLLIN));

            let title_notify_idx = poll_fds.len();
            poll_fds.push(PollFd::new(
                self.title_notify_read.as_fd(),
                PollFlags::POLLIN,
            ));

            // Include the inject listener unless we're in backoff (macOS spurious POLLIN).
            // Reset backoff here so it applies for exactly one iteration.
            let include_listener = !listener_backoff;
            listener_backoff = false;
            let inject_listener_idx: Option<usize> = if include_listener {
                let idx = poll_fds.len();
                poll_fds.push(PollFd::new(inject_listener_fd, PollFlags::POLLIN));
                Some(idx)
            } else {
                None
            };

            // Add inject client fds
            let client_fds = self
                .inject_server
                .pollable_clients(QUEUE_LIMIT.saturating_sub(child_input.len()));
            let clients_base = poll_fds.len();
            for (_, raw_fd) in &client_fds {
                let fd = unsafe { BorrowedFd::borrow_raw(*raw_fd) };
                poll_fds.push(PollFd::new(fd, PollFlags::POLLIN));
            }

            // Poll timeout: 5s when debug enabled (for periodic dumps), otherwise block
            // Delivery thread has its own timing via notify.wait(), doesn't need fast polling here
            let mut poll_timeout = if self.screen.debug_enabled() {
                5000u16 // 5s for debug periodic dumps
            } else {
                10000u16 // 10s, allows runtime debug flag check
            };
            // Notice a dead launch script within a second (see `launch_parent`).
            if launch_parent.is_some() {
                poll_timeout = poll_timeout.min(1000);
            }
            // During a one-iteration listener backoff (macOS spurious POLLIN workaround)
            // the inject listener is excluded from the poll set. Cap the timeout short
            // so an inject connection arriving while we're backed off doesn't wait the
            // full 10s for the listener to re-enter the poll set on the next iteration.
            if !include_listener {
                poll_timeout = poll_timeout.min(100u16);
            }
            // A tool that draws a screen without its ready pattern and then goes
            // quiet (a trust dialog, a footer variant) would otherwise only reach
            // the delivery-start fallback on the next 10s poll timeout.
            if !delivery_started {
                poll_timeout = poll_timeout.min(delivery_start_poll_ms(
                    delivery_start_timeout,
                    startup_time.elapsed(),
                ));
            }
            if child_exited {
                poll_timeout = poll_timeout.min(100);
            }
            if self.resize_pending {
                // Rounded up, so the wait is over when poll returns.
                poll_timeout = poll_timeout.min(self.resize_wait().as_millis() as u16 + 1);
            }
            // A latched approval clears on a timer (`APPROVAL_SCRAPE_CLEAR_MS`),
            // and once the dialog is gone the tool may go quiet. Wake to
            // re-evaluate instead of holding delivery until the next 10s timeout.
            if self
                .delivery_state
                .read()
                .is_ok_and(|s| s.approval_scrape_latched)
            {
                poll_timeout = poll_timeout.min(crate::delivery::APPROVAL_SCRAPE_CLEAR_MS as u16);
            }
            match poll(&mut poll_fds, PollTimeout::from(poll_timeout)) {
                Ok(0) => {
                    if !ready_signaled {
                        self.startup_trace.check_not_ready();
                    }
                    // Timeout - still update delivery state for time-based checks
                    if ready_signaled {
                        shared::update_delivery_state(
                            &self.delivery_state,
                            &self.screen,
                            &self.config.target,
                            &self.launch_phase_active,
                            &|a| self.publish_approval(a),
                        );
                    }
                    // Start delivery thread on timeout if startup_time exceeded
                    // (child may produce no output after initial render, so the
                    // child-output path at line ~621 may never run)
                    if !delivery_started && startup_time.elapsed() > delivery_start_timeout {
                        self.screen.dump_screen(
                            self.config.target.name(),
                            self.inject_server.port(),
                            "Starting delivery thread (poll timeout)",
                        );
                        match shared::start_delivery_thread(
                            self.config.instance_name.as_deref(),
                            self.running.clone(),
                            self.delivery_state.clone(),
                            self.launch_phase_active.clone(),
                            self.inject_server.addr(),
                            self.config.target.clone(),
                            self.notify_port.clone(),
                            self.current_name.clone(),
                            self.current_status.clone(),
                            Some(title_wake_callback(self.title_notify_write.clone())),
                            self.config.grok_acp.clone(),
                        )? {
                            shared::DeliveryStart::Started(h) => {
                                self.delivery_handle = Some(h);
                            }
                            shared::DeliveryStart::Disabled => {}
                            shared::DeliveryStart::Pending(_h, _init_rx) => {
                                // Preserve the Unix behavior a delivery-init
                                // timeout has always had here: abort the session.
                                bail!("delivery start timed out");
                            }
                        }
                        delivery_started = true;
                    }
                    // Fall through to title write — timeout means no PTY output, safe to write.
                }
                Ok(_) => {}
                Err(Errno::EINTR) => {
                    // Interrupted - still update delivery state
                    if ready_signaled {
                        shared::update_delivery_state(
                            &self.delivery_state,
                            &self.screen,
                            &self.config.target,
                            &self.launch_phase_active,
                            &|a| self.publish_approval(a),
                        );
                    }
                    continue;
                }
                Err(e) => {
                    bail!("poll failed: {}", e)
                }
            }

            // Handle PTY output — drain all available data before writing to stdout.
            // TUI tools (Ink) emit full render frames in single write() calls, but the
            // kernel PTY buffer (~4KB on macOS) splits them across reads. Writing each
            // read individually makes the terminal render partial frames (flicker).
            // Draining coalesces the fragments into one write.
            if poll_fds[output_notify_idx]
                .revents()
                .is_some_and(|events| events.contains(PollFlags::POLLIN))
                && output_writer.pump(&mut terminal_output).is_err()
            {
                terminal_gone = true;
                break;
            }
            if let Some(idx) = master_idx
                && let Some(revents) = poll_fds[idx].revents()
            {
                if revents.contains(PollFlags::POLLOUT) {
                    for origin in child_input.flush(&self.pty_master)? {
                        match origin {
                            InputOrigin::User => {
                                if !matches!(self.config.target.name(), "cursor" | "codex") {
                                    self.screen.clear_approval();
                                }
                                shared::note_user_keystroke(
                                    &self.config.target,
                                    &self.delivery_state,
                                    &|a| self.publish_approval(a),
                                );
                            }
                            InputOrigin::Injected => {
                                if shared::clear_injected_approval_state(
                                    &self.config.target,
                                    &self.delivery_state,
                                    &|a| self.publish_approval(a),
                                ) {
                                    self.screen.clear_approval();
                                }
                            }
                        }
                    }
                }
                if !output_eof && revents.intersects(PollFlags::POLLIN | PollFlags::POLLHUP) {
                    let mut coalesced = Vec::new();
                    let mut raw_chunks: Vec<Vec<u8>> = Vec::new();
                    let mut had_title_this_drain = false;
                    let mut hit_eof = false;
                    let mut hit_error: Option<nix::Error> = None;

                    // Drain a bounded batch so continuous output cannot starve queries.
                    // After EAGAIN, if we got data, do a short poll to catch trailing
                    // fragments — the kernel PTY buffer delivers ~1024-byte chunks, so
                    // a frame slightly larger than 1024 arrives as two reads separated
                    // by microseconds. Without this second chance, we'd write the first
                    // chunk alone and the terminal renders a partial frame (flicker).
                    let mut eagain_retries = 0;
                    let mut read_bytes = 0;
                    loop {
                        if read_bytes >= WRITE_BATCH {
                            break;
                        }
                        match nix_read(&self.pty_master, &mut buf) {
                            Ok(0) => {
                                hit_eof = true;
                                break;
                            }
                            Ok(n) => {
                                read_bytes += n;
                                eagain_retries = 0; // reset on successful read
                                let data = &buf[..n];
                                raw_chunks.push(data.to_vec());
                                // In Off mode, don't strip the tool's own titles —
                                // let them reach the terminal untouched.
                                let (filtered, had_title) = if stdout_is_tty && title_enabled {
                                    title_filter.filter(data)
                                } else {
                                    (data.to_vec(), false)
                                };
                                if had_title {
                                    had_title_this_drain = true;
                                }
                                coalesced.extend_from_slice(&filtered);
                            }
                            Err(Errno::EAGAIN) => {
                                // If we have data and haven't retried yet, wait briefly
                                // for trailing fragment before flushing to stdout.
                                if !coalesced.is_empty() && eagain_retries < 1 {
                                    eagain_retries += 1;
                                    // Short poll: wait up to 1ms for trailing fragment
                                    let retry_bfd = unsafe { BorrowedFd::borrow_raw(master_raw) };
                                    let mut retry_fds = [PollFd::new(retry_bfd, PollFlags::POLLIN)];
                                    let _ = poll(&mut retry_fds, PollTimeout::from(1u16));
                                    // If data arrived, loop back to read it
                                    if retry_fds[0]
                                        .revents()
                                        .is_some_and(|r| r.contains(PollFlags::POLLIN))
                                    {
                                        continue;
                                    }
                                }
                                break;
                            }
                            Err(Errno::EIO) => {
                                hit_eof = true;
                                break;
                            }
                            Err(e) => {
                                hit_error = Some(e);
                                break;
                            }
                        }
                    }

                    // Single write of all coalesced data
                    if !coalesced.is_empty() {
                        terminal_modes.observe(&coalesced);
                        terminal_output.push(&coalesced);
                        pending_utf8 = pending_utf8_bytes(&coalesced);
                        pending_escape = if coalesced.contains(&0x1b) {
                            has_pending_escape(&coalesced)
                        } else {
                            resolve_pending_escape(pending_escape, &coalesced)
                        };
                    }

                    if had_title_this_drain {
                        last_written_name.clear();
                    }
                    if read_bytes > 0 {
                        leftover_output.read(read_bytes, child_exited);
                    }

                    // Process raw chunks for screen tracking
                    for raw in &raw_chunks {
                        self.startup_trace.on_output(raw);
                        self.screen.process(raw);
                    }
                    if !raw_chunks.is_empty() {
                        shared::update_delivery_state(
                            &self.delivery_state,
                            &self.screen,
                            &self.config.target,
                            &self.launch_phase_active,
                            &|a| self.publish_approval(a),
                        );
                        if !ready_signaled && self.screen.is_ready() {
                            ready_signaled = true;
                            self.screen.dump_screen(
                                self.config.target.name(),
                                self.inject_server.port(),
                                "Ready pattern detected",
                            );
                        }
                        if !ready_signaled {
                            self.startup_trace.check_not_ready();
                        }
                        if !delivery_started {
                            let should_start =
                                ready_signaled || startup_time.elapsed() > delivery_start_timeout;
                            if should_start {
                                self.screen.dump_screen(
                                    self.config.target.name(),
                                    self.inject_server.port(),
                                    "Starting delivery thread",
                                );
                                match shared::start_delivery_thread(
                                    self.config.instance_name.as_deref(),
                                    self.running.clone(),
                                    self.delivery_state.clone(),
                                    self.launch_phase_active.clone(),
                                    self.inject_server.addr(),
                                    self.config.target.clone(),
                                    self.notify_port.clone(),
                                    self.current_name.clone(),
                                    self.current_status.clone(),
                                    Some(title_wake_callback(self.title_notify_write.clone())),
                                    self.config.grok_acp.clone(),
                                )? {
                                    shared::DeliveryStart::Started(h) => {
                                        self.delivery_handle = Some(h);
                                    }
                                    shared::DeliveryStart::Disabled => {}
                                    shared::DeliveryStart::Pending(_h, _init_rx) => {
                                        // Preserve the Unix behavior a
                                        // delivery-init timeout has always had
                                        // here: abort the session.
                                        bail!("delivery start timed out");
                                    }
                                }
                                delivery_started = true;
                            }
                        }
                    }

                    if hit_eof {
                        output_eof = true;
                        let held = title_filter.flush();
                        terminal_modes.observe(&held);
                        terminal_output.push(&held);
                    }
                    if let Some(e) = hit_error {
                        bail!("read from pty failed: {}", e);
                    }
                }
            }

            // EOF only comes once nothing holds the terminal, and the tool may
            // have left a server running there. Its own last output is in by
            // the time the terminal falls silent. Whether it is silent is up to
            // the poll: the clock also runs while this process is frozen.
            let nothing_to_read = master_idx.is_some_and(|idx| {
                poll_fds[idx]
                    .revents()
                    .is_some_and(|events| !events.contains(PollFlags::POLLIN))
            });
            if !output_eof
                && child_exited_at.is_some_and(|at| leftover_output.is_all_in(at, nothing_to_read))
            {
                output_eof = true;
                let held = title_filter.flush();
                terminal_modes.observe(&held);
                terminal_output.push(&held);
            }

            // Handle stdin (only if we're still polling it)
            if let Some(idx) = stdin_idx
                && let Some(revents) = poll_fds[idx].revents()
            {
                if revents.contains(PollFlags::POLLNVAL) {
                    // Some headless launch paths can inherit a stdin fd that poll()
                    // reports as invalid instead of readable EOF. Drop it from the
                    // poll set to avoid an immediate-return busy loop.
                    poll_stdin = false;
                } else if revents.contains(PollFlags::POLLHUP) {
                    // Terminal disconnected - exit cleanly
                    if nix::unistd::isatty(unsafe { BorrowedFd::borrow_raw(stdin_raw) })
                        .unwrap_or(false)
                    {
                        terminal_gone = true;
                        break;
                    }
                    // Non-TTY stdin (e.g. /dev/null or a closed pipe) is not a
                    // terminal-disconnect signal for headless PTY launches.
                    poll_stdin = false;
                } else if revents.contains(PollFlags::POLLIN) {
                    let capacity = buf.len().min(QUEUE_LIMIT.saturating_sub(child_input.len()));
                    match nix_read(&stdin_fd, &mut buf[..capacity]) {
                        Ok(0) => {
                            // stdin EOF: only treat as terminal disconnect if stdin is a real TTY.
                            // When running headless, stdin may be /dev/null or a pipe,
                            // which is always at EOF but does not mean the terminal is gone.
                            if nix::unistd::isatty(unsafe { BorrowedFd::borrow_raw(stdin_raw) })
                                .unwrap_or(false)
                            {
                                break;
                            }
                            // Not a TTY — stop polling stdin to avoid busy-waiting on permanent EOF
                            poll_stdin = false;
                        }
                        Ok(n) => {
                            let focus_filtered = strip_focus_events(&buf[..n]);
                            let user_input = focus_filtered.as_deref().unwrap_or(&buf[..n]);
                            let has_user_input = !user_input.is_empty();

                            if has_user_input {
                                self.last_user_input = Instant::now();
                            }
                            let origin = has_user_input.then_some(InputOrigin::User);
                            // Copilot pauses stdin processing on terminal focus-out
                            // (it enables DECSET 1004). Since hcom drives it via
                            // injection, that pause silently stalls delivery until the
                            // pane is refocused — so hide focus events from it.
                            if self.config.target.name() == "copilot"
                                && let Some(filtered) = focus_filtered
                            {
                                child_input.push(&filtered, origin);
                            } else {
                                child_input.push(&buf[..n], origin);
                            }
                        }
                        Err(Errno::EAGAIN) => {}
                        Err(e) => bail!("read from stdin failed: {}", e),
                    }
                }
            }

            // Handle inject server accept
            if let Some(idx) = inject_listener_idx
                && let Some(revents) = poll_fds[idx].revents()
                && revents.contains(PollFlags::POLLIN)
            {
                // If nothing was accepted, skip the listener next iteration to
                // break the macOS spurious-POLLIN busy-loop.
                if !self.inject_server.accept() {
                    listener_backoff = true;
                }
            }

            // Reverse client order so removals cannot invalidate later indexes.
            for (offset, &(i, _)) in client_fds.iter().enumerate().rev() {
                let poll_idx = clients_base + offset;
                if let Some(revents) = poll_fds[poll_idx].revents()
                    && (revents.contains(PollFlags::POLLIN) || revents.contains(PollFlags::POLLHUP))
                {
                    match self
                        .inject_server
                        .read_client_with_budget(i, QUEUE_LIMIT.saturating_sub(child_input.len()))
                    {
                        inject::InjectResult::Inject(text) => {
                            if !child_exited {
                                shared::note_injected_text(&self.delivery_state, &text);
                                child_input.push(text.as_bytes(), Some(InputOrigin::Injected));
                            }
                        }
                        inject::InjectResult::Query(client) => match client.command {
                            inject::QueryCommand::Screen => {
                                let dump = self.screen.get_screen_dump(
                                    self.config.target.name(),
                                    self.inject_server.port(),
                                );
                                client.respond(&dump);
                            }
                            inject::QueryCommand::Unknown => {
                                client.respond("error: unknown command\n");
                            }
                        },
                        inject::InjectResult::Pending | inject::InjectResult::Dropped => {}
                    }
                }
            }

            // Drain title notifications. The shared status is read below; the
            // pipe only interrupts poll and coalesces repeated transitions.
            if poll_fds[title_notify_idx]
                .revents()
                .is_some_and(|events| events.contains(PollFlags::POLLIN))
            {
                let mut title_notifications = [0u8; 64];
                loop {
                    match read(&self.title_notify_read, &mut title_notifications) {
                        Ok(0) | Err(Errno::EAGAIN) => break,
                        Ok(_) | Err(Errno::EINTR) => continue,
                        Err(error) => bail!("read title notification failed: {error}"),
                    }
                }
            }

            // Check for title changes (delivery thread updates shared Arcs).
            // Writing here serializes the title OSC with PTY output on the same
            // thread. We append it right after this iteration's coalesced write,
            // but only when that write left no incomplete UTF-8 or escape sequence
            // (`title_write_safe`) — splitting one would corrupt the stream.
            // pending_utf8/pending_escape carry that state across read boundaries.
            if !output_eof
                && terminal_output.len() + output_writer.len() < QUEUE_LIMIT
                && stdout_is_tty
                && title_enabled
                && title_write_safe(pending_utf8, pending_escape)
            {
                let (name, status) = {
                    let n = self
                        .current_name
                        .read()
                        .ok()
                        .map(|n| n.clone())
                        .unwrap_or_default();
                    let s = self
                        .current_status
                        .read()
                        .ok()
                        .map(|s| s.clone())
                        .unwrap_or_default();
                    (n, s)
                };
                // The wrapped tool's live title (Combined only). Owned by this
                // thread via self.screen, so no lock — read fresh each iteration
                // and fold into the change check so a new child title re-emits.
                let child = if title_mode == crate::shared::TitleMode::Combined {
                    self.screen.child_title().unwrap_or("")
                } else {
                    ""
                };
                if !name.is_empty()
                    && (name != last_written_name
                        || status != last_written_status
                        || child != last_written_child)
                {
                    let child_opt = (!child.is_empty()).then_some(child);
                    let escape = shared::build_title_escape(
                        &name,
                        &status,
                        self.config.target.name(),
                        title_mode,
                        child_opt,
                    );
                    terminal_output.push(escape.as_bytes());
                    last_written_child.clear();
                    last_written_child.push_str(child);
                    last_written_name = name;
                    last_written_status = status;
                }
            }

            // Same safe point for the resume report, which the title mode
            // doesn't govern. A rebind to another name reports again.
            if let Some(reporter) = resume.as_mut()
                && !output_eof
                && terminal_output.len() + output_writer.len() < QUEUE_LIMIT
                && title_write_safe(pending_utf8, pending_escape)
                && let Ok(name) = self.current_name.read()
                && let Some(report) = reporter.report(&name)
            {
                terminal_output.push(report.as_bytes());
            }
        }

        // Normal EOF drains through the control loop above. Forced termination
        // or a disconnected terminal may abandon output rather than delay exit.

        // A tool killed or crashed mid-session never switched off what it
        // turned on; the shell taking the terminal back would inherit mouse
        // reporting, its keyboard protocol, the alternate screen. Nothing more
        // of the child's reaches the terminal, so this need not wait for the
        // child to be reaped, which can take seconds after SIGTERM.
        if stdout_is_tty && !terminal_gone {
            terminal_output.push(&terminal_modes.restore());
            flush_terminal_output(&output_writer, &mut terminal_output);
        }

        // Reap before the exit checks so EOF/HUP races cannot make try_wait()
        // miss a fast child exit. drain_and_wait_child also feeds trailing PTY bytes into the
        // screen model, preserving the tool's final error for launch failure
        // diagnostics even after the terminal pane closes.
        let exit_code = self.drain_and_wait_child()?;

        // The tool ended on its own, so the user ended the agent. A signal
        // means the terminal is going away, which is what the record is for.
        if !EXIT_WAS_KILLED.load(Ordering::Acquire)
            && !terminal_gone
            && let Some(clear) = resume.as_ref().and_then(|r| r.clear())
        {
            terminal_output.push(clear.as_bytes());
            flush_terminal_output(&output_writer, &mut terminal_output);
        }

        if !EXIT_WAS_KILLED.load(Ordering::Acquire) {
            // A crash prints its error above the stack trace, so keep a long tail.
            let tail = self.screen.exit_tail(20, 2000);
            crate::delivery::record_child_exit(exit_code, tail.clone());
            shared::finalize_launch_failure_after_exit(
                self.config.instance_name.as_deref(),
                tail.as_deref(),
                &self.launch_phase_active,
                startup_time.elapsed(),
                exit_code,
            );
        }

        // Stop delivery after precise child-exit finalization. The shared
        // launch_phase flag prevents delivery cleanup from emitting a generic
        // duplicate failure after this path records the real evidence.
        self.running.store(false, Ordering::Release);

        Ok(exit_code)
    }

    /// Publish an approval-status edge for this proxy's instance.
    fn publish_approval(&self, waiting: bool) {
        shared::publish_approval_status(
            waiting,
            self.config.instance_name.as_deref(),
            &self.current_status,
        );
    }

    /// How long until the next resize may be passed on. Rapid resizes are
    /// spaced out (fix #3); the last one always gets through.
    fn resize_wait(&self) -> Duration {
        const RESIZE_DEBOUNCE: Duration = Duration::from_millis(50);
        self.last_resize.map_or(Duration::ZERO, |at| {
            RESIZE_DEBOUNCE.saturating_sub(at.elapsed())
        })
    }

    fn forward_winsize(&mut self) {
        self.resize_pending = false;
        self.last_resize = Some(Instant::now());

        if let Ok(winsize) = terminal::get_terminal_size() {
            self.screen.resize(winsize.ws_row, winsize.ws_col);

            // SAFETY:
            // - self.pty_master is an OwnedFd, valid for the lifetime of Proxy
            // - winsize comes from get_terminal_size() which validates the struct and falls back to 80x24 on error
            // - TIOCSWINSZ is the correct ioctl request for setting terminal window size on the PTY
            // - Return value is intentionally ignored: terminal resize is best-effort; failure is non-fatal
            //   and doesn't affect correctness (child process continues with old size)
            unsafe {
                libc::ioctl(self.pty_master.as_raw_fd(), libc::TIOCSWINSZ, &winsize);
            }
        }
    }

    fn forward_signal(&self, signal: Signal) {
        // Kill process group (negative PID) since child is session leader via setsid()
        // This ensures claude and all its children are killed, not just the launch script
        let pgid = Pid::from_raw(-(self.child.id() as i32));
        let _ = kill(pgid, signal);
    }

    /// Wait for child to exit while draining PTY master to prevent deadlock.
    ///
    /// After the main loop breaks, the child may still be writing output during
    /// shutdown. If nobody reads the PTY master, the kernel buffer fills and the
    /// child blocks on write() — deadlocking with our waitpid(). We drain the
    /// master in a poll loop with non-blocking try_wait, escalating to SIGKILL
    /// after a timeout. Drained bytes are still processed by ScreenTracker so
    /// launch failures retain the child's final stderr/stdout.
    fn drain_and_wait_child(&mut self) -> Result<i32> {
        let mut buf = [0u8; 65536];
        let deadline = Instant::now() + Duration::from_secs(5);

        loop {
            let mut saw_eof = false;
            let mut drained = 0;
            // Bounded, so a process left printing can't keep us from the child.
            while drained < WRITE_BATCH {
                match nix_read(&self.pty_master, &mut buf) {
                    Ok(0) => {
                        saw_eof = true;
                        break;
                    }
                    Ok(n) => {
                        drained += n;
                        self.screen.process(&buf[..n]);
                    }
                    Err(Errno::EAGAIN) => break,
                    Err(Errno::EIO) => {
                        saw_eof = true;
                        break;
                    }
                    Err(_) => break,
                }
            }

            // Non-blocking child check
            match self.child.try_wait() {
                Ok(Some(status)) => {
                    // A final PTY fragment can become readable just after
                    // waitpid observes exit. Give it a few milliseconds.
                    for _ in 0..3 {
                        match nix_read(&self.pty_master, &mut buf) {
                            Ok(n) if n > 0 => self.screen.process(&buf[..n]),
                            Ok(_) | Err(Errno::EIO) => break,
                            Err(Errno::EAGAIN) => {
                                std::thread::sleep(Duration::from_millis(10));
                            }
                            Err(_) => break,
                        }
                    }
                    return Ok(exit_code_from_status(status));
                }
                Ok(None) => {} // Still running
                Err(e) => bail!("wait failed: {}", e),
            }

            if saw_eof {
                return self
                    .child
                    .wait()
                    .map(exit_code_from_status)
                    .map_err(|e| anyhow::anyhow!("wait failed: {e}"));
            }

            // Timeout — escalate to SIGKILL
            if Instant::now() > deadline {
                let pgid = Pid::from_raw(-(self.child.id() as i32));
                let _ = kill(pgid, Signal::SIGKILL);
                // Wait up to 2s for process to die after SIGKILL
                let kill_deadline = Instant::now() + Duration::from_secs(2);
                while Instant::now() < kill_deadline {
                    match self.child.try_wait() {
                        Ok(Some(status)) => return Ok(exit_code_from_status(status)),
                        Ok(None) => std::thread::sleep(Duration::from_millis(50)),
                        Err(e) => bail!("wait after SIGKILL failed: {}", e),
                    }
                }
                // Process stuck in uninterruptible state — give up
                return Ok(1);
            }

            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

#[cfg(unix)]
impl Drop for Proxy {
    fn drop(&mut self) {
        use crate::log::log_info;

        // The pipe closes with this proxy; its fd number may be reused.
        SIGNAL_WAKE_FD.store(-1, Ordering::Release);

        // Signal delivery thread to stop
        self.running.store(false, Ordering::Release);

        // Wake delivery thread if it's blocked in notify.wait()
        let port = self.notify_port.load(Ordering::Acquire);
        log_info(
            "native",
            "proxy.drop.wake",
            &format!("Waking notify port {}", port),
        );
        if port != 0 {
            // Connect briefly to wake the notify server's poll()
            match std::net::TcpStream::connect_timeout(
                &std::net::SocketAddr::from(([127, 0, 0, 1], port)),
                std::time::Duration::from_millis(100),
            ) {
                Ok(_) => log_info("native", "proxy.drop.wake_ok", "Connected to notify port"),
                Err(e) => log_info(
                    "native",
                    "proxy.drop.wake_fail",
                    &format!("Failed to connect: {}", e),
                ),
            }
        }

        // Wait for delivery thread to finish cleanup
        if let Some(handle) = self.delivery_handle.take() {
            // Give thread up to 5 seconds to finish cleanup
            let timeout = std::time::Duration::from_secs(5);
            let start = std::time::Instant::now();

            // Busy-wait with timeout (JoinHandle doesn't have timeout join)
            loop {
                if handle.is_finished() {
                    let _ = handle.join();
                    break;
                }
                if start.elapsed() > timeout {
                    crate::log::log_warn(
                        "native",
                        "delivery.join_timeout",
                        "Delivery thread did not finish in time",
                    );
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        }
    }
}

/// Write what is still queued for the terminal, giving up after a short wait so
/// a stalled terminal cannot hold up exit.
#[cfg(unix)]
fn flush_terminal_output(writer: &TerminalOutput, queue: &mut PendingWrite) {
    let deadline = Instant::now() + Duration::from_secs(1);
    loop {
        if writer.pump(queue).is_err() || (queue.is_empty() && writer.len() == 0) {
            return;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return;
        }
        let mut wake = [PollFd::new(writer.wake_fd(), PollFlags::POLLIN)];
        let wait_ms = remaining.as_millis().min(u16::MAX as u128) as u16;
        let _ = poll(&mut wake, PollTimeout::from(wait_ms));
    }
}

#[cfg(unix)]
fn exit_code_from_status(status: ExitStatus) -> i32 {
    use std::os::unix::process::ExitStatusExt;
    if let Some(code) = status.code() {
        code
    } else if let Some(signal) = status.signal() {
        128 + signal
    } else {
        1
    }
}

#[cfg(unix)]
fn set_nonblocking<Fd: AsFd>(fd: &Fd) -> Result<()> {
    let flags = fcntl(fd.as_fd(), FcntlArg::F_GETFL).context("fcntl F_GETFL failed")?;
    let flags = OFlag::from_bits_truncate(flags);
    fcntl(fd.as_fd(), FcntlArg::F_SETFL(flags | OFlag::O_NONBLOCK))
        .context("fcntl F_SETFL failed")?;
    Ok(())
}

#[cfg(unix)]
fn title_wake_callback(write_fd: Arc<OwnedFd>) -> crate::delivery::TitleWake {
    Arc::new(move || {
        // A full pipe means a wake is already pending. The proxy always reads
        // the authoritative shared title state after it wakes.
        let _ = write(write_fd.as_ref(), &[1]);
    })
}

#[cfg(unix)]
fn nix_read<F: AsFd>(fd: &F, buf: &mut [u8]) -> Result<usize, Errno> {
    read(fd.as_fd(), buf)
}

/// Poll timeout (ms) that wakes the loop just past the delivery-start
/// fallback. The start check is strict (`elapsed > timeout`), so wake 1ms late;
/// never 0, which would make poll() busy-spin once the deadline has passed.
#[cfg(unix)]
fn delivery_start_poll_ms(timeout: Duration, elapsed: Duration) -> u16 {
    let left = timeout.saturating_sub(elapsed).as_millis() + 1;
    left.min(u16::MAX as u128) as u16
}

/// Initialize delivery components with dependency injection for testing
///
/// Returns (db, notify) on success, Err on failure
#[cfg(any(unix, windows))]
fn initialize_delivery_components<DbF, NotifyF>(
    instance_name: &str,
    db_factory: DbF,
    notify_factory: NotifyF,
) -> anyhow::Result<(crate::db::HcomDb, crate::notify::NotifyServer)>
where
    DbF: FnOnce() -> anyhow::Result<crate::db::HcomDb>,
    NotifyF: FnOnce() -> anyhow::Result<crate::notify::NotifyServer>,
{
    use anyhow::Context as _;
    // Open database
    let db = db_factory().context("Failed to open database")?;

    // Create notify server
    let notify = notify_factory().context("Failed to create notify server")?;

    // Register notify port
    db.register_notify_port(instance_name, notify.port())
        .context("Failed to register notify port")?;

    Ok((db, notify))
}

#[cfg(all(test, unix))]
mod tests {
    use super::{
        PtyTarget, delivery_start_poll_ms, initialize_delivery_components, prompt_submit_observed,
        strip_focus_events,
    };
    use anyhow::anyhow;
    use rusqlite::Connection;
    use std::path::PathBuf;

    #[cfg(unix)]
    #[test]
    fn pending_write_preserves_bytes_across_backpressure() {
        use std::io::Read;
        use std::os::unix::net::UnixStream;
        let (writer, mut reader) = UnixStream::pair().unwrap();
        writer.set_nonblocking(true).unwrap();
        reader.set_nonblocking(true).unwrap();
        let payload = vec![b'x'; 2 * 1024 * 1024];
        let mut pending = super::PendingWrite::default();
        pending.push(&payload);
        // Stop consuming until the kernel buffer fills. flush must return,
        // retaining the suffix, rather than sleep forever waiting for a reader.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            let before = pending.len();
            pending.flush(&writer).unwrap();
            if pending.len() == before {
                break;
            }
            assert!(std::time::Instant::now() < deadline);
        }
        assert!(!pending.is_empty());
        pending.push(b"tail");
        let mut received = Vec::new();
        let mut buf = [0u8; 65536];
        while !pending.is_empty() {
            loop {
                match reader.read(&mut buf) {
                    Ok(n) if n > 0 => received.extend_from_slice(&buf[..n]),
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                    other => panic!("unexpected read: {other:?}"),
                }
            }
            pending.flush(&writer).unwrap();
        }
        drop(writer);
        reader.set_nonblocking(false).unwrap();
        reader.read_to_end(&mut received).unwrap();
        let mut expected = payload;
        expected.extend_from_slice(b"tail");
        assert_eq!(received, expected);
    }

    #[test]
    fn adhoc_pty_target_stays_adhoc_for_delivery() {
        let target = PtyTarget::AdhocCommand("bash".to_string());
        assert_eq!(target.name(), "bash");
        assert_eq!(target.known_tool(), None);
        assert_eq!(target.delivery_tool(), crate::tool::Tool::Adhoc);
    }

    fn setup_test_db(with_notify_endpoints: bool) -> PathBuf {
        let db_path = crate::hooks::test_helpers::test_dir().join("test.db");

        if with_notify_endpoints {
            crate::db::HcomDb::open_at(&db_path).unwrap();
        } else {
            let _ = Connection::open(&db_path).unwrap();
        }

        db_path
    }

    #[test]
    fn delivery_start_poll_wakes_just_past_the_fallback() {
        use std::time::Duration;
        let timeout = Duration::from_secs(5);
        assert_eq!(delivery_start_poll_ms(timeout, Duration::ZERO), 5001);
        assert_eq!(
            delivery_start_poll_ms(timeout, Duration::from_millis(4200)),
            801
        );
        // Past the deadline: short but nonzero, so poll() never spins.
        assert_eq!(delivery_start_poll_ms(timeout, Duration::from_secs(9)), 1);
        assert_eq!(
            delivery_start_poll_ms(Duration::from_secs(600), Duration::ZERO),
            u16::MAX
        );
    }

    #[test]
    fn prompt_submit_observed_when_text_clears() {
        assert!(prompt_submit_observed(Some("run tests"), Some("")));
    }

    #[test]
    fn strip_focus_events_removes_focus_in_and_out() {
        assert_eq!(strip_focus_events(b"\x1b[O").unwrap(), b"");
        assert_eq!(strip_focus_events(b"\x1b[I").unwrap(), b"");
        // Embedded between real keystrokes.
        assert_eq!(strip_focus_events(b"ab\x1b[Ocd").unwrap(), b"abcd");
    }

    #[test]
    fn strip_focus_events_passes_through_non_focus_input() {
        // No ESC at all: nothing to strip (fast path returns None).
        assert!(strip_focus_events(b"hello\r").is_none());
        // Other escape sequences (arrow up = CSI A) must be preserved untouched.
        assert!(strip_focus_events(b"\x1b[A").is_none());
        // A trailing partial CSI is left intact (continuation handled by next read).
        assert!(strip_focus_events(b"\x1b[").is_none());
    }

    #[test]
    fn prompt_submit_observed_when_text_temporarily_undetected() {
        assert!(prompt_submit_observed(Some("run tests"), None));
    }

    #[test]
    fn prompt_submit_observed_ignores_startup_empty_edge() {
        assert!(!prompt_submit_observed(None, Some("")));
        assert!(!prompt_submit_observed(Some(""), Some("")));
    }

    #[test]
    fn prompt_submit_observed_ignores_text_edits() {
        assert!(!prompt_submit_observed(Some("run"), Some("run tests")));
    }

    #[test]
    fn initialize_delivery_components_db_failure_short_circuits_notify() {
        let notify_called = std::cell::Cell::new(false);

        let result = initialize_delivery_components(
            "test",
            || Err(anyhow!("DB connection refused")),
            || {
                notify_called.set(true);
                crate::notify::NotifyServer::new()
            },
        );

        let err = match result {
            Ok(_) => panic!("db failure should propagate"),
            Err(e) => e,
        };
        assert!(
            err.to_string().contains("Failed to open database"),
            "missing context: {err:#}"
        );
        assert!(
            !notify_called.get(),
            "notify factory should not be called after db failure"
        );
    }

    #[test]
    fn initialize_delivery_components_notify_failure_propagates() {
        let db_path = setup_test_db(true);

        let result = initialize_delivery_components(
            "test",
            || crate::db::HcomDb::open_raw(&db_path),
            || Err(anyhow!("Port already in use")),
        );

        let err = match result {
            Ok(_) => panic!("notify failure should propagate"),
            Err(e) => e,
        };
        assert!(
            err.to_string().contains("Failed to create notify server"),
            "missing context: {err:#}"
        );
    }

    #[test]
    fn initialize_delivery_components_register_failure_propagates() {
        let db_path = setup_test_db(false);

        let result = initialize_delivery_components(
            "test",
            || crate::db::HcomDb::open_raw(&db_path),
            crate::notify::NotifyServer::new,
        );

        let err = match result {
            Ok(_) => panic!("register notify port failure should propagate"),
            Err(e) => e,
        };
        assert!(
            err.to_string().contains("Failed to register notify port"),
            "missing context: {err:#}"
        );
    }

    #[test]
    fn initialize_delivery_components_registers_notify_port() {
        let db_path = setup_test_db(true);

        let (db, notify) = initialize_delivery_components(
            "test",
            || crate::db::HcomDb::open_raw(&db_path),
            crate::notify::NotifyServer::new,
        )
        .expect("component init should succeed");
        let notify_port = notify.port();
        drop(db);
        drop(notify);

        let conn = Connection::open(&db_path).unwrap();
        let (kind, port): (String, i64) = conn
            .query_row(
                "SELECT kind, port FROM notify_endpoints WHERE instance = 'test'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(kind, "pty");
        assert_eq!(port, notify_port as i64);
    }

    // ---- pending_utf8_bytes tests ----

    use super::pending_utf8_bytes;

    #[test]
    fn test_pending_utf8_empty() {
        assert_eq!(pending_utf8_bytes(&[]), 0);
    }

    #[test]
    fn test_pending_utf8_ascii_complete() {
        // ASCII text is always complete
        assert_eq!(pending_utf8_bytes(b"Hello world"), 0);
        assert_eq!(pending_utf8_bytes(b"x"), 0);
    }

    #[test]
    fn test_pending_utf8_complete_2byte() {
        // é (U+00E9) = C3 A9 (complete 2-byte)
        assert_eq!(pending_utf8_bytes(&[0xC3, 0xA9]), 0);
    }

    #[test]
    fn test_pending_utf8_incomplete_2byte() {
        // Leading byte of 2-byte sequence without continuation
        assert_eq!(pending_utf8_bytes(&[0xC3]), 1);
    }

    #[test]
    fn test_pending_utf8_complete_3byte() {
        // ─ (U+2500) = E2 94 80 (complete 3-byte)
        assert_eq!(pending_utf8_bytes(&[0xE2, 0x94, 0x80]), 0);
    }

    #[test]
    fn test_pending_utf8_incomplete_3byte_needs_2() {
        // E2 alone needs 2 more bytes
        assert_eq!(pending_utf8_bytes(&[0xE2]), 2);
    }

    #[test]
    fn test_pending_utf8_incomplete_3byte_needs_1() {
        // E2 94 needs 1 more byte
        assert_eq!(pending_utf8_bytes(&[0xE2, 0x94]), 1);
    }

    #[test]
    fn test_pending_utf8_complete_4byte() {
        // 😀 (U+1F600) = F0 9F 98 80 (complete 4-byte)
        assert_eq!(pending_utf8_bytes(&[0xF0, 0x9F, 0x98, 0x80]), 0);
    }

    #[test]
    fn test_pending_utf8_incomplete_4byte_needs_3() {
        // F0 alone needs 3 more bytes
        assert_eq!(pending_utf8_bytes(&[0xF0]), 3);
    }

    #[test]
    fn test_pending_utf8_incomplete_4byte_needs_2() {
        // F0 9F needs 2 more bytes
        assert_eq!(pending_utf8_bytes(&[0xF0, 0x9F]), 2);
    }

    #[test]
    fn test_pending_utf8_incomplete_4byte_needs_1() {
        // F0 9F 98 needs 1 more byte
        assert_eq!(pending_utf8_bytes(&[0xF0, 0x9F, 0x98]), 1);
    }

    #[test]
    fn test_pending_utf8_mixed_content_complete() {
        // "text─more" = complete (box drawing char is complete)
        let data = b"text\xe2\x94\x80more";
        assert_eq!(pending_utf8_bytes(data), 0);
    }

    #[test]
    fn test_pending_utf8_mixed_content_incomplete() {
        // "text" + first 2 bytes of ─
        let data = b"text\xe2\x94";
        assert_eq!(pending_utf8_bytes(data), 1);
    }

    #[test]
    fn test_pending_utf8_line_of_box_drawing_incomplete() {
        // Multiple complete ─ chars followed by incomplete start
        // ─────\xe2 (5 complete + 1 incomplete start)
        let mut data = Vec::new();
        for _ in 0..5 {
            data.extend_from_slice(&[0xE2, 0x94, 0x80]); // ─
        }
        data.push(0xE2); // Start of next ─
        assert_eq!(pending_utf8_bytes(&data), 2);
    }

    // ---- title_write_safe tests ----

    use super::{PendingEscape, has_pending_escape, resolve_pending_escape, title_write_safe};

    #[test]
    fn test_title_write_allowed_during_clean_output() {
        // A continuously-rendering tool (pi) only ever yields clean-boundary
        // writes; the title must be writable on those, not gated on a quiet
        // iteration. Clean boundary == no pending utf8/escape.
        assert!(title_write_safe(0, PendingEscape::None));
    }

    #[test]
    fn test_title_write_blocked_by_pending_utf8() {
        assert!(!title_write_safe(1, PendingEscape::None));
    }

    #[test]
    fn test_title_write_blocked_by_pending_csi() {
        assert!(!title_write_safe(0, PendingEscape::Csi));
    }

    #[test]
    fn test_title_write_blocked_by_pending_string_seq() {
        assert!(!title_write_safe(0, PendingEscape::StringSeq));
    }

    #[test]
    fn test_title_write_blocked_by_pending_single_shift() {
        assert!(!title_write_safe(0, PendingEscape::SingleShift));
    }

    #[test]
    fn test_title_write_blocked_by_pending_nf_seq() {
        assert!(!title_write_safe(0, PendingEscape::NfSeq));
    }

    #[test]
    fn test_title_write_blocked_by_multiple_conditions() {
        assert!(!title_write_safe(2, PendingEscape::Csi));
    }

    // ---- has_pending_escape tests ----

    #[test]
    fn test_pending_escape_empty() {
        assert_eq!(has_pending_escape(&[]), PendingEscape::None);
    }

    #[test]
    fn test_pending_escape_plain_text() {
        assert_eq!(has_pending_escape(b"Hello world"), PendingEscape::None);
    }

    #[test]
    fn test_pending_escape_complete_csi() {
        assert_eq!(has_pending_escape(b"\x1b[38;2;100m"), PendingEscape::None);
    }

    #[test]
    fn test_pending_escape_incomplete_csi() {
        assert_eq!(has_pending_escape(b"\x1b[38;2;"), PendingEscape::Csi);
    }

    #[test]
    fn test_pending_escape_bare_esc() {
        assert_eq!(has_pending_escape(b"text\x1b"), PendingEscape::Csi);
    }

    #[test]
    fn test_pending_escape_complete_osc_bel() {
        assert_eq!(
            has_pending_escape(b"\x1b]8;id=link;https://example.com\x07"),
            PendingEscape::None
        );
    }

    #[test]
    fn test_pending_escape_incomplete_osc() {
        assert_eq!(
            has_pending_escape(b"\x1b]8;id=link;https://example.com"),
            PendingEscape::StringSeq
        );
    }

    #[test]
    fn test_pending_escape_complete_osc_st() {
        assert_eq!(
            has_pending_escape(b"\x1b]8;id=link;https://example.com\x1b\\"),
            PendingEscape::None
        );
    }

    #[test]
    fn test_pending_escape_simple_two_byte() {
        assert_eq!(has_pending_escape(b"\x1bM"), PendingEscape::None);
    }

    #[test]
    fn test_pending_escape_after_complete_sequence() {
        assert_eq!(
            has_pending_escape(b"\x1b[38;2;100mhello"),
            PendingEscape::None
        );
    }

    #[test]
    fn test_pending_escape_incomplete_dcs() {
        assert_eq!(
            has_pending_escape(b"\x1bPsome data"),
            PendingEscape::StringSeq
        );
    }

    #[test]
    fn test_pending_escape_complete_dcs() {
        assert_eq!(
            has_pending_escape(b"\x1bPsome data\x1b\\"),
            PendingEscape::None
        );
    }

    #[test]
    fn test_pending_escape_incomplete_single_shift() {
        // SS2 (ESC N) / SS3 (ESC O) with no following byte yet
        assert_eq!(has_pending_escape(b"text\x1bN"), PendingEscape::SingleShift);
        assert_eq!(has_pending_escape(b"text\x1bO"), PendingEscape::SingleShift);
    }

    #[test]
    fn test_pending_escape_complete_single_shift() {
        // The shifted character completes the sequence
        assert_eq!(has_pending_escape(b"\x1bNx"), PendingEscape::None);
        assert_eq!(has_pending_escape(b"\x1bOx"), PendingEscape::None);
    }

    #[test]
    fn test_pending_escape_incomplete_nf() {
        // nF charset designation mid-sequence (intermediate, no final yet)
        assert_eq!(has_pending_escape(b"text\x1b("), PendingEscape::NfSeq);
        assert_eq!(has_pending_escape(b"text\x1b#"), PendingEscape::NfSeq);
    }

    #[test]
    fn test_pending_escape_complete_nf() {
        // ESC ( B (designate ASCII to G0), ESC # 8 (DEC alignment test)
        assert_eq!(has_pending_escape(b"\x1b(B"), PendingEscape::None);
        assert_eq!(has_pending_escape(b"\x1b#8"), PendingEscape::None);
    }

    // ---- resolve_pending_escape (cross-chunk) tests ----

    #[test]
    fn test_resolve_csi_continuation_no_final() {
        // CSI params without final byte — stays pending
        assert_eq!(
            resolve_pending_escape(PendingEscape::Csi, b"100;50;"),
            PendingEscape::Csi
        );
    }

    #[test]
    fn test_resolve_csi_continuation_with_final() {
        // CSI terminated by 'm' (0x6D)
        assert_eq!(
            resolve_pending_escape(PendingEscape::Csi, b"200m"),
            PendingEscape::None
        );
    }

    #[test]
    fn test_resolve_csi_continuation_final_mid_chunk() {
        // Final byte followed by normal text
        assert_eq!(
            resolve_pending_escape(PendingEscape::Csi, b"200mHello world"),
            PendingEscape::None
        );
    }

    #[test]
    fn test_resolve_string_seq_continuation_no_terminator() {
        // OSC URL continuation without BEL — stays pending
        assert_eq!(
            resolve_pending_escape(PendingEscape::StringSeq, b"ample.com/path"),
            PendingEscape::StringSeq
        );
    }

    #[test]
    fn test_resolve_string_seq_continuation_with_bel() {
        // OSC terminated by BEL
        assert_eq!(
            resolve_pending_escape(PendingEscape::StringSeq, b"url\x07rest"),
            PendingEscape::None
        );
    }

    #[test]
    fn test_resolve_none_stays_none() {
        assert_eq!(
            resolve_pending_escape(PendingEscape::None, b"any data"),
            PendingEscape::None
        );
    }

    #[test]
    fn test_resolve_string_seq_letters_dont_clear() {
        // Letters in OSC content (e.g., URL) must NOT clear StringSeq —
        // only BEL or ST terminates. (Letters would falsely clear CSI.)
        assert_eq!(
            resolve_pending_escape(PendingEscape::StringSeq, b"https://example"),
            PendingEscape::StringSeq
        );
    }

    #[test]
    fn test_resolve_single_shift_completes_on_any_byte() {
        // The shifted char arrives in the next chunk (split between ESC N and char)
        assert_eq!(
            resolve_pending_escape(PendingEscape::SingleShift, b"xrest"),
            PendingEscape::None
        );
        // Empty continuation keeps it pending
        assert_eq!(
            resolve_pending_escape(PendingEscape::SingleShift, b""),
            PendingEscape::SingleShift
        );
    }

    #[test]
    fn test_resolve_nf_continuation() {
        // Intermediates only — stays pending
        assert_eq!(
            resolve_pending_escape(PendingEscape::NfSeq, b"  "),
            PendingEscape::NfSeq
        );
        // Final byte (0x30-0x7E) completes it
        assert_eq!(
            resolve_pending_escape(PendingEscape::NfSeq, b"B"),
            PendingEscape::None
        );
    }

    #[test]
    fn test_three_way_csi_split() {
        // Simulate the exact 3-way split bug: ESC[38;2; | 100;50; | 200m
        let chunk1 = b"\x1b[38;2;";
        let chunk2 = b"100;50;";
        let chunk3 = b"200m";

        let state = has_pending_escape(chunk1);
        assert_eq!(state, PendingEscape::Csi);

        // Chunk 2 has no ESC — use resolve
        let state = resolve_pending_escape(state, chunk2);
        assert_eq!(
            state,
            PendingEscape::Csi,
            "must stay pending through middle chunk"
        );

        // Chunk 3 has no ESC — use resolve, 'm' terminates
        let state = resolve_pending_escape(state, chunk3);
        assert_eq!(state, PendingEscape::None);
    }

    #[test]
    fn test_three_way_osc_split() {
        // OSC 8 hyperlink split: ESC]8;id=x; | https://long.url | .com/path BEL
        let chunk1 = b"\x1b]8;id=x;";
        let chunk2 = b"https://long.url";
        let chunk3 = b".com/path\x07";

        let state = has_pending_escape(chunk1);
        assert_eq!(state, PendingEscape::StringSeq);

        let state = resolve_pending_escape(state, chunk2);
        assert_eq!(
            state,
            PendingEscape::StringSeq,
            "URL letters must not terminate OSC"
        );

        let state = resolve_pending_escape(state, chunk3);
        assert_eq!(state, PendingEscape::None);
    }
}
