//! Terminal launching, script creation, and process management.
//!
//!
//! Handles:
//! - Terminal preset resolution (kitty, wezterm, tmux, etc.)
//! - Bash script creation for tool launches
//! - Terminal process spawning (new window, same terminal, background)
//! - Kill/close operations for managed terminals

use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};

use crate::paths;
use crate::shared::constants::HCOM_IDENTITY_VARS;
use crate::shared::platform;
use crate::shared::terminal_presets::{ArgvTemplate, TERMINAL_ENV_MAP};
use crate::shared::tool_detection::tool_marker_vars;

/// Result of kill_process().
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KillResult {
    Sent,
    AlreadyDead,
    PermissionDenied,
}

impl KillResult {
    /// Wire name used by relay kill RPCs and `hcom kill --json`.
    pub fn as_str(&self) -> &'static str {
        match self {
            KillResult::Sent => "sent",
            KillResult::AlreadyDead => "already_dead",
            KillResult::PermissionDenied => "permission_denied",
        }
    }
}

const TERMINAL_CLOSE_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaneCloseResult {
    pub closed: bool,
    pub retry_command: Option<String>,
}

fn format_close_command(argv: &[String]) -> String {
    argv.iter()
        .map(|arg| {
            #[cfg(windows)]
            {
                if !arg.is_empty()
                    && arg
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || "/_-.=:,@\\".contains(c))
                {
                    arg.clone()
                } else {
                    ps_quote(arg)
                }
            }
            #[cfg(not(windows))]
            {
                crate::tools::args_common::shell_quote(arg)
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// `format_close_command`, with the env vars the command needs set first, in
/// the shell syntax the retry hint is printed for.
/// The command to offer after a failed close. A preset with an inline script
/// has none: it would print the whole script at the user or agent.
fn close_retry_command(env: &[(&str, &str)], argv: &[String]) -> Option<String> {
    (!argv.iter().any(|arg| arg.contains('\n'))).then(|| format_command_with_env(env, argv))
}

fn format_command_with_env(env: &[(&str, &str)], argv: &[String]) -> String {
    let command = format_close_command(argv);
    if env.is_empty() {
        return command;
    }
    #[cfg(windows)]
    let assignments = env
        .iter()
        .map(|(key, value)| format!("$env:{key}={}; ", ps_quote(value)))
        .collect::<String>();
    #[cfg(not(windows))]
    let assignments = env
        .iter()
        .map(|(key, value)| format!("{key}={} ", crate::tools::args_common::shell_quote(value)))
        .collect::<String>();
    format!("{assignments}{command}")
}

/// True if `argv` runs the `name` CLI (`name`, `name.exe` or a full path).
fn argv_runs(argv: &[String], name: &str) -> bool {
    argv.first()
        .and_then(|bin| std::path::Path::new(bin).file_stem())
        .and_then(|stem| stem.to_str())
        .is_some_and(|stem| stem.eq_ignore_ascii_case(name))
}

fn is_herdr_argv(argv: &[String]) -> bool {
    argv_runs(argv, "herdr")
}

fn is_wezterm_argv(argv: &[String]) -> bool {
    argv_runs(argv, "wezterm")
}

/// True if `argv` runs the tmux CLI (`tmux` or a full path).
fn is_tmux_argv(argv: &[String]) -> bool {
    argv.first()
        .and_then(|bin| std::path::Path::new(bin).file_stem())
        .and_then(|stem| stem.to_str())
        .is_some_and(|stem| stem == "tmux")
}

/// True if `pane_id` exists on the tmux server named by `tmux` (a pane's
/// `TMUX` value) and that server is still the process that started the pane.
/// False if the server doesn't answer within `TERMINAL_CLOSE_TIMEOUT`, so a
/// hung server can't keep kill from signalling the process.
fn tmux_pane_on_server(tmux_bin: &str, tmux: &str, pane_id: &str) -> bool {
    let Some(server_pid) = tmux.split(',').nth(1).filter(|pid| !pid.is_empty()) else {
        return false;
    };
    let Ok(mut child) = Command::new(tmux_bin)
        .args(["display-message", "-p", "-t", pane_id, "#{pid}"])
        .env("TMUX", tmux)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
    else {
        return false;
    };
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => break,
            Ok(None) if started.elapsed() < TERMINAL_CLOSE_TIMEOUT => {
                std::thread::sleep(Duration::from_millis(25));
            }
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                eprintln!(
                    "Timed out after {}s asking tmux about pane {pane_id}; not closing it",
                    TERMINAL_CLOSE_TIMEOUT.as_secs()
                );
                return false;
            }
            _ => return false,
        }
    }
    let mut out = String::new();
    child
        .stdout
        .take()
        .is_some_and(|mut stdout| std::io::Read::read_to_string(&mut stdout, &mut out).is_ok())
        && out.trim() == server_pid
}

/// Terminal info resolved for an instance.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct TerminalInfo {
    #[serde(rename = "terminal_preset")]
    pub preset_name: String,
    pub pane_id: String,
    pub process_id: String,
    pub kitty_listen_on: String,
    pub terminal_id: String,
    pub zellij_session_name: String,
    /// The pane's `HERDR_SOCKET_PATH`: which herdr server (session) owns it.
    pub herdr_socket_path: String,
    /// The pane's `WEZTERM_UNIX_SOCKET`: which wezterm GUI process owns it.
    pub wezterm_unix_socket: String,
    /// The pane's `TMUX` (`socket,server_pid,session`): which tmux server owns it.
    pub tmux: String,
}

/// Result from launch_terminal.
#[derive(Debug)]
pub enum LaunchResult {
    /// Background mode: (log_file_path, pid)
    Background(String, u32),
    /// Success (run_here or new window)
    Success,
    /// Failed
    Failed(String),
}

/// macOS app bundle fallback commands for cross-platform terminals.
/// Used when CLI binary isn't in PATH but .app bundle is installed.
const MACOS_APP_FALLBACKS: &[(&str, ArgvTemplate)] = &[
    (
        "kitty-window",
        &[
            "open",
            "-n",
            "-a",
            "kitty.app",
            "--args",
            "-o",
            "allow_remote_control=socket-only",
            "--listen-on",
            "unix:/tmp/hcom-kitty-{process_id}",
            "-o",
            "macos_quit_when_last_window_closed=yes",
            "bash",
            "{script}",
        ],
    ),
    (
        "wezterm-window",
        &[
            "open",
            "-n",
            "-a",
            "WezTerm.app",
            "--args",
            "start",
            "--",
            "bash",
            "{script}",
        ],
    ),
    (
        "alacritty",
        &[
            "open",
            "-n",
            "-a",
            "Alacritty.app",
            "--args",
            "-e",
            "bash",
            "{script}",
        ],
    ),
];

/// Terminal context vars stripped from the env before spawning a terminal launcher subprocess.
/// Prevents outer terminal identity from leaking into newly-launched terminal panes.
/// Must stay in sync with every env var read by detect_terminal_from_env().
pub(crate) const TERMINAL_CONTEXT_VARS: &[&str] = &[
    // Multiplexers
    "CMUX_WORKSPACE_ID",
    "CMUX_SURFACE_ID",
    "TMUX_PANE",
    "ZELLIJ_PANE_ID",
    // GPU/rich terminals
    "KITTY_WINDOW_ID",
    "KITTY_PID",
    "KITTY_LISTEN_ON",
    "WEZTERM_PANE",
    "WAVETERM_BLOCKID",
    // `rex` gets its pane back in `spawn_terminal_process`. The resume token
    // belongs to this pane's pty and must not reach another terminal.
    "REX_BLOCK",
    "OSC7577_TOKEN",
    // Bare terminal emulators
    "GHOSTTY_RESOURCES_DIR",
    "ITERM_SESSION_ID",
    "ALACRITTY_WINDOW_ID",
    "PTYXIS_PROFILE",
    "PTYXIS_VERSION",
    "GNOME_TERMINAL_SCREEN",
    "KONSOLE_DBUS_WINDOW",
    "TERMINATOR_UUID",
    "TILIX_ID",
    "WT_SESSION",
    // HERDR_* not stripped: the herdr preset's CLI (`herdr tab create` /
    // `herdr pane run ...`) resolves its server socket from $HERDR_SOCKET_PATH;
    // the delivery loop also reuses it for `pane.rename`.
    // Other presets pass the socket via CLI flag (e.g. `kitty @ --to
    // {kitty_listen}`) and don't need their identity vars to survive in the
    // launcher env.
    // Generic terminal identity
    "TERM_PROGRAM",
    "TERM_SESSION_ID",
];

/// Terminal color/capability vars should come from the terminal/PTY that hosts
/// the child. Forwarding a parent's `TERM=dumb`, test-harness `NO_COLOR`, or
/// stale truecolor state into a new kitty pane can make otherwise-capable tools
/// render in black and white.
pub(crate) const TERMINAL_COLOR_VARS: &[&str] = &[
    "TERM",
    "COLORTERM",
    "NO_COLOR",
    "CLICOLOR",
    "CLICOLOR_FORCE",
    "FORCE_COLOR",
];

/// The color overrides among [`TERMINAL_COLOR_VARS`], also kept off the
/// terminal launcher itself: `wezterm cli split-pane` copies its caller's env
/// into the new pane, so a parent's `NO_COLOR` would reach the child anyway.
/// `TERM`/`COLORTERM` stay, since launchers like tmux need a usable `TERM`.
const TERMINAL_COLOR_OVERRIDE_VARS: &[&str] =
    &["NO_COLOR", "CLICOLOR", "CLICOLOR_FORCE", "FORCE_COLOR"];

/// Detect terminal preset from inherited environment variables.
/// Used for same-terminal PTY launches (run_here=True) to enable close-on-kill.
/// Checks built-in env map first, then TOML presets with pane_id_env defined.
pub fn detect_terminal_from_env() -> Option<String> {
    // Built-in mappings
    for &(env_var, preset_name) in TERMINAL_ENV_MAP {
        if std::env::var(env_var)
            .ok()
            .filter(|v| !v.is_empty())
            .is_some()
        {
            return Some(preset_name.to_string());
        }
    }
    // TOML-defined presets with pane_id_env
    let toml_path = crate::paths::config_toml_path();
    if let Some(presets_val) = crate::config::load_toml_presets(&toml_path)
        && let Some(table) = presets_val.as_table()
    {
        for (name, val) in table {
            if let Some(env_var) = val.get("pane_id_env").and_then(|v| v.as_str())
                && std::env::var(env_var)
                    .ok()
                    .filter(|v| !v.is_empty())
                    .is_some()
            {
                return Some(name.clone());
            }
        }
    }
    // TERM_PROGRAM value-based detection (terminals without a unique env var)
    if let Ok(term_prog) = std::env::var("TERM_PROGRAM") {
        match term_prog.as_str() {
            "ghostty" => return Some("ghostty".to_string()),
            "iTerm.app" => return Some("iterm".to_string()),
            "Apple_Terminal" => return Some("terminal.app".to_string()),
            "WarpTerminal" => return Some("warp".to_string()),
            _ => {}
        }
    }
    None
}

/// Find macOS .app bundle in common locations.
fn find_macos_app(name: &str) -> Option<PathBuf> {
    let app_name = if name.ends_with(".app") {
        name.to_string()
    } else {
        format!("{}.app", name)
    };

    let home = std::env::var("HOME").ok()?;
    let search_dirs = [
        PathBuf::from("/Applications"),
        PathBuf::from("/System/Applications"),
        PathBuf::from("/System/Applications/Utilities"),
        PathBuf::from(home).join("Applications"),
    ];

    for base in &search_dirs {
        let app_path = base.join(&app_name);
        if app_path.exists() {
            return Some(app_path);
        }
    }
    None
}

/// Replace `open -a <app>` app names with absolute `.app` bundle paths, in place
/// on an argv vector.
///
/// This is only safe for app-launch commands where `open` passes argv via
/// `--args`. Plain file-open forms like `open -a Terminal {script}` must keep
/// `-a`, otherwise `open` treats the app bundle and script as regular paths and
/// falls back to file association for the script. No-ops if no `--args` tail is
/// present or no app flag is found.
fn rewrite_open_argv_with_app_path(argv: &mut Vec<String>, app_path: &Path) {
    for idx in 0..argv.len().saturating_sub(1) {
        let flag = &argv[idx];
        let takes_app_arg = flag == "-a"
            || (flag.starts_with('-')
                && !flag.starts_with("--")
                && flag.chars().skip(1).any(|c| c == 'a'));
        if takes_app_arg {
            let has_args_tail = argv.iter().skip(idx + 2).any(|part| part == "--args");
            if !has_args_tail {
                return;
            }
            let app_path_str = app_path.to_string_lossy().to_string();
            if flag == "-a" {
                argv.remove(idx);
                argv[idx] = app_path_str;
            } else {
                let mut rewritten_flag = String::from("-");
                for ch in flag.chars().skip(1) {
                    if ch != 'a' {
                        rewritten_flag.push(ch);
                    }
                }
                if rewritten_flag == "-" {
                    argv.remove(idx);
                    argv[idx] = app_path_str;
                } else {
                    argv[idx] = rewritten_flag;
                    argv[idx + 1] = app_path_str;
                }
            }
            return;
        }
    }
}

fn rewrite_macos_open_app_argv(argv: &mut Vec<String>, app_name: &str) {
    if !cfg!(target_os = "macos") {
        return;
    }
    if let Some(app_path) = find_macos_app(app_name) {
        rewrite_open_argv_with_app_path(argv, &app_path);
    }
}

fn should_use_command_extension(background: bool, terminal_mode: &str) -> bool {
    !background
        && cfg!(target_os = "macos")
        && (terminal_mode == "default" || terminal_mode == "terminal.app")
}

/// Find kitten binary — PATH first, then macOS app bundle.
fn find_kitten_binary() -> Option<String> {
    if let Some(path) = which_bin("kitten") {
        return Some(path);
    }
    if cfg!(target_os = "macos")
        && let Some(app) = find_macos_app("kitty")
    {
        let full = app.join("Contents/MacOS/kitten");
        if full.exists() {
            return Some(full.to_string_lossy().to_string());
        }
    }
    None
}

/// A kitty that answered remote control, and where `kitten @ launch` may aim.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KittyRemote {
    /// Address passed as `kitten @ --to`.
    pub socket: String,
    /// The launcher's `KITTY_WINDOW_ID`, kept only when `socket` belongs to
    /// the kitty that window lives in. Window IDs restart at 1 in every kitty,
    /// so pinning one against another kitty would target an unrelated window.
    pub window_id: Option<String>,
}

/// Socket name prefix of the kitty instances `kitty-window` starts.
const HCOM_KITTY_SOCKET_PREFIX: &str = "hcom-kitty-";

/// Find a kitty that accepts remote control over a socket.
///
/// Inside kitty, the window ID is kept only with a socket of that same kitty:
/// `KITTY_LISTEN_ON`, or one named `...-{KITTY_PID}` (kitty appends its PID to
/// a kitty.conf `listen_on`). Any other reachable kitty is returned without a
/// window, the user's own ahead of `kitty-window` agents' instances.
pub fn find_kitty_remote() -> Option<KittyRemote> {
    find_kitty_remote_where(|_| true)
}

/// [`find_kitty_remote`] limited to the user's own kitty, leaving out the
/// instances `kitty-window` starts for agents: those answer remote control
/// whatever the user's kitty.conf says.
pub fn find_user_kitty_remote() -> Option<KittyRemote> {
    find_kitty_remote_where(|socket| !is_hcom_kitty_socket(socket))
}

fn find_kitty_remote_where(allowed: impl Fn(&str) -> bool) -> Option<KittyRemote> {
    let kitten = find_kitten_binary()?;
    let env = |name: &str| std::env::var(name).ok().filter(|v| !v.is_empty());
    resolve_kitty_remote(
        env("KITTY_WINDOW_ID").as_deref(),
        env("KITTY_LISTEN_ON").as_deref(),
        env("KITTY_PID").as_deref(),
        kitty_socket_candidates,
        |socket| {
            allowed(socket)
                && kitty_window_listing(&[kitten.clone(), "@".into(), "--to".into(), socket.into()])
                    .is_some()
        },
    )
}

fn is_hcom_kitty_socket(socket: &str) -> bool {
    Path::new(socket.trim_start_matches("unix:"))
        .file_name()
        .is_some_and(|name| name.to_string_lossy().starts_with(HCOM_KITTY_SOCKET_PREFIX))
}

fn resolve_kitty_remote(
    window_id: Option<&str>,
    listen_on: Option<&str>,
    kitty_pid: Option<&str>,
    candidates: impl FnOnce() -> Vec<String>,
    reachable: impl Fn(&str) -> bool,
) -> Option<KittyRemote> {
    // `fd:` addresses only work from inside the process kitty handed them to.
    let reachable = |socket: &str| !socket.starts_with("fd:") && reachable(socket);
    // Checked rather than trusted: a tmux server that outlived its kitty
    // still carries that kitty's address.
    if let Some(socket) = listen_on.filter(|s| reachable(s)) {
        return Some(KittyRemote {
            socket: socket.to_string(),
            window_id: window_id.map(str::to_string),
        });
    }
    let candidates = candidates();
    if let (Some(window_id), Some(pid)) = (window_id, kitty_pid)
        && let Some(socket) = candidates
            .iter()
            .find(|s| kitty_socket_pid(s) == Some(pid) && reachable(s))
    {
        return Some(KittyRemote {
            socket: socket.clone(),
            window_id: Some(window_id.to_string()),
        });
    }
    candidates
        .into_iter()
        .find(|s| reachable(s))
        .map(|socket| KittyRemote {
            socket,
            window_id: None,
        })
}

/// The PID kitty appended to a kitty.conf `listen_on` (`unix:/tmp/kitty-123`).
fn kitty_socket_pid(socket: &str) -> Option<&str> {
    let (_, pid) = socket.rsplit_once('-')?;
    (!pid.is_empty() && pid.bytes().all(|b| b.is_ascii_digit())).then_some(pid)
}

/// This user's kitty sockets to probe, most likely first.
///
/// kitty.conf `listen_on` paths are usually absolute (`/tmp/...`), and
/// relative ones land in kitty's temp dir (`$TMPDIR`, which on macOS isn't
/// `/tmp`). Linux abstract sockets (`unix:@name`) aren't searched: nothing
/// shows who owns one, and inside kitty `KITTY_LISTEN_ON` names it anyway.
fn kitty_socket_candidates() -> Vec<String> {
    let mut dirs = vec![PathBuf::from("/tmp")];
    let temp = std::env::temp_dir();
    if !dirs.iter().any(|d| same_dir(d, &temp)) {
        dirs.push(temp);
    }
    let mut sockets: Vec<(bool, Option<std::time::SystemTime>, String)> = Vec::new();
    for dir in &dirs {
        let Ok(entries) = fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            let path = entry.path();
            if !name.contains("kitty") || !crate::sys::fs::is_socket(&path) {
                continue;
            }
            let Ok(meta) = fs::metadata(&path) else {
                continue;
            };
            // Anyone can create a socket in /tmp; only talk to our own.
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                // SAFETY: geteuid has no preconditions and cannot fail.
                if meta.uid() != unsafe { libc::geteuid() } {
                    continue;
                }
            }
            sockets.push((
                name.starts_with(HCOM_KITTY_SOCKET_PREFIX),
                meta.modified().ok(),
                format!("unix:{}", path.display()),
            ));
        }
    }
    // The user's own kitty first, `kitty-window` agents' instances only as a
    // last resort; newest first within each (names carry PIDs, not age).
    sockets.sort_by_key(|(agent_owned, modified, _)| (*agent_owned, std::cmp::Reverse(*modified)));
    sockets.into_iter().map(|(_, _, socket)| socket).collect()
}

fn same_dir(a: &Path, b: &Path) -> bool {
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    }
}

fn normalize_terminal_mode_for_launch(
    mut terminal_mode: String,
    opens_new_window: bool,
    run_here: bool,
) -> (String, Option<KittyRemote>) {
    let mut kitty = None;

    if opens_new_window {
        if terminal_mode == "default"
            && let Some(detected) = detect_terminal_from_env()
            // These terminals' env vars can outlive a usable launcher: Ptyxis
            // is commonly a Flatpak with no host-side `ptyxis`, and Ghostty's
            // SSH integration carries TERM_PROGRAM to remote hosts. Keep
            // `default` in that case and use the normal fallback selection
            // below. A configured `binary` override (for example, a wrapper
            // around `flatpak run`) is honored.
            && (!matches!(detected.as_str(), "ptyxis" | "ghostty")
                || is_preset_available(&detected))
        {
            // A split needs remote control, which kitty has off by default;
            // pick like the `kitty` preset: a tab in another reachable kitty
            // (possibly an earlier agent's `kitty-window` instance), else a
            // new window.
            terminal_mode = if detected == "kitty-split" {
                "kitty".to_string()
            } else {
                detected
            };
        }
        if terminal_mode == "kitty" {
            kitty = find_kitty_remote();
            terminal_mode = match &kitty {
                Some(remote) if remote.window_id.is_some() => "kitty-split",
                Some(_) => "kitty-tab",
                None => "kitty-window",
            }
            .to_string();
        } else if terminal_mode == "wezterm" {
            if std::env::var("WEZTERM_PANE")
                .ok()
                .filter(|v| !v.is_empty())
                .is_some()
            {
                terminal_mode = "wezterm-split".to_string();
            } else if wezterm_reachable() {
                terminal_mode = "wezterm-tab".to_string();
            } else {
                terminal_mode = "wezterm-window".to_string();
            }
        } else if terminal_mode == "kitty-tab" || terminal_mode == "kitty-split" {
            kitty = find_kitty_remote();
        }
    } else if run_here {
        // The agent runs in this terminal, so only the terminal detected here
        // can close its pane on kill. A configured or requested preset names
        // where new windows open; recording it would have kill try to close a
        // pane in a terminal the agent never ran in.
        terminal_mode = detect_terminal_from_env().unwrap_or_else(|| "default".to_string());
    }

    (terminal_mode, kitty)
}

pub fn resolve_terminal_mode_for_tips(
    terminal: Option<&str>,
    config_terminal: &str,
    background: bool,
    run_here: bool,
) -> (String, bool) {
    let explicit_terminal = terminal.filter(|t| !t.is_empty()).or_else(|| {
        (config_terminal != "default" && !config_terminal.is_empty()).then_some(config_terminal)
    });

    let requested = explicit_terminal.unwrap_or("default").to_string();
    let (resolved, _) =
        normalize_terminal_mode_for_launch(requested, !background && !run_here, run_here);

    (
        resolved.clone(),
        explicit_terminal.is_none() && resolved != "default",
    )
}

