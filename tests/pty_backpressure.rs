//! Exercise the proxy process with a stalled terminal, rather than only its queue.
#![cfg(unix)]

use nix::fcntl::{FcntlArg, fcntl};
use nix::sys::signal::{Signal, kill};
use nix::unistd::{Pid, dup, pipe};
use std::fs;
use std::io::{Read, Write};
use std::net::{Shutdown, TcpStream};
use std::os::fd::{AsFd, AsRawFd};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

struct ProxyRun {
    child: Child,
    root: tempfile::TempDir,
}

/// Fills the terminal, then says so.
const MUCH_OUTPUT: &str =
    "head -c 524288 /dev/zero; printf final-sentinel; touch \"$HCOM_TEST_DONE\"";

impl ProxyRun {
    fn spawn(script: &str, stdout: Stdio) -> Self {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir(root.path().join(".tmp")).unwrap();
        fs::write(root.path().join(".tmp/pty_debug_on"), "1").unwrap();
        let child = Command::new(env!("CARGO_BIN_EXE_hcom"))
            .args(["pty", "sh", "-c", script])
            // Keep synthetic PTY diagnostics out of the live agents' database.
            .env("HCOM_DIR", root.path())
            .env("HCOM_TEST_DONE", root.path().join("child-done"))
            .env("HCOM_TEST_PID", root.path().join("leftover-pid"))
            .env_remove("HCOM_INSTANCE_NAME")
            .stdin(Stdio::null())
            .stdout(stdout)
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        Self { child, root }
    }

    fn port(&mut self) -> u16 {
        let log = self.root.path().join(format!(
            ".tmp/logs/pty_debug/unknown_{}.log",
            self.child.id()
        ));
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Ok(text) = fs::read_to_string(&log)
                && let Some(port) = text.lines().find_map(|line| {
                    line.strip_prefix("Inject port: ")
                        .and_then(|value| value.parse().ok())
                })
            {
                return port;
            }
            assert!(
                self.child.try_wait().unwrap().is_none(),
                "proxy exited before ready"
            );
            assert!(Instant::now() < deadline, "no injection port");
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn wait_exit(&mut self, limit: Duration) -> std::process::ExitStatus {
        let deadline = Instant::now() + limit;
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status;
            }
            assert!(Instant::now() < deadline, "proxy still runs");
            thread::sleep(Duration::from_millis(10));
        }
    }

    /// Everything the proxy writes to its piped stdout.
    fn read_stdout(&mut self) -> thread::JoinHandle<Vec<u8>> {
        let mut stdout = self.child.stdout.take().unwrap();
        thread::spawn(move || {
            let mut bytes = Vec::new();
            stdout.read_to_end(&mut bytes).unwrap();
            bytes
        })
    }

    fn wait_child_done(&mut self) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !self.root.path().join("child-done").exists() {
            assert!(Instant::now() < deadline, "wrapped child did not finish");
            assert!(self.child.try_wait().unwrap().is_none());
            thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for ProxyRun {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Ok(pid) = fs::read_to_string(self.root.path().join("leftover-pid")) {
            let _ = kill(Pid::from_raw(pid.trim().parse().unwrap()), Signal::SIGKILL);
        }
    }
}

/// The proxy answers. Not with its screen, which takes the token it keeps in
/// the database of the agent it runs, and there is none here.
fn assert_responsive(port: u16) {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    stream.write_all(b"\0SCREEN\n").unwrap();
    stream.shutdown(Shutdown::Write).unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    assert_eq!(response, "error: unauthorized\n");
}

#[test]
fn exited_child_output_survives_slow_terminal_and_screen_queries() {
    let mut proxy = ProxyRun::spawn(MUCH_OUTPUT, Stdio::piped());
    let port = proxy.port();
    proxy.wait_child_done();
    // Exceed the previous 250ms shutdown deadline, keeping stdout unread.
    thread::sleep(Duration::from_millis(600));
    assert!(proxy.child.try_wait().unwrap().is_none());
    assert_responsive(port);

    let reader = proxy.read_stdout();
    assert!(proxy.wait_exit(Duration::from_secs(10)).success());
    let output = reader.join().unwrap();
    assert_eq!(output.len(), 524288 + b"final-sentinel".len());
    assert!(output[..524288].iter().all(|byte| *byte == 0));
    assert_eq!(&output[524288..], b"final-sentinel");
}

#[test]
fn sigkill_cannot_change_launchers_stdout_flags() {
    let (_reader, writer) = pipe().unwrap();
    let original_flags = fcntl(writer.as_fd(), FcntlArg::F_GETFL).unwrap() & libc::O_NONBLOCK;
    let mut proxy = ProxyRun::spawn(MUCH_OUTPUT, Stdio::from(dup(&writer).unwrap()));
    let port = proxy.port();
    proxy.wait_child_done();
    assert_responsive(port);
    assert_eq!(
        fcntl(writer.as_fd(), FcntlArg::F_GETFL).unwrap() & libc::O_NONBLOCK,
        original_flags
    );
    proxy.child.kill().unwrap(); // SIGKILL bypasses every RAII destructor.
    proxy.child.wait().unwrap();
    assert_eq!(
        fcntl(writer.as_fd(), FcntlArg::F_GETFL).unwrap() & libc::O_NONBLOCK,
        original_flags
    );
}

/// Runs a tool that leaves `leftover` behind, holding the terminal, and exits
/// with 7. Returns what reached stdout.
fn output_with_leftover(leftover: &str) -> Vec<u8> {
    let mut proxy = ProxyRun::spawn(
        &format!(
            "head -c 300000 /dev/zero; printf last-words; \
             trap '' HUP; {leftover} & echo $! > \"$HCOM_TEST_PID\"; exit 7"
        ),
        Stdio::piped(),
    );
    let reader = proxy.read_stdout();
    // Well below both the leftover's life and the limit for one that prints.
    assert_eq!(proxy.wait_exit(Duration::from_secs(8)).code(), Some(7));
    reader.join().unwrap()
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|part| part == needle)
}

#[test]
fn proxy_exits_with_its_child_while_a_leftover_process_holds_the_terminal() {
    assert!(output_with_leftover("sleep 60").ends_with(b"last-words"));
}

#[test]
fn a_leftover_process_that_keeps_printing_cannot_hold_the_proxy() {
    assert!(contains(&output_with_leftover("yes"), b"last-words"));
}

#[test]
fn reset_connections_do_not_end_the_session() {
    let mut proxy = ProxyRun::spawn(
        "while [ ! -e \"$HCOM_TEST_DONE\" ]; do sleep 0.1; done; exit 3",
        Stdio::null(),
    );
    let port = proxy.port();
    for payload in [&b""[..], b"text", b"\0SCREEN"] {
        for _ in 0..5 {
            let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
            stream.write_all(payload).unwrap();
            // Closing with a zero linger time sends a reset instead of EOF.
            let linger = libc::linger {
                l_onoff: 1,
                l_linger: 0,
            };
            // SAFETY: a valid socket, and an option value of the size given.
            let set = unsafe {
                libc::setsockopt(
                    stream.as_raw_fd(),
                    libc::SOL_SOCKET,
                    libc::SO_LINGER,
                    (&raw const linger).cast(),
                    size_of_val(&linger) as libc::socklen_t,
                )
            };
            assert_eq!(set, 0);
        }
        assert_responsive(port);
    }
    fs::write(proxy.root.path().join("child-done"), "").unwrap();
    assert_eq!(proxy.wait_exit(Duration::from_secs(10)).code(), Some(3));
}
