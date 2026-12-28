//! Grok: session binding, status and message delivery, all over Grok's own ACP.
//! hcom installs no Grok hooks.
//!
//! `hcom grok` runs the TUI against a private leader socket. This thread
//! attaches a second client to that leader (`grok agent --leader
//! --leader-socket <sock> stdio`, the official stdio bridge, which handles
//! leader framing and reconnects). On this leader only the TUI opens
//! sessions, so:
//!
//! - **Binding.** Every visible resident session in the roster
//!   (`x.ai/sessions/list`) belongs to the TUI. A read-only session-info
//!   request subscribes hcom to live events and binds the instance to the TUI's
//!   current one: the first to appear, then any that newly appears idle
//!   (`/new`, `/resume` from disk). Switching the TUI to a session that is
//!   already open emits nothing, so hcom follows that switch when a user
//!   prompt starts running there.
//! - **Status.** The leader broadcasts each session's queue, tool calls,
//!   pending approvals and turn ends to every attached client.
//!   On reconnect the roster recovers coarse activity, including pending
//!   human input. Existing approvals remain with the TUI; subscribing does
//!   not replay their requests or change the session's configuration.
//! - **Delivery.** Each mailbox batch is queued as an ordinary prompt with
//!   `sendNow:false`. Nothing is typed into the TUI composer, so the user's
//!   draft is never touched, and a busy session runs the batch after its
//!   current work.
//!
//! Grok uses our `promptId` as the queue entry id. The batch is acknowledged
//! when Grok reports that entry running (`x.ai/queue/changed`), i.e. once it
//! is part of the model's turn, when Grok injects it into the running turn
//! (`x.ai/session/interjection`, follow-up behavior Steer), or when the prompt
//! request returns a result. A batch that never started (removed from the queue, transport lost) stays
//! unread and is queued again later: at-least-once, never silently dropped.
//!
//! When the leader restarts (it does so to apply an auto-update), the bridge
//! reconnects to the new one, replays the session loads and announces it with
//! `x.ai/leader_reconnected`. Requests the old leader had not answered never
//! will be, so hcom handles it as a lost connection.

use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock, mpsc};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

use crate::db::HcomDb;
use crate::hooks::{DeliveryAck, common};
use crate::instance_lifecycle as lifecycle;
use crate::notify::NotifyServer;
use crate::shared::{ST_ACTIVE, ST_BLOCKED, ST_LISTENING};

use super::{DeliveryState, LaunchOutcome, TitleWake, ToolConfig, log_info, log_warn};

const POLL: Duration = Duration::from_millis(100);
const SETUP_TIMEOUT: Duration = Duration::from_secs(15);
/// How long hcom lets Grok's TUI open a session before connecting regardless,
/// e.g. while a login screen is up. Leaves the rest of `SETUP_TIMEOUT` for the
/// handshake.
const TUI_FIRST_WAIT: Duration = Duration::from_secs(10);
const RECONNECT_MAX: Duration = Duration::from_secs(30);
/// Fast roster poll interval: until the TUI has a session (e.g. its
/// `--resume` picker is still open), and for a while after a hint that it
/// opened one.
const ROSTER_FAST_POLL: Duration = Duration::from_millis(500);
/// The hints (setup broadcasts) can precede the new session's roster entry.
const ROSTER_FAST_WINDOW: Duration = Duration::from_secs(5);
/// Backstop for a switch whose hint was missed.
const ROSTER_SLOW_POLL: Duration = Duration::from_secs(15);
/// Wait before re-queueing a batch whose prompt was dropped before it ran
/// (user removed it from the queue, prompt error, transport lost).
const REQUEUE_DELAY: Duration = Duration::from_millis(if cfg!(test) { 200 } else { 10_000 });
/// Wait before retrying a failed live-event subscription.
const SUBSCRIBE_RETRY_DELAY: Duration = Duration::from_secs(2);
/// Grok Build 2.0 (the `unified` channel) runs sessions in a background service
/// and drops `--leader` from the stdio bridge, printing this. The bridge then
/// answers for an empty agent of its own, so without this check hcom would
/// report a listening agent that no message can reach.
const LEADER_IGNORED: &str = "ignoring --leader";
const LEADER_UNSUPPORTED: &str = "this Grok runs sessions in its background service (Grok Build 2.0), \
     which hcom cannot reach yet, so messages will not arrive. \
     To go back to 1.x, run `grok update --legacy-stable` or see https://docs.grok.com/build/whats-new";
/// Private leader sockets: `hcom-grok-<hcom PID>-<random>.sock`.
const SOCKET_PREFIX: &str = "hcom-grok-";
/// Prompts hcom queues carry this `promptId` prefix.
const HCOM_PROMPT_ID_PREFIX: &str = "hcom-";
/// Grok gets nothing injected per run: everything hcom needs arrives over the
/// ACP client above. Registering as per-run keeps it out of the global
/// hook-install paths (`hcom hooks`, status, launch).
pub(crate) static PER_RUN: crate::hooks::runtime::PerRunAdapter =
    crate::hooks::runtime::PerRunAdapter {
        prepare: |ctx| {
            Ok(crate::hooks::runtime::RuntimeInjection {
                args: ctx.args.clone(),
                env: Vec::new(),
            })
        },
        cleanup_legacy: |_| Ok(()),
        ensure_permissions: None,
        managed_value_flags: &[],
        strip_legacy_args: None,
    };

#[derive(Debug, thiserror::Error)]
#[error("{0}: timed out")]
struct TimedOut(String);

#[derive(Clone, Debug)]
pub(crate) struct Launch {
    command: String,
    prefix: Vec<String>,
    socket: String,
    no_subagents: bool,
}

/// Flags before a `--` prompt marker.
fn flags<'a>(args: &'a [&'a str]) -> impl Iterator<Item = &'a str> {
    args.iter().copied().take_while(|arg| *arg != "--")
}

impl Launch {
    pub(crate) fn validate_args(args: &[&str]) -> Result<()> {
        let errors = crate::tools::launch_arg_validation::validate_grok_args(args);
        if !errors.is_empty() {
            bail!("{}", errors.join("\n"));
        }
        Ok(())
    }

    pub(crate) fn new(command: &str, prefix: &[String], args: &[&str]) -> Result<Self> {
        Self::validate_args(args)?;
        // The PID lets `sweep_leaders` tell whose leader this was. Half a UUID
        // keeps the path within macOS's 104 bytes for a socket address.
        let id = uuid::Uuid::new_v4().simple().to_string();
        Ok(Self {
            command: command.to_string(),
            prefix: prefix.to_vec(),
            socket: std::env::temp_dir()
                .join(format!(
                    "{SOCKET_PREFIX}{}-{}.sock",
                    std::process::id(),
                    &id[..16]
                ))
                .to_string_lossy()
                .into_owned(),
            no_subagents: flags(args).any(|arg| arg == "--no-subagents"),
        })
    }

    pub(crate) fn tui_args(&self) -> Vec<String> {
        vec![
            "--leader".into(),
            "--leader-socket".into(),
            self.socket.clone(),
        ]
    }

    /// Stop this launch's private leader and remove its socket files.
    ///
    /// Grok leaders run with `--no-exit-on-disconnect` (they are meant to be
    /// shared), so this one would outlive the agent. The leader writes its
    /// PID to the socket's sibling `.lock` (`x.sock` -> `x.lock`).
    pub(crate) fn stop_leader(&self) {
        stop_leader_at(std::path::Path::new(&self.socket));
    }

    /// Env for the TUI and the ACP client. The leader is spawned by whichever
    /// connects first and inherits it; `--no-subagents` itself has no effect
    /// in leader mode.
    pub(crate) fn child_env(&self) -> Vec<(String, String)> {
        if self.no_subagents {
            vec![("GROK_SUBAGENTS".into(), "0".into())]
        } else {
            Vec::new()
        }
    }
}

/// Stop leaders whose hcom process died without doing it (SIGKILL, a crash).
/// Runs at each Grok launch.
pub(crate) fn sweep_leaders() {
    sweep_leaders_in(&std::env::temp_dir());
}

fn sweep_leaders_in(dir: &std::path::Path) {
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.extension().is_none_or(|ext| ext != "lock") {
            continue;
        }
        // Older hcom versions put a whole UUID here, which names no owner.
        let owner = entry.file_name().to_str().and_then(|name| {
            let (pid, id) = name.strip_prefix(SOCKET_PREFIX)?.split_once('-')?;
            (!id.contains('-')).then(|| pid.parse::<u32>().ok())?
        });
        if owner.is_none_or(crate::sys::process::is_alive) {
            continue;
        }
        // Leave a held lock alone unless its PID is a leader here: a container
        // sharing this directory has PIDs of its own, and Windows lets nobody
        // read a locked file.
        if leader_holds(&path) && !lock_pid(&path).is_some_and(is_leader) {
            continue;
        }
        stop_leader_at(&path.with_extension("sock"));
    }
}

/// Whether a running leader holds its lock file. One that exited leaves its PID
/// behind, and that PID may belong to another process by now.
fn leader_holds(lock: &std::path::Path) -> bool {
    std::fs::File::open(lock)
        .is_ok_and(|file| matches!(file.try_lock(), Err(std::fs::TryLockError::WouldBlock)))
}

fn lock_pid(lock: &std::path::Path) -> Option<u32> {
    std::fs::read_to_string(lock).ok()?.trim().parse().ok()
}

fn is_leader(pid: u32) -> bool {
    Command::new("ps")
        .args(["-o", "command=", "-p", &pid.to_string()])
        .output()
        .is_ok_and(|ps| String::from_utf8_lossy(&ps.stdout).contains("agent leader"))
}

fn stop_leader_at(socket: &std::path::Path) {
    let lock = socket.with_extension("lock");
    if let Some(pid) = lock_pid(&lock).filter(|_| leader_holds(&lock)) {
        crate::sys::process::terminate(pid);
        let deadline = Instant::now() + Duration::from_secs(3);
        while crate::sys::process::is_alive(pid) && Instant::now() < deadline {
            std::thread::sleep(POLL);
        }
        if crate::sys::process::is_alive(pid) {
            crate::sys::process::kill(pid);
        }
        log_info("native", "grok.leader.stopped", &format!("pid={pid}"));
    }
    let _ = std::fs::remove_file(socket);
    let _ = std::fs::remove_file(lock);
}

#[derive(Debug)]
enum Event {
    Response(Value),
    /// `method` without the ext `_` prefix, `params` unwrapped.
    Notification {
        method: String,
        params: Value,
    },
    /// A request from Grok. Shared interactions (permission, question, plan
    /// approval) reach every client, first answer wins; the TUI answers them
    /// unless hcom auto-approves.
    Request {
        id: Value,
        method: String,
        params: Value,
    },
    Closed(String),
}

struct Client {
    child: Child,
    input: ChildStdin,
    events: mpsc::Receiver<Event>,
    next_id: u64,
}

