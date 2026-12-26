//! `hcom list` command — list active instances.
//!
//!
//! Supports: human-readable, --json, --names, --format, -v,
//! single instance query (self/named), full listing with unread counts.

use std::collections::HashMap;

use crate::config::WakePolicy;
use crate::db::{HcomDb, InstanceRow};
use crate::identity;
use crate::identity::{get_full_name, resolve_display_name};
use crate::instance_lifecycle::{
    RECENTLY_STOPPED_WINDOW, cleanup_stale_instances, cleanup_stale_placeholders, format_age,
    get_instance_status,
};
use crate::instances::{is_remote_instance, is_subagent_instance};
use crate::shared::{
    CommandContext, SENDER, ST_LISTENING, shorten_path, shorten_path_max, status_icon,
};

/// Tool label shown in `hcom list`, e.g. `CLAUDE` or `CODEX*`.
///
/// A star means an agent whose delivery depends on local bindings has a
/// missing one: its hooks haven't bound yet (or never will), or its hcom
/// process is gone. Subagents use their parent's session and relay mirrors are
/// bound on their own device, so neither gets a star.
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
struct Bindings {
    session: bool,
    process: bool,
}

impl Bindings {
    fn for_instance(db: &HcomDb, name: &str) -> Self {
        Self {
            session: db.has_session_binding(name),
            process: db.has_process_binding_for_instance(name),
        }
    }
}

fn get_bindings_batch(db: &HcomDb) -> HashMap<String, Bindings> {
    let Ok(mut stmt) = db.conn().prepare(
        "SELECT name,
            EXISTS(SELECT 1 FROM session_bindings WHERE instance_name = instances.name),
            EXISTS(SELECT 1 FROM process_bindings WHERE instance_name = instances.name)
         FROM instances",
    ) else {
        return HashMap::new();
    };
    stmt.query_map([], |row| {
        Ok((
            row.get(0)?,
            Bindings {
                session: row.get(1)?,
                process: row.get(2)?,
            },
        ))
    })
    .ok()
    .into_iter()
    .flatten()
    .filter_map(Result::ok)
    .collect()
}

fn tool_label(bindings: Bindings, data: &InstanceRow) -> String {
    if data.tool == "adhoc" {
        return "AD-HOC".to_string();
    }
    if let Some(platform) = data.launch_context_value("hermes_bridge", "platform") {
        return format!("HERMES:{}", platform.to_uppercase());
    }
    let tool = data.tool.to_uppercase();
    if is_remote_instance(data) || is_subagent_instance(data) {
        return tool;
    }
    if bindings.session && bindings.process {
        tool
    } else {
        format!("{tool}*")
    }
}

/// Binding summary for verbose/detail views: "hooks, process", "hooks", ...
/// An ad-hoc row's session binding only keys its identity (no hooks run).
fn bindings_display(bindings: Bindings, data: &InstanceRow) -> &'static str {
    let session = bindings.session;
    if data.tool == "adhoc" {
        return if session { "session" } else { "none" };
    }
    match (session, bindings.process) {
        (true, true) => "hooks, process",
        (true, false) => "hooks",
        (false, true) => "process",
        (false, false) => "none",
    }
}

/// Parsed arguments for `hcom list`.
#[derive(clap::Parser, Debug)]
#[command(name = "list", about = "List active agents")]
pub struct ListArgs {
    /// Agent name or "self"
    pub name: Option<String>,
    /// Field to extract (used with name)
    pub field: Option<String>,
    /// Show recently stopped agents
    #[arg(long)]
    pub stopped: bool,
    /// JSON output
    #[arg(long)]
    pub json: bool,
    /// Verbose output
    #[arg(short = 'v', long)]
    pub verbose: bool,
    /// Names-only output
    #[arg(long)]
    pub names: bool,
    /// Shell export format
    #[arg(long)]
    pub sh: bool,
    /// Custom format template with {field} placeholders
    #[arg(long)]
    pub format: Option<String>,
    /// Show all (with --stopped)
    #[arg(long)]
    pub all: bool,
    /// Limit results (with --stopped)
    #[arg(long)]
    pub last: Option<usize>,
}

/// Usage is read only for an explicitly selected local agent. `window` is the
/// context window its hooks reported, for transcripts that don't record one.
fn read_usage(
    path: &str,
    tool: &str,
    session_id: Option<&str>,
    window: Option<u64>,
) -> Option<crate::transcript::SessionUsage> {
    if path.is_empty() {
        return None;
    }
    let mut usage = super::transcript::get_transcript(path, tool, 1, false, session_id, false)
        .ok()?
        .usage?;
    usage.context_window = usage.context_window.or(window);
    Some(usage)
}

/// Unread messages, and how many of them are held: sent with `--no-wake`, or
/// kept from waking idle agents by `hcom config wake`.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Unread {
    count: i64,
    held: i64,
}

impl Unread {
    /// Everything unread waits for the next turn, so nothing is stuck. One waking
    /// message brings the rest along.
    fn all_held(self) -> bool {
        self.count > 0 && self.held == self.count
    }

    fn add(&mut self, held: bool) {
        self.count += 1;
        self.held += i64::from(held);
    }

    /// ` +2`, or ` +2 held`; empty when nothing is unread.
    fn badge(self) -> String {
        match self.count {
            0 => String::new(),
            n if self.all_held() => format!(" +{n} held"),
            n => format!(" +{n}"),
        }
    }
}

/// Get unread message count for a single instance.
fn get_unread_count(db: &HcomDb, name: &str, last_event_id: i64) -> Unread {
    let policy = WakePolicy::load();
    let mut unread = Unread::default();
    let Ok(mut stmt) = db.conn().prepare(
        "SELECT COALESCE(json_extract(data, '$.wake') = 0, 0), json_extract(data, '$.intent')
         FROM events WHERE id > ? AND type = 'message'
         AND EXISTS (SELECT 1 FROM json_each(json_extract(data, '$.delivered_to')) WHERE value = ?)",
    ) else {
        return unread;
    };
    let Ok(rows) = stmt.query_map(rusqlite::params![last_event_id, name], |row| {
        Ok((row.get::<_, bool>(0)?, row.get::<_, Option<String>>(1)?))
    }) else {
        return unread;
    };
    for (no_wake, intent) in rows.flatten() {
        unread.add(no_wake || !policy.wakes(intent.as_deref()));
    }
    unread
}

