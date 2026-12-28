//! Start command: `hcom start [--name <agent-id>] [--as <name>] [--orphan <name|pid>]`
//!
//! Runs inside an already-running tool session rather than launching a new one.
//! Used for adhoc/manual setup, identity rebinding, and orphan recovery:
//! - Bare start: bind a launched session late, or create an adhoc instance
//! - `--name <agent-id>`: register a subagent (a router-level global flag, not
//!   parsed by `StartArgs` — resolved in `run()` via `flags.name`)
//! - `--orphan`: recover orphaned PTY process
//! - `--as`: rebind session identity

use anyhow::{Result, bail};
use serde_json::json;
use std::collections::HashMap;
use std::path::PathBuf;

use crate::bootstrap;
use crate::claude_actor;
use crate::db::{HcomDb, InstanceRow};
use crate::identity;
use crate::instance_binding;
use crate::instance_lifecycle as lifecycle;
use crate::instance_names;
use crate::instances;
use crate::log::log_info;
use crate::paths;
use crate::pidtrack;
use crate::router::GlobalFlags;
use crate::shared::constants::ST_ACTIVE;
use crate::shared::context::HcomContext;

/// Parsed arguments for `hcom start`.
#[derive(clap::Parser, Debug)]
#[command(name = "start", about = "Start hcom participation")]
pub struct StartArgs {
    /// Rebind to a different instance name
    #[arg(long = "as")]
    pub as_name: Option<String>,
    /// Recover orphaned PTY process by name or PID
    #[arg(long)]
    pub orphan: Option<String>,
}

/// Run the start command.
pub fn run(argv: &[String], flags: &GlobalFlags) -> Result<i32> {
    // Filter out global flags already consumed by the router (start, --name X, --go)
    let mut filtered = vec!["start".to_string()];
    let mut skip_next = false;
    for arg in argv {
        if skip_next {
            skip_next = false;
            continue;
        }
        match arg.as_str() {
            "start" | "--go" => continue,
            "--name" => {
                skip_next = true;
                continue;
            }
            _ => filtered.push(arg.clone()),
        }
    }

    use clap::Parser;
    let start_args = match StartArgs::try_parse_from(&filtered) {
        Ok(a) => a,
        Err(e) => return Ok(crate::commands::help::clap_usage_error("start", &e)),
    };

    let orphan_target = start_args.orphan;
    let rebind_target = start_args.as_name;

    let db = HcomDb::open()?;
    let hcom_dir = paths::hcom_dir();

    let ctx = HcomContext::from_os();
    let verified_actor = claude_actor::resolve_env_actor(&db).map_err(anyhow::Error::new)?;
    if let (Some(actor), Some(name)) = (verified_actor.as_ref(), flags.name.as_deref()) {
        claude_actor::ensure_explicit_matches(&db, actor, name).map_err(anyhow::Error::new)?;
    }

    let requested_name = flags
        .name
        .as_deref()
        .map(|name| identity::resolve_display_name(&db, name).unwrap_or_else(|| name.to_string()));

    // A verified child actor can only promote/use its existing row. It cannot
    // rebind or recover another identity, and it does not need --name.
    if let Some(actor) = verified_actor.as_ref()
        && let Some(actor_row) = db.get_instance_full(&actor.name)?
        && instances::is_subagent_instance(&actor_row)
    {
        if rebind_target.is_some() {
            println!("[HCOM] Subagents cannot use --as. End your turn.");
            return Ok(1);
        }
        if orphan_target.is_some() {
            println!("[HCOM] Subagents cannot use --orphan. End your turn.");
            return Ok(1);
        }
        return start_subagent(&db, &actor_row);
    }

    // Without a capability, retain the ordinary manual fallback. A direct
    // indexed child lookup supports the documented --name <agent-id> form
    // without scanning duplicated parent JSON.
    let subagent_via_name = if verified_actor.is_none() {
        requested_name
            .as_deref()
            .and_then(|id| detect_subagent(&db, id))
    } else {
        None
    };
    let subagent_via_as = if verified_actor.is_none() {
        rebind_target
            .as_deref()
            .and_then(|id| detect_subagent(&db, id))
    } else {
        None
    };

    if subagent_via_as.is_some() || (subagent_via_name.is_some() && rebind_target.is_some()) {
        println!("[HCOM] Subagents cannot change identity. End your turn.");
        return Ok(1);
    }

    if let Some(orphan) = orphan_target {
        return start_from_orphan(&db, &hcom_dir, &orphan, &ctx);
    }

    if let Some(rebind) = rebind_target {
        let current_name = verified_actor
            .as_ref()
            .map(|actor| actor.name.as_str())
            .or(requested_name.as_deref());
        return start_rebind(&db, &rebind, &ctx, current_name);
    }

    if let Some(subagent) = subagent_via_name {
        return start_subagent(&db, &subagent);
    }

    // A verified root actor stays the root even while children exist.
    let effective_name = verified_actor
        .as_ref()
        .map(|actor| actor.name.as_str())
        .or(requested_name.as_deref());
    start_bare(&db, &ctx, effective_name)
}

/// Resolve a live child row directly by agent_id (or by its exact row name).
fn detect_subagent(db: &HcomDb, check_id: &str) -> Option<InstanceRow> {
    let name = db
        .get_instance_by_agent_id(check_id)
        .ok()
        .flatten()
        .unwrap_or_else(|| check_id.to_string());
    let row = db.get_instance_full(&name).ok().flatten()?;
    row.parent_name.as_ref().filter(|name| !name.is_empty())?;
    Some(row)
}

/// Promote an existing dormant child row into active hcom participation.
fn start_subagent(db: &HcomDb, info: &InstanceRow) -> Result<i32> {
    let parent_name = info.parent_name.as_deref().unwrap_or("");
    if parent_name.is_empty() || info.agent_id.as_deref().unwrap_or("").is_empty() {
        bail!(
            "Subagent row '{}' is missing parent/agent identity",
            info.name
        );
    }

    let was_announced = info.name_announced != 0;
    lifecycle::set_status(db, &info.name, ST_ACTIVE, "tool:start", Default::default());
    instance_binding::capture_and_store_launch_context(db, &info.name);

    log_info(
        "lifecycle",
        "start.subagent",
        &format!(
            "name={} parent={} agent_id={} announced={}",
            info.name,
            parent_name,
            info.agent_id.as_deref().unwrap_or(""),
            was_announced
        ),
    );

    if was_announced {
        println!("hcom already started for {}", info.name);
        return Ok(0);
    }

    let bootstrap = bootstrap::get_subagent_bootstrap(&info.name, parent_name);
    if !bootstrap.is_empty() {
        println!("{bootstrap}");
    }
    let mut updates = serde_json::Map::new();
    updates.insert("name_announced".into(), serde_json::json!(true));
    instances::update_instance_position(db, &info.name, &updates);

    Ok(0)
}

