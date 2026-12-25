//! Tracks the terminal modes the child leaves switched on, so hcom can switch
//! them off when the child is gone.
//!
//! A tool turns on mouse reporting, its keyboard protocol, the alternate
//! screen, changes the cursor's shape and colors, and so on, and undoes them as
//! it exits. A tool killed by a signal,
//! crashed, or SIGKILLed after a timeout never undoes them, and the shell that
//! takes the terminal back inherits them: mouse movement types `35;38;11M`,
//! keys arrive as CSI u sequences, the prompt draws on the alternate screen.
//!
//! [`TerminalModes`] reads the bytes hcom forwards to the terminal, so it knows
//! the terminal's state rather than the child's, and [`TerminalModes::restore`]
//! returns the bytes that put back only what is still changed. Nothing is
//! written for a tool that cleaned up after itself.

/// Longest CSI kept for interpretation. Every mode sequence tracked here is far
/// shorter; a longer one is skipped to its final byte.
const MAX_CSI_LEN: usize = 64;

/// Upper bound on a tracked kitty keyboard stack. Terminals cap theirs too
/// (kitty at 8 entries), and evict the oldest past it.
const MAX_KITTY_DEPTH: u32 = 64;

/// DEC private modes a tool turns on, restored by resetting them.
const RESET_WHEN_SET: &[u16] = &[
    1,    // application cursor keys (DECCKM)
    9,    // X10 mouse reporting
    1000, // mouse button reporting
    1001, // highlight mouse tracking
    1002, // mouse button-motion reporting
    1003, // mouse any-motion reporting
    1004, // focus in/out reporting
    1005, // UTF-8 mouse encoding
    1006, // SGR mouse encoding
    1015, // urxvt mouse encoding
    1016, // SGR pixel mouse encoding
    2004, // bracketed paste
    2026, // synchronized output
    2031, // color scheme change reports (`CSI ? 997 ; n n` on a theme switch)
    2048, // in-band resize reports (`CSI 48 ; … t` on every resize)
];

/// DEC private modes that default to on and a tool turns off, restored by
/// setting them.
const SET_WHEN_RESET: &[u16] = &[
    7,  // autowrap (DECAWM)
    25, // cursor visible (DECTCEM)
];

/// DEC private modes that switch to the alternate screen.
const ALT_SCREEN: &[u16] = &[47, 1047, 1049];

/// Colors a tool sets by OSC, and the OSC that puts each back.
const DYNAMIC_COLORS: &[(u16, u16)] = &[
    (4, 104),  // palette entries
    (10, 110), // foreground
    (11, 111), // background
    (12, 112), // cursor
];

/// OSC bytes kept to recognize colors; one sequence can set several.
const MAX_OSC_HEAD: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Ground,
    Escape,
    /// ESC followed by intermediates: nF sequences like `ESC ( B`.
    EscapeIntermediate,
    Csi,
    /// CSI too long to keep: skip to its final byte.
    CsiIgnore,
    /// OSC/DCS/SOS/PM/APC payload, terminated by BEL or ST (`ESC \`).
    /// For an OSC its start is kept in `csi`.
    String,
    StringEscape,
}

/// One screen's kitty keyboard flag stack, as far as the child changed it.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct KittyStack {
    /// Entries the child pushed and has not popped.
    pushed: u32,
    /// The child set flags (`CSI = flags u`) on an entry it did not push.
    base_changed: bool,
}

impl KittyStack {
    fn restore(&self, out: &mut Vec<u8>) {
        if self.pushed > 0 {
            out.extend_from_slice(format!("\x1b[<{}u", self.pushed).as_bytes());
        }
        if self.base_changed {
            out.extend_from_slice(b"\x1b[=0u");
        }
    }
}