/// Get unread counts for all instances in batch.
fn get_unread_counts_batch(db: &HcomDb, instances: &[InstanceRow]) -> HashMap<String, Unread> {
    let recipients: HashMap<&str, i64> = instances
        .iter()
        .filter(|inst| !is_remote_instance(inst))
        .map(|inst| (inst.name.as_str(), inst.last_event_id))
        .collect();
    let Some(min_cursor) = recipients.values().min() else {
        return HashMap::new();
    };
    let Ok(mut stmt) = db
        .conn()
        .prepare("SELECT id, json_extract(data, '$.delivered_to'), COALESCE(json_extract(data, '$.wake') = 0, 0), json_extract(data, '$.intent') FROM events WHERE type = 'message' AND id > ? ORDER BY id")
    else {
        return HashMap::new();
    };
    let Ok(rows) = stmt.query_map([min_cursor], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, Option<String>>(1)?,
            row.get::<_, bool>(2)?,
            row.get::<_, Option<String>>(3)?,
        ))
    }) else {
        return HashMap::new();
    };
    let policy = WakePolicy::load();
    let mut counts: HashMap<String, Unread> = HashMap::new();
    // Scan the unread tail once. Joining json_each recipients in SQL otherwise
    // makes SQLite re-scan messages per agent, even inside a single statement.
    for row in rows {
        let Ok((id, Some(data), no_wake, intent)) = row else {
            continue;
        };
        let held = no_wake || !policy.wakes(intent.as_deref());
        let Ok(data) = serde_json::from_str::<serde_json::Value>(&data) else {
            continue;
        };
        let Some(delivered_to) = data.as_array() else {
            continue;
        };
        let mut seen = std::collections::HashSet::new();
        for name in delivered_to.iter().filter_map(serde_json::Value::as_str) {
            if let Some(cursor) = recipients.get(name)
                && id > *cursor
                && seen.insert(name)
            {
                counts.entry(name.to_owned()).or_default().add(held);
            }
        }
    }
    counts
}

