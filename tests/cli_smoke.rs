//! Hermetic CLI smoke tests: invoke the `hcom` binary in a temp HCOM_DIR and
//! assert exit codes + stdout shape.

mod support;

#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::process::Command;
use std::time::{Duration, Instant};
use support::{Hcom, parse_hcom_marker};

#[cfg(unix)]
#[test]
fn fixture_pins_cargo_target_before_dev_root_reexec() {
    use std::os::unix::fs::PermissionsExt;

    let h = Hcom::new();
    let foreign_root = h.root_path().join("foreign-checkout");
    let foreign_bin = foreign_root.join("target/debug/hcom");
    std::fs::create_dir_all(foreign_bin.parent().unwrap()).unwrap();
    std::fs::write(&foreign_bin, "#!/bin/sh\nprintf 'foreign binary\\n'\n").unwrap();
    std::fs::set_permissions(&foreign_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

    let output = h
        .cmd()
        .env("HCOM_DEV_ROOT", &foreign_root)
        .args(["config", "HCOM_DIR"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        h.hcom_dir.to_string_lossy(),
    );
    let log = std::fs::read_to_string(h.hcom_dir.join(".tmp/logs/hcom.log")).unwrap_or_default();
    assert!(!log.contains("\"event\":\"dev_root_reexec\""), "{log}");
}

#[cfg(unix)]
#[test]
fn pty_defaults_missing_term_and_preserves_explicit_term() {
    let h = Hcom::new();
    for term in [None, Some("xterm-kitty"), Some("dumb"), Some("")] {
        let mut command = h.cmd();
        command.env_remove("TERM");
        if let Some(term) = term {
            command.env("TERM", term);
        }
        let output = command
            .args([
                "pty",
                "sh",
                "-c",
                "printf 'CHILD_TERM=<%s>' \"${TERM-unset}\"",
            ])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "TERM={term:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let expected = format!("CHILD_TERM=<{}>", term.unwrap_or("xterm-256color"));
        assert!(
            String::from_utf8_lossy(&output.stdout).contains(&expected),
            "TERM={term:?}: stdout={:?}",
            String::from_utf8_lossy(&output.stdout)
        );
    }
}

#[cfg(windows)]
#[test]
fn windows_pty_answers_startup_queries_while_waiting_for_terminal_metadata() {
    let h = Hcom::new();
    let name = h.start();
    let process_id = "cpr-startup-metadata";
    let id_dir = h.hcom_dir.join(".tmp/terminal_ids");
    std::fs::create_dir_all(&id_dir).unwrap();
    let id_file = id_dir.join(process_id);
    let log_file = h.hcom_dir.join(".tmp/logs/hcom.log");

    // The terminal ID arrives only once the proxy has answered ConPTY's
    // cursor query. Before the fix, metadata collection finished (and missed
    // this ID) before the reader could answer; slow launches also leaked the
    // expired cursor reply into the child's prompt.
    let terminal = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if std::fs::read_to_string(&log_file)
                .unwrap_or_default()
                .contains("\"event\":\"startup.dsr_answered\"")
            {
                std::fs::write(id_file, "terminal-after-cpr").unwrap();
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        false
    });
    let output = h
        .cmd()
        .env("HCOM_INSTANCE_NAME", &name)
        .env("HCOM_PROCESS_ID", process_id)
        // Ignore pane IDs inherited from the terminal running this test.
        .env("HCOM_LAUNCHED_PRESET", "cpr-test-without-pane")
        .args([
            "pty",
            "codex",
            "--hcom-tool-path",
            "cmd.exe",
            "/d",
            "/c",
            "echo CPR_CHILD_READY",
        ])
        .output()
        .unwrap();
    assert!(terminal.join().unwrap(), "proxy did not answer startup CPR");
    assert!(
        output.status.success(),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("CPR_CHILD_READY"));
    let conn = rusqlite::Connection::open(h.hcom_dir.join("hcom.db")).unwrap();
    let context: String = conn
        .query_row(
            "SELECT launch_context FROM instances WHERE name = ?1",
            [&name],
            |row| row.get(0),
        )
        .unwrap();
    let context: serde_json::Value = serde_json::from_str(&context).unwrap();
    assert_eq!(context["terminal_id"], "terminal-after-cpr");
}

#[test]
fn windows_hook_cleanup_preserves_foreign_hooks_and_stays_in_fixture() {
    let h = Hcom::new();
    for (tool, event, suffix, filename) in [
        (
            "claude",
            "SessionStart",
            "claude-sessionstart",
            "settings.json",
        ),
        (
            "cursor",
            "sessionStart",
            "cursor-sessionstart",
            "hooks.json",
        ),
        ("codex", "SessionStart", "codex-sessionstart", "hooks.json"),
    ] {
        let dir = h.home.join(format!(".{tool}"));
        std::fs::create_dir_all(&dir).unwrap();
        let handlers = serde_json::json!([
            {"type": "command", "command": format!("C:/dev/hcom.exe {suffix}")},
            {"type": "command", "command": "user-hook"},
            {"type": "command", "command": "echo \"hcom cursor-stop\""}
        ]);
        let hooks = if tool == "cursor" {
            serde_json::json!({"hooks": {event: handlers}})
        } else {
            serde_json::json!({"hooks": {event: [{"hooks": handlers}]}})
        };
        let path = dir.join(filename);
        std::fs::write(&path, hooks.to_string()).unwrap();
        let mut command = h.cmd();
        if tool == "codex" {
            command.env("CODEX_HOME", &dir);
        }
        let output = command.args(["hooks", "remove", tool]).output().unwrap();
        assert!(
            output.status.success(),
            "{tool}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let remaining = std::fs::read_to_string(path).unwrap();
        assert!(!remaining.contains("hcom.exe"), "{tool}: {remaining}");
        assert!(remaining.contains("user-hook"), "{tool}: {remaining}");
        assert!(remaining.contains("echo"), "{tool}: {remaining}");
    }

    let outside = tempfile::tempdir().unwrap();
    let sentinel = outside.path().join("hooks.json");
    let original =
        r#"{"hooks":{"SessionStart":[{"hooks":[{"command":"hcom codex-sessionstart"}]}]}}"#;
    std::fs::write(&sentinel, original).unwrap();
    let output = h
        .cmd()
        .env("CODEX_HOME", outside.path())
        .args(["hooks", "remove", "codex"])
        .output()
        .unwrap();
    assert!(output.status.success());
    assert_eq!(std::fs::read_to_string(sentinel).unwrap(), original);
}

#[test]
fn fixture_drop_terminates_registered_process_group() {
    #[cfg(unix)]
    let mut child = Command::new("sh")
        .args(["-c", "exec sleep 60"])
        .process_group(0)
        .spawn()
        .expect("spawn cleanup test process group");
    #[cfg(windows)]
    let mut child = Command::new("powershell")
        .args(["-NoProfile", "-Command", "Start-Sleep -Seconds 60"])
        .spawn()
        .expect("spawn cleanup test process group");
    let pid = i64::from(child.id());

    let h = Hcom::new();
    h.track_cleanup_pid(pid);
    assert!(
        h.process_group_alive(pid),
        "cleanup test process group did not start"
    );

    let reaper = std::thread::spawn(move || child.wait().expect("reap cleanup test process"));
    drop(h);
    let status = reaper.join().expect("cleanup reaper thread");
    assert!(
        !status.success(),
        "fixture cleanup should terminate the registered process"
    );

    let deadline = Instant::now() + Duration::from_secs(7);
    while Instant::now() < deadline && support::process_group_alive(pid) {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        !support::process_group_alive(pid),
        "fixture drop left process group {pid} alive"
    );
}

#[cfg(unix)]
#[test]
fn fixture_drop_terminates_orphan_without_instance_row() {
    let h = Hcom::new();
    // Only the pidfile owns this process; neither instance rows nor explicit
    // fixture cleanup registration can discover it.
    // Reap the descendant on group termination so zombie lifetime does not
    // depend on the host init process. Killing only the shell still leaves it
    // waiting for its live child, which the bounded exit check detects.
    let ready_path = h.root_path().join("orphan-ready");
    let mut child = Command::new("sh")
        .args([
            "-c",
            r#"sleep 60 & descendant=$!; trap 'wait "$descendant"; exit 143' TERM; printf ready > "$1"; wait "$descendant""#,
            "orphan-fixture",
        ])
        .arg(&ready_path)
        .process_group(0)
        .spawn()
        .expect("spawn orphan process group");
    let pid = i64::from(child.id());
    let tmp = h.hcom_dir.join(".tmp");
    std::fs::create_dir_all(&tmp).unwrap();
    std::fs::write(
        tmp.join("launched_pids.json"),
        serde_json::json!({pid.to_string(): {
            "tool": "claude", "names": ["orphan"], "launched_at": 1.0
        }})
        .to_string(),
    )
    .unwrap();
    // Confirm the descendant exists without an unbounded pipe read. Register
    // its group first so fixture cleanup also runs if readiness times out.
    h.eventually("orphan descendant started", Duration::from_secs(3), || {
        Ok(ready_path.exists().then_some(()))
    });
    drop(h);
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        if let Some(status) = child.try_wait().expect("poll orphan") {
            assert!(
                !status.success(),
                "orphan must be terminated by fixture teardown"
            );
            break;
        }
        if Instant::now() >= deadline {
            support::terminate_process_group(pid);
            let _ = child.kill();
            let _ = child.wait();
            panic!("fixture teardown left orphan {pid} alive");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let deadline = Instant::now() + Duration::from_secs(3);
    while support::process_group_alive(pid) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    if support::process_group_alive(pid) {
        support::terminate_process_group(pid);
        panic!("fixture teardown left orphan descendants in group {pid}");
    }
}

#[test]
fn help_prints_and_exits_zero() {
    let h = Hcom::new();
    let (code, stdout, _stderr) = h.run(["--help"]);
    assert_eq!(code, 0, "stdout={stdout}");
    assert!(stdout.contains("hcom"), "stdout={stdout}");
    assert!(
        stdout.contains("Commands:") || stdout.contains("Launch:"),
        "stdout={stdout}"
    );
}

#[test]
fn version_prints_and_exits_zero() {
    let h = Hcom::new();
    let (code, stdout, stderr) = h.run(["--version"]);
    assert_eq!(code, 0, "stderr={stderr}");
    assert_eq!(
        stdout.trim(),
        concat!("hcom ", env!("CARGO_PKG_VERSION")),
        "stderr={stderr}"
    );
}

#[test]
fn status_json_in_fresh_dir() {
    let h = Hcom::new();
    let (code, stdout, _stderr) = h.run(["status", "--json"]);
    assert_eq!(code, 0);
    let v: serde_json::Value =
        serde_json::from_str(&stdout).unwrap_or_else(|e| panic!("status json: {e}\n{stdout}"));
    assert_eq!(v["hcom_dir"].as_str(), Some(h.path().to_str().unwrap()));
    assert_eq!(v["instances"]["total"], 0);
}

#[test]
fn status_clean_logs_displays_path() {
    let h = Hcom::new();
    let (code, stdout, _stderr) = h.run(["status"]);
    assert_eq!(code, 0);
    assert!(stdout.contains("logs:      ✓ ok"));
    let log_path = h.path().join(".tmp/logs/hcom.log");
    assert!(
        stdout.contains(&log_path.display().to_string()),
        "stdout should contain log path: {stdout}"
    );
}

#[test]
fn list_json_empty() {
    let h = Hcom::new();
    let (code, stdout, _stderr) = h.run(["list", "--json"]);
    assert_eq!(code, 0);
    let v: serde_json::Value = serde_json::from_str(&stdout).expect("list json");
    let arr = v.as_array().expect("list returns array");
    assert!(arr.is_empty(), "expected empty list, got {stdout}");
}

#[test]
fn kill_json_reports_every_target() {
    let h = Hcom::new();
    let agent = h.start();
    let (code, _, stderr) = h.run(["stop", &agent]);
    assert_eq!(code, 0, "stop failed: {stderr}");

    let (code, stdout, stderr) = h.run(["kill", &agent, "nosuchagent", "--json"]);
    assert_eq!(
        code, 1,
        "a missing target fails the command: stderr={stderr}"
    );
    let report: serde_json::Value = serde_json::from_str(&stdout).expect("kill --json object");
    assert_eq!(report["ok"], false);
    let results = report["results"].as_array().expect("results array");
    assert_eq!(results.len(), 2, "one outcome per target: {stdout}");
    assert_eq!(results[0]["target"], agent.as_str());
    assert_eq!(results[0]["kind"], "stopped");
    assert_eq!(results[0]["result"], "already_stopped");
    assert_eq!(results[0]["resume"], format!("hcom r {agent}"));
    assert_eq!(results[1]["target"], "nosuchagent");
    assert_eq!(results[1]["result"], "error");
    assert!(results[1]["error"].is_string(), "{stdout}");
}

#[cfg(unix)]
#[test]
fn launch_json_reports_names_for_kill_json() {
    use std::os::unix::fs::PermissionsExt;

    let h = Hcom::new();
    // A stand-in `claude` that answers --version and then idles: enough for
    // hcom to launch, track, and kill it without a real tool.
    let fake_bin = h.root_path().join("fake-bin");
    std::fs::create_dir_all(&fake_bin).expect("create fake bin");
    let fake_claude = fake_bin.join("claude");
    std::fs::write(
        &fake_claude,
        "#!/bin/sh\ncase \"$1\" in --version) echo '2.1.200 (Claude Code)'; exit 0;; esac\nsleep 300\n",
    )
    .expect("write fake claude");
    std::fs::set_permissions(&fake_claude, std::fs::Permissions::from_mode(0o755))
        .expect("chmod fake claude");
    let hcom_bin_dir = std::path::Path::new(env!("CARGO_BIN_EXE_hcom"))
        .parent()
        .expect("hcom bin dir")
        .to_path_buf();
    let path = std::env::join_paths([hcom_bin_dir, fake_bin].into_iter().chain(
        std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()),
    ))
    .expect("join PATH");

    let output = h
        .cmd()
        .args(["1", "claude", "--headless", "--json"])
        .env("PATH", &path)
        .output()
        .expect("run launch");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "stdout={stdout} stderr={stderr}");
    let launch: serde_json::Value =
        serde_json::from_str(stdout.trim()).expect("stdout is exactly one JSON object");
    assert_eq!(launch["action"], "launch");
    assert_eq!(launch["tool"], "claude");
    assert_eq!(launch["launched"], 1);
    assert_eq!(launch["failed"], 0);
    assert!(
        launch["batch_id"].as_str().is_some_and(|b| !b.is_empty()),
        "{launch}"
    );
    let names = launch["names"].as_array().expect("names array");
    assert_eq!(names.len(), 1, "{launch}");
    let name = names[0].as_str().expect("name string");

    let (_, stdout, stderr) = h.run(["kill", name, "--json"]);
    let report: serde_json::Value =
        serde_json::from_str(&stdout).unwrap_or_else(|e| panic!("{e}: {stdout} / {stderr}"));
    let outcome = &report["results"][0];
    assert_eq!(outcome["target"], name, "{report}");
    // Usually still running; a slow host may have already given up waiting
    // for the fake tool to become ready, which stops it first.
    assert!(
        outcome["kind"] == "agent" || outcome["kind"] == "stopped",
        "{report}"
    );
    assert_eq!(outcome["resume"], format!("hcom r {name}"));
}

#[test]
fn events_empty_in_fresh_dir() {
    let h = Hcom::new();
    let (code, stdout, _stderr) = h.run(["events", "--last", "5"]);
    assert_eq!(code, 0);
    assert!(stdout.trim().is_empty(), "expected no events, got {stdout}");
}

#[test]
fn send_without_identity_errors_with_hint() {
    let h = Hcom::new();
    let (code, _stdout, stderr) = h.run(["send", "@nobody", "--", "hi"]);
    assert_ne!(code, 0, "send without identity must fail: stderr={stderr}");
    assert!(
        stderr.contains("identity not found"),
        "expected stable hint, got: {stderr}"
    );
}

#[test]
fn send_to_missing_agent_lists_available() {
    let h = Hcom::new();
    let me = h.start();

    let (code, _stdout, stderr) = h.run(["send", "@nope", "--name", &me, "--", "hi"]);
    assert_ne!(code, 0, "send to nonexistent must fail");
    assert!(
        stderr.contains("@nope") && stderr.contains("Available:"),
        "stderr={stderr}"
    );
}

#[test]
fn send_strips_redundant_trailing_name_from_auto_resolved_sender() {
    let h = Hcom::new();
    let recipient = h.start();
    let process_id = "send-trailing-name-process";

    let mut start = h.cmd();
    start.env("HCOM_PROCESS_ID", process_id).arg("start");
    let start_out = start.output().expect("spawn hcom start");
    let start_stdout = String::from_utf8_lossy(&start_out.stdout);
    let start_stderr = String::from_utf8_lossy(&start_out.stderr);
    assert!(
        start_out.status.success(),
        "stdout={start_stdout} stderr={start_stderr}"
    );
    let sender = parse_hcom_marker(&start_stdout).expect("sender marker");

    let mut send = h.cmd();
    send.env("HCOM_PROCESS_ID", process_id).args([
        "send",
        &format!("@{recipient}"),
        "--",
        "ack",
        "--name",
        &sender,
    ]);
    let send_out = send.output().expect("spawn hcom send");
    let send_stdout = String::from_utf8_lossy(&send_out.stdout);
    let send_stderr = String::from_utf8_lossy(&send_out.stderr);
    assert!(
        send_out.status.success(),
        "stdout={send_stdout} stderr={send_stderr}"
    );

    let (_, events, _) = h.run(["events", "--type", "message", "--last", "1"]);
    assert!(events.contains(r#""text":"ack""#), "events={events}");
    assert!(!events.contains("--name"), "events={events}");
}

#[test]
fn ai_tool_broadcast_to_many_requires_go_preview() {
    let h = Hcom::new();
    let sender = h.start();
    for _ in 0..4 {
        h.start();
    }

    let mut cmd = h.cmd();
    cmd.env("CODEX_SANDBOX", "1").args([
        "send",
        "--name",
        &sender,
        "--",
        "probably meant one person",
    ]);
    let out = cmd.output().expect("spawn hcom send");
    let code = out.status.code().unwrap_or(-1);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_ne!(
        code, 0,
        "send should preview first: stdout={stdout} stderr={stderr}"
    );
    assert!(
        stdout.contains("BROADCAST SEND PREVIEW")
            && stdout.contains("broadcast to 4 agents")
            && stdout.contains("Did you mean to send this to everyone?")
            && stdout.contains("hcom send --go"),
        "stdout={stdout}"
    );

    let (_, events_out, _) = h.run(["events", "--type", "message", "--last", "5"]);
    assert!(
        events_out.trim().is_empty(),
        "preview must not send a message: events={events_out}"
    );

    let mut go_cmd = h.cmd();
    go_cmd.env("CODEX_SANDBOX", "1").args([
        "--go",
        "send",
        "--name",
        &sender,
        "--",
        "confirmed broadcast",
    ]);
    let go_out = go_cmd.output().expect("spawn hcom --go send");
    let go_code = go_out.status.code().unwrap_or(-1);
    let go_stdout = String::from_utf8_lossy(&go_out.stdout);
    let go_stderr = String::from_utf8_lossy(&go_out.stderr);
    assert_eq!(go_code, 0, "stdout={go_stdout} stderr={go_stderr}");
    assert!(
        go_stdout.contains("Sent to:") || go_stdout.contains("Sent to 4 agents"),
        "stdout={go_stdout}"
    );
}

#[test]
fn non_destructive_reset_paths_deliver_pending_messages() {
    let h = Hcom::new();
    let sender = h.start();
    let process_id = "reset-pending-delivery-process";
    let recipient = h.start_with_process_id(process_id);

    let send_message = |text: &str| {
        let (code, stdout, stderr) = h.run([
            "send",
            "--name",
            &sender,
            &format!("@{recipient}"),
            "--",
            text,
        ]);
        assert_eq!(code, 0, "stdout={stdout} stderr={stderr}");
    };

    send_message("pending during reset preview");
    let mut preview = h.cmd();
    preview
        .env("HCOM_PROCESS_ID", process_id)
        .env("CODEX_SANDBOX", "1")
        .arg("reset");
    let output = preview.output().expect("run reset preview");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "stdout={stdout} stderr={stderr}");
    assert!(stdout.contains("RESET PREVIEW"), "stdout={stdout}");
    assert!(
        stdout.contains("pending during reset preview"),
        "stdout={stdout}"
    );

    send_message("pending during reset hooks");
    let mut hooks = h.cmd();
    hooks
        .env("HCOM_PROCESS_ID", process_id)
        .env("CODEX_SANDBOX", "1")
        .args(["--go", "reset", "hooks"]);
    let output = hooks.output().expect("run reset hooks");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "stdout={stdout} stderr={stderr}");
    assert!(
        stdout.contains("pending during reset hooks"),
        "stdout={stdout}"
    );
}

#[test]
fn start_send_events_roundtrip() {
    let h = Hcom::new();
    let sender = h.start();
    let recipient = h.start();
    assert_ne!(sender, recipient, "two starts must assign distinct names");

    let (c, stdout, stderr) = h.run([
        "send",
        &format!("@{recipient}"),
        "--name",
        &sender,
        "--",
        "hello there",
    ]);
    assert_eq!(c, 0, "stderr={stderr} stdout={stdout}");

    let (c4, events_out, _) = h.run(["events", "--last", "10"]);
    assert_eq!(c4, 0);
    let message_lines: Vec<_> = events_out
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .filter(|v| v["type"] == "message")
        .collect();
    assert_eq!(message_lines.len(), 1, "events={events_out}");
    let msg = &message_lines[0];
    assert_eq!(msg["instance"], sender.as_str(), "attribution = sender");
    assert_eq!(msg["data"]["from"], sender.as_str());
    assert_eq!(msg["data"]["text"], "hello there");

    // Recipient/scope contract: the message event only carries from/text, so
    // we check routing via per-instance unread on `list --json`. Recipient
    // must show unread=1, sender unread=0.
    let (c5, list_out, _) = h.run(["list", "--json"]);
    assert_eq!(c5, 0);
    let list: serde_json::Value = serde_json::from_str(&list_out).expect("list json");
    let by_name: std::collections::HashMap<_, _> = list
        .as_array()
        .expect("array")
        .iter()
        .map(|v| {
            (
                v["name"].as_str().unwrap().to_string(),
                v["unread_count"].as_u64().unwrap_or(0),
            )
        })
        .collect();
    assert_eq!(
        by_name.get(&recipient).copied(),
        Some(1),
        "recipient unread; list={list_out}"
    );
    assert_eq!(
        by_name.get(&sender).copied(),
        Some(0),
        "sender unread; list={list_out}"
    );

    let (c6, listen_out, listen_err) =
        h.run(["listen", "--name", &recipient, "--timeout", "1", "--json"]);
    assert_eq!(c6, 0, "listen failed: stderr={listen_err}");
    let delivered: Vec<serde_json::Value> = listen_out
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect();
    assert_eq!(delivered.len(), 1, "listen output={listen_out}");
    assert_eq!(delivered[0]["from"], sender.as_str());
    assert_eq!(delivered[0]["text"], "hello there");
    let event_id = delivered[0]["event_id"].as_i64().expect("event_id");
    assert_eq!(delivered[0]["reply_id"], event_id.to_string());

    let (c7, list_after_listen_out, _) = h.run(["list", "--json"]);
    assert_eq!(c7, 0);
    let list_after_listen: serde_json::Value =
        serde_json::from_str(&list_after_listen_out).expect("list json after listen");
    let after_by_name: std::collections::HashMap<_, _> = list_after_listen
        .as_array()
        .expect("array")
        .iter()
        .map(|v| {
            (
                v["name"].as_str().unwrap().to_string(),
                v["unread_count"].as_u64().unwrap_or(0),
            )
        })
        .collect();
    assert_eq!(
        after_by_name.get(&recipient).copied(),
        Some(0),
        "listen should advance recipient cursor; list={list_after_listen_out}"
    );
}

#[test]
fn send_file_dash_reads_stdin_and_regular_file_still_works() {
    let h = Hcom::new();
    let sender = h.start();
    let target = format!("@{}", h.start());
    let piped = "First line\nSecond line\n";
    let (code, _, stderr) = h.run_with_stdin(
        ["send", "--name", &sender, &target, "--file", "-"],
        piped.as_bytes(),
    );
    assert_eq!(code, 0, "{stderr}");

    let file_text = "From a file\n";
    let file = h.workspace.join("message.txt");
    std::fs::write(&file, file_text).unwrap();
    let (code, _, stderr) = h.run([
        "send",
        "--name",
        &sender,
        &target,
        "--file",
        file.to_str().unwrap(),
    ]);
    assert_eq!(code, 0, "{stderr}");

    let (code, out, stderr) = h.run(["events", "--type", "message", "--from", &sender]);
    assert_eq!(code, 0, "{stderr}");
    let mut delivered: Vec<String> = out
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
        .map(|event| event["data"]["text"].as_str().unwrap().to_owned())
        .collect();
    delivered.sort();
    assert_eq!(delivered, [piped, file_text]);
}

#[test]
fn intent_and_reply_to_roundtrip() {
    // Wiki contract (messaging.md §Intent + event-model.md `msg_intent`/`reply_to_local`):
    // request → ack with --reply-to flattens through `events_v` so threads/replies
    // can be traced. Locks: data.intent on send, and data.reply_to_local resolved
    // from the parent event id.
    let h = Hcom::new();
    let a = h.start();
    let b = h.start();

    let (c, _, e) = h.run([
        "send",
        &format!("@{b}"),
        "--name",
        &a,
        "--intent",
        "request",
        "--",
        "ping",
    ]);
    assert_eq!(c, 0, "request send failed: stderr={e}");

    let (_, req_out, _) = h.run(["events", "--type", "message", "--from", &a, "--last", "5"]);
    let req: serde_json::Value = req_out
        .lines()
        .find_map(|l| serde_json::from_str(l).ok())
        .expect("request event present");
    assert_eq!(req["data"]["intent"], "request");
    let req_id = req["id"].as_i64().expect("event id is i64");

    let (c2, _, e2) = h.run([
        "send",
        &format!("@{a}"),
        "--name",
        &b,
        "--intent",
        "ack",
        "--reply-to",
        &req_id.to_string(),
        "--",
        "pong",
    ]);
    assert_eq!(c2, 0, "ack send failed: stderr={e2}");

    let (_, ack_out, _) = h.run(["events", "--intent", "ack", "--last", "5"]);
    let ack: serde_json::Value = ack_out
        .lines()
        .find_map(|l| serde_json::from_str(l).ok())
        .expect("ack event present");
    assert_eq!(ack["data"]["intent"], "ack");
    assert_eq!(ack["data"]["from"], b.as_str());
    assert_eq!(
        ack["data"]["reply_to_local"].as_i64(),
        Some(req_id),
        "reply_to_local must resolve to request event id; ack={ack}"
    );
}

#[test]
fn remote_reply_to_origin_resolves_imported_event_row() {
    let h = Hcom::new();
    let a = h.start();
    let b = h.start();

    // Direct SQLite access to seed colliding local event and imported remote event
    let conn = rusqlite::Connection::open(h.hcom_dir.join("hcom.db")).expect("open hcom db");

    // Colliding local message at id = 42
    let local_data = serde_json::json!({
        "from": a,
        "text": "colliding local message",
        "intent": "request"
    });
    conn.execute(
        "INSERT INTO events (id, type, instance, timestamp, data) VALUES (42, 'message', ?1, '2026-09-04T00:00:00Z', ?2)",
        rusqlite::params![a, local_data.to_string()],
    )
    .expect("insert colliding local event");

    // Imported relay message at id = 100 with origin 42 and device short BOXE
    let remote_data = serde_json::json!({
        "from": "remote:BOXE",
        "text": "remote request",
        "intent": "request",
        "_relay": {
            "id": 42,
            "short": "BOXE",
            "device": "dev-uuid-boxe"
        }
    });
    conn.execute(
        "INSERT INTO events (id, type, instance, timestamp, data) VALUES (100, 'message', 'remote:BOXE', '2026-09-04T00:00:01Z', ?1)",
        rusqlite::params![remote_data.to_string()],
    )
    .expect("insert remote imported event");

    // Reply using remote token 42:BOXE
    let (c, _, e) = h.run([
        "send",
        &format!("@{a}"),
        "--name",
        &b,
        "--intent",
        "ack",
        "--reply-to",
        "42:BOXE",
        "--",
        "pong",
    ]);
    assert_eq!(c, 0, "ack send with remote reply-to failed: stderr={e}");

    let (_, ack_out, _) = h.run(["events", "--intent", "ack", "--last", "5", "--full"]);
    let ack: serde_json::Value = ack_out
        .lines()
        .find_map(|l| serde_json::from_str(l).ok())
        .expect("ack event present");

    assert_eq!(ack["data"]["intent"], "ack");
    assert_eq!(ack["data"]["reply_to"], "42:BOXE");
    assert_eq!(
        ack["data"]["reply_to_local"].as_i64(),
        Some(100),
        "reply_to_local must resolve to imported event id 100, not colliding local id 42; ack={ack}"
    );
}

#[test]
fn lifecycle_events_emitted_for_start_and_stop() {
    // Wiki contract (agent-lifecycle.md + event-model.md): start emits
    // life.started, stop emits life.stopped — filterable via --action.
    // events table is the lifecycle source of truth (see
    // feedback_events_are_source_of_truth memory).
    let h = Hcom::new();
    let a = h.start();

    let (c, started_out, _) = h.run([
        "events", "--action", "started", "--agent", &a, "--last", "5",
    ]);
    assert_eq!(c, 0);
    let started: Vec<serde_json::Value> = started_out
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect();
    assert_eq!(
        started.len(),
        1,
        "expected 1 life.started for {a}, got: {started_out}"
    );
    assert_eq!(started[0]["instance"], a.as_str());
    assert_eq!(started[0]["data"]["action"], "started");

    let (cs, _, es) = h.run(["stop", &a]);
    assert_eq!(cs, 0, "stop failed: {es}");

    let (_, stopped_out, _) = h.run([
        "events", "--action", "stopped", "--agent", &a, "--last", "5",
    ]);
    let stopped: Vec<serde_json::Value> = stopped_out
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect();
    assert_eq!(
        stopped.len(),
        1,
        "expected 1 life.stopped for {a}, got: {stopped_out}"
    );
    assert_eq!(stopped[0]["data"]["action"], "stopped");
    // Snapshot lives on the event but is streamlined out by default;
    // --full surfaces it. Rebind relies on it (see start_as_reclaims_stopped_identity).
    let (_, full_out, _) = h.run([
        "events", "--action", "stopped", "--agent", &a, "--last", "5", "--full",
    ]);
    let full: serde_json::Value = full_out
        .lines()
        .find_map(|l| serde_json::from_str(l).ok())
        .expect("stopped event under --full");
    assert!(
        full["data"]["snapshot"].is_object(),
        "stop must preserve snapshot for rebind; full={full_out}"
    );
}

#[test]
fn start_as_reclaims_stopped_identity() {
    // Wiki contract (identity.md §--as + hcom-start.md Path B): after stop,
    // `start --as <name>` rebinds the same name (no random reallocation).
    // Distinct from bare `start`, which would draw a fresh name.
    let h = Hcom::new();
    let a = h.start();

    let (cs, _, es) = h.run(["stop", &a]);
    assert_eq!(cs, 0, "stop failed: {es}");

    let (cr, stdout, stderr) = h.run(["start", "--as", &a]);
    assert_eq!(cr, 0, "start --as failed: stderr={stderr}");
    assert!(
        stdout.contains(&format!("[hcom:{a}]")),
        "reclaim marker missing; stdout={stdout}"
    );

    // Reclaimed instance is alive again under the same name.
    // (Reclaim is a quiet rebind: no new life.started event, just a logged
    // rebind.complete. The marker + a re-populated instances row is the
    // observable contract.)
    let (_, names_out, _) = h.run(["list", "--names"]);
    assert!(
        names_out.lines().any(|l| l.trim() == a),
        "list --names missing {a} after reclaim: {names_out}"
    );

    // And the stopped snapshot must still be on record — that's what made
    // the cursor-preserving rebind possible.
    let (_, full_out, _) = h.run([
        "events", "--action", "stopped", "--agent", &a, "--last", "5", "--full",
    ]);
    let snap_present = full_out
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .any(|v| v["data"]["snapshot"].is_object());
    assert!(snap_present, "stopped snapshot missing; full={full_out}");
}

#[test]
fn bigboss_send_bypasses_identity_gate() {
    // Wiki contract (messaging.md §@bigboss + reference_send_bigboss_flag memory):
    // `send -b` is sender-as-bigboss and bypasses the identity gate that
    // normally requires `--name` / a bound session. Sender_kind=external
    // distinguishes the message from instance-to-instance traffic.
    let h = Hcom::new();
    let recipient = h.start();

    // Note: no --name. -b is the sole identity signal.
    let (c, _, stderr) = h.run(["send", "-b", &format!("@{recipient}"), "--", "from above"]);
    assert_eq!(c, 0, "send -b must bypass identity gate; stderr={stderr}");
    assert!(
        !stderr.contains("identity not found"),
        "gate should not fire under -b; stderr={stderr}"
    );

    // --full bypasses streamlining so sender_kind is visible.
    let (_, events_out, _) = h.run([
        "events", "--type", "message", "--from", "bigboss", "--last", "5", "--full",
    ]);
    let msg: serde_json::Value = events_out
        .lines()
        .find_map(|l| serde_json::from_str(l).ok())
        .expect("bigboss message event");
    assert_eq!(msg["data"]["from"], "bigboss");
    assert_eq!(msg["data"]["text"], "from above");
    assert_eq!(
        msg["data"]["sender_kind"], "external",
        "bigboss must record as external sender; msg={msg}"
    );
}

#[test]
fn config_unknown_key_is_rejected() {
    let h = Hcom::new();
    let (code, _stdout, stderr) = h.run(["config", "no_such_key"]);
    assert_eq!(code, 1);
    assert!(
        stderr.contains("Unknown config key 'no_such_key'"),
        "stderr={stderr}"
    );

    // Setting a typo must not write it to config.toml either.
    let (code, _stdout, stderr) = h.run(["config", "timout", "60"]);
    assert_eq!(code, 1);
    assert!(stderr.contains("Did you mean: timeout?"), "stderr={stderr}");
}

#[test]
fn config_known_unset_key_reports_not_set() {
    let h = Hcom::new();
    let (code, stdout, _stderr) = h.run(["config", "hints"]);
    assert_eq!(code, 0);
    assert!(stdout.contains("(not set)"), "stdout={stdout}");
}

#[test]
fn unknown_command_errors() {
    let h = Hcom::new();
    let (code, _stdout, stderr) = h.run(["nonsense-not-a-command"]);
    assert_ne!(code, 0);
    assert!(!stderr.is_empty(), "expected error message on stderr");
}

#[test]
fn antigravity_e2e_hook_dispatch() {
    let h = Hcom::new();
    let transcript = tempfile::NamedTempFile::new().expect("temp transcript");
    let transcript_path = transcript.path().to_string_lossy().to_string();

    // Spawn hcom start with HCOM_PROCESS_ID to register a process binding
    let mut start_cmd = h.cmd();
    start_cmd.arg("start");
    start_cmd.env("HCOM_PROCESS_ID", "pid-agy-123");
    let start_out = start_cmd.output().expect("failed to run hcom start");
    let me = support::parse_hcom_marker(&String::from_utf8_lossy(&start_out.stdout))
        .expect("no [hcom:NAME] marker");
    let conn = rusqlite::Connection::open(h.hcom_dir.join("hcom.db")).expect("open hcom db");
    conn.execute(
        "UPDATE instances SET tool = 'antigravity' WHERE name = ?1",
        [&me],
    )
    .expect("mark fixture as Antigravity");

    // 1. Pipe PreInvocation (session start) to gemini-sessionstart.
    // This will bind the session_id "sess-agy-1" to the active instance.
    let session_start_payload = serde_json::json!({
        "conversationId": "sess-agy-1",
        "transcriptPath": transcript_path,
    });

    use std::io::Write;
    use std::process::Stdio;

    let mut cmd = h.cmd();
    cmd.args(["gemini-sessionstart"]);
    cmd.env("ANTIGRAVITY_AGENT", "1");
    cmd.env("HCOM_PROCESS_ID", "pid-agy-123");
    cmd.stdin(Stdio::piped());
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());

    let mut child = cmd.spawn().expect("failed to spawn hcom sessionstart");
    {
        let mut stdin = child.stdin.take().expect("failed to open stdin");
        stdin
            .write_all(
                serde_json::to_string(&session_start_payload)
                    .unwrap()
                    .as_bytes(),
            )
            .unwrap();
    }
    let out = child
        .wait_with_output()
        .expect("failed to wait sessionstart");
    assert_eq!(
        out.status.code().unwrap_or(-1),
        0,
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let first_stdout = String::from_utf8_lossy(&out.stdout);
    let first: serde_json::Value =
        serde_json::from_str(first_stdout.trim()).expect("first sessionstart json");
    let first_context = first["injectSteps"][0]["systemMessage"]["systemMessage"]
        .as_str()
        .expect("initial Antigravity bootstrap");
    assert!(first_context.contains("[HCOM SESSION]"));
    assert!(first_context.contains(&format!("--name {me}")));

    // Verify session_id binding matches in the DB via hcom list --json
    let (code, stdout, stderr) = h.run(["list", &me, "--json"]);
    assert_eq!(code, 0, "stderr={stderr}");
    let v: serde_json::Value = serde_json::from_str(&stdout).expect("failed to parse list json");
    assert_eq!(v["session_id"].as_str(), Some("sess-agy-1"));

    // Antigravity fires this hook before every model invocation and keeps the
    // injected step, so the bootstrap repeats only once a compaction dropped it.
    let before_model_call = || -> serde_json::Value {
        let mut cmd = h.cmd();
        cmd.args(["gemini-sessionstart"]);
        cmd.env("ANTIGRAVITY_AGENT", "1");
        cmd.env("HCOM_PROCESS_ID", "pid-agy-123");
        cmd.stdin(Stdio::piped());
        cmd.stdout(Stdio::piped());
        cmd.stderr(Stdio::piped());
        let mut child = cmd.spawn().expect("failed to spawn repeated sessionstart");
        child
            .stdin
            .take()
            .expect("failed to open stdin")
            .write_all(session_start_payload.to_string().as_bytes())
            .unwrap();
        let out = child
            .wait_with_output()
            .expect("failed to wait repeated sessionstart");
        assert_eq!(
            out.status.code().unwrap_or(-1),
            0,
            "stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        match stdout.trim() {
            "" => serde_json::Value::Null,
            json => serde_json::from_str(json).expect("repeated sessionstart json"),
        }
    };
    let repeated = before_model_call();
    assert!(repeated["injectSteps"].is_null(), "{repeated}");

    std::fs::write(transcript.path(), "{\"type\":\"CHECKPOINT\"}\n").expect("write checkpoint");
    let compacted = before_model_call();
    let compacted_context = compacted["injectSteps"][0]["systemMessage"]["systemMessage"]
        .as_str()
        .expect("Antigravity bootstrap after compaction");
    assert!(compacted_context.contains("[HCOM SESSION]"));
    assert!(compacted_context.contains(&format!("--name {me}")));

    // 2. Now pipe PreToolUse to gemini-beforetool.
    // Since the session is bound, it should resolve the instance and execute successfully.
    let before_tool_payload = serde_json::json!({
        "conversationId": "sess-agy-1",
        "transcriptPath": transcript_path,
        "toolCall": {
            "name": "run_command",
            "args": { "CommandLine": "echo hello", "Cwd": "/tmp" }
        }
    });

    let mut cmd = h.cmd();
    cmd.args(["gemini-beforetool"]);
    cmd.env("ANTIGRAVITY_AGENT", "1");
    cmd.env("HCOM_PROCESS_ID", "pid-agy-123");
    cmd.stdin(Stdio::piped());
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());

    let mut child = cmd.spawn().expect("failed to spawn hcom beforetool");
    {
        let mut stdin = child.stdin.take().expect("failed to open stdin");
        stdin
            .write_all(
                serde_json::to_string(&before_tool_payload)
                    .unwrap()
                    .as_bytes(),
            )
            .unwrap();
    }
    let out = child.wait_with_output().expect("failed to wait beforetool");
    assert_eq!(
        out.status.code().unwrap_or(-1),
        0,
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let parsed: serde_json::Value = serde_json::from_str(stdout.trim()).expect("beforetool json");
    assert_eq!(parsed, serde_json::json!({ "decision": "allow" }));

    // 3. AfterTool cannot inject context for Antigravity, so it must not ack delivery.
    // Send from bigboss: self-sends are never delivered, so they'd leave nothing pending.
    let (send_code, _, send_stderr) = h.run([
        "send",
        &format!("@{me}"),
        "-b",
        "--intent",
        "request",
        "--",
        "ping",
    ]);
    assert_eq!(send_code, 0, "send stderr={send_stderr}");

    let after_tool_payload = serde_json::json!({
        "conversationId": "sess-agy-1",
        "transcriptPath": transcript_path,
        "toolCall": {
            "name": "run_command",
            "args": { "CommandLine": "echo done", "Cwd": "/tmp" }
        }
    });

    let mut cmd = h.cmd();
    cmd.args(["gemini-aftertool"]);
    cmd.env("ANTIGRAVITY_AGENT", "1");
    cmd.env("HCOM_PROCESS_ID", "pid-agy-123");
    cmd.stdin(Stdio::piped());
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());

    let mut child = cmd.spawn().expect("failed to spawn hcom aftertool");
    {
        let mut stdin = child.stdin.take().expect("failed to open stdin");
        stdin
            .write_all(
                serde_json::to_string(&after_tool_payload)
                    .unwrap()
                    .as_bytes(),
            )
            .unwrap();
    }
    let out = child.wait_with_output().expect("failed to wait aftertool");
    assert_eq!(
        out.status.code().unwrap_or(-1),
        0,
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let after_stdout = String::from_utf8_lossy(&out.stdout);
    let parsed: serde_json::Value =
        serde_json::from_str(after_stdout.trim()).expect("aftertool json");
    assert_eq!(parsed, serde_json::json!({}));
}

/// Pipe a JSON payload to a native cursor hook and return its parsed stdout.
///
/// Cursor hook command names route directly to `Tool::Cursor` (no shared-prefix
/// disambiguation like Antigravity's `ANTIGRAVITY_AGENT`), so the only env the
/// gate check needs is `HCOM_PROCESS_ID` to resolve the bound instance.
fn run_cursor_hook(
    h: &Hcom,
    hook: &str,
    process_id: &str,
    payload: &serde_json::Value,
) -> serde_json::Value {
    use std::io::Write;
    use std::process::Stdio;

    let mut cmd = h.cmd();
    cmd.args([hook]);
    cmd.env("HCOM_PROCESS_ID", process_id);
    cmd.stdin(Stdio::piped());
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());

    let mut child = cmd.spawn().unwrap_or_else(|e| panic!("spawn {hook}: {e}"));
    {
        let mut stdin = child.stdin.take().expect("open stdin");
        stdin
            .write_all(serde_json::to_string(payload).unwrap().as_bytes())
            .unwrap();
    }
    let out = child
        .wait_with_output()
        .unwrap_or_else(|e| panic!("wait {hook}: {e}"));
    assert_eq!(
        out.status.code().unwrap_or(-1),
        0,
        "{hook} stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    serde_json::from_str(stdout.trim())
        .unwrap_or_else(|e| panic!("{hook} json: {e}\nstdout={stdout}"))
}

/// End-to-end cursor-agent native hook lifecycle over JSON-on-stdin.
///
/// Mirrors `antigravity_e2e_hook_dispatch`, but exercises cursor's real payload
/// shape (`conversation_id`/`tool_input`/`tool_output`) and its distinct
/// delivery contract: unlike Antigravity (whose aftertool cannot inject and
/// must return `{}`), cursor's `postToolUse` injects pending messages via
/// `additional_context` and acks delivery.
#[test]
fn cursor_e2e_hook_dispatch() {
    let h = Hcom::new();
    let transcript = tempfile::NamedTempFile::new().expect("temp transcript");
    let transcript_path = transcript.path().to_string_lossy().to_string();
    let pid = "pid-cur-123";
    let session_id = "sess-cur-1";

    // Register a process binding so the hooks can resolve an instance.
    let mut start_cmd = h.cmd();
    start_cmd.arg("start");
    start_cmd.env("HCOM_PROCESS_ID", pid);
    let start_out = start_cmd.output().expect("failed to run hcom start");
    let me = support::parse_hcom_marker(&String::from_utf8_lossy(&start_out.stdout))
        .expect("no [hcom:NAME] marker");

    // 1. sessionStart binds the conversation to the active instance. Cursor reads
    //    the id from `conversation_id` (snake_case, per the docs' common schema)
    //    and the handler always returns an `env` object.
    let session_start = run_cursor_hook(
        &h,
        "cursor-sessionstart",
        pid,
        &serde_json::json!({
            "conversation_id": session_id,
            "transcript_path": transcript_path,
            "workspace_roots": ["/tmp"],
            "is_background_agent": false,
            "composer_mode": "agent",
        }),
    );
    assert!(
        session_start.get("env").is_some(),
        "sessionStart should emit env block: {session_start}"
    );

    // Binding is visible via list --json.
    let (code, stdout, stderr) = h.run(["list", &me, "--json"]);
    assert_eq!(code, 0, "stderr={stderr}");
    let v: serde_json::Value = serde_json::from_str(&stdout).expect("list json");
    assert_eq!(v["session_id"].as_str(), Some(session_id));

    // 2. beforeSubmitPrompt marks the instance active and must not block the
    //    prompt (`continue: true`).
    let before_submit = run_cursor_hook(
        &h,
        "cursor-beforesubmitprompt",
        pid,
        &serde_json::json!({
            "conversation_id": session_id,
            "transcript_path": transcript_path,
            "prompt": "do a thing",
        }),
    );
    assert_eq!(before_submit, serde_json::json!({ "continue": true }));

    let (code, stdout, _) = h.run(["list", &me, "--json"]);
    assert_eq!(code, 0);
    let v: serde_json::Value = serde_json::from_str(&stdout).expect("list json");
    assert_eq!(v["status"].as_str(), Some("active"));

    // 3. preToolUse records tool status and returns an empty object.
    let pre_tool = run_cursor_hook(
        &h,
        "cursor-pretooluse",
        pid,
        &serde_json::json!({
            "conversation_id": session_id,
            "transcript_path": transcript_path,
            "tool_name": "Shell",
            "tool_input": { "command": "echo hello", "working_directory": "/tmp" },
        }),
    );
    assert_eq!(pre_tool, serde_json::json!({}));

    // 4. Queue a message, then postToolUse delivers it via additional_context.
    //    Send from an external sender (bigboss), not `me`: the DB delivery
    //    filter (`should_deliver_to`) drops any message whose `from` equals the
    //    receiver, so a self-addressed send would never be pending and the
    //    postToolUse assertion below would pass vacuously.
    let (send_code, _, send_stderr) = h.run([
        "send",
        "--from",
        "bigboss",
        &format!("@{me}"),
        "--intent",
        "request",
        "--",
        "ping",
    ]);
    assert_eq!(send_code, 0, "send stderr={send_stderr}");

    let post_tool = run_cursor_hook(
        &h,
        "cursor-posttooluse",
        pid,
        &serde_json::json!({
            "conversation_id": session_id,
            "transcript_path": transcript_path,
            "tool_name": "Shell",
            "tool_input": { "command": "echo hello" },
            "tool_output": "{\"exitCode\":0,\"stdout\":\"hello\"}",
        }),
    );
    let injected = post_tool
        .get("additional_context")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_else(|| panic!("postToolUse should inject additional_context: {post_tool}"));
    assert!(
        injected.contains("ping"),
        "delivered context should carry the message text: {injected:?}"
    );
}

/// End-to-end GitHub Copilot CLI native hook lifecycle over JSON-on-stdin.
///
/// Mirrors `cursor_e2e_hook_dispatch` but exercises copilot's real payload shape
/// (`session_id`/`tool_name`/`tool_input`/`tool_result`, Claude-style `command`
/// hooks). Copilot's `SessionStart` returns `additionalContext`/`{}` (no `env`
/// block), `PostToolUse` injects pending messages via `additionalContext` and
/// acks delivery. Reuses `run_cursor_hook` — it is a generic "pipe JSON to a
/// native hook" runner, not cursor-specific.
#[test]
fn copilot_e2e_hook_dispatch() {
    let h = Hcom::new();
    let transcript = tempfile::NamedTempFile::new().expect("temp transcript");
    let transcript_path = transcript.path().to_string_lossy().to_string();
    let pid = "pid-cop-123";
    let session_id = "sess-cop-1";

    // Register a process binding so the hooks can resolve an instance.
    let mut start_cmd = h.cmd();
    start_cmd.arg("start");
    start_cmd.env("HCOM_PROCESS_ID", pid);
    let start_out = start_cmd.output().expect("failed to run hcom start");
    let me = support::parse_hcom_marker(&String::from_utf8_lossy(&start_out.stdout))
        .expect("no [hcom:NAME] marker");

    // 1. SessionStart binds the session to the active instance.
    let _ = run_cursor_hook(
        &h,
        "copilot-sessionstart",
        pid,
        &serde_json::json!({
            "session_id": session_id,
            "transcript_path": transcript_path,
            "cwd": "/tmp",
        }),
    );

    // Binding is visible via list --json.
    let (code, stdout, stderr) = h.run(["list", &me, "--json"]);
    assert_eq!(code, 0, "stderr={stderr}");
    let v: serde_json::Value = serde_json::from_str(&stdout).expect("list json");
    assert_eq!(v["session_id"].as_str(), Some(session_id));

    // 2. UserPromptSubmit marks the instance active and returns an empty object.
    let prompt_submit = run_cursor_hook(
        &h,
        "copilot-userpromptsubmit",
        pid,
        &serde_json::json!({
            "session_id": session_id,
            "transcript_path": transcript_path,
            "prompt": "do a thing",
        }),
    );
    assert_eq!(prompt_submit, serde_json::json!({}));

    let (code, stdout, _) = h.run(["list", &me, "--json"]);
    assert_eq!(code, 0);
    let v: serde_json::Value = serde_json::from_str(&stdout).expect("list json");
    assert_eq!(v["status"].as_str(), Some("active"));

    // 3. PreToolUse records tool status and returns an empty object.
    let pre_tool = run_cursor_hook(
        &h,
        "copilot-pretooluse",
        pid,
        &serde_json::json!({
            "session_id": session_id,
            "transcript_path": transcript_path,
            "tool_name": "bash",
            "tool_input": { "command": "echo hello" },
        }),
    );
    assert_eq!(pre_tool, serde_json::json!({}));

    // 4. Queue a message from an external sender, then PostToolUse delivers it
    //    via additionalContext. (Self-addressed sends are dropped by the DB
    //    delivery filter, so the assertion below would pass vacuously.)
    let (send_code, _, send_stderr) = h.run([
        "send",
        "--from",
        "bigboss",
        &format!("@{me}"),
        "--intent",
        "request",
        "--",
        "ping",
    ]);
    assert_eq!(send_code, 0, "send stderr={send_stderr}");

    let post_tool = run_cursor_hook(
        &h,
        "copilot-posttooluse",
        pid,
        &serde_json::json!({
            "session_id": session_id,
            "transcript_path": transcript_path,
            "tool_name": "bash",
            "tool_input": { "command": "echo hello" },
            "tool_result": { "text_result_for_llm": "hello" },
        }),
    );
    let injected = post_tool
        .get("additionalContext")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_else(|| panic!("PostToolUse should inject additionalContext: {post_tool}"));
    assert!(
        injected.contains("ping"),
        "delivered context should carry the message text: {injected:?}"
    );
}

/// Pipe a Qoder hook payload to `qoder-*` and return its stdout as JSON
/// (`{}` when the hook wrote nothing, as no-op Qoder hooks do).
fn run_qoder_hook(
    h: &Hcom,
    hook: &str,
    process_id: &str,
    payload: &serde_json::Value,
) -> serde_json::Value {
    use std::io::Write;
    use std::process::Stdio;

    let mut cmd = h.cmd();
    cmd.arg(hook);
    cmd.env("HCOM_PROCESS_ID", process_id);
    cmd.stdin(Stdio::piped());
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());
    let mut child = cmd.spawn().unwrap_or_else(|e| panic!("spawn {hook}: {e}"));
    {
        let mut stdin = child.stdin.take().expect("open stdin");
        stdin
            .write_all(serde_json::to_string(payload).unwrap().as_bytes())
            .unwrap();
    }
    let out = child
        .wait_with_output()
        .unwrap_or_else(|e| panic!("wait {hook}: {e}"));
    assert_eq!(
        out.status.code().unwrap_or(-1),
        0,
        "{hook} stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    if stdout.trim().is_empty() {
        return serde_json::json!({});
    }
    serde_json::from_str(stdout.trim())
        .unwrap_or_else(|e| panic!("{hook} json: {e}\nstdout={stdout}"))
}

