//! Which agents `hcom kill` and `hcom stop` pick, checked against real
//! processes. Every process signalled here is one the test started.
#![cfg(unix)]

mod support;

use std::os::unix::process::CommandExt;
use std::process::{Command, ExitStatus};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::time::Duration;

use support::Hcom;

/// A process an agent's row can point at. It leads its own group, because hcom
/// signals whole groups, and is reaped right away: a zombie counts as alive.
struct Proc {
    pid: i64,
    exit: Receiver<ExitStatus>,
    exited: bool,
}

impl Proc {
    fn spawn() -> Self {
        let mut child = Command::new("sleep")
            .arg("60")
            .process_group(0)
            .spawn()
            .expect("spawn sleep");
        let pid = i64::from(child.id());
        let (tx, exit) = channel();
        std::thread::spawn(move || {
            let _ = tx.send(child.wait().expect("reap child"));
        });
        Self {
            pid,
            exit,
            exited: false,
        }
    }

    fn exited_within(&mut self, timeout: Duration) -> bool {
        if !self.exited {
            self.exited = match self.exit.recv_timeout(timeout) {
                Ok(_) => true,
                Err(RecvTimeoutError::Timeout) => false,
                Err(e) => panic!("reaper: {e}"),
            };
        }
        self.exited
    }

    #[track_caller]
    fn assert_killed(&mut self) {
        assert!(
            self.exited_within(Duration::from_secs(5)),
            "process {} should have been killed",
            self.pid
        );
    }

    /// hcom has returned, so any signal it sent has long been delivered.
    #[track_caller]
    fn assert_untouched(&mut self) {
        assert!(
            !self.exited_within(Duration::from_millis(300)),
            "process {} should still run",
            self.pid
        );
    }
}

impl Drop for Proc {
    fn drop(&mut self) {
        if !self.exited_within(Duration::ZERO) {
            support::terminate_process_group(self.pid);
        }
    }
}

fn sql(h: &Hcom, sql: &str, params: &[&dyn rusqlite::ToSql]) {
    let changed = rusqlite::Connection::open(h.hcom_dir.join("hcom.db"))
        .unwrap()
        .execute(sql, params)
        .unwrap();
    assert_eq!(changed, 1, "{sql}");
}

/// A registered agent backed by a live process.
fn agent(h: &Hcom, tag: Option<&str>) -> (String, Proc) {
    let name = h.start();
    let proc = Proc::spawn();
    sql(
        h,
        "UPDATE instances SET pid = ?1, tag = ?2 WHERE name = ?3",
        &[&proc.pid, &tag, &name],
    );
    (name, proc)
}

/// The same, mirrored from another device.
fn remote_agent(h: &Hcom, tag: Option<&str>) -> (String, Proc) {
    let (name, proc) = agent(h, tag);
    sql(
        h,
        "UPDATE instances SET origin_device_id = 'other-device' WHERE name = ?1",
        &[&name],
    );
    (name, proc)
}

fn exists(h: &Hcom, name: &str) -> bool {
    rusqlite::Connection::open(h.hcom_dir.join("hcom.db"))
        .unwrap()
        .query_row(
            "SELECT COUNT(*) FROM instances WHERE name = ?1",
            [name],
            |row| row.get::<_, i64>(0),
        )
        .unwrap()
        == 1
}

#[track_caller]
fn ok(h: &Hcom, args: &[&str]) -> String {
    let (code, stdout, stderr) = h.run(args);
    assert_eq!(code, 0, "hcom {args:?}: {stdout}{stderr}");
    stdout
}

#[track_caller]
fn fails(h: &Hcom, args: &[&str]) -> String {
    let (code, stdout, stderr) = h.run(args);
    assert_eq!(code, 1, "hcom {args:?}: {stdout}{stderr}");
    format!("{stdout}{stderr}")
}

#[test]
fn kill_by_name_ends_only_that_agent() {
    let h = Hcom::new();
    let (luna, mut luna_proc) = agent(&h, None);
    let (nova, mut nova_proc) = agent(&h, None);
    ok(&h, &["kill", &luna]);
    luna_proc.assert_killed();
    nova_proc.assert_untouched();
    assert!(!exists(&h, &luna));
    assert!(exists(&h, &nova));
}

