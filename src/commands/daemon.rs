//! Relay daemon process management.
//!
//! Accessed via `hcom relay daemon [start|stop|restart|status]`.
//! Manages the `hcom relay-worker` background process for MQTT relay.

use std::thread;
use std::time::Duration;

pub(crate) fn daemon_status() -> i32 {
    match crate::relay::worker::relay_worker_pid() {
        Some(pid) => println!("Daemon: running (PID {pid})"),
        None => println!("Daemon not running"),
    }
    0
}

pub(crate) fn daemon_start() -> i32 {
    let was_running = crate::relay::worker::is_relay_worker_running();
    if crate::relay::worker::ensure_worker() {
        let pid = crate::relay::worker::relay_worker_pid();
        let pid_str = pid.map(|p| format!(" (PID {p})")).unwrap_or_default();
        if was_running {
            println!("Daemon already running{pid_str}");
        } else {
            println!("Daemon started{pid_str}");
        }
        0
    } else {
        // ensure_worker may have timed out on readiness — check if process actually started
        if crate::relay::worker::is_relay_worker_running() {
            let pid = crate::relay::worker::relay_worker_pid();
            let pid_str = pid.map(|p| format!(" (PID {p})")).unwrap_or_default();
            println!("Daemon started{pid_str} (notify port not yet ready)");
            0
        } else {
            if crate::sys::process::is_sandboxed() {
                eprintln!(
                    "Failed to start daemon: running inside a sandbox, which the daemon would inherit. Rerun with approval/escalation."
                );
            } else {
                eprintln!("Failed to start daemon (relay disabled or config error)");
            }
            1
        }
    }
}

pub(crate) fn daemon_stop() -> i32 {
    let pid = match crate::relay::worker::relay_worker_pid() {
        Some(p) => p,
        None => {
            println!("Daemon not running");
            return 0;
        }
    };

    // Observed now, so a PID reused while we wait is not force-killed.
    let identity = crate::sys::process::identity(pid);
    crate::sys::process::terminate(pid);
    println!("Requested daemon shutdown (PID {pid})");

    for _ in 0..50 {
        thread::sleep(Duration::from_millis(100));
        if !crate::sys::process::is_same_process(pid, identity.as_deref()) {
            println!("Daemon stopped");
            crate::relay::worker::remove_relay_pid_file();
            return 0;
        }
    }

    println!("Daemon did not exit in time, forcing termination");
    if !crate::sys::process::kill(pid) {
        eprintln!(
            "Force-kill failed (errno {}), PID file retained",
            std::io::Error::last_os_error()
        );
        return 1;
    }
    println!("Daemon killed");
    crate::relay::worker::remove_relay_pid_file();
    0
}

pub fn cmd_daemon(argv: &[String]) -> i32 {
    let subcmd = argv.first().map(|s| s.as_str()).unwrap_or("status");

    match subcmd {
        "status" => daemon_status(),
        "start" => daemon_start(),
        "stop" => daemon_stop(),
        "restart" => {
            daemon_stop();
            thread::sleep(Duration::from_millis(500));
            daemon_start()
        }
        other => crate::commands::help::unknown_subcommand(
            "relay daemon",
            other,
            &["status", "start", "stop", "restart"],
        ),
    }
}