/// Main entry point for `hcom list` command.
///
/// Returns exit code (0 = success, 1 = error).
pub fn cmd_list(db: &HcomDb, args: &ListArgs, ctx: Option<&CommandContext>) -> i32 {
    // Clean up stale placeholders and instances
    cleanup_stale_placeholders(db);
    let _ = cleanup_stale_instances(db, 3600, 3600);

    let explicit_name = ctx.and_then(|c| c.explicit_name.as_deref());

    // --stopped: show recently stopped instances from life events
    if args.stopped {
        return cmd_list_stopped(db, args);
    }

    let json_output = args.json;
    let verbose_output = args.verbose;
    let names_output = args.names;
    let sh_output = args.sh;
    let format_template = args.format.clone();
    let target_name = args.name.as_deref();
    let field_name = args.field.as_deref();

    // Resolve current instance identity
    let (sender_identity, current_name) = if let Some(id) = ctx.and_then(|c| c.identity.as_ref()) {
        (Some(id.clone()), Some(id.name.clone()))
    } else if let Some(name) = explicit_name {
        match identity::resolve_identity(db, Some(name), None, None, None, None) {
            Ok(id) => {
                let n = id.name.clone();
                (Some(id), Some(n))
            }
            Err(e) => {
                eprintln!("Error: Cannot resolve '{name}': {e}");
                return 1;
            }
        }
    } else {
        identity::resolve_identity(db, None, None, None, None, None)
            .map(|id| {
                let n = id.name.clone();
                (Some(id), Some(n))
            })
            .unwrap_or((None, None))
    };

    // Single instance query: hcom list <name|self> [field] [--json]
    if let Some(target) = target_name {
        let is_self = target == "self";

        if is_self && sender_identity.is_none() {
            eprintln!("Error: Cannot use 'self' without identity. Run 'hcom start' first.");
            return 1;
        }

        let lookup_name = if is_self {
            current_name.clone().unwrap_or_default()
        } else {
            let resolved = resolve_display_name(db, target);
            resolved.unwrap_or_else(|| target.to_string())
        };

        if lookup_name.is_empty() {
            eprintln!("Error: No name to look up.");
            return 1;
        }

        match db.get_instance_full(&lookup_name) {
            Ok(Some(data)) => {
                let mut payload = serde_json::json!({
                    "name": lookup_name,
                    "session_id": data.session_id,
                    "status": data.status,
                    "directory": data.directory,
                    "transcript_path": data.transcript_path,
                    "parent_name": data.parent_name,
                    "agent_id": data.agent_id,
                    "tool": data.tool,
                });

                if is_self
                    && let Some(id) = &sender_identity
                    && let Some(sid) = &id.session_id
                {
                    payload["session_id"] = serde_json::json!(sid);
                }

                let usage = if is_remote_instance(&data) {
                    None
                } else if !sh_output && (field_name.is_none() || field_name == Some("usage")) {
                    read_usage(
                        &data.transcript_path,
                        &data.tool,
                        payload["session_id"].as_str(),
                        data.context_window(),
                    )
                } else {
                    None
                };
                payload["usage"] = serde_json::to_value(&usage).unwrap_or(serde_json::Value::Null);

                if let Some(field) = field_name {
                    println!("{}", extract_field_value(&payload, field));
                } else if sh_output {
                    print_sh_exports(&payload);
                } else if json_output {
                    println!("{}", serde_json::to_string(&payload).unwrap_or_default());
                } else {
                    print_instance_details(db, &data, &lookup_name, usage.as_ref());
                }
                return 0;
            }
            _ => {
                if is_self {
                    let payload = serde_json::json!({
                        "name": lookup_name,
                        "session_id": sender_identity.as_ref().and_then(|id| id.session_id.as_deref()).unwrap_or(""),
                    });
                    if let Some(field) = field_name {
                        println!("{}", extract_field_value(&payload, field));
                    } else if sh_output {
                        print_sh_exports(&payload);
                    } else if json_output {
                        println!("{}", serde_json::to_string(&payload).unwrap_or_default());
                    } else {
                        println!("{lookup_name}");
                    }
                    return 0;
                } else {
                    eprintln!("Error: {}", identity::describe_missing_agent(db, target));
                    return 1;
                }
            }
        }
    }

    // Full listing mode
    let sorted_instances = match db.iter_instances_full() {
        Ok(rows) => rows,
        Err(e) => {
            eprintln!("Error: {e}");
            return 1;
        }
    };

    if names_output {
        for data in &sorted_instances {
            println!("{}", get_full_name(data));
        }
        return 0;
    }

    let unread_counts = get_unread_counts_batch(db, &sorted_instances);
    let binding_counts = get_bindings_batch(db);

    if json_output || format_template.is_some() {
        let mut result_list: Vec<serde_json::Value> = Vec::new();

        for data in &sorted_instances {
            let full_name = get_full_name(data);
            let cs = get_instance_status(data, db);
            let (status, description, age_seconds) = (cs.status, cs.description, cs.age_seconds);

            // Get binding status
            let bindings = binding_counts.get(&data.name).copied().unwrap_or_default();
            let hooks_bound = bindings.session;
            let process_bound = bindings.process;

            // Parse launch_context JSON
            let launch_context: serde_json::Value = data
                .launch_context
                .as_deref()
                .filter(|s| !s.is_empty())
                .and_then(|s| serde_json::from_str(s).ok())
                .unwrap_or(serde_json::json!({}));

            let unread = unread_counts.get(&data.name).copied().unwrap_or_default();
            let payload = serde_json::json!({
                "name": full_name,
                "status": status,
                "status_context": data.status_context,
                "status_detail": data.status_detail,
                "status_age_seconds": age_seconds,
                "description": description,
                "unread_count": unread.count,
                "held_count": unread.held,
                "headless": data.background != 0,
                "session_id": data.session_id.as_deref().unwrap_or(""),
                "directory": data.directory,
                "parent_name": data.parent_name,
                "agent_id": data.agent_id,
                "background_log_file": if data.background_log_file.is_empty() { None } else { Some(&data.background_log_file) },
                "transcript_path": if data.transcript_path.is_empty() { None } else { Some(&data.transcript_path) },
                "created_at": data.created_at,
                "tag": data.tag,
                "tool": data.tool,
                "base_name": data.name,
                "hooks_bound": hooks_bound,
                "process_bound": process_bound,
                "launch_context": launch_context,
            });
            result_list.push(payload);
        }

        if let Some(ref template) = format_template {
            // Validate template keys against first payload (error on unknown fields)
            if let Some(first) = result_list.first()
                && let Some(obj) = first.as_object()
            {
                // Find all {key} placeholders in template
                let mut i = 0;
                let bytes = template.as_bytes();
                while i < bytes.len() {
                    if bytes[i] == b'{'
                        && let Some(end) = template[i + 1..].find('}')
                    {
                        let key = &template[i + 1..i + 1 + end];
                        if !key.is_empty() && !obj.contains_key(key) {
                            eprintln!("Error: unknown field '{{{}}}' in --format template", key);
                            return 1;
                        }
                        i += end + 2;
                        continue;
                    }
                    i += 1;
                }
            }
            for payload in &result_list {
                let obj = payload.as_object().unwrap();
                let mut line = template.clone();
                for (key, val) in obj {
                    let replacement = match val {
                        serde_json::Value::String(s) => s.clone(),
                        serde_json::Value::Null => String::new(),
                        other => other.to_string(),
                    };
                    line = line.replace(&format!("{{{key}}}"), &replacement);
                }
                println!("{line}");
            }
        } else {
            println!(
                "{}",
                serde_json::to_string(&result_list).unwrap_or_default()
            );
        }
        return 0;
    }

    // Human-readable output
    let display_name = if let Some(ref name) = current_name {
        if name != SENDER {
            if let Ok(Some(data)) = db.get_instance_full(name) {
                get_full_name(&data)
            } else {
                name.clone()
            }
        } else {
            name.clone()
        }
    } else {
        String::new()
    };

    if !display_name.is_empty() {
        println!("Your name: {display_name}");
    } else {
        println!("Your name: (not participating)");
    }
    match WakePolicy::load() {
        WakePolicy::On => {}
        WakePolicy::Off => {
            println!("Wake: off (messages wait for an idle agent's next turn or tool call)")
        }
        policy => println!(
            "Wake: {policy} (other intents wait for an idle agent's next turn or tool call)"
        ),
    }
    println!();

    // Check if multiple tool types exist
    let mut tool_types = std::collections::HashSet::new();
    for data in &sorted_instances {
        tool_types.insert(data.tool.clone());
    }
    let show_tool = tool_types.len() > 1;

    // Check if multiple directories
    let mut directories = std::collections::HashSet::new();
    for data in &sorted_instances {
        if !data.directory.is_empty() {
            directories.insert(data.directory.clone());
        }
    }

    // Compute name column width
    let mut max_name_len = 0;
    for data in &sorted_instances {
        let mut n = get_full_name(data).len();
        if data.background != 0 {
            n += 11; // " [headless]"
        }
        if is_remote_instance(data) {
            n += 9; // " [remote]"
        }
        n += unread_counts
            .get(&data.name)
            .copied()
            .unwrap_or_default()
            .badge()
            .len();
        max_name_len = max_name_len.max(n);
    }
    let name_col_width = (max_name_len + 2).max(14);

    for data in &sorted_instances {
        let name = get_full_name(data);
        let cs = get_instance_status(data, db);
        let (status, age_str, description) = (cs.status, cs.age_string, cs.description);
        let icon = status_icon(&status);

        let age_display = if age_str == "now" {
            age_str.clone()
        } else if !age_str.is_empty() {
            format!("{age_str} ago")
        } else {
            String::new()
        };

        let desc_sep = if !description.is_empty() { ": " } else { "" };

        let tool_prefix = if show_tool {
            let padded = format!(
                "[{}]",
                tool_label(
                    binding_counts.get(&data.name).copied().unwrap_or_default(),
                    data
                )
            );
            // Long labels (HERMES:TELEGRAM) still get a separating space.
            let width = padded.chars().count().max(9) + 1;
            format!("{padded:<width$}")
        } else {
            String::new()
        };

        // Badges
        let headless_badge = if data.background != 0 {
            " [headless]"
        } else {
            ""
        };
        let remote_badge = if is_remote_instance(data) {
            " [remote]"
        } else {
            ""
        };

        // Unread
        let unread_str = unread_counts
            .get(&data.name)
            .copied()
            .unwrap_or_default()
            .badge();

        // Listening-since suffix: show idle duration for listening agents idle >= 60s
        let listening_since = if status == ST_LISTENING && cs.age_seconds >= 60 {
            format!(" since {}", format_age(cs.age_seconds))
        } else {
            String::new()
        };

        // Subagent timeout marker: show countdown when < 10s remaining
        let timeout_marker = if status == ST_LISTENING && data.parent_session_id.is_some() {
            let timeout = if let Some(ref parent_name) = data.parent_name {
                db.get_instance_full(parent_name)
                    .ok()
                    .flatten()
                    .and_then(|p| p.subagent_timeout)
            } else {
                None
            }
            .unwrap_or_else(|| crate::config::load_config_snapshot().core.subagent_timeout);
            let remaining = timeout.saturating_sub(cs.age_seconds);
            if remaining > 0 && remaining < 10 {
                format!(" \u{23f1} {remaining}s")
            } else {
                String::new()
            }
        } else {
            String::new()
        };

        let name_part = format!("{name}{headless_badge}{remote_badge}{unread_str}");
        let status_text =
            format!("{age_display}{desc_sep}{description}{listening_since}{timeout_marker}");

        println!(
            "{tool_prefix}{icon} {name_part:<width$}{status_text}",
            width = name_col_width
        );

        if verbose_output {
            let session_id = data.session_id.as_deref().unwrap_or("(none)");
            let directory_display = if data.directory.is_empty() {
                "(none)".to_string()
            } else {
                shorten_path_max(&data.directory, 60)
            };
            let parent = data.parent_name.as_deref().unwrap_or("(none)");
            let tool_display = if data.tool == "adhoc" {
                "ad-hoc"
            } else {
                &data.tool
            };

            let created_str = if data.created_at > 0.0 {
                let now = crate::shared::time::now_epoch_f64();
                let age_f = now - data.created_at;
                // format_age takes i64 where 0 → "now". Use f64 threshold
                // so sub-second ages display as "0s" instead of "now".
                let age_str = if age_f <= 0.0 {
                    "now".to_string()
                } else {
                    let secs = age_f as i64;
                    if secs < 60 {
                        format!("{secs}s")
                    } else {
                        format_age(secs)
                    }
                };
                format!("{age_str} ago")
            } else {
                "(unknown)".to_string()
            };

            println!("    session_id:   {session_id}");
            println!("    tool:         {tool_display}");
            println!("    created:      {created_str}");
            println!("    directory:    {directory_display}");

            if parent != "(none)" {
                println!("    parent:       {parent}");
                let agent_id = data.agent_id.as_deref().unwrap_or("(none)");
                println!("    agent_id:     {agent_id}");
            }

            // Binding status
            println!(
                "    bindings:     {}",
                bindings_display(
                    binding_counts.get(&data.name).copied().unwrap_or_default(),
                    data
                )
            );

            let transcript = if data.transcript_path.is_empty() {
                "(none)".to_string()
            } else {
                shorten_path_max(&data.transcript_path, 60)
            };
            if data.background != 0 && !data.background_log_file.is_empty() {
                println!(
                    "    headless log: {}",
                    shorten_path_max(&data.background_log_file, 60)
                );
            }
            println!("    transcript:   {transcript}");

            if !data.status_detail.is_empty() {
                let detail = if data.status_detail.len() > 60 {
                    let end = (0..=60)
                        .rev()
                        .find(|&i| data.status_detail.is_char_boundary(i))
                        .unwrap_or(0);
                    format!("{}...", &data.status_detail[..end])
                } else {
                    data.status_detail.clone()
                };
                println!("    detail:       {detail}");
                if let Some(cmd) = crate::relay::preview_fetch_command(&data.status_detail) {
                    println!("    full detail:  {cmd}");
                }
            }
            println!();
        }
    }

    if sorted_instances.is_empty() {
        println!("No active agents. Launch one with: hcom claude");
    }

    // Recently stopped summary
    let active_names: std::collections::HashSet<String> =
        sorted_instances.iter().map(|d| d.name.clone()).collect();
    let recently_stopped = get_recently_stopped(db, &active_names);
    if !recently_stopped.is_empty() {
        let names = if recently_stopped.len() <= 5 {
            recently_stopped.join(", ")
        } else {
            format!(
                "{} +{}",
                recently_stopped[..5].join(", "),
                recently_stopped.len() - 5
            )
        };
        println!("\nRecently stopped (10m): {names}");
        println!("  -> hcom list --stopped [name]");
    }

    // Hint about archives if no instances
    if sorted_instances.is_empty() {
        let archive_dir = crate::paths::hcom_dir().join("archive");
        if archive_dir.exists()
            && let Ok(entries) = std::fs::read_dir(&archive_dir)
        {
            let archive_count = entries
                .filter_map(|e| e.ok())
                .filter(|e| {
                    e.file_name()
                        .to_str()
                        .map(|s| s.starts_with("session-"))
                        .unwrap_or(false)
                })
                .count();
            if archive_count > 0 {
                let plural = if archive_count != 1 { "s" } else { "" };
                println!("({archive_count} archived session{plural} - run: hcom archive)");
            }
        }
    }

    0
}