/// End-to-end Qoder CLI hook lifecycle over JSON-on-stdin, with Qoder's
/// Claude-shaped payloads and `hookSpecificOutput` replies.
#[test]
fn qoder_e2e_hook_dispatch() {
    let h = Hcom::new();
    let pid = "pid-qod-123";
    let session_id = "sess-qod-1";
    let transcript_path = "/home/u/.qoder/projects/p/sess-qod-1.jsonl";

    let mut start_cmd = h.cmd();
    start_cmd.arg("start");
    start_cmd.env("HCOM_PROCESS_ID", pid);
    start_cmd.env("QODER_CLI", "1");
    let start_out = start_cmd.output().expect("failed to run hcom start");
    let me = support::parse_hcom_marker(&String::from_utf8_lossy(&start_out.stdout))
        .expect("no [hcom:NAME] marker");

    // 1. UserPromptSubmit with no prior SessionStart (untrusted folder): binds
    //    lazily and carries the bootstrap.
    let first = run_qoder_hook(
        &h,
        "qoder-userpromptsubmit",
        pid,
        &serde_json::json!({
            "session_id": session_id,
            "transcript_path": transcript_path,
            "cwd": "/tmp",
            "hook_event_name": "UserPromptSubmit",
            "prompt": "do a thing",
        }),
    );
    assert_eq!(
        first["hookSpecificOutput"]["hookEventName"], "UserPromptSubmit",
        "{first}"
    );
    let (code, stdout, stderr) = h.run(["list", &me, "--json"]);
    assert_eq!(code, 0, "stderr={stderr}");
    let v: serde_json::Value = serde_json::from_str(&stdout).expect("list json");
    assert_eq!(v["session_id"].as_str(), Some(session_id));
    assert_eq!(v["status"].as_str(), Some("active"));

    // 2. PreToolUse records tool status and writes nothing.
    let pre = run_qoder_hook(
        &h,
        "qoder-pretooluse",
        pid,
        &serde_json::json!({
            "session_id": session_id,
            "tool_name": "Bash",
            "tool_input": { "command": "echo hello" },
        }),
    );
    assert_eq!(pre, serde_json::json!({}));

    // 3. A queued message is delivered by PostToolUse via additionalContext.
    let (send_code, _, send_stderr) = h.run([
        "send",
        "--from",
        "bigboss",
        &format!("@{me}"),
        "--intent",
        "request",
        "--",
        "ping",
    ]);
    assert_eq!(send_code, 0, "send stderr={send_stderr}");
    let post = run_qoder_hook(
        &h,
        "qoder-posttooluse",
        pid,
        &serde_json::json!({
            "session_id": session_id,
            "tool_name": "Bash",
            "tool_input": { "command": "echo hello" },
            "tool_response": "hello",
        }),
    );
    let injected = post["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap_or_else(|| panic!("PostToolUse should inject additionalContext: {post}"));
    assert!(injected.contains("ping"), "{injected:?}");
    assert_eq!(post["hookSpecificOutput"]["hookEventName"], "PostToolUse");

    // 3b. A failed tool call delivers too, answering under its own event name.
    let (send_code, _, send_stderr) = h.run([
        "send",
        "--from",
        "bigboss",
        &format!("@{me}"),
        "--intent",
        "inform",
        "--",
        "after-failure",
    ]);
    assert_eq!(send_code, 0, "send stderr={send_stderr}");
    let failed = run_qoder_hook(
        &h,
        "qoder-posttoolusefailure",
        pid,
        &serde_json::json!({
            "session_id": session_id,
            "tool_name": "Bash",
            "tool_input": { "command": "false" },
            "error": "Command exited with non-zero status code 1",
        }),
    );
    assert_eq!(
        failed["hookSpecificOutput"]["hookEventName"], "PostToolUseFailure",
        "{failed}"
    );
    assert!(
        failed["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap_or("")
            .contains("after-failure"),
        "{failed}"
    );

    // 4. A message queued during the turn blocks Stop with it as the reason.
    let (send_code, _, send_stderr) = h.run([
        "send",
        "--from",
        "bigboss",
        &format!("@{me}"),
        "--intent",
        "request",
        "--",
        "pong",
    ]);
    assert_eq!(send_code, 0, "send stderr={send_stderr}");
    let stop = run_qoder_hook(
        &h,
        "qoder-stop",
        pid,
        &serde_json::json!({ "session_id": session_id, "stop_hook_active": false }),
    );
    assert_eq!(stop["decision"], "block", "{stop}");
    assert!(stop["reason"].as_str().unwrap_or("").contains("pong"));

    // 5. With nothing pending, Stop goes listening and writes nothing.
    let stop = run_qoder_hook(
        &h,
        "qoder-stop",
        pid,
        &serde_json::json!({ "session_id": session_id, "stop_hook_active": true }),
    );
    assert_eq!(stop, serde_json::json!({}));
    let (_, stdout, _) = h.run(["list", &me, "--json"]);
    let v: serde_json::Value = serde_json::from_str(&stdout).expect("list json");
    assert_eq!(v["status"].as_str(), Some("listening"));

    // 6. SessionEnd for the bound session removes the instance; `clear` does not.
    let _ = run_qoder_hook(
        &h,
        "qoder-sessionend",
        pid,
        &serde_json::json!({ "session_id": session_id, "reason": "clear" }),
    );
    let (code, _, _) = h.run(["list", &me, "--json"]);
    assert_eq!(code, 0, "clear must not end the instance");
    let _ = run_qoder_hook(
        &h,
        "qoder-sessionend",
        pid,
        &serde_json::json!({ "session_id": session_id, "reason": "other" }),
    );
    let (code, _, _) = h.run(["list", &me, "--json"]);
    assert_ne!(
        code, 0,
        "SessionEnd for the bound session ends the instance"
    );
}

/// Pipe argv to a native argv-style hook and return its parsed stdout.
fn run_argv_hook(
    h: &Hcom,
    hook: &str,
    process_id: Option<&str>,
    args: &[&str],
) -> serde_json::Value {
    let mut cmd = h.cmd();
    cmd.arg(hook);
    cmd.args(args);
    if let Some(process_id) = process_id {
        cmd.env("HCOM_PROCESS_ID", process_id);
    }

    let out = cmd.output().unwrap_or_else(|e| panic!("spawn {hook}: {e}"));
    assert_eq!(
        out.status.code().unwrap_or(-1),
        0,
        "{hook} stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    serde_json::from_str(stdout.trim())
        .unwrap_or_else(|e| panic!("{hook} json: {e}\nstdout={stdout}"))
}

/// End-to-end Pi argv hook lifecycle.
///
/// Pi's extension invokes hcom with argv, not JSON stdin. This test mirrors the
/// native hook smoke tests above while staying hermetic: no real Pi process is
/// launched, only a fake process binding plus the `pi-*` hook commands.
#[test]
fn pi_e2e_hook_dispatch() {
    let h = Hcom::new();
    let transcript = tempfile::NamedTempFile::new().expect("temp transcript");
    let transcript_path = transcript.path().to_string_lossy().to_string();
    let pid = "pid-pi-123";
    let session_id = "sess-pi-1";

    // Register a process binding so pi-start can resolve an instance.
    let mut start_cmd = h.cmd();
    start_cmd.arg("start");
    start_cmd.env("HCOM_PROCESS_ID", pid);
    let start_out = start_cmd.output().expect("failed to run hcom start");
    let me = support::parse_hcom_marker(&String::from_utf8_lossy(&start_out.stdout))
        .expect("no [hcom:NAME] marker");

    // 1. pi-start binds the session and returns bootstrap context to the plugin.
    let cwd = h.root.path().to_string_lossy().to_string();
    let start = run_argv_hook(
        &h,
        "pi-start",
        Some(pid),
        &[
            "--session-id",
            session_id,
            "--transcript-path",
            &transcript_path,
            "--cwd",
            &cwd,
        ],
    );
    assert_eq!(start["name"].as_str(), Some(me.as_str()));
    assert_eq!(start["session_id"].as_str(), Some(session_id));
    assert!(
        start["bootstrap"]
            .as_str()
            .is_some_and(|text| text.contains(&format!("--name {me}"))),
        "pi-start should return bootstrap with the agent identity: {start}"
    );

    let (code, stdout, stderr) = h.run(["list", &me, "--json"]);
    assert_eq!(code, 0, "stderr={stderr}");
    let v: serde_json::Value = serde_json::from_str(&stdout).expect("list json");
    assert_eq!(v["tool"].as_str(), Some("pi"));
    assert_eq!(v["session_id"].as_str(), Some(session_id));
    assert_eq!(
        v["transcript_path"].as_str(),
        Some(transcript_path.as_str())
    );
    assert_eq!(v["directory"].as_str(), Some(cwd.as_str()));

    // 2. pi-status marks active/listening transitions.
    let status = run_argv_hook(
        &h,
        "pi-status",
        Some(pid),
        &[
            "--name",
            &me,
            "--status",
            "active",
            "--context",
            "prompt",
            "--detail",
            "working",
        ],
    );
    assert_eq!(status, serde_json::json!({ "ok": true }));
    let (code, stdout, _) = h.run(["list", &me, "--json"]);
    assert_eq!(code, 0);
    let v: serde_json::Value = serde_json::from_str(&stdout).expect("list json");
    assert_eq!(v["status"].as_str(), Some("active"));

    // 3. pi-beforetool records tool status (observation only, never blocks).
    let before_tool = run_argv_hook(
        &h,
        "pi-beforetool",
        Some(pid),
        &[
            "--name",
            &me,
            "--tool",
            "bash",
            "--input-json",
            r#"{"command":"echo hello"}"#,
        ],
    );
    assert_eq!(before_tool, serde_json::json!({ "ok": true }));
    let (code, stdout, _) = h.run(["events", "--agent", &me, "--type", "status", "--last", "5"]);
    assert_eq!(code, 0);
    let tool_status: serde_json::Value = stdout
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .find(|event: &serde_json::Value| event["data"]["context"] == "tool:bash")
        .unwrap_or_else(|| panic!("tool:bash status event missing: {stdout}"));
    assert!(
        tool_status["data"]["detail"]
            .as_str()
            .is_some_and(|detail| detail.contains("echo hello")),
        "tool detail should include bash command: {tool_status}"
    );

    // 4. pi-read exposes pending messages and can ack the cursor.
    let (send_code, _, send_stderr) = h.run([
        "send",
        "--from",
        "bigboss",
        &format!("@{me}"),
        "--intent",
        "request",
        "--",
        "ping",
    ]);
    assert_eq!(send_code, 0, "send stderr={send_stderr}");

    let check = run_argv_hook(&h, "pi-read", Some(pid), &["--name", &me, "--check"]);
    assert_eq!(check, serde_json::json!(true));

    // Another launch (e.g. this one after stop + resume elsewhere) cannot read the inbox.
    let stale = run_argv_hook(&h, "pi-read", Some("pid-stale"), &["--name", &me]);
    assert!(stale.get("error").is_some(), "stale read: {stale}");

    let batch = run_argv_hook(&h, "pi-read", Some(pid), &["--name", &me]);
    assert_eq!(batch["has_more"], false, "pi-read batch: {batch}");
    let ping = batch["messages"]
        .as_array()
        .and_then(|items| items.iter().find(|m| m["message"] == "ping"))
        .unwrap_or_else(|| panic!("pi-read should return pending ping: {batch}"));
    let ping_id = ping["event_id"].as_i64().expect("event_id").to_string();

    let ack = run_argv_hook(
        &h,
        "pi-read",
        Some(pid),
        &["--name", &me, "--ack", "--up-to", &ping_id],
    );
    assert_eq!(ack["acked_to"].to_string(), ping_id);
    let check = run_argv_hook(&h, "pi-read", Some(pid), &["--name", &me, "--check"]);
    assert_eq!(check, serde_json::json!(false));

    // 5. pi-stop finalizes the session.
    let stop = run_argv_hook(
        &h,
        "pi-stop",
        Some(pid),
        &["--name", &me, "--reason", "done"],
    );
    assert_eq!(stop, serde_json::json!({ "ok": true }));
    let (code, stdout, _) = h.run([
        "events", "--agent", &me, "--action", "stopped", "--last", "5",
    ]);
    assert_eq!(code, 0);
    let stopped: serde_json::Value = stdout
        .lines()
        .find_map(|line| serde_json::from_str(line).ok())
        .unwrap_or_else(|| panic!("stopped event missing: {stdout}"));
    assert_eq!(stopped["data"]["action"].as_str(), Some("stopped"));
}

enum UnreadTiming {
    Preexisting,
    ArrivingAfterReadiness,
}

struct ChildGuard {
    child: Option<std::process::Child>,
}

impl ChildGuard {
    fn new(child: std::process::Child) -> Self {
        Self { child: Some(child) }
    }

    fn try_wait(&mut self) -> std::io::Result<Option<std::process::ExitStatus>> {
        self.child.as_mut().unwrap().try_wait()
    }

    /// Wait for the child to exit up to `timeout`. Kills and reaps if the deadline is exceeded.
    /// Captures all stdout and stderr.
    fn wait_bounded(mut self, timeout: Duration) -> (i32, String, String) {
        let deadline = Instant::now() + timeout;
        let mut child = self.child.take().unwrap();
        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    let mut stdout = Vec::new();
                    let mut stderr = Vec::new();
                    if let Some(mut out) = child.stdout.take() {
                        use std::io::Read;
                        let _ = out.read_to_end(&mut stdout);
                    }
                    if let Some(mut err) = child.stderr.take() {
                        use std::io::Read;
                        let _ = err.read_to_end(&mut stderr);
                    }
                    return (
                        status.code().unwrap_or(-1),
                        String::from_utf8_lossy(&stdout).into_owned(),
                        String::from_utf8_lossy(&stderr).into_owned(),
                    );
                }
                Ok(None) if Instant::now() >= deadline => {
                    let _ = child.kill();
                    let _ = child.wait();
                    panic!(
                        "events --wait CLI child process exceeded bounded deadline of {timeout:?}"
                    );
                }
                Ok(None) => std::thread::sleep(Duration::from_millis(10)),
                Err(e) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    panic!("events --wait CLI child try_wait error: {e}");
                }
            }
        }
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn run_events_wait_cli_oracle(timing: UnreadTiming, wait_secs: u64, expected_code: i32) {
    let h = Hcom::new();
    let me = h.start();
    let other = h.start();
    let db_path = h.hcom_dir.join("hcom.db");
    let conn = rusqlite::Connection::open(&db_path).expect("open test db");

    conn.execute("DELETE FROM events", []).unwrap();
    conn.execute(
        "UPDATE instances SET last_event_id = 0 WHERE name IN (?1, ?2)",
        rusqlite::params![me, other],
    )
    .unwrap();

    let mut send_code = None;
    if matches!(timing, UnreadTiming::Preexisting) {
        let (sc, _, _) = h.run(["send", &format!("@{me}"), "--name", &other, "--", "pre"]);
        send_code = Some(sc);
    }

    let initial_cursor: i64 = conn
        .query_row(
            "SELECT last_event_id FROM instances WHERE name = ?1",
            rusqlite::params![me],
            |r| r.get(0),
        )
        .unwrap_or(0);

    let child = h
        .cmd()
        .args([
            "events",
            "--wait",
            &wait_secs.to_string(),
            "--sql",
            "data LIKE '%sol002_target%'",
            "--name",
            &me,
        ])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn events wait");
    let mut child = ChildGuard::new(child);

    let mut endpoint_ready = false;
    if matches!(timing, UnreadTiming::ArrivingAfterReadiness) {
        for _ in 0..100 {
            if let Ok(c) = rusqlite::Connection::open(&db_path)
                && c.query_row(
                    "SELECT 1 FROM notify_endpoints WHERE instance = ?1 AND kind = 'events_wait' LIMIT 1",
                    rusqlite::params![me],
                    |_| Ok(true),
                )
                .unwrap_or(false)
            {
                endpoint_ready = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            endpoint_ready,
            "waiter notify endpoint must be registered before sending arriving message"
        );

        let (sc, _, _) = h.run(["send", &format!("@{me}"), "--name", &other, "--", "arr"]);
        send_code = Some(sc);
    }

    std::thread::sleep(Duration::from_millis(300));
    let mid_wait_cursor: i64 = conn
        .query_row(
            "SELECT last_event_id FROM instances WHERE name = ?1",
            rusqlite::params![me],
            |r| r.get(0),
        )
        .unwrap_or(0);
    let premature_exit = child.try_wait().unwrap_or(None);

    if expected_code == 0
        && premature_exit.is_none()
        && let Ok(c) = rusqlite::Connection::open(&db_path)
    {
        let data = serde_json::json!({"status": "active", "detail": "sol002_target"});
        let _ = c.execute(
            "INSERT INTO events (timestamp, type, instance, data) VALUES (datetime('now'), 'status', ?1, ?2)",
            rusqlite::params![me, serde_json::to_string(&data).unwrap()],
        );
        let port: Option<u16> = c
            .query_row(
                "SELECT port FROM notify_endpoints WHERE instance = ?1 AND kind = 'events_wait'",
                rusqlite::params![me],
                |r| r.get(0),
            )
            .ok();
        if let Some(p) = port {
            let _ = std::net::TcpStream::connect(("127.0.0.1", p));
        }
    }

    let deadline_secs = wait_secs + 2;
    let (code, stdout, stderr) = child.wait_bounded(Duration::from_secs(deadline_secs));

    let preview_pattern = format!("<hcom>{other} → {me}</hcom>");
    let preview_count = stdout.matches(&preview_pattern).count();

    let send_ok = send_code.is_none_or(|c| c == 0);
    let pending = premature_exit.is_none();
    // A timeout may legitimately finish before the mid-wait probe on a busy
    // runner. Its final exit code and unchanged cursor still reject a false
    // match. Success scenarios must remain pending until we insert the match.
    let wait_state_ok = pending
        || (expected_code == 1 && premature_exit.is_some_and(|status| status.code() == Some(1)));
    let oracle_passed = send_ok
        && wait_state_ok
        && mid_wait_cursor == initial_cursor
        && preview_count <= 1
        && code == expected_code;

    assert!(
        oracle_passed,
        "events --wait oracle failed (pending={pending}, premature_exit={premature_exit:?}, mid_cursor={mid_wait_cursor}, initial_cursor={initial_cursor}, preview_count={preview_count}, code={code}, expected_code={expected_code}, endpoint_ready={endpoint_ready}): stdout={stdout} stderr={stderr}"
    );
}

#[test]
fn events_wait_cli_preexisting_unread_times_out_with_one() {
    run_events_wait_cli_oracle(UnreadTiming::Preexisting, 2, 1);
}

#[test]
fn events_wait_cli_arriving_unread_then_matching_status_exits_zero() {
    run_events_wait_cli_oracle(UnreadTiming::ArrivingAfterReadiness, 4, 0);
}

#[test]
fn list_stopped_json_handles_empty_and_populated_results() {
    let h = Hcom::new();

    let (code, stdout, stderr) = h.run(["list", "--stopped", "nosuch", "--json"]);
    assert_eq!(code, 0, "{stderr}");
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&stdout).unwrap(),
        serde_json::json!({"name": "nosuch", "stopped": false}),
    );
    // A script reading one field must not get a sentence.
    for (field, value) in [("stopped", "0\n"), ("directory", "\n")] {
        let (code, stdout, stderr) = h.run(["list", "--stopped", "nosuch", field]);
        assert_eq!((code, stdout.as_str()), (0, value), "{field}: {stderr}");
    }

    let (code, stdout, stderr) = h.run(["list", "--stopped", "--json"]);
    assert_eq!(code, 0, "{stderr}");
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&stdout).unwrap(),
        serde_json::json!([]),
    );

    let name = h.start();
    let latest = h.start();
    let (code, _, stderr) = h.run(["stop", &name]);
    assert_eq!(code, 0, "{stderr}");
    let (code, _, stderr) = h.run(["stop", &latest]);
    assert_eq!(code, 0, "{stderr}");

    let (code, stdout, stderr) = h.run(["list", "--stopped", &name, "--json"]);
    assert_eq!(code, 0, "{stderr}");
    let details: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(details["name"], name);
    assert_eq!(details["stopped"], true);
    assert_eq!(details["tool"], "adhoc");

    let (code, stdout, stderr) = h.run(["list", "--stopped", "--last", "1", "--json"]);
    assert_eq!(code, 0, "{stderr}");
    let rows: Vec<serde_json::Value> = serde_json::from_str(&stdout).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["name"], latest);
    assert_eq!(rows[0]["tool"], "adhoc");
    for field in ["timestamp", "reason", "by", "directory", "tag"] {
        assert!(rows[0][field].is_string(), "{field}: {rows:?}");
    }

    let (code, stdout, stderr) = h.run(["list", "--stopped", "--all", "--json"]);
    assert_eq!(code, 0, "{stderr}");
    let rows: Vec<serde_json::Value> = serde_json::from_str(&stdout).unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["name"], latest);
    assert_eq!(rows[1]["name"], name);

    let (code, stdout, stderr) = h.run(["list", "--stopped", "--last", "1"]);
    assert_eq!(code, 0, "{stderr}");
    assert!(stdout.starts_with("Stopped agents (last 1):"));

    // Back under its old name: the last stop is still shown, but it isn't stopped.
    let (code, _, stderr) = h.run(["start", "--as", &name]);
    assert_eq!(code, 0, "{stderr}");
    let (code, stdout, stderr) = h.run(["list", "--stopped", &name, "--json"]);
    assert_eq!(code, 0, "{stderr}");
    let details: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(details["stopped"], false, "{details}");

    // `/new` keeps the old conversation's row, marked as ended.
    rusqlite::Connection::open(h.hcom_dir.join("hcom.db"))
        .unwrap()
        .execute(
            "UPDATE instances SET status = 'inactive', status_context = 'exit:session_switch'
             WHERE name = ?1",
            [&name],
        )
        .unwrap();
    let (code, stdout, stderr) = h.run(["list", "--stopped", &name, "stopped"]);
    assert_eq!((code, stdout.as_str()), (0, "1\n"), "{stderr}");
}