impl Client {
    /// Start the bridge process, before any handshake.
    fn start(launch: &Launch, cwd: &str) -> Result<Self> {
        let mut command = Command::new(&launch.command);
        command
            .args(&launch.prefix)
            .args([
                "agent",
                "--leader",
                "--leader-socket",
                &launch.socket,
                "stdio",
            ])
            .current_dir(cwd)
            .envs(launch.child_env())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(0x08000000); // CREATE_NO_WINDOW
        }
        let mut child = command.spawn().context("start Grok ACP client")?;
        let input = child.stdin.take().context("ACP stdin unavailable")?;
        let output = child.stdout.take().context("ACP stdout unavailable")?;
        let stderr = child.stderr.take().context("ACP stderr unavailable")?;
        let (sender, events) = mpsc::channel();
        let closer = sender.clone();
        // The bridge is invisible to the user; its errors only surface here.
        std::thread::spawn(move || {
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                if line.contains(LEADER_IGNORED) {
                    let _ = closer.send(Event::Closed(LEADER_UNSUPPORTED.into()));
                }
                if !line.trim().is_empty() {
                    log_warn(
                        "native",
                        "grok.acp.stderr",
                        &super::truncate_chars(&line, 500),
                    );
                }
            }
        });
        std::thread::spawn(move || {
            for line in BufReader::new(output).lines() {
                let event = match line {
                    Ok(line) => match serde_json::from_str::<Value>(&line) {
                        Ok(value) => classify_event(value),
                        Err(_) => Some(Event::Closed("invalid JSON from Grok ACP client".into())),
                    },
                    Err(error) => Some(Event::Closed(format!("ACP read failed: {error}"))),
                };
                if let Some(event) = event {
                    let closed = matches!(event, Event::Closed(_));
                    if sender.send(event).is_err() || closed {
                        return;
                    }
                }
            }
            let _ = sender.send(Event::Closed("Grok ACP client exited".into()));
        });
        Ok(Self {
            child,
            input,
            events,
            next_id: 0,
        })
    }

    fn connect(
        launch: &Launch,
        cwd: &str,
        running: &AtomicBool,
        deadline: Instant,
    ) -> Result<Self> {
        let mut client = Self::start(launch, cwd)?;
        client.wait_for_tui(running, Instant::now() + TUI_FIRST_WAIT)?;
        let init = client.request(
            "initialize",
            json!({
                "protocolVersion": 1,
                "clientCapabilities": {"fs": {"readTextFile": false, "writeTextFile": false}, "terminal": false},
                "clientInfo": {"name": "hcom", "version": env!("CARGO_PKG_VERSION")}
            }),
            running,
            deadline,
        )?;
        // Grok picks the method (cached login, API key, ...); re-deriving it
        // here would break setups it already handles.
        if let Some(method) = init["_meta"]["defaultAuthMethodId"].as_str() {
            client.request(
                "authenticate",
                json!({"methodId": method}),
                running,
                deadline,
            )?;
        }
        log_info("native", "grok.acp.connected", "");
        Ok(client)
    }

    /// Wait until Grok's own TUI has initialized the leader.
    ///
    /// The leader keeps the settings of whichever client initializes it first,
    /// and starts every session with them: `--rules` (hcom's bootstrap), a
    /// system prompt override, capabilities. Were hcom first, the TUI's would be
    /// silently dropped. Listing sessions needs no `initialize`, and only an
    /// initialized client can open the resident session this waits for.
    fn wait_for_tui(&mut self, running: &AtomicBool, until: Instant) -> Result<()> {
        while running.load(Ordering::Acquire) && Instant::now() < until {
            let result = match self.request("_x.ai/sessions/list", json!({}), running, until) {
                Ok(result) => result,
                // No answer in time: connect without the TUI rather than not at all.
                Err(error) if error.is::<TimedOut>() => break,
                Err(error) => return Err(error),
            };
            if roster_sessions(&result)
                .iter()
                .any(|session| session["resident"] == true)
            {
                return Ok(());
            }
            std::thread::sleep(POLL);
        }
        log_warn("native", "grok.acp.no_tui_session", "");
        Ok(())
    }

    fn send(&mut self, method: &str, params: Value) -> Result<u64> {
        self.next_id += 1;
        let id = self.next_id;
        let request = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        serde_json::to_writer(&mut self.input, &request)?;
        self.input.write_all(b"\n")?;
        self.input.flush()?;
        Ok(id)
    }

    /// Answer a request from Grok.
    fn respond(&mut self, id: Value, result: Value) -> Result<()> {
        serde_json::to_writer(
            &mut self.input,
            &json!({"jsonrpc": "2.0", "id": id, "result": result}),
        )?;
        self.input.write_all(b"\n")?;
        self.input.flush()?;
        Ok(())
    }

    /// Blocking request; only for the handshake, before anything else is in
    /// flight (other events are discarded while waiting).
    fn request(
        &mut self,
        method: &str,
        params: Value,
        running: &AtomicBool,
        deadline: Instant,
    ) -> Result<Value> {
        let id = self.send(method, params)?;
        while running.load(Ordering::Acquire) && Instant::now() < deadline {
            match self.events.recv_timeout(POLL) {
                Ok(Event::Response(value)) if value["id"].as_u64() == Some(id) => {
                    if let Some(error) = value.get("error") {
                        bail!("{method}: {error}");
                    }
                    return Ok(value["result"].clone());
                }
                Ok(Event::Closed(error)) => bail!("{error}"),
                Ok(_) => {}
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => bail!("ACP reader stopped"),
            }
        }
        Err(TimedOut(method.into()).into())
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn classify_event(value: Value) -> Option<Event> {
    let Some(method) = value.get("method").and_then(Value::as_str) else {
        return value.get("id").is_some().then_some(Event::Response(value));
    };
    let mut params = value.get("params").cloned().unwrap_or(Value::Null);
    let method = match method.strip_prefix('_') {
        // Gateway-wrapped ext: `{"method":"_x.ai/foo","params":{"method":"x.ai/foo","params":{…}}}`.
        Some(bare) => match params.get("method").and_then(Value::as_str) {
            Some(inner) => {
                let inner = inner.to_string();
                params = params.get("params").cloned().unwrap_or(Value::Null);
                inner
            }
            None => bare.to_string(),
        },
        None => method.to_string(),
    };
    Some(match value.get("id") {
        Some(id) => Event::Request {
            id: id.clone(),
            method,
            params,
        },
        None => Event::Notification { method, params },
    })
}

/// The `session/request_permission` option id of the given kind.
fn permission_option(params: &Value, kind: &str) -> Option<String> {
    params["options"]
        .as_array()?
        .iter()
        .find(|option| option["kind"] == kind)
        .and_then(|option| str_of(option, "optionId"))
        .map(str::to_string)
}

/// The shell command a permission request is for, if it is one.
fn permission_command(params: &Value) -> Option<&str> {
    let call = &params["toolCall"];
    let input = &call["rawInput"];
    // POSIX shell only: `is_safe_hcom_command` parses POSIX quoting, and
    // PowerShell reads `\;` as a separator, so it never auto-approves.
    let posix = match input["variant"].as_str() {
        Some(variant) => variant == "Bash",
        None => call["kind"] == "execute" && !cfg!(windows),
    };
    posix.then(|| str_of(input, "command")).flatten()
}

// ── Session tracking ────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq)]
enum Status {
    Prompt,
    Tool { name: String, input: Value },
    Blocked(String),
    Listening(String),
}

#[derive(Debug, Clone, PartialEq)]
enum Effect {
    /// The TUI is now on this session.
    Bind {
        session: String,
        cwd: String,
    },
    /// Subscribe to this session's live events.
    Subscribe {
        session: String,
    },
    Status(Status),
    RefreshRoster,
}

#[derive(Debug)]
struct RosterEntry {
    cwd: String,
    working: bool,
    last_change: i64,
}

/// Which session the TUI is on and what it is doing, from the leader's
/// broadcasts. Pure: the run loop applies the effects.
#[derive(Default)]
struct Tracker {
    bound: Option<String>,
    /// Visible resident sessions (id → cwd) at the last roster; `None` before
    /// the first roster of a connection.
    resident: Option<HashMap<String, String>>,
    /// Subagent session → the session that spawned it. Subagents never bind;
    /// only the bound session's own subagents speak for it.
    children: HashMap<String, String>,
    /// Each session's running queue entry, to see turn starts once.
    running: HashMap<String, String>,
    /// For restoring the tool status once an approval is answered.
    last_tool: Option<(String, Value)>,
    /// Open approvals/questions (by tool call id) in the bound session and
    /// its subagents; the turn stays blocked until all are answered.
    interactions: HashSet<String>,
    /// Coarse live state also recovers approvals whose reverse-request was
    /// sent while this observer was disconnected. The TUI still owns them.
    activities: HashMap<String, String>,
    roster_blocked: bool,
    recover_status_on_roster: bool,
}

fn str_of<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value
        .get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
}

fn turn_end_context(update: &Value) -> String {
    match str_of(update, "stop_reason").unwrap_or("end_turn") {
        "end_turn" => String::new(),
        "cancelled" => "cancelled".into(),
        "error" => format!(
            "failure:{}",
            str_of(update, "error_kind").unwrap_or("error")
        ),
        // rate_limit, max_tokens, refusal, ...
        other => format!("failure:{other}"),
    }
}

impl Tracker {
    fn is_bound(&self, session: &str) -> bool {
        self.bound.as_deref() == Some(session)
    }

    fn bind(&mut self, session: &str, cwd: &str) -> Effect {
        self.bound = Some(session.to_string());
        self.last_tool = None;
        self.interactions.clear();
        self.roster_blocked = false;
        self.recover_status_on_roster = true;
        Effect::Bind {
            session: session.to_string(),
            cwd: cwd.to_string(),
        }
    }

    /// Reset per-connection state after (re)connecting.
    fn reconnected(&mut self) {
        self.resident = None;
        self.running.clear();
        self.interactions.clear();
        self.activities.clear();
        self.roster_blocked = false;
        self.last_tool = None;
        self.recover_status_on_roster = true;
    }

    fn on_roster(&mut self, sessions: &[Value]) -> Vec<Effect> {
        self.activities = sessions
            .iter()
            .filter(|entry| entry["resident"] == true)
            .filter_map(|entry| {
                Some((
                    str_of(entry, "sessionId")?.to_string(),
                    str_of(entry, "activity")?.to_string(),
                ))
            })
            .collect();
        let visible: HashMap<String, RosterEntry> = sessions
            .iter()
            .filter(|entry| entry["resident"] == true)
            .filter_map(|entry| {
                let id = str_of(entry, "sessionId")?;
                (!self.children.contains_key(id)).then(|| {
                    (
                        id.to_string(),
                        RosterEntry {
                            cwd: str_of(entry, "cwd").unwrap_or_default().to_string(),
                            working: entry["activity"] == "working",
                            last_change: entry["lastChangeUnixMs"].as_i64().unwrap_or(0),
                        },
                    )
                })
            })
            .collect();
        let previous = self.resident.replace(
            visible
                .iter()
                .map(|(id, entry)| (id.clone(), entry.cwd.clone()))
                .collect(),
        );
        let is_new = |id: &str| previous.as_ref().is_none_or(|prev| !prev.contains_key(id));
        let mut effects: Vec<Effect> = visible
            .iter()
            .filter(|(id, _)| is_new(id))
            .map(|(id, _)| Effect::Subscribe {
                session: id.clone(),
            })
            .collect();
        let newest = |candidates: &mut dyn Iterator<Item = (&String, &RosterEntry)>| {
            candidates
                .max_by_key(|(_, entry)| entry.last_change)
                .map(|(id, entry)| (id.clone(), entry.cwd.clone()))
        };
        let target = if self.bound.is_none() {
            newest(&mut visible.iter())
        } else if previous.is_some() {
            // Newly resident and idle: the TUI just created or resumed it. A
            // new session that is already working is followed at its first
            // user prompt instead.
            newest(
                &mut visible
                    .iter()
                    .filter(|(id, entry)| is_new(id) && !entry.working),
            )
        } else {
            None
        };
        if let Some((session, cwd)) = target.filter(|(id, _)| !self.is_bound(id)) {
            effects.push(self.bind(&session, &cwd));
        }
        let recover = std::mem::take(&mut self.recover_status_on_roster);
        if let Some(status) = self.recover_status(recover) {
            effects.push(Effect::Status(status));
        }
        effects
    }

