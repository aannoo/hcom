//! Wake a Codex thread without typing into its terminal.
//!
//! Typing is the fast path, but it reaches whatever has focus. While a `/btw`
//! side chat is open that can be the side chat, and a draft in the composer
//! must not be typed over. `codex queue` adds the wake to a thread by id.
//! Codex checks for messages queued by another process every 10 s, and holds
//! them after a turn the user interrupted, so this is only for those cases.

use anyhow::{Context, Result};
use std::process::Command;
use std::sync::OnceLock;
use std::time::Duration;

const QUEUE_TIMEOUT: Duration = Duration::from_secs(10);

/// `codex queue` for the server this process's Codex uses.
static COMMAND: OnceLock<(String, Vec<String>)> = OnceLock::new();

/// `prefix` is what the launcher needs before Codex's own arguments.
pub(crate) fn set_command(program: &str, prefix: &[String], tool_args: &[&str]) {
    let mut args = prefix.to_vec();
    args.push("queue".to_string());
    args.extend(remote_args(tool_args));
    let _ = COMMAND.set((program.to_string(), args));
}

/// The options that say which server holds the thread, as `--flag=value`.
fn remote_args(tool_args: &[&str]) -> Vec<String> {
    let mut found = Vec::new();
    let mut args = tool_args.iter().take_while(|arg| **arg != "--");
    while let Some(arg) = args.next() {
        for flag in ["--remote", "--remote-auth-token-env"] {
            if *arg == flag {
                found.extend(args.next().map(|value| format!("{flag}={value}")));
                break;
            }
            if arg.strip_prefix(flag).is_some_and(|v| v.starts_with('=')) {
                found.push(arg.to_string());
            }
        }
    }
    found
}

/// Queue a bare wake on `thread`. The prompt hook replaces it with the unread
/// messages, or blocks it when another wake delivered them first.
pub(crate) fn queue_wake(thread: &str) -> Result<()> {
    let (program, args) = COMMAND.get().context("Codex command unknown")?;
    let mut command = Command::new(program);
    command
        .args(args)
        .args(["--thread", thread, "--message"])
        .arg(super::WAKE_TRIGGER);
    crate::sys::process::run_quietly(command, QUEUE_TIMEOUT)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queue_goes_to_the_server_codex_was_started_with() {
        assert_eq!(
            remote_args(&[
                "resume",
                "--remote",
                "ws://box:1",
                "-m",
                "gpt",
                "--remote-auth-token-env=TOKEN",
                "--",
                "--remote",
            ]),
            ["--remote=ws://box:1", "--remote-auth-token-env=TOKEN"]
        );
        assert!(remote_args(&["-m", "gpt", "--remote-control"]).is_empty());
    }
}