#[test]
fn commands_on_stopped_agent_explain_when_and_how_to_resume() {
    let h = Hcom::new();
    let me = h.start();
    let gone = h.start();
    let (cs, _, es) = h.run(["stop", &gone]);
    assert_eq!(cs, 0, "stop failed: {es}");

    // kill/stop of an already-stopped agent is a no-op success, not "not found".
    for cmd in ["kill", "stop"] {
        let (code, stdout, stderr) = h.run([cmd, &gone]);
        assert_eq!(code, 0, "{cmd}: stdout={stdout} stderr={stderr}");
        assert!(
            stdout.contains(&format!("'{gone}' stopped ")),
            "{cmd}: stdout={stdout}"
        );
        assert!(
            stdout.contains(&format!("hcom r {gone}")),
            "{cmd}: stdout={stdout}"
        );
    }

    for args in [vec!["list", gone.as_str()], vec!["term", gone.as_str()]] {
        let (code, _stdout, stderr) = h.run(args.clone());
        assert_eq!(code, 1, "{args:?}");
        assert!(
            stderr.contains(&format!("'{gone}' stopped ")),
            "{args:?}: stderr={stderr}"
        );
    }

    let (code, _stdout, stderr) = h.run(["send", &format!("@{gone}"), "--name", &me, "--", "hi"]);
    assert_eq!(code, 1);
    assert!(
        stderr.contains(&format!("@{gone} stopped")) && stderr.contains(&format!("hcom r {gone}")),
        "stderr={stderr}"
    );
}