    /// Roster snapshots recover coarse status without reloading the actor.
    /// Keep detailed tool/approval status from live events whenever possible.
    fn recover_status(&mut self, reconnect: bool) -> Option<Status> {
        // During normal streaming only reverse-requests mean a human is
        // needed. Grok's PendingInteractionGuard wraps PermissionHandle::request
        // before the manager decides whether to prompt, so roster needs_input
        // can also cover automatic decisions. Use it to recover missed state.
        if !reconnect && !self.roster_blocked {
            return None;
        }
        let needs_input = self
            .activities
            .iter()
            .any(|(session, activity)| activity == "needs_input" && self.speaks_for_bound(session));
        if needs_input {
            if self.interactions.is_empty() && (!self.roster_blocked || reconnect) {
                self.roster_blocked = true;
                return Some(Status::Blocked("input".into()));
            }
            return None;
        }
        self.roster_blocked = false;
        if !self.interactions.is_empty() {
            return None;
        }
        match self
            .activities
            .get(self.bound.as_ref()?)
            .map(String::as_str)
        {
            Some("working") => Some(match self.last_tool.clone() {
                Some((name, input)) => Status::Tool { name, input },
                None => Status::Prompt,
            }),
            Some("idle" | "completed") => Some(Status::Listening(String::new())),
            _ => None,
        }
    }

    fn can_retry_detached(&self, session: &str) -> bool {
        self.resident.is_some()
            && !matches!(
                self.activities.get(session).map(String::as_str),
                Some("working" | "needs_input")
            )
    }

    /// A shared interaction Grok is asking a human about. Only these block:
    /// approvals Grok decides itself never reach the prompter.
    fn on_request(&mut self, method: &str, params: &Value) -> Vec<Effect> {
        let what = match method {
            "session/request_permission" => "approval",
            "x.ai/ask_user_question" => "question",
            "x.ai/exit_plan_mode" => "plan_approval",
            "x.ai/mcp/elicit" => "mcp_input",
            _ => return Vec::new(),
        };
        let session = str_of(params, "sessionId").unwrap_or_default();
        // A subagent waiting on a human blocks its parent's turn too.
        if !self.speaks_for_bound(session) {
            return Vec::new();
        }
        let call = params
            .pointer("/toolCall/toolCallId")
            .and_then(Value::as_str)
            .or_else(|| str_of(params, "toolCallId"))
            .unwrap_or(method);
        self.interactions.insert(call.to_string());
        vec![Effect::Status(Status::Blocked(what.to_string()))]
    }

    /// Whether a permission request belongs to the bound session or its
    /// subagents, i.e. is hcom's to auto-approve.
    fn owns(&self, params: &Value) -> bool {
        self.speaks_for_bound(str_of(params, "sessionId").unwrap_or_default())
    }

    /// The bound session itself, or a subagent (at any depth) it spawned. A
    /// subagent of a session the TUI switched away from is not.
    fn speaks_for_bound(&self, session: &str) -> bool {
        let mut current = session;
        // Bounded walk: spawn records cannot form a cycle, but never trust that.
        for _ in 0..16 {
            if self.is_bound(current) {
                return true;
            }
            match self.children.get(current) {
                Some(parent) => current = parent,
                None => return false,
            }
        }
        false
    }

    fn on_notification(&mut self, method: &str, params: &Value) -> Vec<Effect> {
        let session = str_of(params, "sessionId").unwrap_or_default();
        match method {
            "x.ai/queue/changed" => {
                let Some(prompt) = str_of(params, "runningPromptId") else {
                    self.running.remove(session);
                    return Vec::new();
                };
                if self.running.get(session).map(String::as_str) == Some(prompt) {
                    return Vec::new();
                }
                self.running.insert(session.to_string(), prompt.to_string());
                // hcom's own batches set their status on ack.
                let user_prompt = !prompt.starts_with(HCOM_PROMPT_ID_PREFIX)
                    && str_of(params, "runningKind").is_none_or(|kind| kind == "prompt");
                if !user_prompt {
                    return Vec::new();
                }
                if self.is_bound(session) {
                    return vec![Effect::Status(Status::Prompt)];
                }
                // Only the TUI's user prompts here: it switched to this session.
                let cwd = self
                    .resident
                    .as_ref()
                    .and_then(|resident| resident.get(session))
                    .cloned();
                match cwd {
                    Some(cwd) if !self.children.contains_key(session) => {
                        vec![self.bind(session, &cwd), Effect::Status(Status::Prompt)]
                    }
                    _ => Vec::new(),
                }
            }
            "session/update" if self.is_bound(session) => {
                let update = &params["update"];
                if update["sessionUpdate"] != "tool_call" {
                    return Vec::new();
                }
                let name = update
                    .pointer("/_meta/x.ai~1tool/name")
                    .and_then(Value::as_str)
                    .or_else(|| str_of(update, "title"))
                    .unwrap_or("tool")
                    .to_string();
                let input = update.get("rawInput").cloned().unwrap_or(Value::Null);
                self.last_tool = Some((name.clone(), input.clone()));
                vec![Effect::Status(Status::Tool { name, input })]
            }
            "x.ai/session_notification" => {
                let update = &params["update"];
                let kind = update["sessionUpdate"].as_str().unwrap_or_default();
                if kind == "subagent_spawned" {
                    if let Some(child) = str_of(update, "child_session_id") {
                        self.children.insert(child.to_string(), session.to_string());
                    }
                    return Vec::new();
                }
                match kind {
                    // Also announced for approvals Grok decides itself (rules,
                    // auto mode), so only the request counts (`on_request`).
                    "interaction_resolved" => {
                        let removed = self
                            .interactions
                            .remove(str_of(update, "tool_call_id").unwrap_or_default());
                        if self.roster_blocked && self.interactions.is_empty() {
                            return vec![Effect::RefreshRoster];
                        }
                        if !removed || !self.interactions.is_empty() {
                            return Vec::new();
                        }
                        vec![Effect::Status(match self.last_tool.clone() {
                            Some((name, input)) => Status::Tool { name, input },
                            None => Status::Prompt,
                        })]
                    }
                    "turn_completed" if self.is_bound(session) => {
                        // A queued prompt may already be running.
                        let ended = str_of(update, "prompt_id");
                        match self.running.get(session) {
                            Some(running) if Some(running.as_str()) != ended => Vec::new(),
                            _ => vec![Effect::Status(Status::Listening(turn_end_context(update)))],
                        }
                    }
                    _ => Vec::new(),
                }
            }
            "x.ai/sessions/changed" => {
                for removed in params["removed"].as_array().into_iter().flatten() {
                    if let Some(id) = removed.as_str() {
                        self.activities.remove(id);
                        if let Some(resident) = self.resident.as_mut() {
                            resident.remove(id);
                        }
                    }
                }
                let mut unknown = false;
                for entry in params["upserted"].as_array().into_iter().flatten() {
                    let Some(id) = str_of(entry, "sessionId") else {
                        continue;
                    };
                    if entry["resident"] == true {
                        if let Some(activity) = str_of(entry, "activity") {
                            self.activities.insert(id.to_string(), activity.to_string());
                        }
                    } else {
                        self.activities.remove(id);
                    }
                    unknown |= !self.children.contains_key(id)
                        && self
                            .resident
                            .as_ref()
                            .is_none_or(|resident| !resident.contains_key(id));
                }
                let mut effects = Vec::new();
                if let Some(status) = self.recover_status(false) {
                    effects.push(Effect::Status(status));
                }
                if unknown {
                    effects.push(Effect::RefreshRoster);
                }
                effects
            }
            // Broadcast when a session is set up, without saying which.
            "x.ai/models/update" | "x.ai/mcp/servers_updated" | "x.ai/announcements/update" => {
                vec![Effect::RefreshRoster]
            }
            _ => Vec::new(),
        }
    }
}

// ── Delivery acknowledgement ────────────────────────────────────────────

/// A queued batch awaiting evidence that Grok ran it.
struct InFlight {
    /// The `session/prompt` request on the current connection; `None` once
    /// that connection is gone (ids restart on the next one).
    request_id: Option<u64>,
    session: String,
    prompt_id: String,
    /// The exact prompt text. It carries the batch's message ids, so it
    /// identifies this batch inside a combined turn.
    text: String,
    ack: DeliveryAck,
    /// The session's `updates.jsonl`, checked before re-queueing.
    transcript: std::path::PathBuf,
    /// When Grok answered `removedFromQueue`: either removed, or merged into
    /// the prompt ahead of it (which then runs its text). Only a combined-turn
    /// snapshot tells them apart, and it may arrive after the response.
    removed_at: Option<Instant>,
    /// When the ACP connection that queued it dropped. Grok keeps a queued
    /// prompt when its client disconnects, so the batch is followed through
    /// the reconnected client's queue snapshots, not treated as dropped.
    detached_at: Option<Instant>,
}

/// How long to wait after `removedFromQueue` for the snapshot showing a merge.
const MERGE_EVIDENCE_WAIT: Duration = Duration::from_secs(2);
/// How long a batch whose connection dropped waits for a queue snapshot
/// before the transcript decides, once its session is idle.
const DETACHED_WAIT: Duration = Duration::from_millis(if cfg!(test) { 500 } else { 30_000 });

#[derive(Debug, PartialEq, Eq)]
enum Outcome {
    /// Part of a turn: acknowledge.
    Delivered,
    /// Dropped before it ran: leave unread and queue again later.
    Dropped(String),
}

/// What a queue snapshot proves about our prompt. Only identity counts: our
/// prompt id running, or our exact text among the running combined texts
/// (Grok merges queued plain prompts into the front one).
fn queue_outcome(params: &Value, flight: &InFlight) -> Option<Outcome> {
    let running = params["runningPromptId"].as_str() == Some(flight.prompt_id.as_str());
    let merged = params["runningCombinedTexts"]
        .as_array()
        .is_some_and(|texts| texts.iter().any(|t| t.as_str() == Some(&flight.text)));
    if running || merged {
        return Some(Outcome::Delivered);
    }
    // After a reconnect nothing else will report it: still listed means
    // still queued; gone means it ran (the transcript will show it) or was
    // removed.
    if flight.detached_at.is_some() {
        let queued = params["entries"]
            .as_array()
            .is_some_and(|entries| entries.iter().any(|e| e["id"] == flight.prompt_id));
        return (!queued).then(|| Outcome::Dropped("gone from Grok's queue".into()));
    }
    // Absence proves nothing, even after `removedFromQueue`: the merge
    // snapshot can come later. `MERGE_EVIDENCE_WAIT` decides that case.
    None
}

/// Whether an `x.ai/session/interjection` is our prompt. With follow-up
/// behavior Steer, Grok moves a queued prompt into a running turn with the
/// same owner, so only into a turn hcom started: it announces it under our
/// prompt id, then answers the prompt `removedFromQueue`.
fn interjected(params: &Value, flight: &InFlight) -> bool {
    params["sessionId"].as_str() == Some(flight.session.as_str())
        && params["interjectionId"].as_str() == Some(flight.prompt_id.as_str())
}

/// Whether the session transcript shows the prompt text as sent: durable
/// proof it ran when the live evidence was lost (bridge disconnect, a merge
/// snapshot that never arrived).
fn ran_in_transcript(path: &std::path::Path, text: &str) -> bool {
    let Ok(content) = std::fs::read_to_string(path) else {
        return false;
    };
    // Only the live branch: a rewound batch is gone from the agent's context.
    crate::transcript::grok::live_lines(&content)
        .into_iter()
        .rev()
        .any(|line| {
            line.contains("user_message_chunk")
                && serde_json::from_str::<Value>(line).is_ok_and(|value| {
                    let update = &value["params"]["update"];
                    update["sessionUpdate"] == "user_message_chunk"
                        && update["content"]["text"]
                            .as_str()
                            .is_some_and(|sent| sent.contains(text))
                })
        })
}

