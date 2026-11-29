//! Terminal handling - raw mode setup and signal handlers
//!
//! Key functionality:
//! - TerminalGuard: RAII wrapper that restores terminal on drop
//! - Raw mode: Disable line buffering, echo, etc.
//! - Foreground: hcom leads the terminal's foreground process group
//! - Signal handlers: SIGWINCH, SIGINT, SIGTERM

use anyhow::{Context, Result};
use nix::pty::Winsize;
use nix::sys::signal::{SaFlags, SigAction, SigHandler, SigSet, Signal, sigaction};
use nix::sys::termios::{SetArg, Termios, cfmakeraw, tcgetattr, tcsetattr};
use nix::unistd::isatty;
use std::io;
use std::os::fd::AsRawFd;

use super::{handle_sighup, handle_sigint, handle_sigterm, handle_sigwinch};

/// RAII guard that restores terminal settings on drop.
///
/// When created, puts the terminal into raw mode (no line buffering, no echo,
/// special characters disabled). When dropped, restores the original settings.
///
/// It also moves hcom into its own foreground process group, as a shell does
/// for a job, and hands the terminal back on drop.
///
/// If stdin is not a TTY (headless/background mode), the guard is a no-op.
pub struct TerminalGuard {
    original_termios: Option<Termios>,
    original_foreground: Option<libc::pid_t>,
}

impl TerminalGuard {
    /// Whether hcom took the foreground, and so left its job's process group.
    pub fn took_foreground(&self) -> bool {
        self.original_foreground.is_some()
    }

    /// Create a new terminal guard, setting raw mode
    pub fn new() -> Result<Self> {
        let original_termios = setup_raw_mode()?;
        let original_foreground = original_termios.as_ref().and_then(|_| take_foreground());
        Ok(Self {
            original_termios,
            original_foreground,
        })
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        // While still in the foreground: a background group changing the
        // termios would be stopped.
        if let Some(ref termios) = self.original_termios {
            let _ = tcsetattr(io::stdin(), SetArg::TCSANOW, termios);
        }
        if let Some(pgrp) = self.original_foreground {
            set_foreground(pgrp);
        }
    }
}

/// Lead the terminal's foreground process group, returning the group that led
/// it. Terminals name a pane, and credit its title, by that group's leader.
/// Under a launch script that is bash, and Rex ignores titles a shell sets, so
/// hcom's title never showed.
///
/// Only from the foreground, and only when another process leads the group.
fn take_foreground() -> Option<libc::pid_t> {
    // SAFETY: plain syscalls on stdin and this process; no memory is shared.
    unsafe {
        let original = libc::tcgetpgrp(libc::STDIN_FILENO);
        let own = libc::getpgrp();
        if original < 0 || original != own || own == libc::getpid() {
            return None;
        }
        if libc::setpgid(0, 0) != 0 {
            return None;
        }
        if !set_foreground(libc::getpid()) {
            libc::setpgid(0, original);
            return None;
        }
        Some(original)
    }
}

/// Make `pgrp` the terminal's foreground group. A background group gets
/// SIGTTOU for this unless it blocks the signal.
fn set_foreground(pgrp: libc::pid_t) -> bool {
    // SAFETY: the masks are local and fully initialised by sigemptyset.
    unsafe {
        let mut block: libc::sigset_t = std::mem::zeroed();
        let mut previous: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut block);
        libc::sigaddset(&mut block, libc::SIGTTOU);
        libc::pthread_sigmask(libc::SIG_BLOCK, &block, &mut previous);
        let ok = libc::tcsetpgrp(libc::STDIN_FILENO, pgrp) == 0;
        libc::pthread_sigmask(libc::SIG_SETMASK, &previous, std::ptr::null_mut());
        ok
    }
}

/// Setup raw terminal mode, returns original termios for restoration.
///
/// Returns `None` if stdin is not a TTY (headless/pipe mode), in which case
/// no terminal settings need to be changed or restored.
fn setup_raw_mode() -> Result<Option<Termios>> {
    let stdin = io::stdin();
    if !isatty(&stdin).unwrap_or(false) {
        // Not a TTY - no terminal settings to modify
        return Ok(None);
    }

    let original = tcgetattr(&stdin).context("tcgetattr failed")?;
    let mut raw = original.clone();
    cfmakeraw(&mut raw);
    tcsetattr(&stdin, SetArg::TCSANOW, &raw).context("tcsetattr failed")?;
    Ok(Some(original))
}

/// Get current terminal size
pub fn get_terminal_size() -> Result<Winsize> {
    // SAFETY: Winsize is a C struct with no invariants beyond being properly initialized.
    // mem::zeroed() produces a valid Winsize with all fields set to 0, which is safe.
    let mut ws: Winsize = unsafe { std::mem::zeroed() };

    // SAFETY:
    // - stdout fd is valid: stdout() returns a valid file descriptor (fd 1) inherited from the process
    // - ws is properly initialized via mem::zeroed() above; ioctl will write terminal size to it
    // - TIOCGWINSZ is the correct ioctl request for querying terminal window size
    // - Return value is checked below; on error (ret == -1) or invalid size, we fall back to 80x24
    let ret = unsafe { libc::ioctl(io::stdout().as_raw_fd(), libc::TIOCGWINSZ, &mut ws) };
    if ret == -1 || ws.ws_row == 0 || ws.ws_col == 0 {
        // Fallback to default size
        ws.ws_row = 24;
        ws.ws_col = 80;
    }
    Ok(ws)
}

/// Setup signal handler for a specific signal
fn setup_signal_handler(
    signal: Signal,
    handler: extern "C" fn(libc::c_int),
    restart: bool,
) -> Result<()> {
    let flags = if restart {
        SaFlags::SA_RESTART
    } else {
        SaFlags::empty()
    };
    let action = SigAction::new(SigHandler::Handler(handler), flags, SigSet::empty());
    unsafe { sigaction(signal, &action) }.context(format!("sigaction {:?} failed", signal))?;
    Ok(())
}

/// Setup all required signal handlers
pub fn setup_signal_handlers() -> Result<()> {
    // SIGPIPE: ignore — writes to broken pipes (revoked terminal, closed TCP) return EPIPE
    // instead of killing the process. Without this, a write to stdout after terminal close
    // can race SIGHUP and kill us before cleanup runs.
    let ignore = SigAction::new(SigHandler::SigIgn, SaFlags::empty(), SigSet::empty());
    unsafe { sigaction(Signal::SIGPIPE, &ignore) }.context("sigaction SIGPIPE failed")?;

    // SIGWINCH: restart syscalls (we just update size, no need to interrupt)
    setup_signal_handler(Signal::SIGWINCH, handle_sigwinch, true)?;
    // SIGINT: restart (forwarded to child, we don't exit)
    setup_signal_handler(Signal::SIGINT, handle_sigint, true)?;
    // SIGTERM/SIGHUP: DON'T restart - we need poll() to return EINTR so we can exit
    setup_signal_handler(Signal::SIGTERM, handle_sigterm, false)?;
    setup_signal_handler(Signal::SIGHUP, handle_sighup, false)?;
    Ok(())
}