#[test]
fn unknown_agent_gets_typo_suggestion() {
    let h = Hcom::new();
    let me = h.start();
    let typo: String = {
        let mut c: Vec<char> = me.chars().collect();
        c.swap(1, 2);
        c.into_iter().collect()
    };
    if typo == me {
        return; // name with repeated letters; swap is a no-op
    }
    let (code, _stdout, stderr) = h.run(["kill", &typo]);
    assert_eq!(code, 1);
    assert!(
        stderr.contains(&format!("No agent named '{typo}'"))
            && stderr.contains(&format!("Did you mean: {me}?")),
        "stderr={stderr}"
    );
}

#[test]
fn send_rejects_ambiguous_bare_word_and_self_target() {
    let h = Hcom::new();
    let me = h.start();
    let other = h.start();

    // A lone word without '@' or '--' must not silently broadcast.
    let (code, _stdout, stderr) = h.run(["send", &other, "--name", &me]);
    assert_eq!(code, 1);
    assert!(
        stderr.contains(&format!("Did you mean @{other}?")),
        "stderr={stderr}"
    );

    let (code, _stdout, stderr) = h.run(["send", "hello", "--name", &me]);
    assert_eq!(code, 1);
    assert!(stderr.contains("hcom send -- hello"), "stderr={stderr}");

    let (code, _stdout, stderr) = h.run(["send", &format!("@{me}"), "--name", &me, "--", "x"]);
    assert_eq!(code, 1);
    assert!(stderr.contains("is you"), "stderr={stderr}");

    // bigboss:DEVICE routes to bigboss, so it is also a self-only target.
    let (code, _stdout, stderr) = h.run(["send", "-b", "@bigboss:ABCD", "--", "x"]);
    assert_eq!(code, 1);
    assert!(stderr.contains("is you"), "stderr={stderr}");
}

