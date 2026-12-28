//! `hcom stop` command — end hcom participation.
//!
//!
//! Supports: self-stop, named stop, multi-stop, `all`, `tag:<name>`.
//! Inside AI tools, destructive ops require `--go` flag.

use crate::db::HcomDb;
use crate::hooks::common::stop_instance;
use crate::identity;
use crate::identity::{get_full_name, resolve_display_name};
use crate::instances::{is_remote_instance, is_subagent_instance};
use crate::log::log_info;
use crate::shared::{CommandContext, SENDER, SenderKind, is_inside_ai_tool};

/// Parsed arguments for `hcom stop`.
#[derive(clap::Parser, Debug)]
#[command(name = "stop", about = "Stop hcom participation")]
pub struct StopArgs {
    /// Targets to stop (names, tag:X, or "all")
    pub targets: Vec<String>,
}

/// Resolve the initiator name for event logging.
fn resolve_initiator(
    db: &HcomDb,
    ctx: Option<&CommandContext>,
    explicit_name: Option<&str>,
) -> String {
    if let Some(c) = ctx
        && let Some(ref id) = c.identity
        && matches!(id.kind, SenderKind::Instance)
    {
        return id.name.clone();
    }
    if let Some(name) = explicit_name {
        return name.to_string();
    }
    match identity::resolve_identity(db, None, None, None, None, None) {
        Ok(id) => id.name,
        Err(_) => "cli".to_string(),
    }
}

