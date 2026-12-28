//! Screen tracking using vt100 terminal emulator
//!
//! Provides gate conditions for safe injection:
//! - is_ready(): Ready pattern visible on screen
//! - is_waiting_approval(): OSC terminal title reports action required
//! - is_output_stable(ms): Screen unchanged for N milliseconds
//! - is_prompt_empty(tool): Input box has no user text
//! - get_input_box_text(tool): Extract text from input box

use std::fs::{File, OpenOptions, create_dir_all};
use std::io::Write;
use std::num::NonZeroU16;
use std::path::PathBuf;
use std::time::Instant;

use crate::config::Config;

/// Rows kept after they scroll off, only read for a crashed tool's exit tail.
const SCROLLBACK_ROWS: usize = 50;

fn new_parser(rows: u16, cols: u16) -> vt100::Parser {
    vt100::Parser::new(
        NonZeroU16::new(rows).unwrap_or(NonZeroU16::MIN),
        NonZeroU16::new(cols).unwrap_or(NonZeroU16::MIN),
        SCROLLBACK_ROWS,
    )
}

/// Last non-empty trimmed lines, joined and capped at `max_chars`.
fn compact_tail(lines: Vec<String>, max_lines: usize, max_chars: usize) -> Option<String> {
    let mut lines: Vec<String> = lines
        .into_iter()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .collect();
    if lines.is_empty() {
        return None;
    }
    if lines.len() > max_lines {
        lines = lines.split_off(lines.len() - max_lines);
    }
    let mut text = lines.join("\n");
    if text.chars().count() > max_chars {
        text = text.chars().take(max_chars).collect::<String>();
        text.push_str("...");
    }
    Some(text)
}

fn screen_size(screen: &vt100::Screen) -> (u16, u16) {
    let (rows, cols) = screen.size();
    (rows.get(), cols.get())
}

/// Escape a string as a JSON string literal (with quotes).
fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

const OSC_TITLE_0: &[u8] = b"\x1b]0;";
const OSC_TITLE_2: &[u8] = b"\x1b]2;";
const CODEX_ACTION_REQUIRED: &str = "Action Required";

/// Return the last complete OSC 0/2 terminal title in a raw output buffer.
///
/// OSC strings may end with BEL or ST and may be split across PTY reads. Calling
/// this on the rolling output buffer handles both cases without matching ordinary
/// terminal body text.
fn last_osc_title(buffer: &[u8]) -> Option<String> {
    let mut offset = 0;
    let mut last_title = None;

    while offset < buffer.len() {
        let remaining = &buffer[offset..];
        let start_0 = remaining
            .windows(OSC_TITLE_0.len())
            .position(|w| w == OSC_TITLE_0);
        let start_2 = remaining
            .windows(OSC_TITLE_2.len())
            .position(|w| w == OSC_TITLE_2);
        let (start, prefix_len) = match (start_0, start_2) {
            (Some(a), Some(b)) if a <= b => (a, OSC_TITLE_0.len()),
            (Some(_), Some(b)) => (b, OSC_TITLE_2.len()),
            (Some(a), None) => (a, OSC_TITLE_0.len()),
            (None, Some(b)) => (b, OSC_TITLE_2.len()),
            (None, None) => break,
        };

        let content_start = offset + start + prefix_len;
        let content = &buffer[content_start..];
        let bel_end = content.iter().position(|&b| b == b'\x07');
        let st_end = content.windows(2).position(|w| w == b"\x1b\\");
        let (end, terminator_len) = match (bel_end, st_end) {
            (Some(a), Some(b)) if a <= b => (a, 1),
            (Some(_), Some(b)) => (b, 2),
            (Some(a), None) => (a, 1),
            (None, Some(b)) => (b, 2),
            (None, None) => break,
        };

        last_title = Some(String::from_utf8_lossy(&content[..end]).into_owned());
        offset = content_start + end + terminator_len;
    }

    last_title
}

/// Max `char`s of a wrapped tool's title to embed in hcom's own title.
/// Codex/gemini cap their own titles at 80–240; this keeps the combined string
/// readable in tab bars after hcom's `{icon} name [tool]` prefix.
const MAX_CHILD_TITLE_CHARS: usize = 160;

/// Normalize a wrapped tool's raw title into a single bounded line safe to embed
/// inside hcom's own OSC sequence.
///
/// The input is untrusted display text (model output, project paths, etc.). We
/// drop control characters (which could terminate or reshape our OSC) and other
/// C0/C1 codepoints, collapse whitespace runs to a single space, trim the ends,
/// and bound the result to [`MAX_CHILD_TITLE_CHARS`]. Mirrors codex's own
/// `sanitize_terminal_title` so passthrough matches what the tool would render.
fn sanitize_child_title(title: &str) -> String {
    let mut out = String::new();
    let mut pending_space = false;
    for ch in title.chars() {
        if ch.is_whitespace() {
            pending_space = !out.is_empty();
            continue;
        }
        // Strip C0/C1 controls and invisible/bidi format chars — anything that
        // could break the OSC framing or visually reorder the title.
        if ch.is_control() || matches!(ch, '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}') {
            continue;
        }
        if pending_space {
            out.push(' ');
            pending_space = false;
        }
        if out.chars().count() >= MAX_CHILD_TITLE_CHARS {
            break;
        }
        out.push(ch);
    }
    out
}

/// Claude's bordered input box as parsed from the screen.
struct ClaudeInputBox {
    /// Text after the prompt glyph on the prompt row, trimmed.
    text: String,
    /// The text is dim placeholder styling rather than typed input.
    is_placeholder: bool,
    /// Only blank rows sit between the prompt row and the bottom border, so
    /// the prompt row holds the whole input.
    single_row: bool,
}

/// Trim whitespace including NBSP (U+00A0) from both ends
fn trim_with_nbsp(s: &str) -> &str {
    s.trim_matches(|c: char| c.is_whitespace() || c == '\u{00A0}')
}

/// Prompt glyph to inspect in PTY debug dumps for a rendered input row.
///
/// Codex can use either glyph depending on the active reasoning tier, so the
/// dump must inspect the glyph actually present on the row rather than assuming
/// the normal-effort prompt.
fn debug_prompt_glyph(tool: &str, line: &str) -> Option<&'static str> {
    use crate::tool::Tool;
    use std::str::FromStr;

    let line = line.trim_start();
    match Tool::from_str(tool).ok()? {
        Tool::Claude if line.contains('❯') => Some("❯"),
        Tool::Codex | Tool::Genie if line == "»" || line.starts_with("» ") => Some("»"),
        Tool::Codex | Tool::Genie if line == "›" || line.starts_with("› ") => Some("›"),
        Tool::Gemini if line.contains("│ >") => Some(">"),
        Tool::Antigravity if line.starts_with("> ") || line == ">" => Some(">"),
        Tool::Cursor if line.contains('→') => Some("→"),
        Tool::Copilot if line.contains('❯') => Some("❯"),
        Tool::Qoder | Tool::Vibe if line.starts_with("> ") || line == ">" => Some(">"),
        _ => None,
    }
}

/// A full-width `─` rule (Qoder's composer frame).
fn is_dash_rule(line: &str) -> bool {
    let trimmed = line.trim();
    trimmed.chars().count() >= 3 && trimmed.chars().all(|c| c == '─')
}

/// Vibe's activity line ends in a parenthesised timer and interrupt hint:
/// `⠋  Generating… (4s Esc/Ctrl+C to interrupt)`,
/// `⠶  Generating… (5s Esc to interrupt · Enter to steer)`. Matching the
/// timer keeps a reply that merely mentions "to interrupt" from reading busy.
///
/// Startup and slash commands have no timer, only the braille spinner and a
/// label: `⢠⢢ Initializing…`. A prompt typed then is queued, so it is busy too.
fn is_vibe_activity_line(line: &str) -> bool {
    let spinning = line
        .trim_start()
        .starts_with(|c| ('\u{2800}'..='\u{28FF}').contains(&c));
    if spinning && line.contains('…') {
        return true;
    }
    line.rsplit_once('(').is_some_and(|(_, hint)| {
        let after_digits = hint.trim_start_matches(|c: char| c.is_ascii_digit());
        after_digits.len() < hint.len()
            && after_digits.starts_with(['s', 'm', 'h'])
            // Up to the closing parenthesis, which a narrow screen may wrap.
            && hint.split(')').next().is_some_and(|hint| hint.contains("Esc"))
    })
}

/// A `─` rule that may carry a label near its right end (Vibe's
/// `──── model · mode ─`).
fn is_labeled_dash_rule(line: &str) -> bool {
    let trimmed = line.trim();
    trimmed.starts_with("───") && trimmed.ends_with('─')
}

/// Check if a line is a Gemini dash border (all ─ chars, at least 20 wide)
fn is_dash_border(line: &str) -> bool {
    let trimmed = line.trim();
    trimmed.chars().count() >= 20 && trimmed.chars().all(|c| c == '─')
}

/// Check if a line is a Gemini half-block border (all ▀ or ▄ chars, at least 20 wide).
/// v0.27+ renders the input box with ▄ above prompt and ▀ below; older builds had
/// the inverse. Either is accepted.
fn is_block_border(line: &str) -> bool {
    let trimmed = line.trim();
    trimmed.chars().count() >= 20 && trimmed.chars().all(|c| c == '▀' || c == '▄')
}

/// Screen tracker with vt100 emulation
pub struct ScreenTracker {
    parser: vt100::Parser,
    // Rewrites output sequences vt100 ignores (REP, HPA, CHT, CBT) before parsing.
    vt_compat: super::vt_compat::VtCompat,
    // Current terminal dimensions, tracked independently of the parser so a
    // panicked parser can be rebuilt from scratch at the right size (see
    // `process`/`resize`).
    rows: u16,
    cols: u16,
    ready_patterns: Vec<String>,
    waiting_approval: bool,
    // Last complete, sanitized OSC 0/2 title the wrapped tool set, cached for the
    // Combined title passthrough. Only ever holds a fully-terminated title (see
    // `process`), so a title evicted mid-scan from `output_buffer` leaves the last
    // good value intact rather than showing a fragment.
    last_child_title: Option<String>,
    last_output: Instant,
    last_change: Instant,
    output_buffer: Vec<u8>,
    // Debug mode fields
    debug_enabled: bool,
    debug_file: Option<File>,
    debug_counter: u32,
    debug_last_dump: Instant,
    debug_last_flag_check: Instant,
    debug_flag_path: PathBuf,
    instance_name: Option<String>,
}

/// Codex draws its composer, ready pattern included, before startup finishes:
/// input typed then is held as a draft ("Waiting for startup"), and a
/// full-screen prompt (folder trust, update available, startup hooks review)
/// can still take over the TUI. Until startup completes, the directory line
/// under its `>_ OpenAI Codex (vX)` header reads `loading`. Those prompts and
/// in-session pickers are drawn over a composer whose ready-pattern row can
/// survive underneath (the update prompt's own `› 1. Update now` row matches
/// it too), and all end in an `enter <action> · esc <action>` footer. Either
/// means not ready.
fn is_codex_startup_screen(lines: &[String]) -> bool {
    is_codex_loading(lines) || lines.iter().any(|line| is_codex_modal_footer(line))
}

fn is_codex_loading(lines: &[String]) -> bool {
    lines
        .windows(2)
        .any(|pair| pair[0].contains(">_ OpenAI Codex") && pair[1].trim() == "loading")
}

/// Antigravity's agent-mode hint, drawn in the empty prompt box, such as
/// `Auto mode: edits & safe commands auto-approved (shift+tab to cycle)`.
/// Since 1.5.16 Auto is the default mode, so an idle agent shows it on launch.
/// A narrow terminal cuts the end off with `...`. The text alone does not
/// prove it is a placeholder: the caller must also check how it is styled.
fn is_antigravity_mode_hint(text: &str) -> bool {
    let Some((label, rest)) = text.split_once(" mode: ") else {
        return false;
    };
    let mut chars = label.chars();
    chars.next().is_some_and(|c| c.is_ascii_uppercase())
        && chars.all(|c| c.is_ascii_alphabetic() || c == '-')
        && (rest.ends_with(" to cycle)") || rest.ends_with("...") || rest.ends_with('…'))
}

fn is_codex_modal_footer(line: &str) -> bool {
    let line = line.trim_start();
    line.starts_with("enter ") && line.contains(" \u{b7} esc ")
}

impl ScreenTracker {
    /// Create a new screen tracker with instance name (for debug logging)
    pub fn new_with_instance(
        rows: u16,
        cols: u16,
        ready_patterns: &[String],
        instance_name: Option<&str>,
    ) -> Self {
        let rows = rows.max(1);
        let cols = cols.max(1);
        let config = Config::get();
        let debug_flag_path = config.hcom_dir.join(".tmp").join("pty_debug_on");
        // Enable if runtime flag file exists
        let debug_enabled = debug_flag_path.exists();
        let debug_file = if debug_enabled {
            Self::open_debug_file(instance_name)
        } else {
            None
        };

        let mut tracker = Self {
            parser: new_parser(rows, cols),
            vt_compat: super::vt_compat::VtCompat::new(),
            rows,
            cols,
            ready_patterns: ready_patterns.to_vec(),
            waiting_approval: false,
            last_child_title: None,
            last_output: Instant::now(),
            last_change: Instant::now(),
            output_buffer: Vec::with_capacity(4096),
            debug_enabled,
            debug_file,
            debug_counter: 0,
            debug_last_dump: Instant::now(),
            debug_last_flag_check: Instant::now(),
            debug_flag_path,
            instance_name: instance_name.map(|s| s.to_owned()),
        };

        if tracker.debug_enabled {
            tracker.debug_log(&format!(
                "PTY Debug log started for {}\nReady patterns: {:?}\nWill dump screen state every 5 seconds",
                instance_name.unwrap_or("unknown"),
                ready_patterns
            ));
        }

        tracker
    }