#[test]
fn unknown_command_and_tool_suggest_corrections() {
    let h = Hcom::new();
    let (code, _stdout, stderr) = h.run(["lst"]);
    assert_eq!(code, 1);
    assert!(stderr.contains("Did you mean: list?"), "stderr={stderr}");

    let (code, _stdout, stderr) = h.run(["1", "claud"]);
    assert_eq!(code, 1);
    assert!(
        stderr.contains("Unknown tool 'claud'") && stderr.contains("Did you mean: claude?"),
        "stderr={stderr}"
    );
}

#[test]
fn send_warns_when_name_disagrees_with_the_shell_identity() {
    let h = Hcom::new();
    let sender = h.start_with_process_id("pid-sender");
    let other = h.start_with_process_id("pid-other");

    // pid-sender's shell is bound to `sender`, but it sends under `other` —
    // exactly the shape of an identity that drifted after a rebind or recovery.
    let (code, stdout, stderr) =
        h.run_as_process("pid-sender", ["send", "--name", &other, "--", "hi"]);
    assert_eq!(code, 0, "stdout={stdout} stderr={stderr}");
    assert!(
        stderr.contains(&sender) && stderr.contains(&other),
        "expected a drift warning naming both identities, got stderr={stderr}"
    );
}

#[test]
fn send_is_quiet_when_name_matches_the_shell_identity() {
    let h = Hcom::new();
    let sender = h.start_with_process_id("pid-sender");

    let (code, stdout, stderr) =
        h.run_as_process("pid-sender", ["send", "--name", &sender, "--", "hi"]);
    assert_eq!(code, 0, "stdout={stdout} stderr={stderr}");
    assert!(
        !stderr.contains("warning"),
        "a matching --name must not warn, got stderr={stderr}"
    );
}