/// Streaming tracker of the modes the child has left on. Sequences split
/// across reads are handled.
#[derive(Debug)]
pub(super) struct TerminalModes {
    state: State,
    csi: Vec<u8>,
    /// The string being read is an OSC.
    osc: bool,
    /// DEC private modes currently differing from their default, in the order
    /// first changed.
    dec: Vec<u16>,
    /// The mode that entered the alternate screen, while on it.
    alt_screen: Option<u16>,
    kitty_main: KittyStack,
    kitty_alt: KittyStack,
    /// xterm modifyOtherKeys (`CSI > 4 ; n m`) is non-zero.
    modify_other_keys: bool,
    /// Application keypad (`ESC =`).
    keypad: bool,
    /// DECSCUSR (`CSI n SP q`) set a shape other than the default.
    cursor_shape: bool,
    /// Bit per [`DYNAMIC_COLORS`] entry the child set and did not reset.
    colors: u8,
    /// A progress indicator (`OSC 9 ; 4 ; state`) is showing.
    progress: bool,
}

impl Default for TerminalModes {
    fn default() -> Self {
        Self {
            state: State::Ground,
            csi: Vec::with_capacity(MAX_CSI_LEN),
            osc: false,
            dec: Vec::new(),
            alt_screen: None,
            kitty_main: KittyStack::default(),
            kitty_alt: KittyStack::default(),
            modify_other_keys: false,
            keypad: false,
            cursor_shape: false,
            colors: 0,
            progress: false,
        }
    }
}

impl TerminalModes {
    /// Observe bytes on their way to the terminal.
    pub(super) fn observe(&mut self, mut data: &[u8]) {
        while !data.is_empty() {
            if self.state == State::Ground {
                // Text is most of the stream; only ESC leaves the ground state.
                match data.iter().position(|&b| b == 0x1b) {
                    Some(at) => data = &data[at..],
                    None => return,
                }
            }
            self.step(data[0]);
            data = &data[1..];
        }
    }

    /// Bytes that return every mode the child left changed to its default.
    /// Empty when there is nothing to undo and no sequence was cut off.
    pub(super) fn restore(&self) -> Vec<u8> {
        let mut out = Vec::new();
        // Finish the frame first so the terminal applies what follows.
        if self.dec.contains(&2026) {
            out.extend_from_slice(b"\x1b[?2026l");
        }
        if let Some(mode) = self.alt_screen {
            // Each screen has its own kitty stack: clear the alternate one
            // while on it, then leave.
            self.kitty_alt.restore(&mut out);
            out.extend_from_slice(format!("\x1b[?{mode}l").as_bytes());
        }
        self.kitty_main.restore(&mut out);
        if self.modify_other_keys {
            out.extend_from_slice(b"\x1b[>4m");
        }
        let reset: Vec<u16> = self
            .dec
            .iter()
            .copied()
            .filter(|m| *m != 2026 && RESET_WHEN_SET.contains(m))
            .collect();
        push_dec(&mut out, &reset, b'l');
        let set: Vec<u16> = self
            .dec
            .iter()
            .copied()
            .filter(|m| SET_WHEN_RESET.contains(m))
            .collect();
        push_dec(&mut out, &set, b'h');
        if self.keypad {
            out.extend_from_slice(b"\x1b>");
        }
        if self.cursor_shape {
            out.extend_from_slice(b"\x1b[0 q");
        }
        for (i, (_, reset)) in DYNAMIC_COLORS.iter().enumerate() {
            if self.colors & (1 << i) != 0 {
                out.extend_from_slice(format!("\x1b]{reset}\x1b\\").as_bytes());
            }
        }
        if self.progress {
            out.extend_from_slice(b"\x1b]9;4;0\x1b\\");
        }
        // A stream cut off inside an escape sequence leaves the terminal
        // parsing it: an unterminated OSC swallows the restore and the shell's
        // prompt after it. CAN aborts any sequence and is a no-op otherwise.
        if self.state != State::Ground {
            out.insert(0, 0x18);
        }
        out
    }