/// What the `session/prompt` response proves. `None`: removed from the queue,
/// pending evidence of a merge.
fn response_outcome(value: &Value) -> Option<Outcome> {
    if let Some(error) = value.get("error") {
        return Some(Outcome::Dropped(format!("prompt failed: {error}")));
    }
    if value["result"]["_meta"]["completionKind"] == "removedFromQueue" {
        return None;
    }
    // Any other result, `cancelled` included, ends a turn that ran it.
    Some(Outcome::Delivered)
}

// ── Run loop ────────────────────────────────────────────────────────────

enum Pending {
    Roster,
    Subscribe(String),
}

/// The roster result, which the stdio bridge may wrap once more.
fn roster_sessions(result: &Value) -> &[Value] {
    result
        .get("sessions")
        .or_else(|| result.pointer("/result/sessions"))
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default()
}

fn subscription_error(response: &Value, session: &str) -> Option<String> {
    if let Some(error) = response.get("error") {
        return Some(error.to_string());
    }
    let result = &response["result"];
    let id = str_of(result, "sessionId")
        .or_else(|| result.pointer("/result/sessionId").and_then(Value::as_str));
    (id != Some(session)).then(|| "session is no longer resident".to_string())
}

/// Point the instance at `session`, as a hook-based SessionStart would.
/// Returns the instance name, which a switch to a session bound to another
/// identity changes.
fn apply_bind(
    db: &HcomDb,
    process_id: &str,
    current_name: &str,
    session: &str,
    cwd: &str,
) -> String {
    let first = db
        .get_instance_full(current_name)
        .ok()
        .flatten()
        .is_none_or(|instance| instance.session_id.is_none());
    // Resolves resume placeholders and identity switches; may rename.
    let name = crate::instance_binding::bind_session_to_process(db, session, Some(process_id))
        .unwrap_or_else(|| current_name.to_string());
    let first = first || name != current_name;
    let _ = db.rebind_instance_session(&name, session);
    let mut updates = serde_json::Map::new();
    if !cwd.is_empty() {
        updates.insert(
            "transcript_path".into(),
            Value::String(
                crate::transcript::grok::session_transcript_path(cwd, session)
                    .to_string_lossy()
                    .into_owned(),
            ),
        );
        updates.insert("directory".into(), Value::String(cwd.to_string()));
    }
    crate::instances::update_instance_position(db, &name, &updates);
    if first {
        crate::instance_binding::capture_and_store_launch_context(db, &name);
        lifecycle::set_status(db, &name, ST_LISTENING, "start", Default::default());
        crate::relay::worker::try_spawn_worker();
    }
    log_info(
        "native",
        "grok.acp.bound",
        &format!("instance={name} session={session}"),
    );
    name
}

/// Grok takes its bootstrap at launch, as rules every session keeps, and runs
/// no hcom hooks. A session with another name learns it with its first batch.
fn introduction(db: &HcomDb, name: &str) -> Option<String> {
    let instance = db.get_instance_full(name).ok().flatten()?;
    let ctx = crate::shared::context::HcomContext::from_os();
    let launched = ctx.raw_env.get("HCOM_INSTANCE_NAME")?;
    (instance.name_announced == 0 && !launched.is_empty() && launched != name)
        .then(|| common::renamed_bootstrap(db, &ctx, name, launched, "grok"))
}

/// Report a pending launch as blocked. `drive_launch_outcome` clears it to
/// ready once the cause goes away.
fn block_launch(
    db: &HcomDb,
    state: &DeliveryState,
    name: &str,
    outcome: &mut LaunchOutcome,
    reason: &str,
    detail: &str,
) {
    if !outcome.is_pending() {
        return;
    }
    let _ = db.set_status(name, ST_BLOCKED, "launch_blocked");
    let _ = db.emit_launch_blocked_event(name, ST_BLOCKED, "launch_blocked", reason, detail);
    super::mark_launch_phase_complete(state, outcome, LaunchOutcome::Blocked);
}