#[test]
fn send_with_from_skips_the_name_drift_warning() {
    let h = Hcom::new();
    let _sender = h.start_with_process_id("pid-sender");
    let other = h.start_with_process_id("pid-other");

    // With --from the sender is the external name, so --name disagreeing with
    // the shell's binding says nothing about who is sending.
    let (code, stdout, stderr) = h.run_as_process(
        "pid-sender",
        ["send", "--name", &other, "--from", "bigboss", "--", "hi"],
    );
    assert_eq!(code, 0, "stdout={stdout} stderr={stderr}");
    assert!(
        !stderr.contains("warning"),
        "--from must suppress the drift warning, got stderr={stderr}"
    );
}

#[test]
fn from_in_message_text_does_not_suppress_the_name_drift_warning() {
    let h = Hcom::new();
    let sender = h.start_with_process_id("pid-sender");
    let other = h.start_with_process_id("pid-other");

    let (code, stdout, stderr) = h.run_as_process(
        "pid-sender",
        ["send", "--name", &other, "--", "use", "--from", "x"],
    );
    assert_eq!(code, 0, "stdout={stdout} stderr={stderr}");
    assert!(
        stderr.contains(&sender) && stderr.contains(&other),
        "--from after -- is message text, got stderr={stderr}"
    );
}