fn print_instance_details(
    db: &HcomDb,
    data: &InstanceRow,
    display_name: &str,
    usage: Option<&crate::transcript::SessionUsage>,
) {
    let cs = get_instance_status(data, db);
    let status = cs.status;

    // Status line construction
    let status_line = if data.status_context.is_empty() {
        status.clone()
    } else {
        format!("{status} ({})", data.status_context)
    };

    println!("{display_name}:");

    // Core Identity
    let headless_str = if data.background != 0 {
        " (Headless)"
    } else {
        ""
    };
    let tool_display = if data.tool == "adhoc" {
        "ad-hoc"
    } else {
        &data.tool
    };
    println!("  Tool:        {tool_display}{headless_str}");

    if let Some(ref term) = data
        .terminal_preset_effective
        .as_ref()
        .or(data.terminal_preset_requested.as_ref())
        && !term.is_empty()
    {
        println!("  Terminal:    {term}");
    }

    let session_id = data.session_id.as_deref().unwrap_or("(none)");
    println!("  Session:     {session_id}");

    if let Some(ref tag) = data.tag
        && !tag.is_empty()
    {
        println!("  Tag:         {tag}");
    }

    // Status & Connection
    println!("  Status:      {status_line}");
    if !data.status_detail.is_empty() {
        println!("  Detail:      {}", data.status_detail);
    }

    // Uptime and Age
    let now = crate::shared::time::now_epoch_f64();
    if data.status_time > 0 {
        let state_age = now - (data.status_time as f64);
        if state_age > 0.0 {
            println!("  State Age:   {}", format_age(state_age as i64));
        }
    }
    if data.created_at > 0.0 {
        let uptime = now - data.created_at;
        if uptime > 0.0 {
            println!("  Uptime:      {}", format_age(uptime as i64));
        }
    }

    // Unread Count
    let unread = get_unread_count(db, &data.name, data.last_event_id);
    if unread.count > 0 {
        let s = if unread.count == 1 { "" } else { "s" };
        let held = if unread.all_held() {
            " (held until its next turn or tool call)"
        } else {
            ""
        };
        println!("  Unread:      {} message{s}{held}", unread.count);
    }

    // Bindings
    println!(
        "  Bindings:    {}",
        bindings_display(Bindings::for_instance(db, &data.name), data)
    );
    if let Some(port) = db.get_notify_endpoint_port(&data.name, "plugin") {
        println!("  Plugin:      wake port {port}");
    }

    if let Some(pid) = data.pid {
        println!("  PID:         {pid}");
    }

    // Hierarchy
    if let Some(ref parent) = data.parent_name
        && !parent.is_empty()
    {
        println!("  Parent:      {parent}");
        if let Some(ref agent_id) = data.agent_id
            && !agent_id.is_empty()
        {
            println!("  Agent ID:    {agent_id}");
        }

        // Subagent Timeout
        let timeout = data
            .subagent_timeout
            .unwrap_or_else(|| crate::config::load_config_snapshot().core.subagent_timeout);
        let remaining = timeout.saturating_sub(cs.age_seconds);
        if status == ST_LISTENING && remaining > 0 {
            println!("  Timeout:     {}s remaining", remaining);
        }
    }

    // Paths
    println!("  Directory:   {}", shorten_path_max(&data.directory, 80));

    if !data.transcript_path.is_empty() {
        println!("  Transcript:  {}", shorten_path(&data.transcript_path));
    }
    if let Some(usage) = usage {
        println!("  Usage:       {}", crate::transcript::format_usage(usage));
    }

    if data.background != 0 && !data.background_log_file.is_empty() {
        println!("  Log File:    {}", shorten_path(&data.background_log_file));
    }
}