fn apply_status(db: &HcomDb, name: &str, status: &Status) {
    match status {
        Status::Prompt => lifecycle::set_status(db, name, ST_ACTIVE, "prompt", Default::default()),
        Status::Tool { name: tool, input } => {
            common::update_tool_status(db, name, "grok", tool, input)
        }
        Status::Blocked(context) => {
            lifecycle::set_status(db, name, ST_BLOCKED, context, Default::default())
        }
        Status::Listening(context) => {
            lifecycle::set_status(db, name, ST_LISTENING, context, Default::default())
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn run(
    launch: &Launch,
    running: &Arc<AtomicBool>,
    db: &mut HcomDb,
    notify: &NotifyServer,
    state: &DeliveryState,
    process_id: &str,
    current_name: &mut String,
    config: &ToolConfig,
    shared_name: &Option<Arc<RwLock<String>>>,
    shared_status: &Option<Arc<RwLock<String>>>,
    title_wake: &Option<TitleWake>,
    host_label: &mut super::host_label::HostLabel,
    launch_outcome: &mut LaunchOutcome,
) {
    let mut client: Option<Client> = None;
    let mut tracker = Tracker::default();
    let mut subscribed: HashSet<String> = HashSet::new();
    let mut pending: HashMap<u64, Pending> = HashMap::new();
    let mut roster_due: Option<Instant> = None;
    let mut roster_fast_until = Instant::now();
    let mut in_flight: Option<InFlight> = None;
    let mut subscribe_retry_at = Instant::now();
    let mut current_status = ST_LISTENING.to_string();
    let mut heartbeat = Instant::now();
    let mut connect_failures: u32 = 0;
    let mut retry_at = Instant::now();
    let mut requeue_at = Instant::now();
    let launched_at = Instant::now();
    while running.load(Ordering::Acquire) {
        super::refresh_title_state(super::TitleRefresh {
            db,
            process_id,
            current_name,
            current_status: &mut current_status,
            shared_name,
            shared_status,
            title_wake,
            tool: &config.tool,
            host_label,
        });
        // Ready once the bound session is subscribed: until then it is not
        // subscribed and nothing can be delivered.
        if client.is_some()
            && tracker
                .bound
                .as_ref()
                .is_some_and(|s| subscribed.contains(s))
        {
            super::drive_launch_outcome(
                db,
                state,
                current_name,
                &current_status,
                config,
                launch_outcome,
            );
        }
        if heartbeat.elapsed() >= Duration::from_secs(5) {
            db.reconnect_if_stale();
            // A stopped launch must not republish ports for a resumed name.
            if super::instance_owns_process_binding(db, process_id, current_name) {
                let _ = db.update_heartbeat(current_name);
                let _ = db.register_notify_port(current_name, notify.port());
                let _ = db.register_inject_port(current_name, &state.inject);
            }
            heartbeat = Instant::now();
        }
        let instance = match db.get_instance_full(current_name) {
            Ok(Some(instance)) => instance,
            Ok(None) => break,
            Err(error) => {
                log_warn("native", "grok.acp.instance_error", &format!("{error}"));
                notify.wait(POLL);
                continue;
            }
        };
        if client.is_none() {
            if Instant::now() < retry_at {
                notify.wait(POLL);
                continue;
            }
            match Client::connect(
                launch,
                &instance.directory,
                running,
                Instant::now() + SETUP_TIMEOUT,
            ) {
                Ok(connected) => {
                    client = Some(connected);
                    connect_failures = 0;
                    tracker.reconnected();
                    subscribed.clear();
                    pending.clear();
                    roster_due = Some(Instant::now());
                }
                Err(error) => {
                    if !running.load(Ordering::Acquire) {
                        break;
                    }
                    connect_failures += 1;
                    let backoff =
                        Duration::from_secs(1 << connect_failures.min(5)).min(RECONNECT_MAX);
                    retry_at = Instant::now() + backoff;
                    let detail = format!("Grok ACP connection failed: {error:#}");
                    log_warn(
                        "native",
                        "grok.acp.connect_failed",
                        &format!("attempt={connect_failures} retry_in={backoff:?}: {detail}"),
                    );
                    // Connection diagnostics also apply while launching/active.
                    let _ = db.update_instance_fields(
                        current_name,
                        &serde_json::Map::from_iter([
                            (
                                "status_context".into(),
                                serde_json::json!("acp_disconnected"),
                            ),
                            ("status_detail".into(), serde_json::json!(detail)),
                        ]),
                    );
                    // Retrying cannot help an unsupported Grok: say so at once.
                    let unsupported = detail.contains(LEADER_UNSUPPORTED);
                    if unsupported || launched_at.elapsed() >= SETUP_TIMEOUT {
                        block_launch(
                            db,
                            state,
                            current_name,
                            launch_outcome,
                            "grok_acp_connection",
                            &detail,
                        );
                    }
                    continue;
                }
            }
        }
        let Some(conn) = client.as_mut() else {
            continue;
        };

        let mut effects = Vec::new();
        let mut outcome = None;
        let mut closed = None;
        while let Ok(event) = conn.events.try_recv() {
            match event {
                Event::Closed(error) => {
                    closed = Some(error);
                    break;
                }
                Event::Response(value) => {
                    let id = value["id"].as_u64();
                    match id.and_then(|id| pending.remove(&id)) {
                        Some(Pending::Roster) => match value.get("error") {
                            Some(error) => {
                                log_warn("native", "grok.acp.roster_failed", &error.to_string())
                            }
                            None => {
                                let sessions = roster_sessions(&value["result"]);
                                effects.extend(tracker.on_roster(sessions))
                            }
                        },
                        Some(Pending::Subscribe(session)) => {
                            match subscription_error(&value, &session) {
                                Some(error) => {
                                    subscribe_retry_at = Instant::now() + SUBSCRIBE_RETRY_DELAY;
                                    let detail =
                                        format!("Grok session subscription failed: {error}");
                                    log_warn(
                                        "native",
                                        "grok.acp.subscribe_failed",
                                        &format!("session={session}: {detail}"),
                                    );
                                    // Readiness waits for the bound session subscription.
                                    if tracker.bound.as_deref() == Some(session.as_str())
                                        && launched_at.elapsed() >= SETUP_TIMEOUT
                                    {
                                        block_launch(
                                            db,
                                            state,
                                            current_name,
                                            launch_outcome,
                                            "grok_session_subscribe",
                                            &detail,
                                        );
                                    }
                                }
                                None => {
                                    if tracker.is_bound(&session) {
                                        // Cover an approval opened between the
                                        // discovery poll and the subscription.
                                        tracker.recover_status_on_roster = true;
                                        roster_due = Some(Instant::now());
                                    }
                                    subscribed.insert(session);
                                }
                            }
                        }
                        None => {
                            if let Some(flight) = in_flight.as_mut()
                                && id.is_some()
                                && id == flight.request_id
                            {
                                outcome = response_outcome(&value);
                                if outcome.is_none() {
                                    flight.removed_at = Some(Instant::now());
                                }
                            }
                        }
                    }
                }
                Event::Notification { method, params } => {
                    if method == "x.ai/leader_reconnected" {
                        closed = Some("Grok leader restarted".into());
                        break;
                    }
                    if method == "x.ai/queue/changed"
                        && let Some(flight) = in_flight.as_ref()
                        && params["sessionId"].as_str() == Some(flight.session.as_str())
                    {
                        outcome = queue_outcome(&params, flight);
                    }
                    if method == "x.ai/session/interjection"
                        && in_flight.as_ref().is_some_and(|f| interjected(&params, f))
                    {
                        outcome = Some(Outcome::Delivered);
                    }
                    effects.extend(tracker.on_notification(&method, &params));
                }
                Event::Request { id, method, params } => {
                    let approve = (method == "session/request_permission"
                        && tracker.owns(&params)
                        && permission_command(&params).is_some_and(common::is_safe_hcom_command)
                        && crate::config::load_config_snapshot().core.auto_approve)
                        .then(|| permission_option(&params, "allow_once"))
                        .flatten();
                    match approve {
                        Some(option) => {
                            let answer =
                                json!({"outcome": {"outcome": "selected", "optionId": option}});
                            if let Err(error) = conn.respond(id, answer) {
                                closed = Some(format!("write failed: {error:#}"));
                                break;
                            }
                            log_info(
                                "native",
                                "grok.acp.auto_approved",
                                permission_command(&params).unwrap_or_default(),
                            );
                        }
                        None => effects.extend(tracker.on_request(&method, &params)),
                    }
                }
            }
            if outcome.is_some() {
                break;
            }
        }
        for effect in effects {
            match effect {
                Effect::Bind { session, cwd } => {
                    let cwd = if cwd.is_empty() {
                        instance.directory.clone()
                    } else {
                        cwd
                    };
                    *current_name = apply_bind(db, process_id, current_name, &session, &cwd);
                }
                Effect::Subscribe { session } => {
                    if subscribed.contains(&session)
                        || pending
                            .values()
                            .any(|p| matches!(p, Pending::Subscribe(s) if *s == session))
                    {
                        continue;
                    }
                    match conn.send("_x.ai/session/info", json!({"sessionId": session})) {
                        Ok(id) => {
                            pending.insert(id, Pending::Subscribe(session));
                        }
                        Err(error) => closed = Some(format!("write failed: {error:#}")),
                    }
                }
                Effect::Status(status) => apply_status(db, current_name, &status),
                Effect::RefreshRoster => {
                    roster_fast_until = Instant::now() + ROSTER_FAST_WINDOW;
                    let at = Instant::now() + ROSTER_FAST_POLL;
                    roster_due = Some(roster_due.map_or(at, |due| due.min(at)));
                }
            }
        }
        let roster_pending = pending.values().any(|p| matches!(p, Pending::Roster));
        if !roster_pending && roster_due.is_none() {
            let fast = tracker.bound.is_none() || Instant::now() < roster_fast_until;
            let interval = if fast {
                ROSTER_FAST_POLL
            } else {
                ROSTER_SLOW_POLL
            };
            roster_due = Some(Instant::now() + interval);
        }
        if !roster_pending && roster_due.is_some_and(|due| Instant::now() >= due) {
            roster_due = None;
            match conn.send("_x.ai/sessions/list", json!({})) {
                Ok(id) => {
                    pending.insert(id, Pending::Roster);
                }
                Err(error) => closed = Some(format!("write failed: {error:#}")),
            }
        }
        if let Some(error) = closed {
            client = None;
            retry_at = Instant::now() + Duration::from_secs(1);
            if let Some(flight) = in_flight.as_mut() {
                flight.request_id = None;
                flight.detached_at.get_or_insert_with(Instant::now);
            }
            log_warn("native", "grok.acp.disconnected", &error);
        }
        if outcome.is_none()
            && in_flight
                .as_ref()
                .and_then(|flight| flight.removed_at)
                .is_some_and(|at| at.elapsed() >= MERGE_EVIDENCE_WAIT)
        {
            outcome = Some(Outcome::Dropped("removed from Grok's queue".into()));
        }
        if outcome.is_none()
            && in_flight
                .as_ref()
                .filter(|flight| client.is_some() && tracker.can_retry_detached(&flight.session))
                .and_then(|flight| flight.detached_at)
                .is_some_and(|at| at.elapsed() >= DETACHED_WAIT)
        {
            outcome = Some(Outcome::Dropped(
                "no queue evidence after reconnecting".into(),
            ));
        }
        if let Some(outcome) = outcome
            && let Some(flight) = in_flight.take()
        {
            let outcome = match outcome {
                Outcome::Dropped(_) if ran_in_transcript(&flight.transcript, &flight.text) => {
                    Outcome::Delivered
                }
                other => other,
            };
            match outcome {
                Outcome::Delivered if flight.ack.instance_name != *current_name => {
                    // Queued under an identity a session switch retired: its
                    // messages were delivered, but status belongs to the
                    // current identity, so don't revive the old row.
                    if let Err(error) = db.ack_hook_delivery(
                        &flight.ack.instance_name,
                        flight.ack.last_event_id,
                        flight.ack.mark_announced,
                        None,
                    ) {
                        log_warn("native", "grok.acp.ack_failed", &format!("{error}"));
                    }
                }
                Outcome::Delivered => {
                    common::commit_delivery_ack(db, &flight.ack);
                    log_info(
                        "native",
                        "grok.acp.ack",
                        &format!(
                            "instance={} prompt={} cursor={}",
                            flight.ack.instance_name, flight.prompt_id, flight.ack.last_event_id
                        ),
                    );
                }
                Outcome::Dropped(reason) => {
                    // Still unread; queue it again after a pause.
                    requeue_at = Instant::now() + REQUEUE_DELAY;
                    log_warn(
                        "native",
                        "grok.acp.requeue",
                        &format!("prompt={} {reason}; kept unread", flight.prompt_id),
                    );
                }
            }
        }
        let Some(conn) = client.as_mut() else {
            continue;
        };
        // Requests carrying sessionId subscribe at the leader before the
        // request runs. session/info only reads the resident actor: unlike
        // session/load it cannot restore an old model, effort or client config.
        // Other sessions are retried when they become bound.
        if let Some(session) = tracker.bound.clone()
            && !subscribed.contains(&session)
            && !pending
                .values()
                .any(|p| matches!(p, Pending::Subscribe(s) if *s == session))
            && Instant::now() >= subscribe_retry_at
        {
            subscribe_retry_at = Instant::now() + SUBSCRIBE_RETRY_DELAY;
            match conn.send("_x.ai/session/info", json!({"sessionId": session})) {
                Ok(id) => {
                    pending.insert(id, Pending::Subscribe(session));
                }
                Err(error) => {
                    log_warn("native", "grok.acp.write_failed", &format!("{error:#}"));
                    client = None;
                    retry_at = Instant::now() + Duration::from_secs(1);
                    notify.wait(POLL);
                    continue;
                }
            }
        }
        let target = tracker.bound.clone().filter(|s| subscribed.contains(s));
        if let Some(session) = target
            && in_flight.is_none()
            && Instant::now() >= requeue_at
            && !matches!(current_status.as_str(), "stopped" | "inactive")
            && let Some(prepared) = next_batch(db, current_name)
        {
            let introduction = introduction(db, current_name);
            let text = match &introduction {
                Some(introduction) => format!("{introduction}\n\n{}", prepared.formatted),
                None => prepared.formatted,
            };
            let prompt_id = format!("{HCOM_PROMPT_ID_PREFIX}{}", uuid::Uuid::new_v4());
            match conn.send(
                "session/prompt",
                json!({
                    "sessionId": session,
                    "prompt": [{"type": "text", "text": &text}],
                    "_meta": {"promptId": prompt_id, "sendNow": false, "clientIdentifier": "hcom"}
                }),
            ) {
                Ok(request_id) => {
                    if introduction.is_some() {
                        let updates =
                            serde_json::Map::from_iter([("name_announced".into(), json!(true))]);
                        crate::instances::update_instance_position(db, current_name, &updates);
                    }
                    log_info(
                        "native",
                        "grok.acp.enqueued",
                        &format!(
                            "instance={current_name} session={session} prompt={prompt_id} cursor={}",
                            prepared.ack.last_event_id
                        ),
                    );
                    let cwd = tracker
                        .resident
                        .as_ref()
                        .and_then(|resident| resident.get(&session))
                        .filter(|cwd| !cwd.is_empty())
                        .cloned()
                        .unwrap_or_else(|| instance.directory.clone());
                    in_flight = Some(InFlight {
                        request_id: Some(request_id),
                        transcript: crate::transcript::grok::session_transcript_path(
                            &cwd, &session,
                        ),
                        session,
                        prompt_id,
                        text,
                        ack: prepared.ack,
                        removed_at: None,
                        detached_at: None,
                    });
                }
                Err(error) => {
                    log_warn("native", "grok.acp.write_failed", &format!("{error:#}"));
                    client = None;
                    retry_at = Instant::now() + Duration::from_secs(1);
                }
            }
        }
        notify.wait(POLL);
    }
    // Dropping the ACP client does not close the TUI's sessions.
    drop(client);
}

/// The unread mail to queue now. During a turn that is all of it: Grok runs it
/// within the turn or right after. While idle, mail that may not wake the agent waits.
///
/// Reads the status itself: the delivery loop's copy predates the events it has
/// just applied, which may have ended the turn.
fn next_batch(db: &HcomDb, name: &str) -> Option<common::PreparedDelivery> {
    if matches!(db.get_status(name), Ok(Some((status, _))) if status == ST_ACTIVE) {
        common::prepare_pending_messages(db, name)
    } else {
        common::prepare_waking_messages(db, name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_wake_mail_is_queued_only_during_a_turn() {
        let dir = tempfile::tempdir().unwrap();
        let db = HcomDb::open_at(&dir.path().join("hcom.db")).unwrap();
        db.conn()
            .execute(
                "INSERT INTO instances (name, tool, created_at) VALUES ('nova', 'grok', 1.0)",
                [],
            )
            .unwrap();
        let send = |text: &str, wake: bool| {
            let data = json!({
                "from": "luna", "scope": "mentions", "mentions": ["nova"],
                "text": text, "wake": wake,
            });
            db.log_event("message", "luna", &data).unwrap();
        };
        let queued = |status: &str| {
            db.set_status("nova", status, "").unwrap();
            next_batch(&db, "nova").map(|b| b.messages.len())
        };

        send("held", false);
        assert_eq!(queued(ST_LISTENING), None);
        assert_eq!(queued(ST_ACTIVE), Some(1));
        apply_status(&db, "nova", &Status::Listening(String::new()));
        assert!(next_batch(&db, "nova").is_none(), "the turn just ended");
        send("waking", true);
        assert_eq!(queued(ST_LISTENING), Some(2), "held mail comes along");
    }

    const BATCH: &str = "<hcom>[request #7] luna → nova: hi</hcom>";

    fn flight(removed: bool) -> InFlight {
        InFlight {
            request_id: Some(4),
            session: "s".into(),
            prompt_id: "hcom-1".into(),
            text: BATCH.into(),
            transcript: std::path::PathBuf::new(),
            ack: DeliveryAck {
                instance_name: "nova".into(),
                created_at: None,
                last_event_id: 7,
                status_context: "deliver:luna".into(),
                msg_ts: String::new(),
                mark_announced: false,
            },
            removed_at: removed.then(Instant::now),
            detached_at: None,
        }
    }

    #[test]
    fn running_prompt_is_delivered() {
        let params = json!({"sessionId": "s", "runningPromptId": "hcom-1", "entries": []});
        assert_eq!(
            queue_outcome(&params, &flight(false)),
            Some(Outcome::Delivered)
        );
    }

    #[test]
    fn absence_alone_proves_nothing() {
        for params in [
            json!({"sessionId": "s", "runningPromptId": "user-1", "entries": [{"id": "hcom-1"}]}),
            json!({"sessionId": "s", "runningPromptId": "user-1", "entries": []}),
            // Someone else's combined turn is running.
            json!({"sessionId": "s", "runningPromptId": "user-1",
                   "runningCombinedTexts": ["fix it", "and test it"], "entries": []}),
        ] {
            assert_eq!(queue_outcome(&params, &flight(false)), None, "{params}");
        }
    }

    #[test]
    fn removed_prompt_is_delivered_only_if_merged_into_the_running_turn() {
        let unrelated = json!({"sessionId": "s", "runningPromptId": "user-1",
                               "runningCombinedTexts": ["fix it", "and test it"], "entries": []});
        // Not yet: a later snapshot may still show the merge.
        assert_eq!(queue_outcome(&unrelated, &flight(true)), None);
        let merged = json!({"sessionId": "s", "runningPromptId": "user-1",
                            "runningCombinedTexts": ["fix it", BATCH], "entries": []});
        // The merge snapshot may arrive before or after the removal response.
        assert_eq!(
            queue_outcome(&merged, &flight(false)),
            Some(Outcome::Delivered)
        );
        assert_eq!(
            queue_outcome(&merged, &flight(true)),
            Some(Outcome::Delivered)
        );
    }

    #[test]
    fn steer_injection_of_our_prompt_is_delivered() {
        let ours = json!({"sessionId": "s", "text": BATCH, "interjectionId": "hcom-1"});
        assert!(interjected(&ours, &flight(false)));
        assert!(interjected(&ours, &flight(true)));
        for other in [
            json!({"sessionId": "s", "text": BATCH, "interjectionId": "user-1"}),
            json!({"sessionId": "s", "text": BATCH}),
            json!({"sessionId": "other", "text": BATCH, "interjectionId": "hcom-1"}),
        ] {
            assert!(!interjected(&other, &flight(true)), "{other}");
        }
    }

    #[test]
    fn detached_batch_follows_the_reconnected_queue() {
        let mut detached = flight(false);
        detached.detached_at = Some(Instant::now());
        let still_queued = json!({"sessionId": "s", "runningPromptId": "user-1",
                                  "entries": [{"id": "hcom-1"}]});
        assert_eq!(queue_outcome(&still_queued, &detached), None);
        let running = json!({"sessionId": "s", "runningPromptId": "hcom-1", "entries": []});
        assert_eq!(queue_outcome(&running, &detached), Some(Outcome::Delivered));
        let gone = json!({"sessionId": "s", "runningPromptId": "user-2", "entries": []});
        assert!(matches!(
            queue_outcome(&gone, &detached),
            Some(Outcome::Dropped(_))
        ));
    }

    #[test]
    fn detached_retry_follows_roster_snapshots_and_live_changes() {
        let mut tracker = Tracker::default();
        assert!(!tracker.can_retry_detached("s"));
        tracker.on_roster(&[entry("s", "working", 1)]);
        assert!(!tracker.can_retry_detached("s"));
        for (activity, retry) in [("idle", true), ("needs_input", false), ("working", false)] {
            tracker.on_notification(
                "x.ai/sessions/changed",
                &json!({"upserted": [entry("s", activity, 2)]}),
            );
            assert_eq!(tracker.can_retry_detached("s"), retry);
        }
        tracker.on_notification("x.ai/sessions/changed", &json!({"removed": ["s"]}));
        assert!(tracker.can_retry_detached("s"));
        assert!(!tracker.resident.as_ref().unwrap().contains_key("s"));
        tracker.reconnected();
        assert!(!tracker.can_retry_detached("s"));
        tracker.on_roster(&[entry("s", "idle", 3)]);
        assert!(tracker.can_retry_detached("s"));
    }

    #[test]
    fn transcript_proves_a_batch_ran() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("updates.jsonl");
        let chunk = |text: &str| {
            json!({"method": "session/update", "params": {"update": {
                "sessionUpdate": "user_message_chunk", "content": {"type": "text", "text": text}}}})
            .to_string()
        };
        std::fs::write(&path, format!("{}\n", chunk("fix it"))).unwrap();
        assert!(!ran_in_transcript(&path, BATCH));
        // Merged into a combined turn.
        std::fs::write(&path, format!("{}\n", chunk(&format!("fix it\n\n{BATCH}")))).unwrap();
        assert!(ran_in_transcript(&path, BATCH));
        // Injected by steer: the persisted chunk wraps the text.
        let steer = format!(
            "The user sent a message while you were working:\n<user_query>\n{BATCH}\n</user_query>\n..."
        );
        std::fs::write(&path, format!("{}\n", chunk(&steer))).unwrap();
        assert!(ran_in_transcript(&path, BATCH));
        assert!(!ran_in_transcript(&dir.path().join("missing"), BATCH));
    }

    #[test]
    fn response_outcomes() {
        for result in [
            json!({"stopReason": "end_turn"}),
            json!({"stopReason": "max_tokens"}),
            // An interrupted turn still ran the prompt.
            json!({"stopReason": "cancelled"}),
        ] {
            let value = json!({"id": 4, "result": result});
            assert_eq!(
                response_outcome(&value),
                Some(Outcome::Delivered),
                "{value}"
            );
        }
        let removed = json!({"id": 4, "result": {"stopReason": "cancelled",
                                                 "_meta": {"completionKind": "removedFromQueue"}}});
        assert_eq!(response_outcome(&removed), None);
        let error = json!({"id": 4, "error": {"code": -32000, "message": "failed"}});
        assert!(matches!(
            response_outcome(&error),
            Some(Outcome::Dropped(_))
        ));
    }

    #[test]
    fn classifies_notifications_requests_and_responses() {
        let queue = json!({"method": "_x.ai/queue/changed", "params": {"sessionId": "s"}});
        assert!(matches!(
            classify_event(queue),
            Some(Event::Notification { method, params }) if method == "x.ai/queue/changed" && params["sessionId"] == "s"
        ));
        let wrapped = json!({"method": "_x.ai/session_notification",
                             "params": {"method": "x.ai/session_notification", "params": {"sessionId": "s"}}});
        assert!(matches!(
            classify_event(wrapped),
            Some(Event::Notification { method, params }) if method == "x.ai/session_notification" && params["sessionId"] == "s"
        ));
        let permission = json!({"id": "ask-1", "method": "session/request_permission", "params": {"sessionId": "s"}});
        assert!(matches!(
            classify_event(permission),
            Some(Event::Request { id, method, .. }) if id == "ask-1" && method == "session/request_permission"
        ));
        let response = json!({"id": 3, "result": {}});
        assert!(matches!(classify_event(response), Some(Event::Response(_))));
    }

    fn entry(id: &str, activity: &str, last_change: i64) -> Value {
        json!({"sessionId": id, "cwd": "/w", "activity": activity, "resident": true,
               "lastChangeUnixMs": last_change})
    }

    fn binds(effects: &[Effect]) -> Vec<&str> {
        effects
            .iter()
            .filter_map(|e| match e {
                Effect::Bind { session, .. } => Some(session.as_str()),
                _ => None,
            })
            .collect()
    }

    fn subscriptions(effects: &[Effect]) -> Vec<&str> {
        let mut ids: Vec<&str> = effects
            .iter()
            .filter_map(|e| match e {
                Effect::Subscribe { session, .. } => Some(session.as_str()),
                _ => None,
            })
            .collect();
        ids.sort();
        ids
    }

    fn queue(session: &str, prompt: Option<&str>) -> Value {
        match prompt {
            Some(p) => {
                json!({"sessionId": session, "runningPromptId": p, "runningKind": "prompt", "entries": []})
            }
            None => json!({"sessionId": session, "entries": []}),
        }
    }

    fn note(session: &str, update: Value) -> Value {
        json!({"sessionId": session, "update": update})
    }

    fn ask(session: &str, call: &str) -> Value {
        json!({"sessionId": session, "toolCall": {"toolCallId": call, "kind": "execute",
               "rawInput": {"variant": "Bash", "command": "hcom list"}},
               "options": [{"optionId": "allow-once", "kind": "allow_once"},
                           {"optionId": "reject-once", "kind": "reject_once"}]})
    }

    #[test]
    fn permission_request_parts() {
        let request = ask("a", "t1");
        assert_eq!(permission_command(&request), Some("hcom list"));
        assert_eq!(
            permission_option(&request, "allow_once").as_deref(),
            Some("allow-once")
        );
        let edit = json!({"toolCall": {"kind": "edit", "rawInput": {"command": "hcom list"}}});
        assert_eq!(permission_command(&edit), None);
        let powershell = json!({"toolCall": {"kind": "execute",
            "rawInput": {"variant": "PowerShell", "command": "hcom list \\; Write-Output x"}}});
        assert_eq!(permission_command(&powershell), None);
    }

    #[test]
    fn binds_the_first_resident_session_and_subscribes_all() {
        let mut tracker = Tracker::default();
        assert!(tracker.on_roster(&[]).is_empty());
        let dormant =
            json!({"sessionId": "old", "cwd": "/w", "activity": "dormant", "resident": false});
        let effects = tracker.on_roster(&[dormant, entry("a", "idle", 5)]);
        assert_eq!(binds(&effects), ["a"]);
        assert_eq!(subscriptions(&effects), ["a"]);
    }

    #[test]
    fn follows_new_idle_sessions_but_not_reconnects_or_working_ones() {
        let mut tracker = Tracker::default();
        tracker.on_roster(&[entry("a", "idle", 1)]);
        // /new: a fresh idle session.
        let effects = tracker.on_roster(&[entry("a", "idle", 1), entry("b", "idle", 2)]);
        assert_eq!(binds(&effects), ["b"]);
        assert_eq!(subscriptions(&effects), ["b"]);
        // A new session that is already working waits for a user prompt.
        let effects = tracker.on_roster(&[
            entry("a", "idle", 1),
            entry("b", "idle", 2),
            entry("c", "working", 3),
        ]);
        assert!(binds(&effects).is_empty());
        assert_eq!(subscriptions(&effects), ["c"]);
        // After a reconnect everything is resubscribed, the binding kept.
        tracker.reconnected();
        let effects = tracker.on_roster(&[entry("a", "idle", 9), entry("b", "idle", 2)]);
        assert!(binds(&effects).is_empty());
        assert_eq!(subscriptions(&effects), ["a", "b"]);
    }

    #[test]
    fn user_prompt_in_another_open_session_moves_the_binding() {
        let mut tracker = Tracker::default();
        tracker.on_roster(&[entry("a", "idle", 2), entry("b", "idle", 1)]);
        assert_eq!(tracker.bound.as_deref(), Some("a"));
        // hcom's own batch running in b (queued before a switch) is not a switch.
        assert!(
            tracker
                .on_notification("x.ai/queue/changed", &queue("b", Some("hcom-9")))
                .is_empty()
        );
        let effects = tracker.on_notification("x.ai/queue/changed", &queue("b", Some("u1")));
        assert_eq!(binds(&effects), ["b"]);
        assert_eq!(effects.last(), Some(&Effect::Status(Status::Prompt)));
        // The same running entry again is not a new turn.
        assert!(
            tracker
                .on_notification("x.ai/queue/changed", &queue("b", Some("u1")))
                .is_empty()
        );
    }

    #[test]
    fn subagent_sessions_never_bind_or_end_the_turn() {
        let mut tracker = Tracker::default();
        tracker.on_roster(&[entry("a", "idle", 1)]);
        tracker.on_notification(
            "x.ai/session_notification",
            &note(
                "a",
                json!({"sessionUpdate": "subagent_spawned", "child_session_id": "kid"}),
            ),
        );
        let effects = tracker.on_roster(&[entry("a", "working", 1), entry("kid", "idle", 2)]);
        assert!(binds(&effects).is_empty());
        assert!(subscriptions(&effects).is_empty());
        assert!(
            tracker
                .on_notification("x.ai/queue/changed", &queue("kid", Some("u1")))
                .is_empty()
        );
        let done = json!({"sessionUpdate": "turn_completed", "prompt_id": "u1", "stop_reason": "end_turn"});
        assert!(
            tracker
                .on_notification("x.ai/session_notification", &note("kid", done))
                .is_empty()
        );
        // Its approval prompt does block the parent.
        assert_eq!(
            tracker.on_request("session/request_permission", &ask("kid", "t1")),
            [Effect::Status(Status::Blocked("approval".into()))]
        );
    }

    #[test]
    fn status_follows_the_bound_session() {
        let mut tracker = Tracker::default();
        tracker.on_roster(&[entry("a", "idle", 1)]);
        assert_eq!(
            tracker.on_notification("x.ai/queue/changed", &queue("a", Some("u1"))),
            [Effect::Status(Status::Prompt)]
        );
        let call = json!({"sessionId": "a", "update": {"sessionUpdate": "tool_call",
            "title": "run_terminal_command", "rawInput": {"command": "ls"},
            "_meta": {"x.ai/tool": {"name": "run_terminal_command"}}}});
        let tool = Status::Tool {
            name: "run_terminal_command".into(),
            input: json!({"command": "ls"}),
        };
        assert_eq!(
            tracker.on_notification("session/update", &call),
            [Effect::Status(tool.clone())]
        );
        // Grok decided it itself (rules, auto mode): never asked, not blocked.
        let auto = json!({"sessionUpdate": "pending_interaction", "kind": "permission", "tool_call_id": "t0"});
        assert!(
            tracker
                .on_notification("x.ai/session_notification", &note("a", auto))
                .is_empty()
        );
        let auto_done = json!({"sessionUpdate": "interaction_resolved", "tool_call_id": "t0"});
        assert!(
            tracker
                .on_notification("x.ai/session_notification", &note("a", auto_done))
                .is_empty()
        );
        assert_eq!(
            tracker.on_request("session/request_permission", &ask("a", "t1")),
            [Effect::Status(Status::Blocked("approval".into()))]
        );
        let resolved = json!({"sessionUpdate": "interaction_resolved", "tool_call_id": "t1"});
        assert_eq!(
            tracker.on_notification("x.ai/session_notification", &note("a", resolved)),
            [Effect::Status(tool)]
        );
        // A queued prompt already running: the old turn's end changes nothing.
        tracker.on_notification("x.ai/queue/changed", &queue("a", Some("u2")));
        let stale = json!({"sessionUpdate": "turn_completed", "prompt_id": "u1", "stop_reason": "end_turn"});
        assert!(
            tracker
                .on_notification("x.ai/session_notification", &note("a", stale))
                .is_empty()
        );
        tracker.on_notification("x.ai/queue/changed", &queue("a", None));
        let failed = json!({"sessionUpdate": "turn_completed", "prompt_id": "u2",
                            "stop_reason": "error", "error_kind": "overloaded"});
        assert_eq!(
            tracker.on_notification("x.ai/session_notification", &note("a", failed)),
            [Effect::Status(Status::Listening(
                "failure:overloaded".into()
            ))]
        );
    }

    #[test]
    fn subagents_of_a_session_left_behind_are_not_ours() {
        let mut tracker = Tracker::default();
        tracker.on_roster(&[entry("a", "idle", 1)]);
        tracker.on_notification(
            "x.ai/session_notification",
            &note(
                "a",
                json!({"sessionUpdate": "subagent_spawned", "child_session_id": "kid"}),
            ),
        );
        tracker.on_notification(
            "x.ai/session_notification",
            &note(
                "kid",
                json!({"sessionUpdate": "subagent_spawned", "child_session_id": "grandkid"}),
            ),
        );
        assert!(tracker.owns(&json!({"sessionId": "grandkid"})));
        // /new: b is bound, a's subagents keep running.
        tracker.on_roster(&[entry("a", "working", 1), entry("b", "idle", 2)]);
        assert_eq!(tracker.bound.as_deref(), Some("b"));
        assert!(!tracker.owns(&json!({"sessionId": "kid"})));
        assert!(
            tracker
                .on_request("session/request_permission", &ask("kid", "t1"))
                .is_empty()
        );
    }

    #[test]
    fn blocked_until_every_open_interaction_is_answered() {
        let mut tracker = Tracker::default();
        tracker.on_roster(&[entry("a", "idle", 1)]);
        tracker.on_notification(
            "x.ai/session_notification",
            &note(
                "a",
                json!({"sessionUpdate": "subagent_spawned", "child_session_id": "kid"}),
            ),
        );
        for (session, id) in [("a", "t1"), ("kid", "t2")] {
            tracker.on_request("session/request_permission", &ask(session, id));
        }
        // Another session's question is not ours.
        assert!(
            tracker
                .on_request(
                    "x.ai/ask_user_question",
                    &json!({"sessionId": "other", "toolCallId": "q"})
                )
                .is_empty()
        );
        let resolved =
            |id: &str| json!({"sessionUpdate": "interaction_resolved", "tool_call_id": id});
        assert!(
            tracker
                .on_notification("x.ai/session_notification", &note("a", resolved("t1")))
                .is_empty()
        );
        assert_eq!(
            tracker.on_notification("x.ai/session_notification", &note("kid", resolved("t2"))),
            [Effect::Status(Status::Prompt)]
        );
    }

    #[test]
    fn turn_end_contexts() {
        let ctx = |reason: &str| turn_end_context(&json!({"stop_reason": reason}));
        assert_eq!(ctx("end_turn"), "");
        assert_eq!(ctx("cancelled"), "cancelled");
        assert_eq!(ctx("error"), "failure:error");
        assert_eq!(ctx("rate_limit"), "failure:rate_limit");
    }

    #[test]
    fn roster_refresh_triggers() {
        let mut tracker = Tracker::default();
        tracker.on_roster(&[entry("a", "idle", 1)]);
        let known = json!({"upserted": [entry("a", "working", 2)], "removed": []});
        assert!(
            tracker
                .on_notification("x.ai/sessions/changed", &known)
                .is_empty()
        );
        let unknown = json!({"upserted": [entry("b", "working", 2)], "removed": []});
        assert_eq!(
            tracker.on_notification("x.ai/sessions/changed", &unknown),
            [Effect::RefreshRoster]
        );
        assert_eq!(
            tracker.on_notification("x.ai/models/update", &json!({})),
            [Effect::RefreshRoster]
        );
    }

    #[test]
    fn roster_result_may_be_wrapped() {
        let sessions = json!([entry("a", "idle", 1)]);
        assert_eq!(roster_sessions(&json!({"sessions": sessions})).len(), 1);
        assert_eq!(
            roster_sessions(&json!({"result": {"sessions": sessions}})).len(),
            1
        );
        assert!(roster_sessions(&json!({})).is_empty());
    }

    #[test]
    fn rejects_flags_leader_mode_ignores() {
        for args in [
            vec!["--leader"],
            vec!["--leader-socket=/tmp/x"],
            vec!["--allow", "Bash"],
            vec!["--deny=bash"],
            vec!["--allowedTools", "Read(*)"],
            vec!["--allowed-tools", "Read(*)"],
            vec!["--disallowedTools", "Bash(*)"],
            vec!["--disable-web-search"],
            vec!["--no-memory"],
            vec!["--experimental-memory"],
            vec!["--storage-mode=local"],
        ] {
            assert!(Launch::validate_args(&args).is_err(), "{args:?}");
        }
        // After `--` they are prompt text.
        assert!(Launch::validate_args(&["--", "--deny", "--leader"]).is_ok());
        assert!(Launch::validate_args(&["--model", "grok-build", "--always-approve"]).is_ok());
    }

    #[test]
    fn no_subagents_reaches_leader_through_env() {
        let launch = Launch::new("grok", &["prefix".into()], &["--no-subagents"]).unwrap();
        assert_eq!(launch.prefix, ["prefix"]);
        assert_eq!(launch.tui_args()[0], "--leader");
        assert_eq!(launch.child_env(), [("GROK_SUBAGENTS".into(), "0".into())]);
        let plain = Launch::new("grok", &[], &["--", "--no-subagents"]).unwrap();
        assert!(plain.child_env().is_empty());
    }

    #[test]
    fn subscription_requires_a_resident_session_info_response() {
        for result in [
            json!({"sessionId": "s"}),
            json!({"result": {"sessionId": "s"}}),
        ] {
            assert!(subscription_error(&json!({"result": result}), "s").is_none());
        }
        for response in [
            json!({"result": {}}),
            json!({"result": {"sessionId": "other"}}),
            json!({"error": {"message": "disconnected"}}),
        ] {
            assert!(subscription_error(&response, "s").is_some());
        }
    }

    #[test]
    fn reconnect_recovers_pending_approval_status_without_loading() {
        let mut tracker = Tracker::default();
        tracker.on_roster(&[entry("a", "working", 1)]);
        tracker.on_request("session/request_permission", &ask("a", "lost"));
        tracker.reconnected();
        let effects = tracker.on_roster(&[entry("a", "needs_input", 2)]);
        assert_eq!(subscriptions(&effects), ["a"]);
        assert!(effects.contains(&Effect::Status(Status::Blocked("input".into()))));
        // No replayed reverse-request is needed. When the TUI answers,
        // either a live roster delta or the next poll recovers status.
        let changed = json!({"upserted": [entry("a", "working", 3)], "removed": []});
        assert_eq!(
            tracker.on_notification("x.ai/sessions/changed", &changed),
            [Effect::Status(Status::Prompt)]
        );
        assert!(!tracker.roster_blocked);
        tracker.reconnected();
        assert!(
            tracker
                .on_roster(&[entry("a", "idle", 4)])
                .contains(&Effect::Status(Status::Listening(String::new())))
        );
    }

    #[test]
    fn reconnect_recovers_subagent_approval_and_waits_for_all_input() {
        let mut tracker = Tracker::default();
        tracker.on_roster(&[entry("a", "working", 1)]);
        tracker.on_notification(
            "x.ai/session_notification",
            &note(
                "a",
                json!({"sessionUpdate": "subagent_spawned", "child_session_id": "kid"}),
            ),
        );
        tracker.reconnected();
        let effects =
            tracker.on_roster(&[entry("a", "working", 1), entry("kid", "needs_input", 2)]);
        assert!(effects.contains(&Effect::Status(Status::Blocked("input".into()))));
        // The parent's activity alone cannot clear a child's approval.
        assert!(
            tracker
                .on_notification(
                    "x.ai/sessions/changed",
                    &json!({"upserted": [entry("a", "working", 3)]})
                )
                .is_empty()
        );
        let effects = tracker.on_roster(&[entry("a", "idle", 4), entry("kid", "idle", 4)]);
        assert_eq!(effects, [Effect::Status(Status::Listening(String::new()))]);
    }

    #[test]
    fn roster_recovery_keeps_live_tool_and_approval_details() {
        let mut tracker = Tracker::default();
        tracker.on_roster(&[entry("a", "working", 1)]);
        // Grok's internal approval decision is not a human reverse-request.
        assert!(
            tracker
                .on_roster(&[entry("a", "needs_input", 2)])
                .is_empty()
        );
        tracker.on_request("session/request_permission", &ask("a", "t1"));
        tracker.recover_status_on_roster = true;
        assert!(
            tracker
                .on_roster(&[entry("a", "needs_input", 2)])
                .is_empty()
        );
        assert!(tracker.on_roster(&[entry("a", "working", 3)]).is_empty());
    }

    /// Stands in for `grok agent --leader --leader-socket <sock> stdio`. On
    /// the first bridge the leader restarts as hcom's batch goes out: the
    /// bridge announces `x.ai/leader_reconnected`, the old leader never
    /// answers the prompt, and the new one has an empty queue. With a
    /// `queued` flag file beside it, only the bridge drops instead: the
    /// batch stays queued behind a turn that ends after `DETACHED_WAIT`. As
    /// with Grok, subscribing sends no queue snapshot; only the
    /// roster shows the turn. Every prompt the second bridge receives is
    /// counted in `requeued`.
    #[cfg(unix)]
    const FAKE_BRIDGE: &str = r#"#!/bin/sh
dir=$(dirname "$0")
run=$(( $(cat "$dir/runs" 2>/dev/null || echo 0) + 1 ))
echo "$run" > "$dir/runs"
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"initialize"'*)
      echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{}}" ;;
    *'"method":"_x.ai/session/info"'*)
      echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"sessionId\":\"s1\"}}"
      case "$line" in *_x.ai/session/info*)
        if [ -f "$dir/turn" ]; then
          # The turn ends and the held batch runs.
          held=$(cat "$dir/prompt")
          (sleep 2; echo "{\"jsonrpc\":\"2.0\",\"method\":\"_x.ai/queue/changed\",\"params\":{\"sessionId\":\"s1\",\"runningPromptId\":\"$held\",\"runningKind\":\"prompt\",\"entries\":[]}}"; rm -f "$dir/turn") &
        fi;;
      esac ;;
    *'"method":"_x.ai/sessions/list"'*)
      activity=idle
      [ -f "$dir/turn" ] && activity=working
      echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"sessions\":[{\"sessionId\":\"s1\",\"resident\":true,\"activity\":\"$activity\",\"lastChangeUnixMs\":1}]}}" ;;
    *'"method":"session/prompt"'*)
      prompt=$(printf '%s' "$line" | sed -n 's/.*"promptId":"\([^"]*\)".*/\1/p')
      if [ "$run" = 1 ]; then
        echo "$prompt" > "$dir/prompt"
        if [ -f "$dir/queued" ]; then
          touch "$dir/turn"
          exit 0
        fi
        echo '{"jsonrpc":"2.0","method":"x.ai/leader_reconnected","params":{}}'
      else
        echo "$prompt" >> "$dir/requeued"
        echo "{\"jsonrpc\":\"2.0\",\"method\":\"_x.ai/queue/changed\",\"params\":{\"sessionId\":\"s1\",\"runningPromptId\":\"$prompt\",\"runningKind\":\"prompt\",\"entries\":[]}}"
      fi ;;
  esac