/// Recover orphaned PTY process by PID or name.
fn start_from_orphan(
    db: &HcomDb,
    hcom_dir: &std::path::Path,
    target: &str,
    _ctx: &HcomContext,
) -> Result<i32> {
    let (orphans, adopted) = pidtrack::claim_orphans(db, hcom_dir);

    let target_pid = target.parse::<u32>().ok();
    let is_target = |o: &pidtrack::OrphanProcess| {
        target_pid == Some(o.pid) || (target_pid.is_none() && o.names.iter().any(|n| n == target))
    };

    // The PTY already rejoined under a live row, which now owns it again. A
    // real orphan with the same historical name still takes precedence.
    if !orphans.iter().any(is_target)
        && let Some((orphan, name)) = adopted.iter().find(|(o, _)| is_target(o))
    {
        println!(
            "PID {} is already live as '{}'; nothing to recover.",
            orphan.pid, name
        );
        return Ok(0);
    }

    if orphans.is_empty() {
        bail!("No orphan processes found.");
    }

    // Match by PID or name
    let orphan = if let Some(pid) = target_pid {
        match orphans.iter().find(|o| o.pid == pid) {
            Some(o) => o,
            None => bail!("Orphan PID {} not found.", pid),
        }
    } else {
        let matches: Vec<_> = orphans
            .iter()
            .filter(|o| o.names.contains(&target.to_string()))
            .collect();
        match matches.len() {
            0 => bail!("Orphan '{}' not found.", target),
            1 => matches[0],
            _ => {
                let pids: Vec<String> = matches.iter().map(|m| m.pid.to_string()).collect();
                bail!(
                    "Multiple orphans match '{}' (PIDs: {}). Use --orphan <pid>.",
                    target,
                    pids.join(", ")
                );
            }
        }
    };

    let pid = orphan.pid;

    if orphan.process_id.is_empty() {
        bail!(
            "Orphan PID {} has no process_id and cannot be recovered.",
            pid
        );
    }

    let preferred_name = orphan.names.last().cloned().unwrap_or_default();
    let can_reuse = !preferred_name.is_empty()
        && identity::is_valid_base_name(&preferred_name)
        && db.get_instance_full(&preferred_name)?.is_none();
    let name = if can_reuse {
        preferred_name
    } else {
        instance_names::generate_unique_name(db)?
    };

    // Core DB registration
    if let Err(e) = pidtrack::recover_single_orphan_to_db(db, orphan, &name) {
        // Release a generated name's reservation row so retries don't strand
        // one pending placeholder per attempt.
        if !can_reuse {
            let _ = db.delete_instance(&name);
        }
        bail!("Failed to recover orphan PID {pid}: {e}");
    }

    db.log_event(
        "life",
        &name,
        &json!({
            "action": "started",
            "by": "cli",
            "reason": "orphan_recover",
            "orphan_pid": pid,
        }),
    )
    .ok();

    pidtrack::remove_pid(hcom_dir, pid);

    println!("[hcom:{}]", name);
    if can_reuse {
        println!("Recovered orphan PID {} as '{}'.", pid, name);
    } else {
        println!(
            "Recovered orphan PID {} as new identity '{}' (name conflict/unavailable).",
            pid, name
        );
    }

    log_info(
        "start",
        "orphan.recovered",
        &format!("name={} pid={} tool={}", name, pid, orphan.tool),
    );

    Ok(0)
}

#[derive(Debug, Clone)]
struct ChildLink {
    name: String,
    parent_name: Option<String>,
}