/// Extract a field value from a JSON payload, normalizing booleans to "1"/"0".
fn extract_field_value(payload: &serde_json::Value, field: &str) -> String {
    match payload.get(field) {
        Some(serde_json::Value::Bool(b)) => if *b { "1" } else { "0" }.to_string(),
        Some(serde_json::Value::String(s)) => s.clone(),
        Some(serde_json::Value::Null) => String::new(),
        Some(other) => other.to_string(),
        None => String::new(),
    }
}

/// Print shell-export format for `hcom list --sh`.
fn print_sh_exports(payload: &serde_json::Value) {
    let name = payload.get("name").and_then(|v| v.as_str()).unwrap_or("");
    let session_id = payload
        .get("session_id")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let status = payload
        .get("status")
        .and_then(|v| v.as_str())
        .unwrap_or("unknown");
    let directory = payload
        .get("directory")
        .and_then(|v| v.as_str())
        .unwrap_or("");

    println!("export HCOM_INSTANCE_NAME={}", shell_quote(name));
    println!("export HCOM_SID={}", shell_quote(session_id));
    println!("export HCOM_STATUS={}", shell_quote(status));
    println!("export HCOM_DIRECTORY={}", shell_quote(directory));
}

use crate::tools::args_common::shell_quote;

/// `hcom list --stopped [name] [--all] [--last N]` — show stopped instances from life events.
/// Without a name: shows recent stopped (default last 20, use --all for unlimited).
/// With a name: shows details for that specific stopped instance.
fn cmd_list_stopped(db: &HcomDb, args: &ListArgs) -> i32 {
    use rusqlite::params;

    let show_all = args.all;
    let last_n: usize = args.last.unwrap_or(20);
    let filter_name = args.name.as_deref();

    let now = crate::shared::time::now_epoch_f64();

    let limit = if show_all { 10000 } else { last_n };

    let (query, param) = if let Some(name) = filter_name {
        let name = crate::identity::resolve_display_name_or_stopped(db, name)
            .unwrap_or_else(|| name.to_string());
        // Fix: fetch up to 10000 events for named instance (was LIMIT 1)
        (
            "SELECT instance, timestamp, data FROM events
             WHERE type = 'life' AND json_extract(data, '$.action') = 'stopped'
             AND instance = ?
             ORDER BY id DESC LIMIT 10000"
                .to_string(),
            name,
        )
    } else {
        (
            format!(
                "SELECT instance, timestamp, data FROM events
                 WHERE type = 'life' AND json_extract(data, '$.action') = 'stopped'
                 ORDER BY id DESC LIMIT {limit}"
            ),
            String::new(),
        )
    };

    let Ok(mut stmt) = db.conn().prepare(&query) else {
        eprintln!("Error: failed to query stopped events");
        return 1;
    };

    struct StoppedEntry {
        instance: String,
        timestamp: String,
        data: String,
    }

    let row_mapper = |row: &rusqlite::Row| -> rusqlite::Result<StoppedEntry> {
        Ok(StoppedEntry {
            instance: row.get(0)?,
            timestamp: row.get(1)?,
            data: row.get(2)?,
        })
    };

    let entries: Vec<StoppedEntry> = if filter_name.is_some() {
        stmt.query_map(params![param], row_mapper)
    } else {
        stmt.query_map([], row_mapper)
    }
    .ok()
    .into_iter()
    .flatten()
    .filter_map(|r| r.ok())
    .collect();

    if entries.is_empty() {
        match (args.json || args.field.is_some(), filter_name) {
            (true, Some(name)) => {
                let payload = serde_json::json!({"name": name, "stopped": false});
                match &args.field {
                    Some(field) => println!("{}", extract_field_value(&payload, field)),
                    None => println!("{payload}"),
                }
            }
            (true, None) => println!("[]"),
            (false, Some(name)) => println!("No stopped events found for '{name}'"),
            (false, None) => println!("No stopped agents"),
        }
        return 0;
    }

    if filter_name.is_some() {
        // Detailed view for a single instance (show all stop events, not just 1)
        let entry = &entries[0];
        let data: serde_json::Value = serde_json::from_str(&entry.data).unwrap_or_default();
        let snapshot = &data["snapshot"];
        let usage = read_usage(
            snapshot["transcript_path"].as_str().unwrap_or(""),
            snapshot["tool"].as_str().unwrap_or(""),
            snapshot["session_id"].as_str(),
            None,
        );
        if args.json || args.field.is_some() {
            let mut payload = snapshot.clone();
            if !payload.is_object() {
                payload = serde_json::json!({});
            }
            payload["name"] = serde_json::json!(entry.instance);
            // The stop can be an old one: the agent may have been resumed since.
            // A row can also outlive a stop, as after `/new`.
            let running = matches!(
                db.get_instance_full(&entry.instance),
                Ok(Some(row)) if !row.status_context.starts_with("exit:")
            );
            payload["stopped"] = serde_json::json!(!running);
            payload["usage"] = serde_json::to_value(&usage).unwrap_or(serde_json::Value::Null);
            if let Some(field) = &args.field {
                println!("{}", extract_field_value(&payload, field));
            } else {
                println!("{}", payload);
            }
            return 0;
        }
        println!("Stopped: {}", entry.instance);
        println!("  Time:       {}", entry.timestamp);
        if let Some(by) = data["by"].as_str() {
            println!("  By:         {by}");
        }
        if let Some(reason) = data["reason"].as_str() {
            println!("  Reason:     {reason}");
        }
        if let Some(code) = data["exit_code"].as_i64() {
            println!("  Exit code:  {code}");
        }
        if let Some(tool) = snapshot["tool"].as_str() {
            println!("  Tool:       {tool}");
        }
        if let Some(tag) = snapshot["tag"].as_str()
            && !tag.is_empty()
        {
            println!("  Tag:        {tag}");
        }
        if let Some(dir) = snapshot["directory"].as_str() {
            println!("  Directory:  {dir}");
        }
        if let Some(sid) = snapshot["session_id"].as_str()
            && !sid.is_empty()
        {
            println!("  Session:    {sid}");
        }
        if let Some(tp) = snapshot["transcript_path"].as_str()
            && !tp.is_empty()
        {
            println!("  Transcript: {tp}");
        }
        if let Some(usage) = &usage {
            println!("  Usage:      {}", crate::transcript::format_usage(usage));
        }
        let output = data["output"].as_str().unwrap_or("");
        print!("{}", crate::identity::last_output_block(output));
        println!("\n  Resume: hcom r {}", entry.instance);

        // Show history if multiple stop events
        if entries.len() > 1 {
            println!("\n  Stop history ({} events):", entries.len());
            for (i, e) in entries.iter().enumerate() {
                let d: serde_json::Value = serde_json::from_str(&e.data).unwrap_or_default();
                let reason = d["reason"].as_str().unwrap_or("");
                let by = d["by"].as_str().unwrap_or("");
                let age = if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(&e.timestamp) {
                    let event_epoch = dt.timestamp() as f64;
                    format_age((now - event_epoch) as i64)
                } else {
                    e.timestamp.clone()
                };
                let by_part = if by.is_empty() {
                    String::new()
                } else {
                    format!(" by:{by}")
                };
                let marker = if i == 0 { " (latest)" } else { "" };
                println!("    {age} ago  [{reason}{by_part}]{marker}");
            }
        }
    } else if args.json {
        let rows: Vec<_> = entries
            .iter()
            .map(|entry| {
                let data: serde_json::Value = serde_json::from_str(&entry.data).unwrap_or_default();
                let snapshot = &data["snapshot"];
                serde_json::json!({
                    "name": entry.instance,
                    "timestamp": entry.timestamp,
                    "tool": snapshot["tool"].as_str().unwrap_or("?"),
                    "tag": snapshot["tag"].as_str().unwrap_or(""),
                    "reason": data["reason"].as_str().unwrap_or(""),
                    "by": data["by"].as_str().unwrap_or(""),
                    "directory": snapshot["directory"].as_str().unwrap_or(""),
                })
            })
            .collect();
        println!("{}", serde_json::Value::Array(rows));
    } else {
        // Summary table
        let header = if show_all {
            format!("Stopped agents (all, showing {}):", entries.len())
        } else {
            format!("Stopped agents (last {last_n}):")
        };
        println!("{header}\n");
        for entry in &entries {
            let data: serde_json::Value = serde_json::from_str(&entry.data).unwrap_or_default();
            let snapshot = &data["snapshot"];
            let tool = snapshot["tool"].as_str().unwrap_or("?");
            let tag = snapshot["tag"].as_str().unwrap_or("");
            let reason = data["reason"].as_str().unwrap_or("");
            let by = data["by"].as_str().unwrap_or("");
            // Parse timestamp for age
            let age = if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(&entry.timestamp) {
                let event_epoch = dt.timestamp() as f64;
                format_age((now - event_epoch) as i64)
            } else {
                entry.timestamp.clone()
            };
            let dir = snapshot["directory"].as_str().unwrap_or("");
            let tag_part = if tag.is_empty() {
                String::new()
            } else {
                format!(" tag:{tag}")
            };
            let by_part = if by.is_empty() {
                String::new()
            } else {
                format!(" by:{by}")
            };
            let dir_part = if dir.is_empty() {
                String::new()
            } else {
                format!("  {}", shorten_path_max(dir, 40))
            };
            println!(
                "  {} ({tool}{tag_part}) {age} ago  [{reason}{by_part}]{dir_part}",
                entry.instance
            );
        }
        if !show_all {
            println!("\n  --all: show all  |  --last N: show last N");
        }
        println!("  Details: hcom list --stopped <name>");
        println!("  Resume:  hcom r <name>");
    }

    0
}