done
"#;

    /// A stand-in for the bridge process, running `script`.
    #[cfg(unix)]
    fn fake_bridge(script: &str) -> (tempfile::TempDir, Launch) {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let bridge = dir.path().join("grok");
        std::fs::write(&bridge, script).unwrap();
        std::fs::set_permissions(&bridge, std::fs::Permissions::from_mode(0o755)).unwrap();
        let launch = Launch {
            command: bridge.to_string_lossy().into_owned(),
            prefix: Vec::new(),
            socket: dir.path().join("s").to_string_lossy().into_owned(),
            no_subagents: false,
        };
        (dir, launch)
    }

    /// The leader starts every session with the settings of its first client, so
    /// hcom must not initialize before the TUI has a session open.
    #[cfg(unix)]
    #[test]
    #[serial_test::serial] // the script needs PATH
    fn connects_only_after_the_tui_opened_a_session() {
        const BRIDGE: &str = r#"#!/bin/sh
dir=$(dirname "$0")
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *sessions/list*)
      echo list >> "$dir/log"
      resident=false
      [ "$(grep -c list "$dir/log")" -ge 3 ] && resident=true
      echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"result\":{\"sessions\":[{\"sessionId\":\"s1\",\"resident\":$resident}]}}}" ;;
    *'"method":"initialize"'*)
      echo initialize >> "$dir/log"
      echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{}}" ;;
  esac