/// Main entry point for `hcom stop` command.
///
/// Returns exit code (0 = success, 1 = error).
pub fn cmd_stop(db: &HcomDb, args: &StopArgs, ctx: Option<&CommandContext>) -> i32 {
    let explicit_name = ctx.and_then(|c| c.explicit_name.as_deref());

    // Give rejoined PTYs back their pid first, so stopping one tracks its
    // process under the name it runs as now.
    crate::pidtrack::claim_orphans(db);

    let targets: Vec<&str> = args.targets.iter().map(|s| s.as_str()).collect();

    // Handle 'all' target
    if targets.contains(&"all") {
        if targets.len() > 1 {
            eprintln!("Error: 'all' cannot be combined with other targets");
            return 1;
        }

        // Only stop local instances
        let instances = match db.iter_instances_full() {
            Ok(rows) => rows
                .into_iter()
                .filter(|i| !is_remote_instance(i))
                .collect::<Vec<_>>(),
            Err(e) => {
                eprintln!("Error: {e}");
                return 1;
            }
        };

        if instances.is_empty() {
            println!("Nothing to stop");
            return 0;
        }

        // Confirmation gate: inside AI tools, require --go
        if is_inside_ai_tool() && !ctx.map(|c| c.go).unwrap_or(false) {
            print_stop_preview(db, "ALL", "all", &instances);
            return 0;
        }

        let launcher = resolve_initiator(db, ctx, explicit_name);
        log_info(
            "lifecycle",
            "stop.all",
            &format!("count={} initiated_by={launcher}", instances.len()),
        );

        let mut stopped_names = Vec::new();
        let mut bg_logs = Vec::new();
        let mut notes = Vec::new();

        for inst in &instances {
            let display = get_full_name(inst);
            notes.extend(stop_one(db, &inst.name, &launcher, "stop_all"));
            stopped_names.push(display.clone());

            if inst.background != 0 && !inst.background_log_file.is_empty() {
                bg_logs.push((display, inst.background_log_file.clone()));
            }
        }

        if stopped_names.is_empty() {
            println!("Nothing to stop");
        } else {
            println!("Stopped: {}", stopped_names.join(", "));
            print_notes(&notes);
            if !bg_logs.is_empty() {
                println!("\nHeadless logs:");
                for (name, log_file) in &bg_logs {
                    println!("  {name}: {log_file}");
                }
            }
        }
        return 0;
    }

    // Handle tag:name syntax
    if targets.len() == 1 && targets[0].starts_with("tag:") {
        let tag = &targets[0][4..];
        let tag_matches = match db.iter_instances_full() {
            Ok(rows) => rows
                .into_iter()
                .filter(|i| i.tag.as_deref() == Some(tag) && !is_remote_instance(i))
                .collect::<Vec<_>>(),
            Err(e) => {
                eprintln!("Error: {e}");
                return 1;
            }
        };

        if tag_matches.is_empty() {
            // Check orphans for this tag (already stopped but process may still be running)
            let orphans = crate::pidtrack::orphans(db);
            let tagged_orphans: Vec<_> = orphans.iter().filter(|o| o.tag == tag).collect();
            if !tagged_orphans.is_empty() {
                let names: Vec<_> = tagged_orphans
                    .iter()
                    .flat_map(|o| o.names.iter())
                    .cloned()
                    .collect();
                println!(
                    "No active agents with tag '{tag}' (already stopped: {})",
                    names.join(", ")
                );
                println!("Use 'hcom kill tag:{tag}' to terminate their processes.");
                return 0;
            }
            eprintln!("Error: No agents with tag '{tag}'");
            return 1;
        }

        // Confirmation gate
        if is_inside_ai_tool() && !ctx.map(|c| c.go).unwrap_or(false) {
            print_stop_preview(
                db,
                &format!("tag:{tag}"),
                &format!("tag:{tag}"),
                &tag_matches,
            );
            return 0;
        }

        let launcher = resolve_initiator(db, ctx, explicit_name);
        log_info(
            "lifecycle",
            "stop.tag",
            &format!(
                "tag={tag} count={} initiated_by={launcher}",
                tag_matches.len()
            ),
        );

        let mut stopped_names = Vec::new();
        let mut bg_logs = Vec::new();
        let mut notes = Vec::new();

        for inst in &tag_matches {
            let display = get_full_name(inst);
            notes.extend(stop_one(db, &inst.name, &launcher, "tag_stop"));
            stopped_names.push(display.clone());
            if inst.background != 0 && !inst.background_log_file.is_empty() {
                bg_logs.push((display, inst.background_log_file.clone()));
            }
        }

        println!("Stopped tag:{tag}: {}", stopped_names.join(", "));
        print_notes(&notes);
        if !bg_logs.is_empty() {
            println!("\nHeadless logs:");
            for (name, log_file) in &bg_logs {
                println!("  {name}: {log_file}");
            }
        }
        return 0;
    }

    // Handle multiple explicit targets
    if targets.len() > 1 {
        let mut instances_to_stop = Vec::new();
        let mut not_found = Vec::new();
        let mut already_stopped = Vec::new();

        for t in &targets {
            if t.starts_with("tag:") {
                eprintln!("Error: Cannot mix tag: with other targets: {t}");
                return 1;
            }
            let resolved = resolve_display_name(db, t);
            let name = resolved.as_deref().unwrap_or(t);
            match db.get_instance_full(name) {
                Ok(Some(data)) => instances_to_stop.push(data),
                _ => match identity::last_stopped(db, t) {
                    Some(stopped) => already_stopped.push((t.to_string(), stopped)),
                    None => not_found.push(t.to_string()),
                },
            }
        }

        if !not_found.is_empty() {
            for t in &not_found {
                eprintln!("Error: {}", identity::describe_missing_agent(db, t));
            }
            return 1;
        }
        for (t, stopped) in &already_stopped {
            print_already_stopped(db, t, stopped);
        }
        if instances_to_stop.is_empty() {
            return 0;
        }

        // Confirmation gate
        if is_inside_ai_tool() && !ctx.map(|c| c.go).unwrap_or(false) {
            print_stop_preview(db, "", &targets.join(" "), &instances_to_stop);
            return 0;
        }

        let launcher = resolve_initiator(db, ctx, explicit_name);
        let mut stopped_names = Vec::new();
        let mut bg_logs = Vec::new();
        let mut notes = Vec::new();

        for inst in &instances_to_stop {
            if is_remote_instance(inst) {
                println!("Skipping remote instance: {}", get_full_name(inst));
                continue;
            }
            let display = get_full_name(inst);
            notes.extend(stop_one(db, &inst.name, &launcher, "multi_stop"));
            stopped_names.push(display.clone());
            if inst.background != 0 && !inst.background_log_file.is_empty() {
                bg_logs.push((display, inst.background_log_file.clone()));
            }
        }

        if !stopped_names.is_empty() {
            println!("Stopped: {}", stopped_names.join(", "));
        }
        print_notes(&notes);
        if !bg_logs.is_empty() {
            println!("\nHeadless logs:");
            for (name, log_file) in &bg_logs {
                println!("  {name}: {log_file}");
            }
        }
        return 0;
    }

    // Single target or self-stop
    let instance_name = if !targets.is_empty() {
        // Named target
        let target = targets[0];
        let resolved = resolve_display_name(db, target);
        resolved.unwrap_or_else(|| target.to_string())
    } else {
        // Self-stop: resolve identity
        let identity = if let Some(c) = ctx {
            if let Some(ref id) = c.identity {
                Some(id.clone())
            } else {
                identity::resolve_identity(db, explicit_name, None, None, None, None).ok()
            }
        } else {
            identity::resolve_identity(db, None, None, None, None, None).ok()
        };

        match identity {
            Some(id) => id.name,
            None => {
                eprintln!(
                    "Error: Cannot determine identity\nUsage: hcom stop <name> | hcom stop all | run 'hcom stop' inside an hcom agent"
                );
                return 1;
            }
        }
    };

    // Handle SENDER (not real instance)
    if instance_name == SENDER {
        eprintln!("Error: Cannot resolve identity - launch via 'hcom <n>' for stable identity");
        return 1;
    }

    // Lookup instance
    let position = match db.get_instance_full(&instance_name) {
        Ok(Some(data)) => data,
        _ => {
            if let Some(stopped) = identity::last_stopped(db, &instance_name) {
                print_already_stopped(db, &instance_name, &stopped);
                return 0;
            }
            eprintln!(
                "Error: {}",
                identity::describe_missing_agent(db, &instance_name)
            );
            return 1;
        }
    };

    // Remote instances are mirrors only. Stopping them remotely would strand the
    // agent from hcom without giving a useful way to recover/control it remotely.
    if is_remote_instance(&position) {
        eprintln!(
            "Error: Remote stop is not supported for '{instance_name}'. Use remote kill or ask the agent to stop itself locally."
        );
        return 1;
    }

    let launcher = resolve_initiator(db, ctx, explicit_name);
    let is_external_stop = !targets.is_empty();
    let reason = if is_external_stop { "external" } else { "self" };

    let display = get_full_name(&position);
    log_info(
        "lifecycle",
        "stop.single",
        &format!("name={instance_name} reason={reason} initiated_by={launcher}"),
    );

    if let Some(note) = stop_one(db, &instance_name, &launcher, reason) {
        println!("{note}");
        return 0;
    }

    if is_subagent_instance(&position) {
        println!("Stopped hcom for subagent {display}.");
    } else {
        println!("Stopped hcom for {display}.");
    }

    if position.background != 0 && !position.background_log_file.is_empty() {
        println!("\nHeadless log: {}", position.background_log_file);
    }

    0
}