#[test]
fn kill_all_ends_every_local_agent_and_spares_remote_ones() {
    let h = Hcom::new();
    let mut local: Vec<_> = (0..3).map(|_| agent(&h, None)).collect();
    let (remote, mut remote_proc) = remote_agent(&h, None);

    let report: serde_json::Value =
        serde_json::from_str(&ok(&h, &["kill", "all", "--json"])).unwrap();
    assert_eq!(report["ok"], true);
    let mut reported: Vec<_> = report["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["target"].as_str().unwrap().to_string())
        .collect();
    reported.sort();
    let mut expected: Vec<_> = local.iter().map(|(name, _)| name.clone()).collect();
    expected.sort();
    assert_eq!(reported, expected, "{report}");

    for (name, proc) in &mut local {
        proc.assert_killed();
        assert!(!exists(&h, name));
    }
    remote_proc.assert_untouched();
    assert!(exists(&h, &remote));
}

#[test]
fn kill_tag_ends_only_local_agents_with_the_tag() {
    let h = Hcom::new();
    let mut red: Vec<_> = (0..2).map(|_| agent(&h, Some("red"))).collect();
    let (blue, mut blue_proc) = agent(&h, Some("blue"));
    let (remote, mut remote_proc) = remote_agent(&h, Some("red"));

    ok(&h, &["kill", "tag:red"]);
    for (name, proc) in &mut red {
        proc.assert_killed();
        assert!(!exists(&h, name));
    }
    blue_proc.assert_untouched();
    remote_proc.assert_untouched();
    assert!(exists(&h, &blue) && exists(&h, &remote));

    let out = fails(&h, &["kill", "tag:none"]);
    assert!(out.contains("No agents with tag 'none'"), "{out}");
}

#[test]
fn kill_reaches_a_stopped_agents_process_but_not_a_reused_pid() {
    let h = Hcom::new();
    let (luna, mut luna_proc) = agent(&h, None);
    let (nova, mut nova_proc) = agent(&h, None);
    ok(&h, &["stop", &luna, &nova]);
    luna_proc.assert_untouched();
    nova_proc.assert_untouched();

    // As if nova's process had exited and its PID gone to another program.
    let conn = rusqlite::Connection::open(h.hcom_dir.join("hcom.db")).unwrap();
    let changed = conn
        .execute(
            "UPDATE processes SET data = json_set(data, '$.pid_identity', 'some-other-process')
             WHERE pid = ?1 AND json_extract(data, '$.pid_identity') IS NOT NULL",
            [nova_proc.pid],
        )
        .unwrap();
    assert_eq!(changed, 1, "stop should record an identity");
    drop(conn);

    ok(&h, &["kill", "all"]);
    luna_proc.assert_killed();
    nova_proc.assert_untouched();
}

#[test]
fn a_stopped_agents_process_is_still_tracked_after_a_reset() {
    let h = Hcom::new();
    let (luna, mut luna_proc) = agent(&h, None);
    ok(&h, &["reset"]);
    luna_proc.assert_untouched();
    assert!(!exists(&h, &luna));

    ok(&h, &["kill", &luna]);
    luna_proc.assert_killed();
}

/// `unshare` gives hcom a PID namespace of its own, as a sandbox does: the
/// agent's PID means nothing there.
#[cfg(any(target_os = "linux", target_os = "android"))]
#[test]
#[ignore = "needs PID namespaces that an unprivileged user may create"]
fn a_process_stopped_from_another_pid_namespace_can_still_be_killed() {
    let h = Hcom::new();
    let (luna, mut luna_proc) = agent(&h, None);
    let namespace = std::fs::read_link("/proc/self/ns/pid").expect("PID namespaces");
    sql(
        &h,
        "UPDATE instances SET launch_context = json_object('pid_namespace', ?1) WHERE name = ?2",
        &[&namespace.to_str().unwrap(), &luna],
    );

    let output = h
        .external_cmd("unshare")
        .args([
            "--user",
            "--map-root-user",
            "--pid",
            "--fork",
            "--mount-proc",
        ])
        .arg(h.cmd().get_program())
        .args(["stop", &luna])
        .output()
        .expect("run unshare");
    assert!(output.status.success(), "{output:?}");
    luna_proc.assert_untouched();
    assert!(!exists(&h, &luna));

    ok(&h, &["kill", &luna]);
    luna_proc.assert_killed();
}

#[test]
fn stop_tag_disconnects_the_tagged_agents_and_leaves_processes_running() {
    let h = Hcom::new();
    let (red, mut red_proc) = agent(&h, Some("red"));
    let (blue, _blue_proc) = agent(&h, Some("blue"));
    let (remote, _remote_proc) = remote_agent(&h, Some("red"));
    ok(&h, &["stop", "tag:red"]);
    assert!(!exists(&h, &red));
    assert!(exists(&h, &blue) && exists(&h, &remote));
    red_proc.assert_untouched();
}

#[test]
fn stop_with_a_bad_target_stops_nothing() {
    let h = Hcom::new();
    let (a, b) = (h.start(), h.start());
    fails(&h, &["stop", &a, "tag:red"]);
    fails(&h, &["stop", &a, "nosuch"]);
    assert!(exists(&h, &a) && exists(&h, &b));
    ok(&h, &["stop", &a, &b]);
    assert!(!exists(&h, &a) && !exists(&h, &b));
}

#[test]
fn stop_all_inside_an_ai_tool_needs_go() {
    let h = Hcom::new();
    let local = h.start();
    let (remote, _remote_proc) = remote_agent(&h, None);
    let stop_all = |extra: &[&str]| {
        let out = h
            .cmd()
            .env("CLAUDECODE", "1")
            .args(["stop", "all"])
            .args(extra)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        String::from_utf8(out.stdout).unwrap()
    };

    let preview = stop_all(&[]);
    assert!(preview.contains("PREVIEW"), "{preview}");
    assert!(exists(&h, &local));

    stop_all(&["--go"]);
    assert!(!exists(&h, &local));
    assert!(exists(&h, &remote), "remote rows are only mirrors");
}