    fn step(&mut self, b: u8) {
        match self.state {
            State::Ground => {
                if b == 0x1b {
                    self.state = State::Escape;
                }
            }
            State::Escape => match b {
                b'[' => {
                    self.csi.clear();
                    self.state = State::Csi;
                }
                b']' | b'P' | b'X' | b'^' | b'_' => {
                    self.osc = b == b']';
                    self.csi.clear();
                    self.state = State::String;
                }
                0x1b => {}
                0x20..=0x2f => self.state = State::EscapeIntermediate,
                // Controls inside an escape sequence execute without ending it.
                0x00..=0x17 | 0x19 | 0x1c..=0x1f => {}
                _ => {
                    match b {
                        b'=' => self.keypad = true,
                        b'>' => self.keypad = false,
                        b'c' => self.full_reset(),
                        _ => {}
                    }
                    self.state = State::Ground;
                }
            },
            State::EscapeIntermediate => match b {
                0x1b => self.state = State::Escape,
                0x20..=0x2f | 0x00..=0x17 | 0x19 | 0x1c..=0x1f => {}
                _ => self.state = State::Ground,
            },
            State::Csi | State::CsiIgnore => match b {
                0x1b => self.state = State::Escape,
                0x18 | 0x1a => self.state = State::Ground,
                0x40..=0x7e => {
                    if self.state == State::Csi {
                        self.dispatch_csi(b);
                    }
                    self.state = State::Ground;
                }
                0x20..=0x3f => {
                    if self.csi.len() < MAX_CSI_LEN {
                        self.csi.push(b);
                    } else {
                        self.state = State::CsiIgnore;
                    }
                }
                _ => {}
            },
            State::String => match b {
                0x07 => self.end_string(),
                0x18 | 0x1a => self.state = State::Ground,
                0x1b => self.state = State::StringEscape,
                _ => {
                    if self.osc && self.csi.len() < MAX_OSC_HEAD {
                        self.csi.push(b);
                    }
                }
            },
            State::StringEscape => match b {
                b'\\' => self.end_string(),
                0x1b => {}
                // Any other ESC ends the string and starts a new sequence.
                _ => {
                    self.state = State::Escape;
                    self.step(b);
                }
            },
        }
    }

    fn end_string(&mut self) {
        self.state = State::Ground;
        if self.osc {
            self.dispatch_osc();
        }
    }

    fn dispatch_osc(&mut self) {
        let mut fields = self.csi.split(|&b| b == b';');
        let Some(code) = fields
            .next()
            .and_then(|f| std::str::from_utf8(f).ok()?.parse::<u16>().ok())
        else {
            return;
        };
        if code == 9 {
            // ConEmu progress, shown on the tab or taskbar; state 0 hides it.
            if fields.next() == Some(b"4") {
                self.progress = fields.next().is_some_and(|state| state != b"0");
            }
            return;
        }
        // `OSC 104 ; index` resets only that entry; others may still be set.
        if code == 104 && fields.clone().any(|index| !index.is_empty()) {
            return;
        }
        // `OSC 4` takes `index ; spec` pairs. `OSC 10` and up take specs for
        // that color and the ones after it. An empty or `?` spec sets nothing.
        let is_set = |spec: &[u8]| spec.first().is_some_and(|&c| c != b'?');
        for (i, &(set, reset)) in DYNAMIC_COLORS.iter().enumerate() {
            if code == reset {
                self.colors &= !(1 << i);
            } else if match set {
                4 => code == 4 && fields.clone().skip(1).step_by(2).any(is_set),
                _ => {
                    (10..=set).contains(&code)
                        && fields.clone().nth((set - code).into()).is_some_and(is_set)
                }
            } {
                self.colors |= 1 << i;
            }
        }
    }