done
"#;
        let (dir, launch) = fake_bridge(BRIDGE);
        let cwd = dir.path().to_string_lossy();
        let running = AtomicBool::new(true);
        Client::connect(&launch, &cwd, &running, Instant::now() + SETUP_TIMEOUT).unwrap();
        let log = std::fs::read_to_string(dir.path().join("log")).unwrap();
        assert_eq!(log, "list\nlist\nlist\ninitialize\n");
    }

    /// Grok Build 2.0's bridge drops `--leader` and answers for an agent of its
    /// own, where the TUI's session never appears.
    #[cfg(unix)]
    #[test]
    #[serial_test::serial] // the script needs PATH
    fn a_bridge_that_ignores_the_leader_is_reported_as_unsupported() {
        const BRIDGE: &str = r#"#!/bin/sh
echo "warning: ignoring --leader: with Grok's background service it only works when opening the interactive TUI" >&2
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"result\":{\"sessions\":[]}}}"
done
"#;
        let (dir, launch) = fake_bridge(BRIDGE);
        let error = Client::connect(
            &launch,
            &dir.path().to_string_lossy(),
            &AtomicBool::new(true),
            Instant::now() + SETUP_TIMEOUT,
        )
        .err()
        .expect("must not connect");
        assert_eq!(error.to_string(), LEADER_UNSUPPORTED);
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial] // the script needs PATH
    fn an_unanswered_session_list_does_not_fail_the_connection() {
        let (dir, launch) = fake_bridge("#!/bin/sh\ncat > /dev/null\n");
        let mut client = Client::start(&launch, &dir.path().to_string_lossy()).unwrap();
        let until = Instant::now() + Duration::from_millis(300);
        client
            .wait_for_tui(&AtomicBool::new(true), until)
            .expect("falls back to connecting without the TUI");
    }

    /// Runs one delivery through the fake bridge with the given flag files
    /// until the batch is acked or 30 s pass. Returns whether it was acked,
    /// how many bridges hcom started, and the prompts the second one got.
    #[cfg(unix)]
    fn deliver_across_restart(flags: &[&str]) -> (bool, String, Vec<String>) {
        use std::os::unix::fs::PermissionsExt;

        let (dir, hcom_dir, _home, _guard) = crate::hooks::test_helpers::isolated_test_env();
        let db_path = hcom_dir.join("test.db");
        let mut db = HcomDb::open_at(&db_path).unwrap();
        let work = dir.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        db.save_instance_named(
            "nova",
            &serde_json::Map::from_iter([
                ("tool".into(), json!("grok")),
                ("session_id".into(), json!("s1")),
                ("directory".into(), json!(work.to_string_lossy())),
                ("status".into(), json!(ST_LISTENING)),
                ("created_at".into(), json!(1.0)),
            ]),
        )
        .unwrap();
        db.set_session_binding("s1", "nova").unwrap();
        db.set_process_binding("proc-1", "s1", "nova").unwrap();
        let message = json!({"from": "luna", "text": "are you there?",
                             "scope": "mentions", "mentions": ["nova"]});
        db.conn()
            .execute(
                "INSERT INTO events (type, timestamp, instance, data)
                 VALUES ('message', '2026-01-01T00:00:00Z', 'luna', ?1)",
                rusqlite::params![message.to_string()],
            )
            .unwrap();
        let message_id = db.conn().last_insert_rowid();

        let bridge = dir.path().join("grok");
        std::fs::write(&bridge, FAKE_BRIDGE).unwrap();
        std::fs::set_permissions(&bridge, std::fs::Permissions::from_mode(0o755)).unwrap();
        for flag in flags {
            std::fs::write(dir.path().join(flag), "").unwrap();
        }
        let launch = Launch {
            command: bridge.to_string_lossy().into_owned(),
            prefix: Vec::new(),
            socket: dir
                .path()
                .join("leader.sock")
                .to_string_lossy()
                .into_owned(),
            no_subagents: false,
        };

        let running = Arc::new(AtomicBool::new(true));
        let watcher = {
            let running = running.clone();
            let db_path = db_path.clone();
            std::thread::spawn(move || {
                let db = HcomDb::open_at(&db_path).unwrap();
                let deadline = Instant::now() + Duration::from_secs(30);
                while db.get_cursor("nova") < message_id && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(50));
                }
                running.store(false, Ordering::Release);
            })
        };
        let notify = NotifyServer::new().unwrap();
        let state = DeliveryState {
            screen: Arc::new(RwLock::new(Default::default())),
            grok_acp: None,
            launch_phase_active: Arc::new(AtomicBool::new(false)),
            inject: Default::default(),
            user_activity_cooldown_ms: 0,
        };
        let mut name = "nova".to_string();
        run(
            &launch,
            &running,
            &mut db,
            &notify,
            &state,
            "proc-1",
            &mut name,
            &ToolConfig::for_tool(crate::tool::Tool::Grok),
            &None,
            &None,
            &None,
            &mut super::super::host_label::HostLabel::resolve(),
            &mut LaunchOutcome::Ready,
        );
        watcher.join().unwrap();

        let read = |name: &str| std::fs::read_to_string(dir.path().join(name)).unwrap_or_default();
        (
            db.get_cursor("nova") == message_id,
            read("runs").trim().to_string(),
            read("requeued").lines().map(str::to_string).collect(),
        )
    }

    /// Observed: the leader auto-updated and restarted while idle, and the
    /// batch queued across the restart was never answered. It stayed in
    /// flight, no later mail was queued, and unread climbed until someone
    /// typed into the agent's terminal.
    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn batch_lost_in_a_leader_restart_is_queued_again() {
        let (acked, runs, requeued) = deliver_across_restart(&[]);
        assert!(acked, "the batch was never acked");
        assert_eq!(runs, "2", "hcom should reconnect exactly once");
        assert_eq!(requeued.len(), 1, "the lost batch is queued again once");
    }

    /// Observed: only the bridge dropped while the batch waited behind a long
    /// tool call. Reconnecting brought no queue snapshot, hcom queued the
    /// batch again, and Grok ran both copies once the tool finished.
    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn batch_queued_behind_a_turn_across_a_bridge_drop_is_not_queued_twice() {
        let (acked, runs, requeued) = deliver_across_restart(&["queued"]);
        assert!(acked, "the batch was never acked");
        assert_eq!(runs, "2", "hcom should reconnect exactly once");
        assert!(requeued.is_empty(), "the queued batch was sent again");
    }

    /// A process that looks like a leader and holds `lock`, as Grok's does.
    #[cfg(unix)]
    fn fake_leader(lock: &std::path::Path) -> Child {
        let file = std::fs::File::create(lock).unwrap();
        file.try_lock().unwrap();
        let child = Command::new("/bin/sh")
            .args(["-c", "sleep 30; :", "agent leader"])
            .stdin(file)
            .spawn()
            .unwrap();
        std::fs::write(lock, child.id().to_string()).unwrap();
        child
    }

    #[cfg(unix)]
    #[test]
    fn sweep_stops_only_leaders_of_dead_hcom_processes() {
        let dir = tempfile::tempdir().unwrap();
        let mut gone = Command::new("true").spawn().unwrap();
        gone.wait().unwrap();
        let path = |name: String| dir.path().join(name);
        let orphan_lock = path(format!("hcom-grok-{}-0123456789abcdef.lock", gone.id()));
        let live_lock = path(format!(
            "hcom-grok-{}-0123456789abcdef.lock",
            std::process::id()
        ));
        // A whole UUID whose first group happens to be all digits.
        let old_lock = path("hcom-grok-99999999-03d2-44c0-aeaa-5bd3bad24d33.lock".into());
        let mut orphan = fake_leader(&orphan_lock);
        let mut live = fake_leader(&live_lock);
        let mut old = fake_leader(&old_lock);

        // Reap in the background: a zombie still counts as alive.
        let reaper = std::thread::spawn(move || orphan.wait().unwrap());
        sweep_leaders_in(dir.path());

        assert!(!reaper.join().unwrap().success());
        assert!(!orphan_lock.exists());
        for (leader, lock) in [(&mut live, &live_lock), (&mut old, &old_lock)] {
            assert!(leader.try_wait().unwrap().is_none(), "{lock:?}");
            assert!(lock.exists());
            leader.kill().unwrap();
            leader.wait().unwrap();
        }
    }

    #[test]
    fn socket_path_fits_a_macos_socket_address() {
        let name = format!("{SOCKET_PREFIX}{}-0123456789abcdef.sock", u32::MAX);
        // `$TMPDIR` on macOS is 49 bytes, and `sun_path` holds 104 with its NUL.
        assert!(49 + name.len() < 104, "{name}");
    }
}
