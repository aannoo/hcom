//! Vibe hook tests: the plugin install, the launch env and the handlers.

use serde_json::{Value, json};
use serial_test::serial;

use super::config::{VIBE_HOOK_COMMANDS, install_at, launch_env, remove_at, render_hooks};
use super::{
    handle_notification, handle_posttool, handle_preagent, handle_pretool, handle_sessionend,
    handle_sessionstart, launched_by_hcom,
};
use crate::db::HcomDb;
use crate::hooks::HookPayload;
use crate::hooks::common::commit_delivery_ack;
use crate::hooks::runtime::LaunchCtx;
use crate::shared::context::HcomContext;
use crate::shared::{ST_ACTIVE, ST_BLOCKED, ST_LISTENING};

fn launch_ctx(env: &[(&str, &str)], auto_approve: bool) -> LaunchCtx {
    LaunchCtx {
        tool: crate::tool::Tool::Vibe,
        env: env
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
        cwd: std::path::PathBuf::from("/work/proj"),
        args: Vec::new(),
        auto_approve,
    }
}

#[test]
fn plugin_is_off_by_default_and_its_hooks_route_to_vibe() {
    let dir = tempfile::tempdir().unwrap();
    install_at(dir.path()).unwrap();
    let plugin = dir.path().join("plugins").join("hcom");
    let manifest: Value =
        serde_json::from_str(&std::fs::read_to_string(plugin.join("plugin.json")).unwrap())
            .unwrap();
    assert_eq!(manifest["name"], "hcom");
    assert_eq!(
        manifest["extensions"]["ai.mistral.vibe"]["defaultEnabled"],
        false
    );

    let hooks: toml_edit::DocumentMut = render_hooks().parse().unwrap();
    let rows = hooks["hooks"].as_array_of_tables().unwrap();
    assert_eq!(rows.len(), VIBE_HOOK_COMMANDS.len());
    for ((hook_type, command, matcher), row) in VIBE_HOOK_COMMANDS.iter().zip(rows.iter()) {
        assert_eq!(row["type"].as_str(), Some(*hook_type));
        assert!(row["command"].as_str().unwrap().ends_with(command));
        assert_eq!(row.get("match").and_then(|v| v.as_str()), *matcher);
        assert_eq!(
            crate::tool::Tool::from_hook_name(command),
            Some(crate::tool::Tool::Vibe)
        );
    }
}

#[test]
fn install_refreshes_an_old_copy_and_remove_leaves_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let user_hooks = dir.path().join("hooks.toml");
    std::fs::write(&user_hooks, "hooks = []\n").unwrap();
    install_at(dir.path()).unwrap();
    let plugin = dir.path().join("plugins").join("hcom");
    let hooks = plugin.join("ai.mistral.vibe").join("hooks.toml");
    let current = std::fs::read_to_string(&hooks).unwrap();

    let old = current.replace("timeout = 30", "timeout = 5");
    assert_ne!(old, current);
    std::fs::write(&hooks, old).unwrap();
    install_at(dir.path()).unwrap();
    assert_eq!(std::fs::read_to_string(&hooks).unwrap(), current);

    assert!(remove_at(dir.path()).unwrap());
    assert!(!plugin.exists());
    assert!(!remove_at(dir.path()).unwrap());
    assert_eq!(
        std::fs::read_to_string(&user_hooks).unwrap(),
        "hooks = []\n"
    );
}

#[test]
fn another_plugin_named_hcom_is_left_alone() {
    let dir = tempfile::tempdir().unwrap();
    let plugin = dir.path().join("plugins").join("hcom");
    std::fs::create_dir_all(&plugin).unwrap();
    std::fs::write(plugin.join("plugin.json"), "{\"name\":\"hcom\"}").unwrap();
    let error = install_at(dir.path()).unwrap_err();
    assert!(error.to_string().contains("another plugin"), "{error}");
    assert!(!remove_at(dir.path()).unwrap());
    assert_eq!(
        std::fs::read_to_string(plugin.join("plugin.json")).unwrap(),
        "{\"name\":\"hcom\"}"
    );
}

