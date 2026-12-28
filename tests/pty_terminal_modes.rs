//! The proxy switches off the terminal modes a child left on when it died.
#![cfg(unix)]

use nix::pty::{OpenptyResult, Winsize, openpty};
use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;
use std::fs::File;
use std::io::Read;
use std::os::fd::{AsRawFd, OwnedFd};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

/// `hcom pty sh -c script` with a terminal as stdout, and the bytes reaching it.
fn spawn_proxy(script: &str) -> (Child, mpsc::Receiver<Vec<u8>>, tempfile::TempDir) {
    spawn_proxy_on(openpty(None, None).unwrap(), script)
}

fn spawn_proxy_on(
    pty: OpenptyResult,
    script: &str,
) -> (Child, mpsc::Receiver<Vec<u8>>, tempfile::TempDir) {
    let root = tempfile::tempdir().unwrap();
    let proxy = Command::new(env!("CARGO_BIN_EXE_hcom"))
        .args(["pty", "sh", "-c", script])
        .env("HCOM_DIR", root.path())
        .env_remove("HCOM_INSTANCE_NAME")
        .stdin(Stdio::null())
        .stdout(Stdio::from(pty.slave))
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut master = File::from(pty.master);
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut buf = [0u8; 4096];
        // EIO once the proxy, the slave's last holder, exits.
        while let Ok(n) = master.read(&mut buf) {
            if n == 0 || tx.send(buf[..n].to_vec()).is_err() {
                break;
            }
        }
    });
    (proxy, rx, root)
}

/// Collect output until `done` holds for it; false if the deadline passes or
/// the terminal closes first.
fn read_until(
    rx: &mpsc::Receiver<Vec<u8>>,
    out: &mut Vec<u8>,
    deadline: Instant,
    done: impl Fn(&[u8]) -> bool,
) -> bool {
    while !done(out) {
        let left = deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(left) {
            Ok(chunk) => out.extend_from_slice(&chunk),
            Err(_) => return false,
        }
    }
    true
}

/// Run the script to completion; return everything that reached the terminal.
fn terminal_output(script: &str) -> Vec<u8> {
    let (mut proxy, rx, _root) = spawn_proxy(script);
    let mut out = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(15);
    read_until(&rx, &mut out, deadline, |_| false);
    while proxy.try_wait().unwrap().is_none() {
        assert!(Instant::now() < deadline, "proxy did not exit");
        thread::sleep(Duration::from_millis(20));
    }
    out
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn after<'a>(haystack: &'a [u8], marker: &[u8]) -> &'a [u8] {
    let at = find(haystack, marker)
        .unwrap_or_else(|| panic!("{:?} missing", String::from_utf8_lossy(marker)));
    &haystack[at + marker.len()..]
}

#[test]
fn modes_of_a_killed_child_are_switched_off() {
    let out = terminal_output(
        r"printf '\033[?1049h\033[>1u\033[?1003;1006h\033[?2004hkilled-marker'; kill -9 $$",
    );
    let tail = String::from_utf8_lossy(after(&out, b"killed-marker"));
    assert!(
        tail.contains("\x1b[<1u\x1b[?1049l\x1b[?1003;1006;2004l"),
        "no restore after the child died: {tail:?}"
    );
}

#[test]
fn nothing_is_added_after_a_child_that_cleaned_up() {
    let out = terminal_output(
        r"printf '\033[?1049h\033[>1u\033[?1003;1006h'; printf '\033[?1006;1003l\033[<u\033[?1049lclean-marker'",
    );
    let tail = after(&out, b"clean-marker");
    assert!(
        !tail.windows(3).any(|w| w == b"\x1b[<" || w == b"\x1b[?"),
        "restore written for a clean exit: {:?}",
        String::from_utf8_lossy(tail)
    );
}

#[test]
fn terminated_proxy_restores_without_waiting_for_its_child() {
    // The child ignores the forwarded SIGTERM, so the proxy waits seconds
    // before escalating to SIGKILL. The terminal is fixed right away.
    let (mut proxy, rx, _root) = spawn_proxy(
        r"trap '' TERM; printf '\033[?1049h\033[?1000hready-marker'; while :; do sleep 1; done",
    );
    let mut out = Vec::new();
    let started = read_until(
        &rx,
        &mut out,
        Instant::now() + Duration::from_secs(15),
        |o| find(o, b"ready-marker").is_some(),
    );
    assert!(
        started,
        "child never started: {:?}",
        String::from_utf8_lossy(&out)
    );
    let terminated = Instant::now();
    kill(Pid::from_raw(proxy.id() as i32), Signal::SIGTERM).unwrap();
    let restored = read_until(&rx, &mut out, terminated + Duration::from_secs(10), |o| {
        find(after(o, b"ready-marker"), b"\x1b[?1049l\x1b[?1000l").is_some()
    });
    let waited = terminated.elapsed();
    let _ = proxy.wait();
    assert!(
        restored,
        "no restore: {:?}",
        String::from_utf8_lossy(after(&out, b"ready-marker"))
    );
    assert!(
        waited < Duration::from_secs(3),
        "restore waited {waited:?} for the child to be reaped"
    );
}

#[test]
fn the_last_of_two_quick_resizes_reaches_the_child() {
    let pty = openpty(None, None).unwrap();
    let terminal: OwnedFd = pty.master.try_clone().unwrap();
    let (mut proxy, rx, _root) = spawn_proxy_on(
        pty,
        "echo ready-marker; while :; do stty size; sleep 0.1; done",
    );
    let mut out = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(15);
    assert!(read_until(&rx, &mut out, deadline, |o| {
        find(o, b"ready-marker").is_some()
    }));
    for (rows, cols) in [(30, 100), (40, 120)] {
        let size = Winsize {
            ws_row: rows,
            ws_col: cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        // SAFETY: a valid PTY and the struct this request reads.
        assert_eq!(
            unsafe { libc::ioctl(terminal.as_raw_fd(), libc::TIOCSWINSZ, &size) },
            0
        );
        kill(Pid::from_raw(proxy.id() as i32), Signal::SIGWINCH).unwrap();
        // Long enough to be handled apart, short enough to be spaced out.
        thread::sleep(Duration::from_millis(15));
    }
    let resized = read_until(
        &rx,
        &mut out,
        Instant::now() + Duration::from_secs(5),
        |o| find(o, b"40 120").is_some(),
    );
    proxy.kill().unwrap();
    proxy.wait().unwrap();
    assert!(resized, "{:?}", String::from_utf8_lossy(&out));
}