/// Get names of recently stopped instances (within 10 minutes).
fn get_recently_stopped(
    db: &HcomDb,
    exclude_active: &std::collections::HashSet<String>,
) -> Vec<String> {
    let now = crate::shared::time::now_epoch_f64();
    let cutoff = now - RECENTLY_STOPPED_WINDOW;
    let cutoff_ts = chrono::DateTime::from_timestamp(cutoff as i64, 0)
        .map(|dt| dt.format("%Y-%m-%dT%H:%M:%S").to_string())
        .unwrap_or_default();

    let Ok(mut stmt) = db.conn().prepare(
        "SELECT DISTINCT instance FROM events
         WHERE type = 'life' AND json_extract(data, '$.action') = 'stopped'
         AND timestamp > ?
         ORDER BY id DESC",
    ) else {
        return vec![];
    };

    stmt.query_map(rusqlite::params![cutoff_ts], |row| row.get::<_, String>(0))
        .ok()
        .into_iter()
        .flatten()
        .filter_map(|r| r.ok())
        .filter(|name| !exclude_active.contains(name))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn named_usage_reads_whole_session_and_preserves_missing_data() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.jsonl");
        std::fs::write(&path, concat!(
            "{\"type\":\"user\",\"message\":{\"content\":\"first\"}}\n",
            "{\"type\":\"assistant\",\"message\":{\"id\":\"one\",\"content\":[],\"usage\":{\"input_tokens\":10,\"output_tokens\":5}}}\n",
            "{\"type\":\"user\",\"message\":{\"content\":\"second\"}}\n",
            "{\"type\":\"assistant\",\"message\":{\"id\":\"two\",\"content\":[],\"usage\":{\"input_tokens\":20,\"output_tokens\":7}}}\n"
        )).unwrap();
        let usage = read_usage(path.to_str().unwrap(), "claude", None, None).unwrap();
        assert_eq!(usage.tokens.input, 30);
        assert_eq!(usage.tokens.output, 12);
        assert_eq!(usage.context_tokens, Some(20));
        assert_eq!(usage.context_window, None);
        assert_eq!(usage.cost_usd, None);
        let usage = read_usage(path.to_str().unwrap(), "claude", None, Some(200)).unwrap();
        assert_eq!(usage.context_window, Some(200), "reported by hooks");
        assert!(read_usage("", "claude", None, None).is_none());
        std::fs::write(&path, "").unwrap();
        assert!(read_usage(path.to_str().unwrap(), "claude", None, None).is_none());
    }

    fn test_db() -> HcomDb {
        let dir = tempfile::tempdir().unwrap();
        let db = HcomDb::open_raw(&dir.path().join("test.db")).unwrap();
        db.init_db().unwrap();
        std::mem::forget(dir);
        db
    }

    #[test]
    fn unread_batch_preserves_cursors_recipients_and_duplicate_semantics() {
        let db = test_db();
        for (name, origin) in [
            ("full", None),
            ("pend", None),
            ("none", None),
            ("remo", Some("dev-1")),
        ] {
            db.conn()
                .execute(
                    "INSERT INTO instances (name, tool, origin_device_id, created_at) VALUES (?, 'codex', ?, 0)",
                    rusqlite::params![name, origin],
                )
                .unwrap();
        }
        let first = db
            .log_event(
                "message",
                "sender",
                &serde_json::json!({"delivered_to": ["full", "pend", "remo"]}),
            )
            .unwrap();
        db.log_event(
            "status",
            "sender",
            &serde_json::json!({"delivered_to": ["full"]}),
        )
        .unwrap();
        db.log_event(
            "message",
            "sender",
            &serde_json::json!({"delivered_to": ["full", "full", "pend", "remo"], "wake": false}),
        )
        .unwrap();
        db.log_event("message", "sender", &serde_json::json!({}))
            .unwrap();
        db.log_event(
            "message",
            "sender",
            &serde_json::json!({"delivered_to": []}),
        )
        .unwrap();
        db.conn()
            .execute(
                "UPDATE instances SET last_event_id = ? WHERE name = 'full'",
                [first],
            )
            .unwrap();
        let instances = db.iter_instances_full().unwrap();
        let counts = get_unread_counts_batch(&db, &instances);
        assert_eq!(counts.len(), 2);
        assert_eq!(counts["full"], Unread { count: 1, held: 1 });
        assert_eq!(counts["pend"], Unread { count: 2, held: 1 });
        assert_eq!(counts["full"].badge(), " +1 held");
        assert_eq!(counts["pend"].badge(), " +2", "the first one wakes it");
        for inst in instances.iter().filter(|inst| !is_remote_instance(inst)) {
            assert_eq!(
                counts.get(&inst.name).copied().unwrap_or_default(),
                get_unread_count(&db, &inst.name, inst.last_event_id)
            );
        }
        assert!(get_unread_counts_batch(&db, &[]).is_empty());
        let remote: Vec<_> = instances.into_iter().filter(is_remote_instance).collect();
        assert!(get_unread_counts_batch(&db, &remote).is_empty());
    }

    #[test]
    fn binding_batch_matches_individual_checks_with_multiple_bindings() {
        let db = test_db();
        for name in ["full", "hook", "proc", "none"] {
            db.conn()
                .execute(
                    "INSERT INTO instances (name, tool, created_at) VALUES (?, 'codex', 0)",
                    [name],
                )
                .unwrap();
        }
        db.set_session_binding("s1", "full").unwrap();
        db.set_session_binding("s2", "full").unwrap();
        db.set_process_binding("p1", "s1", "full").unwrap();
        db.set_process_binding("p2", "s2", "full").unwrap();
        db.set_session_binding("s3", "hook").unwrap();
        db.set_process_binding("p3", "", "proc").unwrap();
        let bindings = get_bindings_batch(&db);
        assert_eq!(bindings.len(), 4);
        for name in ["full", "hook", "proc", "none"] {
            assert_eq!(bindings[name], Bindings::for_instance(&db, name));
        }
    }

    #[test]
    #[ignore = "manual unread-count scaling benchmark"]
    fn benchmark_unread_counts_batch() {
        for (agents, base_cursor, body_size) in [
            (10, 9000, 16),
            (100, 9000, 16),
            (500, 9000, 16),
            (10, 0, 4096),
        ] {
            let db = test_db();
            db.conn().execute_batch("BEGIN").unwrap();
            for i in 0..agents {
                db.conn()
                    .execute(
                        "INSERT INTO instances (name, tool, last_event_id, created_at) VALUES (?, 'codex', ?, 0)",
                        rusqlite::params![format!("agent{i}"), base_cursor + if base_cursor > 0 { i % 500 } else { 0 }],
                    )
                    .unwrap();
            }
            for id in 1..=10000 {
                let data = serde_json::json!({"delivered_to": [format!("agent{}", id % agents), format!("agent{}", (id + 1) % agents)], "text": "x".repeat(body_size)});
                db.conn().execute("INSERT INTO events (id, timestamp, type, instance, data) VALUES (?, '2026-01-01', 'message', 'sender', ?)",
                    rusqlite::params![id, data.to_string()]).unwrap();
            }
            db.conn().execute_batch("COMMIT").unwrap();
            let instances = db.iter_instances_full().unwrap();
            let start = std::time::Instant::now();
            let old: HashMap<_, _> = instances
                .iter()
                .filter_map(|inst| {
                    let count = get_unread_count(&db, &inst.name, inst.last_event_id);
                    (count.count > 0).then(|| (inst.name.clone(), count))
                })
                .collect();
            let old_time = start.elapsed();
            let start = std::time::Instant::now();
            let new = get_unread_counts_batch(&db, &instances);
            let new_time = start.elapsed();
            assert_eq!(old, new);
            println!(
                "{agents} agents / 10000 messages / cursor {base_cursor} / body {body_size} bytes: per-agent {old_time:?}, batch {new_time:?}"
            );
        }
    }

    fn label(db: &HcomDb, name: &str) -> String {
        tool_label(
            get_bindings_batch(db)
                .get(name)
                .copied()
                .unwrap_or_default(),
            &db.get_instance_full(name).unwrap().unwrap(),
        )
    }

    #[test]
    fn tool_label_stars_only_local_roots_missing_a_binding() {
        let db = test_db();
        for (name, tool, parent, origin) in [
            ("full", "claude", None, None),
            ("pend", "codex", None, None),
            ("hook", "gemini", None, None),
            ("subx", "claude", Some("full"), None),
            ("remo", "claude", None, Some("dev-1")),
            ("adho", "adhoc", None, None),
        ] {
            db.conn()
                .execute(
                    "INSERT INTO instances (name, tool, parent_name, origin_device_id, created_at)
                     VALUES (?, ?, ?, ?, 1000.0)",
                    rusqlite::params![name, tool, parent, origin],
                )
                .unwrap();
        }
        db.set_session_binding("s-full", "full").unwrap();
        db.set_process_binding("p-full", "s-full", "full").unwrap();
        db.set_process_binding("p-pend", "", "pend").unwrap();
        db.set_session_binding("s-hook", "hook").unwrap();
        db.set_session_binding("s-adho", "adho").unwrap();

        assert_eq!(label(&db, "full"), "CLAUDE");
        assert_eq!(label(&db, "pend"), "CODEX*");
        assert_eq!(label(&db, "hook"), "GEMINI*");
        assert_eq!(label(&db, "subx"), "CLAUDE");
        assert_eq!(label(&db, "remo"), "CLAUDE");
        assert_eq!(label(&db, "adho"), "AD-HOC");

        let bindings = |name| {
            bindings_display(
                get_bindings_batch(&db)
                    .get(name)
                    .copied()
                    .unwrap_or_default(),
                &db.get_instance_full(name).unwrap().unwrap(),
            )
        };
        assert_eq!(bindings("full"), "hooks, process");
        assert_eq!(bindings("pend"), "process");
        assert_eq!(bindings("subx"), "none");
        assert_eq!(bindings("adho"), "session");
    }
}