/// Check if a wezterm mux server is reachable.
pub fn wezterm_reachable() -> bool {
    Command::new("wezterm")
        .args(["cli", "list"])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// Candidate file names to probe for `name` in a PATH directory. On Windows an
/// extension-less name is expanded with PATHEXT (`.exe`, `.cmd`, …); elsewhere
/// the name is used verbatim.
pub(crate) fn which_candidates(dir: &Path, name: &str) -> Vec<std::path::PathBuf> {
    #[cfg(windows)]
    {
        if Path::new(name).extension().is_some() {
            return vec![dir.join(name)];
        }
        let exts = std::env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".to_string());
        let mut out: Vec<std::path::PathBuf> = exts
            .split(';')
            .filter(|e| !e.is_empty())
            .map(|ext| dir.join(format!("{name}{ext}")))
            .collect();
        out.push(dir.join(name));
        out
    }
    #[cfg(not(windows))]
    {
        vec![dir.join(name)]
    }
}

/// Per-user bin dirs searched after PATH, in order.
///
/// Tool-specific dirs are where each official installer puts its binary.
/// `~/.local/bin` is the default for Codex, Copilot, Qoder, agy, OMP, Cursor, Pi and
/// Claude's native installer; `~/.bun/bin` is where `bun install -g` links
/// npm-published CLIs (pi, omp, opencode, gemini, ...).
fn fallback_bin_dirs(home: &Path, name: &str) -> Vec<std::path::PathBuf> {
    const LOCAL: &[&str] = &[".local", "bin"];
    const BUN: &[&str] = &[".bun", "bin"];
    let dirs: &[&[&str]] = match name {
        // Native installer (~/.local/bin) before the legacy ~/.claude/bin copy.
        "claude" => &[&[".claude", "local"], LOCAL, &[".claude", "bin"], BUN],
        "opencode" => &[&[".opencode", "bin"], LOCAL, BUN],
        "kilo" => &[&[".kilo", "bin"], LOCAL, BUN],
        "grok" => &[&[".grok", "bin"], LOCAL, BUN],
        "kimi" => &[&[".kimi-code", "bin"], LOCAL, BUN],
        "pi" => &[&[".pi", "agent", "bin"], LOCAL, BUN],
        _ => &[LOCAL, BUN],
    };
    dirs.iter()
        .map(|parts| {
            parts
                .iter()
                .fold(home.to_path_buf(), |p, part| p.join(part))
        })
        .collect()
}

fn which_in_fallback_dirs(home: &Path, name: &str) -> Option<String> {
    fallback_bin_dirs(home, name)
        .iter()
        .flat_map(|dir| which_candidates(dir, name))
        .find(|candidate| candidate.is_file())
        .map(|candidate| candidate.to_string_lossy().to_string())
}

/// The PATH that binary lookups search.
pub(crate) fn search_path() -> Option<std::ffi::OsString> {
    #[cfg(test)]
    if let Some(path) = test_search_path::current() {
        return Some(path);
    }
    std::env::var_os("PATH")
}

/// Points binary lookups on this thread at another PATH. Changing the real one
/// breaks any test running in parallel that spawns `sh`, `sleep` or `ps`.
#[cfg(test)]
pub(crate) mod test_search_path {
    use std::cell::RefCell;
    use std::ffi::OsString;

    thread_local! {
        static OVERRIDE: RefCell<Option<OsString>> = const { RefCell::new(None) };
    }

    pub(super) fn current() -> Option<OsString> {
        OVERRIDE.with_borrow(Clone::clone)
    }

    pub(crate) struct Guard(Option<OsString>);

    pub(crate) fn set(path: impl Into<OsString>) -> Guard {
        Guard(OVERRIDE.replace(Some(path.into())))
    }

    impl Drop for Guard {
        fn drop(&mut self) {
            OVERRIDE.set(self.0.take());
        }
    }
}

/// Simple `which` implementation — find binary in PATH.
pub fn which_bin(name: &str) -> Option<String> {
    // `split_paths` uses the platform separator (`;` on Windows, `:` elsewhere),
    // which also avoids splitting Windows drive letters like `C:`. PATH being
    // entirely unset (rather than merely lacking `name`) still falls through
    // to the well-known-location fallbacks below.
    if let Some(path_var) = search_path() {
        for dir in std::env::split_paths(&path_var) {
            for candidate in which_candidates(&dir, name) {
                if candidate.is_file() {
                    return Some(candidate.to_string_lossy().to_string());
                }
            }
        }
    }

    // Fallback: install locations that are often missing from PATH (GUI or
    // hook-spawned shells, or the user never added them).
    if let Some(found) = dirs::home_dir().and_then(|home| which_in_fallback_dirs(&home, name)) {
        return Some(found);
    }

    #[cfg(windows)]
    if name.eq_ignore_ascii_case("agy")
        && let Some(local_app_data) = std::env::var_os("LOCALAPPDATA")
    {
        let fallback = Path::new(&local_app_data)
            .join("agy")
            .join("bin")
            .join("agy.exe");
        if fallback.is_file() {
            return Some(fallback.to_string_lossy().into_owned());
        }
    }

    None
}

/// Build a command for a PATH-resolved executable, including Windows npm
/// `.cmd`/`.bat` shims that CreateProcess cannot execute directly.
pub fn executable_command(name: &str) -> Command {
    let resolved = which_bin(name).unwrap_or_else(|| name.to_string());
    #[cfg(windows)]
    if Path::new(&resolved)
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("cmd") || ext.eq_ignore_ascii_case("bat"))
    {
        let mut command = Command::new("cmd.exe");
        command.args(["/d", "/c"]).arg(resolved);
        return command;
    }
    Command::new(resolved)
}

/// Bypass npm's Windows `codex.cmd` shim when launching the interactive tool.
///
/// The shim expands `%*` through cmd.exe, which corrupts quote-bearing config
/// values such as the multiline `developer_instructions` bootstrap. Invoking
/// the package's Node entrypoint directly preserves Rust's argv boundaries.
#[cfg(windows)]
pub fn resolve_windows_tool_launcher(tool: &str, resolved: &str) -> Option<(String, Vec<String>)> {
    if tool != "codex"
        || !Path::new(resolved)
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("cmd"))
    {
        return None;
    }
    let prefix = Path::new(resolved).parent()?;
    let entrypoint = prefix.join("node_modules/@openai/codex/bin/codex.js");
    if !entrypoint.is_file() {
        return None;
    }
    let node = which_bin("node")?;
    Some((node, vec![entrypoint.to_string_lossy().into_owned()]))
}

/// Resolve the `bash` command to run on Unix, preferring a `PATH` match and
/// falling back to `/bin/bash`. Shared by the background and run-here launch
/// paths so they can't drift on which `bash` gets invoked.
fn resolve_bash_command() -> String {
    which_bin("bash").unwrap_or_else(|| "/bin/bash".to_string())
}

/// Check if a file has a node shebang (#!/usr/bin/env node or similar).
/// Used on Termux to detect npm-installed tools that need `node <path>` rewrite.
pub fn has_node_shebang(path: &str) -> bool {
    use std::io::Read;
    let Ok(mut f) = std::fs::File::open(path) else {
        return false;
    };
    let mut buf = [0u8; 64];
    let Ok(n) = f.read(&mut buf) else {
        return false;
    };
    let header = String::from_utf8_lossy(&buf[..n]);
    header.starts_with("#!") && header.contains("node")
}

const TERMUX_CODEX_WRAPPER_PATH: &str = "/data/data/com.termux/files/usr/bin/codex";
const TERMUX_CODEX_INNER_WRAPPER_PATH: &str =
    "/data/data/com.termux/files/usr/lib/node_modules/@mmmbuto/codex-cli-termux/bin/codex";
const TERMUX_SH_PATH: &str = "/data/data/com.termux/files/usr/bin/sh";
const TERMUX_PREFIX: &str = "/data/data/com.termux/files/usr";

/// Whether the host Termux installation is visible from this process.
///
/// This is intentionally broader than `is_native_termux_runtime()`: PRoot
/// exposes host Termux paths and environment variables inside the distro.
fn termux_host_visible() -> bool {
    platform::is_termux()
}

fn native_termux_prefix() -> bool {
    std::env::var("PREFIX")
        .ok()
        .is_some_and(|prefix| Path::new(&prefix) == Path::new(TERMUX_PREFIX))
}

fn proc_self_root_is_root() -> bool {
    fs::read_link("/proc/self/root").is_ok_and(|root| root == Path::new("/"))
}

fn is_native_termux_runtime_from(
    is_android_target: bool,
    host_visible: bool,
    has_native_prefix: bool,
    self_root_is_root: bool,
) -> bool {
    is_android_target && host_visible && has_native_prefix && self_root_is_root
}

/// Whether this process can safely dispatch scripts into native Termux.
fn is_native_termux_runtime() -> bool {
    is_native_termux_runtime_from(
        cfg!(target_os = "android"),
        termux_host_visible(),
        native_termux_prefix(),
        proc_self_root_is_root(),
    )
}

/// Alternatives to a new GUI window, appended to errors when none can be opened.
fn no_window_alternatives(tool: &str) -> String {
    let tool = if tool.is_empty() { "<tool>" } else { tool };
    format!(
        "Use one of:\n  \
         hcom {tool} --headless         run in the background, no window\n  \
         hcom {tool} --terminal tmux    run in a detached tmux session"
    )
}

fn proot_termux_launch_error(tool: &str) -> String {
    format!(
        "Cannot open a native Termux window from this PRoot runtime:\n\
         the generated command uses PRoot paths and Linux/glibc binaries that cannot run\n\
         in host Termux.\n\n{}",
        no_window_alternatives(tool)
    )
}

fn no_terminal_emulator_error(tool: &str) -> String {
    format!(
        "No terminal emulator found to open a new window (no GUI session?).\n\n{}",
        no_window_alternatives(tool)
    )
}

fn validate_termux_dispatch_status(status: std::process::ExitStatus) -> Result<()> {
    if status.success() {
        Ok(())
    } else {
        bail!("Termux RUN_COMMAND dispatch failed: {status}")
    }
}

/// Resolve Termux-only tool launch quirks.
///
/// Most npm-installed tools can run as `node <wrapper.js> ...`, but the
/// third-party `codex-cli-termux` wrapper breaks in stripped `RUN_COMMAND`
/// environments when its JS wrapper tries to spawn the nested shell wrapper
/// directly. Bypass that path by invoking the inner wrapper with `sh`.
pub fn resolve_termux_tool_launcher(
    tool_name: &str,
    resolved: &str,
) -> Option<(String, Vec<String>)> {
    if !is_native_termux_runtime() {
        return None;
    }

    if tool_name == "codex"
        && resolved == TERMUX_CODEX_WRAPPER_PATH
        && Path::new(TERMUX_CODEX_INNER_WRAPPER_PATH).exists()
    {
        let sh = which_bin("sh").unwrap_or_else(|| TERMUX_SH_PATH.to_string());
        return Some((sh, vec![TERMUX_CODEX_INNER_WRAPPER_PATH.to_string()]));
    }

    if has_node_shebang(resolved) {
        let node = which_bin("node").unwrap_or_else(|| platform::TERMUX_NODE_PATH.to_string());
        return Some((node, vec![resolved.to_string()]));
    }

    None
}

/// Resolve binary to full path via macOS app bundle fallback.
fn resolve_binary_path(binary: &str, app_name: Option<&str>, preset_name: &str) -> Option<String> {
    if which_bin(binary).is_some() {
        return None; // Already on PATH
    }
    if binary == "rex" {
        return rex_cli_path();
    }
    if !cfg!(target_os = "macos") {
        return None;
    }
    let app = find_macos_app(app_name.unwrap_or(preset_name))?;
    let full_path = app.join("Contents/MacOS").join(binary);
    if full_path.exists() {
        Some(full_path.to_string_lossy().to_string())
    } else {
        None
    }
}

/// The rex CLI when it isn't on PATH. Rex panes name its directory in
/// `REX_BIN_DIR`. On macOS it also ships inside the server app, never as
/// `Rex.app/Contents/MacOS/rex`: on a case-insensitive volume that is the app.
fn rex_cli_path() -> Option<String> {
    let mut dirs: Vec<PathBuf> = std::env::var_os("REX_BIN_DIR")
        .map(PathBuf::from)
        .into_iter()
        .collect();
    if cfg!(target_os = "macos") {
        if let Some(home) = dirs::home_dir() {
            dirs.push(home.join(
                "Library/Application Support/com.superlogical.rex/RexServer/Versions/Current/Rex Server.app/Contents/MacOS",
            ));
        }
        dirs.push(PathBuf::from(
            "/Applications/Rex.app/Contents/Helpers/Rex Server.rex/Contents/MacOS",
        ));
    }
    dirs.into_iter()
        .map(|dir| dir.join("rex"))
        .find(|path| path.is_file())
        .map(|path| path.to_string_lossy().into_owned())
}

/// The rule that lets Rex resume agents from the `hcom r <name>` that `hcom pty`
/// reports (OSC 7577). Base names are `[a-z0-9_]+`, which `rex.match.id` covers.
pub const REX_TRUST_RULE: &str =
    r#"rex.set("resume.trust.hcom", { command = { "hcom", "r", rex.match.id } })"#;

/// The rex CLI, on PATH or where Rex installs it.
pub fn rex_cli() -> Option<String> {
    which_bin("rex").or_else(rex_cli_path)
}

/// What Rex makes of its config file, from `rex config check`.
pub struct RexConfig {
    /// The file Rex reads.
    pub path: PathBuf,
    /// A resume rule named `hcom` is in force.
    pub trusts_hcom: bool,
    /// Errors and warnings, as `source: message`.
    pub diagnostics: Vec<String>,
}

/// Ask Rex, so comments, `require`d files and mistakes in the file count as
/// Rex counts them. `None` without a rex CLI.
pub fn rex_config() -> Option<RexConfig> {
    let output = Command::new(rex_cli()?)
        .args(["config", "check", "--json", "--autostart=false"])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    parse_rex_config(&output.stdout)
}

fn parse_rex_config(json: &[u8]) -> Option<RexConfig> {
    let value: serde_json::Value = serde_json::from_slice(json).ok()?;
    let path = PathBuf::from(value.get("path")?.as_str()?);
    let trusts_hcom = value
        .get("resume_rules")
        .and_then(|rules| rules.as_array())
        .is_some_and(|rules| {
            rules
                .iter()
                .any(|rule| rule.get("name").and_then(|n| n.as_str()) == Some("hcom"))
        });
    let diagnostics = value
        .get("diagnostics")
        .and_then(|d| d.as_array())
        .map(|items| {
            items
                .iter()
                .map(|d| {
                    let field = |k| d.get(k).and_then(|v| v.as_str()).unwrap_or("");
                    format!("{}: {}", field("source"), field("message"))
                })
                .collect()
        })
        .unwrap_or_default();
    Some(RexConfig {
        path,
        trusts_hcom,
        diagnostics,
    })
}

/// Whether Rex has a trust rule for hcom in force.
pub fn rex_trusts_hcom() -> bool {
    rex_config().is_some_and(|config| config.trusts_hcom)
}