#[test]
fn ensure_installed_follows_the_launch_env() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let installed = |vibe_home: &std::path::Path| {
        vibe_home
            .join("plugins")
            .join("hcom")
            .join("plugin.json")
            .is_file()
    };
    let mut ctx = launch_ctx(&[("HOME", home.to_str().unwrap())], true);
    ctx.cwd = dir.path().join("proj");
    super::ensure_installed(&ctx).unwrap();
    assert!(installed(&home.join(".vibe")));

    // Relative to the launch dir, where Vibe resolves it.
    ctx.env.insert("VIBE_HOME".into(), "vh".into());
    super::ensure_installed(&ctx).unwrap();
    assert!(installed(&ctx.cwd.join("vh")));
}

#[test]
fn launch_env_enables_the_plugin_and_follows_auto_approve() {
    let allow_key = if cfg!(windows) {
        "VIBE_TOOLS__POWERSHELL__ALLOWLIST_EXTRA"
    } else {
        "VIBE_TOOLS__BASH__ALLOWLIST_EXTRA"
    };
    let list = |ctx: &LaunchCtx, key: &str| -> Option<Vec<String>> {
        launch_env(ctx)
            .into_iter()
            .find(|(k, _)| k == key)
            .map(|(_, value)| serde_json::from_str(&value).unwrap())
    };
    let send = format!("{} send", crate::runtime_env::build_hcom_command());

    let on = launch_ctx(
        &[
            ("VIBE_ENABLED_PLUGINS", r#"["mine"]"#),
            (allow_key, r#"["npm test"]"#),
        ],
        true,
    );
    assert_eq!(list(&on, "VIBE_ENABLED_PLUGINS").unwrap(), ["mine", "hcom"]);
    let allowed = list(&on, allow_key).unwrap();
    assert_eq!(allowed[0], "npm test");
    assert!(allowed.contains(&send));
    // Anything that can start, kill or drive agents still asks.
    assert!(!allowed.iter().any(|entry| entry.ends_with(" kill")));

    // A launch from inside another Vibe agent inherits its values.
    let inherited: Vec<(String, String)> = launch_env(&on);
    let inherited: Vec<(&str, &str)> = inherited
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    assert_eq!(launch_env(&launch_ctx(&inherited, true)), launch_env(&on));
    let off = launch_ctx(&inherited, false);
    assert_eq!(list(&off, allow_key).unwrap(), ["npm test"]);

    let off = launch_ctx(&[], false);
    assert_eq!(list(&off, "VIBE_ENABLED_PLUGINS").unwrap(), ["hcom"]);
    assert_eq!(list(&off, allow_key), None);
}

#[test]
#[serial]
fn vibe_home_follows_the_launch_precedence_and_is_absolute() {
    use super::config::{configured_vibe_home, vibe_config_dir};
    use crate::hooks::test_helpers::{EnvVarGuard, isolated_test_env};
    let (_dir, hcom_dir, home, _guard) = isolated_test_env();
    let _vibe_home = EnvVarGuard::unset("VIBE_HOME");
    assert_eq!(configured_vibe_home(), None);
    assert_eq!(vibe_config_dir(), home.join(".vibe"));

    let process_home = home.join("process-vh");
    let _vibe_home = EnvVarGuard::set("VIBE_HOME", &process_home);
    assert_eq!(vibe_config_dir(), process_home);

    // `~/.hcom/env` wins, as in the launcher; an empty value there does not.
    let env_file_home = home.join("env-file-vh");
    let env_file = hcom_dir.join("env");
    std::fs::write(&env_file, "VIBE_HOME=\n").unwrap();
    assert_eq!(vibe_config_dir(), process_home);
    std::fs::write(
        &env_file,
        format!("VIBE_HOME={}\n", env_file_home.display()),
    )
    .unwrap();
    assert_eq!(vibe_config_dir(), env_file_home);
    // Transcript search reads the same store as resume.
    assert_eq!(
        crate::transcript::disk_search_roots(crate::tool::Tool::Vibe),
        vec![env_file_home.join("logs").join("session").join("unified")]
    );

    // Relative: absolute against the current dir, where a launch from here
    // resolves it.
    std::fs::write(&env_file, "VIBE_HOME=rel/vh\n").unwrap();
    let cwd = std::env::current_dir().unwrap();
    assert_eq!(vibe_config_dir(), cwd.join("rel").join("vh"));
    assert!(vibe_config_dir().is_absolute());
}

#[test]
#[serial]
fn hooks_add_and_remove_use_the_home_from_the_hcom_env_file() {
    use super::{remove_vibe_plugin, try_setup_vibe_plugin, verify_vibe_plugin_installed};
    use crate::hooks::test_helpers::{EnvVarGuard, isolated_test_env};
    let (_dir, hcom_dir, home, _guard) = isolated_test_env();
    let _vibe_home = EnvVarGuard::unset("VIBE_HOME");
    let env_file_home = home.join("env-file-vh");
    std::fs::write(
        hcom_dir.join("env"),
        format!("VIBE_HOME={}\n", env_file_home.display()),
    )
    .unwrap();

    try_setup_vibe_plugin().unwrap();
    assert!(verify_vibe_plugin_installed());
    assert!(env_file_home.join("plugins").join("hcom").is_dir());
    assert!(!home.join(".vibe").exists());
    assert!(remove_vibe_plugin().unwrap());
    assert!(!verify_vibe_plugin_installed());
    assert!(!remove_vibe_plugin().unwrap());
}

// ── Handlers ────────────────────────────────────────────────────────────

fn make_test_db() -> (tempfile::TempDir, HcomDb) {
    let dir = tempfile::tempdir().unwrap();
    let db = HcomDb::open_raw(&dir.path().join("test.db")).unwrap();
    db.init_db().unwrap();
    (dir, db)
}

fn ctx(process_id: &str, tool: &str) -> HcomContext {
    let env = std::collections::HashMap::from([
        ("HCOM_PROCESS_ID".to_string(), process_id.to_string()),
        ("HCOM_TOOL".to_string(), tool.to_string()),
    ]);
    HcomContext::from_env(&env, std::env::current_dir().unwrap())
}

fn payload(hook_type: &str, raw: Value) -> HookPayload {
    HookPayload::from_vibe(hook_type, raw)
}

fn seed_instance(db: &HcomDb, name: &str, session_id: &str, process_id: &str, status: &str) {
    let now = chrono::Utc::now().timestamp() as f64;
    db.conn()
        .execute(
            "INSERT INTO instances (name, status, status_context, created_at, tool, session_id, last_event_id, name_announced)
                 VALUES (?1, ?2, '', ?3, 'vibe', ?4, 0, 1)",
            rusqlite::params![name, status, now, session_id],
        )
        .unwrap();
    db.set_process_binding(process_id, session_id, name)
        .unwrap();
    db.rebind_session(session_id, name).unwrap();
}

fn insert_message(db: &HcomDb, from: &str, text: &str) -> i64 {
    let data = json!({"from": from, "text": text, "scope": "broadcast"}).to_string();
    db.conn()
        .execute(
            "INSERT INTO events (type, timestamp, instance, data) VALUES ('message', '2026-01-01T00:00:01Z', ?1, ?2)",
            rusqlite::params![from, data],
        )
        .unwrap();
    db.conn().last_insert_rowid()
}

fn last_event_id(db: &HcomDb, name: &str) -> i64 {
    db.get_instance_full(name).unwrap().unwrap().last_event_id
}

fn additional_context(output: &Value) -> Option<&str> {
    output
        .pointer("/hook_specific_output/additional_context")
        .and_then(Value::as_str)
}

#[test]
#[serial]
fn pre_agent_attaches_pending_messages_and_acks_after_write() {
    let (_dir, db) = make_test_db();
    seed_instance(&db, "vela", "ses-1", "pid-1", ST_LISTENING);
    let id = insert_message(&db, "luna", "ship it");

    let (output, ack) = handle_preagent(
        &db,
        &ctx("pid-1", "vibe"),
        &payload(
            "pre_agent",
            json!({"session_id": "ses-1", "prompt": "<hcom>"}),
        ),
    );
    assert!(additional_context(&output).unwrap().contains("ship it"));
    let row = db.get_instance_full("vela").unwrap().unwrap();
    assert_eq!(row.status, ST_ACTIVE);
    assert_eq!(row.status_context, "trigger");
    // The cursor moves only once dispatch has written stdout.
    assert_eq!(last_event_id(&db, "vela"), 0);
    commit_delivery_ack(&db, &ack.expect("deferred ack"));
    assert_eq!(last_event_id(&db, "vela"), id);
}

#[test]
#[serial]
fn pre_agent_without_mail_marks_prompt_active_and_writes_nothing() {
    let (_dir, db) = make_test_db();
    seed_instance(&db, "vela", "ses-1", "pid-1", ST_LISTENING);
    let (output, ack) = handle_preagent(
        &db,
        &ctx("pid-1", "vibe"),
        &payload(
            "pre_agent",
            json!({"session_id": "ses-1", "prompt": "fix the bug"}),
        ),
    );
    assert_eq!(output, json!({}));
    assert!(ack.is_none());
    let row = db.get_instance_full("vela").unwrap().unwrap();
    assert_eq!(
        (row.status.as_str(), row.status_context.as_str()),
        (ST_ACTIVE, "prompt")
    );
}

#[test]
#[serial]
fn post_tool_delivers_mid_turn_and_leaves_approval_block() {
    let (_dir, db) = make_test_db();
    seed_instance(&db, "vela", "ses-1", "pid-1", ST_ACTIVE);
    let context = ctx("pid-1", "vibe");

    handle_notification(
        &db,
        &context,
        &payload(
            "notification",
            json!({"session_id": "ses-1", "notification_type": "approval_requested", "tool_name": "file_system.bash"}),
        ),
    );
    let row = db.get_instance_full("vela").unwrap().unwrap();
    assert_eq!(
        (row.status.as_str(), row.status_context.as_str()),
        (ST_BLOCKED, "approval")
    );

    let id = insert_message(&db, "luna", "mid-turn note");
    let (output, ack) = handle_posttool(
        &db,
        &context,
        &payload(
            "post_tool",
            json!({"session_id": "ses-1", "tool_name": "file_system.bash", "tool_input": {"command": "ls"}}),
        ),
    );
    assert!(
        additional_context(&output)
            .unwrap()
            .contains("mid-turn note")
    );
    let row = db.get_instance_full("vela").unwrap().unwrap();
    assert_eq!(row.status, ST_ACTIVE);
    commit_delivery_ack(&db, &ack.unwrap());
    assert_eq!(last_event_id(&db, "vela"), id);
}

#[test]
#[serial]
fn post_tool_failure_leaves_approval_block_but_holds_messages() {
    let (_dir, db) = make_test_db();
    seed_instance(&db, "vela", "ses-1", "pid-1", ST_BLOCKED);
    db.conn()
        .execute(
            "UPDATE instances SET status_context = 'approval' WHERE name = 'vela'",
            [],
        )
        .unwrap();
    let context = ctx("pid-1", "vibe");
    let before = last_event_id(&db, "vela");
    insert_message(&db, "luna", "held note");

    // A denied approval: Vibe would show the model only the appended context
    // instead of the denial error.
    let (output, ack) = handle_posttool(
        &db,
        &context,
        &payload(
            "post_tool",
            json!({
                "session_id": "ses-1",
                "tool_name": "file_system.bash",
                "tool_input": {"command": "rm x"},
                "tool_status": "failure",
                "tool_error": "Tool execution denied by approval callback",
            }),
        ),
    );
    assert_eq!(output, json!({}));
    assert!(ack.is_none());
    let row = db.get_instance_full("vela").unwrap().unwrap();
    assert_eq!(
        (row.status.as_str(), row.status_context.as_str()),
        (ST_ACTIVE, "denied:file_system.bash")
    );
    assert_eq!(last_event_id(&db, "vela"), before);

    // The next successful call delivers it.
    let (output, ack) = handle_posttool(
        &db,
        &context,
        &payload(
            "post_tool",
            json!({"session_id": "ses-1", "tool_name": "file_system.bash", "tool_status": "success"}),
        ),
    );
    assert!(additional_context(&output).unwrap().contains("held note"));
    assert!(ack.is_some());
}

#[test]
#[serial]
fn turn_completed_notification_sets_listening() {
    let (_dir, db) = make_test_db();
    seed_instance(&db, "vela", "ses-1", "pid-1", ST_ACTIVE);
    handle_notification(
        &db,
        &ctx("pid-1", "vibe"),
        &payload(
            "notification",
            json!({"session_id": "ses-1", "notification_type": "turn_completed"}),
        ),
    );
    assert_eq!(
        db.get_instance_full("vela").unwrap().unwrap().status,
        ST_LISTENING
    );
}

#[test]
fn a_late_notification_of_the_previous_session_is_ignored() {
    let (_dir, db) = make_test_db();
    seed_instance(&db, "vela", "ses-2", "pid-1", ST_LISTENING);
    for (session, want) in [("ses-1", ST_LISTENING), ("ses-2", ST_BLOCKED)] {
        handle_notification(
            &db,
            &ctx("pid-1", "vibe"),
            &payload(
                "notification",
                json!({"session_id": session, "notification_type": "approval_requested", "tool_name": "file_system.bash"}),
            ),
        );
        assert_eq!(db.get_instance_full("vela").unwrap().unwrap().status, want);
    }
    // A parallel call finishing leaves this one waiting for its answer.
    for (tool, want) in [
        ("file_system.read_file", ST_BLOCKED),
        ("file_system.bash", ST_ACTIVE),
    ] {
        handle_posttool(
            &db,
            &ctx("pid-1", "vibe"),
            &payload(
                "post_tool",
                json!({"session_id": "ses-2", "tool_name": tool, "tool_status": "success"}),
            ),
        );
        assert_eq!(db.get_instance_full("vela").unwrap().unwrap().status, want);
    }
}

#[test]
fn only_hcom_launched_vibe_passes_the_gate() {
    assert!(launched_by_hcom(&ctx("pid-1", "vibe")));
    assert!(!launched_by_hcom(&ctx("pid-1", "kimi")));
    assert!(!launched_by_hcom(&ctx("", "vibe")));
}

#[test]
#[serial]
fn subagent_tool_calls_do_not_act_as_the_agent() {
    let (_dir, db) = make_test_db();
    seed_instance(&db, "vela", "ses-1", "pid-1", ST_LISTENING);
    insert_message(&db, "luna", "for vela");
    let context = ctx("pid-1", "vibe");
    let call = json!({
        "session_id": "ses-sub",
        "parent_session_id": "ses-1",
        "tool_name": "file_system.bash",
        "tool_input": {"command": "ls"},
        "tool_status": "success",
    });
    handle_pretool(&db, &context, &payload("pre_tool", call.clone()));
    let (output, ack) = handle_posttool(&db, &context, &payload("post_tool", call));
    assert_eq!(output, json!({}));
    assert!(ack.is_none());
    let row = db.get_instance_full("vela").unwrap().unwrap();
    assert_eq!(row.status, ST_LISTENING);
    assert_eq!(row.session_id.as_deref(), Some("ses-1"));
}

/// A session forked by a rewind or `/branch` names its source as parent, like a
/// subagent does. `hcom r` on one binds and delivers all the same.
#[test]
#[serial]
fn forked_session_binds_and_gets_messages() {
    let (_dir, db) = make_test_db();
    seed_instance(&db, "vela", "", "pid-1", ST_LISTENING);
    let context = ctx("pid-1", "vibe");
    let raw = |extra: Value| {
        let mut raw = json!({"session_id": "ses-fork", "parent_session_id": "ses-1"});
        raw.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        raw
    };
    handle_sessionstart(
        &db,
        &context,
        &payload("session_start", raw(json!({"source": "resume"}))),
    );
    assert_eq!(
        db.get_session_binding("ses-fork").unwrap().as_deref(),
        Some("vela")
    );

    insert_message(&db, "luna", "at the prompt");
    let (output, ack) = handle_preagent(
        &db,
        &context,
        &payload("pre_agent", raw(json!({"prompt": "<hcom>"}))),
    );
    assert!(
        additional_context(&output)
            .unwrap()
            .contains("at the prompt")
    );
    commit_delivery_ack(&db, &ack.unwrap());

    insert_message(&db, "luna", "mid-turn");
    let (output, _) = handle_posttool(
        &db,
        &context,
        &payload(
            "post_tool",
            raw(json!({"tool_name": "file_system.bash", "tool_status": "success"})),
        ),
    );
    assert!(additional_context(&output).unwrap().contains("mid-turn"));
}

/// `/clear`, `/new` and a rewind into a new session: the name stays with the old
/// conversation and the new one gets its own.
#[test]
#[serial]
fn a_new_conversation_is_a_new_agent() {
    for (end, start, parent) in [
        ("clear", "clear", Value::Null),
        ("other", "fork", json!("ses-1")),
    ] {
        let (_dir, db) = make_test_db();
        seed_instance(&db, "vela", "ses-1", "pid-1", ST_LISTENING);
        let context = ctx("pid-1", "vibe");
        handle_sessionend(
            &db,
            &context,
            &payload("session_end", json!({"session_id": "ses-1", "reason": end})),
        );
        handle_sessionstart(
            &db,
            &context,
            &payload(
                "session_start",
                json!({"session_id": "ses-2", "parent_session_id": parent, "source": start}),
            ),
        );
        let name = db.get_process_binding("pid-1").unwrap().expect(start);
        assert_ne!(name, "vela", "{start}");
        let old = db.get_instance_full("vela").unwrap().unwrap();
        assert_eq!(old.status, crate::shared::ST_INACTIVE, "{end}");
        let row = db.get_instance_full(&name).unwrap().unwrap();
        assert_eq!(row.session_id.as_deref(), Some("ses-2"));
        assert_eq!(row.status, ST_LISTENING);
        // The new agent has not seen the bootstrap.
        assert_eq!(row.name_announced, 0);
    }
}

#[test]
#[serial]
fn session_end_stops_the_agent_only_when_its_own_session_exits() {
    let (_dir, db) = make_test_db();
    seed_instance(&db, "vela", "ses-2", "pid-1", ST_LISTENING);
    handle_sessionend(
        &db,
        &ctx("pid-1", "vibe"),
        &payload(
            "session_end",
            json!({"session_id": "ses-1", "reason": "exit"}),
        ),
    );
    assert_eq!(
        db.get_instance_full("vela").unwrap().unwrap().status,
        ST_LISTENING
    );
    handle_sessionend(
        &db,
        &ctx("pid-1", "vibe"),
        &payload(
            "session_end",
            json!({"session_id": "ses-2", "reason": "exit"}),
        ),
    );
    assert!(db.get_instance_full("vela").unwrap().is_none());
}

#[test]
#[serial]
fn stopped_instance_does_not_rejoin_from_a_later_hook() {
    let (_dir, db) = make_test_db();
    let context = ctx("pid-1", "vibe");
    seed_instance(&db, "luna", "ses-1", "pid-1", ST_LISTENING);
    crate::hooks::common::stop_instance(&db, "luna", "cli", "stop");
    insert_message(&db, "bob", "hello after stop");

    for hook_type in ["pre_agent", "post_tool"] {
        let p = payload(
            hook_type,
            json!({"session_id": "ses-1", "prompt": "<hcom>", "tool_name": "bash", "tool_status": "success"}),
        );
        let (output, ack) = if hook_type == "pre_agent" {
            handle_preagent(&db, &context, &p)
        } else {
            handle_posttool(&db, &context, &p)
        };
        assert_eq!(output, json!({}), "{hook_type}");
        assert!(ack.is_none(), "{hook_type}");
    }
    let rows: i64 = db
        .conn()
        .query_row("SELECT COUNT(*) FROM instances", [], |row| row.get(0))
        .unwrap();
    assert_eq!(rows, 0, "no identity may be recreated after hcom stop");
}

#[test]
#[serial]
fn stopped_process_does_not_attach_to_the_replacement_of_its_session() {
    // `hcom r luna` starts a new process. Vibe 3.1.4 `--resume` gives it a
    // new session id; the same id must be safe too.
    for new_session in ["ses-2", "ses-1"] {
        let (_dir, db) = make_test_db();
        let old_process = ctx("pid-1", "vibe");
        seed_instance(&db, "luna", "ses-1", "pid-1", ST_LISTENING);
        crate::hooks::common::stop_instance(&db, "luna", "cli", "stop");
        seed_instance(&db, "luna", new_session, "pid-2", ST_LISTENING);
        let cursor = last_event_id(&db, "luna");
        insert_message(&db, "bob", "for the resumed luna");

        for hook_type in ["pre_agent", "pre_tool", "post_tool"] {
            let p = payload(
                hook_type,
                json!({"session_id": "ses-1", "prompt": "<hcom>", "tool_name": "bash", "tool_status": "success"}),
            );
            let (output, ack) = match hook_type {
                "pre_agent" => handle_preagent(&db, &old_process, &p),
                "pre_tool" => (handle_pretool(&db, &old_process, &p), None),
                _ => handle_posttool(&db, &old_process, &p),
            };
            assert_eq!(output, json!({}), "{new_session} {hook_type}");
            assert!(ack.is_none(), "{new_session} {hook_type}");
        }
        assert_eq!(
            db.get_process_binding("pid-1").unwrap(),
            None,
            "{new_session}"
        );
        assert_eq!(
            db.get_process_binding("pid-2").unwrap().as_deref(),
            Some("luna"),
            "{new_session}"
        );
        let luna = db.get_instance_full("luna").unwrap().unwrap();
        assert_eq!(luna.session_id.as_deref(), Some(new_session));
        assert_eq!(
            luna.last_event_id, cursor,
            "{new_session}: message must stay queued"
        );
    }
}

#[test]
fn payload_points_transcript_at_session_meta() {
    let p = payload(
        "pre_tool",
        json!({
            "session_id": "ses-1",
            "transcript_path": "/home/u/.vibe/logs/session/unified/ses-1",
            "tool_name": "file_system.bash",
            "tool_input": {"command": "ls"},
        }),
    );
    // Platform separator: Windows joins with `\`.
    let expected =
        std::path::Path::new("/home/u/.vibe/logs/session/unified/ses-1").join("meta.json");
    assert_eq!(p.transcript_path.as_deref(), expected.to_str());
    assert_eq!(p.tool_name, "file_system.bash");
    assert_eq!(
        crate::transcript::agent_name_from_path(p.transcript_path.as_deref().unwrap()),
        "vibe"
    );
}