    fn dispatch_csi(&mut self, final_byte: u8) {
        // DECSCUSR: `CSI n SP q`, 0 (or none) the terminal's default shape.
        if final_byte == b'q' && self.csi.last() == Some(&b' ') {
            let n = &self.csi[..self.csi.len() - 1];
            if n.iter().all(u8::is_ascii_digit) {
                self.cursor_shape = n.iter().any(|&d| d != b'0');
            }
            return;
        }
        // Every other tracked sequence is private; SGR and cursor movement,
        // nearly all of a TUI's output, are not.
        let (prefix, params) = match self.csi.first() {
            Some(&p @ (b'?' | b'>' | b'<' | b'=')) => (p, &self.csi[1..]),
            _ => return,
        };
        // Intermediates (e.g. the space in DECSCUSR `CSI 2 SP q`) make it a
        // different sequence than any tracked here.
        if params.iter().any(|b| (0x20..=0x2f).contains(b)) {
            return;
        }
        let params: Vec<Option<u32>> = params
            .split(|&b| b == b';')
            .map(|p| std::str::from_utf8(p).ok()?.parse().ok())
            .collect();
        let first = params.first().copied().flatten();
        match (prefix, final_byte) {
            (b'?', b'h' | b'l') => {
                let set = final_byte == b'h';
                for mode in params.iter().flatten() {
                    if let Ok(mode) = u16::try_from(*mode) {
                        self.set_dec(mode, set);
                    }
                }
            }
            (b'>', b'u') => {
                let stack = self.kitty_stack();
                stack.pushed = (stack.pushed + 1).min(MAX_KITTY_DEPTH);
            }
            (b'<', b'u') => {
                let n = first.unwrap_or(1).max(1);
                let stack = self.kitty_stack();
                if n >= stack.pushed {
                    // Popping past the child's own entries empties the stack,
                    // which resets all flags.
                    if n > stack.pushed {
                        stack.base_changed = false;
                    }
                    stack.pushed = 0;
                } else {
                    stack.pushed -= n;
                }
            }
            (b'=', b'u') => {
                let stack = self.kitty_stack();
                if stack.pushed == 0 {
                    stack.base_changed = true;
                }
            }
            (b'>', b'm') if first == Some(4) => {
                self.modify_other_keys = params.get(1).copied().flatten().unwrap_or(0) != 0;
            }
            (b'>', b'n') if first == Some(4) => self.modify_other_keys = false,
            _ => {}
        }
    }

    fn set_dec(&mut self, mode: u16, set: bool) {
        if ALT_SCREEN.contains(&mode) {
            self.alt_screen = set.then_some(mode);
            return;
        }
        let changed = if RESET_WHEN_SET.contains(&mode) {
            set
        } else if SET_WHEN_RESET.contains(&mode) {
            !set
        } else {
            return;
        };
        let pos = self.dec.iter().position(|m| *m == mode);
        match (changed, pos) {
            (true, None) => self.dec.push(mode),
            (false, Some(i)) => {
                self.dec.remove(i);
            }
            _ => {}
        }
    }

    fn kitty_stack(&mut self) -> &mut KittyStack {
        if self.alt_screen.is_some() {
            &mut self.kitty_alt
        } else {
            &mut self.kitty_main
        }
    }

    /// RIS (`ESC c`) returns the terminal to its initial state.
    fn full_reset(&mut self) {
        *self = Self::default();
    }
}