fn snapshot_child_links(db: &HcomDb, session_id: Option<&str>) -> Result<Vec<ChildLink>> {
    let Some(session_id) = session_id.filter(|value| !value.is_empty()) else {
        return Ok(Vec::new());
    };
    let mut stmt = db
        .conn()
        .prepare("SELECT name, parent_name FROM instances WHERE parent_session_id = ?")?;
    let rows = stmt.query_map(rusqlite::params![session_id], |row| {
        Ok(ChildLink {
            name: row.get(0)?,
            parent_name: row.get(1)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

fn restore_child_links_after_root_rebind(
    db: &HcomDb,
    links: &[ChildLink],
    session_id: &str,
    old_root: &str,
    new_root: &str,
) -> Result<()> {
    db.with_immediate_transaction(|txn| {
        for link in links {
            let parent_name = match link.parent_name.as_deref() {
                Some(parent) if parent == old_root => Some(new_root),
                other => other,
            };
            txn.execute(
                "UPDATE instances SET parent_session_id = ?, parent_name = ? WHERE name = ?",
                rusqlite::params![session_id, parent_name, &link.name],
            )?;
        }
        Ok(())
    })
}

/// Rebind session identity (`--as <name>`), preserving last_event_id and any
/// live Claude child hierarchy owned by the current root actor.
fn start_rebind(
    db: &HcomDb,
    rebind_target: &str,
    ctx: &HcomContext,
    explicit_name: Option<&str>,
) -> Result<i32> {
    // Resolve the target name
    let target_name = identity::resolve_display_name_or_stopped(db, rebind_target)
        .unwrap_or_else(|| rebind_target.to_string());

    // Guard: refuse to reclaim a subagent slot. Subagents share their parent's
    // session_id, so `hcom start --as <subagent_name>` from inside a subagent
    // bash would rebind session_bindings[parent_sid] to the subagent name,
    // clobbering the parent's identity. `--as` is documented for top-level
    // restartable identities (compaction/resume/clear), not for subagent
    // lifecycle — which has its own SubagentStart bootstrap path.
    if db.was_subagent_name(&target_name) {
        eprintln!(
            "Error: '{target_name}' is a subagent slot; cannot be reclaimed with --as.\n\
             Subagents register via 'hcom start --name <agent-id>' in the SubagentStart context. If your session ended, stop working and end your turn."
        );
        return Ok(1);
    }

    let explicit_current_name = explicit_name.unwrap_or("");

    // Resolve session_id from process binding or existing instance
    let mut session_id: Option<String> = None;
    if let Some(ref process_id) = ctx.process_id
        && let Ok(Some((sid, _))) = db.get_process_binding_full(process_id)
    {
        session_id = sid.filter(|s| !s.is_empty());
    }
    if session_id.is_none()
        && !explicit_current_name.is_empty()
        && let Ok(Some(current_data)) = db.get_instance_full(explicit_current_name)
    {
        session_id = current_data.session_id.filter(|s| !s.is_empty());
    }
    if session_id.is_none() {
        session_id = resolve_launched_session_id(ctx);
    }
    // A direct per-run tool (plain `claude`/`codex`) has no hooks but still
    // exposes its native session id; bare start binds its adhoc identity to
    // it, so rebind must use it too or the old identity stays bound.
    // Classified from the context alone: an id found via `--name`'s row must
    // not turn a hookless direct session into a `claude`/`codex` row.
    let adhoc_session =
        !ctx.is_launched && ctx.process_id.is_none() && crate::hooks::runtime::is_per_run(ctx.tool);
    if adhoc_session && session_id.is_none() {
        session_id = resolve_native_session_id(ctx);
    }
    let tool = if !adhoc_session && (ctx.process_id.is_some() || session_id.is_some()) {
        ctx.tool.as_str()
    } else {
        "adhoc"
    };
    let current_name = if !explicit_current_name.is_empty() {
        explicit_current_name.to_string()
    } else if let Some(ref sid) = session_id {
        db.get_session_binding(sid)?.unwrap_or_default()
    } else {
        String::new()
    };
    let child_links = snapshot_child_links(db, session_id.as_deref())?;

    let target_meta = load_rebind_target_metadata(db, &target_name)?;
    if let Some(ref meta) = target_meta {
        ensure_rebind_compatible(&target_name, meta, ctx, tool)?;
    }

    // Preserve last_event_id from target (cursor preservation)
    let mut last_event_id = target_meta.as_ref().map(|m| m.last_event_id);
    let target_data = db.get_instance_full(&target_name)?;

    // Final fallback: use current max to avoid re-delivering old messages
    if last_event_id.is_none() {
        last_event_id = Some(db.get_last_event_id());
    }

    // The row that holds this process's PID and pane, read before it is deleted.
    let process_row = match ctx.process_id.as_deref() {
        Some(process_id) => match db.get_process_binding(process_id)? {
            Some(name) if name == current_name || name == target_name => {
                db.get_instance_full(&name)?
            }
            _ => None,
        },
        None => None,
    };

    // Skip delete for remote instances (origin_device_id)
    if let Some(ref td) = target_data
        && (td.origin_device_id.is_none() || td.origin_device_id.as_deref() == Some(""))
        && let Err(e) = db.delete_instance(&target_name)
    {
        eprintln!("[hcom] warn: delete_instance failed for {target_name}: {e}");
    }

    // Clean up target's bindings
    if let Err(e) = db.delete_process_bindings_for_instance(&target_name) {
        eprintln!("[hcom] warn: delete_process_bindings failed for {target_name}: {e}");
    }
    if let Err(e) = db.delete_session_bindings_for_instance(&target_name) {
        eprintln!("[hcom] warn: delete_session_bindings failed for {target_name}: {e}");
    }

    // Delete old identity if different from target
    if !current_name.is_empty()
        && current_name != target_name
        && let Err(e) = db.delete_instance(&current_name)
    {
        eprintln!("[hcom] warn: delete_instance failed for {current_name}: {e}");
    }

    // Create fresh instance with the target name.
    let cwd_override = ctx.cwd.to_string_lossy().to_string();
    instance_binding::initialize_instance_in_position_file(
        db,
        &target_name,
        session_id.as_deref(),
        None, // parent_session_id
        None, // parent_name
        None, // agent_id
        None, // transcript_path
        Some(tool),
        false, // background
        None,  // tag
        None,  // wait_timeout
        None,  // subagent_timeout
        None,  // hints
        Some(&cwd_override),
    );
    // Without them `hcom kill` can neither find the process nor close its pane.
    instance_binding::migrate_runtime_state(db, &target_name, process_row.as_ref());

    if let Some(ref sid) = session_id {
        let old_root = if current_name.is_empty() {
            target_name.as_str()
        } else {
            current_name.as_str()
        };
        restore_child_links_after_root_rebind(db, &child_links, sid, old_root, &target_name)?;
        if old_root != target_name {
            db.rebind_claude_root_actor_state(sid, old_root, &target_name)?;
        }
    }

    // Restore cursor position + mark as announced
    {
        let mut updates = serde_json::Map::new();
        if let Some(eid) = last_event_id {
            updates.insert("last_event_id".into(), serde_json::json!(eid));
        }
        updates.insert("name_announced".into(), serde_json::json!(1));
        if let Err(e) = db.update_instance_fields(&target_name, &updates) {
            eprintln!("[hcom] warn: update_instance_fields failed for {target_name}: {e}");
        }
    }

    // Create bindings
    if let Some(ref sid) = session_id {
        if let Err(e) = db.set_session_binding(sid, &target_name) {
            eprintln!("[hcom] warn: set_session_binding failed for {target_name}: {e}");
        } else if !adhoc_session
            && ctx.tool == crate::tool::Tool::Claude
            && let Err(e) = db.mark_claude_session_validated(sid, &target_name)
        {
            // The cache still names the identity being replaced, and it is keyed
            // by session generation, so it does not expire on its own. Left
            // stale, every hook for this session resolves to no_instance: no
            // status, no delivery, and the reclaimed row is flagged
            // launch_failed ~30s later while the session is alive and bound.
            eprintln!("[hcom] warn: mark_claude_session_validated failed for {target_name}: {e}");
        }
    }
    if let Some(ref process_id) = ctx.process_id {
        let sid = session_id.as_deref().unwrap_or("");
        if let Err(e) = db.set_process_binding(process_id, sid, &target_name) {
            eprintln!("[hcom] warn: set_process_binding failed for {target_name}: {e}");
        }

        // Migrate notify endpoints before notify so wake reaches correct port
        if !current_name.is_empty()
            && current_name != target_name
            && let Err(e) = db.migrate_notify_endpoints(&current_name, &target_name)
        {
            eprintln!("[hcom] warn: migrate_notify_endpoints failed: {e}");
        }

        // Every loop, plugins included: they learn the new name when hcom
        // refuses its next call for the old one, before the row times out as a
        // failed launch.
        crate::notify::wake(db, &target_name, &[]);
    }

    // The hook bind paths rename the pane on every bind; a rebind must too, or
    // the pane keeps advertising the identity this rebind just replaced.
    crate::runtime_env::set_terminal_title(&target_name);

    // Print bootstrap
    let bootstrap_text = bootstrap::get_bootstrap(db, ctx, &target_name, tool);

    println!("[hcom:{}]", target_name);
    println!("{}", bootstrap_text);
    // Same reason as bare start: keep the new name visible in a tailed snapshot.
    println!("[hcom:{}]", target_name);

    log_info(
        "start",
        "rebind.complete",
        &format!("from={} to={}", current_name, target_name),
    );

    Ok(0)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RebindTargetMetadata {
    tool: String,
    directory: String,
    last_event_id: i64,
}

/// `row_tool` is the tool the reclaimed row will have: `adhoc` for a direct
/// per-run tool, which may reclaim either its own earlier adhoc identity or one
/// from an `hcom <tool>` launch.
fn ensure_rebind_compatible(
    target_name: &str,
    meta: &RebindTargetMetadata,
    ctx: &HcomContext,
    row_tool: &str,
) -> Result<()> {
    let current_tool = ctx.tool.as_str();
    if !meta.tool.is_empty() && meta.tool != current_tool && meta.tool != row_tool {
        bail!(
            "Refusing to reclaim '{target_name}': latest identity used tool '{}' but current session is '{}'",
            meta.tool,
            current_tool
        );
    }

    let current_dir = ctx.cwd.to_string_lossy();
    if !meta.directory.is_empty() && !same_path(&meta.directory, &current_dir) {
        bail!(
            "Refusing to reclaim '{target_name}': latest identity used directory '{}' but current session is '{}'",
            meta.directory,
            current_dir
        );
    }

    Ok(())
}

fn same_path(left: &str, right: &str) -> bool {
    normalize_path_for_compare(left) == normalize_path_for_compare(right)
}

fn normalize_path_for_compare(path: &str) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| PathBuf::from(path))
}

/// Load rebind metadata from the live row first, then the latest stopped
/// snapshot. `None` for a name with no history; a failed lookup is an error, so
/// it can't pass for one.
fn load_rebind_target_metadata(db: &HcomDb, name: &str) -> Result<Option<RebindTargetMetadata>> {
    if let Some(inst) = db.get_instance_full(name)? {
        return Ok(Some(RebindTargetMetadata {
            tool: inst.tool,
            directory: inst.directory,
            last_event_id: inst.last_event_id,
        }));
    }
    let text = |value: &serde_json::Value| value.as_str().unwrap_or("").to_string();
    Ok(db
        .last_stop_snapshot(name, |_| true)?
        .map(|snapshot| RebindTargetMetadata {
            tool: text(&snapshot["tool"]),
            directory: text(&snapshot["directory"]),
            last_event_id: snapshot["last_event_id"].as_i64().unwrap_or(0),
        }))
}

/// Resolve the Claude session id visible to a CLI invocation.
///
/// Claude sets `CLAUDE_CODE_SESSION_ID` in Bash and PowerShell subprocesses,
/// and it matches the `session_id` passed to hooks.
fn resolve_claude_session_id(env: &HashMap<String, String>) -> Option<String> {
    env.get("CLAUDE_CODE_SESSION_ID")
        .filter(|value| !value.is_empty())
        .cloned()
}

/// Native session id of an `hcom <tool>` launch (how a launched session binds
/// late). A direct run has no hcom hooks, so its id never identifies a hooked
/// session: it can only key an adhoc identity (see `start_bare`).
fn resolve_launched_session_id(ctx: &HcomContext) -> Option<String> {
    ctx.process_id
        .is_some()
        .then(|| resolve_native_session_id(ctx))
        .flatten()
}

fn resolve_native_session_id(ctx: &HcomContext) -> Option<String> {
    match ctx.tool {
        crate::tool::Tool::Claude => resolve_claude_session_id(&ctx.raw_env),
        crate::tool::Tool::Codex => ctx.codex_thread_id.clone(),
        _ => None,
    }
}

/// Path C: Bare start — detect tool or create adhoc instance.
fn start_bare(db: &HcomDb, ctx: &HcomContext, explicit_name: Option<&str>) -> Result<i32> {
    let explicit_name = explicit_name
        .map(|name| identity::resolve_display_name(db, name).unwrap_or_else(|| name.to_string()));
    let explicit_name = explicit_name.as_deref();

    let launched_session_id = resolve_launched_session_id(ctx);
    // A direct per-run tool has no hooks, but its native ID can still make a
    // repeated manual `hcom start` return the same adhoc identity.
    let adhoc_session_id = (!ctx.is_launched
        && ctx.process_id.is_none()
        && crate::hooks::runtime::is_per_run(ctx.tool))
    .then(|| resolve_native_session_id(ctx))
    .flatten();
    let session_id = launched_session_id.as_ref().or(adhoc_session_id.as_ref());
    let tool = if ctx.process_id.is_some() {
        ctx.tool.as_str()
    } else {
        "adhoc"
    };

    if explicit_name.is_none()
        && let Some(session_id) = session_id
        && let Some(bound_name) = db.get_session_binding(session_id)?
    {
        // Only hcom writes session bindings, so a row keyed by this session's
        // own id is trusted identity evidence. Heal bindings created by older
        // versions before returning the existing row.
        if launched_session_id.is_some() && ctx.tool == crate::tool::Tool::Claude {
            db.mark_claude_session_validated(session_id, &bound_name)?;
        }
        println!("hcom already started for {bound_name}");
        return Ok(0);
    }

    // An HCOM_PROCESS_ID that still belongs to a live instance is that agent's
    // own shell: never mint a second identity or repoint its binding.
    let process_owner = match ctx.process_id.as_deref() {
        Some(pid) => match db.get_process_binding(pid)? {
            Some(owner) => db.get_instance_full(&owner)?,
            None => None,
        },
        None => None,
    };
    if explicit_name.is_none()
        && let Some(ref owner) = process_owner
    {
        // Launched but its session not bound yet (SessionStart pending or
        // failed): connect it here instead of leaving it unregistered.
        if owner.session_id.as_deref().is_none_or(str::is_empty)
            && let Some(ref session_id) = launched_session_id
            && let Some(bound) =
                instance_binding::bind_session_to_process(db, session_id, ctx.process_id.as_deref())
        {
            if ctx.tool == crate::tool::Tool::Claude {
                db.mark_claude_session_validated(session_id, &bound)?;
            }
            print_bootstrap(db, ctx, &bound, &owner.tool);
            db.log_event(
                "life",
                &bound,
                &json!({
                    "action": "started",
                    "tool": owner.tool,
                    "name": bound,
                }),
            )
            .ok();
            return Ok(0);
        }
        println!("hcom already started for {}", owner.name);
        return Ok(0);
    }

    // Resolve or generate name
    let name = if let Some(n) = explicit_name {
        n.to_string()
    } else {
        instance_names::generate_unique_name(db)?
    };

    // Remote instances are relay mirrors. Starting them remotely is intentionally
    // unsupported because the useful remote lifecycle operations are launch/resume/kill.
    if let Ok(Some(ref existing)) = db.get_instance_full(&name)
        && crate::instances::is_remote_instance(existing)
    {
        bail!("Remote start is not supported for '{name}'. Start it on the owning device instead.");
    }

    // Check if already exists and active (only for explicit names —
    // generate_unique_name creates a placeholder row we must skip past)
    if explicit_name.is_some()
        && let Ok(Some(existing)) = db.get_instance_full(&name)
        && existing.status != "stopped"
    {
        println!("hcom already started for {}", name);
        return Ok(0);
    }

    instance_binding::initialize_instance_in_position_file(
        db,
        &name,
        session_id.map(String::as_str),
        None, // parent_session_id
        None, // parent_name
        None, // agent_id
        None, // transcript_path
        Some(tool),
        false, // background
        None,  // tag
        None,  // wait_timeout
        None,  // subagent_timeout
        None,  // hints
        None,  // cwd_override
    );

    if let Some(session_id) = session_id {
        db.set_session_binding(session_id, &name)?;
        if launched_session_id.is_some() && ctx.tool == crate::tool::Tool::Claude {
            db.mark_claude_session_validated(session_id, &name)?;
        }
    }

    // Bind process if we have a process_id nobody else live owns
    if let Some(ref process_id) = ctx.process_id
        && process_owner
            .as_ref()
            .is_none_or(|owner| owner.name == name)
        && let Err(e) = db.set_process_binding(process_id, "", &name)
    {
        eprintln!("[hcom] warn: set_process_binding failed for {name}: {e}");
    }

    print_bootstrap(db, ctx, &name, tool);

    // Log
    db.log_event(
        "life",
        &name,
        &json!({
            "action": "started",
            "tool": tool,
            "name": name,
        }),
    )
    .ok();

    Ok(0)
}

fn print_bootstrap(db: &HcomDb, ctx: &HcomContext, name: &str, tool: &str) {
    let bootstrap_text = bootstrap::get_bootstrap(db, ctx, name, tool);

    println!("[hcom:{}]", name);
    println!("{}", bootstrap_text);
    // Repeated deliberately: the header above sits on top of a long bootstrap, so
    // `hcom start | tail -n` shows none of it. A caller that cannot see its own
    // name re-runs start, which is one way duplicate identities appear.
    println!("[hcom:{}]", name);
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    use rusqlite::params;
    use serde_json::json;
    use serial_test::serial;
    use std::collections::HashMap;
    use std::path::PathBuf;

    fn make_ctx(tool_env: &[(&str, &str)], cwd: &str) -> HcomContext {
        let mut env = HashMap::new();
        for (k, v) in tool_env {
            env.insert((*k).to_string(), (*v).to_string());
        }
        HcomContext::from_env(&env, PathBuf::from(cwd))
    }

    /// Claude context carrying exactly one session-id source, so an ambient
    /// value from the shell running the tests cannot decide the outcome.
    fn make_claude_ctx(session: Option<(&str, &str)>, cwd: &str) -> HcomContext {
        let mut env = HashMap::new();
        env.insert("CLAUDECODE".to_string(), "1".to_string());
        if let Some((key, value)) = session {
            env.insert(key.to_string(), value.to_string());
        }
        HcomContext::from_env(&env, PathBuf::from(cwd))
    }

    fn log_stopped_snapshot(
        db: &HcomDb,
        name: &str,
        tool: &str,
        directory: &str,
        session_id: &str,
        last_event_id: i64,
    ) {
        db.log_event(
            "life",
            name,
            &json!({
                "action": "stopped",
                "snapshot": {
                    "tool": tool,
                    "directory": directory,
                    "session_id": session_id,
                    "last_event_id": last_event_id
                }
            }),
        )
        .unwrap();
    }
    #[test]
    fn test_start_args_bare() {
        let args = StartArgs::try_parse_from(["start"]).unwrap();
        assert!(args.orphan.is_none());
        assert!(args.as_name.is_none());
    }

    #[test]
    fn test_start_args_orphan() {
        let args = StartArgs::try_parse_from(["start", "--orphan", "1234"]).unwrap();
        assert_eq!(args.orphan, Some("1234".to_string()));
        assert!(args.as_name.is_none());
    }

    #[test]
    fn test_start_args_rebind() {
        let args = StartArgs::try_parse_from(["start", "--as", "luna"]).unwrap();
        assert!(args.orphan.is_none());
        assert_eq!(args.as_name, Some("luna".to_string()));
    }

    #[test]
    fn test_start_args_bare_as_errors() {
        let err = StartArgs::try_parse_from(["start", "--as"]);
        assert!(err.is_err());
    }

    #[test]
    fn test_start_args_bare_orphan_errors() {
        let err = StartArgs::try_parse_from(["start", "--orphan"]);
        assert!(err.is_err());
    }

    #[test]
    fn test_start_args_unknown_flag_errors() {
        let err = StartArgs::try_parse_from(["start", "--bogus"]);
        assert!(err.is_err());
    }

    #[test]
    #[serial]
    fn test_start_rejects_remote_instances() {
        let (_dir, _hcom_dir, _home, _guard) = crate::hooks::test_helpers::isolated_test_env();
        let db = HcomDb::open().unwrap();
        db.conn()
            .execute(
                "INSERT INTO instances (name, origin_device_id, created_at) VALUES (?1, ?2, ?3)",
                params![
                    "luna:ABCD",
                    "remote-device",
                    crate::shared::time::now_epoch_f64()
                ],
            )
            .unwrap();

        let flags = crate::router::GlobalFlags {
            name: Some("luna:ABCD".to_string()),
            go: false,
        };
        let err = run(&["start".to_string()], &flags).unwrap_err();
        assert!(
            err.to_string().contains("Remote start is not supported"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn test_resolve_claude_session_id() {
        let env = |value: Option<&str>| -> HashMap<String, String> {
            value
                .map(|value| {
                    HashMap::from([("CLAUDE_CODE_SESSION_ID".to_string(), value.to_string())])
                })
                .unwrap_or_default()
        };

        assert_eq!(
            resolve_claude_session_id(&env(Some("claude-sess"))),
            Some("claude-sess".to_string())
        );
        assert_eq!(resolve_claude_session_id(&env(Some(""))), None);
        assert_eq!(resolve_claude_session_id(&env(None)), None);
    }

    #[test]
    fn codex_native_identity_prefers_session_and_supports_older_builds() {
        // Only launched Codex binds its native id; a plain run joins as adhoc.
        for (pairs, expected) in [
            (vec![("CODEX_THREAD_ID", "thread")], "thread"),
            (
                vec![("CODEX_THREAD_ID", "thread"), ("CODEX_SESSION_ID", "root")],
                "root",
            ),
        ] {
            let env = pairs
                .into_iter()
                .chain([("HCOM_PROCESS_ID", "pid-codex")])
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect();
            let ctx = HcomContext::from_env(&env, PathBuf::from("/tmp"));
            assert_eq!(resolve_launched_session_id(&ctx).as_deref(), Some(expected));
        }
    }

    #[test]
    #[serial]
    fn manual_tools_without_native_identity_start_as_adhoc() {
        let (_dir, _hcom_dir, _home, _guard) = crate::hooks::test_helpers::isolated_test_env();
        let db = HcomDb::open().unwrap();
        for tool in ["gemini", "antigravity", "claude", "codex", "pi"] {
            let env = HashMap::from([("HCOM_TOOL".to_string(), tool.to_string())]);
            let mut ctx = HcomContext::from_env(&env, PathBuf::from("/tmp"));
            ctx.tool = tool.parse().unwrap();
            assert_eq!(start_bare(&db, &ctx, None).unwrap(), 0);
        }
        let rows = db.iter_instances_full().unwrap();
        assert_eq!(rows.len(), 5);
        assert!(
            rows.iter()
                .all(|row| row.tool == "adhoc" && row.session_id.is_none())
        );
    }

    #[test]
    #[serial]
    fn test_plain_claude_start_joins_adhoc_without_installing_hooks() {
        let (_dir, _hcom_dir, home, _guard) = crate::hooks::test_helpers::isolated_test_env();
        let db = HcomDb::open().unwrap();

        // Claude is per-run: a direct `claude` run joins as adhoc without
        // installing hooks, and its native ID deduplicates manual starts.
        let ctx = make_claude_ctx(
            Some(("CLAUDE_CODE_SESSION_ID", "sess-plain")),
            "/tmp/project",
        );
        assert_eq!(start_bare(&db, &ctx, None).unwrap(), 0);

        assert_eq!(start_bare(&db, &ctx, None).unwrap(), 0);
        let rows = db.iter_instances_full().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].tool, "adhoc");
        assert_eq!(rows[0].session_id.as_deref(), Some("sess-plain"));
        assert_eq!(
            db.get_session_binding("sess-plain").unwrap(),
            Some(rows[0].name.clone())
        );
        assert!(!home.join(".claude").join("settings.json").exists());
    }

    #[test]
    #[serial]
    fn test_plain_codex_start_reuses_adhoc_identity() {
        let (_dir, _hcom_dir, _home, _guard) = crate::hooks::test_helpers::isolated_test_env();
        let db = HcomDb::open().unwrap();
        let env = HashMap::from([("CODEX_THREAD_ID".to_string(), "thread-plain".to_string())]);
        let ctx = HcomContext::from_env(&env, PathBuf::from("/tmp"));
        assert_eq!(start_bare(&db, &ctx, None).unwrap(), 0);
        assert_eq!(start_bare(&db, &ctx, None).unwrap(), 0);
        let rows = db.iter_instances_full().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].tool, "adhoc");
        assert_eq!(rows[0].session_id.as_deref(), Some("thread-plain"));
    }

    #[test]
    #[serial]
    fn test_start_never_takes_over_a_live_process_binding() {
        let (_dir, _hcom_dir, _home, _guard) = crate::hooks::test_helpers::isolated_test_env();
        let db = HcomDb::open().unwrap();
        let launched_ctx = |session: Option<&str>| {
            let mut env = HashMap::from([
                ("CLAUDECODE".to_string(), "1".to_string()),
                ("HCOM_LAUNCHED".to_string(), "1".to_string()),
                ("HCOM_PROCESS_ID".to_string(), "pid-parent".to_string()),
            ]);
            if let Some(sid) = session {
                env.insert("CLAUDE_CODE_SESSION_ID".to_string(), sid.to_string());
            }
            HcomContext::from_env(&env, PathBuf::from("/tmp/project"))
        };
        assert_eq!(
            start_bare(&db, &launched_ctx(Some("sess-parent")), None).unwrap(),
            0
        );
        let parent = db.get_process_binding("pid-parent").unwrap().unwrap();

        // The parent's own shell without a session var: still the parent.
        assert_eq!(start_bare(&db, &launched_ctx(None), None).unwrap(), 0);
        assert_eq!(db.iter_instances_full().unwrap().len(), 1);

        // Another session carrying the same process id never repoints it.
        assert_eq!(
            start_bare(&db, &launched_ctx(Some("sess-other")), None).unwrap(),
            0
        );
        assert_eq!(db.iter_instances_full().unwrap().len(), 1);
        assert_eq!(
            db.get_process_binding("pid-parent").unwrap().as_deref(),
            Some(parent.as_str())
        );
    }

    #[test]
    #[serial]
    fn test_start_binds_session_to_launched_placeholder() {
        let (_dir, _hcom_dir, _home, _guard) = crate::hooks::test_helpers::isolated_test_env();
        let db = HcomDb::open().unwrap();
        // Launcher pre-registered the process; SessionStart has not bound it.
        instance_binding::initialize_instance_in_position_file(
            &db,
            "luna",
            None,
            None,
            None,
            None,
            None,
            Some("claude"),
            false,
            None,
            None,
            None,
            None,
            None,
        );
        db.set_process_binding("pid-launch", "", "luna").unwrap();

        let env = HashMap::from([
            ("CLAUDECODE".to_string(), "1".to_string()),
            ("HCOM_LAUNCHED".to_string(), "1".to_string()),
            ("HCOM_PROCESS_ID".to_string(), "pid-launch".to_string()),
            (
                "CLAUDE_CODE_SESSION_ID".to_string(),
                "sess-late".to_string(),
            ),
        ]);
        let ctx = HcomContext::from_env(&env, PathBuf::from("/tmp/project"));
        assert_eq!(start_bare(&db, &ctx, None).unwrap(), 0);

        assert_eq!(
            db.get_session_binding("sess-late").unwrap().as_deref(),
            Some("luna")
        );
        assert_eq!(db.iter_instances_full().unwrap().len(), 1);
    }

    #[test]
    #[serial]
    fn test_root_rebind_preserves_child_hierarchy_and_actor_state() {
        let (_dir, _hcom_dir, _home, _guard) = crate::hooks::test_helpers::isolated_test_env();
        let db = HcomDb::open().unwrap();

        db.conn()
            .execute(
                "INSERT INTO instances
                 (name, session_id, tool, status, status_time, last_seen, created_at)
                 VALUES ('nova', 'sess-1', 'claude', 'active', 0, 0, 0)",
                [],
            )
            .unwrap();
        db.conn()
            .execute(
                "INSERT INTO instances
                 (name, parent_session_id, parent_name, agent_id, tool, status,
                  status_time, last_seen, created_at)
                 VALUES ('nova_task_1', 'sess-1', 'nova', 'agent-1', 'claude',
                         'active', 0, 0, 0)",
                [],
            )
            .unwrap();
        db.conn()
            .execute(
                "INSERT INTO instances
                 (name, parent_session_id, parent_name, agent_id, tool, status,
                  status_time, last_seen, created_at)
                 VALUES ('nova_task_2', 'sess-1', 'nova_task_1', 'agent-2', 'claude',
                         'active', 0, 0, 0)",
                [],
            )
            .unwrap();

        let token = db
            .issue_claude_actor_capability("sess-1", "tool-root", None, "nova")
            .unwrap();

        let links = snapshot_child_links(&db, Some("sess-1")).unwrap();
        assert_eq!(links.len(), 2);
        db.delete_instance("nova").unwrap();
        db.conn()
            .execute(
                "INSERT INTO instances
                 (name, session_id, tool, status, status_time, last_seen, created_at)
                 VALUES ('sol', 'sess-1', 'claude', 'active', 0, 0, 0)",
                [],
            )
            .unwrap();

        restore_child_links_after_root_rebind(&db, &links, "sess-1", "nova", "sol").unwrap();
        db.rebind_claude_root_actor_state("sess-1", "nova", "sol")
            .unwrap();

        let direct = db.get_instance_full("nova_task_1").unwrap().unwrap();
        assert_eq!(direct.parent_session_id.as_deref(), Some("sess-1"));
        assert_eq!(direct.parent_name.as_deref(), Some("sol"));
        let nested = db.get_instance_full("nova_task_2").unwrap().unwrap();
        assert_eq!(nested.parent_session_id.as_deref(), Some("sess-1"));
        assert_eq!(nested.parent_name.as_deref(), Some("nova_task_1"));
        assert_eq!(
            db.resolve_claude_actor_capability(&token, "sess-1")
                .unwrap(),
            Some("sol".to_string())
        );
    }

    #[test]
    #[serial]
    fn test_same_name_root_rebind_restores_child_session_links() {
        let (_dir, _hcom_dir, _home, _guard) = crate::hooks::test_helpers::isolated_test_env();
        let db = HcomDb::open().unwrap();
        db.conn()
            .execute(
                "INSERT INTO instances
                 (name, session_id, tool, directory, status, status_time, last_seen, created_at)
                 VALUES ('nova', 'sess-1', 'claude', '/tmp/project', 'active', 0, 0, 1)",
                [],
            )
            .unwrap();
        db.set_session_binding("sess-1", "nova").unwrap();
        db.conn()
            .execute(
                "INSERT INTO instances
                 (name, parent_session_id, parent_name, agent_id, tool, status,
                  status_time, last_seen, created_at)
                 VALUES ('nova_task_1', 'sess-1', 'nova', 'agent-1', 'claude',
                         'active', 0, 0, 2)",
                [],
            )
            .unwrap();
        let token = db
            .issue_claude_actor_capability("sess-1", "tool-child", Some("agent-1"), "nova_task_1")
            .unwrap();

        let ctx = make_ctx(&[("CLAUDECODE", "1")], "/tmp/project");
        assert_eq!(start_rebind(&db, "nova", &ctx, Some("nova")).unwrap(), 0);

        let child = db.get_instance_full("nova_task_1").unwrap().unwrap();
        assert_eq!(child.parent_session_id.as_deref(), Some("sess-1"));
        assert_eq!(child.parent_name.as_deref(), Some("nova"));
        assert_eq!(
            db.resolve_claude_actor_capability(&token, "sess-1")
                .unwrap(),
            Some("nova_task_1".to_string())
        );
    }

    #[test]
    #[serial]
    fn test_start_rebind_rejects_cross_tool_stopped_snapshot_hijack() {
        let (_dir, _hcom_dir, _home, _guard) = crate::hooks::test_helpers::isolated_test_env();
        let db = HcomDb::open().unwrap();

        log_stopped_snapshot(
            &db,
            "fama",
            "codex",
            "/tmp/dasha-code/.worktrees/layer1-basic-conversation-fixes",
            "sid-fama",
            42,
        );

        let ctx = make_ctx(
            &[("CLAUDECODE", "1")],
            "/tmp/hcom-gan-harness/.worktrees/bench-infra",
        );

        let err = start_rebind(&db, "fama", &ctx, None).unwrap_err();
        assert!(
            err.to_string().contains("Refusing to reclaim 'fama'"),
            "unexpected error: {err}"
        );

        assert!(db.get_instance_full("fama").unwrap().is_none());
        assert_eq!(db.get_session_binding("sid-fama").unwrap(), None);
    }

    #[test]
    #[serial]
    fn rebind_finds_the_stop_record_behind_later_life_events() {
        let (_dir, _hcom_dir, _home, _guard) = crate::hooks::test_helpers::isolated_test_env();
        let db = HcomDb::open().unwrap();
        let later_events = |name: &str| {
            for _ in 0..15 {
                db.log_event("life", name, &json!({"action": "ready"}))
                    .unwrap();
            }
        };
        log_stopped_snapshot(&db, "fama", "codex", "/tmp/other", "sid-fama", 42);
        later_events("fama");
        let ctx = make_claude_ctx(None, "/tmp/here");
        let err = start_rebind(&db, "fama", &ctx, None).unwrap_err();
        assert!(
            err.to_string().contains("Refusing to reclaim 'fama'"),
            "unexpected error: {err}"
        );

        // The newest of two stop records counts.
        log_stopped_snapshot(&db, "nova", "codex", "/tmp/other", "sid-old", 3);
        log_stopped_snapshot(&db, "nova", "claude", "/tmp/here", "sid-nova", 7);
        later_events("nova");
        start_rebind(&db, "nova", &ctx, None).unwrap();
        let nova = db.get_instance_full("nova").unwrap().unwrap();
        assert_eq!(nova.last_event_id, 7);

        let newest = db.get_last_event_id();
        start_rebind(&db, "luna", &ctx, None).unwrap();
        let luna = db.get_instance_full("luna").unwrap().unwrap();
        assert!(luna.last_event_id >= newest, "{}", luna.last_event_id);
    }

    #[test]
    #[serial]
    fn test_start_rebind_allows_matching_stopped_snapshot_reclaim() {
        for session_id in [None, Some("sid-current")] {
            let (_dir, _hcom_dir, _home, _guard) = crate::hooks::test_helpers::isolated_test_env();
            let db = HcomDb::open().unwrap();

            log_stopped_snapshot(
                &db,
                "nova",
                "claude",
                "/tmp/dasha-code/.worktrees/layer1-basic-conversation-fixes",
                "sid-nova",
                77,
            );

            let ctx = make_claude_ctx(
                session_id.map(|sid| ("CLAUDE_CODE_SESSION_ID", sid)),
                "/tmp/dasha-code/.worktrees/layer1-basic-conversation-fixes",
            );

            let exit_code = start_rebind(&db, "nova", &ctx, None).unwrap();
            assert_eq!(exit_code, 0);

            let inst = db.get_instance_full("nova").unwrap().unwrap();
            // A direct (per-run) Claude has no hooks: the reclaim is adhoc,
            // bound to Claude's session id when it exposed one.
            assert_eq!(inst.tool, "adhoc");
            assert_eq!(inst.session_id.as_deref(), session_id);
            assert_eq!(
                inst.directory,
                "/tmp/dasha-code/.worktrees/layer1-basic-conversation-fixes"
            );
            assert_eq!(inst.last_event_id, 77);
        }
    }

    #[test]
    #[serial]
    fn test_rebind_keeps_the_process_killable() {
        // A new name, and the agent's own name again.
        for target in ["nova", "luna"] {
            let (_dir, _hcom_dir, _home, _guard) = crate::hooks::test_helpers::isolated_test_env();
            let db = HcomDb::open().unwrap();
            let ctx = make_ctx(
                &[("HCOM_TOOL", "omp"), ("HCOM_PROCESS_ID", "proc-1")],
                "/tmp/project",
            );
            instance_binding::initialize_instance_in_position_file(
                &db,
                "luna",
                Some("sid-1"),
                None,
                None,
                None,
                None,
                Some("omp"),
                false,
                None,
                None,
                None,
                None,
                Some("/tmp/project"),
            );
            db.set_session_binding("sid-1", "luna").unwrap();
            db.set_process_binding("proc-1", "sid-1", "luna").unwrap();
            db.store_launch_context("luna", r#"{"pane_id":"7"}"#)
                .unwrap();
            db.update_instance_pid_with_identity_in_namespace("luna", 4242, Some("spawn-1"), None)
                .unwrap();

            assert_eq!(start_rebind(&db, target, &ctx, Some("luna")).unwrap(), 0);

            let row = db.get_instance_full(target).unwrap().unwrap();
            assert_eq!(row.pid, Some(4242), "{target}");
            assert_eq!(row.pid_identity().as_deref(), Some("spawn-1"), "{target}");
            assert!(row.launch_context.unwrap().contains(r#""pane_id":"7""#));
        }
    }

    #[test]
    #[serial]
    fn test_plain_claude_rebind_moves_session_binding_to_target() {
        // Targets aren't consonant/vowel-alternating like generated names,
        // so the bare start's random identity can never collide with them.
        let (_dir, _hcom_dir, _home, _guard) = crate::hooks::test_helpers::isolated_test_env();
        let db = HcomDb::open().unwrap();
        let ctx = make_claude_ctx(
            Some(("CLAUDE_CODE_SESSION_ID", "sess-plain")),
            "/tmp/project",
        );

        assert_eq!(start_bare(&db, &ctx, None).unwrap(), 0);
        let first = db.get_session_binding("sess-plain").unwrap().unwrap();

        assert_eq!(start_rebind(&db, "rebound", &ctx, None).unwrap(), 0);
        assert_eq!(
            db.get_session_binding("sess-plain").unwrap().as_deref(),
            Some("rebound")
        );
        assert!(db.get_instance_full(&first).unwrap().is_none());
        let rebound = db.get_instance_full("rebound").unwrap().unwrap();
        assert_eq!(rebound.tool, "adhoc");
        assert_eq!(
            db.get_validated_claude_session_owner("sess-plain").unwrap(),
            None,
            "an adhoc identity must not enter Claude's hook validation cache"
        );

        // `--name` resolving the session through the current row keeps the
        // target adhoc too.
        assert_eq!(
            start_rebind(&db, "renamed", &ctx, Some("rebound")).unwrap(),
            0
        );
        assert_eq!(
            db.get_instance_full("renamed").unwrap().unwrap().tool,
            "adhoc"
        );
        assert_eq!(
            db.get_validated_claude_session_owner("sess-plain").unwrap(),
            None
        );
        assert_eq!(start_rebind(&db, "rebound", &ctx, None).unwrap(), 0);

        // A later bare start returns the rebound identity, and the adhoc
        // identity can be reclaimed again from the same plain Claude.
        assert_eq!(start_bare(&db, &ctx, None).unwrap(), 0);
        assert_eq!(db.iter_instances_full().unwrap().len(), 1);
        assert_eq!(start_rebind(&db, "rebound", &ctx, None).unwrap(), 0);
        assert_eq!(db.iter_instances_full().unwrap().len(), 1);
    }

    #[test]
    #[serial]
    fn test_start_rebind_rejects_cross_directory_stopped_snapshot_hijack() {
        let (_dir, _hcom_dir, _home, _guard) = crate::hooks::test_helpers::isolated_test_env();
        let db = HcomDb::open().unwrap();

        log_stopped_snapshot(
            &db,
            "mira",
            "claude",
            "/tmp/dasha-code/.worktrees/layer1-basic-conversation-fixes",
            "sid-mira",
            18,
        );

        let ctx = make_ctx(
            &[("CLAUDECODE", "1")],
            "/tmp/hcom-gan-harness/.worktrees/bench-infra",
        );

        let err = start_rebind(&db, "mira", &ctx, None).unwrap_err();
        assert!(
            err.to_string().contains("Refusing to reclaim 'mira'"),
            "unexpected error: {err}"
        );

        assert!(db.get_instance_full("mira").unwrap().is_none());
    }

    #[test]
    #[cfg(unix)]
    fn test_same_path_resolves_symlink_aliases() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real");
        let alias = dir.path().join("alias");
        std::fs::create_dir_all(&real).unwrap();
        std::os::unix::fs::symlink(&real, &alias).unwrap();

        assert!(same_path(
            real.to_string_lossy().as_ref(),
            alias.to_string_lossy().as_ref()
        ));
    }

    #[test]
    #[serial]
    fn rebind_renames_the_pane_to_the_reclaimed_name() {
        let (_dir, _hcom_dir, _home, _guard) = crate::hooks::test_helpers::isolated_test_env();
        let db = HcomDb::open().unwrap();

        let ctx = make_claude_ctx(
            Some(("CLAUDE_CODE_SESSION_ID", "sess-title")),
            "/tmp/project",
        );
        assert_eq!(start_bare(&db, &ctx, None).unwrap(), 0);

        // Longer than generated names (4-letter CVCV), so the bare start's
        // random identity can never collide with the target.
        let _ = crate::runtime_env::take_last_terminal_title();
        assert_eq!(start_rebind(&db, "rebound", &ctx, None).unwrap(), 0);
        assert_eq!(
            crate::runtime_env::take_last_terminal_title().as_deref(),
            Some("rebound"),
            "a rebind must rename the pane, or the pane keeps advertising the old name"
        );
    }

    /// Track this test process as a stopped PTY last named `riko`, so
    /// `start_from_orphan` sees a live orphan.
    fn track_riko_pty(hcom_dir: &std::path::Path) -> u32 {
        let pid = std::process::id();
        let tmp = hcom_dir.join(".tmp");
        std::fs::create_dir_all(&tmp).unwrap();
        let entry = json!({
            "tool": "claude",
            "names": ["riko"],
            "launched_at": crate::shared::time::now_epoch_f64(),
            "directory": "/tmp/project",
            "process_id": "proc-riko",
            "session_id": "sess-riko",
        });
        std::fs::write(
            tmp.join("launched_pids.json"),
            serde_json::to_string(&json!({ pid.to_string(): entry })).unwrap(),
        )
        .unwrap();
        pid
    }

    fn insert_live_row(db: &HcomDb, name: &str, session_id: Option<&str>) {
        db.conn()
            .execute(
                "INSERT INTO instances (name, session_id, tool, status, created_at)
                 VALUES (?1, ?2, 'claude', 'active', ?3)",
                params![name, session_id, crate::shared::time::now_epoch_f64()],
            )
            .unwrap();
    }

    fn instance_names(db: &HcomDb) -> Vec<String> {
        let mut names: Vec<String> = db
            .iter_instances_full()
            .unwrap()
            .into_iter()
            .map(|row| row.name)
            .collect();
        names.sort();
        names
    }

    fn still_tracked(hcom_dir: &std::path::Path, pid: u32) -> bool {
        pidtrack::get_orphan_processes(hcom_dir, None)
            .iter()
            .any(|o| o.pid == pid)
    }

    #[test]
    #[serial]
    fn orphan_recovery_reuses_a_free_name() {
        let (_dir, hcom_dir, _home, _guard) = crate::hooks::test_helpers::isolated_test_env();
        let db = HcomDb::open().unwrap();
        let pid = track_riko_pty(&hcom_dir);

        let ctx = make_ctx(&[], "/tmp/project");
        assert_eq!(
            start_from_orphan(&db, &hcom_dir, &pid.to_string(), &ctx).unwrap(),
            0
        );
        assert_eq!(instance_names(&db), vec!["riko"]);
        assert_eq!(
            db.get_instance_full("riko").unwrap().unwrap().pid,
            Some(pid as i64)
        );
        assert!(!still_tracked(&hcom_dir, pid));
    }

    fn log_broadcast(db: &HcomDb, text: &str) -> i64 {
        db.log_event(
            "message",
            "nova",
            &json!({"from": "nova", "text": text, "scope": "broadcast"}),
        )
        .unwrap();
        db.get_last_event_id()
    }

    /// Recover riko and return the texts it then has unread.
    fn unread_after_recovery(db: &HcomDb, hcom_dir: &std::path::Path) -> Vec<String> {
        let pid = track_riko_pty(hcom_dir);
        let ctx = make_ctx(&[], "/tmp/project");
        assert_eq!(
            start_from_orphan(db, hcom_dir, &pid.to_string(), &ctx).unwrap(),
            0
        );
        db.get_unread_messages("riko")
            .into_iter()
            .map(|m| m.text)
            .collect()
    }

    #[test]
    #[serial]
    fn orphan_recovery_without_a_stop_record_skips_the_backlog() {
        let (_dir, hcom_dir, _home, _guard) = crate::hooks::test_helpers::isolated_test_env();
        let db = HcomDb::open().unwrap();
        log_broadcast(&db, "one");
        log_broadcast(&db, "two");
        assert!(unread_after_recovery(&db, &hcom_dir).is_empty());
    }

    #[test]
    #[serial]
    fn orphan_recovery_resumes_from_the_stopped_cursor() {
        let (_dir, hcom_dir, _home, _guard) = crate::hooks::test_helpers::isolated_test_env();
        let db = HcomDb::open().unwrap();
        let read = log_broadcast(&db, "read");
        db.log_event(
            "life",
            "riko",
            &json!({"action": "stopped", "snapshot": {"last_event_id": read}}),
        )
        .unwrap();
        log_broadcast(&db, "missed");
        assert_eq!(unread_after_recovery(&db, &hcom_dir), vec!["missed"]);
    }

    #[test]
    #[serial]
    fn orphan_recovery_skips_the_stop_of_a_later_agent_with_its_name() {
        // Its own record matches by PID or, in the second round, by session.
        for (own_pid, own_session) in [
            (json!(std::process::id()), "changed-since"),
            (json!(null), "sess-riko"),
        ] {
            let (_dir, hcom_dir, _home, _guard) = crate::hooks::test_helpers::isolated_test_env();
            let db = HcomDb::open().unwrap();
            let stop = |pid: &serde_json::Value, session: &str| {
                let cursor = db.get_last_event_id();
                let snapshot = json!({
                    "pid": pid, "session_id": session, "last_event_id": cursor,
                });
                db.log_event(
                    "life",
                    "riko",
                    &json!({"action": "stopped", "snapshot": snapshot}),
                )
                .unwrap();
            };
            log_broadcast(&db, "read");
            stop(&own_pid, own_session);
            log_broadcast(&db, "missed");
            stop(&json!(1), "sess-other");
            assert_eq!(unread_after_recovery(&db, &hcom_dir), vec!["missed"]);
        }
    }

    #[test]
    #[serial]
    fn orphan_recovery_ignores_a_cursor_from_before_a_reset() {
        let (_dir, hcom_dir, _home, _guard) = crate::hooks::test_helpers::isolated_test_env();
        let db = HcomDb::open().unwrap();
        db.log_event(
            "life",
            "riko",
            &json!({"action": "stopped", "snapshot": {"last_event_id": 9999}}),
        )
        .unwrap();
        log_broadcast(&db, "old");
        assert!(unread_after_recovery(&db, &hcom_dir).is_empty());
        log_broadcast(&db, "new");
        let unread = db.get_unread_messages("riko");
        assert_eq!(unread.len(), 1);
        assert_eq!(unread[0].text, "new");
    }

    #[test]
    #[serial]
    fn orphan_rejoined_under_another_name_is_adopted_not_recovered() {
        // Stopped as riko, then `hcom start` in its own shell minted melo. The
        // PTY is live again; recovering it as riko would split it in two.
        let (_dir, hcom_dir, _home, _guard) = crate::hooks::test_helpers::isolated_test_env();
        let db = HcomDb::open().unwrap();
        insert_live_row(&db, "melo", Some("sess-riko"));
        db.conn()
            .execute(
                "UPDATE instances SET launch_context = '{\"tty\":\"/dev/ttys009\"}' WHERE name = 'melo'",
                [],
            )
            .unwrap();
        db.set_process_binding("proc-riko", "sess-riko", "melo")
            .unwrap();
        let pid = track_riko_pty(&hcom_dir);

        let ctx = make_ctx(&[], "/tmp/project");
        assert_eq!(
            start_from_orphan(&db, &hcom_dir, &pid.to_string(), &ctx).unwrap(),
            0
        );
        assert_eq!(instance_names(&db), vec!["melo"]);
        assert_eq!(
            db.get_instance_full("melo").unwrap().unwrap().pid,
            Some(pid as i64),
            "the owning row gets the pid back, so `hcom kill melo` reaches the process"
        );
        let launch_context: serde_json::Value = serde_json::from_str(
            &db.get_instance_full("melo")
                .unwrap()
                .unwrap()
                .launch_context
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            launch_context["tty"], "/dev/ttys009",
            "hook context is kept"
        );
        assert_eq!(launch_context["process_id"], "proc-riko");
        assert!(!still_tracked(&hcom_dir, pid));
    }

    #[cfg(unix)]
    #[test]
    #[serial]
    fn orphan_recovery_by_name_prefers_a_real_orphan_over_an_adopted_one() {
        // Two PTYs once named riko: one rejoined as melo, the other is orphaned.
        let (_dir, hcom_dir, _home, _guard) = crate::hooks::test_helpers::isolated_test_env();
        let db = HcomDb::open().unwrap();
        insert_live_row(&db, "melo", Some("sess-riko"));
        db.set_process_binding("proc-riko", "sess-riko", "melo")
            .unwrap();
        let adopted_pid = track_riko_pty(&hcom_dir);
        let orphan_pid = std::os::unix::process::parent_id();
        let pidfile = hcom_dir.join(".tmp").join("launched_pids.json");
        let mut entries: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&pidfile).unwrap()).unwrap();
        entries[orphan_pid.to_string()] = json!({
            "tool": "claude",
            "names": ["riko"],
            "launched_at": crate::shared::time::now_epoch_f64(),
            "process_id": "proc-other",
            "session_id": "sess-other",
        });
        std::fs::write(&pidfile, entries.to_string()).unwrap();

        let ctx = make_ctx(&[], "/tmp/project");
        assert_eq!(start_from_orphan(&db, &hcom_dir, "riko", &ctx).unwrap(), 0);
        assert_eq!(
            db.get_instance_full("melo").unwrap().unwrap().pid,
            Some(adopted_pid as i64)
        );
        assert_eq!(
            db.get_instance_full("riko").unwrap().unwrap().pid,
            Some(orphan_pid as i64),
            "the real orphan is recovered, not skipped"
        );
    }

    #[test]
    #[serial]
    fn orphan_rejoined_by_session_is_adopted() {
        // The row carries the PTY's session but lost its process binding.
        let (_dir, hcom_dir, _home, _guard) = crate::hooks::test_helpers::isolated_test_env();
        let db = HcomDb::open().unwrap();
        insert_live_row(&db, "riko", Some("sess-riko"));
        let pid = track_riko_pty(&hcom_dir);

        let ctx = make_ctx(&[], "/tmp/project");
        assert_eq!(start_from_orphan(&db, &hcom_dir, "riko", &ctx).unwrap(), 0);
        assert_eq!(instance_names(&db), vec!["riko"]);
        assert_eq!(
            db.get_instance_full("riko").unwrap().unwrap().pid,
            Some(pid as i64)
        );
        assert_eq!(
            db.get_process_binding("proc-riko").unwrap().as_deref(),
            Some("riko"),
            "adoption by session repairs the missing process binding"
        );
        assert!(!still_tracked(&hcom_dir, pid));
    }

    #[test]
    #[serial]
    fn orphan_recovery_mints_when_name_belongs_to_another_pty() {
        let (_dir, hcom_dir, _home, _guard) = crate::hooks::test_helpers::isolated_test_env();
        let db = HcomDb::open().unwrap();
        // Same session and name, but bound to a different PTY: not ours.
        insert_live_row(&db, "riko", Some("sess-riko"));
        db.set_process_binding("proc-other", "sess-riko", "riko")
            .unwrap();
        let pid = track_riko_pty(&hcom_dir);

        let ctx = make_ctx(&[], "/tmp/project");
        assert_eq!(
            start_from_orphan(&db, &hcom_dir, &pid.to_string(), &ctx).unwrap(),
            0
        );
        let riko = db.get_instance_full("riko").unwrap().unwrap();
        assert_eq!(riko.pid, None, "another PTY's row must not be taken over");
        assert_eq!(
            db.get_process_binding("proc-other").unwrap().as_deref(),
            Some("riko")
        );
        let recovered = db.get_process_binding("proc-riko").unwrap().unwrap();
        assert_ne!(recovered, "riko");
        assert_eq!(instance_names(&db).len(), 2);
    }
}