/// Stop one instance. A Hermes chat bridge is disconnected instead (an
/// instance stop alone would be undone by its gateway's next sync); returns
/// what that did, to print.
fn stop_one(db: &HcomDb, name: &str, launcher: &str, reason: &str) -> Option<String> {
    let note = crate::hooks::hermes_bridge::disconnect(db, name, launcher);
    if note.is_none() {
        stop_instance(db, name, launcher, reason);
    }
    note
}

fn print_notes(notes: &[String]) {
    for note in notes {
        println!("\n{note}");
    }
}

/// Print a stop preview for any scope (all, tag, or named targets).
fn print_stop_preview(
    db: &HcomDb,
    scope: &str,
    cmd_suffix: &str,
    instances: &[crate::db::InstanceRow],
) {
    let count = instances.len();
    let names: Vec<String> = instances.iter().map(get_full_name).collect();
    let bridge_names: std::collections::HashSet<String> = crate::hooks::hermes_bridge::bridges(db)
        .into_iter()
        .map(|b| b.name)
        .collect();
    let bridged = instances
        .iter()
        .filter(|i| bridge_names.contains(&i.name))
        .count();
    let headless = instances.iter().filter(|i| i.background != 0).count();
    let interactive = count - headless - bridged;
    let instance_list = if count <= 8 {
        names.join(", ")
    } else {
        format!("{} ... (+{} more)", names[..6].join(", "), count - 6)
    };

    println!("\n== STOP {scope} PREVIEW ==");
    println!(
        "This will stop {count} instance{}.\n",
        if count != 1 { "s" } else { "" }
    );
    println!("Instances to stop:\n  {instance_list}\n");
    println!("What happens:");
    println!(
        "  • Headless instances ({headless}): process killed (SIGTERM, then SIGKILL after 2s)"
    );
    println!("  • Interactive instances ({interactive}): notified via TCP (graceful)");
    if bridged > 0 {
        println!(
            "  • Hermes chat bridges ({bridged}): disconnected, nothing killed; /hcom start <name> in the chat reconnects"
        );
    }
    println!("  • All: stopped event logged with snapshot, instance rows deleted");
    println!("  • Subagents: recursively stopped when parent stops\n");
    println!("Instance data preserved in events table (life.stopped with snapshot).\n");
    println!("Add --go flag and run again to proceed:");
    println!("  hcom --go stop {cmd_suffix}\n");
}

/// A stop can leave the PTY process running (tracked as an orphan), so an
/// earlier stop event alone doesn't mean nothing is left to end.
fn print_already_stopped(db: &HcomDb, target: &str, stopped: &identity::StoppedAgent) {
    println!("'{target}' {}", stopped.summary());
    // Match by session, not name: a reused base name must not attribute
    // another incarnation's process to the stop described above.
    if stopped.reason == crate::hooks::hermes_bridge::DISCONNECTED {
        println!(
            "  {}",
            crate::hooks::hermes_bridge::reconnect_hint(&stopped.name)
        );
        return;
    }
    let display = stopped.display_name();
    match crate::commands::kill::find_orphan_for_session(db, &stopped.session_id) {
        Some(orphan) => println!(
            "  Its process is still running (pid {pid}). To end it: hcom kill {pid}",
            pid = orphan.pid
        ),
        None => println!("  To resume: hcom r {display}"),
    }
}