    /// Open debug log file
    fn open_debug_file(instance_name: Option<&str>) -> Option<File> {
        let base = Config::get().hcom_dir;

        let debug_dir = base.join(".tmp").join("logs").join("pty_debug");
        if create_dir_all(&debug_dir).is_err() {
            return None;
        }

        let name = instance_name.unwrap_or("unknown");
        let pid = std::process::id();
        let debug_path = debug_dir.join(format!("{}_{}.log", name, pid));

        OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&debug_path)
            .ok()
    }

    /// Write to debug log
    fn debug_log(&mut self, msg: &str) {
        if let Some(ref mut file) = self.debug_file {
            let _ = writeln!(file, "{}", msg);
            let _ = file.flush();
        }
    }

    /// Process output data from PTY
    pub fn process(&mut self, data: &[u8]) {
        // Update output buffer for pattern detection (rolling 4KB)
        self.output_buffer.extend_from_slice(data);
        if self.output_buffer.len() > 4096 {
            let excess = self.output_buffer.len() - 4096;
            self.output_buffer.drain(..excess);
        }

        // Codex emits an ungated OSC terminal title on every state refresh. Treat
        // approval as a level so a later Working/idle title clears it promptly.
        // last_osc_title only returns fully-terminated titles, so caching the
        // sanitized value here never stores a fragment (see `last_child_title`).
        if let Some(title) = last_osc_title(&self.output_buffer) {
            self.waiting_approval = title.contains(CODEX_ACTION_REQUIRED);
            let sanitized = sanitize_child_title(&title);
            // An empty, complete title is meaningful: tools use it to clear
            // their title on exit or when resetting state. Do not retain an
            // obsolete spinner forever in combined mode.
            self.last_child_title = Some(sanitized);
        }

        // Feed to vt100 parser. vt100 has known panics on malformed/edge-case
        // terminal frames (e.g. https://github.com/doy/vt100-rust/issues/28 —
        // a wide character orphaned by a resize, then erased). Catch rather
        // than let it unwind and kill the PTY wrapper (hcom issue #73); the
        // panic hook still logs the underlying panic, so this just contains
        // the blast radius. A parser that panicked mid-mutation may be left
        // in an inconsistent state, so rebuild it from scratch rather than
        // keep using it — this drops the current screen contents, but the
        // next output chunk repopulates it.
        if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.vt_compat.feed(&mut self.parser, data);
        }))
        .is_err()
        {
            crate::log::log_warn(
                "pty",
                "screen.parser_panic",
                &format!(
                    "vt100 parser panicked processing output for {}; resetting screen state",
                    self.instance_name.as_deref().unwrap_or("unknown")
                ),
            );
            self.parser = new_parser(self.rows, self.cols);
        }

        // Track output timing
        self.last_output = Instant::now();
        self.last_change = Instant::now();
    }

    /// Get terminal width in columns
    pub fn cols(&self) -> u16 {
        let (_rows, cols) = screen_size(self.parser.screen());
        cols
    }

    /// Resize the screen
    pub fn resize(&mut self, rows: u16, cols: u16) {
        let rows = NonZeroU16::new(rows).unwrap_or(NonZeroU16::MIN);
        let cols = NonZeroU16::new(cols).unwrap_or(NonZeroU16::MIN);
        if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.parser.screen_mut().set_size(rows, cols);
        }))
        .is_err()
        {
            crate::log::log_warn(
                "pty",
                "screen.parser_panic",
                &format!(
                    "vt100 parser panicked resizing screen for {}; resetting screen state",
                    self.instance_name.as_deref().unwrap_or("unknown")
                ),
            );
            self.parser = vt100::Parser::new(rows, cols, SCROLLBACK_ROWS);
        }
        self.rows = rows.get();
        self.cols = cols.get();
    }

    /// Clear approval state immediately when the user responds.
    /// The next complete title refresh remains authoritative.
    pub fn clear_approval(&mut self) {
        self.waiting_approval = false;
        self.output_buffer.clear();
    }

    /// Check if CLI is ready for input injection.
    ///
    /// Scans vt100 screen for ready pattern visibility. The pattern disappears when:
    /// - User types in input box (uncommitted input hides the status bar)
    /// - Slash menu or other overlay is shown
    /// - Claude is in accept-edits mode (pattern hidden entirely)
    ///
    /// Returns `true` if any ready pattern is currently visible on screen.
    /// Always returns `true` if none are configured (no gating by pattern).
    pub fn is_ready(&self) -> bool {
        if self.ready_patterns.is_empty() {
            return true;
        }

        let lines = self.get_screen_lines();
        if is_codex_startup_screen(&lines) {
            return false;
        }
        lines.iter().any(|line| {
            self.ready_patterns
                .iter()
                .any(|p| line.contains(p.as_str()))
        })
    }

    /// Codex is still starting and nothing needs answering yet: its header
    /// says `loading` and no full-screen prompt has taken over. Startup
    /// can sit here for seconds (the folder-trust lookup runs first), which must
    /// not read as a launch that settled without becoming ready.
    pub fn is_codex_startup_loading(&self) -> bool {
        let lines = self.get_screen_lines();
        is_codex_loading(&lines) && !lines.iter().any(|line| is_codex_modal_footer(line))
    }

    /// Check if the latest complete OSC terminal title requires action.
    pub fn is_waiting_approval(&self) -> bool {
        self.waiting_approval
    }

    /// The wrapped tool's last complete, sanitized terminal title, if any.
    /// Used by combined title mode to append the tool's own live title
    /// to hcom's `{icon} name [tool]` label.
    pub fn child_title(&self) -> Option<&str> {
        self.last_child_title.as_deref()
    }

    /// The SGR mouse reports the child has asked for (see `console_input`).
    #[cfg(any(windows, test))]
    pub(super) fn mouse_tracking(&self) -> super::console_input::MouseTracking {
        use super::console_input::MouseTracking;
        let screen = self.parser.screen();
        if screen.mouse_protocol_encoding() != vt100::MouseProtocolEncoding::Sgr {
            return MouseTracking::Off;
        }
        match screen.mouse_protocol_mode() {
            vt100::MouseProtocolMode::None => MouseTracking::Off,
            vt100::MouseProtocolMode::Press => MouseTracking::Press,
            vt100::MouseProtocolMode::PressRelease => MouseTracking::PressRelease,
            vt100::MouseProtocolMode::ButtonMotion => MouseTracking::ButtonMotion,
            vt100::MouseProtocolMode::AnyMotion => MouseTracking::AnyMotion,
        }
    }

    /// Codex approval fallback for blocker dialogs visible on screen.
    ///
    /// Terminal-title detection is primary. This catches dialog variants that
    /// render before or without the title update while excluding the transcript
    /// viewer, which is navigable but not an approval blocker.
    pub fn is_codex_approval_visible(&self) -> bool {
        let lines = self.get_screen_lines();
        let start = lines
            .iter()
            .rposition(|line| line.trim_start().starts_with('›'))
            .unwrap_or(0);
        let visible = lines[start..].join("\n").to_lowercase();

        if visible.contains("↑/↓ to scroll")
            && visible.contains("q to quit")
            && visible.contains("esc to edit prev")
        {
            return false;
        }

        visible.contains("allow command?")
            || visible.contains("press enter to confirm or esc to cancel")
            || visible.contains("enter to submit answer")
            || visible.contains("enter to submit all")
            || visible.contains("[y/n]")
            || visible.contains("yes (y)")
            || (visible.contains("do you want to")
                && (visible.contains("yes") || visible.contains('❯')))
    }

    /// Antigravity-specific approval detection: the agy TUI renders permission
    /// prompts as plain text in the prompt area ("Requesting permission for: …",
    /// a per-kind question such as "Run this command?", a "1. Yes … 4. No" menu
    /// and a navigation footer). No OSC9 fires, so scrape the screen. Requires
    /// two of marker, exact question line and dialog footer, so a stray marker
    /// or question in input, agent output or scrollback can't flip status to
    /// blocked.
    pub fn is_antigravity_approval_visible(&self) -> bool {
        /// Question lines agy 1.2.x renders under the marker, by permission kind.
        const QUESTIONS: &[&str] = &[
            "Do you want to proceed?",
            "Run this command?",
            "Allow calling this tool?",
            "Allow creation of this file?",
            "Allow access to this file?",
            "Allow administrator elevation?",
            "Allow remote debugging?",
        ];
        let screen = self.parser.screen();
        let (_rows, cols) = screen_size(screen);
        let mut has_marker = false;
        let mut has_question = false;
        let mut has_footer = false;
        for line in screen.rows(0, cols) {
            if line.contains("Requesting permission for:") {
                has_marker = true;
            }
            if QUESTIONS.contains(&line.trim()) {
                has_question = true;
            }
            if line.contains("tab Amend") || line.contains("\u{2191}/\u{2193} Navigate") {
                has_footer = true;
            }
        }
        // A long command can push the marker off the top of a short pane; the
        // exact question line plus the dialog footer is the dialog on its own.
        (has_marker && (has_question || has_footer)) || (has_question && has_footer)
    }

    /// Cursor-specific approval detection: cursor renders a shell-command
    /// permission prompt as plain text ("Run this command?" + a "Run (once) /
    /// Add … to allowlist / Auto-run everything / Skip (esc or n)" menu). No
    /// OSC9 fires, so scrape the screen. Require the question marker AND a menu
    /// footer option so a stray "Run this command?" in scrollback can't flip it.
    /// (File edits auto-apply by default and don't prompt — verified live.)
    pub fn is_cursor_approval_visible(&self) -> bool {
        let screen = self.parser.screen();
        let (_rows, cols) = screen_size(screen);
        let mut has_question = false;
        let mut has_footer = false;
        for line in screen.rows(0, cols) {
            if line.contains("Run this command?") {
                has_question = true;
            }
            if line.contains("Auto-run everything") || line.contains("Skip (esc") {
                has_footer = true;
            }
        }
        has_question && has_footer
    }

    /// Claude native subagent-navigator detection.
    ///
    /// Claude Code (v2.1.2xx+) has an in-session subagent navigator: a bottom
    /// panel listing the `main` conversation plus sub-sessions, each on a row
    /// like `<glyph> <type>  <task>   <age> · ↓ 26.7k tokens`, above a key-hint
    /// line ("Enter to view · …"). A human can navigate into a subagent to view
    /// or type into ITS input box, which shares the parent's single PTY. hcom
    /// delivers by writing the `<hcom>` wake trigger to that one stdin, and the
    /// tool routes stdin to whichever view is focused — so a trigger meant for
    /// the root prompt lands in the focused subagent's box instead. There is one
    /// stdin; we cannot target a specific box. The only safe move is to defer
    /// injection while the navigator has focus (the message stays pending and the
    /// trigger fires once the human exits — the panel collapses back to the plain
    /// footer, so this never blocks delivery permanently).
    ///
    /// Detection requires two co-occurring markers in the bottom rows, both taken
    /// from real v2.1.218 captures (the exact chrome varies across builds, so
    /// these are the version-stable, semantic parts):
    ///   - an agent/token row: contains "tokens" AND a `↑`/`↓` direction arrow.
    ///     The plain footer's session counter renders a bare "47899 tokens" with
    ///     no arrow, so it does not match.
    ///   - a nav key-hint line containing "Enter to view".
    ///
    /// The hint is present only while the navigator has keyboard focus (the states
    /// where injection would misdeliver), and absent from the passive auto-peek
    /// shown right after a background launch — where the ROOT input box still
    /// holds focus, so injecting there is correct and must NOT be gated. Requiring
    /// both markers keeps that safe peek delivering while blocking the focused
    /// states. The asymmetry is deliberate: a false positive here blocks ALL
    /// delivery (an outage), worse than the misdelivery it prevents, so the gate
    /// stays tight rather than eager.
    pub fn is_claude_subagent_nav_visible(&self) -> bool {
        let screen = self.parser.screen();
        let (rows, cols) = screen_size(screen);
        // The navigator is pinned to the bottom; restrict the scan there so
        // scrollback that happens to contain these phrases can't trip the gate.
        const TAIL_ROWS: u16 = 12;
        let start = rows.saturating_sub(TAIL_ROWS) as usize;
        let mut has_agent_row = false;
        let mut has_nav_hint = false;
        for line in screen.rows(0, cols).skip(start) {
            if line.contains("tokens") && (line.contains('↑') || line.contains('↓')) {
                has_agent_row = true;
            }
            if line.contains("Enter to view") {
                has_nav_hint = true;
            }
        }
        has_agent_row && has_nav_hint
    }

    /// Check if output has been stable for N milliseconds
    /// Note: ms=0 returns true (always stable), which is valid for tools that skip stability check
    pub fn is_output_stable(&self, ms: u64) -> bool {
        if ms == 0 {
            return true; // No stability requirement
        }
        self.last_change.elapsed().as_millis() as u64 >= ms
    }

    /// Get the last output timestamp (for sharing with delivery thread)
    pub fn last_output_instant(&self) -> Instant {
        self.last_output
    }

    /// Check if debug mode is enabled
    #[cfg(unix)]
    pub fn debug_enabled(&self) -> bool {
        self.debug_enabled
    }

    /// Check runtime debug flag file and toggle debug on/off.
    /// Called from main loop on poll timeout (~10s) to allow runtime toggle.
    pub fn check_debug_flag(&mut self) {
        if self.debug_last_flag_check.elapsed().as_secs() < 5 {
            return;
        }
        self.debug_last_flag_check = Instant::now();

        let flag_on = self.debug_flag_path.exists();
        if flag_on && !self.debug_enabled {
            // Toggle ON
            self.debug_enabled = true;
            self.debug_file = Self::open_debug_file(self.instance_name.as_deref());
            self.debug_log("PTY Debug toggled ON at runtime via flag file");
        } else if !flag_on && self.debug_enabled {
            // Toggle OFF
            self.debug_log("PTY Debug toggled OFF at runtime (flag file removed)");
            self.debug_enabled = false;
            self.debug_file = None;
        }
    }

    /// Check if text after a prompt character is dim (placeholder styling).
    /// Returns `Some(true)` if majority dim (placeholder), `Some(false)` if real input.
    /// Returns `None` if the prompt glyph can't be located on the row.
    fn is_dim_after_prompt(&self, row: u16, prompt_char: &str) -> Option<bool> {
        let screen = self.parser.screen();
        let (_, cols) = screen_size(screen);

        // Find the column where prompt char is located
        let mut prompt_col: Option<u16> = None;
        for col in 0..cols {
            if let Some(cell) = screen.cell(row, col)
                && cell.contents() == prompt_char
            {
                prompt_col = Some(col);
                break;
            }
        }
        let prompt_col = prompt_col?;

        // Scan cells after prompt (skip prompt + space)
        let start_col = prompt_col + 2;
        let mut dim_count: u32 = 0;
        let mut non_dim_count: u32 = 0;

        for col in start_col..cols {
            if let Some(cell) = screen.cell(row, col) {
                let contents = cell.contents();
                if contents.is_empty()
                    || contents
                        .chars()
                        .all(|c| c.is_whitespace() || c == '\u{00A0}')
                {
                    continue;
                }
                if cell.dim() {
                    dim_count += 1;
                } else {
                    non_dim_count += 1;
                }
            }
        }

        Some(!(non_dim_count > 0 && non_dim_count > dim_count))
    }

    /// Whether every visible cell after the prompt is dim or has a non-default
    /// foreground color. Antigravity colors its placeholder hints rather than
    /// dimming them, while typed and pasted text keeps the default color.
    /// Returns `None` if the prompt glyph can't be located on the row.
    fn is_styled_after_prompt(&self, row: u16, prompt_char: &str) -> Option<bool> {
        let screen = self.parser.screen();
        let (_, cols) = screen_size(screen);
        let prompt_col = (0..cols).find(|&col| {
            screen
                .cell(row, col)
                .is_some_and(|cell| cell.contents() == prompt_char)
        })?;

        let mut visible = 0u32;
        for col in prompt_col + 2..cols {
            let Some(cell) = screen.cell(row, col) else {
                continue;
            };
            let contents = cell.contents();
            if contents
                .chars()
                .all(|c| c.is_whitespace() || c == '\u{00A0}')
            {
                continue;
            }
            if !cell.dim() && cell.fgcolor() == vt100::Color::Default {
                return Some(false);
            }
            visible += 1;
        }
        Some(visible > 0)
    }

    /// Render the non-whitespace cells after a prompt as char:style pairs for
    /// debug logs. D means dim and - means normal intensity.
    fn debug_cell_attrs_after_prompt(&self, row: u16, prompt_char: &str) -> Option<String> {
        let screen = self.parser.screen();
        let (_, cols) = screen_size(screen);
        let mut found_prompt = false;
        let mut attrs = String::new();

        for col in 0..cols {
            let cell = screen.cell(row, col)?;
            let contents = cell.contents();
            if !found_prompt {
                if contents == prompt_char {
                    found_prompt = true;
                }
                continue;
            }
            if contents.is_empty() || contents.chars().all(char::is_whitespace) {
                continue;
            }
            let dim_marker = if cell.dim() { "D" } else { "-" };
            attrs.push_str(&format!(
                "{}:{} ",
                contents.chars().next().unwrap_or('?'),
                dim_marker
            ));
        }

        found_prompt.then_some(attrs)
    }

    /// Check if prompt is empty (tool-specific)
    pub fn is_prompt_empty(&self, tool: &str) -> bool {
        match self.get_input_box_text(tool) {
            Some(text) => text.is_empty(),
            None => false, // Can't find prompt = not safe
        }
    }

    /// Get text currently in input box (tool-specific)
    pub fn get_input_box_text(&self, tool: &str) -> Option<String> {
        use crate::tool::Tool;
        use std::str::FromStr;

        match Tool::from_str(tool) {
            Ok(Tool::Claude) => self.get_claude_input_text(),
            Ok(Tool::Gemini) => self.get_gemini_input_text(),
            Ok(Tool::Codex | Tool::Genie) => self.get_codex_input_text(),
            Ok(Tool::OpenCode) => None, // OpenCode: plugin handles delivery, no PTY input detection needed
            Ok(Tool::Kilo) => None,     // Kilo shares OpenCode's plugin delivery model
            Ok(Tool::Pi) => None,       // Pi plugin handles delivery after bootstrap
            Ok(Tool::Omp) => None,      // Omp plugin handles delivery after bootstrap
            Ok(Tool::Hermes) => None,   // Hermes plugin handles delivery
            Ok(Tool::Antigravity) => self.get_antigravity_input_text(),
            Ok(Tool::Cursor) => self.get_cursor_input_text(),
            Ok(Tool::Kimi) => self.get_kimi_input_text(),
            Ok(Tool::Copilot) => self.get_copilot_input_text(),
            Ok(Tool::Qoder) => self.get_qoder_input_text(),
            Ok(Tool::Vibe) => self.get_vibe_input_text(),
            // Grok: prompt-empty gate uses generic scrape when available; no
            // tool-specific VT100 input parser yet.
            Ok(Tool::Grok) => None,
            Ok(Tool::Adhoc) => None,
            Err(_) => None,
        }
    }

    /// Get all screen lines as strings
    fn get_screen_lines(&self) -> Vec<String> {
        let screen = self.parser.screen();
        let (_rows, cols) = screen_size(screen);
        screen.rows(0, cols).collect()
    }

    /// Return a compact tail of visible screen content for launch-blocked diagnostics.
    pub fn visible_tail(&self, max_lines: usize, max_chars: usize) -> Option<String> {
        compact_tail(self.get_screen_lines(), max_lines, max_chars)
    }

    /// Text left of the cursor on its row, or `None` while the TUI hides the
    /// cursor. Says what has focus when the screen text alone cannot: an input
    /// box stays readable behind the dialog that took its focus.
    pub fn text_before_cursor(&self) -> Option<String> {
        let screen = self.parser.screen();
        if screen.hide_cursor() {
            return None;
        }
        let (row, col) = screen.cursor_position();
        Some(screen.contents_between(row, 0, row, col))
    }

    /// Like `visible_tail`, but reaches into scrollback: a crash prints its error
    /// above a stack trace that can push it off a short pane.
    pub fn exit_tail(&mut self, max_lines: usize, max_chars: usize) -> Option<String> {
        let screen = self.parser.screen_mut();
        let (rows, cols) = screen_size(screen);
        screen.set_scrollback(max_lines.min(rows.into()));
        let scrolled = screen.scrollback();
        let mut lines: Vec<String> = screen.rows(0, cols).take(scrolled).collect();
        screen.set_scrollback(0);
        lines.extend(screen.rows(0, cols));
        compact_tail(lines, max_lines, max_chars)
    }

    /// Extract Claude input box text.
    ///
    /// Detection based on Claude Code TUI layout:
    /// - Find ❯ prompt character with ─ borders above and below (input box frame)
    /// - Placeholder text is rendered with dim attribute (faint/low intensity)
    /// - User input has normal intensity (not dim)
    ///
    /// Uses vt100's cell-level dim attribute to distinguish placeholder from user input.
    /// This enables 0.5s user_activity_cooldown (same as Gemini/Codex) instead of the
    /// previous 3s workaround needed when using text heuristics.
    fn get_claude_input_box(&self) -> Option<ClaudeInputBox> {
        let lines = self.get_screen_lines();
        let num_lines = lines.len();

        // Search bottom-to-top to find the actual current input box,
        // not stale output lines that happen to match the ❯ + ─ border pattern.
        // `bypassPermissions` mode (require_ready_prompt=false) renders the
        // same bordered box with a plain `>` instead of the styled `❯` — try
        // the styled glyph first since it's the common case and less prone to
        // matching unrelated output.
        for row_idx in (1..num_lines).rev() {
            let line = &lines[row_idx];
            let trimmed = line.trim_start();
            let Some(prompt_char) = ['❯', '>'].into_iter().find(|c| trimmed.starts_with(*c))
            else {
                continue;
            };

            let line_above = &lines[row_idx - 1];
            if !line_above.contains('─') {
                continue;
            }

            let Some(border_offset) = (1..=3)
                .take_while(|offset| row_idx + offset < num_lines)
                .find(|offset| lines[row_idx + offset].contains('─'))
            else {
                continue;
            };
            // Rows between the prompt row and the bottom border hold the rest
            // of a multi-line draft; an empty spacer row is not part of it.
            // Draft text can contain `─`, even a whole row of it, so only an
            // unindented rule as wide as the top border counts as the bottom
            // border here. Anything else reads as a draft.
            let bottom = lines[row_idx + border_offset].trim_end();
            let single_row = bottom.starts_with('─')
                && is_dash_rule(bottom)
                && bottom.chars().count() == line_above.trim_end().chars().count()
                && lines[row_idx + 1..row_idx + border_offset]
                    .iter()
                    .all(|row| trim_with_nbsp(row).is_empty());

            let prompt_pos = line.find(prompt_char)?;
            let after_prompt = &line[prompt_pos + prompt_char.len_utf8()..];
            let text = trim_with_nbsp(after_prompt).to_string();
            if text.is_empty() {
                return Some(ClaudeInputBox {
                    text,
                    is_placeholder: false,
                    single_row,
                });
            }

            let is_placeholder = self
                .is_dim_after_prompt(row_idx as u16, &prompt_char.to_string())
                .unwrap_or(true);
            return Some(ClaudeInputBox {
                text,
                is_placeholder,
                single_row,
            });
        }

        None
    }

    /// True when Claude's live input box is the native new-session dispatcher.
    /// This inspects the raw placeholder before normal input extraction discards
    /// dim text as an empty prompt.
    pub fn is_claude_session_switcher_visible(&self) -> bool {
        self.get_claude_input_box()
            .is_some_and(|input| input.text == "describe a task for a new session")
    }

    /// True when Claude's input box holds nothing but hcom's `<hcom>` wake,
    /// typed as input on one row. Claude puts a prompt its UserPromptSubmit
    /// hook blocked back into the box, so a bare wake the hook refused (nothing
    /// was pending) stays there; so does a wake whose Enter never landed.
    ///
    /// `get_claude_input_text` reads only the prompt row, so a multi-line draft
    /// whose first line is `<hcom>` would read the same; `single_row` rules
    /// that out. Any other text, `<hcom> plus more` included, is a user draft.
    pub fn is_claude_leftover_wake(&self) -> bool {
        self.get_claude_input_box().is_some_and(|input| {
            !input.is_placeholder && input.single_row && input.text == crate::delivery::WAKE_TRIGGER
        })
    }

    /// True while a Claude menu covers the prompt: no input box, and the screen
    /// ends in a dialog footer (`enter to confirm · esc to cancel`). Two lines,
    /// because a narrow pane wraps it.
    pub fn is_claude_menu_visible(&self) -> bool {
        let lines = self.get_screen_lines();
        let mut last: Vec<&str> = lines
            .iter()
            .rev()
            .map(|line| line.trim())
            .filter(|line| !line.is_empty())
            .take(2)
            .collect();
        last.reverse();
        last.join(" ").to_lowercase().ends_with("esc to cancel")
            && self.get_claude_input_box().is_none()
    }

    /// True while a Codex `/btw` side chat has focus or shows its empty composer,
    /// whose placeholder the main composer never uses (the `Side from main`
    /// footer is not always drawn). A wide terminal puts the side chat right of a
    /// `│` divider with the main composer still on screen; typing replaces the
    /// placeholder there, but the cursor stays right of the divider.
    pub fn is_codex_side_chat_visible(&self) -> bool {
        const PLACEHOLDER: &str = "Ask a follow-up question";
        if self
            .text_before_cursor()
            .is_some_and(|text| text.contains('│'))
        {
            return true;
        }
        self.get_screen_lines().iter().any(|line| {
            ["› ", "» "].iter().any(|prompt| {
                line.split(prompt)
                    .skip(1)
                    .any(|text| text.starts_with(PLACEHOLDER))
            })
        })
    }

    /// True when Codex's composer holds nothing but hcom's `<hcom>` wake, on one
    /// row. Codex holds an Enter pressed during startup and can drop it while
    /// keeping the text, for example when a fork's first prompt runs meanwhile.
    pub fn is_codex_leftover_wake(&self) -> bool {
        if self.get_codex_input_text().as_deref() != Some(crate::delivery::WAKE_TRIGGER) {
            return false;
        }
        // Further lines of a draft follow the prompt row directly.
        let lines = self.get_screen_lines();
        lines
            .iter()
            .rposition(|line| {
                let line = line.trim_start();
                line.starts_with("› ") || line.starts_with("» ")
            })
            .and_then(|row| lines.get(row + 1))
            .is_none_or(|below| trim_with_nbsp(below).is_empty())
    }

    fn get_claude_input_text(&self) -> Option<String> {
        self.get_claude_input_box().map(|input| {
            if input.is_placeholder {
                String::new()
            } else {
                input.text
            }
        })
    }

    /// Extract Gemini input text.
    ///
    /// Gemini uses a bordered input box. Three formats supported:
    /// - Old: `╭` corner with `│ >` prompt line
    /// - Block: half-block borders (`▀` or `▄`) above and below ` > ` prompt line
    /// - Dash: `─` top/bottom borders with ` > ` prompt line (expanded/newer format)
    ///
    /// Multi-line: when text wraps, continuation lines appear between prompt and
    /// bottom border. All lines are collected and joined with spaces.
    ///
    /// The "Type your message" placeholder disappears instantly when user types.
    fn get_gemini_input_text(&self) -> Option<String> {
        let lines = self.get_screen_lines();
        let num_lines = lines.len();

        // Search bottom-to-top for input box top border. Gemini renders the box
        // with half-block characters; either `▀` or `▄` may appear on the top
        // border depending on the version (▄ in v0.27+, ▀ in some older builds),
        // so accept either as a border row.
        for row_idx in (0..num_lines.saturating_sub(1)).rev() {
            let line = &lines[row_idx];

            let is_top_border = is_block_border(line) || is_dash_border(line);

            if is_top_border {
                let next_line = &lines[row_idx + 1];
                // Prompt line starts with " > " or " * " (YOLO mode)
                let prompt_match = next_line
                    .find(" > ")
                    .map(|pos| (pos, " > ".len()))
                    .or_else(|| next_line.find(" * ").map(|pos| (pos, " * ".len())));
                if let Some((start, prefix_len)) = prompt_match {
                    let after = &next_line[start + prefix_len..];
                    let first_line = after.trim();
                    // Ready pattern visible = prompt is empty (placeholder text)
                    if first_line.is_empty() || self.is_ready() {
                        return Some(String::new());
                    }
                    // Collect continuation lines until bottom border
                    let mut text = first_line.to_string();
                    for cont in &lines[(row_idx + 2)..num_lines] {
                        if is_block_border(cont) || is_dash_border(cont) {
                            break;
                        }
                        let trimmed = cont.trim();
                        if !trimmed.is_empty() {
                            text.push(' ');
                            text.push_str(trimmed);
                        }
                    }
                    return Some(text);
                }
            }

            // Old format: ╭ corner followed by │ > prompt on next row
            if line.contains('╭') {
                let next_line = &lines[row_idx + 1];
                if next_line.contains("│ >")
                    && next_line.contains('│')
                    && let Some(start) = next_line.find("│ >")
                {
                    let after = &next_line[start + "│ >".len()..];
                    if let Some(end) = after.find('│') {
                        let text = after[..end].trim();
                        if text.is_empty() || self.is_ready() {
                            return Some(String::new());
                        }
                        return Some(text.to_string());
                    }
                }
            }
        }

        // Fallback: if ready pattern visible but box not found, assume empty
        if self.is_ready() {
            return Some(String::new());
        }

        None // Prompt not found
    }

    /// Extract Kimi input box text.
    ///
    /// Kimi renders the prompt inside a rounded box:
    /// ```text
    ///   ╭───────────────╮
    ///   │ > <user text> │
    ///   ╰───────────────╯
    /// ```
    /// Multi-line input adds `│ … │` continuation rows before the bottom border.
    ///
    /// Unlike Gemini, Kimi's ready pattern (`> `) stays on screen even with user
    /// text present, so emptiness is decided purely from the box contents — there
    /// is no `is_ready()` shortcut. Searching bottom-to-top finds the input box
    /// (lowest on screen) before the welcome banner box.
    fn get_kimi_input_text(&self) -> Option<String> {
        let lines = self.get_screen_lines();
        let num_lines = lines.len();

        for row_idx in (0..num_lines.saturating_sub(1)).rev() {
            if !lines[row_idx].contains('╭') {
                continue;
            }
            let prompt_line = &lines[row_idx + 1];
            let Some(open) = prompt_line.find('│') else {
                continue;
            };
            let after = &prompt_line[open + '│'.len_utf8()..];
            let Some(close) = after.rfind('│') else {
                continue;
            };
            let mut inner = after[..close].trim();
            // Strip the leading prompt marker (`>` normal mode, `*` yolo mode).
            if let Some(rest) = inner.strip_prefix('>').or_else(|| inner.strip_prefix('*')) {
                inner = rest.trim();
            }
            if inner.is_empty() {
                return Some(String::new());
            }
            // Collect wrapped continuation rows until the bottom border.
            let mut text = inner.to_string();
            for cont in &lines[(row_idx + 2)..num_lines] {
                if cont.contains('╰') || cont.contains('╭') {
                    break;
                }
                let t = cont
                    .trim()
                    .trim_start_matches('│')
                    .trim_end_matches('│')
                    .trim();
                if !t.is_empty() {
                    text.push(' ');
                    text.push_str(t);
                }
            }
            return Some(text);
        }

        None // Input box not found
    }

    /// Extract Codex input text.
    ///
    /// Codex uses `›` (U+203A) as its normal prompt character and `»` (U+00BB)
    /// at Ultra reasoning effort. Placeholder text is rendered with dim
    /// attribute, real user input is not dim.
    ///
    /// Uses vt100's cell-level dim attribute to distinguish placeholder from
    /// real input, avoiding race conditions where ready pattern is still visible
    /// during PTY injection.
    fn get_codex_input_text(&self) -> Option<String> {
        let lines = self.get_screen_lines();
        // The startup composer's placeholder reads as an empty prompt, but
        // input there is held as a draft and an onboarding screen can still
        // take over. Unknown input keeps both launch readiness and delivery
        // waiting until startup is done.
        if is_codex_startup_screen(&lines) {
            return None;
        }

        // Submitted history can contain `›` above a live `»` composer.
        // Search bottom-to-top so the live prompt wins.
        for (row_idx, line) in lines.iter().enumerate().rev() {
            let trimmed = line.trim_start();
            let (prompt_char, text) = if let Some(text) = trimmed.strip_prefix("› ") {
                ("›", text)
            } else if let Some(text) = trimmed.strip_prefix("» ") {
                ("»", text)
            } else {
                continue;
            };
            let text = trim_with_nbsp(text);

            if text.is_empty() {
                return Some(String::new());
            }

            // Dim text = placeholder, not real input.
            match self.is_dim_after_prompt(row_idx as u16, prompt_char) {
                Some(true) => return Some(String::new()),
                Some(false) => return Some(text.to_string()),
                None => {
                    // Can't locate prompt glyph, fall back to ready-pattern logic.
                    if self.is_ready() {
                        return Some(String::new());
                    }
                    return Some(text.to_string());
                }
            }
        }

        // Fallback: if ready pattern visible but prompt not found, assume empty
        if self.is_ready() {
            return Some(String::new());
        }

        None // Prompt not found
    }

    /// Extract Antigravity (`agy`) input text.
    ///
    /// The agy TUI uses a `>` prompt (with or without a trailing space). Only the
    /// bottommost prompt line is considered; scrollback may contain older `> …` lines.
    fn get_antigravity_input_text(&self) -> Option<String> {
        let lines = self.get_screen_lines();

        if let Some((row_idx, text)) = lines.iter().enumerate().rev().find_map(|(row_idx, line)| {
            let trimmed = line.trim_start();
            let after = trimmed.strip_prefix('>')?.trim_start();
            Some((row_idx, trim_with_nbsp(after)))
        }) {
            if text.is_empty() {
                return Some(String::new());
            }

            if is_antigravity_mode_hint(text)
                && self.is_styled_after_prompt(row_idx as u16, ">") == Some(true)
            {
                return Some(String::new());
            }

            return match self.is_dim_after_prompt(row_idx as u16, ">") {
                Some(true) => Some(String::new()),
                Some(false) => Some(text.to_string()),
                None => {
                    if self.is_ready() {
                        Some(String::new())
                    } else {
                        Some(text.to_string())
                    }
                }
            };
        }

        if self.is_ready() {
            return Some(String::new());
        }

        None
    }

    /// Extract Cursor Agent input text.
    ///
    /// Cursor renders a `→` prompt with dim placeholder text while idle.
    /// Submitted or user-entered text uses normal intensity.
    fn get_cursor_input_text(&self) -> Option<String> {
        let lines = self.get_screen_lines();
        for (row_idx, line) in lines.iter().enumerate().rev() {
            let trimmed = line.trim_start();
            if let Some(text) = trimmed.strip_prefix("→ ") {
                let text = trim_with_nbsp(text);
                if text.is_empty() {
                    return Some(String::new());
                }
                return match self.is_dim_after_prompt(row_idx as u16, "→") {
                    Some(true) => Some(String::new()),
                    Some(false) => Some(text.to_string()),
                    None => Some(text.to_string()),
                };
            }
        }
        None
    }

    /// Extract GitHub Copilot CLI input text.
    ///
    /// Copilot has shipped both a `❯` box with `─` borders and a `┃` box
    /// with half-block borders. Anchor to the bottom border near the footer so
    /// prompt-looking text in the transcript cannot be mistaken for input.
    fn get_copilot_input_text(&self) -> Option<String> {
        let lines = self.get_screen_lines();
        for bottom in (0..lines.len()).rev().take(4) {
            let border = lines[bottom].trim();
            let prompt = if border.starts_with('╹') && border.contains('▀') {
                '┃'
            } else if border.chars().count() >= 3 && border.chars().all(|c| c == '─') {
                '❯'
            } else {
                continue;
            };

            for top in (bottom.saturating_sub(12)..bottom).rev() {
                let upper = lines[top].trim();
                let matching_top = if prompt == '┃' {
                    upper.starts_with('╻') && upper.contains('▄')
                } else {
                    upper.chars().count() >= 3 && upper.chars().all(|c| c == '─')
                };
                if !matching_top {
                    continue;
                }
                let Some(first) = lines[top + 1].trim_start().strip_prefix(prompt) else {
                    break;
                };
                let mut text = vec![trim_with_nbsp(first).to_string()];
                for line in &lines[top + 2..bottom] {
                    let continuation = line.trim_start();
                    let continuation = continuation.strip_prefix(prompt).unwrap_or(continuation);
                    text.push(trim_with_nbsp(continuation).to_string());
                }
                return Some(text.join("\n").trim().to_string());
            }
        }
        None
    }

    /// Extract Qoder CLI input text.
    ///
    /// Qoder draws the composer between two `─` rules with a one-line status
    /// footer (`<model> Model · ctx … · <cwd>`) directly below the bottom rule:
    ///
    /// ```text
    ///  Shift+Tab to Accept Edits                 1 MCP server · 21 skills
    /// ────────────────────────────────────────────────────────────────────
    ///  >   Type your message or @path/to/file
    /// ────────────────────────────────────────────────────────────────────
    ///  Qwen3.8-Flash Model · ctx ░░░░░░░░░░ 0% · /path/to/cwd
    /// ```
    ///
    /// A submitted prompt is echoed in the scrollback with the same ` > ` prefix,
    /// so anchor to the last non-empty row (the status footer), require the rule
    /// directly above it, and read the rows between that rule and the one above.
    /// No framed composer (an approval or trust prompt, a menu) is `None`, which
    /// callers treat as "not safe to inject".
    fn get_qoder_input_text(&self) -> Option<String> {
        const PLACEHOLDER: &str = "Type your message or @path/to/file";
        let (_, text) = self.get_ruled_composer(is_dash_rule)?;
        Some(if text == PLACEHOLDER {
            String::new()
        } else {
            text
        })
    }

    /// Vibe's composer has Qoder's frame, but the top rule carries the model and
    /// mode, and there is no placeholder:
    ///
    /// ```text
    /// ──────────────────────────────────────────── mock[off] · accept edits ─
    /// > draft text
    /// ────────────────────────────────────────────────────────────────────────
    /// ~/path/to/cwd                                          ctx        0/68k
    /// ```
    ///
    /// The composer stays drawn (and empty) while a turn runs, with the
    /// activity line (`⠋ Generating… (4s Esc/Ctrl+C to interrupt)`) directly
    /// above it from the prompt until the reply; a narrow window wraps its key
    /// hints onto up to two more rows. That line reads as busy (`None`): Vibe
    /// fires no hook when a turn is interrupted, and its idle cursor blink defeats
    /// output-stability recovery, so the screen is the idle signal. An approval
    /// dialog replaces the composer (also `None`).
    fn get_vibe_input_text(&self) -> Option<String> {
        let (top, text) = self.get_ruled_composer(is_labeled_dash_rule)?;
        let lines = self.get_screen_lines();
        let busy = lines[..top]
            .iter()
            .rev()
            .take(3)
            .take_while(|line| !line.trim().is_empty())
            .any(|line| is_vibe_activity_line(line));
        (!busy).then_some(text)
    }

    /// Top-rule row and text of a `>` composer framed by two `─` rules directly
    /// above the status footer (the last non-empty row). `is_top_rule` matches
    /// the upper rule.
    fn get_ruled_composer(&self, is_top_rule: fn(&str) -> bool) -> Option<(usize, String)> {
        let lines = self.get_screen_lines();
        let status = lines.iter().rposition(|line| !line.trim().is_empty())?;
        let bottom = status.checked_sub(1)?;
        if !is_dash_rule(&lines[bottom]) || is_dash_rule(&lines[status]) {
            return None;
        }
        let top = (bottom.saturating_sub(12)..bottom)
            .rev()
            .find(|&row| is_top_rule(&lines[row]))?;
        let first = lines.get(top + 1)?.trim_start().strip_prefix('>')?;
        if top + 1 >= bottom {
            return None;
        }
        let mut text = vec![trim_with_nbsp(first).to_string()];
        for line in &lines[top + 2..bottom] {
            text.push(trim_with_nbsp(line).to_string());
        }
        Some((top, text.join("\n").trim().to_string()))
    }

    /// Check and perform periodic dump if 5 seconds elapsed
    /// Returns true if dump was performed
    pub fn check_periodic_dump(&mut self, tool: &str, inject_port: u16, label: &str) -> bool {
        if !self.debug_enabled {
            return false;
        }

        if self.debug_last_dump.elapsed().as_secs() >= 5 {
            self.dump_screen(tool, inject_port, label);
            self.debug_last_dump = Instant::now();
            return true;
        }

        false
    }

    /// Dump screen state to debug log (when HCOM_PTY_DEBUG=1)
    pub fn dump_screen(&mut self, tool: &str, inject_port: u16, label: &str) {
        if !self.debug_enabled {
            return;
        }

        self.debug_counter += 1;

        let screen = self.parser.screen();
        let (rows, cols) = screen_size(screen);
        let cursor = screen.cursor_position();

        let mut output = String::new();
        output.push_str(&format!(
            "\n=== SCREEN DUMP {}: {} ===\n",
            self.debug_counter, label
        ));
        output.push_str(&format!("Tool: {}\n", tool));
        output.push_str(&format!("Ready patterns: {:?}\n", self.ready_patterns));
        output.push_str(&format!("Inject port: {}\n", inject_port));
        output.push_str(&format!("Screen size: {}x{}\n", rows, cols));
        output.push_str(&format!("Cursor: ({}, {})\n", cursor.0, cursor.1));
        output.push_str(&format!("Waiting approval: {}\n", self.waiting_approval));
        output.push_str(&format!(
            "Last output: {}ms ago\n",
            self.last_output.elapsed().as_millis()
        ));

        // Screen content (non-empty lines only)
        output.push_str("Screen content (non-empty lines):\n");
        let lines = self.get_screen_lines();
        for (i, line) in lines.iter().enumerate() {
            let trimmed = line.trim_end();
            if !trimmed.is_empty() {
                output.push_str(&format!("  {:3}: {}\n", i, trimmed));

                // Show the parser's cell attributes for input rows so styling
                // loss can be distinguished from a display-only terminal bug.
                if let Some(pc) = debug_prompt_glyph(tool, trimmed)
                    && let Some(attrs) = self.debug_cell_attrs_after_prompt(i as u16, pc)
                {
                    output.push_str(&format!("       Cell attrs: [{}] {}\n", pc, attrs));
                }
            }
        }

        // Status checks
        output.push_str(&format!("is_ready(): {}\n", self.is_ready()));
        output.push_str(&format!(
            "is_output_stable(1000): {}\n",
            self.is_output_stable(1000)
        ));
        output.push_str(&format!(
            "is_prompt_empty({}): {}\n",
            tool,
            self.is_prompt_empty(tool)
        ));
        if let Some(text) = self.get_input_box_text(tool) {
            output.push_str(&format!("get_input_box_text: {:?}\n", text));
        } else {
            output.push_str("get_input_box_text: None\n");
        }
        output.push('\n');

        self.debug_log(&output);
    }

    /// Get screen state as JSON for TCP query responses.
    pub fn get_screen_dump(&self, tool: &str, _inject_port: u16) -> String {
        let screen = self.parser.screen();
        let (rows, cols) = screen_size(screen);
        let cursor = screen.cursor_position();

        let lines: Vec<String> = self
            .get_screen_lines()
            .into_iter()
            .map(|l| l.trim_end().to_string())
            .collect();

        let input_text = self.get_input_box_text(tool);

        // Manual JSON — no serde dependency needed
        let mut j = String::from("{\n");
        // lines array
        j.push_str("  \"lines\": [");
        for (i, line) in lines.iter().enumerate() {
            if i > 0 {
                j.push_str(", ");
            }
            j.push_str(&json_escape(line));
        }
        j.push_str("],\n");
        j.push_str(&format!("  \"size\": [{}, {}],\n", rows, cols));
        j.push_str(&format!("  \"cursor\": [{}, {}],\n", cursor.0, cursor.1));
        j.push_str(&format!("  \"ready\": {},\n", self.is_ready()));
        // null when no composer was read (no parser for this tool, or a menu
        // in its place): unknown, which scripts must not read as "has text".
        let prompt_empty = match &input_text {
            Some(text) => text.is_empty().to_string(),
            None => "null".to_string(),
        };
        j.push_str(&format!("  \"prompt_empty\": {prompt_empty},\n"));
        match input_text {
            Some(ref t) => j.push_str(&format!("  \"input_text\": {}\n", json_escape(t))),
            None => j.push_str("  \"input_text\": null\n"),
        }
        j.push_str("}\n");
        j
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exit_tail_reaches_into_scrollback_but_visible_tail_does_not() {
        let mut t = make_tracker(10, 40, "");
        let out: String = (1..=30).map(|i| format!("line {i}\r\n")).collect();
        t.process(out.as_bytes());
        let visible = t.visible_tail(20, 2000).unwrap();
        assert!(visible.starts_with("line 22\n"), "{visible}");
        let tail = t.exit_tail(20, 2000).unwrap();
        assert!(
            tail.starts_with("line 12\n") && tail.ends_with("line 30"),
            "{tail}"
        );
        assert_eq!(t.parser.screen().scrollback(), 0);
    }

    /// Helper: create tracker without debug/config dependencies
    fn make_tracker(rows: u16, cols: u16, ready_pattern: &str) -> ScreenTracker {
        let patterns: &[&str] = if ready_pattern.is_empty() {
            &[]
        } else {
            &[ready_pattern]
        };
        make_tracker_with(rows, cols, patterns)
    }

    /// Tracker using a tool's real `ready_patterns` from its IntegrationSpec.
    fn make_tool_tracker(rows: u16, cols: u16, tool: crate::tool::Tool) -> ScreenTracker {
        make_tracker_with(rows, cols, tool.ready_patterns())
    }

    fn make_tracker_with(rows: u16, cols: u16, ready_patterns: &[&str]) -> ScreenTracker {
        ScreenTracker {
            parser: new_parser(rows, cols),
            vt_compat: crate::pty::vt_compat::VtCompat::new(),
            rows,
            cols,
            ready_patterns: ready_patterns.iter().map(|p| p.to_string()).collect(),
            waiting_approval: false,
            last_child_title: None,
            last_output: Instant::now(),
            last_change: Instant::now(),
            output_buffer: Vec::new(),
            debug_enabled: false,
            debug_file: None,
            debug_counter: 0,
            debug_last_dump: Instant::now(),
            debug_last_flag_check: Instant::now(),
            debug_flag_path: std::path::PathBuf::new(),
            instance_name: None,
        }
    }

    #[test]
    fn mouse_tracking_follows_the_childs_sgr_requests() {
        use crate::pty::console_input::MouseTracking;
        let mut t = make_tracker(24, 80, "");
        assert_eq!(t.mouse_tracking(), MouseTracking::Off);
        // Tracking without SGR encoding can't be reported as SGR.
        t.process(b"\x1b[?1000h");
        assert_eq!(t.mouse_tracking(), MouseTracking::Off);
        t.process(b"\x1b[?1006h");
        assert_eq!(t.mouse_tracking(), MouseTracking::PressRelease);
        t.process(b"\x1b[?1002h");
        assert_eq!(t.mouse_tracking(), MouseTracking::ButtonMotion);
        t.process(b"\x1b[?1003h");
        assert_eq!(t.mouse_tracking(), MouseTracking::AnyMotion);
        t.process(b"\x1b[?1003l");
        assert_eq!(t.mouse_tracking(), MouseTracking::Off);
    }

    #[test]
    fn sanitize_child_title_strips_controls_and_collapses_whitespace() {
        assert_eq!(
            sanitize_child_title("  Working\t\non   task  "),
            "Working on task"
        );
        // Embedded ESC / BEL (the only bytes that could break out of our OSC)
        // are dropped; the harmless leftover text stays.
        assert_eq!(sanitize_child_title("a\x1b]2;evil\x07b"), "a]2;evilb");
        assert_eq!(sanitize_child_title(""), "");
    }

    #[test]
    fn sanitize_child_title_bounds_length() {
        let long = "x".repeat(MAX_CHILD_TITLE_CHARS + 50);
        assert_eq!(
            sanitize_child_title(&long).chars().count(),
            MAX_CHILD_TITLE_CHARS
        );
    }

    #[test]
    fn process_captures_child_osc_title() {
        let mut t = make_tracker(24, 80, "");
        assert_eq!(t.child_title(), None);
        t.process(b"before\x1b]0;\xe2\xa0\x8b Working\x07after");
        assert_eq!(t.child_title(), Some("⠋ Working"));
    }

    #[test]
    fn child_title_keeps_last_complete_through_eviction() {
        let mut t = make_tracker(24, 80, "");
        t.process(b"\x1b]0;First title\x07");
        assert_eq!(t.child_title(), Some("First title"));
        // Flood past the 4KB rolling buffer with plain output containing no
        // complete title; the last good title must survive rather than clear.
        t.process(&vec![b'.'; 8192]);
        assert_eq!(t.child_title(), Some("First title"));
    }

    // ---- vt100 panic containment (issue #73) ----

    #[test]
    fn process_survives_vt100_wide_char_resize_panic() {
        // A double-width (wide) character whose continuation cell gets
        // truncated by a downward resize used to panic inside vt100
        // (upstream doy/vt100-rust#28: `Row::clear_wide` indexes one past
        // the row's new length) the next time that cell was erased. That
        // panic used to unwind straight through `process`/`resize` and kill
        // the PTY wrapper (hcom issue #73, observed as repeated
        // `stopped by pty: closed` on real Codex sessions). It must now be
        // fixed by the dependency without requiring a parser reset.
        let mut t = make_tracker(3, 10, "");

        t.process(b"keep");

        // Wide CJK char printed so it spans the last two columns (8, 9).
        t.process(b"\x1b[1;9H");
        t.process("\u{4e2d}".as_bytes());

        // Shrink to 9 columns: the continuation cell (old col 9) is
        // truncated away, orphaning the wide flag on the new last column.
        t.resize(3, 9);

        // Erase-in-line on that orphaned wide cell is what panicked upstream.
        t.process(b"\x1b[1;9H\x1b[K");

        // A reset would silently erase this unrelated text. Check preservation,
        // not merely survival through the tracker's panic containment.
        assert_eq!(t.cols(), 9);
        assert!(t.parser.screen().contents().contains("keep"));
        t.process(b"still alive\r\n");
    }

    #[test]
    fn height_resize_preserves_bottom_prompt_and_dim_attributes() {
        let mut t = make_tracker(4, 20, "");
        t.process(b"\x1b[3;1Habove\x1b[4;1H\x1b[2mprompt\x1b[0m");

        t.resize(2, 20);

        let screen = t.parser.screen();
        assert_eq!(screen_size(screen), (2, 20));
        assert_eq!(screen.cursor_position(), (1, 6));
        assert_eq!(screen.contents(), "above\nprompt");
        assert!(screen.cell(1, 0).unwrap().dim());

        t.resize(4, 20);
        let screen = t.parser.screen();
        assert_eq!(screen.cursor_position(), (3, 6));
        assert_eq!(screen.cell(3, 0).unwrap().contents(), "p");
        assert!(screen.cell(3, 0).unwrap().dim());
    }

    #[test]
    fn resize_resets_the_previous_scroll_region() {
        let mut t = make_tracker(4, 20, "");
        t.process(b"\x1b[2;3r");
        t.resize(5, 20);
        t.process(b"\x1b[2;1H\x1b[99B");
        assert_eq!(t.parser.screen().cursor_position(), (4, 0));
    }

    #[test]
    fn tiny_and_zero_size_resizes_remain_usable() {
        let mut t = make_tracker(3, 10, "");
        for (rows, cols) in [(1, 1), (0, 0), (2, 1), (1, 2), (3, 10)] {
            t.resize(rows, cols);
            t.process("\x1b[H中\x1b[2J\x1b[Hx".as_bytes());
            assert_eq!(screen_size(t.parser.screen()), (rows.max(1), cols.max(1)));
            assert_eq!((t.rows, t.cols), (rows.max(1), cols.max(1)));
            assert_eq!(t.parser.screen().cell(0, 0).unwrap().contents(), "x");
        }
    }

    // ---- text_before_cursor ----

    #[test]
    fn text_before_cursor_follows_focus_not_visible_text() {
        let mut t = make_tracker(24, 80, "");
        t.process("\x1b[14;4H\u{2503}  <hcom>".as_bytes());
        assert_eq!(
            t.text_before_cursor().as_deref(),
            Some("   \u{2503}  <hcom>")
        );
        // A dialog with an input takes the cursor, one without hides it. The
        // composer's text is still on screen in both.
        t.process(b"\x1b[9;25H");
        assert_eq!(t.text_before_cursor().unwrap().trim(), "");
        t.process(b"\x1b[14;13H\x1b[?25l");
        assert_eq!(t.text_before_cursor(), None);
    }

    // ---- is_ready ----

    #[test]
    fn is_ready_when_pattern_visible() {
        let mut t = make_tracker(24, 80, "? for shortcuts");
        t.process(b"Some output\r\n? for shortcuts\r\n");
        assert!(t.is_ready());
    }

    #[test]
    fn claude_is_ready_in_every_permission_mode_footer() {
        for footer in [
            "  \u{23F8} manual mode on \u{00B7} ? for shortcuts \u{00B7} \u{2190} for agents",
            "  \u{23F5}\u{23F5} accept edits on (shift+tab to cycle) \u{00B7} \u{2190} for agents",
            "  \u{23F8} plan mode on (shift+tab to cycle)",
            "  \u{23F5}\u{23F5} auto mode on (shift+tab to cycle)",
            "  \u{23F5}\u{23F5} don't ask on (shift+tab to cycle)",
            "  \u{23F5}\u{23F5} bypass permissions on (shift+tab to cycle)",
            "  \u{23F5}\u{23F5} accept edits on (meta+m to cycle)",
        ] {
            let mut t = make_tool_tracker(24, 80, crate::tool::Tool::Claude);
            t.process(format!("\u{276F} \r\n{footer}\r\n").as_bytes());
            assert!(t.is_ready(), "footer not ready: {footer}");
        }
    }

    #[test]
    fn claude_trust_dialog_is_not_ready() {
        let mut t = make_tool_tracker(24, 80, crate::tool::Tool::Claude);
        t.process(
            "Quick safety check: Is this a project you created or one you trust?\r\n\
             \u{276F} 1. Yes, I trust this folder\r\n  2. No, exit\r\n\
             Enter to confirm \u{00B7} Esc to cancel\r\n"
                .as_bytes(),
        );
        assert!(!t.is_ready());
    }

    #[test]
    fn is_ready_false_when_pattern_absent() {
        let mut t = make_tracker(24, 80, "? for shortcuts");
        t.process(b"Some output\r\nno pattern here\r\n");
        assert!(!t.is_ready());
    }

    #[test]
    fn is_ready_true_when_no_pattern_configured() {
        let t = make_tracker(24, 80, "");
        assert!(t.is_ready());
    }

    // ---- Codex approval detection ----

    #[test]
    fn detects_action_required_title() {
        let mut t = make_tracker(24, 80, "");
        assert!(!t.is_waiting_approval());
        t.process(b"\x1b]0;[ ! ] Action Required | proj | Working\x07");
        assert!(t.is_waiting_approval());
    }

    #[test]
    fn detects_hidden_action_required_title() {
        let mut t = make_tracker(24, 80, "");
        t.process(b"\x1b]2;[ . ] Action Required | proj | Working\x1b\\");
        assert!(t.is_waiting_approval());
    }

    #[test]
    fn title_refresh_clears_approval() {
        let mut t = make_tracker(24, 80, "");
        t.process(b"\x1b]0;[ ! ] Action Required | proj | Working\x07");
        assert!(t.is_waiting_approval());
        t.process(b"\x1b]0;proj | Working\x07");
        assert!(!t.is_waiting_approval());
    }

    #[test]
    fn detects_title_split_across_process_calls() {
        let mut t = make_tracker(24, 80, "");
        t.process(b"\x1b]0;[ ! ] Action");
        assert!(!t.is_waiting_approval());
        t.process(b" Required | proj | Working\x07");
        assert!(t.is_waiting_approval());
    }

    #[test]
    fn action_required_body_text_does_not_trigger() {
        let mut t = make_tracker(24, 80, "");
        t.process(b"Action Required is ordinary agent output\r\n");
        assert!(!t.is_waiting_approval());
    }

    #[test]
    fn clear_approval_resets_title_state() {
        let mut t = make_tracker(24, 80, "");
        t.process(b"\x1b]0;[ ! ] Action Required | proj | Working\x07");
        assert!(t.is_waiting_approval());
        t.clear_approval();
        assert!(!t.is_waiting_approval());
    }

    #[test]
    fn codex_detects_visible_approval_dialog() {
        let mut t = make_tracker(24, 80, "");
        t.process(b"Run command\r\nAllow command?\r\nPress enter to confirm or esc to cancel\r\n");
        assert!(t.is_codex_approval_visible());
    }

    #[test]
    fn codex_transcript_viewer_is_not_approval() {
        let mut t = make_tracker(24, 80, "");
        t.process("Transcript\r\n↑/↓ to scroll  q to quit  esc to edit prev\r\n".as_bytes());
        assert!(!t.is_codex_approval_visible());
    }

    // ---- Antigravity approval detection ----

    #[test]
    fn antigravity_detects_approval_prompt() {
        let mut t = make_tracker(24, 80, "");
        assert!(!t.is_antigravity_approval_visible());
        t.process(
            b"Requesting permission for: hcom list --name lida\r\nDo you want to proceed?\r\n",
        );
        assert!(t.is_antigravity_approval_visible());
    }

    #[test]
    fn antigravity_no_false_positive_without_marker() {
        let mut t = make_tracker(24, 80, "");
        t.process(b"> hello world\r\nrunning hcom list\r\n");
        assert!(!t.is_antigravity_approval_visible());
    }

    #[test]
    fn antigravity_marker_alone_does_not_trigger() {
        let mut t = make_tracker(24, 80, "");
        t.process(b"agent said: Requesting permission for: something earlier\r\n> idle\r\n");
        assert!(!t.is_antigravity_approval_visible());
    }

    #[test]
    fn antigravity_detects_via_control_footer() {
        let mut t = make_tracker(24, 80, "");
        t.process(
            b"Requesting permission for: rm -rf /tmp/x\r\n  1. Yes\r\n  2. No\r\n  tab Amend . e edit command\r\n",
        );
        assert!(t.is_antigravity_approval_visible());
    }

    #[test]
    fn antigravity_detects_run_command_dialog() {
        // agy 1.2.16 run_command prompt, as rendered in a 69-column pane.
        let mut t = make_tracker(21, 69, "");
        t.process(
            "Requesting permission for:\r\n   env | grep -E x\r\n\r\nRun this command?\r\n> 1. Yes, run command\r\n  4. No, cancel\r\n".as_bytes(),
        );
        assert!(t.is_antigravity_approval_visible());

        let mut t = make_tracker(21, 69, "");
        t.process(
            "Requesting permission for:\r\n  ls\r\n  \u{2191}/\u{2193} Navigate \u{b7} tab Amend \u{b7} ctrl+g edit/expand command\r\n".as_bytes(),
        );
        assert!(t.is_antigravity_approval_visible());
    }

    #[test]
    fn antigravity_detects_dialog_with_marker_scrolled_off() {
        let mut t = make_tracker(6, 69, "");
        t.process(
            "Run this command?\r\n> 1. Yes, run command\r\n  4. No, cancel\r\n\r\n  \u{2191}/\u{2193} Navigate \u{b7} tab Amend \u{b7} ctrl+g edit/expand command\r\nesc to cancel".as_bytes(),
        );
        assert!(t.is_antigravity_approval_visible());
    }

    #[test]
    fn antigravity_question_in_chatter_does_not_trigger() {
        let mut t = make_tracker(24, 80, "");
        t.process(b"Requesting permission for: x was mentioned. Run this command? maybe\r\n");
        assert!(!t.is_antigravity_approval_visible());
    }

    #[test]
    fn rep_and_hpa_keep_tracker_in_sync_with_terminal() {
        // agy draws runs with REP and positions with HPA; vt100 ignores both, so
        // without normalization the relative moves that follow land elsewhere.
        let mut t = make_tool_tracker(4, 30, crate::tool::Tool::Antigravity);
        t.process("\u{2500}\x1b[29b\r\n> \x1b[20`label\x1b[16`x\x1b[3D<\r\n".as_bytes());
        let lines = t.get_screen_lines();
        assert_eq!(lines[0], "\u{2500}".repeat(30));
        assert_eq!(lines[1], ">            < x   label");
    }

    // ---- Cursor approval detection ----

    #[test]
    fn cursor_detects_approval_prompt() {
        let mut t = make_tracker(24, 80, "");
        assert!(!t.is_cursor_approval_visible());
        // Real cursor shell-approval menu (captured live).
        t.process(
            b"Run this command?\r\nNot in allowlist: uptime\r\n  Run (once) (y)\r\n  Auto-run everything (shift+tab)\r\n  Skip (esc or n)\r\n",
        );
        assert!(t.is_cursor_approval_visible());
    }

    #[test]
    fn cursor_question_alone_does_not_trigger() {
        // The question text in narration/scrollback without the menu footer
        // must not flip approval on.
        let mut t = make_tracker(24, 80, "");
        t.process(b"I'll ask: Run this command? then proceed.\r\n> idle\r\n");
        assert!(!t.is_cursor_approval_visible());
    }

    #[test]
    fn cursor_no_false_positive_without_question() {
        let mut t = make_tracker(24, 80, "");
        t.process(b"> hello world\r\nrunning a build\r\n");
        assert!(!t.is_cursor_approval_visible());
    }

    // ---- Claude subagent navigator detection ----
    // Fixtures are faithful bottom-of-screen captures from Claude Code v2.1.218.

    /// Render `lines` top-to-bottom onto the screen (index i -> row i).
    fn render_rows(t: &mut ScreenTracker, lines: &[&str]) {
        t.process(lines.join("\r\n").as_bytes());
    }

    #[test]
    fn claude_subagent_nav_detected_when_focused_in() {
        // Danger state: navigated into the subagent — its own input box is shown
        // (labeled with the task, not the session) with the navigator focused.
        let mut t = make_tracker(31, 67, "");
        let mut lines = vec![""; 24];
        lines.extend_from_slice(&[
            "───────────────────────────────────────────── Run echo and sleep ──",
            "❯",
            "───────────────────────────────────────────────────────────────────",
            "  Enter to view · x to clear                                   /rc",
            "",
            "  ◯ main",
            "❯ ⏺ general-purpose  Run echo and sleep        16s · ↓ 26.7k tokens",
        ]);
        render_rows(&mut t, &lines);
        assert!(t.is_claude_subagent_nav_visible());
    }

    #[test]
    fn claude_subagent_nav_detected_while_browsing_list() {
        // Navigator has focus, browsing the list (a different build's hint line).
        let mut t = make_tracker(31, 67, "");
        let mut lines = vec![""; 26];
        lines.extend_from_slice(&[
            "  ↑/↓ to select · Enter to view                                /rc",
            "",
            "❯ ⏺ main",
            "  ◯ general-purpose  Run echo and sleep         9s · ↓ 26.6k tokens",
        ]);
        render_rows(&mut t, &lines);
        assert!(t.is_claude_subagent_nav_visible());
    }

    #[test]
    fn claude_passive_peek_with_root_focused_is_not_gated() {
        // Auto-peek right after a background launch: the agent/token row is
        // present but there is NO "Enter to view" hint and the ROOT box holds
        // focus — injecting there is correct, so this must NOT be gated.
        let mut t = make_tracker(31, 67, "");
        let mut lines = vec![""; 26];
        lines.extend_from_slice(&[
            "  ⏵⏵ auto mode on (shift+tab to cycle) · ← 1 agent · esc to inter…",
            "                                                               /rc",
            "  ⏺ main",
            "  ◯ general-purpose  Run echo and sleep         2s · ↑ 26.1k tokens",
        ]);
        render_rows(&mut t, &lines);
        assert!(!t.is_claude_subagent_nav_visible());
    }

    #[test]
    fn claude_collapsed_footer_after_subagent_done_is_not_gated() {
        // Subagent finished and the navigator collapsed to the plain footer:
        // no agent/token row, no hint. Proves gating cannot outlast the nav.
        let mut t = make_tracker(31, 67, "");
        let mut lines = vec![""; 26];
        lines.extend_from_slice(&[
            "─────────────────────────────────────── set-default-model-sonnet ──",
            "❯",
            "───────────────────────────────────────────────────────────────────",
            "  ⏵⏵ auto mode on (shift+tab to cycle) · ← 1 agent             /rc",
        ]);
        render_rows(&mut t, &lines);
        assert!(!t.is_claude_subagent_nav_visible());
    }

    #[test]
    fn claude_plain_footer_token_counter_is_not_gated() {
        // The plain footer's session token counter ("47408 tokens") has no
        // direction arrow, so the agent-row anchor must not match it.
        let mut t = make_tracker(31, 67, "");
        let mut lines = vec![""; 26];
        lines.extend_from_slice(&[
            "                                                       47408 tokens",
            "─────────────────────────────────────────────────────── claude ──",
            "❯",
            "  ⏵⏵ auto mode on (shift+tab to cycle) · ← 1 agent             /rc",
        ]);
        render_rows(&mut t, &lines);
        assert!(!t.is_claude_subagent_nav_visible());
    }

    #[test]
    fn claude_subagent_nav_in_scrollback_is_ignored() {
        // Both markers present, but only near the TOP (older scrollback that has
        // scrolled up); the live navigator is pinned to the bottom, so a settled
        // root prompt below it must not be gated.
        let mut t = make_tracker(30, 80, "");
        let mut lines = vec![
            "❯ ⏺ general-purpose  old task    9s · ↓ 5.2k tokens",
            "  Enter to view · x to clear",
        ];
        lines.extend(std::iter::repeat_n("", 26));
        lines.push("╭──────────────────────────────────────────────╮");
        lines.push("│ ❯                                              │");
        render_rows(&mut t, &lines);
        assert!(!t.is_claude_subagent_nav_visible());
    }

    #[test]
    fn claude_session_switcher_placeholder_is_parsed_from_input_box() {
        let mut t = make_tracker(31, 67, "");
        let mut lines = vec![""; 27];
        lines.extend_from_slice(&[
            "───────────────────────────────────────────────────────────────────",
            "❯ describe a task for a new session",
            "───────────────────────────────────────────────────────────────────",
            "  ⏵⏵ auto mode · enter to collapse · ? for shortcuts",
        ]);
        render_rows(&mut t, &lines);
        assert_eq!(
            t.get_input_box_text("claude").as_deref(),
            Some("describe a task for a new session")
        );
        assert!(t.is_claude_session_switcher_visible());
    }

    #[test]
    fn claude_dim_session_switcher_placeholder_is_detected_before_discard() {
        let mut t = make_tracker(24, 80, "");
        t.process(format!("{}\r\n", "─".repeat(80)).as_bytes());
        let mut data = Vec::new();
        data.extend_from_slice("❯ ".as_bytes());
        data.extend_from_slice(b"\x1b[2m");
        data.extend_from_slice(b"describe a task for a new session");
        data.extend_from_slice(b"\x1b[0m\r\n");
        t.process(&data);
        t.process(format!("{}\r\n", "─".repeat(80)).as_bytes());

        assert_eq!(t.get_input_box_text("claude"), Some(String::new()));
        assert!(t.is_claude_session_switcher_visible());
    }

    #[test]
    fn claude_session_switcher_markers_in_scrolled_chat_do_not_replace_input_text() {
        // Ordinary conversation, scrolled mid-screen, that discusses/quotes the
        // switcher UI must not be mistaken for the input-box placeholder.
        let mut t = make_tracker(31, 67, "");
        let mut lines = vec![""; 10];
        lines.push("⏺ The header shows \"2 awaiting input · 0 working · 1 completed\"");
        lines.push("  and the box placeholder reads \"describe a task for a new session\".");
        lines.resize(27, "");
        lines.push("───────────────────────────────────────────────────────────────────");
        lines.push("❯");
        lines.push("───────────────────────────────────────────────────────────────────");
        lines.push("  ⏵⏵ auto mode on (shift+tab to cycle) · ← 1 agent             /rc");
        render_rows(&mut t, &lines);
        assert_eq!(t.get_input_box_text("claude"), Some(String::new()));
    }

    // ---- Codex input extraction ----

    #[test]
    fn codex_extracts_text_after_prompt() {
        let mut t = make_tracker(24, 80, "? for shortcuts");
        t.process("› hello world\r\n".as_bytes());
        assert_eq!(t.get_codex_input_text(), Some("hello world".to_string()));
    }

    #[test]
    fn codex_empty_prompt() {
        let mut t = make_tracker(24, 80, "? for shortcuts");
        t.process("› \r\n".as_bytes());
        assert_eq!(t.get_codex_input_text(), Some(String::new()));
    }

    #[test]
    fn codex_ultra_dim_placeholder_wins_over_submitted_history() {
        let mut t = make_tracker(24, 80, "? for shortcuts");
        t.process("› submitted prompt\r\n» \x1b[2mAsk Codex to do anything\x1b[0m\r\n".as_bytes());

        assert_eq!(t.get_codex_input_text(), Some(String::new()));
        assert!(t.is_prompt_empty("codex"));
    }

    #[test]
    fn codex_ultra_prompt_satisfies_ready_pattern() {
        let mut t = make_tool_tracker(24, 80, crate::tool::Tool::Codex);
        t.process("» \x1b[2mAsk Codex to do anything\x1b[0m\r\n".as_bytes());

        assert!(t.is_ready());
        assert!(t.is_prompt_empty("codex"));
    }

    #[test]
    fn codex_ultra_non_dim_draft_wins_over_submitted_history() {
        let mut t = make_tracker(24, 80, "? for shortcuts");
        t.process("› submitted prompt\r\n» Summarize recent commits\r\n".as_bytes());

        assert_eq!(
            t.get_codex_input_text(),
            Some("Summarize recent commits".to_string())
        );
        assert!(!t.is_prompt_empty("codex"));
    }

    #[test]
    fn codex_not_ready_while_startup_header_is_loading() {
        let header = |directory: &str| {
            format!(
                "  >_ OpenAI Codex (v0.162.1)\r\n     {directory}\r\n\r\n\
                 \u{203a} \x1b[2mAsk Codex to do anything\x1b[0m\r\n  ? for shortcuts\r\n"
            )
        };
        let mut t = make_tracker(24, 80, "? for shortcuts");
        t.process(header("loading").as_bytes());
        assert!(!t.is_ready(), "composer drawn during startup is not ready");
        assert!(t.is_codex_startup_loading());
        assert_eq!(
            t.get_codex_input_text(),
            None,
            "a startup draft is not an empty prompt"
        );

        let mut t = make_tracker(24, 80, "? for shortcuts");
        t.process(header("~/Dev/hook-comms-public").as_bytes());
        assert!(t.is_ready());
        assert_eq!(t.get_codex_input_text(), Some(String::new()));

        // A folder-trust screen over the composer, stale ready row included.
        t.process(
            "\u{203a} 1. Open restricted\r\n  2. Quit\r\n  enter continue \u{b7} esc quit\r\n"
                .as_bytes(),
        );
        assert!(!t.is_ready(), "onboarding screen is not ready");
        assert!(
            !t.is_codex_startup_loading(),
            "a screen awaiting an answer is not loading"
        );
        assert_eq!(t.get_codex_input_text(), None);
    }

    #[test]
    fn codex_not_ready_on_update_prompt() {
        let mut t = make_tracker(24, 80, "? for shortcuts");
        t.process(
            "  Update available \u{b7} 0.159.2 \u{2192} 0.162.1\r\n\r\n\
             \u{203a} 1. Update now (runs `npm install -g @openai/codex`)\r\n\
             \x20 2. Skip\r\n  3. Skip until next version\r\n\r\n\
             \x20 enter continue \u{b7} esc skip\r\n"
                .as_bytes(),
        );
        assert!(
            !t.is_ready(),
            "the update menu's `›` row is not the composer"
        );
        assert!(!t.is_codex_startup_loading());
        assert_eq!(t.get_codex_input_text(), None);
    }

    #[test]
    fn codex_no_prompt_no_ready() {
        let t = make_tracker(24, 80, "? for shortcuts");
        assert_eq!(t.get_codex_input_text(), None);
    }

    #[test]
    fn codex_dim_placeholder_with_ready_returns_empty() {
        // Codex shows dim placeholder text when idle + ready pattern visible
        // Should return empty (it's placeholder, not real input)
        let mut t = make_tracker(24, 80, "? for shortcuts");
        // SGR 2 = dim, SGR 0 = reset
        let mut data = Vec::new();
        data.extend_from_slice("› ".as_bytes());
        data.extend_from_slice(b"\x1b[2m"); // dim on
        data.extend_from_slice(b"Improve docs");
        data.extend_from_slice(b"\x1b[0m"); // reset
        data.extend_from_slice(b"\r\n? for shortcuts\r\n");
        t.process(&data);
        assert_eq!(t.get_codex_input_text(), Some(String::new()));
    }

    #[test]
    fn codex_non_dim_text_with_ready_returns_text() {
        // Injected text is NOT dim, even if ready pattern still visible (race condition)
        // Should return the text (it's real input, not placeholder)
        let mut t = make_tracker(24, 80, "? for shortcuts");
        // Non-dim text after prompt, ready pattern on next line
        t.process("› <hcom>test message</hcom>\r\n? for shortcuts\r\n".as_bytes());
        // Current bug: returns empty because is_ready()=true
        // After fix: should return the actual text
        assert_eq!(
            t.get_codex_input_text(),
            Some("<hcom>test message</hcom>".to_string())
        );
    }

    #[test]
    fn codex_debug_attrs_cover_both_prompt_glyphs() {
        let mut normal = make_tracker(24, 80, "? for shortcuts");
        normal.process("› compare A » B\r\n".as_bytes());
        let normal_line = normal.get_screen_lines()[0].clone();
        assert_eq!(debug_prompt_glyph("codex", &normal_line), Some("›"));
        let normal_attrs = normal.debug_cell_attrs_after_prompt(0, "›").unwrap();
        assert!(normal_attrs.contains("c:-"));

        let mut ultra = make_tracker(24, 80, "? for shortcuts");
        ultra.process("» \x1b[2mcompare A › B\x1b[0m\r\n".as_bytes());
        let ultra_line = ultra.get_screen_lines()[0].clone();
        assert_eq!(debug_prompt_glyph("codex", &ultra_line), Some("»"));
        let ultra_attrs = ultra.debug_cell_attrs_after_prompt(0, "»").unwrap();
        assert!(ultra_attrs.contains("c:D"));
    }

    #[test]
    fn codex_debug_dump_writes_ultra_prompt_attrs() {
        let log = tempfile::NamedTempFile::new().unwrap();
        let mut t = make_tracker(24, 80, "? for shortcuts");
        t.debug_enabled = true;
        t.debug_file = Some(log.reopen().unwrap());
        t.process("» \x1b[2mAsk Codex to do anything\x1b[0m\r\n".as_bytes());

        t.dump_screen("codex", 0, "test");

        let output = std::fs::read_to_string(log.path()).unwrap();
        assert!(output.contains("Cell attrs: [»] A:D"));
    }

    // ---- Cursor input extraction ----

    #[test]
    fn copilot_extracts_current_framed_prompt() {
        let mut t = make_tracker(24, 80, "/ commands");
        let mut lines = vec![""; 19];
        lines.extend_from_slice(&[
            " ~/Dev/project                                      Session: 0 AIC used",
            "────────────────────────────────────────────────────────────────────────────────",
            "❯ hello copilot",
            "────────────────────────────────────────────────────────────────────────────────",
            " ← open sidebar · / commands · ? help                              Auto",
        ]);
        render_rows(&mut t, &lines);
        assert_eq!(t.get_copilot_input_text().as_deref(), Some("hello copilot"));
        assert!(!t.is_prompt_empty("copilot"));
    }

    #[test]
    fn copilot_extracts_half_block_prompt() {
        let mut t = make_tracker(24, 80, "/ commands");
        let mut lines = vec![""; 20];
        lines.extend_from_slice(&[
            "╻▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄",
            "┃",
            "╹▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀",
            " @ files · # issues               / commands                     Auto",
        ]);
        render_rows(&mut t, &lines);
        assert_eq!(t.get_copilot_input_text().as_deref(), Some(""));
        assert!(t.is_prompt_empty("copilot"));
    }

    #[test]
    fn copilot_ignores_prompt_glyph_in_transcript() {
        let mut t = make_tracker(24, 80, "/ commands");
        let mut lines = vec![""; 18];
        lines.extend_from_slice(&[
            "❯ Thought for 4s … ┃",
            "╻▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄",
            "┃ actual draft",
            "╹▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀",
            " @ files · # issues               / commands                     Auto",
            "",
        ]);
        render_rows(&mut t, &lines);
        assert_eq!(t.get_copilot_input_text().as_deref(), Some("actual draft"));
    }

    #[test]
    fn cursor_extracts_non_dim_text_after_prompt() {
        let mut t = make_tracker(24, 80, "");
        t.process("→ <hcom>\r\n".as_bytes());
        assert_eq!(t.get_cursor_input_text(), Some("<hcom>".to_string()));
    }

    #[test]
    fn cursor_dim_placeholder_returns_empty() {
        let mut t = make_tracker(24, 80, "");
        let mut data = Vec::new();
        data.extend_from_slice("→ ".as_bytes());
        data.extend_from_slice(b"\x1b[2mPlan, search, build anything\x1b[0m");
        data.extend_from_slice(b"\r\n");
        t.process(&data);
        assert_eq!(t.get_cursor_input_text(), Some(String::new()));
        assert!(t.is_prompt_empty("cursor"));
    }

    // ---- Gemini input extraction ----

    #[test]
    fn gemini_extracts_text_from_bordered_box() {
        let mut t = make_tracker(24, 80, "Type your message");
        t.process("╭──────────────────────────╮\r\n".as_bytes());
        t.process("│ > hello gemini           │\r\n".as_bytes());
        t.process("╰──────────────────────────╯\r\n".as_bytes());
        assert_eq!(t.get_gemini_input_text(), Some("hello gemini".to_string()));
    }

    #[test]
    fn gemini_empty_box() {
        let mut t = make_tracker(24, 80, "Type your message");
        t.process("╭──────────────────────────╮\r\n".as_bytes());
        t.process("│ >                        │\r\n".as_bytes());
        t.process("╰──────────────────────────╯\r\n".as_bytes());
        assert_eq!(t.get_gemini_input_text(), Some(String::new()));
    }

    #[test]
    fn gemini_no_box_but_ready_pattern() {
        let mut t = make_tracker(24, 80, "Type your message");
        t.process(b"Type your message\r\n");
        // No box found, but ready pattern visible → fallback to empty
        assert_eq!(t.get_gemini_input_text(), Some(String::new()));
    }

    #[test]
    fn gemini_dash_border_single_line() {
        let border = "─".repeat(80);
        let mut t = make_tracker(24, 80, "Type your message");
        t.process(format!("{}\r\n", border).as_bytes());
        t.process(b" > hello gemini\r\n");
        t.process(format!("{}\r\n", border).as_bytes());
        assert_eq!(t.get_gemini_input_text(), Some("hello gemini".to_string()));
    }

    #[test]
    fn gemini_dash_border_multi_line() {
        let border = "─".repeat(80);
        let mut t = make_tracker(24, 80, "Type your message");
        t.process(format!("{}\r\n", border).as_bytes());
        t.process(b" > first line of text\r\n");
        t.process(b"   second line of text\r\n");
        t.process(format!("{}\r\n", border).as_bytes());
        assert_eq!(
            t.get_gemini_input_text(),
            Some("first line of text second line of text".to_string())
        );
    }

    #[test]
    fn gemini_new_format_multi_line() {
        let top = "▀".repeat(80);
        let bottom = "▄".repeat(80);
        let mut t = make_tracker(24, 80, "Type your message");
        t.process(format!("{}\r\n", top).as_bytes());
        t.process(b" > first line\r\n");
        t.process(b"   second line\r\n");
        t.process(format!("{}\r\n", bottom).as_bytes());
        assert_eq!(
            t.get_gemini_input_text(),
            Some("first line second line".to_string())
        );
    }

    #[test]
    fn gemini_inverted_block_borders() {
        // Gemini CLI v0.40+ renders ▄ above the prompt and ▀ below it
        // (visually correct: ▄ fills bottom of its row → line above next row).
        let top = "▄".repeat(80);
        let bottom = "▀".repeat(80);
        let mut t = make_tracker(24, 80, "Type your message");
        t.process(format!("{}\r\n", top).as_bytes());
        t.process(b" > injected text\r\n");
        t.process(format!("{}\r\n", bottom).as_bytes());
        assert_eq!(t.get_gemini_input_text(), Some("injected text".to_string()));
    }

    #[test]
    fn gemini_yolo_mode_extracts_text() {
        let top = "▀".repeat(80);
        let bottom = "▄".repeat(80);
        let mut t = make_tracker(24, 80, "Type your message");
        t.process(format!("{}\r\n", top).as_bytes());
        t.process(b" *   hello from yolo\r\n");
        t.process(format!("{}\r\n", bottom).as_bytes());
        assert_eq!(
            t.get_gemini_input_text(),
            Some("hello from yolo".to_string())
        );
    }

    #[test]
    fn gemini_yolo_mode_empty_with_ready() {
        let top = "▀".repeat(80);
        let bottom = "▄".repeat(80);
        let mut t = make_tracker(24, 80, "Type your message");
        t.process(format!("{}\r\n", top).as_bytes());
        t.process(b" *   Type your message or @path/to/file\r\n");
        t.process(format!("{}\r\n", bottom).as_bytes());
        // Ready pattern visible in prompt text → empty
        assert_eq!(t.get_gemini_input_text(), Some(String::new()));
    }

    // ---- Qoder input extraction ----
    // Fixtures are bottom-of-screen captures from qodercli 1.1.65 (140 columns,
    // narrowed to 80 here).

    const QODER_RULE: &str =
        "────────────────────────────────────────────────────────────────────────────────";

    fn qoder_screen(rows: &[&str]) -> ScreenTracker {
        let mut t = make_tool_tracker(30, 80, crate::tool::Tool::Qoder);
        let mut lines = vec![""; 30 - rows.len()];
        lines.extend_from_slice(rows);
        render_rows(&mut t, &lines);
        t
    }

    const QODER_STATUS: &str = " Qwen3.8-Flash Model · ctx ░░░░░░░░░░ 0% · /work/dir";

    #[test]
    fn qoder_idle_placeholder_is_empty_and_ready() {
        let t = qoder_screen(&[
            "                                                              ? for shortcuts",
            QODER_RULE,
            " Shift+Tab to Accept Edits                       1 MCP server · 21 skills",
            QODER_RULE,
            " >   Type your message or @path/to/file",
            QODER_RULE,
            QODER_STATUS,
        ]);
        assert_eq!(t.get_qoder_input_text().as_deref(), Some(""));
        assert!(t.is_prompt_empty("qoder"));
        assert!(t.is_ready());
    }

    #[test]
    fn qoder_banner_in_place_of_hint_is_still_ready_and_empty() {
        let t = qoder_screen(&[
            "                    Credits exhausted. Use /usage for details or /upgrade for more.",
            QODER_RULE,
            " Shift+Tab to Accept Edits                       1 MCP server · 21 skills",
            QODER_RULE,
            " >   Type your message or @path/to/file",
            QODER_RULE,
            QODER_STATUS,
        ]);
        assert!(t.is_prompt_empty("qoder"));
        // The composer placeholder is the second ready marker.
        assert!(t.is_ready());
    }

    #[test]
    fn qoder_extracts_typed_text() {
        let t = qoder_screen(&[
            QODER_RULE,
            " > Run the shell command: sleep 4 && echo done   then reply with the word ok",
            QODER_RULE,
            QODER_STATUS,
        ]);
        assert_eq!(
            t.get_qoder_input_text().as_deref(),
            Some("Run the shell command: sleep 4 && echo done   then reply with the word ok")
        );
        assert!(!t.is_prompt_empty("qoder"));
    }

    #[test]
    fn qoder_extracts_wrapped_multiline_input() {
        let t = qoder_screen(&[
            QODER_RULE,
            " > first line of a long draft",
            "   second line",
            QODER_RULE,
            QODER_STATUS,
        ]);
        assert_eq!(
            t.get_qoder_input_text().as_deref(),
            Some("first line of a long draft\nsecond line")
        );
    }

    #[test]
    fn qoder_ignores_submitted_prompt_echo_in_scrollback() {
        // The submitted prompt stays in the scrollback with the same ` > `
        // prefix; the live composer below it is empty.
        let t = qoder_screen(&[
            " > Reply with the single word ok and nothing else",
            " Thinking",
            " ▪ ok",
            "                                                              ? for shortcuts",
            QODER_RULE,
            " Shift+Tab to Accept Edits                       1 MCP server · 21 skills",
            QODER_RULE,
            " >   Type your message or @path/to/file",
            QODER_RULE,
            QODER_STATUS,
        ]);
        assert_eq!(t.get_qoder_input_text().as_deref(), Some(""));
    }

    #[test]
    fn qoder_busy_screen_keeps_the_composer_visible_and_empty() {
        let t = qoder_screen(&[
            " ▪ Bash(sleep 4 && echo done)",
            "   └ Running…",
            " ⠼ Generating... (esc to cancel, 13s)                         ? for shortcuts",
            QODER_RULE,
            " Shift+Tab to Accept Edits                       1 MCP server · 21 skills",
            QODER_RULE,
            " >   Type your message or @path/to/file",
            QODER_RULE,
            QODER_STATUS,
        ]);
        assert!(t.is_prompt_empty("qoder"));
    }

    #[test]
    fn qoder_approval_prompt_is_not_an_empty_composer() {
        let t = qoder_screen(&[
            " Permission Required",
            QODER_RULE,
            " Tool: Bash",
            " Sleep 4 seconds then print done",
            " Command: sleep 4 && echo done",
            " Allow this command to run?",
            "  ❯ 1. Allow once",
            "    2. Always allow this exact command for future sessions [local]",
            "    3. Reject and type something",
            "    4. No",
        ]);
        assert_eq!(t.get_qoder_input_text(), None);
        assert!(!t.is_prompt_empty("qoder"));
    }

    #[test]
    fn qoder_trust_prompt_is_not_an_empty_composer() {
        let t = qoder_screen(&[
            " Do you trust the files in this folder?",
            "  ❯ 1. Trust folder",
            "    2. Exit",
        ]);
        assert_eq!(t.get_qoder_input_text(), None);
        assert!(!t.is_prompt_empty("qoder"));
    }

    // ---- Vibe input extraction ----
    // Fixtures are bottom-of-screen captures from vibe 3.1.4 (120 columns,
    // narrowed to 80 here).

    const VIBE_TOP_RULE: &str =
        "─────────────────────────────────────────────────── mock[off] · accept edits ─";
    const VIBE_STATUS: &str =
        "~/work/dir                                                    ctx        0/68k";

    fn vibe_screen(rows: &[&str]) -> ScreenTracker {
        let mut t = make_tool_tracker(30, 80, crate::tool::Tool::Vibe);
        let mut lines = vec![""; 30 - rows.len()];
        lines.extend_from_slice(rows);
        render_rows(&mut t, &lines);
        t
    }

    #[test]
    fn vibe_idle_composer_is_empty() {
        let t = vibe_screen(&[
            "  Type /help for more information",
            VIBE_TOP_RULE,
            ">",
            QODER_RULE,
            VIBE_STATUS,
        ]);
        assert_eq!(t.get_vibe_input_text().as_deref(), Some(""));
        assert!(t.is_prompt_empty("vibe"));
    }

    #[test]
    fn vibe_draft_is_read_and_past_prompts_are_ignored() {
        let t = vibe_screen(&[
            "> SLOW please",
            QODER_RULE,
            "  MOCK-REPLY",
            VIBE_TOP_RULE,
            "> hello draft text",
            QODER_RULE,
            VIBE_STATUS,
        ]);
        assert_eq!(t.get_vibe_input_text().as_deref(), Some("hello draft text"));
        assert!(!t.is_prompt_empty("vibe"));
    }

    #[test]
    fn vibe_running_turn_is_busy_even_with_an_empty_composer() {
        for activity in [
            "⠋  Generating… (4s Esc/Ctrl+C to interrupt)",
            "⠙  Running command… (12s Esc/Ctrl+C to interrupt)",
            "⠶  Generating… (5s Esc to interrupt · Enter to steer)",
            "⢠⢢ Initializing…                                                      ⌕ search",
            " ⢲ Loading…",
        ] {
            let t = vibe_screen(&[
                "> SLOW please",
                QODER_RULE,
                activity,
                VIBE_TOP_RULE,
                ">",
                QODER_RULE,
                VIBE_STATUS,
            ]);
            assert_eq!(t.get_vibe_input_text(), None, "{activity}");
            assert!(!t.is_prompt_empty("vibe"));
        }
    }

    #[test]
    fn vibe_wrapped_activity_line_is_busy() {
        let t = vibe_screen(&[
            "> SLOW please",
            QODER_RULE,
            "",
            "⠶  Generating…",
            "(5s Esc to interrupt",
            "Enter to steer)",
            VIBE_TOP_RULE,
            ">",
            QODER_RULE,
            VIBE_STATUS,
        ]);
        assert_eq!(t.get_vibe_input_text(), None);
    }

    #[test]
    fn vibe_reply_mentioning_interrupt_above_the_composer_is_idle() {
        for reply in [
            "  Press Esc to interrupt a running turn.",
            "  Esc (or Ctrl+C) is how you get to interrupt it.",
            "  Wait 5s, then press Esc to interrupt",
            "  Set a timeout (5s), then press Esc to cancel.",
        ] {
            let t = vibe_screen(&[reply, VIBE_TOP_RULE, ">", QODER_RULE, VIBE_STATUS]);
            assert_eq!(t.get_vibe_input_text().as_deref(), Some(""), "{reply}");
            assert!(t.is_prompt_empty("vibe"), "{reply}");
        }
    }

    #[test]
    fn vibe_reply_mentioning_interrupt_in_scrollback_is_still_idle() {
        let t = vibe_screen(&[
            "  Press Esc to interrupt a running turn.",
            "  MOCK-REPLY",
            VIBE_TOP_RULE,
            ">",
            QODER_RULE,
            VIBE_STATUS,
        ]);
        assert_eq!(t.get_vibe_input_text().as_deref(), Some(""));
    }

    #[test]
    fn vibe_approval_dialog_has_no_composer() {
        let t = vibe_screen(&[
            "⠐⠒ Running command… (0s Esc/Ctrl+C to interrupt)",
            "┌──────────────────────────────────────────────────────────────────────────────┐",
            "│ Permission for the file_system.bash tool (sleep *)                           │",
            "│   1. Allow once                                                              │",
            "│ ↑↓/jk navigate  Enter select  Esc reject                                     │",
            "└──────────────────────────────────────────────────────────────────────────────┘",
            VIBE_STATUS,
        ]);
        assert_eq!(t.get_vibe_input_text(), None);
    }

    #[test]
    fn vibe_onboarding_screen_has_no_composer() {
        let t = vibe_screen(&[
            "┌──────────────────────────────────────────────────────┐",
            "│   Welcome to Mistral Vibe - Let's get you started!   │",
            "└──────────────────────────────────────────────────────┘",
            "",
            "                     Enter continue",
        ]);
        assert_eq!(t.get_vibe_input_text(), None);
        assert!(!t.is_prompt_empty("vibe"));
    }

    #[test]
    fn screen_dump_prompt_empty_is_null_when_no_composer_is_read() {
        let dump = |t: &ScreenTracker, tool| -> serde_json::Value {
            serde_json::from_str(&t.get_screen_dump(tool, 0)).unwrap()
        };
        let mut t = make_tracker(24, 80, "> ");
        t.process("╭──────────────────────────╮\r\n".as_bytes());
        t.process("│ >                        │\r\n".as_bytes());
        t.process("╰──────────────────────────╯\r\n".as_bytes());
        let parsed = dump(&t, "kimi");
        assert_eq!(parsed["prompt_empty"], true);
        assert_eq!(parsed["input_text"], "");
        // Same screen, but Grok has no composer parser: unknown, not "has text".
        let unparsed = dump(&t, "grok");
        assert!(unparsed["prompt_empty"].is_null());
        assert!(unparsed["input_text"].is_null());
    }

    // ---- Kimi input extraction ----

    #[test]
    fn kimi_empty_box_is_empty() {
        let mut t = make_tracker(24, 80, "> ");
        t.process("╭──────────────────────────╮\r\n".as_bytes());
        t.process("│ >                        │\r\n".as_bytes());
        t.process("╰──────────────────────────╯\r\n".as_bytes());
        assert_eq!(t.get_kimi_input_text(), Some(String::new()));
        assert!(t.is_prompt_empty("kimi"));
    }

    #[test]
    fn kimi_extracts_typed_text() {
        let mut t = make_tracker(24, 80, "> ");
        t.process("╭──────────────────────────╮\r\n".as_bytes());
        t.process("│ > hello kimi             │\r\n".as_bytes());
        t.process("╰──────────────────────────╯\r\n".as_bytes());
        assert_eq!(t.get_kimi_input_text(), Some("hello kimi".to_string()));
        // Crucial: ready pattern `> ` is still on screen, but the box has text,
        // so the prompt must NOT be reported empty (would clobber user input).
        assert!(!t.is_prompt_empty("kimi"));
    }

    #[test]
    fn kimi_picks_input_box_over_welcome_banner() {
        let mut t = make_tracker(30, 80, "> ");
        // Welcome banner box (also uses ╭ … ╰) above the input box.
        t.process("╭──────────────────────────╮\r\n".as_bytes());
        t.process("│  Welcome to Kimi Code!   │\r\n".as_bytes());
        t.process("╰──────────────────────────╯\r\n".as_bytes());
        t.process("╭──────────────────────────╮\r\n".as_bytes());
        t.process("│ >                        │\r\n".as_bytes());
        t.process("╰──────────────────────────╯\r\n".as_bytes());
        assert_eq!(t.get_kimi_input_text(), Some(String::new()));
    }

    #[test]
    fn kimi_multi_line_input() {
        let mut t = make_tracker(24, 80, "> ");
        t.process("╭──────────────────────────╮\r\n".as_bytes());
        t.process("│ > first line             │\r\n".as_bytes());
        t.process("│   second line            │\r\n".as_bytes());
        t.process("╰──────────────────────────╯\r\n".as_bytes());
        assert_eq!(
            t.get_kimi_input_text(),
            Some("first line second line".to_string())
        );
    }

    #[test]
    fn kimi_yolo_marker_stripped() {
        let mut t = make_tracker(24, 80, "> ");
        t.process("╭──────────────────────────╮\r\n".as_bytes());
        t.process("│ *                        │\r\n".as_bytes());
        t.process("╰──────────────────────────╯\r\n".as_bytes());
        assert_eq!(t.get_kimi_input_text(), Some(String::new()));
    }

    #[test]
    fn gemini_dash_border_empty_with_ready() {
        let border = "─".repeat(80);
        let mut t = make_tracker(24, 80, "Type your message");
        t.process(format!("{}\r\n", border).as_bytes());
        t.process(b" >   Type your message or @path/to/file\r\n");
        t.process(format!("{}\r\n", border).as_bytes());
        assert_eq!(t.get_gemini_input_text(), Some(String::new()));
    }

    // ---- Antigravity input extraction ----

    #[test]
    fn antigravity_extracts_text_after_prompt() {
        let mut t = make_tracker(24, 80, "? for shortcuts");
        t.process("> hello agy\r\n".as_bytes());
        assert_eq!(
            t.get_antigravity_input_text(),
            Some("hello agy".to_string())
        );
        assert_eq!(
            t.get_input_box_text("antigravity"),
            Some("hello agy".to_string())
        );
    }

    #[test]
    fn antigravity_prompt_without_trailing_space() {
        let mut t = make_tracker(24, 80, "? for shortcuts");
        t.process(">\r\n".as_bytes());
        assert_eq!(t.get_antigravity_input_text(), Some(String::new()));
        assert!(t.is_prompt_empty("antigravity"));
    }

    #[test]
    fn antigravity_dim_placeholder_with_ready_returns_empty() {
        let mut t = make_tracker(24, 80, "? for shortcuts");
        let mut data = Vec::new();
        data.extend_from_slice(b"> ");
        data.extend_from_slice(b"\x1b[2mType your message\x1b[0m");
        data.extend_from_slice(b"\r\n? for shortcuts\r\n");
        t.process(&data);
        assert_eq!(t.get_antigravity_input_text(), Some(String::new()));
    }

    #[test]
    fn antigravity_empty_prompt_with_ready() {
        let mut t = make_tracker(24, 80, "? for shortcuts");
        t.process("> \r\n? for shortcuts\r\n".as_bytes());
        assert_eq!(t.get_antigravity_input_text(), Some(String::new()));
    }

    #[test]
    fn antigravity_injected_text_with_ready_footer() {
        let mut t = make_tracker(24, 80, "? for shortcuts");
        t.process("> <hcom>test</hcom>\r\n? for shortcuts\r\n".as_bytes());
        assert_eq!(
            t.get_antigravity_input_text(),
            Some("<hcom>test</hcom>".to_string())
        );
    }

    /// Prompt row as agy 1.5.18 draws it: blue `>`, then the hint in color 109.
    fn agy_hint_row(hint: &str) -> String {
        format!("\x1b[38;5;111m>\x1b[39m \x1b[38;5;109m{hint}\x1b[39m\r\n")
    }

    const AGY_FOOTER: &str = "\x1b[38;5;109m? for shortcuts\x1b[39m\r\n";

    #[test]
    fn antigravity_colored_mode_hints_are_empty() {
        for hint in [
            "Auto mode: edits & safe commands auto-approved (shift+tab to cycle)",
            "Plan mode: research & plan only (shift+tab to cycle)",
            "Accept-edits mode: file edits auto-approved (shift+tab to cycle)",
            // 45 columns wide: agy cuts the hint off with `...`.
            "Plan mode: research & plan only (shift+...",
        ] {
            let mut t = make_tracker(24, 80, "? for shortcuts");
            t.process(agy_hint_row(hint).as_bytes());
            t.process(AGY_FOOTER.as_bytes());
            assert_eq!(
                t.get_antigravity_input_text(),
                Some(String::new()),
                "{hint}"
            );
            assert!(t.is_prompt_empty("antigravity"), "{hint}");
        }
    }

    #[test]
    fn antigravity_typed_mode_hint_text_is_a_draft() {
        // Typed text keeps the default color, even when it reads like a hint.
        let draft = "Plan mode: research & plan only (shift+tab to cycle)";
        let mut t = make_tracker(24, 80, "? for shortcuts");
        t.process(format!("\x1b[38;5;111m>\x1b[39m {draft}\r\n").as_bytes());
        t.process(AGY_FOOTER.as_bytes());
        assert_eq!(t.get_antigravity_input_text(), Some(draft.to_string()));
        assert!(!t.is_prompt_empty("antigravity"));
    }

    #[test]
    fn antigravity_colored_text_that_is_not_a_hint_is_a_draft() {
        for text in [
            "[Pasted text #1 +20 lines]",
            "deploy mode: now",
            "Auto mode: edits & safe commands auto-approved (shift+tab to cycle) and ship",
        ] {
            let mut t = make_tracker(24, 80, "? for shortcuts");
            t.process(agy_hint_row(text).as_bytes());
            t.process(AGY_FOOTER.as_bytes());
            assert_eq!(
                t.get_antigravity_input_text(),
                Some(text.to_string()),
                "{text}"
            );
        }
    }

    #[test]
    fn antigravity_mode_hint_shape() {
        assert!(is_antigravity_mode_hint(
            "Accept-edits mode: file edits auto-approved (meta+m to cycle)"
        ));
        assert!(is_antigravity_mode_hint("Auto mode: edits & safe…"));
        assert!(!is_antigravity_mode_hint("Plan mo..."));
        assert!(!is_antigravity_mode_hint(
            "auto mode: lower case (x to cycle)"
        ));
        assert!(!is_antigravity_mode_hint("Two words mode: x (y to cycle)"));
        assert!(!is_antigravity_mode_hint("Plan mode: no ending"));
    }

    #[test]
    fn antigravity_uses_bottommost_prompt_only() {
        let mut t = make_tracker(24, 80, "? for shortcuts");
        t.process("> <hcom>old message</hcom>\r\n".as_bytes());
        t.process("some agent output\r\n".as_bytes());
        t.process("> \r\n? for shortcuts\r\n".as_bytes());
        assert_eq!(t.get_antigravity_input_text(), Some(String::new()));
    }

    // ---- Claude input extraction ----
    // Claude uses dim attribute detection which requires proper VT100 SGR sequences

    #[test]
    fn claude_no_prompt_returns_none() {
        let t = make_tracker(24, 80, "? for shortcuts");
        assert_eq!(t.get_claude_input_text(), None);
    }

    #[test]
    fn claude_prompt_with_borders_and_empty_text() {
        let mut t = make_tracker(24, 80, "? for shortcuts");
        t.process("────────────────────\r\n".as_bytes());
        t.process("❯ \r\n".as_bytes());
        t.process("────────────────────\r\n".as_bytes());
        assert_eq!(t.get_claude_input_text(), Some(String::new()));
    }

    #[test]
    fn claude_prompt_with_non_dim_user_text() {
        let mut t = make_tracker(24, 80, "? for shortcuts");
        t.process("────────────────────\r\n".as_bytes());
        t.process("❯ hello\r\n".as_bytes());
        t.process("────────────────────\r\n".as_bytes());
        let result = t.get_claude_input_text();
        assert_eq!(result, Some("hello".to_string()));
    }

    #[test]
    fn claude_prompt_with_dim_placeholder() {
        let mut t = make_tracker(24, 80, "? for shortcuts");
        t.process("────────────────────\r\n".as_bytes());
        // ❯ followed by dim text (SGR 2 = dim)
        let mut data = Vec::new();
        data.extend_from_slice("❯ ".as_bytes());
        data.extend_from_slice(b"\x1b[2m"); // SGR dim on
        data.extend_from_slice(b"placeholder text");
        data.extend_from_slice(b"\x1b[0m"); // SGR reset
        data.extend_from_slice(b"\r\n");
        t.process(&data);
        t.process("────────────────────\r\n".as_bytes());
        // Dim text should be treated as empty (placeholder)
        assert_eq!(t.get_claude_input_text(), Some(String::new()));
    }

    #[test]
    fn claude_prompt_with_multiline_input_box_dim_placeholder() {
        // Claude Code sometimes shows a 2-line input box with the bottom border
        // 2 rows below the prompt (empty continuation row in between).
        // Dim placeholder text should still be detected as empty.
        let mut t = make_tracker(24, 52, "? for shortcuts");
        t.process("────────────────────────────────────────────────────\r\n".as_bytes());
        let mut data = Vec::new();
        data.extend_from_slice("❯ ".as_bytes());
        data.extend_from_slice(b"\x1b[2m"); // dim on
        data.extend_from_slice(b"tell the implementation agent to fix those");
        data.extend_from_slice(b"\x1b[0m"); // reset
        data.extend_from_slice(b"\r\n");
        t.process(&data);
        t.process(b"\r\n"); // empty continuation row
        t.process("────────────────────────────────────────────────────\r\n".as_bytes());
        assert_eq!(t.get_claude_input_text(), Some(String::new()));
    }

    #[test]
    fn claude_prompt_picks_bottom_input_box_over_stale_output() {
        // Regression: cargo build output can produce ❯ + ─ patterns in the
        // scrollback that look like an input box. The parser must find the
        // *bottom-most* match (the real input box), not the first one.
        let mut t = make_tracker(30, 69, "? for shortcuts");
        // Stale output with ❯ between ─ lines
        t.process(
            "─────    Finished `dev` profile [unoptimized + debuginfo] target   ──\r\n".as_bytes(),
        );
        t.process("❯    (s) in 1.36s\r\n".as_bytes());
        t.process(
            " ─   Stale entry added, SessionStart groups: 3───────────────────────\r\n".as_bytes(),
        );
        // Some output in between
        t.process("Some other output\r\n".as_bytes());
        t.process("\r\n".as_bytes());
        // Real input box at the bottom
        t.process(
            "─────────────────────────────────────────────────────────────────────\r\n".as_bytes(),
        );
        t.process("❯\r\n".as_bytes());
        t.process(
            "─────────────────────────────────────────────────────────────────────\r\n".as_bytes(),
        );
        // Real prompt is empty — parser should find this, not the stale one
        assert_eq!(t.get_claude_input_text(), Some(String::new()));
    }

    #[test]
    fn claude_bypass_permissions_ascii_prompt_with_empty_text() {
        // `--permission-mode bypassPermissions` renders the same bordered box
        // with a plain `>` instead of the styled `❯`.
        let mut t = make_tracker(24, 80, "? for shortcuts");
        t.process("────────────────────\r\n".as_bytes());
        t.process("> \r\n".as_bytes());
        t.process("────────────────────\r\n".as_bytes());
        assert_eq!(t.get_claude_input_text(), Some(String::new()));
    }

    #[test]
    fn claude_bypass_permissions_ascii_prompt_with_non_dim_user_text() {
        let mut t = make_tracker(24, 80, "? for shortcuts");
        t.process("────────────────────\r\n".as_bytes());
        t.process("> hello\r\n".as_bytes());
        t.process("────────────────────\r\n".as_bytes());
        assert_eq!(t.get_claude_input_text(), Some("hello".to_string()));
    }

    #[test]
    fn claude_bypass_permissions_ascii_prompt_with_dim_placeholder() {
        let mut t = make_tracker(24, 80, "? for shortcuts");
        t.process("────────────────────\r\n".as_bytes());
        let mut data = Vec::new();
        data.extend_from_slice("> ".as_bytes());
        data.extend_from_slice(b"\x1b[2m"); // SGR dim on
        data.extend_from_slice(b"placeholder text");
        data.extend_from_slice(b"\x1b[0m"); // SGR reset
        data.extend_from_slice(b"\r\n");
        t.process(&data);
        t.process("────────────────────\r\n".as_bytes());
        assert_eq!(t.get_claude_input_text(), Some(String::new()));
    }

    // ---- Claude leftover wake ----

    /// Claude's bordered input box holding `rows` (the prompt row first).
    fn claude_box(rows: &[&str]) -> ScreenTracker {
        let mut t = make_tool_tracker(24, 80, crate::tool::Tool::Claude);
        let border = "─".repeat(80);
        let mut lines = vec![border.as_str()];
        lines.extend_from_slice(rows);
        lines.push(border.as_str());
        lines.push("  ⏵⏵ bypass permissions on · 1 shell, 1 monitor · ← 1 agent");
        render_rows(&mut t, &lines);
        t
    }

    #[test]
    fn claude_leftover_wake_is_only_a_lone_typed_trigger() {
        // Claude put a blocked `<hcom>` back into the box.
        let t = claude_box(&["❯ <hcom>"]);
        assert_eq!(t.get_claude_input_text().as_deref(), Some("<hcom>"));
        assert!(t.is_claude_leftover_wake());
        // The bypass-permissions box uses a plain `>`.
        assert!(claude_box(&["> <hcom>"]).is_claude_leftover_wake());
        // The two-row box with an empty spacer row still holds only the wake.
        assert!(claude_box(&["❯ <hcom>", ""]).is_claude_leftover_wake());

        for rows in [
            &["❯ <hcom> hi"][..],
            &["❯ hi <hcom>"],
            &["❯ <hcom></hcom>"],
            &["❯ "],
            // A multi-line draft whose first line is the trigger: the prompt
            // row alone reads `<hcom>`, but Enter would send the whole draft.
            &["❯ <hcom>", "  and the rest of my draft"],
            // A second draft line holding `─` is not the bottom border.
            &["❯ <hcom>", "  ─ draft notes"],
            &["❯ <hcom>", "  ───", "  unfinished user draft"],
            &["❯ <hcom>", "───"],
        ] {
            let t = claude_box(rows);
            assert!(
                !t.is_claude_leftover_wake(),
                "draft taken as a wake: {rows:?}"
            );
        }
    }

    #[test]
    fn claude_dim_trigger_is_placeholder_not_a_leftover_wake() {
        let mut t = make_tool_tracker(24, 80, crate::tool::Tool::Claude);
        t.process(format!("{}\r\n", "─".repeat(80)).as_bytes());
        t.process("❯ \x1b[2m<hcom>\x1b[0m\r\n".as_bytes());
        t.process(format!("{}\r\n", "─".repeat(80)).as_bytes());
        assert_eq!(t.get_claude_input_text(), Some(String::new()));
        assert!(!t.is_claude_leftover_wake());
    }

    // ---- trim_with_nbsp ----

    #[test]
    fn trim_nbsp() {
        assert_eq!(trim_with_nbsp(" hello\u{00A0}"), "hello");
        assert_eq!(trim_with_nbsp("\u{00A0}\u{00A0}"), "");
    }

    // ---- output stability ----

    #[test]
    fn output_stable_zero_always_true() {
        let t = make_tracker(24, 80, "");
        assert!(t.is_output_stable(0));
    }

    #[test]
    fn claude_menu_is_a_dialog_footer_without_an_input_box() {
        let menu = |rows: &[&str]| {
            let mut t = make_tool_tracker(24, 80, crate::tool::Tool::Claude);
            render_rows(&mut t, rows);
            t.is_claude_menu_visible()
        };
        // Observed in Claude Code 2.1.358.
        assert!(menu(&[
            "  What do you want to do?",
            "  ❯ Adjust monthly spend limit: A$2.00",
            "    Wait for limit to reset",
            "",
            "  enter to confirm · esc to cancel",
        ]));
        assert!(menu(&[
            "  ❯ 1. Stop",
            "  Enter to confirm · Esc to",
            "  cancel"
        ]));
        // The same words in a reply, above the prompt or in it.
        assert!(!menu(&["⏺ Press esc to cancel", "", "done"]));
        assert!(!claude_box(&["❯ esc to cancel"]).is_claude_menu_visible());
    }

    #[test]
    fn codex_side_chat_is_known_by_its_placeholder() {
        let side = |rows: &[&str]| {
            let mut t = make_tool_tracker(24, 120, crate::tool::Tool::Codex);
            render_rows(&mut t, rows);
            t.is_codex_side_chat_visible()
        };
        assert!(side(&["• 4", "", "› Ask a follow-up question"]));
        // Wide terminals show both composers on one row.
        assert!(side(&[
            "› Ask Codex to do anything          │› Ask a follow-up question"
        ]));
        assert!(!side(&["› Ask Codex to do anything"]));
        // Typing removes the placeholder. Observed: the cursor is in the side
        // pane, and the main composer reads as empty.
        let pane = |cursor: &str| {
            let mut t = make_tool_tracker(24, 120, crate::tool::Tool::Codex);
            render_rows(
                &mut t,
                &[
                    "•                    │• 6",
                    "›                    │› side draft",
                ],
            );
            t.process(cursor.as_bytes());
            t.is_codex_side_chat_visible()
        };
        assert!(pane("\x1b[2;34H"));
        assert!(!pane("\x1b[2;3H"), "the main composer has focus");
        assert!(!side(&["• Ask a follow-up question", "", "› "]));
    }
}