#[test]
fn send_with_attached_from_skips_the_name_drift_warning() {
    let h = Hcom::new();
    let _sender = h.start_with_process_id("pid-sender");
    let other = h.start_with_process_id("pid-other");

    let (code, stdout, stderr) = h.run_as_process(
        "pid-sender",
        ["send", "--name", &other, "--from=bigboss", "--", "hi"],
    );
    assert_eq!(code, 0, "stdout={stdout} stderr={stderr}");
    assert!(
        !stderr.contains("warning"),
        "--from=NAME must suppress the drift warning, got stderr={stderr}"
    );
}

#[test]
fn run_help_and_docs_flags_preserve_script_help() {
    let h = Hcom::new();
    let caller = h.start();
    for args in [
        vec!["run", "--help"],
        vec!["run", "-h", "--name", &caller],
        vec!["run", "docs", "--help", "--name", &caller],
    ] {
        let (code, stdout, stderr) = h.run(&args);
        assert_eq!(code, 0, "{args:?}: {stderr}");
        assert!(stdout.contains("hcom run <name>"), "{stdout}");
        assert!(!stdout.contains("# Creating Custom Scripts"), "{stdout}");
    }
    let (code, stdout, stderr) = h.run(["run", "debate", "--help", "--name", &caller]);
    assert_eq!(code, 0, "{stderr}");
    assert!(
        stdout.contains("Usage: hcom run debate [OPTIONS] TOPIC"),
        "{stdout}"
    );
    let (code, stdout, stderr) = h.run(["run", "docs", "--scripts", "--name", &caller]);
    assert_eq!(code, 0, "{stderr}");
    assert!(stdout.contains("# Creating Custom Scripts"), "{stdout}");
    assert!(!stdout.contains("# CLI Reference"), "{stdout}");
    let (code, stdout, stderr) = h.run(["run", "docs", "--scrpits", "--name", &caller]);
    assert_eq!(code, 1);
    assert!(stdout.is_empty(), "{stdout}");
    assert!(
        stderr.contains("Unknown docs option: --scrpits"),
        "{stderr}"
    );
}