/// Have a running Rex server read its config again. Never starts one.
pub fn rex_reload_config() -> bool {
    let Some(rex) = rex_cli() else {
        return false;
    };
    Command::new(rex)
        .args(["config", "reload", "--autostart=false"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

/// True if `tok` names a bash-family interpreter — its file stem is `bash`
/// (case-insensitive), covering `bash`, `bash.exe`, `/bin/bash`, and
/// `C:\...\bash.exe`.
#[cfg(any(windows, test))]
fn is_bash_interp(tok: &str) -> bool {
    std::path::Path::new(tok)
        .file_stem()
        .and_then(|s| s.to_str())
        .is_some_and(|stem| stem.eq_ignore_ascii_case("bash"))
}

/// Detect an unrunnable non-adjacent bash-family `{script}` custom template: a
/// bash-family interpreter token (`bash`, `bash.exe`, `/bin/bash`, …) with a
/// LATER (non-adjacent) `{script}`, so the generated `.ps1` would be handed to
/// bash and can't be rewritten by a simple splice — e.g. `bash -c {script}`,
/// `bash -x {script}`, `bash.exe -i {script}`. Returns the offending
/// interpreter token. Adjacent `<interp> {script}` is handled by
/// `shellify_bash_script_pair` and is NOT flagged.
#[cfg(any(windows, test))]
fn unsupported_bash_script_interp(argv: &[String]) -> Option<String> {
    let interp = argv.iter().position(|a| is_bash_interp(a))?;
    let script = argv.iter().position(|a| a.contains("{script}"))?;
    if script <= interp + 1 {
        return None;
    }
    Some(argv[interp].clone())
}

/// Rewrite an adjacent bash-family `{script}` executor pair to PowerShell in a
/// custom (non-preset) command argv, so the generated `.ps1` runs on Windows
/// without requiring Git Bash on PATH. Matches an adjacent `<interp>` +
/// `{script}` pair anywhere in the argv — not just at argv[0] — where
/// `<interp>` is any bash-family token (`bash`, `bash.exe`, `/bin/bash`, …).
/// A bash-family token with a NON-adjacent `{script}` (e.g. `bash -c {script}`)
/// can't be rewritten by a simple splice — it is rejected with a clear error
/// instead of silently launching a broken command (see
/// `unsupported_bash_script_interp`).
///
/// Off Windows this is a passthrough (the generated script is a bash script).
#[cfg(not(windows))]
fn windows_shellify_custom_argv(argv: Vec<String>) -> Result<Vec<String>> {
    Ok(argv)
}

#[cfg(windows)]
fn windows_shellify_custom_argv(argv: Vec<String>) -> Result<Vec<String>> {
    if let Some(interp) = unsupported_bash_script_interp(&argv) {
        bail!(
            "custom terminal command runs `{interp}` with a non-adjacent `{{script}}` and \
             cannot run the generated PowerShell script on Windows; use `{interp} {{script}}` \
             (adjacent, no flags) or a native command"
        );
    }
    Ok(shellify_bash_script_pair(argv))
}

/// Replace an adjacent bash-family + `{script}` pair with the PowerShell `.ps1`
/// launcher. Platform-agnostic so it can be unit-tested on any host; the
/// `windows_shellify_custom_argv` wrapper only applies it on Windows.
#[cfg(any(windows, test))]
fn shellify_bash_script_pair(mut argv: Vec<String>) -> Vec<String> {
    if let Some(i) = argv
        .windows(2)
        .position(|w| is_bash_interp(&w[0]) && w[1] == "{script}")
    {
        argv.splice(
            i..i + 1,
            [
                "powershell".to_string(),
                "-ExecutionPolicy".to_string(),
                "Bypass".to_string(),
                "-NoExit".to_string(),
                "-File".to_string(),
            ],
        );
    }
    argv
}

/// Resolve preset name to an open-command argv template (placeholders intact).
///
/// On macOS, if CLI binary isn't in PATH but .app bundle exists,
/// uses a hardcoded fallback or substitutes the full binary path. The returned
/// argv still contains placeholders like `{script}`; substitute via
/// `substitute_open_argv`.
pub fn resolve_terminal_open_argv(preset_name: &str) -> Option<Vec<String>> {
    let merged = crate::config::get_merged_preset(preset_name)?;
    let mut open_argv = merged.open_argv(cfg!(windows));
    let app_name = merged.app_name.as_deref().unwrap_or(preset_name);

    // App bundles are macOS-only, but `resolve_binary_path` also finds a rex
    // that isn't on PATH elsewhere.
    if let Some(ref binary) = merged.binary
        && which_bin(binary).is_none()
    {
        // New-window presets have hardcoded fallbacks using `open -a`
        for &(name, fallback) in MACOS_APP_FALLBACKS {
            if cfg!(target_os = "macos")
                && name == preset_name
                && find_macos_app(app_name).is_some()
            {
                let mut argv: Vec<String> = fallback.iter().map(|s| s.to_string()).collect();
                rewrite_macos_open_app_argv(&mut argv, app_name);
                return Some(argv);
            }
        }
        // Tab/split presets: substitute leading binary element with full path
        if let Some(full_path) = resolve_binary_path(binary, Some(app_name), preset_name)
            && open_argv.first().map(String::as_str) == Some(binary.as_str())
        {
            open_argv[0] = full_path;
        }
    }

    rewrite_macos_open_app_argv(&mut open_argv, app_name);
    Some(open_argv)
}

/// Inject `--to <socket>` (after the `@`) for kitten commands launched outside
/// kitty. Splices as separate argv elements — no shell quoting.
///
/// Matches `argv[0]`'s file_stem (not an exact string) because
/// `resolve_terminal_open_argv` may have already rewritten `argv[0]` to
/// kitten's absolute macOS app-bundle path when `kitten` isn't on PATH — a
/// literal "kitten" check would miss that and silently skip the splice,
/// leaving kitten without a socket to reach (it then falls back to
/// controlling-tty discovery, which fails outright in tty-less contexts).
fn splice_kitten_to_socket(argv: &mut Vec<String>, kitty_socket: &str) {
    let is_kitten_cmd = argv
        .first()
        .and_then(|a| Path::new(a).file_stem())
        .is_some_and(|stem| stem.eq_ignore_ascii_case("kitten"));
    if !kitty_socket.is_empty()
        && !kitty_socket.starts_with("fd:")
        && is_kitten_cmd
        && argv.get(1).map(String::as_str) == Some("@")
        && !argv.iter().any(|a| a == "--to")
    {
        argv.splice(2..2, ["--to".to_string(), kitty_socket.to_string()]);
    }
}

/// Aim a `kitten @ launch` and keep it from taking focus.
///
/// `window_id` pins the launch to the inherited kitty window while it still
/// exists. Long-lived sessions can retain an ID for a window that has since
/// closed; without a match, kitty launches in its active tab.
///
/// `--keep-focus` is added only while kitty has focus. When another app has
/// it, kitty would answer `--keep-focus` by refocusing its previously active
/// window, which on macOS brings kitty to the front. A plain launch in the
/// background raises nothing.
fn splice_kitty_launch(argv: &mut Vec<String>, window_id: Option<&str>) {
    if !argv
        .first()
        .and_then(|arg| Path::new(arg).file_stem())
        .is_some_and(|stem| stem.eq_ignore_ascii_case("kitten"))
        || argv.get(1).map(String::as_str) != Some("@")
    {
        return;
    }
    let Some(launch) = argv.iter().position(|arg| arg == "launch") else {
        return;
    };
    let listing = kitty_window_listing(&argv[..launch]);
    if let Some(window_id) = window_id
        && !argv
            .iter()
            .any(|arg| arg == "--match" || arg.starts_with("--match="))
        && let Some(sep) = argv.iter().position(|arg| arg == "--")
        // Preserve the target if inspection fails; only a confirmed missing
        // window should change which tab receives the launch.
        && listing
            .as_deref()
            .and_then(|json| kitty_window_exists(json, window_id))
            != Some(false)
    {
        argv.splice(
            sep..sep,
            ["--match".to_string(), format!("window_id:{window_id}")],
        );
    }
    if listing.as_deref().and_then(kitty_has_focus) == Some(true)
        && !argv.iter().any(|arg| arg == "--keep-focus")
    {
        argv.insert(launch + 1, "--keep-focus".to_string());
    }
}

/// Whether one of kitty's OS windows has focus, i.e. kitty is the app in use.
fn kitty_has_focus(json: &[u8]) -> Option<bool> {
    let os_windows = serde_json::from_slice::<Vec<serde_json::Value>>(json).ok()?;
    Some(
        os_windows
            .iter()
            .any(|os_window| os_window["is_focused"].as_bool() == Some(true)),
    )
}

fn kitty_window_listing(prefix: &[String]) -> Option<Vec<u8>> {
    use std::io::{Read, Seek};
    use std::process::Stdio;

    // A file avoids filling a stdout pipe while waiting on a large listing.
    let mut stdout = tempfile::tempfile().ok()?;
    let mut child = Command::new(prefix.first()?)
        .args(&prefix[1..])
        .arg("ls")
        .env_clear()
        .envs(get_launcher_env())
        .stdin(Stdio::null())
        .stdout(stdout.try_clone().ok()?)
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => break,
            Ok(Some(_)) => return None,
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(25));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
    stdout.rewind().ok()?;
    let mut json = Vec::new();
    stdout.read_to_end(&mut json).ok()?;
    Some(json)
}

fn kitty_window_exists(json: &[u8], window_id: &str) -> Option<bool> {
    let id = window_id.parse::<u64>().ok()?;
    let windows = serde_json::from_slice::<Vec<serde_json::Value>>(json).ok()?;
    Some(windows.iter().any(|os_window| {
        os_window["tabs"].as_array().is_some_and(|tabs| {
            tabs.iter().any(|tab| {
                tab["windows"].as_array().is_some_and(|windows| {
                    windows
                        .iter()
                        .any(|window| window["id"].as_u64() == Some(id))
                })
            })
        })
    }))
}

/// Target the launcher's WezTerm tab and, for splits, choose placement.
///
/// The launcher env strips `$WEZTERM_PANE`, and without it `wezterm cli`
/// falls back to whichever pane is focused, so agents would land in an
/// unrelated tab. Pin `--pane-id` explicitly.
///
/// WezTerm has no layout engine (unlike kitty's `--type=window`), so for
/// `split-pane` split the largest pane in the launcher's tab along its longer
/// axis. Repeated launches then tile into an even grid instead of each new
/// pane halving the same space. User-supplied target/direction flags win.
fn splice_wezterm_target(
    argv: &mut Vec<String>,
    launcher_pane: &str,
    list_panes: impl FnOnce() -> Option<String>,
) {
    let is_wezterm = argv
        .first()
        .and_then(|a| Path::new(a).file_stem())
        .is_some_and(|stem| stem.eq_ignore_ascii_case("wezterm"));
    if !is_wezterm || argv.get(1).map(String::as_str) != Some("cli") {
        return;
    }
    let sep = argv.iter().position(|a| a == "--").unwrap_or(argv.len());
    let has_flag = |flags: &[&str]| argv[..sep].iter().any(|a| flags.contains(&a.as_str()));
    match argv.get(2).map(String::as_str) {
        Some("spawn") if !has_flag(&["--pane-id", "--window-id", "--new-window"]) => {
            argv.splice(3..3, ["--pane-id".to_string(), launcher_pane.to_string()]);
        }
        Some("split-pane") if !has_flag(&["--pane-id"]) => {
            let directed = has_flag(&[
                "--top-level",
                "--left",
                "--right",
                "--top",
                "--bottom",
                "--horizontal",
            ]);
            let (pane, dir) = if directed {
                (launcher_pane.to_string(), None)
            } else {
                list_panes()
                    .and_then(|json| pick_wezterm_split(&json, launcher_pane))
                    .map(|(pane, dir)| (pane, Some(dir)))
                    .unwrap_or_else(|| (launcher_pane.to_string(), Some("--right")))
            };
            let mut args = vec!["--pane-id".to_string(), pane];
            args.extend(dir.map(String::from));
            argv.splice(3..3, args);
        }
        _ => {}
    }
}

fn wezterm_list_panes() -> Option<String> {
    let out = Command::new("wezterm")
        .args(["cli", "list", "--format", "json"])
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// From `wezterm cli list --format json`, pick the largest pane in the
/// launcher's tab and the split direction along its longer side.
fn pick_wezterm_split(json: &str, launcher_pane: &str) -> Option<(String, &'static str)> {
    let panes: Vec<serde_json::Value> = serde_json::from_str(json).ok()?;
    let pane_id = |p: &serde_json::Value| p["pane_id"].as_u64().map(|id| id.to_string());
    let tab = panes
        .iter()
        .find(|p| pane_id(p).as_deref() == Some(launcher_pane))?["tab_id"]
        .as_u64()?;
    let dim = |p: &serde_json::Value, k: &str| p["size"][k].as_u64().unwrap_or(0);
    let target = panes
        .iter()
        .filter(|p| p["tab_id"].as_u64() == Some(tab))
        .max_by_key(|p| dim(p, "cols") * dim(p, "rows"))?;
    let (pw, ph) = (dim(target, "pixel_width"), dim(target, "pixel_height"));
    // Cells are roughly twice as tall as wide when pixel size is unknown.
    let wide = if pw > 0 && ph > 0 {
        pw >= ph
    } else {
        dim(target, "cols") >= dim(target, "rows") * 2
    };
    Some((pane_id(target)?, if wide { "--right" } else { "--bottom" }))
}

/// Whether a preset's launcher exists here, honoring `binary` and `app_name`
/// overrides. A preset with neither has nothing to check, so it counts as
/// available unless it's a built-in macOS app.
pub fn is_preset_available(name: &str) -> bool {
    let Some(preset) = crate::config::get_merged_preset(name) else {
        return false;
    };
    let macos = platform::platform_name() == "Darwin";
    let app_name = preset.app_name.as_deref();
    match preset.binary.as_deref() {
        Some(binary) => {
            which_bin(binary).is_some() || resolve_binary_path(binary, app_name, name).is_some()
        }
        None if macos && crate::shared::terminal_presets::get_terminal_preset(name).is_some() => {
            find_macos_app(app_name.unwrap_or(name)).is_some()
        }
        None => true,
    }
}

/// Get terminal presets for current platform with availability status.
pub fn get_available_presets() -> Vec<(String, bool)> {
    let mut result = vec![("default".to_string(), true)];
    let system = platform::platform_name();
    let mut seen = std::collections::HashSet::new();

    for (name, preset) in crate::shared::terminal_presets::TERMINAL_PRESETS.iter() {
        if !preset.platforms.contains(&system) {
            continue;
        }

        result.push((name.to_string(), is_preset_available(name)));
        seen.insert(name.to_string());
    }

    // Add TOML-defined presets not already in built-ins
    let toml_path = crate::paths::config_toml_path();
    if let Some(presets_val) = crate::config::load_toml_presets(&toml_path)
        && let Some(table) = presets_val.as_table()
    {
        for name in table.keys() {
            if !seen.contains(name) {
                result.push((name.clone(), is_preset_available(name)));
            }
        }
    }

    result.push(("custom".to_string(), true));
    result
}

/// Build environment variable string for bash shells.
pub fn build_env_string(env_vars: &HashMap<String, String>, format_type: &str) -> String {
    let mut valid: Vec<(&String, &String)> = env_vars
        .iter()
        .filter(|(k, _)| {
            k.chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
                && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        })
        .collect();
    valid.sort_by_key(|(k, _)| k.to_string());

    if format_type == "bash_export" {
        valid
            .iter()
            .map(|(k, v)| format!("export {}={};", k, shell_quote(v)))
            .collect::<Vec<_>>()
            .join(" ")
    } else if format_type == "powershell" {
        valid
            .iter()
            .map(|(k, v)| format!("$env:{} = {}", k, ps_quote(v)))
            .collect::<Vec<_>>()
            .join("\n")
    } else {
        valid
            .iter()
            .map(|(k, v)| format!("{}={}", k, shell_quote(v)))
            .collect::<Vec<_>>()
            .join(" ")
    }
}

/// Shell-quote a string for bash.
fn shell_quote(s: &str) -> String {
    if s.is_empty() {
        return "''".to_string();
    }
    // If all safe chars, no quoting needed
    if s.chars()
        .all(|c| c.is_ascii_alphanumeric() || "/_-.=:,@".contains(c))
    {
        return s.to_string();
    }
    // Use single quotes, escaping any embedded single quotes
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// Resolve a human-readable tool name for the launch script title/banner
/// from the internal tool id (e.g. "cursor", "kilo"). Falls back to "hcom"
/// when there's no tool id (plain `hcom` TUI launches) or it doesn't
/// resolve to a known tool.
fn launch_display_name(tool_id: Option<&str>) -> &'static str {
    tool_id
        .and_then(|id| id.parse::<crate::tool::Tool>().ok())
        .map(|t| t.spec().label)
        .unwrap_or("hcom")
}

/// Open a launch script for writing. A background script carries the whole
/// environment, API keys included, so only its owner may read it, and it
/// deletes itself before running anything.
fn create_script_file(script_file: &Path, background: bool) -> Result<fs::File> {
    if background {
        crate::sys::fs::create_private_new(script_file)
    } else {
        fs::File::create(script_file)
    }
    .context("Failed to create script file")
}

/// Create a bash script for terminal launch.
///
/// Scripts provide uniform execution across all platforms/terminals.
#[allow(clippy::too_many_arguments)]
pub fn create_bash_script(
    script_file: &Path,
    env: &HashMap<String, String>,
    cwd: Option<&str>,
    command_str: &str,
    background: bool,
    tool_id: Option<&str>,
    opens_new_window: bool,
    close_on_exit: bool,
) -> Result<()> {
    let tool_name = launch_display_name(tool_id);

    let mut f = create_script_file(script_file, background)?;

    writeln!(f, "#!/bin/bash")?;
    if background {
        // Bash goes on reading the open file.
        writeln!(f, "rm -f {}", shell_quote(&script_file.to_string_lossy()))?;
    }
    writeln!(f, "printf \"\\033]0;hcom: starting {}...\\007\"", tool_name)?;
    writeln!(f, "echo \"Starting {}...\"", tool_name)?;

    // Unset tool markers and identity vars to prevent inheritance
    writeln!(f, "unset {}", tool_marker_vars().join(" "))?;
    writeln!(f, "unset {}", HCOM_IDENTITY_VARS.join(" "))?;
    if let Some(tool) = tool_id.and_then(|id| id.parse::<crate::tool::Tool>().ok()) {
        let vars = tool.spec().instance_state_env;
        if !vars.is_empty() {
            writeln!(f, "unset {}", vars.join(" "))?;
        }
    }

    // Discover paths for minimal environments (kitty splits, etc.)
    let mut paths_to_add: Vec<String> = Vec::new();

    fn add_path(paths: &mut Vec<String>, binary_path: Option<String>) {
        if let Some(bp) = binary_path
            && let Some(dir) = Path::new(&bp).parent()
        {
            let dir_str = dir.to_string_lossy().to_string();
            if !paths.contains(&dir_str) {
                paths.push(dir_str);
            }
        }
    }

    // Always add hcom's own directory
    add_path(&mut paths_to_add, which_bin("hcom"));
    // Add python3 to PATH for agents that need it
    add_path(&mut paths_to_add, which_bin("python3"));
    // Detect tool from command and add its path
    let cmd_stripped = command_str.trim_start();
    let tool_cmd = cmd_stripped.split_whitespace().next().unwrap_or("");
    add_path(&mut paths_to_add, which_bin(tool_cmd));
    // Claude needs node
    if tool_cmd == "claude" {
        add_path(&mut paths_to_add, which_bin("node"));
    }

    if !paths_to_add.is_empty() {
        writeln!(f, "export PATH=\"{}:$PATH\"", paths_to_add.join(":"))?;
    }

    // Write env exports
    let env_str = build_env_string(env, "bash_export");
    if !env_str.is_empty() {
        writeln!(f, "{}", env_str)?;
    }

    if let Some(dir) = cwd {
        writeln!(f, "cd {}", shell_quote(dir))?;
    }

    // Resolve tool path for full path execution.
    // On Termux, npm-installed tools have shebangs like #!/usr/bin/env node which
    // fail (no /usr/bin/env). Detect node shebangs and rewrite to: node /path/to/tool args
    let mut final_command = command_str.to_string();
    if !tool_cmd.is_empty()
        && let Some(tool_path) = which_bin(tool_cmd)
    {
        if let Some((launcher, prefix_args)) = resolve_termux_tool_launcher(tool_cmd, &tool_path) {
            let mut replacement_parts = vec![shell_quote(&launcher)];
            replacement_parts.extend(prefix_args.iter().map(|arg| shell_quote(arg)));
            final_command = final_command.replacen(
                &format!("{} ", tool_cmd),
                &format!("{} ", replacement_parts.join(" ")),
                1,
            );
        } else {
            final_command = final_command.replacen(
                &format!("{} ", tool_cmd),
                &format!("{} ", shell_quote(&tool_path)),
                1,
            );
        }
    }

    if background {
        // Startup timeline marker for the background log; hcom.log carries the
        // rest (startup.* events). macOS date has no sub-second format.
        writeln!(
            f,
            "echo \"[hcom runner] starting PTY wrapper $(date -u +%Y-%m-%dT%H:%M:%SZ)\""
        )?;
    }
    writeln!(f, "{}", final_command)?;

    if opens_new_window && !close_on_exit {
        // Clear hcom state from the interactive shell left open after the tool
        // exits. Derive from HCOM_IDENTITY_VARS (so new identity/batch vars are
        // covered automatically) plus the non-identity per-launch vars exported
        // above that aren't in that list.
        let mut leftover_vars: Vec<&str> = HCOM_IDENTITY_VARS.to_vec();
        leftover_vars.push("HCOM_TAG");
        writeln!(f, "unset {}", leftover_vars.join(" "))?;
        writeln!(f, "rm -f {}", shell_quote(&script_file.to_string_lossy()))?;
        writeln!(f, "exec bash -l")?;
    } else if !background {
        // Preserve the tool status across cleanup for both current and auto-closing terminals.
        writeln!(f, "hcom_status=$?")?;
        writeln!(f, "rm -f {}", shell_quote(&script_file.to_string_lossy()))?;
        writeln!(f, "exit $hcom_status")?;
    }

    // A background script is run as `bash <file>`, and stays private.
    if !background {
        crate::sys::fs::set_executable(script_file)?;
    }

    Ok(())
}

/// Flags for every PowerShell process hcom starts to run a generated script.
///
/// `-NoProfile` is the Windows counterpart of running the Unix launcher with
/// plain `bash script.sh` — a non-interactive, non-login shell that reads no
/// `.bashrc`/`.profile`. Without it, a user's PowerShell profile runs inside
/// each agent launch: its banner output lands in the PTY stream the screen
/// scraper reads, its PATH/location edits override what the generated script
/// just set, and anything in it that waits on input blocks forever, because
/// background launches attach stdin to NUL. It also skips profile and module
/// analysis work on every launch.
pub const POWERSHELL_SCRIPT_FLAGS: &[&str] = &["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"];

/// Quote a string as a PowerShell single-quoted literal (embedded `'` doubled).
pub fn ps_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

/// Build sorted `$env:K = 'V'` assignments, applying the same key validation
/// as `build_env_string` so only well-formed names are emitted.
fn ps_env_assignments(env_vars: &HashMap<String, String>) -> Vec<String> {
    let mut valid: Vec<(&String, &String)> = env_vars
        .iter()
        .filter(|(k, _)| {
            k.chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
                && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        })
        .collect();
    valid.sort_by_key(|(k, _)| k.to_string());
    valid
        .iter()
        .map(|(k, v)| format!("$env:{} = {}", k, ps_quote(v)))
        .collect()
}

/// Create a PowerShell launch script — the Windows-native equivalent of
/// `create_bash_script`. Emits a `.ps1` that sets the window title, scrubs
/// inherited tool/identity vars, prepends discovered tool directories to PATH,
/// assigns the per-launch env, changes directory, then runs the tool command
/// via the call operator. The window-open vs. run-once cleanup mirrors the
/// bash version; the window is kept alive by launching with `powershell -NoExit`.
pub fn create_powershell_script(
    script_file: &Path,
    env: &HashMap<String, String>,
    cwd: Option<&str>,
    command_str: &str,
    background: bool,
    tool_id: Option<&str>,
    opens_new_window: bool,
) -> Result<()> {
    let tool_name = launch_display_name(tool_id);

    let mut f = create_script_file(script_file, background)?;
    // Windows PowerShell 5.1 decodes BOM-less scripts using the active ANSI
    // code page. Force UTF-8 so non-ASCII paths, prompts, and environment
    // values survive on stock Windows PowerShell.
    f.write_all(&[0xEF, 0xBB, 0xBF])?;

    if background {
        // PowerShell has read the whole file by the time it runs this.
        writeln!(
            f,
            "Remove-Item -Force -ErrorAction SilentlyContinue -LiteralPath {}",
            ps_quote(&script_file.to_string_lossy())
        )?;
    }
    writeln!(
        f,
        "$Host.UI.RawUI.WindowTitle = \"hcom: starting {}...\"",
        tool_name
    )?;
    writeln!(f, "Write-Host \"Starting {}...\"", tool_name)?;

    // Scrub inherited tool markers and identity vars so the child can't inherit
    // them (PowerShell ignores Env: entries that don't exist).
    let instance_state_env = tool_id
        .and_then(|id| id.parse::<crate::tool::Tool>().ok())
        .map(|tool| tool.spec().instance_state_env)
        .unwrap_or(&[]);
    let scrub: Vec<String> = tool_marker_vars()
        .iter()
        .chain(HCOM_IDENTITY_VARS.iter())
        .chain(instance_state_env.iter())
        .map(|v| format!("Env:{v}"))
        .collect();
    writeln!(
        f,
        "Remove-Item {} -ErrorAction SilentlyContinue",
        scrub.join(",")
    )?;

    // Discover paths for minimal environments.
    let mut paths_to_add: Vec<String> = Vec::new();

    fn add_path(paths: &mut Vec<String>, binary_path: Option<String>) {
        if let Some(bp) = binary_path
            && let Some(dir) = Path::new(&bp).parent()
        {
            let dir_str = dir.to_string_lossy().to_string();
            if !paths.contains(&dir_str) {
                paths.push(dir_str);
            }
        }
    }

    add_path(&mut paths_to_add, which_bin("hcom"));
    add_path(&mut paths_to_add, which_bin("python3"));
    let cmd_stripped = command_str.trim_start();
    let tool_cmd = cmd_stripped.split_whitespace().next().unwrap_or("");
    add_path(&mut paths_to_add, which_bin(tool_cmd));
    if tool_cmd == "claude" {
        add_path(&mut paths_to_add, which_bin("node"));
    }

    if !paths_to_add.is_empty() {
        // Windows PATH is `;`-separated.
        let prefix = format!("{};", paths_to_add.join(";"));
        writeln!(f, "$env:PATH = {} + $env:PATH", ps_quote(&prefix))?;
    }

    for line in ps_env_assignments(env) {
        writeln!(f, "{line}")?;
    }

    if let Some(dir) = cwd {
        writeln!(f, "Set-Location {}", ps_quote(dir))?;
    }

    // Resolve the tool to a full path and invoke it through the call operator so
    // a quoted path runs as a command. If the tool isn't found, fall through to
    // the bare command name (resolved via the PATH we just prepended).
    let mut final_command = command_str.to_string();
    if !tool_cmd.is_empty()
        && let Some(tool_path) = which_bin(tool_cmd)
    {
        let replaced = final_command.replacen(
            &format!("{tool_cmd} "),
            &format!("& {} ", ps_quote(&tool_path)),
            1,
        );
        final_command = if replaced != final_command {
            replaced
        } else {
            // No arguments: the command is exactly the tool name (no trailing
            // space to match), so replace the bare name directly.
            final_command.replacen(tool_cmd, &format!("& {}", ps_quote(&tool_path)), 1)
        };
    }

    writeln!(f, "{final_command}")?;

    if opens_new_window {
        // Clear hcom state from the interactive shell left open after the tool
        // exits (window persists via `powershell -NoExit`).
        let mut leftover_vars: Vec<&str> = HCOM_IDENTITY_VARS.to_vec();
        leftover_vars.push("HCOM_TAG");
        let leftover: Vec<String> = leftover_vars.iter().map(|v| format!("Env:{v}")).collect();
        writeln!(
            f,
            "Remove-Item {} -ErrorAction SilentlyContinue",
            leftover.join(",")
        )?;
        writeln!(
            f,
            "Remove-Item -Force -ErrorAction SilentlyContinue -LiteralPath {}",
            ps_quote(&script_file.to_string_lossy())
        )?;
    } else if !background {
        writeln!(f, "$hcom_status = $LASTEXITCODE")?;
        writeln!(
            f,
            "Remove-Item -Force -ErrorAction SilentlyContinue -LiteralPath {}",
            ps_quote(&script_file.to_string_lossy())
        )?;
        writeln!(f, "exit $hcom_status")?;
    }

    Ok(())
}

/// Build clean env for terminal launcher subprocesses.
///
/// Strips AI tool markers, hcom identity vars, and terminal context vars.
fn get_launcher_env() -> HashMap<String, String> {
    get_launcher_env_from(std::env::vars())
}

fn get_launcher_env_from<I>(vars: I) -> HashMap<String, String>
where
    I: IntoIterator<Item = (String, String)>,
{
    // Windows env names are case-insensitive: `no_color` is `NO_COLOR`.
    let norm = |k: &str| {
        if cfg!(windows) {
            k.to_ascii_uppercase()
        } else {
            k.to_string()
        }
    };
    let strip: std::collections::HashSet<String> = tool_marker_vars()
        .iter()
        .chain(HCOM_IDENTITY_VARS)
        .chain(TERMINAL_CONTEXT_VARS)
        .chain(TERMINAL_COLOR_OVERRIDE_VARS)
        .chain(&["HCOM_LAUNCHED_PRESET"])
        .map(|v| norm(v))
        .collect();

    vars.into_iter()
        .filter(|(k, _)| !strip.contains(&norm(k)))
        .collect()
}

/// Inputs to terminal command template substitution.
///
/// All fields are borrowed and may be empty; unknown placeholders are left
/// in place by `substitute_open_argv` (no substitution panics).
#[derive(Default, Clone, Copy)]
pub(crate) struct TerminalCommandContext<'a> {
    pub script: &'a str,
    pub process_id: &'a str,
    pub cwd: &'a str,
    pub instance_name: &'a str,
    pub tool: &'a str,
    /// Pre-formatted pane title (e.g. `◉ team-luna [claude]`). Falls back to
    /// `instance_name` when None or empty.
    pub pane_title: Option<&'a str>,
}

/// Substitute placeholders into an open-command argv template, per element.
///
/// Each element of `template` is one argument (no shell splitting). Placeholders
/// are replaced inside each element with `String::replace`, so a Windows path
/// like `C:\Users\x\s.ps1` substituted into the `{script}` element survives
/// intact (no backslash mangling, no re-quoting). Requires at least one element
/// to contain `{script}`.
fn substitute_open_argv(
    template: &[String],
    ctx: TerminalCommandContext<'_>,
) -> Result<Vec<String>> {
    if !template.iter().any(|p| p.contains("{script}")) {
        bail!(
            "Custom terminal command must include {{script}} placeholder\n\
             Example: open -n -a kitty.app --args bash \"{{script}}\""
        );
    }

    let pane_title = ctx
        .pane_title
        .filter(|s| !s.is_empty())
        .unwrap_or(ctx.instance_name);

    let replaced: Vec<String> = template
        .iter()
        .map(|part| {
            let mut part = part.clone();
            for (placeholder, value) in [
                ("{process_id}", ctx.process_id),
                ("{cwd}", ctx.cwd),
                ("{instance_name}", ctx.instance_name),
                ("{tool}", ctx.tool),
                ("{pane_title}", pane_title),
                ("{script}", ctx.script),
            ] {
                if part.contains(placeholder) {
                    part = part.replace(placeholder, value);
                }
            }
            part
        })
        .collect();

    Ok(replaced)
}

/// Substitute placeholders into a close-command argv template, per element.
///
/// Mirrors the open path but for close placeholders. Returns `None` (caller
/// treats as "skip the close") when a required placeholder appears in the
/// template but the corresponding value is empty — preserving the previous
/// `close_terminal_pane` skip semantics. `effective_pane_id` is the resolved
/// pane id (caller falls back from `pane_id` to `terminal_id`).
fn substitute_close_argv(
    template: &[String],
    pid: u32,
    effective_pane_id: &str,
    process_id: &str,
    terminal_id: &str,
) -> Option<Vec<String>> {
    let needs = |ph: &str| template.iter().any(|p| p.contains(ph));

    if needs("{pane_id}") && effective_pane_id.is_empty() {
        return None;
    }
    if needs("{process_id}") && process_id.is_empty() {
        return None;
    }
    if needs("{id}") && terminal_id.is_empty() {
        return None;
    }

    let pid_str = pid.to_string();
    let argv: Vec<String> = template
        .iter()
        .map(|part| {
            let mut part = part.clone();
            for (placeholder, value) in [
                ("{pid}", pid_str.as_str()),
                ("{pane_id}", effective_pane_id),
                ("{process_id}", process_id),
                ("{id}", terminal_id),
            ] {
                if part.contains(placeholder) {
                    part = part.replace(placeholder, value);
                }
            }
            part
        })
        .collect();

    Some(argv)
}

/// Get macOS Terminal.app launch argv ({script} substituted by the caller).
fn get_macos_terminal_argv() -> Vec<String> {
    let mut argv: Vec<String> = ["open", "-a", "Terminal", "{script}"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    rewrite_macos_open_app_argv(&mut argv, "Terminal");
    argv
}

/// Escape a string for use inside a YAML double-quoted scalar.
fn yaml_double_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\x{:02x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Warp Stable's `~/.warp/launch_configurations/` dir.
///
/// Stable only for v1. Other channels (Preview/Dev/Local/Oss) own separate
/// config dirs and URL schemes (`warppreview://` etc.), so a single `warp://`
/// only ever reaches one channel. Add per-channel presets later if needed.
fn warp_launch_config_dir(home: &Path) -> PathBuf {
    home.join(".warp").join("launch_configurations")
}

/// Build YAML body for a one-pane Warp launch config that runs `bash <script>`.
fn build_warp_launch_yaml(
    config_name: &str,
    cwd: &str,
    script: &str,
    close_on_exit: bool,
) -> String {
    let exec_str = pane_shell_command(script, close_on_exit);
    format!(
        "name: {name}\nwindows:\n  - tabs:\n      - layout:\n          cwd: {cwd}\n          commands:\n            - exec: {exec}\n",
        name = yaml_double_quote(config_name),
        cwd = yaml_double_quote(cwd),
        exec = yaml_double_quote(&exec_str),
    )
}

/// Resolve `cwd` to an absolute path Warp will accept for the pane's initial dir.
///
/// Warp's URL-based launch decouples the pane from the spawning process's
/// working dir, so the pane cwd must be set explicitly. For relative or
/// missing input, use the launcher's current_dir (the prefix the script's
/// later `cd <cwd>` would resolve against) so a relative `cd .` or
/// `cd subdir` lands where a non-Warp launch would. HOME is a last resort
/// if current_dir() fails.
fn resolve_warp_cwd(cwd: Option<&str>, home: &Path) -> String {
    if let Some(c) = cwd
        && Path::new(c).is_absolute()
    {
        return c.to_string();
    }
    std::env::current_dir()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_else(|_| home.to_string_lossy().to_string())
}

/// Delete hcom-*.yaml files older than `older_than` from a channel dir.
///
/// Sweep-on-write avoids races with Warp cold start (where `open warp://...`
/// returns before Warp boots and reads the URL). Older configs should no
/// longer be needed by Warp.
const WARP_STALE_AFTER: std::time::Duration = std::time::Duration::from_secs(120);

fn sweep_stale_warp_configs(dir: &Path, older_than: std::time::Duration) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let now = std::time::SystemTime::now();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !name_str.starts_with("hcom-") || !name_str.ends_with(".yaml") {
            continue;
        }
        let Ok(meta) = entry.metadata() else { continue };
        let Ok(mtime) = meta.modified() else { continue };
        if now.duration_since(mtime).unwrap_or_default() > older_than {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// Write a Warp launch_config YAML for `bash <script>` to Warp Stable's dir.
///
/// Warp has no CLI inject; the only way to launch a command is via
/// `warp://launch/<config_name>` which reads a YAML from the channel-specific
/// `launch_configurations/` dir. Returns the path written.
fn write_warp_launch_config(
    process_id: &str,
    cwd: Option<&str>,
    script: &str,
    close_on_exit: bool,
) -> Result<PathBuf> {
    let home = std::env::var("HOME").context("HOME not set")?;
    write_warp_launch_config_at(Path::new(&home), process_id, cwd, script, close_on_exit)
}

fn write_warp_launch_config_at(
    home: &Path,
    process_id: &str,
    cwd: Option<&str>,
    script: &str,
    close_on_exit: bool,
) -> Result<PathBuf> {
    let dir = warp_launch_config_dir(home);
    fs::create_dir_all(&dir).context("Failed to create Warp launch_configurations dir")?;
    sweep_stale_warp_configs(&dir, WARP_STALE_AFTER);

    let config_name = format!("hcom-{}", process_id);
    let resolved_cwd = resolve_warp_cwd(cwd, home);
    let yaml = build_warp_launch_yaml(&config_name, &resolved_cwd, script, close_on_exit);
    let yaml_path = dir.join(format!("{}.yaml", config_name));
    fs::write(&yaml_path, &yaml).context("Failed to write Warp launch config")?;
    Ok(yaml_path)
}

/// Human-readable name for the Windows default-terminal fallback, mirroring
/// `windows_default_terminal_template`'s `has_wt` branch.
fn windows_default_terminal_display_name(has_wt: bool) -> &'static str {
    if has_wt {
        "Windows Terminal"
    } else {
        "cmd.exe"
    }
}

/// Return a human-readable name for the platform's built-in fallback terminal
/// (used when `terminal = "default"` and no terminal is detected from env).
pub fn get_default_fallback_terminal_name() -> &'static str {
    if platform::is_termux() {
        return "Termux";
    }
    match platform::platform_name() {
        "Darwin" => "Terminal.app",
        // Derived from the argv launch actually uses, so the two can't drift.
        "Linux" => match get_linux_terminal_argv() {
            None => "none",
            Some(argv) if argv[0] == "cmd.exe" => {
                if argv.iter().any(|a| a == "wt.exe") {
                    "Windows Terminal"
                } else {
                    "cmd.exe"
                }
            }
            Some(argv) => match argv[0].as_str() {
                "gnome-terminal" => "gnome-terminal",
                "ptyxis" => "ptyxis",
                "konsole" => "konsole",
                "xterm" => "xterm",
                _ => "unknown",
            },
        },
        "Windows" => windows_default_terminal_display_name(which_bin("wt").is_some()),
        _ => "unknown",
    }
}

/// Whether a GUI session is reachable. Over SSH or on a server, an installed
/// gnome-terminal/xterm would only fail with "cannot open display".
fn linux_has_display() -> bool {
    ["DISPLAY", "WAYLAND_DISPLAY"]
        .iter()
        .any(|var| std::env::var_os(var).is_some_and(|v| !v.is_empty()))
}

/// Get first available standard Linux terminal.
fn get_linux_terminal_argv() -> Option<Vec<String>> {
    let terminals = [
        (
            "gnome-terminal",
            &["gnome-terminal", "--", "bash", "{script}"] as &[&str],
        ),
        (
            "ptyxis",
            &["ptyxis", "--new-window", "--", "bash", "{script}"],
        ),
        ("konsole", &["konsole", "-e", "bash", "{script}"]),
        ("xterm", &["xterm", "-e", "bash", "{script}"]),
    ];

    if linux_has_display() {
        for (term_name, argv) in &terminals {
            if which_bin(term_name).is_some() {
                return Some(argv.iter().map(|s| s.to_string()).collect());
            }
        }
    }

    // WSL fallback (Windows-side terminal, needs no X/Wayland display)
    if platform::is_wsl() && which_bin("cmd.exe").is_some() {
        if which_bin("wt.exe").is_some() {
            return Some(
                ["cmd.exe", "/c", "start", "wt.exe", "--", "bash", "{script}"]
                    .iter()
                    .map(|s| s.to_string())
                    .collect(),
            );
        }
        return Some(
            ["cmd.exe", "/c", "start", "bash", "{script}"]
                .iter()
                .map(|s| s.to_string())
                .collect(),
        );
    }

    None
}

/// Default Windows terminal launch argv template ({script} substituted by
/// the caller). Host-testable: takes `has_wt` explicitly instead of probing.
///
/// Prefers Windows Terminal, which parses everything after `--` as a literal
/// argv so a script path with spaces stays a single argument. Without it, opens
/// a fresh console via cmd's `start` (the empty arg is start's window-title
/// slot; `{script}` is bare — `Command`'s Windows argv quoting adds quotes
/// only when needed). Either way the shell runs the generated `.ps1` with the
/// execution policy bypassed and stays open (`-NoExit`) for the new window.
fn windows_default_terminal_template(has_wt: bool) -> Vec<String> {
    let to_vec = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<String>>();
    if has_wt {
        return to_vec(&[
            "wt",
            "--",
            "powershell",
            "-ExecutionPolicy",
            "Bypass",
            "-NoExit",
            "-File",
            "{script}",
        ]);
    }
    to_vec(&[
        "cmd",
        "/c",
        "start",
        "",
        "powershell",
        "-ExecutionPolicy",
        "Bypass",
        "-NoExit",
        "-File",
        "{script}",
    ])
}

/// Default Windows terminal launch argv ({script} substituted by the caller).
fn get_windows_terminal_argv() -> Vec<String> {
    windows_default_terminal_template(which_bin("wt").is_some())
}

/// Spawn terminal process, detached when inside AI tools.
///
/// Returns (success, stdout_first_line) — stdout captured for {id} in close commands.
fn is_external_terminal_launcher(argv: &[String]) -> bool {
    let Some(cmd) = argv
        .first()
        .and_then(|bin| Path::new(bin).file_stem())
        .and_then(|stem| stem.to_str())
    else {
        return false;
    };

    matches!(
        cmd,
        "open"
            | "osascript"
            | "tmux"
            | "kitty"
            | "kitten"
            | "ghostty"
            | "wezterm"
            | "alacritty"
            | "cmux"
            | "ttab"
            | "wttab"
            | "gnome-terminal"
            | "ptyxis"
            | "konsole"
            | "xterm"
            | "tilix"
            | "terminator"
            | "zellij"
            | "wsh"
            | "wt"
            | "mintty"
            | "herdr"
            | "rex"
    )
}

fn maybe_append_ai_tool_launch_hint(
    message: String,
    argv: &[String],
    inside_ai_tool: bool,
) -> String {
    if !inside_ai_tool
        || !is_external_terminal_launcher(argv)
        || !looks_like_permission_failure(&message)
    {
        return message;
    }

    let hint = if argv.first().map(|s| s.as_str()) == Some("tmux") {
        "Hint: Fully reset tmux first (`tmux kill-server`), then start a fresh tmux server with approval/escalation (for example: `tmux new-session -d -s hcom-external`), then retry."
    } else {
        "Hint: This launch was attempted from inside a managed AI tool session, where terminal or session creation may be restricted. Rerun it with approval/escalation."
    };
    format!("{message}\n{hint}")
}

/// Sandbox denials surface as EPERM/EACCES. Other failures (bad flags, stale
/// targets) would be sent down a useless escalation path by the hint.
fn looks_like_permission_failure(message: &str) -> bool {
    let lower = message.to_lowercase();
    [
        "not permitted",
        "permission denied",
        "access is denied",
        "sandbox",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

fn zellij_action_stderr_failure(argv: &[String], stderr: &str) -> Option<String> {
    if argv.first().map(|s| s.as_str()) != Some("zellij") {
        return None;
    }

    let stderr = stderr.trim();
    if stderr.contains("Please specify the session name to send actions to") {
        return Some(stderr.to_string());
    }

    None
}

pub fn is_zellij_preset(preset_name: &str) -> bool {
    if preset_name == "zellij" {
        return true;
    }
    crate::config::get_merged_preset(preset_name).is_some_and(|p| is_zellij_merged(&p))
}

pub fn is_zellij_merged(preset: &crate::config::MergedPreset) -> bool {
    let is_zellij_argv0 = |argv: &[String]| argv.first().map(String::as_str) == Some("zellij");
    preset.binary.as_deref() == Some("zellij")
        || is_zellij_argv0(&preset.open)
        || preset.open_windows.as_deref().is_some_and(is_zellij_argv0)
        || preset.close.as_deref().is_some_and(is_zellij_argv0)
        || preset.close_windows.as_deref().is_some_and(is_zellij_argv0)
}

/// Set when a launcher fell back to a window hcom can't track, so the launch
/// summary doesn't call a managed preset's window closable.
static OPENED_UNMANAGED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Reports and clears whether a launch fell back since the last call.
pub fn take_opened_unmanaged() -> bool {
    OPENED_UNMANAGED.swap(false, std::sync::atomic::Ordering::Relaxed)
}

/// Launcher stderr is normally noise. Our own scripts use this prefix to report
/// a fallback from a launch that otherwise succeeded.
fn launcher_warnings(stderr: &str) -> impl Iterator<Item = &str> {
    stderr
        .lines()
        .filter_map(|line| line.strip_prefix("hcom: "))
}

fn validate_terminal_launch_output(
    argv: &[String],
    output: &std::process::Output,
    inside_ai_tool: bool,
) -> Result<()> {
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();

    if !output.status.success() {
        let msg = format!(
            "Terminal launch failed (exit code {})",
            output.status.code().unwrap_or(-1)
        );
        let full_msg = if stderr.is_empty() {
            msg
        } else {
            format!("{}: {}", msg, stderr)
        };
        bail!(maybe_append_ai_tool_launch_hint(
            full_msg,
            argv,
            inside_ai_tool
        ));
    }

    if let Some(msg) = zellij_action_stderr_failure(argv, &stderr) {
        bail!(maybe_append_ai_tool_launch_hint(
            format!("Terminal launch failed: {msg}"),
            argv,
            inside_ai_tool
        ));
    }

    Ok(())
}

fn spawn_terminal_process(argv: &[String], inside_ai_tool: bool) -> Result<(bool, String)> {
    let mut launcher_env = get_launcher_env();
    // The rex CLI opens tabs in the session that holds the caller's pane.
    if argv_runs(argv, "rex")
        && let Ok(block) = std::env::var("REX_BLOCK")
    {
        launcher_env.insert("REX_BLOCK".to_string(), block);
    }
    let env_vec: Vec<(String, String)> = launcher_env.into_iter().collect();

    #[cfg(windows)]
    if argv.first().is_some_and(|arg| {
        Path::new(arg)
            .file_stem()
            .is_some_and(|stem| stem.eq_ignore_ascii_case("wezterm"))
    }) && argv.get(1).is_some_and(|arg| arg == "start")
    {
        use std::os::windows::process::CommandExt;

        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        Command::new(&argv[0])
            .args(&argv[1..])
            .env_clear()
            .envs(env_vec.iter().map(|(k, v)| (k.as_str(), v.as_str())))
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP)
            .spawn()
            .map_err(|err| {
                anyhow!(maybe_append_ai_tool_launch_hint(
                    format!("Failed to spawn terminal process: {err}"),
                    argv,
                    inside_ai_tool,
                ))
            })?;
        return Ok((true, String::new()));
    }

    #[cfg(windows)]
    let output = Command::new(&argv[0])
        .args(&argv[1..])
        .env_clear()
        .envs(env_vec.iter().map(|(k, v)| (k.as_str(), v.as_str())))
        .stdin(std::process::Stdio::null())
        .output()
        .map(Some);
    #[cfg(not(windows))]
    let output = if opens_own_window(argv) {
        run_launcher_bounded(argv, &env_vec)
    } else {
        Command::new(&argv[0])
            .args(&argv[1..])
            .env_clear()
            .envs(env_vec.iter().map(|(k, v)| (k.as_str(), v.as_str())))
            .stdin(std::process::Stdio::null())
            .output()
            .map(Some)
    };

    let output = match output {
        Ok(Some(output)) => output,
        Ok(None) => return Ok((true, String::new())),
        Err(err) => {
            return Err(anyhow!(maybe_append_ai_tool_launch_hint(
                format!("Failed to spawn terminal process: {err}"),
                argv,
                inside_ai_tool,
            )));
        }
    };

    validate_terminal_launch_output(argv, &output, inside_ai_tool)?;

    for warning in launcher_warnings(&String::from_utf8_lossy(&output.stderr)) {
        eprintln!("Warning: {warning}");
        OPENED_UNMANAGED.store(true, std::sync::atomic::Ordering::Relaxed);
    }

    let captured = String::from_utf8_lossy(&output.stdout)
        .lines()
        .next()
        .unwrap_or("")
        .to_string();
    Ok((true, captured))
}

/// Whether `argv` runs a terminal emulator itself, which may stay in the
/// foreground until its window closes, rather than a CLI that asks a running
/// terminal or multiplexer for a pane and exits (`kitten @`, `wezterm cli`,
/// `tmux`, `open`, ...). Those keep a full wait: their stdout carries the pane
/// id, and a slow one must not be mistaken for an open window.
#[cfg(not(windows))]
fn opens_own_window(argv: &[String]) -> bool {
    let stem = argv
        .first()
        .and_then(|bin| Path::new(bin).file_stem())
        .and_then(|stem| stem.to_str())
        .unwrap_or("");
    match stem {
        "wezterm" => argv.get(1).map(String::as_str) != Some("cli"),
        "kitten" | "tmux" | "zellij" | "cmux" | "herdr" | "rex" | "wsh" | "open" | "ttab"
        | "osascript" => false,
        // Terminal emulators and unknown custom commands may block.
        _ => true,
    }
}

/// How long a terminal launcher gets to exit before it is taken to be the
/// window itself. Tab/split CLIs (`kitten @ launch`, `wezterm cli spawn`,
/// `tmux split-window`) return in well under a second.
#[cfg(not(windows))]
const LAUNCHER_EXIT_WAIT: std::time::Duration = std::time::Duration::from_secs(3);

/// Run a terminal launcher without waiting on the window it opens.
///
/// Some launchers stay in the foreground until their window closes (`wezterm
/// start`, `alacritty`, `xterm`, `konsole`, plain `kitty`). Waiting on them
/// would hang the CLI, or the relay worker serving a remote launch, for the
/// agent's whole lifetime. Output goes to files rather than pipes, which a
/// GUI child could hold open, and the launcher gets its own session so it
/// outlives us.
///
/// Returns the output if the launcher exits within [`LAUNCHER_EXIT_WAIT`],
/// or `None` if it is still running (the window is open).
#[cfg(not(windows))]
fn run_launcher_bounded(
    argv: &[String],
    env_vec: &[(String, String)],
) -> std::io::Result<Option<std::process::Output>> {
    use std::io::{Read, Seek};

    let mut stdout = tempfile::tempfile()?;
    let mut stderr = tempfile::tempfile()?;
    let mut cmd = Command::new(&argv[0]);
    cmd.args(&argv[1..])
        .env_clear()
        .envs(env_vec.iter().map(|(k, v)| (k.as_str(), v.as_str())))
        .stdin(std::process::Stdio::null())
        .stdout(stdout.try_clone()?)
        .stderr(stderr.try_clone()?);
    let mut child = crate::sys::process::spawn_detached(&mut cmd)?;

    let deadline = std::time::Instant::now() + LAUNCHER_EXIT_WAIT;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if std::time::Instant::now() >= deadline {
            crate::log::log_info(
                "terminal",
                "launcher.still_running",
                &format!("{} still running; treating it as the window", argv[0]),
            );
            // Reap it when the window closes, or it lingers as a zombie under
            // a long-lived caller such as the relay worker.
            std::thread::spawn(move || {
                let _ = child.wait();
            });
            return Ok(None);
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    };

    let read_all = |file: &mut fs::File| -> std::io::Result<Vec<u8>> {
        let mut buf = Vec::new();
        file.rewind()?;
        file.read_to_end(&mut buf)?;
        Ok(buf)
    };
    Ok(Some(std::process::Output {
        status,
        stdout: read_all(&mut stdout)?,
        stderr: read_all(&mut stderr)?,
    }))
}

/// Write captured terminal ID to temp file for child to read.
fn write_terminal_id(env: &HashMap<String, String>, captured_id: &str) {
    let captured_id = normalize_captured_terminal_id(captured_id);
    if captured_id.is_empty() {
        return;
    }
    let process_id = match env.get("HCOM_PROCESS_ID") {
        Some(pid) if !pid.is_empty() => pid,
        _ => return,
    };
    let ids_dir = paths::hcom_path(&[".tmp", "terminal_ids"]);
    fs::create_dir_all(&ids_dir).ok();
    fs::write(ids_dir.join(process_id), captured_id).ok();
}

fn normalize_captured_terminal_id(captured_id: &str) -> String {
    let captured_id = captured_id.trim();

    // Herdr: parse JSON response and extract result.agent.pane_id
    if let Some(pane_id) = parse_herdr_pane_id(captured_id) {
        return pane_id;
    }

    // Waveterm: "run block created: block:abc123" -> "block:abc123"
    let Some((_, block_ref)) = captured_id.rsplit_once("block:") else {
        return captured_id.to_string();
    };
    let block_id = block_ref.split_whitespace().next().unwrap_or("");
    if block_id.is_empty() {
        captured_id.to_string()
    } else {
        format!("block:{block_id}")
    }
}

/// Parse a herdr CLI JSON response and extract the launched pane's id.
///
/// Handles the envelopes hcom launches through:
/// - `cli:tab:create` (the default herdr preset) → `result.root_pane.pane_id`
/// - `cli:pane:split` → `result.root_pane.pane_id`
/// - `cli:agent:start` (legacy) → `result.agent.pane_id`
///
/// Gated on the response `id` field so non-herdr terminal outputs that happen
/// to be JSON don't accidentally match this shape.
fn parse_herdr_pane_id(captured: &str) -> Option<String> {
    let trimmed = captured.trim_start();
    if !trimmed.starts_with('{') {
        return None;
    }
    let val: serde_json::Value = serde_json::from_str(trimmed).ok()?;
    let result = val.get("result")?;
    let pane_id = match val.get("id").and_then(|v| v.as_str())? {
        "cli:tab:create" | "cli:pane:split" => result.get("root_pane")?.get("pane_id")?,
        "cli:agent:start" => result.get("agent")?.get("pane_id")?,
        _ => return None,
    };
    pane_id
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// Command to run the launch script from a shell the terminal started itself.
fn pane_shell_command(script: &str, close_on_exit: bool) -> String {
    // Replace the pane shell too, so no prompt remains after the runner exits.
    let launcher = if close_on_exit { "exec bash" } else { "bash" };
    format!("{launcher} {}", shell_quote(script))
}

/// Launch a herdr pane in two steps: `tab create` (whose stdout JSON carries
/// the new pane id) then `pane run <pane_id> "[exec] bash <script>"` to start hcom's
/// normal runner inside it. Returns `(success, captured_stdout)` where the
/// captured stdout is the `tab create` envelope — `write_terminal_id` re-parses
/// the pane id out of it exactly like every other terminal's captured id.
fn launch_herdr_two_step(
    create_template: &[String],
    close_on_exit: bool,
    ctx: TerminalCommandContext<'_>,
    inside_ai_tool: bool,
) -> Result<(bool, String)> {
    // Step 1: open the pane. `tab create` takes no script, so substitute
    // placeholders directly — the generic `substitute_open_argv` requires a
    // `{script}` slot this command intentionally lacks.
    let create_argv = substitute_herdr_create_argv(create_template, &ctx);
    let (created, captured) = spawn_terminal_process(&create_argv, inside_ai_tool)?;
    let Some(pane_id) = parse_herdr_pane_id(captured.trim()) else {
        // Couldn't open/parse a pane. Either `tab create` failed outright (no
        // pane exists) or returned something unparseable; without a pane id
        // there's nothing to close. Surface failure but keep the raw stdout so
        // callers/logs can see what herdr returned.
        return Ok((false, captured));
    };

    // Step 2: run hcom's generated runner script in the new pane. `pane run`
    // sends the text and presses Enter, so pass a single shell command.
    // The script path is shell-quoted: herdr types it into the pane's shell,
    // and hcom's launch dir lives under $HOME, which can contain spaces.
    let run_argv = vec![
        "herdr".to_string(),
        "pane".to_string(),
        "run".to_string(),
        pane_id.clone(),
        pane_shell_command(ctx.script, close_on_exit),
    ];
    // Don't `?`-propagate a step-2 failure directly: step 1 already opened the
    // pane, so bailing here would orphan an empty pane that looks like a live
    // agent in herdr's sidebar (issue #102, F3). Unlike the old single-command
    // `agent start` preset — where a spawn failure left nothing behind — the
    // two-step split has to clean up the half it created. Close it best-effort,
    // then surface the original error.
    let ran = match spawn_terminal_process(&run_argv, inside_ai_tool) {
        Ok((ran, _)) => ran,
        Err(run_err) => {
            let close_argv = vec![
                "herdr".to_string(),
                "pane".to_string(),
                "close".to_string(),
                pane_id,
            ];
            let _ = spawn_terminal_process(&close_argv, inside_ai_tool);
            return Err(run_err);
        }
    };

    // Return the `tab create` stdout so `write_terminal_id` records the pane id.
    Ok((created && ran, captured))
}

/// Substitute placeholders into herdr's `tab create` argv. Mirrors
/// `substitute_open_argv` but without the mandatory `{script}` slot (herdr's
/// `tab create` takes no script; the runner is sent separately via `pane run`).
fn substitute_herdr_create_argv(
    template: &[String],
    ctx: &TerminalCommandContext<'_>,
) -> Vec<String> {
    let pane_title = ctx
        .pane_title
        .filter(|s| !s.is_empty())
        .unwrap_or(ctx.instance_name);
    template
        .iter()
        .map(|part| {
            let mut part = part.clone();
            for (placeholder, value) in [
                ("{process_id}", ctx.process_id),
                ("{cwd}", ctx.cwd),
                ("{instance_name}", ctx.instance_name),
                ("{tool}", ctx.tool),
                ("{pane_title}", pane_title),
            ] {
                if part.contains(placeholder) {
                    part = part.replace(placeholder, value);
                }
            }
            part
        })
        .collect()
}

/// Launch terminal with command.
///
/// # Modes
/// - `background=true`: Launch as background process, returns Background(log_file, pid)
/// - `run_here=true`: Run in current terminal (blocking via execve)
/// - Otherwise: New terminal window/tab/split
#[allow(clippy::too_many_arguments)]
pub fn launch_terminal(
    command: &str,
    env: &HashMap<String, String>,
    cwd: Option<&str>,
    background: bool,
    run_here: bool,
    terminal: Option<&str>,
    inside_ai_tool: bool,
    tool_id: Option<&str>,
) -> Result<(LaunchResult, String)> {
    let config_and_instance_env = env.clone();

    // Determine terminal mode
    let mut terminal_mode = terminal.unwrap_or("default").to_string();

    let opens_new_window = !background && !run_here;

    // Resolve smart terminal shortcuts
    let (terminal_mode_resolved, kitty) =
        normalize_terminal_mode_for_launch(terminal_mode, opens_new_window, run_here);
    terminal_mode = terminal_mode_resolved;

    let mut final_env = config_and_instance_env;
    if opens_new_window && let Some(remote) = &kitty {
        final_env.insert("KITTY_LISTEN_ON".to_string(), remote.socket.clone());
    }

    if terminal_mode != "default" && terminal_mode != "print" {
        final_env.insert("HCOM_LAUNCHED_PRESET".to_string(), terminal_mode.clone());
    }

    // Determine script extension after terminal mode resolution so explicit
    // Terminal.app uses the macOS `.command` launcher just like auto-detect.
    let extension = if cfg!(windows) {
        ".ps1"
    } else if should_use_command_extension(background, &terminal_mode) {
        ".command"
    } else {
        ".sh"
    };
    let script_file = paths::hcom_path(&[
        paths::LAUNCH_DIR,
        &format!(
            "hcom_{}_{}{}",
            std::process::id(),
            rand::random::<u16>() % 9000 + 1000,
            extension
        ),
    ]);

    // Ensure launch dir exists
    if let Some(parent) = script_file.parent() {
        fs::create_dir_all(parent).ok();
    }

    let close_on_exit = cfg!(unix)
        && opens_new_window
        && crate::config::get_merged_preset(&terminal_mode).is_some_and(|p| p.close_on_exit);

    // Create script. Windows uses a native PowerShell script; Unix uses bash.
    if cfg!(windows) {
        create_powershell_script(
            &script_file,
            &final_env,
            cwd,
            command,
            background,
            tool_id,
            opens_new_window,
        )?;
    } else {
        create_bash_script(
            &script_file,
            &final_env,
            cwd,
            command,
            background,
            tool_id,
            opens_new_window,
            close_on_exit,
        )?;
    }

    // Background mode
    if background {
        let logs_dir = paths::hcom_path(&[paths::LOGS_DIR]);
        fs::create_dir_all(&logs_dir).ok();
        let log_name = env.get("HCOM_BACKGROUND").cloned().unwrap_or_default();
        let log_file = logs_dir.join(&log_name);

        let started = (|| -> Result<std::process::Child> {
            let log_handle = fs::File::create(&log_file).context("Failed to create log file")?;

            let mut cmd = if cfg!(windows) {
                let mut c = Command::new("powershell");
                c.args(POWERSHELL_SCRIPT_FLAGS);
                c
            } else {
                Command::new(resolve_bash_command())
            };
            cmd.arg(&script_file)
                .stdin(std::process::Stdio::null())
                .stdout(log_handle.try_clone()?)
                .stderr(log_handle);

            // Detach child into its own session so it survives parent exit (no
            // SIGHUP), without leaking a captured caller's stdout/stderr handles
            // into the long-lived runner on Windows.
            crate::sys::process::spawn_detached(&mut cmd)
                .context("Failed to launch background process")
        })();
        // The script deletes itself, but only if it gets to run.
        if started.is_err() {
            let _ = fs::remove_file(&script_file);
        }
        let child = started?;

        // Brief health check
        std::thread::sleep(std::time::Duration::from_millis(200));
        let pid = child.id();

        return Ok((
            LaunchResult::Background(log_file.to_string_lossy().to_string(), pid),
            terminal_mode,
        ));
    }

    // Print mode (debug)
    if terminal_mode == "print" {
        let content = fs::read_to_string(&script_file)?;
        println!("# Script: {}", script_file.display());
        print!("{}", content);
        fs::remove_file(&script_file).ok();
        return Ok((LaunchResult::Success, terminal_mode));
    }

    // Run in current terminal (blocking)
    if run_here {
        // Build full env (config + shell)
        let full_env = build_full_env(&final_env);
        if let Some(dir) = cwd {
            std::env::set_current_dir(dir).ok();
        }
        // Replace this process entirely with the script's shell.
        let mut cmd = if cfg!(windows) {
            let mut c = Command::new("powershell");
            c.args(POWERSHELL_SCRIPT_FLAGS);
            c
        } else {
            Command::new(resolve_bash_command())
        };
        cmd.arg(script_file).env_clear().envs(&full_env);
        let err = crate::sys::process::exec_replace(cmd);
        bail!("exec failed: {}", err);
    }

    // New window / custom command mode
    let custom_cmd: Option<Vec<String>> = if terminal_mode == "default" {
        None
    } else if crate::config::get_merged_preset(&terminal_mode).is_some() {
        // Built-in presets not available on this platform are rejected here too
        // (not just at config-validation time) so HCOM_TERMINAL can't bypass the
        // check. User-defined TOML presets declare no platform and are exempt.
        if crate::config::is_known_terminal_preset_pub(&terminal_mode)
            && !crate::config::is_user_defined_preset(&terminal_mode)
            && !crate::config::terminal_preset_supported_on(
                &terminal_mode,
                platform::platform_name(),
            )
        {
            bail!(
                "terminal preset '{}' is not available on {}",
                terminal_mode,
                platform::platform_name()
            );
        }
        // Known preset — kitty tabs and splits are driven over remote control
        let mut argv = resolve_terminal_open_argv(&terminal_mode).unwrap_or_default();
        if terminal_mode == "kitty-tab" || terminal_mode == "kitty-split" {
            let Some(remote) = &kitty else {
                bail!(
                    "{terminal_mode} needs kitty remote control, and no kitty answered.\n\
                     Run: hcom config terminal {terminal_mode} --setup (then restart kitty)\n\
                     Or use --terminal kitty-window, which needs no setup."
                );
            };
            splice_kitten_to_socket(&mut argv, &remote.socket);
            splice_kitty_launch(&mut argv, remote.window_id.as_deref());
        }
        if (terminal_mode == "wezterm-tab" || terminal_mode == "wezterm-split")
            && let Ok(pane) = std::env::var("WEZTERM_PANE")
            && !pane.is_empty()
        {
            splice_wezterm_target(&mut argv, &pane, wezterm_list_panes);
        }
        // `rex split` splits the focused pane by default, which may be one the
        // user is working in elsewhere. Split the launcher's own pane.
        if terminal_mode == "rex-split"
            && let Ok(block) = std::env::var("REX_BLOCK")
            && !block.is_empty()
            && let Some(at) = argv.iter().position(|arg| arg == "split")
        {
            argv.splice(at + 1..at + 1, ["-b".to_string(), block]);
        }
        Some(argv)
    } else {
        // Custom command template string (HCOM_TERMINAL / config custom command).
        // Tokenize once via the double-quote-aware splitter; the array-form TOML
        // preset path never reaches here (those are known presets).
        //
        // `shell_split` itself treats an unquoted `\` as a literal character on
        // Windows (instead of a POSIX escape), so Windows paths like
        // `C:\Tools\term.exe` supplied via HCOM_TERMINAL survive intact without
        // any pre-processing here.
        let argv = match crate::tools::args_common::shell_split(&terminal_mode, cfg!(windows)) {
            Ok(argv) if argv.first().is_some_and(|program| !program.is_empty()) => argv,
            Ok(_) => bail!("custom terminal command is empty"),
            Err(e) => bail!("invalid quoting in custom terminal command: {e}"),
        };
        Some(windows_shellify_custom_argv(argv)?)
    };

    let script_str = script_file.to_string_lossy().to_string();

    if terminal_mode == "warp" {
        let process_id = env.get("HCOM_PROCESS_ID").map(|s| s.as_str()).unwrap_or("");
        if process_id.is_empty() {
            bail!("warp preset requires HCOM_PROCESS_ID to name the launch config");
        }
        write_warp_launch_config(process_id, cwd, &script_str, close_on_exit)?;
        let final_argv = vec![
            "open".to_string(),
            format!("warp://launch/hcom-{}", process_id),
        ];
        let (success, captured_id) = spawn_terminal_process(&final_argv, inside_ai_tool)?;
        write_terminal_id(env, &captured_id);
        return if success {
            Ok((LaunchResult::Success, terminal_mode))
        } else {
            Ok((
                LaunchResult::Failed("Terminal process failed".to_string()),
                terminal_mode,
            ))
        };
    }

    if let Some(cmd_template) = custom_cmd {
        // {instance_name} falls back to process_id so presets that label panes
        // (e.g. herdr) never produce an empty `[tool]-` suffix when invoked
        // outside the normal launch flow.
        let process_id = env.get("HCOM_PROCESS_ID").map(|s| s.as_str()).unwrap_or("");
        let instance_name = env
            .get("HCOM_INSTANCE_NAME")
            .map(|s| s.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or(process_id);
        let ctx = TerminalCommandContext {
            script: &script_str,
            process_id,
            cwd: cwd.unwrap_or(""),
            instance_name,
            tool: env
                .get("HCOM_TOOL")
                .map(|s| s.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or("hcom"),
            // launcher::launch pre-formats the title; here we only read it.
            pane_title: env
                .get("HCOM_PANE_TITLE")
                .map(|s| s.as_str())
                .filter(|s| !s.is_empty()),
        };
        // Herdr launches in two steps: `tab create` (stdout carries the pane
        // id) then `pane run <pane_id> "[exec] bash {script}"`. This doesn't fit the
        // single-argv preset model, so handle it natively. Everything else is a
        // single spawn.
        let (success, captured_id) = if terminal_mode == "herdr" {
            launch_herdr_two_step(&cmd_template, close_on_exit, ctx, inside_ai_tool)?
        } else {
            // The Windows `.ps1`-via-PowerShell variant is already selected by
            // the preset's `open_argv(cfg!(windows))`; no text rewrite needed.
            let final_argv = substitute_open_argv(&cmd_template, ctx)?;
            spawn_terminal_process(&final_argv, inside_ai_tool)?
        };
        write_terminal_id(env, &captured_id);
        if success {
            Ok((LaunchResult::Success, terminal_mode))
        } else {
            Ok((
                LaunchResult::Failed("Terminal process failed".to_string()),
                terminal_mode,
            ))
        }
    } else {
        // Platform default
        if termux_host_visible() {
            if !is_native_termux_runtime() {
                bail!(
                    "{}",
                    proot_termux_launch_error(
                        env.get("HCOM_TOOL").map(|s| s.as_str()).unwrap_or("")
                    )
                );
            }

            let am_argv = vec![
                "am",
                "startservice",
                "--user",
                "0",
                "-n",
                "com.termux/com.termux.app.RunCommandService",
                "-a",
                "com.termux.RUN_COMMAND",
                "--es",
                "com.termux.RUN_COMMAND_PATH",
                &script_str,
                "--ez",
                "com.termux.RUN_COMMAND_BACKGROUND",
                "false",
            ];
            let status = Command::new(am_argv[0])
                .args(&am_argv[1..])
                .status()
                .context("Failed to launch Termux")?;
            validate_termux_dispatch_status(status)?;
            return Ok((LaunchResult::Success, terminal_mode));
        }

        let argv = match platform::platform_name() {
            "Darwin" => substitute_open_argv(
                &get_macos_terminal_argv(),
                TerminalCommandContext {
                    script: &script_str,
                    process_id: env.get("HCOM_PROCESS_ID").map(|s| s.as_str()).unwrap_or(""),
                    cwd: cwd.unwrap_or(""),
                    instance_name: env
                        .get("HCOM_INSTANCE_NAME")
                        .map(|s| s.as_str())
                        .unwrap_or(""),
                    tool: env.get("HCOM_TOOL").map(|s| s.as_str()).unwrap_or(""),
                    pane_title: None,
                },
            )?,
            "Linux" => get_linux_terminal_argv().ok_or_else(|| {
                anyhow::anyhow!(no_terminal_emulator_error(
                    env.get("HCOM_TOOL").map(|s| s.as_str()).unwrap_or("")
                ))
            })?,
            "Windows" => get_windows_terminal_argv(),
            other => bail!("Unsupported platform: {}", other),
        };

        let final_argv: Vec<String> = if platform::platform_name() == "Darwin" {
            argv
        } else {
            // Linux/Windows defaults carry only `{script}` placeholders.
            argv.iter()
                .map(|a| a.replace("{script}", &script_str))
                .collect()
        };
        let (success, captured_id) = spawn_terminal_process(&final_argv, inside_ai_tool)?;
        write_terminal_id(env, &captured_id);
        if success {
            Ok((LaunchResult::Success, terminal_mode))
        } else {
            Ok((
                LaunchResult::Failed("Terminal process failed".to_string()),
                terminal_mode,
            ))
        }
    }
}

/// Build full env from config env + shell env.
fn build_full_env(config_env: &HashMap<String, String>) -> HashMap<String, String> {
    let mut full = config_env.clone();
    for (k, v) in std::env::vars() {
        if tool_marker_vars().contains(&k.as_str()) {
            continue;
        }
        if k == "HCOM_TERMINAL" {
            continue;
        }
        // Config env takes precedence for HCOM_ vars
        full.entry(k).or_insert(v);
    }
    full
}

/// Close terminal pane via preset-specific command.
///
/// Must run before SIGTERM because terminal CLIs match panes by PID/pane_id.
/// Non-fatal: caller should always proceed with SIGTERM regardless.
pub fn close_terminal_pane(pid: u32, info: &TerminalInfo) -> PaneCloseResult {
    let TerminalInfo {
        preset_name,
        pane_id,
        process_id,
        kitty_listen_on,
        terminal_id,
        zellij_session_name,
        herdr_socket_path,
        wezterm_unix_socket,
        tmux,
    } = info;
    let failed_without_command = || PaneCloseResult {
        closed: false,
        retry_command: None,
    };
    let merged = match crate::config::get_merged_preset(preset_name) {
        Some(p) => p,
        None => return failed_without_command(),
    };

    let close_template = match merged.close_argv(cfg!(windows)) {
        Some(c) => c,
        None => return failed_without_command(),
    };

    // Determine effective pane_id (fall back to terminal_id)
    let effective_pane_id = if pane_id.is_empty() && !terminal_id.is_empty() {
        terminal_id
    } else {
        pane_id
    };

    // Substitute close placeholders per-element. Returns None when a required
    // placeholder is present but its value is empty (skip the close).
    let mut argv = match substitute_close_argv(
        &close_template,
        pid,
        effective_pane_id,
        process_id,
        terminal_id,
    ) {
        Some(a) => a,
        None => return failed_without_command(),
    };

    let is_zellij = is_zellij_merged(&merged);

    let zellij_before_close = if is_zellij {
        match zellij_terminal_pane_exists(zellij_session_name, effective_pane_id) {
            Some(true) => Some(true),
            Some(false) => return failed_without_command(),
            None => None,
        }
    } else {
        None
    };

    // Splice `--session <name>` right after `zellij` for `zellij action ...`.
    if is_zellij
        && !zellij_session_name.is_empty()
        && argv.first().map(String::as_str) == Some("zellij")
        && argv.get(1).map(String::as_str) == Some("action")
    {
        argv.splice(
            1..1,
            ["--session".to_string(), zellij_session_name.to_string()],
        );
    }

    // Inject `--to <socket>` (after the `@`) for kitten commands when we have
    // the socket path. Must run before the binary-path rewrite below, because
    // that rewrite replaces argv[0] with an absolute path and the "kitten"
    // string check would no longer match.
    if argv.first().map(String::as_str) == Some("kitten")
        && argv.get(1).map(String::as_str) == Some("@")
        && !kitty_listen_on.is_empty()
        && !argv.iter().any(|a| a == "--to")
        && !kitty_listen_on.starts_with("fd:")
    {
        argv.splice(2..2, ["--to".to_string(), kitty_listen_on.to_string()]);
    }

    // Resolve binary path via app bundle fallback (replace argv[0]).
    if let Some(ref binary) = merged.binary {
        let app_name = merged.app_name.as_deref().unwrap_or(preset_name);
        if let Some(full_path) = resolve_binary_path(binary, Some(app_name), preset_name)
            && argv.first().map(String::as_str) == Some(binary.as_str())
        {
            argv[0] = full_path;
        }
    }
    if argv.first().map(String::as_str) == Some("kitten")
        && let Some(full_path) = find_kitten_binary()
    {
        argv[0] = full_path;
    }

    if argv.is_empty() {
        return failed_without_command();
    }
    // The herdr CLI talks to the server named by `HERDR_SOCKET_PATH`, falling
    // back to the default session's. Point it at the server that owns the
    // pane: the same pane id exists in every session, so the killer's own
    // environment would close another session's pane.
    // Same for wezterm: pane ids are per GUI process, and without the socket
    // `wezterm cli` talks to the most recently started GUI.
    // And tmux: pane ids are per server and the CLI picks the server from
    // `TMUX`. They also restart at %0 with each server, so a server restarted
    // on the same socket may hold an unrelated pane with this id.
    let close_env: Vec<(&str, &str)> = if is_herdr_argv(&argv) && !herdr_socket_path.is_empty() {
        vec![("HERDR_SOCKET_PATH", herdr_socket_path.as_str())]
    } else if is_wezterm_argv(&argv) && !wezterm_unix_socket.is_empty() {
        vec![("WEZTERM_UNIX_SOCKET", wezterm_unix_socket.as_str())]
    } else if is_tmux_argv(&argv) && !tmux.is_empty() {
        if !tmux_pane_on_server(&argv[0], tmux, effective_pane_id) {
            return failed_without_command();
        }
        vec![("TMUX", tmux.as_str())]
    } else {
        Vec::new()
    };
    let retry_command = close_retry_command(&close_env, &argv);
    let failed = || PaneCloseResult {
        closed: false,
        retry_command: retry_command.clone(),
    };

    // Run the close command directly (no shell) so it works on Windows too.
    let mut child = match Command::new(&argv[0])
        .args(&argv[1..])
        .envs(close_env.iter().copied())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::inherit())
        .spawn()
    {
        Ok(child) => child,
        Err(err) => {
            eprintln!("Failed to close {preset_name} pane: {err}");
            return failed();
        }
    };

    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if started.elapsed() < TERMINAL_CLOSE_TIMEOUT => {
                std::thread::sleep(Duration::from_millis(25));
            }
            Ok(None) => {
                let _ = child.kill();
                eprintln!(
                    "Timed out after {}s closing {preset_name} pane {effective_pane_id}",
                    TERMINAL_CLOSE_TIMEOUT.as_secs()
                );
                return failed();
            }
            Err(err) => {
                let _ = child.kill();
                eprintln!("Failed waiting for {preset_name} pane close: {err}");
                return failed();
            }
        }
    };

    if !status.success() {
        eprintln!("Failed to close {preset_name} pane {effective_pane_id}: {status}");
        return failed();
    }

    if is_zellij {
        let closed = zellij_before_close == Some(true)
            && zellij_terminal_pane_exists(zellij_session_name, effective_pane_id) == Some(false);
        return PaneCloseResult {
            closed,
            retry_command: retry_command.filter(|_| !closed),
        };
    }

    PaneCloseResult {
        closed: true,
        retry_command: None,
    }
}

fn zellij_terminal_pane_exists(session_name: &str, pane_id: &str) -> Option<bool> {
    let pane_num = pane_id
        .strip_prefix("terminal_")
        .unwrap_or(pane_id)
        .parse::<i64>()
        .ok()?;

    let mut command = Command::new("zellij");
    if !session_name.is_empty() {
        command.args(["--session", session_name]);
    }
    let output = command
        .args(["action", "list-panes", "--json", "--all"])
        .stdin(std::process::Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }

    let panes = serde_json::from_slice::<serde_json::Value>(&output.stdout).ok()?;
    let panes = panes.as_array()?;
    Some(panes.iter().any(|pane| {
        pane.get("is_plugin").and_then(|v| v.as_bool()) == Some(false)
            && pane.get("id").and_then(|v| v.as_i64()) == Some(pane_num)
    }))
}

/// Close terminal pane (if applicable) then SIGTERM the process group.
pub fn kill_process(pid: u32, terminal: &TerminalInfo) -> (KillResult, bool, Option<String>) {
    // Closing the pane can take the whole process tree with it (wezterm and
    // ConPTY on Windows do this synchronously), so liveness must be sampled
    // before the close to tell "we killed it" apart from "it was already gone".
    let was_alive = crate::sys::process::is_alive(pid);
    let pane_close = if !terminal.preset_name.is_empty() {
        close_terminal_pane(pid, terminal)
    } else {
        PaneCloseResult {
            closed: false,
            retry_command: None,
        }
    };

    // SIGTERM the process group
    use crate::sys::process::GroupSignal;
    let kill_result = match crate::sys::process::terminate_group(pid) {
        GroupSignal::Sent => KillResult::Sent,
        #[cfg(unix)]
        GroupSignal::PermissionDenied => KillResult::PermissionDenied,
        GroupSignal::NotFound => KillResult::AlreadyDead,
        #[cfg(unix)]
        GroupSignal::Other => KillResult::AlreadyDead,
    };
    let kill_result = attribute_pane_close_kill(kill_result, was_alive, pane_close.closed);

    (kill_result, pane_close.closed, pane_close.retry_command)
}

/// A process that was alive until we closed its pane was killed by us, even
/// though the follow-up group signal then finds nothing left to signal.
fn attribute_pane_close_kill(result: KillResult, was_alive: bool, pane_closed: bool) -> KillResult {
    if result == KillResult::AlreadyDead && was_alive && pane_closed {
        KillResult::Sent
    } else {
        result
    }
}

/// Resolve terminal info from the canonical preset fields plus launch_context metadata.
pub fn resolve_terminal_info(
    preset_name: Option<&str>,
    launch_context_json: Option<&str>,
) -> TerminalInfo {
    let mut info = TerminalInfo {
        preset_name: preset_name.unwrap_or("").to_string(),
        ..TerminalInfo::default()
    };

    if let Some(launch_context_json) = launch_context_json.filter(|s| !s.is_empty())
        && let Ok(lc) = serde_json::from_str::<serde_json::Value>(launch_context_json)
    {
        if info.preset_name.is_empty() {
            info.preset_name = lc
                .get("terminal_preset_effective")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    lc.get("terminal_preset")
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                })
                .unwrap_or("")
                .to_string();
        }
        info.pane_id = lc
            .get("pane_id")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        info.process_id = lc
            .get("process_id")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        info.terminal_id = lc
            .get("terminal_id")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        // A slow launcher can report its ID after the child has finished waiting
        // and bound, which leaves it only in the file it was written to.
        if info.pane_id.is_empty() && info.terminal_id.is_empty() && !info.process_id.is_empty() {
            let id_file = paths::hcom_path(&[".tmp", "terminal_ids", &info.process_id]);
            if let Ok(terminal_id) = fs::read_to_string(id_file) {
                info.terminal_id = terminal_id.trim().to_string();
            }
        }
        if is_zellij_preset(&info.preset_name)
            && let Some(pane_id) = zellij_pane_id_from_terminal_id(&info.terminal_id)
        {
            info.pane_id = pane_id;
        }
        // Kitty socket from launch context or env snapshot
        let lc_env = lc.get("env").and_then(|v| v.as_object());
        info.kitty_listen_on = lc
            .get("kitty_listen_on")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .or_else(|| lc_env.and_then(|e| e.get("KITTY_LISTEN_ON").and_then(|v| v.as_str())))
            .unwrap_or("")
            .to_string();
        info.zellij_session_name = lc_env
            .and_then(|e| e.get("ZELLIJ_SESSION_NAME").and_then(|v| v.as_str()))
            .unwrap_or("")
            .to_string();
        info.herdr_socket_path = lc_env
            .and_then(|e| e.get("HERDR_SOCKET_PATH").and_then(|v| v.as_str()))
            .unwrap_or("")
            .to_string();
        info.wezterm_unix_socket = lc_env
            .and_then(|e| e.get("WEZTERM_UNIX_SOCKET").and_then(|v| v.as_str()))
            .unwrap_or("")
            .to_string();
        info.tmux = lc_env
            .and_then(|e| e.get("TMUX").and_then(|v| v.as_str()))
            .unwrap_or("")
            .to_string();
    }

    // Legacy kitty launches may have pane/socket metadata but no persisted preset.
    // Both kitty-tab and kitty-split now close via close-window on the captured ID,
    // so treating these old records as kitty-split is sufficient for cleanup.
    if info.preset_name.is_empty() && !info.pane_id.is_empty() && !info.kitty_listen_on.is_empty() {
        info.preset_name = "kitty-split".to_string();
    }

    info
}

/// Parse only launch_context metadata. Prefer `resolve_terminal_info()` for runtime decisions.
pub fn resolve_terminal_info_from_launch_context(launch_context_json: &str) -> TerminalInfo {
    resolve_terminal_info(None, Some(launch_context_json))
}

fn zellij_pane_id_from_terminal_id(terminal_id: &str) -> Option<String> {
    terminal_id
        .strip_prefix("terminal_")
        .filter(|suffix| !suffix.is_empty() && suffix.chars().all(|c| c.is_ascii_digit()))
        .map(|suffix| suffix.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serial_test::serial;
    #[cfg(unix)]
    use std::os::unix::process::ExitStatusExt;

    fn shellify(argv: &[&str]) -> Vec<String> {
        shellify_bash_script_pair(argv.iter().map(|s| s.to_string()).collect())
    }

    const PS: &[&str] = &[
        "powershell",
        "-ExecutionPolicy",
        "Bypass",
        "-NoExit",
        "-File",
        "{script}",
    ];

    #[test]
    fn shellify_rewrites_leading_bash_script() {
        assert_eq!(shellify(&["bash", "{script}"]), PS);
    }

    #[test]
    fn shellify_rewrites_non_leading_bash_script() {
        // Finding 12: bash is argv[2], not argv[0]; must still be rewritten.
        let mut expected = vec!["myterm".to_string(), "--".to_string()];
        expected.extend(PS.iter().map(|s| s.to_string()));
        assert_eq!(shellify(&["myterm", "--", "bash", "{script}"]), expected);
        // `gnome-terminal -- bash {script}` is adjacent → rewritten, not bailed.
        let mut expected = vec!["gnome-terminal".to_string(), "--".to_string()];
        expected.extend(PS.iter().map(|s| s.to_string()));
        assert_eq!(
            shellify(&["gnome-terminal", "--", "bash", "{script}"]),
            expected
        );
    }

    #[test]
    fn shellify_rewrites_bash_family_interpreters() {
        // B-3+B-4: any bash-family token (bash.exe, /bin/bash) adjacent to
        // {script} is rewritten, not just the exact `bash`.
        assert_eq!(shellify(&["bash.exe", "{script}"]), PS);
        assert_eq!(shellify(&["/bin/bash", "{script}"]), PS);
    }

    #[test]
    fn shellify_leaves_bash_with_flags_alone() {
        // Finding 15: `bash -c {script}` has no adjacent `{script}`, so the
        // pair never matches and the argv is left intact (no broken splice).
        assert_eq!(
            shellify(&["bash", "-c", "{script}"]),
            vec!["bash", "-c", "{script}"]
        );
    }

    #[test]
    fn shellify_leaves_non_bash_alone() {
        assert_eq!(
            shellify(&["myterm", "-e", "{script}"]),
            vec!["myterm", "-e", "{script}"]
        );
    }

    use crate::hooks::test_helpers::EnvVarGuard;

    #[test]
    fn test_native_termux_runtime_requires_all_native_signals() {
        assert!(is_native_termux_runtime_from(true, true, true, true));
        assert!(!is_native_termux_runtime_from(false, true, true, true));
        assert!(!is_native_termux_runtime_from(true, false, true, true));
        assert!(!is_native_termux_runtime_from(true, true, false, true));
        assert!(!is_native_termux_runtime_from(true, true, true, false));
    }

    #[test]
    fn test_proot_termux_launch_error_is_actionable() {
        let message = proot_termux_launch_error("codex");
        assert!(message.contains("hcom codex --headless"));
        assert!(message.contains("hcom codex --terminal tmux"));
        let message = no_terminal_emulator_error("");
        assert!(message.contains("hcom <tool> --headless"));
        assert!(message.contains("hcom <tool> --terminal tmux"));
    }

    #[test]
    #[cfg(unix)]
    fn test_termux_dispatch_rejects_nonzero_exit_status() {
        let status = std::process::ExitStatus::from_raw(1 << 8);
        let err = validate_termux_dispatch_status(status)
            .unwrap_err()
            .to_string();
        assert!(err.contains("Termux RUN_COMMAND dispatch failed"));
    }

    #[test]
    fn test_shell_quote_empty() {
        assert_eq!(shell_quote(""), "''");
    }

    #[test]
    fn test_shell_quote_simple() {
        assert_eq!(shell_quote("hello"), "hello");
    }

    #[test]
    fn test_shell_quote_spaces() {
        assert_eq!(shell_quote("hello world"), "'hello world'");
    }

    #[test]
    fn test_shell_quote_single_quotes() {
        assert_eq!(shell_quote("it's"), "'it'\\''s'");
    }

    /// Build a `Vec<String>` argv from `&str` literals (test helper).
    fn argv(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn test_resolve_terminal_info_prefers_effective_preset() {
        let info = resolve_terminal_info(Some("kitty-tab"), Some(r#"{"pane_id":"x"}"#));
        assert_eq!(info.preset_name, "kitty-tab");
    }

    #[test]
    fn test_resolve_terminal_info_reads_launch_context_metadata() {
        let info = resolve_terminal_info(
            Some("wezterm-split"),
            Some(r#"{"pane_id":"pane-1","process_id":"proc-1","terminal_id":"term-1"}"#),
        );
        assert_eq!(info.preset_name, "wezterm-split");
        assert_eq!(info.pane_id, "pane-1");
        assert_eq!(info.process_id, "proc-1");
        assert_eq!(info.terminal_id, "term-1");
    }

    #[test]
    #[serial]
    fn test_resolve_terminal_info_recovers_id_written_after_binding() {
        let (_dir, hcom_dir, _project_dir, _guard) =
            crate::hooks::test_helpers::isolated_test_env();
        let ids_dir = hcom_dir.join(".tmp").join("terminal_ids");
        std::fs::create_dir_all(&ids_dir).unwrap();
        std::fs::write(ids_dir.join("proc-1"), "late-id\n").unwrap();

        let late = resolve_terminal_info(Some("ghostty"), Some(r#"{"process_id":"proc-1"}"#));
        assert_eq!(late.terminal_id, "late-id");

        let bound = resolve_terminal_info(
            Some("ghostty"),
            Some(r#"{"process_id":"proc-1","pane_id":"bound-id"}"#),
        );
        assert_eq!(bound.terminal_id, "");

        let unknown = resolve_terminal_info(Some("ghostty"), Some(r#"{"process_id":"proc-2"}"#));
        assert_eq!(unknown.terminal_id, "");
    }

    #[test]
    fn test_launcher_env_preserves_zellij_session_but_strips_pane() {
        let env = get_launcher_env_from(vec![
            (
                "ZELLIJ_SESSION_NAME".to_string(),
                "wise-kangaroo".to_string(),
            ),
            ("ZELLIJ_PANE_ID".to_string(), "18".to_string()),
            ("HCOM_LAUNCHED_PRESET".to_string(), "zellij".to_string()),
            ("PATH".to_string(), "/bin".to_string()),
        ]);

        assert_eq!(
            env.get("ZELLIJ_SESSION_NAME").map(String::as_str),
            Some("wise-kangaroo")
        );
        assert!(!env.contains_key("ZELLIJ_PANE_ID"));
        assert!(!env.contains_key("HCOM_LAUNCHED_PRESET"));
        assert_eq!(env.get("PATH").map(String::as_str), Some("/bin"));
    }

    #[test]
    fn test_launcher_env_strips_color_overrides_keeps_term() {
        let env = get_launcher_env_from(vec![
            ("NO_COLOR".into(), "1".into()),
            ("FORCE_COLOR".into(), "0".into()),
            ("TERM".into(), "xterm-256color".into()),
            ("COLORTERM".into(), "truecolor".into()),
        ]);
        assert!(!env.contains_key("NO_COLOR"));
        assert!(!env.contains_key("FORCE_COLOR"));
        assert_eq!(env.get("TERM").map(String::as_str), Some("xterm-256color"));
        assert_eq!(env.get("COLORTERM").map(String::as_str), Some("truecolor"));
    }

    #[test]
    fn test_launcher_env_strip_folds_case_on_windows_only() {
        let env = get_launcher_env_from(vec![("no_color".into(), "1".into())]);
        assert_eq!(env.contains_key("no_color"), !cfg!(windows));
    }

    #[test]
    fn test_launcher_env_keeps_herdr_socket_path() {
        // The herdr preset's CLI resolves its socket from env; see the comment
        // on TERMINAL_CONTEXT_VARS for why HERDR_* is not stripped.
        let env = get_launcher_env_from(vec![
            ("HERDR_SOCKET_PATH".into(), "/tmp/herdr.sock".into()),
            ("PATH".into(), "/bin".into()),
        ]);
        assert_eq!(
            env.get("HERDR_SOCKET_PATH").map(String::as_str),
            Some("/tmp/herdr.sock"),
        );
    }

    #[test]
    #[cfg(unix)]
    fn test_zellij_session_ambiguity_stderr_fails_launch_even_with_exit_zero() {
        let output = std::process::Output {
            status: std::process::ExitStatus::from_raw(0),
            stdout: Vec::new(),
            stderr: b"Please specify the session name to send actions to. The following sessions are active:\n".to_vec(),
        };

        let err = validate_terminal_launch_output(
            &[
                "zellij".to_string(),
                "action".to_string(),
                "new-pane".to_string(),
            ],
            &output,
            false,
        )
        .unwrap_err()
        .to_string();

        assert!(err.contains("Terminal launch failed"));
        assert!(err.contains("Please specify the session name"));
    }

    #[test]
    fn test_resolve_terminal_info_prefers_zellij_terminal_id_over_env_pane_id() {
        let info = resolve_terminal_info(
            Some("zellij"),
            Some(r#"{"pane_id":"18","terminal_id":"terminal_6","process_id":"proc-1"}"#),
        );

        assert_eq!(info.pane_id, "6");
        assert_eq!(info.terminal_id, "terminal_6");
    }

    #[test]
    fn test_is_zellij_preset_does_not_match_name_prefix_only() {
        assert!(!is_zellij_preset("zellijish"));
    }

    #[test]
    fn test_yaml_double_quote_escapes_backslash_and_quote() {
        assert_eq!(yaml_double_quote("a\"b"), "\"a\\\"b\"");
        assert_eq!(yaml_double_quote("a\\b"), "\"a\\\\b\"");
        assert_eq!(yaml_double_quote("plain"), "\"plain\"");
    }

    #[test]
    fn test_build_warp_launch_yaml_shape() {
        let yaml = build_warp_launch_yaml("hcom-pid", "/some/dir", "/tmp/script.sh", false);
        assert!(yaml.contains("name: \"hcom-pid\""));
        assert!(yaml.contains("cwd: \"/some/dir\""));
        assert!(yaml.contains("exec: \"bash /tmp/script.sh\""));
        let closing = build_warp_launch_yaml("hcom-pid", "/some/dir", "/tmp/script.sh", true);
        assert!(closing.contains("exec: \"exec bash /tmp/script.sh\""));
    }

    #[test]
    fn test_warp_launch_config_dir_is_stable_channel() {
        let dir = warp_launch_config_dir(Path::new("/h"));
        assert_eq!(dir, Path::new("/h/.warp/launch_configurations"));
    }

    // Unix-only: Warp is a macOS terminal and the assertion pins POSIX paths.
    #[cfg(unix)]
    #[test]
    fn test_write_warp_launch_config_writes_to_stable_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let written = write_warp_launch_config_at(
            tmp.path(),
            "test-pid",
            Some("/some/dir"),
            "/tmp/script.sh",
            false,
        )
        .unwrap();
        assert!(written.ends_with(".warp/launch_configurations/hcom-test-pid.yaml"));
        let content = std::fs::read_to_string(&written).unwrap();
        assert!(content.contains("name: \"hcom-test-pid\""));
        assert!(content.contains("exec: \"bash /tmp/script.sh\""));
        assert!(content.contains("cwd: \"/some/dir\""));
    }

    #[test]
    fn test_ps_quote_doubles_single_quotes() {
        assert_eq!(ps_quote("plain"), "'plain'");
        assert_eq!(ps_quote("it's"), "'it''s'");
        assert_eq!(ps_quote(""), "''");
    }

    #[test]
    fn test_ps_env_assignments_sorted_and_validated() {
        let mut env = HashMap::new();
        env.insert("ZED".to_string(), "z".to_string());
        env.insert("ABE".to_string(), "a'b".to_string());
        env.insert("1bad".to_string(), "skip".to_string()); // invalid name dropped
        let lines = ps_env_assignments(&env);
        assert_eq!(
            lines,
            vec![
                "$env:ABE = 'a''b'".to_string(),
                "$env:ZED = 'z'".to_string(),
            ]
        );
    }

    #[test]
    fn herdr_replaces_the_pane_shell_only_for_auto_close() {
        let path = "/tmp/my launch.sh";
        assert_eq!(pane_shell_command(path, false), "bash '/tmp/my launch.sh'");
        assert_eq!(
            pane_shell_command(path, true),
            "exec bash '/tmp/my launch.sh'"
        );
    }

    #[test]
    #[serial]
    fn smart_presets_inherit_close_on_exit_unless_overridden() {
        let (_dir, hcom_dir, _home, _guard) = crate::hooks::test_helpers::isolated_test_env();
        std::fs::write(
            hcom_dir.join("config.toml"),
            r#"
[terminal.presets.kitty]
close_on_exit = true
[terminal.presets.kitty-tab]
close_on_exit = false
[terminal.presets.wezterm]
close_on_exit = true
[terminal.presets.wezterm-window]
binary = "wezterm"
"#,
        )
        .unwrap();
        let closes = |name: &str| {
            crate::config::get_merged_preset(name)
                .unwrap()
                .close_on_exit
        };
        assert!(closes("kitty-split"));
        assert!(closes("kitty-window"));
        assert!(!closes("kitty-tab"));
        assert!(closes("wezterm-split"));
        assert!(closes("wezterm-window"));
        assert!(closes("wezterm-tab"));
    }

    #[test]
    fn test_create_bash_script_new_window_keeps_shell_unless_close_on_exit() {
        let tmp = tempfile::tempdir().unwrap();
        let script = tmp.path().join("launch.sh");
        let env = HashMap::new();
        create_bash_script(
            &script,
            &env,
            None,
            "codex",
            false,
            Some("codex"),
            true,
            false,
        )
        .unwrap();
        let content = std::fs::read_to_string(&script).unwrap();
        assert_eq!(content.lines().last(), Some("exec bash -l"));

        create_bash_script(
            &script,
            &env,
            None,
            "codex",
            false,
            Some("codex"),
            true,
            true,
        )
        .unwrap();
        let content = std::fs::read_to_string(&script).unwrap();
        assert_eq!(content.lines().last(), Some("exit $hcom_status"));
        assert!(!content.contains("exec bash"));
    }

    #[cfg(unix)]
    #[test]
    fn closing_window_preserves_tool_status_and_removes_script() {
        let tmp = tempfile::tempdir().unwrap();
        let script = tmp.path().join("launch with spaces.sh");
        for code in [0, 42] {
            create_bash_script(
                &script,
                &HashMap::new(),
                None,
                &format!("(exit {code})"),
                false,
                None,
                true,
                true,
            )
            .unwrap();
            let output = Command::new("bash").arg(&script).output().unwrap();
            assert_eq!(output.status.code(), Some(code));
            assert!(!script.exists());
        }
    }

    #[cfg(unix)]
    #[test]
    fn background_script_is_private_and_deletes_itself_first() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let script = tmp.path().join("launch with spaces.sh");
        let env = HashMap::from([("HCOM_TEST_VALUE".to_string(), "from the env".to_string())]);
        create_bash_script(
            &script,
            &env,
            None,
            "printf '%s' \"$HCOM_TEST_VALUE\"; test ! -e \"$0\"",
            true,
            None,
            false,
            false,
        )
        .unwrap();
        let mode = script.metadata().unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        let content = std::fs::read_to_string(&script).unwrap();
        assert!(content.find("rm -f ").unwrap() < content.find("export ").unwrap());

        let output = Command::new("bash").arg(&script).output().unwrap();
        assert!(output.status.success(), "{output:?}");
        assert!(String::from_utf8_lossy(&output.stdout).ends_with("from the env"));
        assert!(!script.exists());
    }

    #[test]
    fn background_powershell_script_deletes_itself_first() {
        let tmp = tempfile::tempdir().unwrap();
        let script = tmp.path().join("launch.ps1");
        let env = HashMap::from([("HCOM_TEST_VALUE".to_string(), "x".to_string())]);
        create_powershell_script(&script, &env, None, "true", true, None, false).unwrap();
        let content = std::fs::read_to_string(&script).unwrap();
        assert!(content.find("Remove-Item -Force").unwrap() < content.find("$env:").unwrap());
    }

    #[test]
    fn native_claude_scripts_strip_parent_session_markers() {
        let tmp = tempfile::tempdir().unwrap();
        let env = HashMap::new();
        let bash = tmp.path().join("launch.sh");
        create_bash_script(
            &bash,
            &env,
            None,
            "true",
            true,
            Some("claude"),
            false,
            false,
        )
        .unwrap();
        let ps = tmp.path().join("launch.ps1");
        create_powershell_script(&ps, &env, None, "true", true, Some("claude"), false).unwrap();
        for var in crate::integration_spec::CLAUDE.instance_state_env {
            assert!(
                std::fs::read_to_string(&bash)
                    .unwrap()
                    .lines()
                    .any(|line| line.starts_with("unset ")
                        && line.split_whitespace().any(|word| word == *var))
            );
            assert!(std::fs::read_to_string(&ps).unwrap().lines().any(|line| {
                line.starts_with("Remove-Item ") && line.contains(&format!("Env:{var}"))
            }));
        }
    }

    #[test]
    fn test_create_powershell_script_window_mode() {
        let tmp = tempfile::tempdir().unwrap();
        let script = tmp.path().join("launch.ps1");
        let mut env = HashMap::new();
        env.insert("HCOM_TOOL".to_string(), "claude".to_string());
        create_powershell_script(
            &script,
            &env,
            Some("/work/dir"),
            "claude --foo",
            false, // background
            Some("claude"),
            true, // opens_new_window
        )
        .unwrap();
        assert!(
            std::fs::read(&script)
                .unwrap()
                .starts_with(&[0xEF, 0xBB, 0xBF])
        );
        let content = std::fs::read_to_string(&script).unwrap();
        assert!(content.contains("$Host.UI.RawUI.WindowTitle = \"hcom: starting Claude...\""));
        assert!(content.contains("Write-Host \"Starting Claude...\""));
        assert!(content.contains("Remove-Item Env:"));
        assert!(content.contains("$env:HCOM_TOOL = 'claude'"));
        assert!(content.contains("Set-Location '/work/dir'"));
        // The command args survive whether or not the tool resolved to a full
        // path (bare `claude --foo` or call-operator `& '<path>' --foo`).
        assert!(content.contains("--foo"));
        // Window mode self-deletes but does not `exit` (window persists via -NoExit).
        assert!(content.contains("Remove-Item -Force -ErrorAction SilentlyContinue"));
        assert!(!content.contains("exit $hcom_status"));
    }

    #[test]
    fn test_create_powershell_script_run_once_exits() {
        let tmp = tempfile::tempdir().unwrap();
        let script = tmp.path().join("launch.ps1");
        let env = HashMap::new();
        create_powershell_script(
            &script, &env, None, "codex", false, // background
            None, false, // run-once (not a new window)
        )
        .unwrap();
        let content = std::fs::read_to_string(&script).unwrap();
        assert!(content.contains("$hcom_status = $LASTEXITCODE"));
        assert!(content.contains("exit $hcom_status"));
        assert!(!content.contains("Set-Location"));
    }

    #[test]
    fn test_build_env_string_powershell_format() {
        let mut env = HashMap::new();
        env.insert("HCOM_A".to_string(), "x".to_string());
        env.insert("HCOM_B".to_string(), "y'z".to_string());
        let out = build_env_string(&env, "powershell");
        assert_eq!(out, "$env:HCOM_A = 'x'\n$env:HCOM_B = 'y''z'");
    }

    #[test]
    fn test_wezterm_open_argv_selects_powershell_on_windows() {
        // The PowerShell variant is now selected by the preset's PlatformArgv,
        // not a text rewrite. Confirm the merged preset surfaces it.
        let merged = crate::config::get_merged_preset("wezterm").unwrap();
        let win = merged.open_argv(true);
        assert!(win.iter().any(|a| a == "powershell"));
        assert!(win.iter().any(|a| a == "-File"));
        assert!(!win.iter().any(|a| a == "bash"));
        let unix = merged.open_argv(false);
        assert!(unix.iter().any(|a| a == "bash"));
    }

    #[test]
    fn test_mintty_open_argv_has_no_bash() {
        let merged = crate::config::get_merged_preset("mintty").unwrap();
        let argv = merged.open_argv(true);
        assert_eq!(argv.first().map(String::as_str), Some("mintty"));
        assert!(
            !argv.iter().any(|a| a == "bash"),
            "mintty must not hand a .ps1 to bash"
        );
        assert!(argv.iter().any(|a| a == "powershell"));
    }

    // Unix-only: "/abs/path" isn't absolute on Windows (no drive), so it would
    // be rewritten to the current dir.
    #[cfg(unix)]
    #[test]
    fn test_resolve_warp_cwd_keeps_absolute() {
        let home = Path::new("/h");
        assert_eq!(resolve_warp_cwd(Some("/abs/path"), home), "/abs/path");
    }

    #[test]
    #[serial]
    fn test_resolve_warp_cwd_uses_current_dir_for_relative_or_missing() {
        let home = Path::new("/h");
        let cwd_str = std::env::current_dir()
            .unwrap()
            .to_string_lossy()
            .to_string();
        // Must match the prefix the script's later `cd <cwd>` resolves against.
        assert_eq!(resolve_warp_cwd(Some("subdir"), home), cwd_str);
        assert_eq!(resolve_warp_cwd(Some("./rel"), home), cwd_str);
        assert_eq!(resolve_warp_cwd(Some("."), home), cwd_str);
        assert_eq!(resolve_warp_cwd(None, home), cwd_str);
    }

    #[test]
    fn test_sweep_stale_warp_configs_only_removes_hcom_prefixed_yaml() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let target = dir.join("hcom-old.yaml");
        let other = dir.join("user-config.yaml");
        let unrelated = dir.join("hcom-old.txt");
        std::fs::write(&target, "x").unwrap();
        std::fs::write(&other, "x").unwrap();
        std::fs::write(&unrelated, "x").unwrap();

        sweep_stale_warp_configs(dir, std::time::Duration::from_secs(0));

        assert!(!target.exists(), "hcom-*.yaml should be swept");
        assert!(other.exists(), "non-hcom-prefixed yaml should remain");
        assert!(unrelated.exists(), "non-yaml extension should remain");
    }

    #[test]
    fn test_sweep_stale_warp_configs_keeps_fresh_files() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let fresh = dir.join("hcom-new.yaml");
        std::fs::write(&fresh, "x").unwrap();

        sweep_stale_warp_configs(dir, std::time::Duration::from_secs(3600));

        assert!(fresh.exists(), "fresh file should remain");
    }

    #[test]
    fn test_warp_preset_registered() {
        let preset = crate::shared::terminal_presets::get_terminal_preset("warp").unwrap();
        assert_eq!(preset.app_name, Some("Warp"));
        assert_eq!(preset.binary, None);
        let open = preset.open.select(false).unwrap();
        assert!(open.contains(&"warp://launch/hcom-{process_id}"));
        assert_eq!(preset.platforms, &["Darwin"]);
    }

    #[test]
    fn test_build_env_string_bash() {
        let mut env = HashMap::new();
        env.insert("FOO".to_string(), "bar".to_string());
        let result = build_env_string(&env, "bash");
        assert_eq!(result, "FOO=bar");
    }

    #[test]
    fn test_build_env_string_export() {
        let mut env = HashMap::new();
        env.insert("FOO".to_string(), "bar baz".to_string());
        let result = build_env_string(&env, "bash_export");
        assert_eq!(result, "export FOO='bar baz';");
    }

    #[test]
    fn test_build_env_string_filters_invalid() {
        let mut env = HashMap::new();
        env.insert("GOOD".to_string(), "val".to_string());
        env.insert("123BAD".to_string(), "val".to_string());
        let result = build_env_string(&env, "bash");
        assert!(result.contains("GOOD"));
        assert!(!result.contains("123BAD"));
    }

    #[test]
    fn test_detect_terminal_from_env_none() {
        // In test environment, none of the terminal env vars should be set
        // (unless running inside kitty/tmux, in which case this test is fine to skip)
        let result = detect_terminal_from_env();
        // Just verify it returns an Option - value depends on test environment
        let _ = result;
    }

    /// Detection vars not in `TERMINAL_CONTEXT_VARS` — tests that exercise
    /// `detect_terminal_from_env` must clear these explicitly so a host shell
    /// running inside herdr doesn't leak into the test.
    const DETECT_ONLY_VARS: &[&str] = &["HERDR_PANE_ID", "HERDR_SOCKET_PATH", "HERDR_ENV"];

    #[test]
    #[serial]
    fn auto_detected_kitty_without_remote_control_opens_a_window() {
        let _env = EnvVarGuard::remove(TERMINAL_CONTEXT_VARS);
        let _detect = EnvVarGuard::remove(DETECT_ONLY_VARS);
        let empty_path = tempfile::tempdir().unwrap();
        let _path = test_search_path::set(empty_path.path());
        unsafe {
            std::env::set_var("KITTY_WINDOW_ID", "1");
        }
        // No kitten, so no kitty can answer. (macOS may still find kitty.app,
        // where the result depends on the host; only check the no-kitty case.)
        if find_kitten_binary().is_some() {
            return;
        }

        let (mode, kitty) = normalize_terminal_mode_for_launch("default".to_string(), true, false);
        assert_eq!(mode, "kitty-window");
        assert!(kitty.is_none());

        let (mode, auto) = resolve_terminal_mode_for_tips(None, "default", false, false);
        assert_eq!(mode, "kitty-window");
        assert!(auto);
    }

    fn remote(socket: &str, window_id: Option<&str>) -> Option<KittyRemote> {
        Some(KittyRemote {
            socket: socket.to_string(),
            window_id: window_id.map(str::to_string),
        })
    }

    #[test]
    #[serial]
    fn test_run_here_records_only_the_detected_terminal() {
        let _env = EnvVarGuard::remove(TERMINAL_CONTEXT_VARS);
        let _detect = EnvVarGuard::remove(DETECT_ONLY_VARS);

        // Undetected terminal: the configured preset was never used.
        let (mode, _) = normalize_terminal_mode_for_launch("kitty".to_string(), false, true);
        assert_eq!(mode, "default");

        unsafe {
            std::env::set_var("TMUX_PANE", "%3");
        }
        let (mode, _) = normalize_terminal_mode_for_launch("kitty".to_string(), false, true);
        assert_eq!(mode, "tmux-split");
    }

    #[test]
    fn kitty_remote_uses_a_live_listen_on_with_its_window() {
        let found = resolve_kitty_remote(
            Some("7"),
            Some("unix:/tmp/kitty-100"),
            Some("100"),
            || panic!("no search needed"),
            |s| s == "unix:/tmp/kitty-100",
        );
        assert_eq!(found, remote("unix:/tmp/kitty-100", Some("7")));
    }

    #[test]
    fn kitty_remote_searches_past_a_stale_listen_on() {
        let found = resolve_kitty_remote(
            None,
            Some("unix:/tmp/kitty-99999"),
            None,
            || vec!["unix:/tmp/kitty-200".to_string()],
            |s| s == "unix:/tmp/kitty-200",
        );
        assert_eq!(found, remote("unix:/tmp/kitty-200", None));
    }

    #[test]
    fn kitty_remote_keeps_the_window_only_for_the_same_kitty() {
        let candidates = || {
            vec![
                "unix:/tmp/hcom-kitty-abc".to_string(),
                "unix:/tmp/kitty-100".to_string(),
            ]
        };
        // KITTY_PID names this kitty's socket: the window ID applies to it.
        let found = resolve_kitty_remote(Some("1"), None, Some("100"), candidates, |_| true);
        assert_eq!(found, remote("unix:/tmp/kitty-100", Some("1")));

        // This kitty has no socket. Another kitty's window 1 is unrelated.
        let found = resolve_kitty_remote(Some("1"), None, Some("100"), candidates, |s| {
            s == "unix:/tmp/hcom-kitty-abc"
        });
        assert_eq!(found, remote("unix:/tmp/hcom-kitty-abc", None));
    }

    #[test]
    fn kitty_remote_skips_fd_addresses_and_dead_sockets() {
        let found = resolve_kitty_remote(
            Some("1"),
            Some("fd:3"),
            Some("100"),
            || vec!["unix:/tmp/kitty-100".to_string()],
            |_| false,
        );
        assert_eq!(found, None);
    }

    #[test]
    fn kitty_has_focus_reads_os_window_focus() {
        let focused = br#"[{"id":1,"is_focused":false},{"id":2,"is_focused":true}]"#;
        let background = br#"[{"id":1,"is_focused":false}]"#;
        assert_eq!(kitty_has_focus(focused), Some(true));
        assert_eq!(kitty_has_focus(background), Some(false));
        assert_eq!(kitty_has_focus(b"invalid json"), None);
    }

    #[test]
    fn hcom_kitty_sockets_are_told_apart() {
        assert!(is_hcom_kitty_socket("unix:/tmp/hcom-kitty-d697"));
        assert!(!is_hcom_kitty_socket("unix:/tmp/kitty-53760"));
        assert!(!is_hcom_kitty_socket("unix:/tmp/hcom-kitty-dir/kitty-1"));
    }

    #[test]
    fn kitty_socket_pid_reads_the_appended_pid() {
        assert_eq!(kitty_socket_pid("unix:/tmp/kitty-53760"), Some("53760"));
        assert_eq!(kitty_socket_pid("unix:@mykitty-12"), Some("12"));
        assert_eq!(kitty_socket_pid("unix:/tmp/kitty"), None);
        assert_eq!(kitty_socket_pid("unix:/tmp/kitty-"), None);
    }

    #[test]
    #[serial]
    fn test_auto_detected_ghostty_keeps_default_without_usable_launcher() {
        let _env = EnvVarGuard::remove(TERMINAL_CONTEXT_VARS);
        let _detect = EnvVarGuard::remove(DETECT_ONLY_VARS);
        let (_dir, hcom_dir, _project_dir, _guard) =
            crate::hooks::test_helpers::isolated_test_env();
        std::fs::write(
            hcom_dir.join("config.toml"),
            "[terminal.presets.ghostty]\nbinary = '/nonexistent/ghostty'\n",
        )
        .unwrap();
        unsafe {
            std::env::set_var("GHOSTTY_RESOURCES_DIR", "/usr/share/ghostty");
        }

        let (mode, _) = normalize_terminal_mode_for_launch("default".to_string(), true, false);

        assert_eq!(mode, "default");
    }

    #[test]
    #[serial]
    fn test_preset_availability_honors_binary_override() {
        let (_dir, hcom_dir, _project_dir, _guard) =
            crate::hooks::test_helpers::isolated_test_env();
        std::fs::write(
            hcom_dir.join("config.toml"),
            "[terminal.presets.kitty-tab]\nbinary = '/nonexistent/kitten'\n\
             [terminal.presets.xterm]\nbinary = 'sh'\n",
        )
        .unwrap();

        assert!(!is_preset_available("kitty-tab"));
        assert!(is_preset_available("xterm"));
        assert!(!is_preset_available("no-such-preset"));
    }

    #[cfg(not(windows))]
    #[test]
    #[serial]
    fn test_launcher_warning_marks_launch_unmanaged_once() {
        take_opened_unmanaged();
        let quiet = ["sh", "-c", "echo noise >&2"].map(String::from);
        spawn_terminal_process(&quiet, false).unwrap();
        assert!(!take_opened_unmanaged());

        let warned = ["sh", "-c", "echo 'hcom: fell back' >&2"].map(String::from);
        spawn_terminal_process(&warned, false).unwrap();
        assert!(take_opened_unmanaged());
        assert!(!take_opened_unmanaged());
    }

    #[test]
    fn test_launcher_warnings_keep_only_prefixed_lines() {
        let stderr = "noise\nhcom: first\n  hcom: indented\nhcom: second\n";
        assert_eq!(
            launcher_warnings(stderr).collect::<Vec<_>>(),
            ["first", "second"]
        );
    }

    #[cfg(target_os = "macos")]
    fn ghostty_script_argv(preset: &str) -> (Vec<&'static str>, Vec<&'static str>) {
        let preset = crate::shared::terminal_presets::get_terminal_preset(preset).unwrap();
        (
            preset.open.select(false).unwrap().to_vec(),
            preset.close.select(false).unwrap().to_vec(),
        )
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn test_ghostty_presets_pick_their_mode_and_close_by_pane_id() {
        for (preset, mode) in [
            ("ghostty", "auto"),
            ("ghostty-split", "split"),
            ("ghostty-tab", "tab"),
            ("ghostty-window", "window"),
        ] {
            let (open, close) = ghostty_script_argv(preset);
            assert_eq!(open[5..], ["open", mode, "{script}", "{cwd}"], "{preset}");
            assert_eq!(close[5..], ["close", "{pane_id}"], "{preset}");
        }
    }

    /// Every argv element goes through placeholder substitution, including the
    /// inline script, so a literal placeholder there would corrupt the code.
    #[cfg(target_os = "macos")]
    #[test]
    fn test_ghostty_script_contains_no_placeholders() {
        let (open, _) = ghostty_script_argv("ghostty");
        for placeholder in [
            "{script}",
            "{cwd}",
            "{id}",
            "{pane_id}",
            "{process_id}",
            "{instance_name}",
            "{tool}",
            "{pane_title}",
        ] {
            assert!(!open[4].contains(placeholder), "{placeholder}");
        }
    }

    /// Reaches the usage error without contacting Ghostty, so this also proves
    /// the embedded script parses. Compiling it needs Ghostty's scripting
    /// terms, so it only runs where Ghostty is installed.
    #[cfg(target_os = "macos")]
    #[test]
    fn test_ghostty_script_rejects_unknown_command() {
        if find_macos_app("Ghostty").is_none() {
            return;
        }
        let (open, _) = ghostty_script_argv("ghostty");
        let output = Command::new("osascript")
            .args(&open[1..5])
            .arg("bogus")
            .output()
            .unwrap();
        assert!(!output.status.success());
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("Usage: open"), "{stderr}");
    }

    #[test]
    #[serial]
    fn test_detect_terminal_from_ptyxis_version() {
        let _env = EnvVarGuard::remove(TERMINAL_CONTEXT_VARS);
        let _detect = EnvVarGuard::remove(DETECT_ONLY_VARS);
        unsafe {
            std::env::set_var("PTYXIS_VERSION", "50.1");
        }

        assert_eq!(detect_terminal_from_env().as_deref(), Some("ptyxis"));
    }

    #[test]
    #[serial]
    fn test_detect_terminal_from_rex_block() {
        let _env = EnvVarGuard::remove(TERMINAL_CONTEXT_VARS);
        let _detect = EnvVarGuard::remove(DETECT_ONLY_VARS);
        unsafe {
            std::env::set_var("REX_BLOCK", "block:01a223f5-95fb-7989-b3b6-12823f237ac8");
        }

        assert_eq!(detect_terminal_from_env().as_deref(), Some("rex"));
    }

    #[test]
    fn test_launcher_env_strips_rex_pane_and_resume_token() {
        let env = get_launcher_env_from(vec![
            ("REX_BLOCK".into(), "block:abc".into()),
            ("OSC7577_TOKEN".into(), "secret".into()),
            ("REX_SERVER".into(), "unix:///tmp/rex.sock".into()),
        ]);
        assert!(!env.contains_key("REX_BLOCK"));
        assert!(!env.contains_key("OSC7577_TOKEN"));
        assert_eq!(
            env.get("REX_SERVER").map(String::as_str),
            Some("unix:///tmp/rex.sock")
        );
    }

    #[test]
    #[serial]
    fn test_rex_cli_path_prefers_rex_bin_dir() {
        let dir = tempfile::tempdir().unwrap();
        let rex = dir.path().join("rex");
        fs::write(&rex, "").unwrap();
        let _env = EnvVarGuard::set("REX_BIN_DIR", dir.path().to_str().unwrap());

        assert_eq!(rex_cli_path(), Some(rex.to_string_lossy().into_owned()));
    }

    #[test]
    fn test_parse_rex_config_reads_rules_and_diagnostics() {
        let json = br#"{"path":"/home/u/.config/rex/init.lua","resume_rules":[{"name":"claude"},{"name":"hcom"}],"diagnostics":[{"severity":"error","source":"init.lua:3","message":"syntax error near 'rex'"}]}"#;
        let config = parse_rex_config(json).unwrap();
        assert_eq!(config.path, PathBuf::from("/home/u/.config/rex/init.lua"));
        assert!(config.trusts_hcom);
        assert_eq!(config.diagnostics, ["init.lua:3: syntax error near 'rex'"]);

        let json = br#"{"path":"/x/init.lua","resume_rules":[{"name":"claude"}],"diagnostics":[]}"#;
        assert!(!parse_rex_config(json).unwrap().trusts_hcom);
    }

    #[test]
    fn test_rex_presets_open_with_rex_cli_and_close_by_block() {
        for (name, verb) in [("rex", "run"), ("rex-split", "split")] {
            let preset = crate::shared::terminal_presets::get_terminal_preset(name).unwrap();
            let open = preset.open.select(false).unwrap();
            assert_eq!(&open[..2], &["rex", verb]);
            assert_eq!(&open[open.len() - 3..], &["--", "bash", "{script}"]);
            assert_eq!(preset.pane_id_env, Some("REX_BLOCK"));
            assert_eq!(
                preset.close.select(false),
                Some(&["rex", "block", "close", "--autostart=false", "{pane_id}"] as ArgvTemplate)
            );
        }
    }

    #[test]
    #[serial]
    fn test_auto_detected_ptyxis_requires_host_launcher_for_new_window() {
        let _env = EnvVarGuard::remove(TERMINAL_CONTEXT_VARS);
        let _detect = EnvVarGuard::remove(DETECT_ONLY_VARS);
        let empty_path = tempfile::tempdir().unwrap();
        let _path = test_search_path::set(empty_path.path());
        unsafe {
            std::env::set_var("PTYXIS_VERSION", "50.1");
        }

        let (mode, kitty) = normalize_terminal_mode_for_launch("default".to_string(), true, false);

        assert_eq!(mode, "default");
        assert!(kitty.is_none());
    }

    #[test]
    fn test_launcher_env_strips_ptyxis_identity() {
        let env = get_launcher_env_from(vec![
            ("PTYXIS_PROFILE".into(), "profile-id".into()),
            ("PTYXIS_VERSION".into(), "50.1".into()),
            ("PATH".into(), "/bin".into()),
        ]);

        assert!(!env.contains_key("PTYXIS_PROFILE"));
        assert!(!env.contains_key("PTYXIS_VERSION"));
        assert_eq!(env.get("PATH").map(String::as_str), Some("/bin"));
    }

    #[test]
    fn test_splice_kitten_to_socket_matches_absolute_app_bundle_path() {
        // Regression: when `kitten` isn't on PATH, resolve_terminal_open_argv
        // rewrites argv[0] to kitten's absolute macOS app-bundle path before
        // this splice runs. A literal "kitten" string match would silently
        // skip injecting --to, leaving the launched kitten with no socket
        // and no KITTY_LISTEN_ON (stripped from the child env), causing it to
        // fall back to controlling-tty discovery — which fails outright when
        // the calling process (e.g. an AI tool's sandboxed shell) has none.
        let mut argv = vec![
            "/Applications/kitty.app/Contents/MacOS/kitten".to_string(),
            "@".to_string(),
            "launch".to_string(),
            "--type=window".to_string(),
        ];
        splice_kitten_to_socket(&mut argv, "unix:/tmp/kitty-test");
        assert_eq!(
            argv,
            vec![
                "/Applications/kitty.app/Contents/MacOS/kitten".to_string(),
                "@".to_string(),
                "--to".to_string(),
                "unix:/tmp/kitty-test".to_string(),
                "launch".to_string(),
                "--type=window".to_string(),
            ]
        );
    }

    #[test]
    fn kitty_target_rejects_stale_window_ids() {
        let json = br#"[{"id":10,"tabs":[{"id":10,"windows":[{"id":52}]}]}]"#;
        assert_eq!(kitty_window_exists(json, "52"), Some(true));
        // OS window and tab IDs are separate from the inherited window ID.
        assert_eq!(kitty_window_exists(json, "10"), Some(false));
        assert_eq!(kitty_window_exists(json, "invalid"), None);
        assert_eq!(kitty_window_exists(b"invalid json", "52"), None);
    }

    #[test]
    fn test_splice_kitten_to_socket_bare_name() {
        let mut argv = vec!["kitten".to_string(), "@".to_string(), "ls".to_string()];
        splice_kitten_to_socket(&mut argv, "unix:/tmp/kitty-test");
        assert_eq!(
            argv,
            vec![
                "kitten".to_string(),
                "@".to_string(),
                "--to".to_string(),
                "unix:/tmp/kitty-test".to_string(),
                "ls".to_string(),
            ]
        );
    }

    fn wez_pane(pane: u64, tab: u64, cols: u64, rows: u64) -> String {
        format!(
            r#"{{"pane_id":{pane},"tab_id":{tab},"size":{{"cols":{cols},"rows":{rows},"pixel_width":0,"pixel_height":0}}}}"#
        )
    }

    #[test]
    fn test_attribute_pane_close_kill() {
        use KillResult::*;
        // Pane close took a live process down before the group signal.
        assert_eq!(attribute_pane_close_kill(AlreadyDead, true, true), Sent);
        // Genuinely dead before kill started, pane still lingering.
        assert_eq!(
            attribute_pane_close_kill(AlreadyDead, false, true),
            AlreadyDead
        );
        // No pane closed: nothing to attribute the death to.
        assert_eq!(
            attribute_pane_close_kill(AlreadyDead, true, false),
            AlreadyDead
        );
        assert_eq!(attribute_pane_close_kill(Sent, true, true), Sent);
        assert_eq!(
            attribute_pane_close_kill(PermissionDenied, true, true),
            PermissionDenied
        );
    }

    #[test]
    fn test_pick_wezterm_split_largest_pane_in_launcher_tab() {
        let json = format!(
            "[{},{},{},{}]",
            wez_pane(1, 0, 400, 100), // other tab, biggest overall
            wez_pane(5, 7, 90, 50),
            wez_pane(6, 7, 100, 25),
            wez_pane(8, 7, 100, 25),
        );
        // 90x50 cells is taller than wide in pixels → split below.
        assert_eq!(
            pick_wezterm_split(&json, "6"),
            Some(("5".to_string(), "--bottom"))
        );
        let json = format!("[{}]", wez_pane(5, 7, 200, 50));
        assert_eq!(
            pick_wezterm_split(&json, "5"),
            Some(("5".to_string(), "--right"))
        );
        assert_eq!(pick_wezterm_split(&json, "99"), None);
    }

    #[test]
    fn test_splice_wezterm_target() {
        let base = |sub: &str, extra: &[&str]| -> Vec<String> {
            let mut v = vec!["wezterm", "cli", sub];
            v.extend(extra);
            v.extend(["--", "bash", "s.sh"]);
            v.into_iter().map(String::from).collect()
        };
        let json = format!("[{},{}]", wez_pane(3, 1, 200, 50), wez_pane(4, 1, 50, 50));

        let mut argv = base("split-pane", &[]);
        splice_wezterm_target(&mut argv, "4", || Some(json.clone()));
        assert_eq!(argv, base("split-pane", &["--pane-id", "3", "--right"]));

        // List failure: split the launcher pane.
        let mut argv = base("split-pane", &[]);
        splice_wezterm_target(&mut argv, "4", || None);
        assert_eq!(argv, base("split-pane", &["--pane-id", "4", "--right"]));

        // User direction kept, launcher pinned, no listing.
        let mut argv = base("split-pane", &["--bottom"]);
        splice_wezterm_target(&mut argv, "4", || panic!("should not list"));
        assert_eq!(argv, base("split-pane", &["--pane-id", "4", "--bottom"]));

        let mut argv = base("spawn", &[]);
        splice_wezterm_target(&mut argv, "4", || panic!("should not list"));
        assert_eq!(argv, base("spawn", &["--pane-id", "4"]));

        let mut argv = base("spawn", &["--new-window"]);
        splice_wezterm_target(&mut argv, "4", || None);
        assert_eq!(argv, base("spawn", &["--new-window"]));
    }

    #[test]
    fn test_splice_kitten_to_socket_noop_for_non_kitten() {
        let mut argv = vec!["wezterm".to_string(), "cli".to_string()];
        let before = argv.clone();
        splice_kitten_to_socket(&mut argv, "unix:/tmp/kitty-test");
        assert_eq!(argv, before);
    }

    #[test]
    fn test_splice_kitten_to_socket_noop_when_already_present() {
        let mut argv = vec![
            "kitten".to_string(),
            "@".to_string(),
            "--to".to_string(),
            "unix:/tmp/other".to_string(),
            "ls".to_string(),
        ];
        let before = argv.clone();
        splice_kitten_to_socket(&mut argv, "unix:/tmp/kitty-test");
        assert_eq!(argv, before);
    }

    #[test]
    fn test_resolve_terminal_info_uses_launch_context_preset_when_column_missing() {
        let info = resolve_terminal_info(
            None,
            Some(
                r#"{"terminal_preset_effective":"kitty-tab","pane_id":"pane-1","kitty_listen_on":"unix:/tmp/kitty"}"#,
            ),
        );
        assert_eq!(info.preset_name, "kitty-tab");
        assert_eq!(info.pane_id, "pane-1");
        assert_eq!(info.kitty_listen_on, "unix:/tmp/kitty");
    }

    #[test]
    fn test_resolve_terminal_info_falls_back_for_legacy_kitty_metadata() {
        let info = resolve_terminal_info(
            None,
            Some(r#"{"pane_id":"pane-1","kitty_listen_on":"unix:/tmp/kitty"}"#),
        );
        assert_eq!(info.preset_name, "kitty-split");
        assert_eq!(info.pane_id, "pane-1");
        assert_eq!(info.kitty_listen_on, "unix:/tmp/kitty");
    }

    fn ctx_with_script(script: &str) -> TerminalCommandContext<'_> {
        TerminalCommandContext {
            script,
            ..TerminalCommandContext::default()
        }
    }

    #[test]
    fn test_substitute_open_argv_basic() {
        let out = substitute_open_argv(
            &argv(&["open", "-a", "Terminal", "{script}"]),
            ctx_with_script("/tmp/test.sh"),
        )
        .unwrap();
        assert_eq!(out, vec!["open", "-a", "Terminal", "/tmp/test.sh"]);
    }

    #[test]
    fn test_substitute_open_argv_preserves_windows_path() {
        // A backslashed Windows .ps1 path substituted into a single argv element
        // must survive byte-for-byte (no shell splitting, no escaping).
        let out = substitute_open_argv(
            &argv(&["wt", "--", "powershell", "-File", "{script}"]),
            ctx_with_script(r"C:\Users\x\s.ps1"),
        )
        .unwrap();
        assert_eq!(
            out,
            vec!["wt", "--", "powershell", "-File", r"C:\Users\x\s.ps1"]
        );
    }

    #[test]
    fn test_substitute_open_argv_process_id_element() {
        // `HCOM_PROCESS_ID={process_id}` is one element; the placeholder is
        // replaced inside it without needing quoting.
        let out = substitute_open_argv(
            &argv(&["kitty", "--env", "HCOM_PROCESS_ID={process_id}", "{script}"]),
            TerminalCommandContext {
                script: "/tmp/test.sh",
                process_id: "abc-123",
                ..TerminalCommandContext::default()
            },
        )
        .unwrap();
        assert_eq!(
            out,
            vec!["kitty", "--env", "HCOM_PROCESS_ID=abc-123", "/tmp/test.sh"]
        );
    }

    #[test]
    fn test_rewrite_open_argv_with_app_path_keeps_plain_open_a() {
        // No `--args` tail ⇒ leave `-a Terminal` intact (file-open form).
        let mut v = argv(&["open", "-a", "Terminal", "{script}"]);
        rewrite_open_argv_with_app_path(
            &mut v,
            Path::new("/System/Applications/Utilities/Terminal.app"),
        );
        assert_eq!(v, vec!["open", "-a", "Terminal", "{script}"]);
    }

    #[test]
    fn test_rewrite_open_argv_with_combined_flag() {
        let mut v = argv(&[
            "open",
            "-na",
            "Ghostty.app",
            "--args",
            "-e",
            "bash",
            "{script}",
        ]);
        rewrite_open_argv_with_app_path(&mut v, Path::new("/Applications/Ghostty.app"));
        assert_eq!(
            v,
            vec![
                "open",
                "-n",
                "/Applications/Ghostty.app",
                "--args",
                "-e",
                "bash",
                "{script}"
            ]
        );
    }

    #[test]
    fn test_rewrite_open_argv_with_explicit_args() {
        let mut v = argv(&["open", "-a", "Terminal", "--args", "bash", "{script}"]);
        rewrite_open_argv_with_app_path(
            &mut v,
            Path::new("/System/Applications/Utilities/Terminal.app"),
        );
        assert_eq!(
            v,
            vec![
                "open",
                "/System/Applications/Utilities/Terminal.app",
                "--args",
                "bash",
                "{script}"
            ]
        );
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn test_should_use_command_extension_for_terminal_app() {
        assert!(should_use_command_extension(false, "default"));
        assert!(should_use_command_extension(false, "terminal.app"));
        assert!(!should_use_command_extension(false, "iterm"));
        assert!(!should_use_command_extension(true, "terminal.app"));
    }

    #[test]
    fn test_maybe_append_ai_tool_launch_hint_for_tmux() {
        let message = maybe_append_ai_tool_launch_hint(
            "Terminal launch failed (exit code 1): permission denied".to_string(),
            &["tmux".to_string(), "new-session".to_string()],
            true,
        );
        assert!(message.contains("tmux kill-server"));
        assert!(message.contains("tmux new-session -d -s hcom-external"));
    }

    #[test]
    fn test_maybe_append_ai_tool_launch_hint_for_pane_launchers() {
        for launcher in ["wsh", "osascript", "/usr/bin/osascript"] {
            let message = maybe_append_ai_tool_launch_hint(
                "Failed to spawn terminal process: operation not permitted".to_string(),
                &[launcher.to_string(), "launch".to_string()],
                true,
            );
            assert!(message.contains("managed AI tool session"), "{launcher}");
            assert!(
                message.contains("Rerun it with approval/escalation."),
                "{launcher}"
            );
        }
    }

    #[cfg(not(windows))]
    #[test]
    fn test_opens_own_window_separates_emulators_from_pane_clis() {
        for cmd in [
            &["kitty", "--detach", "bash", "x"][..],
            &[
                "/Applications/WezTerm.app/Contents/MacOS/wezterm",
                "start",
                "--",
                "bash",
            ],
            &["alacritty", "-e", "bash"],
            &["my-term", "{script}"],
        ] {
            assert!(opens_own_window(&argv(cmd)), "{cmd:?}");
        }
        for cmd in [
            &[
                "/Applications/kitty.app/Contents/MacOS/kitten",
                "@",
                "launch",
            ][..],
            &["wezterm", "cli", "spawn", "--", "bash"],
            &["tmux", "split-window"],
            &["open", "-a", "Terminal"],
            &["osascript", "-l", "JavaScript", "ghostty-terminal.js"],
            &["/usr/bin/osascript", "ghostty.applescript"],
        ] {
            assert!(!opens_own_window(&argv(cmd)), "{cmd:?}");
        }
    }

    #[test]
    fn test_maybe_append_ai_tool_launch_hint_skips_non_permission_failures() {
        let message = maybe_append_ai_tool_launch_hint(
            "Terminal launch failed (exit code 1): Unknown flag: --env use --help.".to_string(),
            &["kitty".to_string(), "bash".to_string()],
            true,
        );
        assert!(!message.contains("escalation"));
    }

    #[test]
    fn test_maybe_append_ai_tool_launch_hint_skips_non_terminal_commands() {
        let message = maybe_append_ai_tool_launch_hint(
            "plain failure".to_string(),
            &["bash".to_string()],
            true,
        );
        assert_eq!(message, "plain failure");
    }

    #[test]
    fn test_substitute_open_argv_missing_placeholder() {
        assert!(
            substitute_open_argv(
                &argv(&["open", "-a", "Terminal"]),
                ctx_with_script("/tmp/test.sh")
            )
            .is_err()
        );
    }

    #[test]
    fn test_substitute_open_argv_with_process_id() {
        let out = substitute_open_argv(
            &argv(&["tmux", "split", "-t", "{process_id}", "--", "{script}"]),
            TerminalCommandContext {
                script: "/tmp/test.sh",
                process_id: "abc-123",
                ..TerminalCommandContext::default()
            },
        )
        .unwrap();
        assert_eq!(
            out,
            vec!["tmux", "split", "-t", "abc-123", "--", "/tmp/test.sh"]
        );
    }

    #[test]
    fn test_waveterm_preset_uses_run_separator() {
        let cmd = resolve_terminal_open_argv("waveterm").unwrap();
        let out = substitute_open_argv(
            &cmd,
            TerminalCommandContext {
                script: "/tmp/test.sh",
                process_id: "abc-123",
                ..TerminalCommandContext::default()
            },
        )
        .unwrap();
        assert_eq!(out, vec!["wsh", "run", "-X", "--", "bash", "/tmp/test.sh"]);
    }

    #[test]
    fn test_normalize_waveterm_run_block_stdout() {
        assert_eq!(
            normalize_captured_terminal_id("run block created: block:abc123\n"),
            "block:abc123"
        );
        assert_eq!(normalize_captured_terminal_id("terminal_6"), "terminal_6");
    }

    #[test]
    fn test_normalize_herdr_agent_start_json() {
        let json = r#"{"id":"cli:agent:start","result":{"agent":{"agent_status":"unknown","cwd":"/tmp","focused":false,"name":"hcom-abc123","pane_id":"w123abc-3","revision":0,"tab_id":"w123abc:2","terminal_id":"term_abc","workspace_id":"w123abc"},"argv":["bash","/tmp/script.sh"],"type":"agent_started"}}"#;
        assert_eq!(normalize_captured_terminal_id(json), "w123abc-3");
    }

    #[test]
    fn test_normalize_herdr_error_json_falls_through() {
        // Error JSON from herdr should not match (no result.agent.pane_id)
        let json = r#"{"error":{"code":"server_unavailable","message":"herdr server not running"},"id":"cli:agent:start"}"#;
        assert_eq!(normalize_captured_terminal_id(json), json);
    }

    #[test]
    fn test_normalize_herdr_empty_pane_id() {
        let json = r#"{"id":"cli:agent:start","result":{"agent":{"pane_id":""}}}"#;
        assert_eq!(normalize_captured_terminal_id(json), json);
    }

    #[test]
    fn test_normalize_herdr_tab_create_json() {
        // The default herdr preset launches via `tab create`; the pane id lives
        // at result.root_pane.pane_id.
        let json = r#"{"id":"cli:tab:create","result":{"type":"tab_created","tab":{"tab_id":"w1:2"},"root_pane":{"pane_id":"p_7","terminal_id":"term_x","workspace_id":"w1","tab_id":"w1:2","focused":false}}}"#;
        assert_eq!(normalize_captured_terminal_id(json), "p_7");
    }

    #[test]
    fn test_normalize_herdr_pane_split_json() {
        let json = r#"{"id":"cli:pane:split","result":{"root_pane":{"pane_id":"p_9"}}}"#;
        assert_eq!(normalize_captured_terminal_id(json), "p_9");
    }

    #[test]
    fn test_substitute_herdr_create_argv_uses_instance_name_and_cwd() {
        let template = argv(&[
            "herdr",
            "tab",
            "create",
            "--cwd",
            "{cwd}",
            "--no-focus",
            "--label",
            "{instance_name}",
        ]);
        let out = substitute_herdr_create_argv(
            &template,
            &TerminalCommandContext {
                script: "/tmp/test.sh",
                process_id: "abc-123",
                cwd: "/home/user/project",
                instance_name: "luna",
                tool: "claude",
                pane_title: Some("\u{25c9} luna [claude]"),
            },
        );
        assert_eq!(
            out,
            vec![
                "herdr",
                "tab",
                "create",
                "--cwd",
                "/home/user/project",
                "--no-focus",
                "--label",
                "luna",
            ]
        );
    }

    #[test]
    fn test_herdr_preset_template_uses_stable_instance_name() {
        // The herdr preset opens the pane with `tab create` and a stable
        // `--label {instance_name}` (e.g. `luna`). The runner script is sent
        // separately via `pane run` (handled natively in `launch_terminal`), so
        // the open argv carries no `{script}` slot. The styled status label
        // (`◉ luna [claude]`) is pushed via `pane.rename` from the delivery
        // loop, not baked into the pane label.
        let preset = crate::shared::terminal_presets::get_terminal_preset("herdr").unwrap();
        let open = preset.open.select(false).unwrap();
        assert!(open.contains(&"tab"));
        assert!(open.contains(&"create"));
        assert!(
            !open.contains(&"{script}"),
            "herdr's `tab create` open argv must not carry {{script}} — the \
             runner is sent separately via `pane run`"
        );
        assert!(open.contains(&"{instance_name}"));
        assert!(
            !open.contains(&"{pane_title}"),
            "herdr preset must not use {{pane_title}} as the pane label"
        );
        assert!(open.contains(&"{cwd}"));
        assert!(!open.contains(&"{process_id}"));
        assert_eq!(preset.binary, Some("herdr"));
        // Close must use {pane_id} (stable raw `p_N`), not {id} (public
        // `<ws>-<N>` which herdr renumbers when sibling panes close — a kill
        // batch addressing the public id can land on the wrong pane).
        let close = preset.close.select(false).unwrap();
        assert!(close.contains(&"{pane_id}"));
    }

    #[test]
    fn test_substitute_herdr_open_argv_uses_pane_title() {
        let template = argv(&[
            "herdr",
            "agent",
            "start",
            "{pane_title}",
            "--cwd",
            "{cwd}",
            "--no-focus",
            "--",
            "bash",
            "{script}",
        ]);
        let out = substitute_open_argv(
            &template,
            TerminalCommandContext {
                script: "/tmp/test.sh",
                process_id: "abc-123",
                cwd: "/home/user/project",
                instance_name: "luna",
                tool: "claude",
                pane_title: Some("\u{25c9} luna [claude]"),
            },
        )
        .unwrap();
        assert_eq!(
            out,
            vec![
                "herdr",
                "agent",
                "start",
                "\u{25c9} luna [claude]",
                "--cwd",
                "/home/user/project",
                "--no-focus",
                "--",
                "bash",
                "/tmp/test.sh"
            ]
        );
    }

    #[test]
    fn test_substitute_open_argv_pane_title_falls_back_to_instance_name() {
        let out = substitute_open_argv(
            &argv(&[
                "herdr",
                "agent",
                "start",
                "{pane_title}",
                "--",
                "bash",
                "{script}",
            ]),
            TerminalCommandContext {
                script: "/tmp/test.sh",
                instance_name: "abc-123",
                tool: "codex",
                ..TerminalCommandContext::default()
            },
        )
        .unwrap();
        assert_eq!(
            out,
            vec![
                "herdr",
                "agent",
                "start",
                "abc-123",
                "--",
                "bash",
                "/tmp/test.sh"
            ]
        );
    }

    #[test]
    fn test_substitute_open_argv_cwd_placeholder() {
        let out = substitute_open_argv(
            &argv(&["myterm", "--dir", "{cwd}", "--", "bash", "{script}"]),
            TerminalCommandContext {
                script: "/tmp/test.sh",
                cwd: "/home/user",
                ..TerminalCommandContext::default()
            },
        )
        .unwrap();
        assert_eq!(
            out,
            vec![
                "myterm",
                "--dir",
                "/home/user",
                "--",
                "bash",
                "/tmp/test.sh"
            ]
        );
    }

    #[test]
    fn test_substitute_open_argv_empty_cwd() {
        // Templates without {cwd} should work with empty cwd
        let out = substitute_open_argv(
            &argv(&["open", "-a", "Terminal", "{script}"]),
            ctx_with_script("/tmp/test.sh"),
        )
        .unwrap();
        assert_eq!(out, vec!["open", "-a", "Terminal", "/tmp/test.sh"]);
    }

    #[test]
    fn test_substitute_close_argv_skips_when_pane_id_missing() {
        // Required {pane_id} placeholder but empty value ⇒ None (skip close).
        assert!(
            substitute_close_argv(
                &argv(&["wezterm", "cli", "kill-pane", "--pane-id", "{pane_id}"]),
                42,
                "",
                "proc-1",
                "",
            )
            .is_none()
        );
    }

    #[test]
    fn test_substitute_close_argv_substitutes_pane_id() {
        let out = substitute_close_argv(
            &argv(&["wezterm", "cli", "kill-pane", "--pane-id", "{pane_id}"]),
            42,
            "pane-7",
            "proc-1",
            "",
        )
        .unwrap();
        assert_eq!(
            out,
            vec!["wezterm", "cli", "kill-pane", "--pane-id", "pane-7"]
        );
    }

    #[test]
    fn test_format_close_command_preserves_all_arguments() {
        let command = format_close_command(&[
            "wezterm".to_string(),
            "cli".to_string(),
            "kill-pane".to_string(),
            "--pane-id".to_string(),
            "123".to_string(),
        ]);
        assert_eq!(command, "wezterm cli kill-pane --pane-id 123");
    }

    #[cfg(windows)]
    #[test]
    fn test_format_close_command_quotes_powershell_arguments() {
        let command = format_close_command(&[
            r"C:\Program Files\kitty\kitten.exe".to_string(),
            "@".to_string(),
            "--to".to_string(),
            r"unix:C:\Users\O'Brien\kitty.sock".to_string(),
        ]);
        assert_eq!(
            command,
            r#"'C:\Program Files\kitty\kitten.exe' @ --to 'unix:C:\Users\O''Brien\kitty.sock'"#
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn test_format_close_command_quotes_posix_arguments() {
        let command = format_close_command(&[
            "kitten".to_string(),
            "@".to_string(),
            "--to".to_string(),
            "/tmp/O'Brien kitty.sock".to_string(),
        ]);
        assert_eq!(command, "kitten '@' --to '/tmp/O'\\''Brien kitty.sock'");
    }

    #[test]
    fn test_resolve_terminal_info_reads_herdr_socket_from_env_snapshot() {
        let info = resolve_terminal_info(
            Some("herdr"),
            Some(r#"{"pane_id":"w1:p1","env":{"HERDR_SOCKET_PATH":"/run/herdr/work.sock"}}"#),
        );
        assert_eq!(info.pane_id, "w1:p1");
        assert_eq!(info.herdr_socket_path, "/run/herdr/work.sock");
    }

    #[test]
    fn test_resolve_terminal_info_reads_tmux_from_env_snapshot() {
        let info = resolve_terminal_info(
            Some("tmux-split"),
            Some(r#"{"pane_id":"%1","env":{"TMUX":"/tmp/tmux-1000/other,4242,0"}}"#),
        );
        assert_eq!(info.pane_id, "%1");
        assert_eq!(info.tmux, "/tmp/tmux-1000/other,4242,0");
    }

    #[test]
    fn test_is_tmux_argv() {
        assert!(is_tmux_argv(&["tmux".to_string()]));
        assert!(is_tmux_argv(&["/opt/homebrew/bin/tmux".to_string()]));
        assert!(!is_tmux_argv(&["tmuxinator".to_string()]));
        assert!(!is_tmux_argv(&[]));
    }

    #[test]
    fn test_tmux_pane_on_server_needs_server_pid() {
        // Without the server pid the pane's server can't be confirmed.
        assert!(!tmux_pane_on_server("tmux", "/tmp/tmux-1000/default", "%1"));
        assert!(!tmux_pane_on_server(
            "tmux",
            "/tmp/tmux-1000/default,,0",
            "%1"
        ));
    }

    #[test]
    fn test_is_herdr_argv_matches_bare_name_and_paths() {
        let is = |bin: &str| is_herdr_argv(&[bin.to_string(), "pane".to_string()]);
        assert!(is("herdr"));
        assert!(is("herdr.exe"));
        // Backslashes only separate path components on Windows.
        #[cfg(windows)]
        assert!(is(r"C:\Users\x\.herdr\bin\herdr.exe"));
        assert!(is("/usr/local/bin/herdr"));
        assert!(!is("zellij"));
        assert!(!is("herdr-wrapper"));
        assert!(!is_herdr_argv(&[]));
    }

    #[test]
    fn test_close_retry_command_skips_inline_scripts() {
        let inline = ["osascript", "-e", "first\nsecond", "close", "id"].map(String::from);
        assert_eq!(close_retry_command(&[], &inline), None);

        let plain = ["kitten", "@", "close-window"].map(String::from);
        assert!(close_retry_command(&[], &plain).is_some());
    }

    #[test]
    fn test_format_command_with_env_without_env_is_the_plain_command() {
        let argv = argv(&["herdr", "pane", "close", "w1:p1"]);
        assert_eq!(
            format_command_with_env(&[], &argv),
            "herdr pane close w1:p1"
        );
    }

    #[cfg(windows)]
    #[test]
    fn test_format_command_with_env_sets_powershell_env_first() {
        let command = format_command_with_env(
            &[("HERDR_SOCKET_PATH", r"C:\Users\O'Brien\herdr.sock")],
            &argv(&["herdr", "pane", "close", "w1:p1"]),
        );
        assert_eq!(
            command,
            r"$env:HERDR_SOCKET_PATH='C:\Users\O''Brien\herdr.sock'; herdr pane close w1:p1"
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn test_format_command_with_env_prefixes_posix_assignment() {
        let command = format_command_with_env(
            &[("HERDR_SOCKET_PATH", "/tmp/my herdr.sock")],
            &argv(&["herdr", "pane", "close", "w1:p1"]),
        );
        assert_eq!(
            command,
            "HERDR_SOCKET_PATH='/tmp/my herdr.sock' herdr pane close w1:p1"
        );
    }

    #[test]
    fn test_zellij_close_argv_session_splice() {
        // Reproduce the close_terminal_pane splice: --session <name> after zellij.
        let mut a = substitute_close_argv(
            &argv(&["zellij", "action", "close-pane", "--pane-id", "{pane_id}"]),
            0,
            "6",
            "",
            "",
        )
        .unwrap();
        a.splice(1..1, ["--session".to_string(), "wise-kangaroo".to_string()]);
        assert_eq!(
            a,
            vec![
                "zellij",
                "--session",
                "wise-kangaroo",
                "action",
                "close-pane",
                "--pane-id",
                "6"
            ]
        );
    }

    #[test]
    fn test_kitten_close_argv_to_splice() {
        // Reproduce the close_terminal_pane splice: --to <socket> after `@`.
        let mut a = substitute_close_argv(
            &argv(&["kitten", "@", "close-window", "--match", "id:{pane_id}"]),
            0,
            "13",
            "",
            "",
        )
        .unwrap();
        a.splice(2..2, ["--to".to_string(), "unix:/tmp/kitty".to_string()]);
        assert_eq!(
            a,
            vec![
                "kitten",
                "@",
                "--to",
                "unix:/tmp/kitty",
                "close-window",
                "--match",
                "id:13"
            ]
        );
    }

    #[test]
    fn test_get_available_presets_always_has_default_and_custom() {
        let presets = get_available_presets();
        assert_eq!(presets.first().unwrap().0, "default");
        assert_eq!(presets.last().unwrap().0, "custom");
    }

    #[test]
    fn test_has_node_shebang_with_node_script() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tool.js");
        std::fs::write(&path, "#!/usr/bin/env node\nconsole.log('hi');\n").unwrap();
        assert!(has_node_shebang(path.to_str().unwrap()));
    }

    #[test]
    fn test_has_node_shebang_with_bash_script() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tool.sh");
        std::fs::write(&path, "#!/bin/bash\necho hello\n").unwrap();
        assert!(!has_node_shebang(path.to_str().unwrap()));
    }

    #[cfg(windows)]
    #[test]
    fn windows_codex_npm_launcher_bypasses_cmd_shim() {
        let temp = tempfile::tempdir().unwrap();
        let shim = temp.path().join("codex.cmd");
        let entrypoint = temp.path().join("node_modules/@openai/codex/bin/codex.js");
        std::fs::create_dir_all(entrypoint.parent().unwrap()).unwrap();
        std::fs::write(&shim, "@echo off\r\n").unwrap();
        std::fs::write(&entrypoint, "").unwrap();

        let (launcher, args) =
            resolve_windows_tool_launcher("codex", shim.to_str().unwrap()).unwrap();
        assert!(
            Path::new(&launcher)
                .file_stem()
                .is_some_and(|stem| stem.eq_ignore_ascii_case("node"))
        );
        assert_eq!(args, vec![entrypoint.to_string_lossy().into_owned()]);
        assert!(resolve_windows_tool_launcher("claude", shim.to_str().unwrap()).is_none());
    }

    #[test]
    fn test_has_node_shebang_with_elf_binary() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tool");
        std::fs::write(&path, b"\x7fELF\x02\x01\x01\x00").unwrap();
        assert!(!has_node_shebang(path.to_str().unwrap()));
    }

    #[test]
    fn test_has_node_shebang_nonexistent() {
        assert!(!has_node_shebang("/nonexistent/path/to/tool"));
    }

    #[test]
    fn test_resolve_termux_tool_launcher_codex_wrapper() {
        let resolved = resolve_termux_tool_launcher("codex", TERMUX_CODEX_WRAPPER_PATH);
        if is_native_termux_runtime() && Path::new(TERMUX_CODEX_INNER_WRAPPER_PATH).exists() {
            let (command, args) = resolved.expect("expected termux codex wrapper override");
            assert!(command.ends_with("/sh") || command == "sh");
            assert_eq!(args, vec![TERMUX_CODEX_INNER_WRAPPER_PATH.to_string()]);
        } else {
            assert!(resolved.is_none());
        }
    }

    #[test]
    fn test_resolve_termux_tool_launcher_node_script() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tool");
        std::fs::write(&path, "#!/usr/bin/env node\nconsole.log('ok');\n").unwrap();

        let resolved = resolve_termux_tool_launcher("tool", path.to_str().unwrap());
        if is_native_termux_runtime() {
            let (command, args) = resolved.expect("expected node wrapper on termux");
            assert!(command.ends_with("/node") || command == "node");
            assert_eq!(args, vec![path.to_string_lossy().to_string()]);
        } else {
            assert!(resolved.is_none());
        }
    }

    // Finding 22: the no-`wt` `cmd /c start` branch used to bake literal `"`
    // quotes around `{script}`, which collided with `Command`'s own Windows
    // argv quoting on spaced paths. `{script}` is now bare.
    #[test]
    fn windows_cmd_fallback_leaves_spaced_script_unquoted() {
        let tmpl = windows_default_terminal_template(false);
        let script = r"C:\Users\a b\hcom\s.ps1";
        let out: Vec<String> = tmpl.iter().map(|a| a.replace("{script}", script)).collect();
        assert_eq!(out.last().unwrap(), script);
        assert!(!out.last().unwrap().contains('"'));
        assert_eq!(out[3], "");
    }

    // Finding 19: `hcom status`'s default-terminal display name must track the
    // same has_wt branch as the launch planner, instead of falling through to
    // "unknown" on Windows.
    #[test]
    fn windows_status_name_tracks_launch_planner() {
        assert_eq!(windows_default_terminal_template(true)[0], "wt");
        assert_eq!(
            windows_default_terminal_display_name(true),
            "Windows Terminal"
        );
        assert_eq!(windows_default_terminal_template(false)[0], "cmd");
        assert_eq!(windows_default_terminal_display_name(false), "cmd.exe");
    }

    // B-3+B-4: any bash-family interpreter with a NON-adjacent `{script}` (any
    // flag, or none) can't be rewritten by `shellify_bash_script_pair`, so on
    // Windows it must be rejected instead of silently handing a `.ps1` to bash.
    // Adjacent `<interp> {script}` is rewritten, not flagged.
    #[test]
    fn detects_unsupported_bash_c_script() {
        let v = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        // Non-adjacent {script}, regardless of flag → flagged (returns interp).
        assert_eq!(
            unsupported_bash_script_interp(&v(&["bash", "-c", "{script}"])).as_deref(),
            Some("bash")
        );
        assert!(unsupported_bash_script_interp(&v(&["bash", "-x", "{script}"])).is_some());
        assert!(unsupported_bash_script_interp(&v(&["bash", "-i", "{script}"])).is_some());
        assert!(unsupported_bash_script_interp(&v(&["bash", "-lc", "{script}"])).is_some());
        assert_eq!(
            unsupported_bash_script_interp(&v(&["bash.exe", "-c", "{script}"])).as_deref(),
            Some("bash.exe")
        );
        assert!(unsupported_bash_script_interp(&v(&["/bin/bash", "-c", "{script}"])).is_some());
        // Adjacent bash-family + {script} → rewritten by shellify, not flagged.
        assert!(unsupported_bash_script_interp(&v(&["bash", "{script}"])).is_none());
        assert!(unsupported_bash_script_interp(&v(&["bash.exe", "{script}"])).is_none());
        assert!(unsupported_bash_script_interp(&v(&["/bin/bash", "{script}"])).is_none());
        assert!(
            unsupported_bash_script_interp(&v(&["gnome-terminal", "--", "bash", "{script}"]))
                .is_none()
        );
        // Non-bash command → untouched.
        assert!(unsupported_bash_script_interp(&v(&["mypowershell", "{script}"])).is_none());
    }

    // Finding 25: background and run-here launches must resolve `bash` the
    // same way (PATH match, falling back to `/bin/bash`) so they can't drift.
    #[cfg(unix)]
    #[test]
    fn resolve_bash_command_prefers_path_then_fallback() {
        let r = resolve_bash_command();
        assert!(r.ends_with("bash"));
        match which_bin("bash") {
            Some(p) => assert_eq!(r, p),
            None => assert_eq!(r, "/bin/bash"),
        }
    }

    #[cfg(unix)]
    #[test]
    fn which_fallback_finds_user_bin_installs() {
        let home = tempfile::tempdir().unwrap();
        let install = |parts: &[&str], name: &str| {
            let dir = parts
                .iter()
                .fold(home.path().to_path_buf(), |p, part| p.join(part));
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join(name), "").unwrap();
            dir.join(name).to_string_lossy().to_string()
        };
        assert_eq!(which_in_fallback_dirs(home.path(), "omp"), None);

        // `bun install -g` links into ~/.bun/bin.
        let bun_omp = install(&[".bun", "bin"], "omp");
        assert_eq!(which_in_fallback_dirs(home.path(), "omp"), Some(bun_omp));
        // ~/.local/bin (native installer) wins over the bun link.
        let local_omp = install(&[".local", "bin"], "omp");
        assert_eq!(which_in_fallback_dirs(home.path(), "omp"), Some(local_omp));

        // A tool's own installer dir comes before the shared ones.
        install(&[".local", "bin"], "grok");
        let grok = install(&[".grok", "bin"], "grok");
        assert_eq!(which_in_fallback_dirs(home.path(), "grok"), Some(grok));
        let kimi = install(&[".kimi-code", "bin"], "kimi");
        assert_eq!(which_in_fallback_dirs(home.path(), "kimi"), Some(kimi));
        let pi = install(&[".pi", "agent", "bin"], "pi");
        assert_eq!(which_in_fallback_dirs(home.path(), "pi"), Some(pi));

        // Claude: ~/.local/bin (native installer) wins over legacy ~/.claude/bin.
        install(&[".claude", "bin"], "claude");
        let claude = install(&[".local", "bin"], "claude");
        assert_eq!(which_in_fallback_dirs(home.path(), "claude"), Some(claude));

        // Directories are not binaries.
        std::fs::create_dir_all(home.path().join(".bun").join("bin").join("gemini")).unwrap();
        assert_eq!(which_in_fallback_dirs(home.path(), "gemini"), None);
    }

    // Finding 17: built-in preset platform capability, checked against the
    // real `TERMINAL_PRESETS` table (see src/shared/terminal_presets.rs).
    #[test]
    fn terminal_preset_platform_capability() {
        use crate::config::terminal_preset_supported_on;
        assert!(terminal_preset_supported_on("iterm", "Darwin"));
        assert!(!terminal_preset_supported_on("iterm", "Windows"));
        assert!(terminal_preset_supported_on("wttab", "Windows"));
        assert!(!terminal_preset_supported_on("wttab", "Darwin"));
        assert!(terminal_preset_supported_on("wezterm", "Windows"));
        assert!(terminal_preset_supported_on("ptyxis", "Linux"));
        assert!(!terminal_preset_supported_on("ptyxis", "Darwin"));
        assert!(!terminal_preset_supported_on("nope", "Darwin"));
    }
}