fn push_dec(out: &mut Vec<u8>, modes: &[u16], final_byte: u8) {
    if modes.is_empty() {
        return;
    }
    let list: Vec<String> = modes.iter().map(u16::to_string).collect();
    out.extend_from_slice(format!("\x1b[?{}", list.join(";")).as_bytes());
    out.push(final_byte);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn restore_after(chunks: &[&[u8]]) -> Vec<u8> {
        let mut modes = TerminalModes::default();
        for chunk in chunks {
            modes.observe(chunk);
        }
        modes.restore()
    }

    fn show(bytes: &[u8]) -> String {
        String::from_utf8_lossy(bytes)
            .replace('\x1b', "ESC")
            .replace('\x18', "CAN")
    }

    #[test]
    fn nothing_to_restore_after_a_clean_exit() {
        // Claude's fullscreen session: alt screen, SGR any-motion mouse, kitty
        // keyboard, modifyOtherKeys, bracketed paste, focus — then its cleanup.
        let session =
            b"\x1b[?1049h\x1b[?1003h\x1b[?1006h\x1b[>1u\x1b[>4;2m\x1b[?2004h\x1b[?1004h\x1b[?25l";
        let cleanup =
            b"\x1b[?25h\x1b[?1004l\x1b[?2004l\x1b[>4m\x1b[<u\x1b[?1006l\x1b[?1003l\x1b[?1049l";
        assert_eq!(show(&restore_after(&[session, b"frame", cleanup])), "");
        assert_eq!(
            show(&restore_after(&[b"plain \x1b[31mred\x1b[0m output"])),
            ""
        );
    }

    #[test]
    fn killed_fullscreen_tool_leaves_nothing_on() {
        let session =
            b"\x1b[?1049h\x1b[>1u\x1b[?1003;1006h\x1b[>4;2m\x1b[?2004h\x1b[?1004h\x1b[?25l";
        assert_eq!(
            show(&restore_after(&[session])),
            "ESC[<1uESC[?1049lESC[>4mESC[?1003;1006;2004;1004lESC[?25h"
        );
    }

    #[test]
    fn kitty_stacks_are_per_screen() {
        // Pushed once on main, twice on the alternate screen, never popped.
        let out = restore_after(&[b"\x1b[>1u\x1b[?1049h\x1b[>3u\x1b[>7u"]);
        assert_eq!(show(&out), "ESC[<2uESC[?1049lESC[<1u");
        // The child left the alternate screen; its entries there no longer
        // affect input, only the main screen's do.
        let out = restore_after(&[b"\x1b[>1u\x1b[?1049h\x1b[>3u\x1b[?1049l"]);
        assert_eq!(show(&out), "ESC[<1u");
    }

    #[test]
    fn kitty_pops_and_sets_are_tracked() {
        assert_eq!(
            show(&restore_after(&[b"\x1b[>1u\x1b[>1u\x1b[<u"])),
            "ESC[<1u"
        );
        assert_eq!(show(&restore_after(&[b"\x1b[>1u\x1b[>1u\x1b[<2u"])), "");
        // Setting flags without a push changes the shell's entry.
        assert_eq!(show(&restore_after(&[b"\x1b[=5;1u"])), "ESC[=0u");
        // Setting flags on a pushed entry is undone by the pop.
        assert_eq!(show(&restore_after(&[b"\x1b[>1u\x1b[=5u"])), "ESC[<1u");
        // Popping more than pushed empties the stack, resetting all flags.
        assert_eq!(show(&restore_after(&[b"\x1b[=5u\x1b[<9u"])), "");
        // Not kitty: query, SCORC.
        assert_eq!(show(&restore_after(&[b"\x1b[?u\x1b[u"])), "");
    }

    #[test]
    fn modes_split_across_reads() {
        let out = restore_after(&[
            b"text\x1b",
            b"[?10",
            b"02",
            b";1006",
            b"h more \x1b[>",
            b"1u",
        ]);
        assert_eq!(show(&out), "ESC[<1uESC[?1002;1006l");
    }

    #[test]
    fn default_on_modes_restore_by_setting() {
        assert_eq!(show(&restore_after(&[b"\x1b[?7l\x1b[?25l"])), "ESC[?7;25h");
        assert_eq!(show(&restore_after(&[b"\x1b[?7l\x1b[?7h"])), "");
    }

    #[test]
    fn keypad_and_cursor_keys() {
        assert_eq!(show(&restore_after(&[b"\x1b[?1h\x1b="])), "ESC[?1lESC>");
        assert_eq!(show(&restore_after(&[b"\x1b[?1h\x1b=\x1b[?1l\x1b>"])), "");
    }

    #[test]
    fn modify_other_keys_off_forms() {
        assert_eq!(show(&restore_after(&[b"\x1b[>4;2m"])), "ESC[>4m");
        assert_eq!(show(&restore_after(&[b"\x1b[>4;2m\x1b[>4;0m"])), "");
        assert_eq!(show(&restore_after(&[b"\x1b[>4;1m\x1b[>4n"])), "");
        // Other xterm key-modifier resources are not modifyOtherKeys.
        assert_eq!(show(&restore_after(&[b"\x1b[>1;2m"])), "");
    }

    #[test]
    fn synchronized_output_ends_first() {
        assert_eq!(
            show(&restore_after(&[b"\x1b[?1000h\x1b[?2026h half a frame"])),
            "ESC[?2026lESC[?1000l"
        );
    }

    #[test]
    fn sequences_inside_strings_are_not_modes() {
        // An OSC title or DCS payload containing mode-like text changes nothing.
        let out = restore_after(&[b"\x1b]0;[?1000h\x07\x1bP[?1003h\x1b\\"]);
        assert_eq!(show(&out), "");
        // ESC inside a string ends it, as terminals parse it: what follows is
        // a real sequence.
        let out = restore_after(&[b"\x1b]0;title\x1b[?1000h"]);
        assert_eq!(show(&out), "ESC[?1000l");
        // A mode right after an ST-terminated string still counts.
        let out = restore_after(&[b"\x1b]0;title\x1b\\\x1b[?1000h"]);
        assert_eq!(show(&out), "ESC[?1000l");
    }

    #[test]
    fn stream_cut_mid_sequence_is_aborted_before_restore() {
        let out = restore_after(&[b"\x1b[?1000h\x1b]0;unterminated title"]);
        assert_eq!(show(&out), "CANESC[?1000l");
        let out = restore_after(&[b"\x1b[?1000h\x1b[38;5"]);
        assert_eq!(show(&out), "CANESC[?1000l");
        // With no mode to undo, the cut-off sequence still has to end, or
        // the terminal swallows the shell's prompt.
        let out = restore_after(&[b"\x1b]0;unterminated title"]);
        assert_eq!(show(&out), "CAN");
    }

    #[test]
    fn report_subscriptions_are_cancelled() {
        // Theme-change and in-band resize reports would arrive at the shell
        // as typed text.
        assert_eq!(
            show(&restore_after(&[b"\x1b[?2031h\x1b[?2048h"])),
            "ESC[?2031;2048l"
        );
    }

    #[test]
    fn cursor_shape_returns_to_default() {
        assert_eq!(show(&restore_after(&[b"\x1b[5 q"])), "ESC[0 q");
        assert_eq!(show(&restore_after(&[b"\x1b[5 q\x1b[0 q"])), "");
        assert_eq!(show(&restore_after(&[b"\x1b[1 q\x1b[ q"])), "");
    }

    #[test]
    fn every_color_in_one_osc_counts() {
        for (sequence, restored) in [
            (&b"\x1b]10;red;blue\x07"[..], "ESC]110ESC\\ESC]111ESC\\"),
            (b"\x1b]10;?;blue\x07", "ESC]111ESC\\"),
            (b"\x1b]4;0;?;1;red\x07", "ESC]104ESC\\"),
            // Entry 2 is still changed after entry 1 is reset.
            (b"\x1b]4;1;red;2;blue\x07\x1b]104;1\x07", "ESC]104ESC\\"),
            (b"\x1b]4;1;red;2;blue\x07\x1b]104\x07", ""),
        ] {
            assert_eq!(show(&restore_after(&[sequence])), restored);
        }
    }

    #[test]
    fn colors_set_by_osc_are_reset() {
        // opencode sets the cursor color.
        assert_eq!(
            show(&restore_after(&[b"\x1b]12;#eeeeee\x07"])),
            "ESC]112ESC\\"
        );
        assert_eq!(
            show(&restore_after(&[
                b"\x1b]11;rgb:00/00/00\x1b\\\x1b]4;1;red\x07"
            ])),
            "ESC]104ESC\\ESC]111ESC\\"
        );
        assert_eq!(
            show(&restore_after(&[b"\x1b]12;#eeeeee\x07\x1b]112\x07"])),
            ""
        );
        // Queries, split across reads, and a title that looks like a color.
        assert_eq!(
            show(&restore_after(&[
                b"\x1b]1",
                b"1;?\x07\x1b]4;0;?\x07\x1b]0;12;red\x07"
            ])),
            ""
        );
    }

    #[test]
    fn progress_indicator_is_hidden() {
        // Grok shows progress while working.
        assert_eq!(show(&restore_after(&[b"\x1b]9;4;3\x07"])), "ESC]9;4;0ESC\\");
        assert_eq!(
            show(&restore_after(&[b"\x1b]9;4;1;50\x07\x1b]9;4;0;0\x07"])),
            ""
        );
        // OSC 9 without the 4 is a notification.
        assert_eq!(show(&restore_after(&[b"\x1b]9;done\x07"])), "");
    }

    #[test]
    fn full_reset_clears_tracking() {
        assert_eq!(show(&restore_after(&[b"\x1b[?1000h\x1b[>1u\x1bc"])), "");
    }

    #[test]
    fn other_sequences_are_ignored() {
        // SGR, ANSI modes, nF charset, DECSTR (has an intermediate), an
        // untracked DEC mode.
        let out = restore_after(&[b"\x1b[1;31m\x1b[4h\x1b(B\x1b[!p\x1b[?12h"]);
        assert_eq!(show(&out), "");
        // A huge CSI is skipped to its final byte, then tracking resumes.
        let long = [b"\x1b[".as_slice(), &[b'1'; 200], b"m\x1b[?2004h"].concat();
        assert_eq!(show(&restore_after(&[&long])), "ESC[?2004l");
    }
}