#[test]
fn config_reports_file_parse_errors_in_get_and_list_modes() {
    let h = Hcom::new();
    std::fs::write(h.hcom_dir.join("config.toml"), "timeout = [broken\n").unwrap();
    for args in [
        vec!["config", "timeout"],
        vec!["config", "terminal"],
        vec!["config", "dev_root"],
        vec!["config"],
        vec!["config", "--json"],
    ] {
        let (code, stdout, stderr) = h.run(args);
        assert_eq!(code, 0, "{stderr}");
        assert!(
            stderr.contains("Invalid config.toml"),
            "stdout={stdout} stderr={stderr}"
        );
    }
}

/// Spawn `hcom events --follow <args>` and forward its stdout lines over a
/// channel, so tests can wait for each line with a timeout.
fn spawn_follow(
    h: &Hcom,
    args: &[&str],
) -> (std::process::Child, std::sync::mpsc::Receiver<String>) {
    use std::io::BufRead;
    let mut child = h
        .cmd()
        .args(["events", "--follow"])
        .args(args)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn events --follow");
    let stdout = child.stdout.take().expect("follow stdout");
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for line in std::io::BufReader::new(stdout)
            .lines()
            .map_while(Result::ok)
        {
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    (child, rx)
}

fn next_follow_line(rx: &std::sync::mpsc::Receiver<String>) -> serde_json::Value {
    let line = rx
        .recv_timeout(Duration::from_secs(10))
        .expect("events --follow produced no line within 10s");
    serde_json::from_str(&line).unwrap_or_else(|e| panic!("follow line is not JSON ({e}): {line}"))
}

#[test]
fn events_follow_streams_new_matches_and_resumes_from_cursor() {
    let h = Hcom::new();
    let agent = h.start();
    let send = |text: &str| {
        let (code, _, stderr) = h.run(["send", "-b", &format!("@{agent}"), "--", text]);
        assert_eq!(code, 0, "send failed: {stderr}");
    };

    send("first");
    // --last 1 replays the existing message; receiving it proves the follower
    // has fixed its cursor, so the next send is guaranteed to stream.
    let (mut follower, rx) = spawn_follow(&h, &["--type", "message", "--last", "1"]);
    let first = next_follow_line(&rx);
    assert_eq!(first["data"]["text"], "first", "backlog line: {first}");
    send("second");
    let second = next_follow_line(&rx);
    assert_eq!(second["data"]["text"], "second", "streamed line: {second}");
    assert!(second["id"].as_i64() > first["id"].as_i64());
    let _ = follower.kill();
    let _ = follower.wait();

    // A saved cursor replays everything after it, in id order.
    let cursor = first["id"].as_i64().expect("event id").to_string();
    let (mut resumed, rx) = spawn_follow(&h, &["--type", "message", "--after-id", &cursor]);
    let replayed = next_follow_line(&rx);
    assert_eq!(replayed["id"], second["id"], "resumed line: {replayed}");
    let _ = resumed.kill();
    let _ = resumed.wait();
}

#[cfg(unix)]
#[test]
fn events_follow_exits_when_reader_closes() {
    let h = Hcom::new();
    let mut child = h
        .cmd()
        .args(["events", "--follow"])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn events --follow");
    // Close the read end without any event arriving: an idle follower must
    // notice on its own instead of waiting for a write to fail.
    drop(child.stdout.take());
    let deadline = Instant::now() + Duration::from_secs(10);
    let status = loop {
        if let Some(status) = child.try_wait().expect("try_wait") {
            break status;
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            panic!("events --follow kept running after its reader closed");
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(status.success(), "follow exit status: {status}");
}

#[test]
fn events_follow_rejects_conflicting_flags() {
    let h = Hcom::new();
    for (args, expected) in [
        (
            vec!["events", "--after-id", "1"],
            "--after-id requires --follow",
        ),
        (
            vec!["events", "--follow", "--wait", "5"],
            "--follow cannot be combined with --wait",
        ),
        (
            vec!["events", "--follow", "--after-id", "1", "--last", "2"],
            "--last and --after-id are mutually exclusive",
        ),
        (
            vec!["events", "--follow", "--after-id", "999999"],
            "is past the newest event",
        ),
    ] {
        let (code, _, stderr) = h.run(&args);
        assert_eq!(code, 1, "{args:?}: stderr={stderr}");
        assert!(stderr.contains(expected), "{args:?}: stderr={stderr}");
    }
}

#[test]
fn events_follow_exits_on_query_error() {
    let h = Hcom::new();
    // An unbound `?` passes prepare but fails at query time; follow must
    // report it instead of polling forever.
    let (code, _, stderr) = h.run(["events", "--follow", "--sql", "type = ?"]);
    assert_eq!(code, 2, "stderr={stderr}");
    assert!(stderr.contains("SQL"), "stderr={stderr}");
}

/// Config output lands in scrollback and agent transcripts, so no `hcom config`
/// form may print the broker password.
#[test]
fn config_never_prints_the_relay_password() {
    let h = Hcom::new();
    std::fs::write(
        h.hcom_dir.join("config.toml"),
        "[relay]\ntoken = \"fake-password\"\nenabled = false\n",
    )
    .unwrap();
    for (args, shown) in [
        (&["config"][..], "(hidden)"),
        (&["config", "--json"], "\"HCOM_RELAY_TOKEN\":\"(hidden)\""),
        (&["config", "relay_token"], "(hidden)"),
        (
            &["config", "relay_token", "--json"],
            "{\"HCOM_RELAY_TOKEN\":\"(hidden)\"}",
        ),
        (
            &["config", "relay_token", "--info"],
            "Current value: (hidden) [toml]",
        ),
    ] {
        let (code, stdout, stderr) = h.run(args);
        assert_eq!(code, 0, "{args:?}: {stderr}");
        assert!(stdout.contains(shown), "{args:?}: {stdout}");
        assert!(!stdout.contains("fake"), "{args:?}: {stdout}");
    }
}

/// A config.toml syntax error must not quote the bad line, which may hold the
/// relay key: the text reaches output, hcom.log and remote replies.
#[test]
fn config_syntax_error_never_quotes_the_line() {
    let h = Hcom::new();
    // The old `delivery` key makes `config` and `status` try a cleanup that
    // logs its parse error.
    std::fs::write(
        h.hcom_dir.join("config.toml"),
        "[launch.claude]\ndelivery = \"inject\"\n[relay]\npsk = \"fake-relay-key\n",
    )
    .unwrap();
    for args in [
        &["config"][..],
        &["config", "--json"],
        &["config", "tag"],
        &["config", "tag", "x"],
        &["status"],
        &["status", "--json"],
    ] {
        let (_, stdout, stderr) = h.run(args);
        let output = stdout + &stderr;
        assert!(output.contains("line 4: "), "{args:?}: {output}");
        assert!(!output.contains("fake"), "{args:?}: {output}");
    }
    let log = std::fs::read_to_string(h.hcom_dir.join(".tmp/logs/hcom.log")).unwrap();
    assert!(log.contains("config.old_delivery_keys_failed"), "{log}");
    assert!(!log.contains("fake"), "{log}");
}

/// `hcom ... | head -1` closes the pipe while hcom still has lines to print.
/// Work after that point must happen, and the exit code must be the command's own.
#[test]
fn closed_output_does_not_stop_a_command() {
    fn run_closed(h: &Hcom, args: &[&str]) -> Option<i32> {
        let closed = || {
            let (reader, writer) = std::io::pipe().unwrap();
            drop(reader);
            writer
        };
        h.cmd()
            .args(args)
            .stdout(closed())
            .stderr(closed())
            .status()
            .unwrap()
            .code()
    }

    let h = Hcom::new();
    let agent = h.start();
    assert_eq!(run_closed(&h, &["events"]), Some(0));
    assert_eq!(run_closed(&h, &["nosuchcommand"]), Some(1));

    // The stopped agent prints a line and succeeds; only the second target fails.
    assert_eq!(h.run(["stop", &agent]).0, 0);
    assert_eq!(run_closed(&h, &["kill", &agent]), Some(0));
    assert_eq!(run_closed(&h, &["kill", &agent, "nosuchagent"]), Some(1));

    let log = std::fs::read_to_string(h.hcom_dir.join(".tmp/logs/hcom.log")).unwrap_or_default();
    assert!(!log.contains("\"event\":\"panic\""), "{log}");
}
