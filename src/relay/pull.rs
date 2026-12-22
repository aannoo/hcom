//! Incoming message handling — route state vs control topics, apply remote state.
//!
//! Handles MQTT messages received from remote devices:
//! - State messages: upsert remote instances, import events
//! - Control messages: process stop/kill commands
//! - Authenticated null state: device gone (graceful cleanup)

use rusqlite::params;
use serde_json::Value;

use crate::db::HcomDb;
use crate::log;

use super::crypto;
use super::replay::ReplayGuard;
use super::{device_short_id_for_db, remember_device_short_id, safe_kv_get, safe_kv_set};

/// Crypto + replay context shared by all inbound message handlers.
pub struct InboundContext<'a> {
    pub psk: &'a [u8; 32],
    pub relay_id: &'a str,
    pub topic: &'a str,
    pub replay_guard: &'a mut ReplayGuard,
}

struct OpenedEnvelope {
    plaintext: Vec<u8>,
    ts_secs: u64,
}

enum ReplayPolicy {
    ControlFreshness,
    State { min_accepted_ts: Option<u64> },
}

fn state_ts_key(device_id: &str) -> String {
    format!("relay_state_ts_{}", device_id)
}

fn state_ts_watermark(db: &HcomDb, device_id: &str) -> Option<u64> {
    safe_kv_get(db, &state_ts_key(device_id)).and_then(|s| s.parse().ok())
}

fn record_state_ts_watermark(db: &HcomDb, device_id: &str, ts_secs: u64) {
    let current = state_ts_watermark(db, device_id).unwrap_or(0);
    if ts_secs > current {
        safe_kv_set(db, &state_ts_key(device_id), Some(&ts_secs.to_string()));
    }
}

/// Decrypt + replay-check an envelope coming off the wire. Returns the inner
/// JSON bytes ready for `serde_json::from_slice`. Errors are logged inline so
/// caller sites stay short.
fn open_envelope_for_handler(
    ctx: &mut InboundContext<'_>,
    sender_short: &str,
    payload: &[u8],
    replay_policy: ReplayPolicy,
) -> Option<OpenedEnvelope> {
    let parsed = match crypto::parse_envelope(payload) {
        Ok(p) => p,
        Err(e) => {
            log::log_warn("relay", "relay.bad_envelope", &format!("{}", e));
            return None;
        }
    };
    let plaintext = match crypto::open(ctx.psk, ctx.relay_id, ctx.topic, payload) {
        Ok(pt) => pt,
        Err(e) => {
            log::log_warn("relay", "relay.decrypt_fail", &format!("{}", e));
            return None;
        }
    };

    let now_secs = crate::shared::time::now_epoch_f64() as u64;
    let replay_result = match replay_policy {
        ReplayPolicy::ControlFreshness => {
            ctx.replay_guard
                .check(sender_short, parsed.nonce, parsed.ts_secs, now_secs)
        }
        ReplayPolicy::State { min_accepted_ts } => ctx.replay_guard.check_state(
            sender_short,
            parsed.nonce,
            parsed.ts_secs,
            now_secs,
            min_accepted_ts,
        ),
    };
    if let Err(e) = replay_result {
        log::log_warn("relay", "relay.replay", &format!("{}", e));
        return None;
    }
    if let Err(e) = ctx
        .replay_guard
        .record_nonce(sender_short, parsed.nonce, now_secs)
    {
        log::log_warn("relay", "relay.replay", &format!("{}", e));
        return None;
    }

    Some(OpenedEnvelope {
        plaintext,
        ts_secs: parsed.ts_secs,
    })
}

/// Handle an authenticated null state from a departing device.
/// Removes all instances belonging to the disconnected device.
pub fn handle_device_gone(db: &HcomDb, device_id: &str) {
    if let Err(e) = db.conn().execute(
        "DELETE FROM instances WHERE origin_device_id = ?",
        params![device_id],
    ) {
        log::log_error("relay", "relay.device_gone_err", &format!("{}", e));
        return;
    }
    let short_id = resolve_short_id(db, device_id);
    safe_kv_set(db, &format!("relay_sync_time_{}", device_id), None);
    safe_kv_set(db, &format!("relay_caps_{}", device_id), None);
    safe_kv_set(db, &format!("relay_ctrl_{}", device_id), None);
    safe_kv_set(
        db,
        &format!("{}{}", super::PEER_MAX_PACKET_PREFIX, device_id),
        None,
    );
    if let Some(ref short) = short_id {
        safe_kv_set(db, &format!("relay_short_{}", short), None);
    }
    safe_kv_set(db, &format!("relay_uuid_short_{}", device_id), None);
    let prefix = super::device_id_prefix(device_id);
    let label = short_id.as_deref().unwrap_or(prefix);
    // The leave is fully applied above, so waiters can be woken as soon as it is logged.
    if emit_device_event(
        db,
        super::ACTION_DEVICE_LEAVE,
        label,
        prefix,
        &format!("device {} left the relay", label),
        false,
    ) {
        crate::notify::wake_all(db);
    }
    log::log_info("relay", "relay.device_gone", &format!("device={}", prefix));
}

/// Handle a control message from the control topic.
pub fn handle_control_message(
    db: &HcomDb,
    payload: &[u8],
    own_device: &str,
    ctx: &mut InboundContext<'_>,
) -> bool {
    let opened =
        match open_envelope_for_handler(ctx, "control", payload, ReplayPolicy::ControlFreshness) {
            Some(p) => p,
            None => return false,
        };

    let data: Value = match serde_json::from_slice(&opened.plaintext) {
        Ok(v) => v,
        Err(e) => {
            log::log_warn("relay", "relay.bad_payload", &format!("{}", e));
            return false;
        }
    };

    let source_device = data
        .get("from_device")
        .and_then(|v| v.as_str())
        .unwrap_or("unknown");

    // Ignore own control messages
    if source_device == own_device {
        return false;
    }

    let own_short_id = device_short_id_for_db(db, own_device);
    let events = if let Some(arr) = data.get("events").and_then(|v| v.as_array()) {
        arr.clone()
    } else if data.get("type").and_then(|v| v.as_str()) == Some("control") {
        vec![data.clone()]
    } else {
        vec![]
    };

    super::control::handle_control_events(db, &events, &own_short_id, source_device)
}

/// Handle a state message from a remote device.
pub fn handle_state_message(
    db: &HcomDb,
    device_id: &str,
    payload: &[u8],
    own_device: &str,
    ctx: &mut InboundContext<'_>,
) -> bool {
    let t0 = std::time::Instant::now();

    let watermark = state_ts_watermark(db, device_id);
    let opened = match open_envelope_for_handler(
        ctx,
        device_id,
        payload,
        ReplayPolicy::State {
            min_accepted_ts: watermark,
        },
    ) {
        Some(p) => p,
        None => return false,
    };

    let data: Value = match serde_json::from_slice(&opened.plaintext) {
        Ok(v) => v,
        Err(e) => {
            log::log_warn("relay", "relay.bad_payload", &format!("{}", e));
            return false;
        }
    };

    if data.get("state").is_some() && data["state"].is_null() {
        handle_device_gone(db, device_id);
        // Keep the watermark at the departure, so a captured snapshot from before
        // it cannot bring the device back once its nonce has left the cache.
        record_state_ts_watermark(db, device_id, opened.ts_secs);
        return false;
    }

    let state = data
        .get("state")
        .cloned()
        .unwrap_or(Value::Object(Default::default()));
    let events = data
        .get("events")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();

    let short_id = state
        .get("short_id")
        .and_then(|v| v.as_str())
        .unwrap_or(&device_id[..4.min(device_id.len())])
        .to_uppercase();
    let reset_ts = state
        .get("reset_ts")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);

    // A snapshot sealed in the same second as the newest one applied passes the watermark
    // (equal timestamps must, so a broker can re-deliver that same snapshot). If it also ends
    // below the events already imported and announces no newer reset than the one already
    // applied, it is an earlier snapshot arriving out of order, for example a stale retained
    // copy after a broker restart. Skip it before the peer's state or events are applied, so
    // it can neither roll that state back nor trip the id-regression reset in
    // import_remote_events. A snapshot announcing a newer reset is a new database generation
    // and always reaches the reset handling below, whatever second it was sealed in.
    let cached_reset = cached_reset_ts(db, device_id);
    if watermark == Some(opened.ts_secs)
        && reset_ts <= cached_reset
        && ends_below_cursor(db, device_id, &events)
    {
        log::log_info(
            "relay",
            "relay.stale_snapshot",
            &format!(
                "device={} ts={}",
                super::device_id_prefix(device_id),
                opened.ts_secs
            ),
        );
        return false;
    }

    // Check short_id collision (two different devices with same short_id)
    let cached_device = safe_kv_get(db, &format!("relay_short_{}", short_id));
    // A join or reconnect is logged here, before the peer's instances, capabilities and sync
    // time are applied below, so it is woken for at the END of this handler, not now.
    let mut lifecycle_logged = false;
    if let Some(ref cached) = cached_device {
        if cached != device_id {
            log::log_warn(
                "relay",
                "relay.collision",
                &format!(
                    "short_id={} existing={} incoming={}",
                    short_id,
                    super::device_id_prefix(cached),
                    super::device_id_prefix(device_id)
                ),
            );
            return false; // Skip to prevent data corruption
        }
        // Known device — check if it's a reconnect (was offline, now back)
        let last_sync: f64 = safe_kv_get(db, &format!("relay_sync_time_{}", device_id))
            .and_then(|s| s.parse().ok())
            .unwrap_or(0.0);
        let now = crate::shared::time::now_epoch_f64();
        if last_sync > 0.0 && (now - last_sync) > super::DEVICE_STALE_SECS {
            let prefix = super::device_id_prefix(device_id);
            lifecycle_logged = emit_device_event(
                db,
                super::ACTION_DEVICE_JOIN,
                &short_id,
                prefix,
                &format!("device {} reconnected", short_id),
                true,
            );
        }
    } else {
        safe_kv_set(db, &format!("relay_short_{}", short_id), Some(device_id));
        let prefix = super::device_id_prefix(device_id);
        lifecycle_logged = emit_device_event(
            db,
            super::ACTION_DEVICE_JOIN,
            &short_id,
            prefix,
            &format!("new device {} joined the relay", short_id),
            false,
        );
    }
    remember_device_short_id(db, device_id, &short_id);
    // Cache the peer's advertised capabilities. Distinguish three states:
    //   - "null"  → peer state arrived without a `capabilities` field at all
    //               (legacy / pre-capability peer); treated as unknown by the
    //               capability check so we don't hard-block it.
    //   - "[]"    → peer explicitly advertised an empty list (e.g. remote
    //               control disabled); capability check blocks every action.
    //   - "[...]" → explicit advertisement.
    // Missing KV key means "no state received yet" and is handled separately.
    if let Some(caps) = state.get("capabilities").and_then(|v| v.as_array()) {
        let serialized = serde_json::to_string(caps).unwrap_or_else(|_| "[]".to_string());
        safe_kv_set(db, &format!("relay_caps_{}", device_id), Some(&serialized));
    } else {
        safe_kv_set(db, &format!("relay_caps_{}", device_id), Some("null"));
    }
    // A peer without the field runs an hcom that accepts LEGACY_MAX_PACKET_BYTES;
    // the push budget treats a missing key that way.
    let max_packet = state
        .get("max_packet")
        .and_then(Value::as_u64)
        .map(|n| n.to_string());
    safe_kv_set(
        db,
        &format!("{}{}", super::PEER_MAX_PACKET_PREFIX, device_id),
        max_packet.as_deref(),
    );

    // Check for device reset — clean old data before importing
    if reset_ts > cached_reset {
        if let Err(e) = db.conn().execute(
            "DELETE FROM instances WHERE origin_device_id = ?",
            params![device_id],
        ) {
            log::log_warn(
                "relay",
                "pull.reset_instances",
                &format!("failed to delete instances for device {device_id}: {e}"),
            );
        }
        if let Err(e) = db.conn().execute(
            "DELETE FROM events WHERE json_extract(data, '$._relay.device') = ?",
            params![device_id],
        ) {
            log::log_warn(
                "relay",
                "pull.reset_events",
                &format!("failed to delete events for device {device_id}: {e}"),
            );
        }
        safe_kv_set(
            db,
            &format!("relay_reset_{}", device_id),
            Some(&reset_ts.to_string()),
        );
        safe_kv_set(db, &format!("relay_events_{}", device_id), Some("0"));
        super::backfill::clear_gaps(db, device_id);
        log::log_info("relay", "relay.reset", &format!("device={}", short_id));
    }

    // Get local reset timestamp for filtering stale data.
    // Check KV first, then fall back to events table.
    let mut local_reset_ts: f64 = safe_kv_get(db, "relay_local_reset_ts")
        .and_then(|s| s.parse().ok())
        .unwrap_or(0.0);

    if local_reset_ts == 0.0 {
        // Fallback: query events table for last reset event
        let ts_opt = db
            .conn()
            .query_row(
                "SELECT timestamp FROM events
             WHERE type='life' AND instance='_device'
               AND json_extract(data, '$.action')='reset'
               AND json_extract(data, '$._relay') IS NULL
             ORDER BY id DESC LIMIT 1",
                [],
                |row| row.get::<_, Option<String>>(0),
            )
            .ok()
            .flatten();

        if let Some(ts_str) = ts_opt {
            let ts = parse_ts(Some(&serde_json::Value::String(ts_str)));
            if ts > 0.0 {
                local_reset_ts = ts;
                // Cache in KV for future calls
                safe_kv_set(db, "relay_local_reset_ts", Some(&ts.to_string()));
            }
        }
    }

    // Upsert remote instances
    let own_short_id = device_short_id_for_db(db, own_device);
    let instances = state
        .get("instances")
        .and_then(|v| v.as_object())
        .cloned()
        .unwrap_or_default();

    // Instance upserts and removals commit together (one sync, not one per row).
    let instances_applied = db.with_write_scope(|| {
        let mut seen_instances = std::collections::HashSet::new();

        for (name, inst) in &instances {
            let status_time = inst
                .get("status_time")
                .and_then(|v| v.as_f64())
                .unwrap_or(0.0);
            let status_time_i64 = status_time as i64;

            // Retained snapshots still protect existing rows from pruning.
            let namespaced = super::add_device_suffix(name, &short_id);
            seen_instances.insert(namespaced.clone());

            // Local reset wins: ignore remote snapshots older than our reset so
            // cleared instances don't reappear from broker-retained state.
            if local_reset_ts > 0.0 && status_time < local_reset_ts {
                continue;
            }

            let parent = inst
                .get("parent")
                .and_then(|v| v.as_str())
                .map(|p| super::add_device_suffix(p, &short_id));

            let now = crate::shared::time::now_epoch_f64();

            db.conn().execute(
                "INSERT INTO instances (
                name, origin_device_id, status, status_context, status_detail, status_time,
                parent_name, directory, transcript_path, created_at,
                session_id, parent_session_id, agent_id, wait_timeout, last_stop, tcp_mode,
                tag, tool, background
            ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
            ON CONFLICT(name) DO UPDATE SET
                status = excluded.status,
                status_context = excluded.status_context, status_detail = excluded.status_detail,
                status_time = excluded.status_time,
                parent_name = excluded.parent_name,
                directory = excluded.directory, transcript_path = excluded.transcript_path,
                session_id = excluded.session_id, parent_session_id = excluded.parent_session_id,
                agent_id = excluded.agent_id, wait_timeout = excluded.wait_timeout,
                last_stop = excluded.last_stop, tcp_mode = excluded.tcp_mode,
                tag = excluded.tag, tool = excluded.tool, background = excluded.background",
                params![
                    namespaced,
                    device_id,
                    inst.get("status")
                        .and_then(|v| v.as_str())
                        .unwrap_or("unknown"),
                    inst.get("context").and_then(|v| v.as_str()).unwrap_or(""),
                    inst.get("detail").and_then(|v| v.as_str()).unwrap_or(""),
                    status_time_i64,
                    parent,
                    inst.get("directory").and_then(|v| v.as_str()),
                    inst.get("transcript").and_then(|v| v.as_str()),
                    now,
                    Option::<String>::None,
                    Option::<String>::None,
                    Option::<String>::None,
                    inst.get("wait_timeout")
                        .and_then(|v| v.as_i64())
                        .unwrap_or(86400),
                    inst.get("last_stop")
                        .and_then(|v| v.as_f64())
                        .unwrap_or(0.0),
                    inst.get("tcp_mode")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false),
                    inst.get("tag").and_then(|v| v.as_str()),
                    inst.get("tool")
                        .and_then(|v| v.as_str())
                        .unwrap_or("claude"),
                    inst.get("background")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false),
                ],
            )?;
        }

        // Remove stale instances (no longer in remote state)
        let mut stmt = db
            .conn()
            .prepare("SELECT name FROM instances WHERE origin_device_id = ?")?;
        let current_remote = stmt
            .query_map(params![device_id], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;

        for name in &current_remote {
            if !seen_instances.contains(name) {
                db.conn()
                    .execute("DELETE FROM instances WHERE name = ?", params![name])?;
            }
        }
        Ok(())
    });
    if let Err(e) = instances_applied {
        log::log_warn(
            "relay",
            "relay.instances_err",
            &format!("device={} error={}", short_id, e),
        );
    }

    // Handle control events in the events payload
    let should_push = super::control::handle_control_events(db, &events, &own_short_id, device_id);

    // Import remote events with dedup
    let imported_new_events = import_remote_events(
        db,
        device_id,
        &short_id,
        &events,
        local_reset_ts,
        &own_short_id,
    );

    // Update sync timestamp
    let now = crate::shared::time::now_epoch_f64();
    safe_kv_set(
        db,
        &format!("relay_sync_time_{}", device_id),
        Some(&now.to_string()),
    );

    // Update relay_device_count and relay_last_sync
    let device_count: i64 = db
        .conn()
        .query_row(
            "SELECT COUNT(DISTINCT origin_device_id) FROM instances \
             WHERE origin_device_id IS NOT NULL AND origin_device_id != ''",
            [],
            |r| r.get(0),
        )
        .unwrap_or(0);
    safe_kv_set(db, "relay_device_count", Some(&device_count.to_string()));
    safe_kv_set(db, "relay_last_sync", Some(&now.to_string()));
    record_state_ts_watermark(db, device_id, opened.ts_secs);

    let apply_ms = t0.elapsed().as_millis();
    log::log_with_fields(
        "INFO",
        "relay",
        "relay.recv",
        "",
        &[
            ("device", &short_id),
            ("events", &events.len().to_string()),
            ("instances", &instances.len().to_string()),
            ("apply_ms", &apply_ms.to_string()),
            ("payload_bytes", &payload.len().to_string()),
        ],
    );

    // A retained state snapshot arrives on every peer heartbeat. Waking every
    // local endpoint for a snapshot whose event cursor did not advance turns
    // relay liveness traffic into a permanent TCP fan-out storm on large
    // registries. Wake only when the snapshot actually changed local work. A join or
    // reconnect logged above counts as local work, and waking for it HERE, after the peer's
    // state is applied, means a waiter that acts on it finds the peer synced.
    if should_push || imported_new_events || lifecycle_logged {
        crate::notify::wake_all(db);
    }

    should_push
}

/// The reset generation already applied for a peer (0.0 when none has been seen).
fn cached_reset_ts(db: &HcomDb, device_id: &str) -> f64 {
    safe_kv_get(db, &format!("relay_reset_{}", device_id))
        .and_then(|s| s.parse().ok())
        .unwrap_or(0.0)
}

/// The imported-event cursor for a peer (0 before first contact or after a reset).
fn event_cursor(db: &HcomDb, device_id: &str) -> i64 {
    safe_kv_get(db, &format!("relay_events_{}", device_id))
        .and_then(|s| s.parse().ok())
        .unwrap_or(0)
}

/// The highest event id a snapshot carries, control events excepted (0 when it carries none).
fn remote_max_event_id(events: &[Value]) -> i64 {
    events
        .iter()
        .filter(|e| e.get("type").and_then(|v| v.as_str()) != Some("control"))
        .filter_map(|e| e.get("id").and_then(|v| v.as_i64()))
        .max()
        .unwrap_or(0)
}

/// True when a snapshot's events end below what was already imported from that peer: the
/// condition import_remote_events treats as a recreated peer database.
fn ends_below_cursor(db: &HcomDb, device_id: &str, events: &[Value]) -> bool {
    let cursor = event_cursor(db, device_id);
    let remote_max_id = remote_max_event_id(events);
    cursor > 0 && remote_max_id > 0 && remote_max_id < cursor
}

/// Import remote events with cursor-based dedup.
fn import_remote_events(
    db: &HcomDb,
    device_id: &str,
    short_id: &str,
    events: &[Value],
    local_reset_ts: f64,
    own_short_id: &str,
) -> bool {
    let mut last_event_id = event_cursor(db, device_id);

    // Detect ID regression (remote DB recreated without proper reset event)
    if !events.is_empty() && last_event_id > 0 {
        let remote_max_id = remote_max_event_id(events);

        if remote_max_id > 0 && remote_max_id < last_event_id {
            // Cursor regression: remote DB was recreated/reset. Drop cached
            // state and reimport from zero, otherwise the stale cursor would
            // skip the entire new history.
            log::log_info(
                "relay",
                "relay.reset",
                &format!(
                    "device={} reason=id_regression:{}<{}",
                    short_id, remote_max_id, last_event_id
                ),
            );
            let _ = db.conn().execute(
                "DELETE FROM instances WHERE origin_device_id = ?",
                params![device_id],
            );
            let _ = db.conn().execute(
                "DELETE FROM events WHERE json_extract(data, '$._relay.device') = ?",
                params![device_id],
            );
            last_event_id = 0;
            safe_kv_set(db, &format!("relay_events_{}", device_id), Some("0"));
            super::backfill::clear_gaps(db, device_id);
        }
    }

    // Gap detection. A snapshot carries a contiguous run of the peer's
    // own-origin events (its retained tail plus anything new). When that run
    // starts above our cursor, the events in between were published while we
    // were not listening, and the cursor is about to jump over them. Record the
    // range so the worker can fetch it. A cursor of 0 is a first contact or a
    // reset, which deliberately starts from the tail.
    if last_event_id > 0 {
        let oldest_carried = events
            .iter()
            .filter(|e| e.get("type").and_then(|v| v.as_str()) != Some("control"))
            .filter(|e| e.get("instance").and_then(|v| v.as_str()) != Some("_device"))
            .filter_map(|e| e.get("id").and_then(|v| v.as_i64()))
            .min();
        if let Some(oldest) = oldest_carried
            && oldest > last_event_id + 1
        {
            super::backfill::record_gap(db, device_id, short_id, last_event_id, oldest);
        }
    }

    // One write scope for the whole batch: a snapshot carries up to 100 events, and
    // committing each separately costs one sync apiece, which on slow storage is
    // seconds per snapshot and stalls the worker loop through a peer's history replay.
    let mut imported = Vec::new();
    let scoped = db.with_write_scope(|| {
        let mut max_event_id = last_event_id;

        for event in events {
            // Skip control events (handled separately)
            if event.get("type").and_then(|v| v.as_str()) == Some("control") {
                continue;
            }
            // Skip _device events
            if event.get("instance").and_then(|v| v.as_str()) == Some("_device") {
                continue;
            }

            let event_id = match event.get("id").and_then(|v| v.as_i64()) {
                Some(id) => id,
                None => {
                    log::log_warn(
                        "relay",
                        "relay.bad_event_id",
                        &format!("Skipping event with bad/missing id: {:?}", event.get("id")),
                    );
                    continue;
                }
            };
            if event_id <= last_event_id {
                continue; // Already imported
            }

            // Skip events from before our reset
            let event_ts = event_epoch(event);
            if local_reset_ts > 0.0 && event_ts > 0.0 && event_ts < local_reset_ts {
                continue;
            }

            let row = insert_remote_event(db, device_id, short_id, event_id, event, own_short_id)?;
            // Live import only: catch-up backfill shares insert_remote_event but is
            // history, not current thread activity.
            refresh_thread_memberships_for_import(db, &row, event_ts);
            imported.push(row);

            max_event_id = max_event_id.max(event_id);
        }

        let imported_new_events = max_event_id > last_event_id;
        if imported_new_events {
            db.kv_set(
                &format!("relay_events_{}", device_id),
                Some(&max_event_id.to_string()),
            )?;
        }
        Ok(imported_new_events)
    });

    match scoped {
        Ok(imported_new_events) => {
            finish_imported_events(db, imported);
            imported_new_events
        }
        Err(e) => {
            // Rolled back with the cursor, so the next snapshot carrying these
            // events imports them again (or records the range as a gap).
            log::log_warn(
                "relay",
                "relay.import_err",
                &format!("device={} error={}", short_id, e),
            );
            false
        }
    }
}

/// Seconds since the epoch for a relayed event's `ts` (0.0 when absent).
pub(crate) fn event_epoch(event: &Value) -> f64 {
    parse_ts(event.get("ts"))
}

/// A relayed event's `ts` as stored in the local `timestamp` column.
pub(crate) fn event_ts_string(event: &Value) -> String {
    match event.get("ts") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    }
}

/// A remote event row written inside a write scope. Its subscriptions and wakes
/// run through [`finish_imported_events`] once the scope commits, so they see the row.
pub(crate) struct ImportedEvent {
    id: i64,
    event_type: String,
    instance: String,
    data: Value,
}

/// Keep local thread memberships alive while a peer is active in the thread.
///
/// A local send refreshes the memberships of its sender and recipients; an imported thread
/// message does the same for existing rows, at the message's own time. Errors are logged:
/// a missed refresh must not roll back the import.
fn refresh_thread_memberships_for_import(db: &HcomDb, row: &ImportedEvent, event_ts: f64) {
    if row.event_type != "message" || event_ts <= 0.0 {
        return;
    }
    let Some(thread) = row.data.get("thread").and_then(|v| v.as_str()) else {
        return;
    };
    let mut members: Vec<String> = row
        .data
        .get("delivered_to")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();
    if let Some(from) = row.data.get("from").and_then(|v| v.as_str()) {
        members.push(from.to_string());
    }
    if let Err(e) = db.refresh_thread_memberships(thread, &members, event_ts) {
        log::log_warn(
            "relay",
            "relay.thread_refresh_err",
            &format!("thread={thread} error={e}"),
        );
    }
}

/// Run the side effects of imported rows after their write scope committed.
pub(crate) fn finish_imported_events(db: &HcomDb, imported: Vec<ImportedEvent>) {
    for event in imported {
        db.after_event_logged(event.id, &event.event_type, &event.instance, &event.data);
    }
}

/// Namespace one remote event and insert its row. Shared by snapshot import
/// and catch-up backfill so both produce identical rows. Callers import a batch
/// inside one write scope (one sync instead of one per event) and pass the
/// returned rows to [`finish_imported_events`] after it commits.
pub(crate) fn insert_remote_event(
    db: &HcomDb,
    device_id: &str,
    short_id: &str,
    event_id: i64,
    event: &Value,
    own_short_id: &str,
) -> anyhow::Result<ImportedEvent> {
    let event_ts = event_epoch(event);

    // Namespace instance name
    let instance = event.get("instance").and_then(|v| v.as_str()).unwrap_or("");
    let namespaced_instance =
        if !instance.is_empty() && !instance.contains(':') && !instance.starts_with('_') {
            super::add_device_suffix(instance, short_id)
        } else {
            instance.to_string()
        };

    // Clone and namespace data fields
    let mut data = event
        .get("data")
        .cloned()
        .unwrap_or(Value::Object(Default::default()));

    // Names are rewritten into our namespace: the origin's bare (local) names gain
    // its suffix, and names carrying *our* suffix become bare. Delivery matches
    // names exactly, so a mention of the origin's `luna` never reaches ours.
    if let Some(obj) = data.as_object_mut() {
        // Namespace 'from' field
        if let Some(from) = obj.get("from").and_then(|v| v.as_str()).map(String::from)
            && !from.contains(':')
        {
            obj.insert(
                "from".to_string(),
                Value::String(super::add_device_suffix(&from, short_id)),
            );
        }

        for field in &["mentions", "delivered_to"] {
            if let Some(arr) = obj.get(*field).and_then(|v| v.as_array()).cloned() {
                let fixed: Vec<Value> = arr
                    .iter()
                    .filter_map(|v| v.as_str())
                    .map(|name| Value::String(localize_name(name, short_id, own_short_id)))
                    .collect();
                obj.insert(field.to_string(), Value::Array(fixed));
            }
        }

        // Store relay origin
        obj.insert(
            "_relay".to_string(),
            serde_json::json!({
                "device": device_id,
                "short": short_id,
                "id": event_id,
            }),
        );
    }

    // Insert event
    let ts_str = event_ts_string(event);
    let event_type = event
        .get("type")
        .and_then(|v| v.as_str())
        .unwrap_or("unknown");

    let id = db.insert_event_row(event_type, &namespaced_instance, &data, Some(&ts_str))?;

    // Log per-message latency for message events
    if event_type == "message" && event_ts > 0.0 {
        let now = crate::shared::time::now_epoch_f64();
        let latency_ms = ((now - event_ts) * 1000.0) as i64;
        log::log_with_fields(
            "INFO",
            "relay",
            "relay.msg_recv",
            "",
            &[
                ("device", short_id),
                ("instance", &namespaced_instance),
                ("latency_ms", &latency_ms.to_string()),
            ],
        );
    }

    Ok(ImportedEvent {
        id,
        event_type: event_type.to_string(),
        instance: namespaced_instance,
        data,
    })
}

/// Reverse lookup: find short_id for a device UUID.
fn resolve_short_id(db: &HcomDb, device_id: &str) -> Option<String> {
    if let Some(short_id) = safe_kv_get(db, &format!("relay_uuid_short_{}", device_id)) {
        return Some(short_id);
    }
    if let Ok(entries) = db.kv_prefix("relay_short_") {
        for (key, val) in entries {
            if val == device_id {
                return Some(key.trim_start_matches("relay_short_").to_string());
            }
        }
    }
    None
}

/// Emit a relay device lifecycle event. Returns whether it was logged; the CALLER wakes waiters
/// once the change the event announces has been applied.
fn emit_device_event(
    db: &HcomDb,
    action: &str,
    short_id: &str,
    device_id_prefix: &str,
    text: &str,
    reconnect: bool,
) -> bool {
    let mut data = serde_json::json!({
        "action": action,
        "short_id": short_id,
        "device_id": device_id_prefix,
        "text": text,
    });
    if reconnect {
        data["reconnect"] = serde_json::json!(true);
    }
    // A lifecycle event is new local work that `hcom events --wait` may be waiting for,
    // but waking here was too early for a join or
    // reconnect: the snapshot handler logs those before it applies the peer's state, so a
    // waiter could act on the event and still be told the peer is unsynced.
    db.log_event("life", "", &data).is_ok()
}

/// Map a recipient name from the origin device's namespace into ours.
/// `bigboss` is device-agnostic and stays bare.
fn localize_name(name: &str, origin_short_id: &str, own_short_id: &str) -> String {
    if name.contains(':') {
        strip_device_suffix(name, own_short_id)
    } else if name == crate::shared::SENDER {
        name.to_string()
    } else {
        super::add_device_suffix(name, origin_short_id)
    }
}

/// Strip own device suffix from a name (case-insensitive).
/// e.g. "nuvi:RIVA" with own_short_id="RIVA" → "nuvi"
fn strip_device_suffix(name: &str, own_short_id: &str) -> String {
    let suffix = format!(":{}", own_short_id);
    if name.len() > suffix.len() && name[name.len() - suffix.len()..].eq_ignore_ascii_case(&suffix)
    {
        name[..name.len() - suffix.len()].to_string()
    } else {
        name.to_string()
    }
}

/// Parse timestamp (float or ISO string) to f64 epoch seconds.
fn parse_ts(value: Option<&Value>) -> f64 {
    match value {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0),
        Some(Value::String(s)) => chrono::DateTime::parse_from_rfc3339(s)
            .or_else(|_| chrono::DateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%SZ"))
            .ok()
            .map(|dt| dt.timestamp() as f64)
            .unwrap_or(0.0),
        _ => 0.0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hooks::test_helpers::isolated_test_env;
    use serde_json::json;
    use serial_test::serial;

    #[test]
    #[serial]
    fn failed_import_rolls_back_rows_and_cursor() {
        let (_dir, _hcom_dir, _home, _guard) = isolated_test_env();
        let db = HcomDb::open().unwrap();
        db.conn()
            .execute_batch(
                "CREATE TRIGGER reject_import BEFORE INSERT ON events
             WHEN json_extract(NEW.data, '$._relay.id') = 2
             BEGIN SELECT RAISE(ABORT, 'test failure'); END;",
            )
            .unwrap();
        let events = vec![
            json!({"id": 1, "type": "life", "instance": "peer", "data": {}}),
            json!({"id": 2, "type": "life", "instance": "peer", "data": {}}),
        ];
        assert!(!import_remote_events(
            &db, "remote", "PEER", &events, 0.0, "SELF"
        ));
        assert_eq!(event_cursor(&db, "remote"), 0);
        let count: i64 = db
            .conn()
            .query_row("SELECT COUNT(*) FROM events", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 0);
        db.conn()
            .execute_batch("DROP TRIGGER reject_import")
            .unwrap();
        assert!(import_remote_events(
            &db, "remote", "PEER", &events, 0.0, "SELF"
        ));
        assert_eq!(event_cursor(&db, "remote"), 2);
    }

    fn fixture_psk() -> [u8; 32] {
        [0x33; 32]
    }

    fn seal_for_test(payload: &serde_json::Value, topic: &str, relay_id: &str) -> Vec<u8> {
        let psk = fixture_psk();
        let bytes = serde_json::to_vec(payload).unwrap();
        let now = crate::shared::time::now_epoch_f64() as u64;
        crate::relay::crypto::seal(&psk, relay_id, topic, &bytes, now).unwrap()
    }

    #[test]
    #[serial]
    fn a_device_lifecycle_event_wakes_event_waiters() {
        let (_dir, _hcom_dir, _home, _guard) = isolated_test_env();
        let db = HcomDb::open().unwrap();
        let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        probe.set_nonblocking(true).unwrap();
        db.upsert_notify_endpoint("waiter", "pty", probe.local_addr().unwrap().port())
            .unwrap();

        // A device leaving logs a lifecycle event and returns before the snapshot
        // handler's own wake; the waiter must still be woken.
        handle_device_gone(&db, "0123456789abcdef-device");

        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(1500);
        let mut woken = false;
        while std::time::Instant::now() < deadline {
            if probe.accept().is_ok() {
                woken = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(woken, "a device lifecycle event must wake event waiters");
    }

    #[test]
    #[serial]
    fn logging_a_lifecycle_event_does_not_wake_by_itself() {
        let (_dir, _hcom_dir, _home, _guard) = isolated_test_env();
        let db = HcomDb::open().unwrap();
        let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        probe.set_nonblocking(true).unwrap();
        db.upsert_notify_endpoint("waiter", "pty", probe.local_addr().unwrap().port())
            .unwrap();

        // The caller wakes once the change is applied; logging alone must not.
        assert!(emit_device_event(
            &db,
            super::super::ACTION_DEVICE_JOIN,
            "ABCD",
            "device-1",
            "new device ABCD joined the relay",
            false,
        ));
        std::thread::sleep(std::time::Duration::from_millis(400));
        assert!(
            probe.accept().is_err(),
            "logging a lifecycle event must not wake anyone"
        );
    }

    #[test]
    #[serial]
    fn a_joining_peer_wakes_waiters_after_its_state_is_applied() {
        let (_dir, _hcom_dir, _home, _guard) = isolated_test_env();
        let db = HcomDb::open().unwrap();
        let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        probe.set_nonblocking(true).unwrap();
        db.upsert_notify_endpoint("waiter", "pty", probe.local_addr().unwrap().port())
            .unwrap();

        // A new peer with no events and no control traffic: the only local work is its join.
        let payload = json!({
            "state": {"short_id": "ABCD", "reset_ts": 0.0, "capabilities": ["launch"], "instances": {}},
            "events": []
        });
        let topic = "relay-test/device-1234";
        let envelope = seal_for_test(&payload, topic, "relay-test");
        let mut guard = ReplayGuard::default();
        let psk = fixture_psk();
        handle_state_message(
            &db,
            "device-1234",
            &envelope,
            "own-device-5678",
            &mut InboundContext {
                psk: &psk,
                relay_id: "relay-test",
                topic,
                replay_guard: &mut guard,
            },
        );

        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(1500);
        let mut woken = false;
        while std::time::Instant::now() < deadline {
            if probe.accept().is_ok() {
                woken = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(woken, "a join must still wake event waiters");
        assert!(
            safe_kv_get(&db, "relay_sync_time_device-1234").is_some(),
            "the peer's sync time is applied by the time anyone is woken"
        );
    }

    #[test]
    #[serial]
    fn stale_snapshot_preserves_existing_rows_without_recreating_cleared_rows() {
        let (_dir, _hcom_dir, _home, _guard) = isolated_test_env();
        let db = HcomDb::open().unwrap();
        safe_kv_set(&db, "relay_local_reset_ts", Some("200"));
        db.conn().execute(
            "INSERT INTO instances (name, created_at, origin_device_id) VALUES ('kept:ABCD', 1, 'device-1234'), ('gone:ABCD', 1, 'device-1234')",
            [],
        ).unwrap();
        let payload = json!({
            "state": {"short_id": "ABCD", "reset_ts": 0.0, "instances": {
                "kept": {"status_time": 100.0},
                "cleared": {"status_time": 100.0}
            }},
            "events": []
        });
        let topic = "hcom/relay-test/device-1234/state";
        let envelope = seal_for_test(&payload, topic, "relay-test");
        let mut guard = ReplayGuard::default();
        let psk = fixture_psk();
        handle_state_message(
            &db,
            "device-1234",
            &envelope,
            "own-device-5678",
            &mut InboundContext {
                psk: &psk,
                relay_id: "relay-test",
                topic,
                replay_guard: &mut guard,
            },
        );
        assert!(db.get_instance_full("kept:ABCD").unwrap().is_some());
        assert!(db.get_instance_full("cleared:ABCD").unwrap().is_none());
        assert!(db.get_instance_full("gone:ABCD").unwrap().is_none());
    }

    #[test]
    #[serial]
    fn test_handle_state_message_drops_remote_unique_identity_fields() {
        let (_dir, _hcom_dir, _home, _guard) = isolated_test_env();
        let db = HcomDb::open().unwrap();

        let payload = json!({
            "state": {
                "short_id": "ABCD",
                "reset_ts": 0.0,
                "instances": {
                    "orla": {
                        "status": "active",
                        "context": "",
                        "detail": "",
                        "status_time": crate::shared::time::now_epoch_f64(),
                        "parent": serde_json::Value::Null,
                        "directory": "/tmp/demo-parent",
                        "transcript": "/tmp/demo-parent/transcript.jsonl",
                        "wait_timeout": 42,
                        "last_stop": 0.0,
                        "tcp_mode": false,
                        "tag": "demo",
                        "tool": "codex",
                        "background": false
                    },
                    "luna": {
                        "status": "active",
                        "context": "",
                        "detail": "",
                        "status_time": crate::shared::time::now_epoch_f64(),
                        "parent": "orla",
                        "directory": "/tmp/demo",
                        "transcript": "/tmp/demo/transcript.jsonl",
                        "wait_timeout": 42,
                        "last_stop": 0.0,
                        "tcp_mode": false,
                        "tag": "demo",
                        "tool": "codex",
                        "background": false
                    }
                }
            },
            "events": []
        });

        let topic = "relay-test/device-1234";
        let envelope = seal_for_test(&payload, topic, "relay-test");
        let mut guard = ReplayGuard::default();
        let psk = fixture_psk();
        handle_state_message(
            &db,
            "device-1234",
            &envelope,
            "own-device-5678",
            &mut InboundContext {
                psk: &psk,
                relay_id: "relay-test",
                topic,
                replay_guard: &mut guard,
            },
        );

        let row = db
            .get_instance_full("luna:ABCD")
            .unwrap()
            .expect("remote row");
        assert_eq!(row.parent_name.as_deref(), Some("orla:ABCD"));
        assert_eq!(row.session_id, None);
        assert_eq!(row.parent_session_id, None);
        assert_eq!(row.agent_id, None);
        assert_eq!(row.tool, "codex");
    }

    #[test]
    #[serial]
    fn test_handle_state_message_caches_remote_capabilities() {
        let (_dir, _hcom_dir, _home, _guard) = isolated_test_env();
        let db = HcomDb::open().unwrap();

        let payload = json!({
            "state": {
                "short_id": "ABCD",
                "reset_ts": 0.0,
                "capabilities": ["launch", "resume"],
                "max_packet": 1048576,
                "instances": {}
            },
            "events": []
        });

        let topic = "relay-test/device-1234";
        let envelope = seal_for_test(&payload, topic, "relay-test");
        let mut guard = ReplayGuard::default();
        let psk = fixture_psk();
        assert!(!handle_state_message(
            &db,
            "device-1234",
            &envelope,
            "own-device-5678",
            &mut InboundContext {
                psk: &psk,
                relay_id: "relay-test",
                topic,
                replay_guard: &mut guard,
            },
        ));

        assert_eq!(
            safe_kv_get(&db, "relay_caps_device-1234").as_deref(),
            Some(r#"["launch","resume"]"#)
        );
        assert_eq!(
            safe_kv_get(&db, "relay_max_packet_device-1234").as_deref(),
            Some("1048576")
        );
    }

    #[test]
    #[serial]
    fn test_handle_state_message_caches_legacy_peer_without_capabilities() {
        // Peers that predate the `capabilities` advertisement must be cached
        // with the "null" sentinel, not "[]". The capability check in
        // relay::control reads this sentinel as `CachedCapabilities::Legacy`
        // and lets requests through optimistically so rolling upgrades don't
        // break remote actions against older peers.
        let (_dir, _hcom_dir, _home, _guard) = isolated_test_env();
        let db = HcomDb::open().unwrap();

        let payload = json!({
            "state": {
                "short_id": "ABCD",
                "reset_ts": 0.0,
                "instances": {}
            },
            "events": []
        });

        let topic = "relay-test/device-1234";
        let envelope = seal_for_test(&payload, topic, "relay-test");
        let mut guard = ReplayGuard::default();
        let psk = fixture_psk();
        assert!(!handle_state_message(
            &db,
            "device-1234",
            &envelope,
            "own-device-5678",
            &mut InboundContext {
                psk: &psk,
                relay_id: "relay-test",
                topic,
                replay_guard: &mut guard,
            },
        ));

        assert_eq!(
            safe_kv_get(&db, "relay_caps_device-1234").as_deref(),
            Some("null"),
            "legacy peer (no capabilities field) must be cached as the \"null\" sentinel"
        );
        assert_eq!(
            safe_kv_get(&db, "relay_max_packet_device-1234"),
            None,
            "no announced limit: the push budget falls back to 128 KiB"
        );
    }

    #[test]
    #[serial]
    fn test_handle_state_message_accepts_sender_clock_skew_in_both_directions() {
        let (_dir, _hcom_dir, _home, _guard) = isolated_test_env();
        let db = HcomDb::open().unwrap();
        let mut guard = ReplayGuard::default();
        let psk = fixture_psk();
        let now = crate::shared::time::now_epoch_f64() as i64;

        for (device_id, short_id, offset) in [
            ("device-past", "PAST", -61_i64),
            ("device-future", "FUTR", 61_i64),
        ] {
            let payload = json!({
                "state": {
                    "short_id": short_id,
                    "reset_ts": 0.0,
                    "instances": {
                        "luna": {
                            "status": "active",
                            "context": "",
                            "detail": "",
                            "status_time": crate::shared::time::now_epoch_f64(),
                            "parent": serde_json::Value::Null,
                            "directory": "/tmp/demo",
                            "transcript": "/tmp/demo/transcript.jsonl",
                            "wait_timeout": 42,
                            "last_stop": 0.0,
                            "tcp_mode": false,
                            "tag": serde_json::Value::Null,
                            "tool": "codex",
                            "background": false
                        }
                    }
                },
                "events": []
            });
            let topic = format!("relay-test/{device_id}");
            let bytes = serde_json::to_vec(&payload).unwrap();
            let envelope = crate::relay::crypto::seal(
                &psk,
                "relay-test",
                &topic,
                &bytes,
                (now + offset) as u64,
            )
            .unwrap();

            assert!(!handle_state_message(
                &db,
                device_id,
                &envelope,
                "own-device-5678",
                &mut InboundContext {
                    psk: &psk,
                    relay_id: "relay-test",
                    topic: &topic,
                    replay_guard: &mut guard,
                },
            ));
            assert!(
                db.get_instance_full(&format!("luna:{short_id}"))
                    .unwrap()
                    .is_some()
            );
        }
    }

    #[test]
    #[serial]
    fn test_handle_state_message_rejects_rollback_behind_watermark() {
        let (_dir, _hcom_dir, _home, _guard) = isolated_test_env();
        let db = HcomDb::open().unwrap();
        safe_kv_set(&db, "relay_state_ts_device-1234", Some("1500"));

        let payload = json!({
            "state": {
                "short_id": "ABCD",
                "reset_ts": 0.0,
                "instances": {
                    "luna": {
                        "status": "active",
                        "context": "",
                        "detail": "",
                        "status_time": crate::shared::time::now_epoch_f64(),
                        "parent": serde_json::Value::Null,
                        "directory": "/tmp/demo",
                        "transcript": "/tmp/demo/transcript.jsonl",
                        "wait_timeout": 42,
                        "last_stop": 0.0,
                        "tcp_mode": false,
                        "tag": serde_json::Value::Null,
                        "tool": "codex",
                        "background": false
                    }
                }
            },
            "events": []
        });

        let topic = "relay-test/device-1234";
        let bytes = serde_json::to_vec(&payload).unwrap();
        let envelope =
            crate::relay::crypto::seal(&fixture_psk(), "relay-test", topic, &bytes, 1000).unwrap();
        let mut guard = ReplayGuard::default();
        let psk = fixture_psk();

        assert!(!handle_state_message(
            &db,
            "device-1234",
            &envelope,
            "own-device-5678",
            &mut InboundContext {
                psk: &psk,
                relay_id: "relay-test",
                topic,
                replay_guard: &mut guard,
            },
        ));

        assert!(db.get_instance_full("luna:ABCD").unwrap().is_none());
    }

    #[test]
    #[serial]
    fn test_decrypt_failure_does_not_consume_replay_slot() {
        let (_dir, _hcom_dir, _home, _guard) = isolated_test_env();
        let db = HcomDb::open().unwrap();
        let topic = "relay-test/device-1234";
        let payload = json!({
            "state": {
                "short_id": "ABCD",
                "reset_ts": 0.0,
                "instances": {}
            },
            "events": []
        });

        let good_envelope = seal_for_test(&payload, topic, "relay-test");
        let mut bad_psk = fixture_psk();
        bad_psk[0] ^= 0x55;
        let bad_bytes = serde_json::to_vec(&payload).unwrap();
        let bad_envelope =
            crate::relay::crypto::seal(&bad_psk, "relay-test", topic, &bad_bytes, 1234).unwrap();

        let mut guard = ReplayGuard::new(1, 600, crate::relay::replay::MAX_SKEW_SECS);
        let psk = fixture_psk();

        assert!(!handle_state_message(
            &db,
            "device-1234",
            &bad_envelope,
            "own-device-5678",
            &mut InboundContext {
                psk: &psk,
                relay_id: "relay-test",
                topic,
                replay_guard: &mut guard,
            },
        ));
        assert_eq!(
            guard.len(),
            0,
            "failed decrypt must not record replay nonce"
        );

        assert!(!handle_state_message(
            &db,
            "device-1234",
            &good_envelope,
            "own-device-5678",
            &mut InboundContext {
                psk: &psk,
                relay_id: "relay-test",
                topic,
                replay_guard: &mut guard,
            },
        ));
        assert_eq!(guard.len(), 1);
    }

    #[test]
    #[serial]
    fn test_handle_state_message_authenticated_null_state_cleans_up_device_and_keeps_watermark() {
        let (_dir, _hcom_dir, _home, _guard) = isolated_test_env();
        let db = HcomDb::open().unwrap();
        db.conn()
            .execute(
                "INSERT INTO instances (name, origin_device_id, created_at) VALUES (?1, ?2, ?3)",
                rusqlite::params!["luna:ABCD", "device-1234", 1.0],
            )
            .unwrap();
        safe_kv_set(&db, "relay_state_ts_device-1234", Some("1500"));

        let payload = json!({
            "state": serde_json::Value::Null,
            "events": [],
        });
        let topic = "relay-test/device-1234";
        let bytes = serde_json::to_vec(&payload).unwrap();
        let envelope =
            crate::relay::crypto::seal(&fixture_psk(), "relay-test", topic, &bytes, 2000).unwrap();
        let mut guard = ReplayGuard::default();
        let psk = fixture_psk();

        assert!(!handle_state_message(
            &db,
            "device-1234",
            &envelope,
            "own-device-5678",
            &mut InboundContext {
                psk: &psk,
                relay_id: "relay-test",
                topic,
                replay_guard: &mut guard,
            },
        ));

        assert!(db.get_instance_full("luna:ABCD").unwrap().is_none());
        assert_eq!(
            safe_kv_get(&db, "relay_state_ts_device-1234").as_deref(),
            Some("2000")
        );
    }
    fn own_event(id: i64, text: &str) -> serde_json::Value {
        json!({
            "id": id,
            "ts": "2026-09-26T10:00:00.000000+00:00",
            "type": "message",
            "instance": "luna",
            "data": {"from": "luna", "text": text, "mentions": ["nova"]},
        })
    }

    #[test]
    #[serial]
    fn imported_recipients_are_rewritten_into_the_local_namespace() {
        let (_dir, _hcom_dir, _home, _guard) = isolated_test_env();
        let db = HcomDb::open().unwrap();
        let mut event = own_event(1, "hi");
        event["data"]["scope"] = json!("mentions");
        event["data"]["mentions"] = json!(["luna", "nova:MINE", "kira:OTHR", "bigboss"]);
        event["data"]["delivered_to"] = json!(["luna"]);

        assert!(import_remote_events(
            &db,
            "device-1234",
            "ABCD",
            &[event],
            0.0,
            "MINE"
        ));

        let data: Value = db
            .conn()
            .query_row(
                "SELECT data FROM events WHERE type = 'message' ORDER BY id DESC LIMIT 1",
                [],
                |row| row.get::<_, String>(0),
            )
            .map(|s| serde_json::from_str(&s).unwrap())
            .unwrap();
        assert_eq!(
            data["mentions"],
            json!(["luna:ABCD", "nova", "kira:OTHR", "bigboss"])
        );
        assert_eq!(data["delivered_to"], json!(["luna:ABCD"]));
    }

    #[test]
    #[serial]
    fn a_snapshot_starting_above_the_cursor_records_the_skipped_range() {
        let (_dir, _hcom_dir, _home, _guard) = isolated_test_env();
        let db = HcomDb::open().unwrap();
        safe_kv_set(&db, "relay_events_device-1234", Some("100"));

        // We last imported id 100; the peer's snapshot now starts at 180.
        let events = vec![own_event(180, "a"), own_event(190, "b")];
        assert!(import_remote_events(
            &db,
            "device-1234",
            "ABCD",
            &events,
            0.0,
            "MINE"
        ));

        let gaps = crate::relay::backfill::load_gaps(&db, "device-1234");
        assert_eq!(gaps.len(), 1);
        assert_eq!((gaps[0].after, gaps[0].before), (100, 180));
        assert_eq!(gaps[0].short_id, "ABCD");
        assert_eq!(
            safe_kv_get(&db, "relay_events_device-1234").as_deref(),
            Some("190")
        );
    }

    #[test]
    #[serial]
    fn an_overlapping_snapshot_records_no_gap() {
        let (_dir, _hcom_dir, _home, _guard) = isolated_test_env();
        let db = HcomDb::open().unwrap();
        safe_kv_set(&db, "relay_events_device-1234", Some("100"));

        // The retained tail re-carries id 100, so nothing was skipped even
        // though ids 101..=149 belong to events the peer imported from others.
        let events = vec![own_event(100, "seen"), own_event(150, "new")];
        assert!(import_remote_events(
            &db,
            "device-1234",
            "ABCD",
            &events,
            0.0,
            "MINE"
        ));
        assert!(crate::relay::backfill::load_gaps(&db, "device-1234").is_empty());
    }

    #[test]
    #[serial]
    fn a_first_contact_starts_from_the_tail_without_a_gap() {
        let (_dir, _hcom_dir, _home, _guard) = isolated_test_env();
        let db = HcomDb::open().unwrap();

        let events = vec![own_event(5000, "tail")];
        assert!(import_remote_events(
            &db,
            "device-1234",
            "ABCD",
            &events,
            0.0,
            "MINE"
        ));
        assert!(crate::relay::backfill::load_gaps(&db, "device-1234").is_empty());
    }

    #[test]
    #[serial]
    fn an_id_regression_clears_recorded_gaps() {
        let (_dir, _hcom_dir, _home, _guard) = isolated_test_env();
        let db = HcomDb::open().unwrap();
        safe_kv_set(&db, "relay_events_device-1234", Some("100"));
        crate::relay::backfill::record_gap(&db, "device-1234", "ABCD", 40, 90);

        // The peer's database was recreated: its ids restart below our cursor.
        let events = vec![own_event(3, "fresh")];
        import_remote_events(&db, "device-1234", "ABCD", &events, 0.0, "MINE");
        assert!(crate::relay::backfill::load_gaps(&db, "device-1234").is_empty());
    }

    fn apply_snapshot_at(db: &HcomDb, events: Vec<serde_json::Value>, ts_secs: u64) {
        apply_snapshot_with_reset_at(db, events, ts_secs, 0.0);
    }

    fn apply_snapshot_with_reset_at(
        db: &HcomDb,
        events: Vec<serde_json::Value>,
        ts_secs: u64,
        reset_ts: f64,
    ) {
        let topic = "relay-test/device-1234";
        let payload = json!({
            "state": {"short_id": "ABCD", "reset_ts": reset_ts, "instances": {}},
            "events": events
        });
        let bytes = serde_json::to_vec(&payload).unwrap();
        let psk = fixture_psk();
        let envelope =
            crate::relay::crypto::seal(&psk, "relay-test", topic, &bytes, ts_secs).unwrap();
        let mut guard = ReplayGuard::default();
        handle_state_message(
            db,
            "device-1234",
            &envelope,
            "own-device-5678",
            &mut InboundContext {
                psk: &psk,
                relay_id: "relay-test",
                topic,
                replay_guard: &mut guard,
            },
        );
    }

    fn imported_from_peer(db: &HcomDb) -> i64 {
        db.conn()
            .query_row(
                "SELECT COUNT(*) FROM events WHERE json_extract(data, '$._relay.device') = 'device-1234'",
                [],
                |r| r.get(0),
            )
            .unwrap()
    }

    #[test]
    #[serial]
    fn a_same_second_older_snapshot_is_skipped_not_treated_as_a_reset() {
        let (_dir, _hcom_dir, _home, _guard) = isolated_test_env();
        let db = HcomDb::open().unwrap();
        apply_snapshot_at(&db, vec![own_event(10, "a"), own_event(11, "b")], 2000);
        crate::relay::backfill::record_gap(&db, "device-1234", "ABCD", 3, 9);
        assert_eq!(imported_from_peer(&db), 2);

        // An earlier snapshot from the same second arrives late, carrying only id 5.
        apply_snapshot_at(&db, vec![own_event(5, "old")], 2000);

        assert_eq!(imported_from_peer(&db), 2, "imported events must survive");
        assert_eq!(
            safe_kv_get(&db, "relay_events_device-1234").as_deref(),
            Some("11"),
            "the cursor must not be reset"
        );
        assert_eq!(
            crate::relay::backfill::load_gaps(&db, "device-1234").len(),
            1,
            "pending gaps must stay scheduled"
        );
    }

    #[test]
    #[serial]
    fn a_same_second_snapshot_announcing_a_newer_reset_still_resets() {
        let (_dir, _hcom_dir, _home, _guard) = isolated_test_env();
        let db = HcomDb::open().unwrap();
        apply_snapshot_at(&db, vec![own_event(10, "a"), own_event(11, "b")], 2000);
        crate::relay::backfill::record_gap(&db, "device-1234", "ABCD", 3, 9);

        // The peer reset its database within the same second: its snapshot announces the reset
        // and restarts its ids below our cursor. It is a new generation, not a stale snapshot.
        apply_snapshot_with_reset_at(&db, vec![own_event(3, "fresh")], 2000, 1999.5);

        assert_eq!(
            imported_from_peer(&db),
            1,
            "the old generation is dropped and the new one imported"
        );
        assert_eq!(
            safe_kv_get(&db, "relay_events_device-1234").as_deref(),
            Some("3")
        );
        assert!(crate::relay::backfill::load_gaps(&db, "device-1234").is_empty());
    }

    #[test]
    #[serial]
    fn a_later_snapshot_below_the_cursor_still_resets() {
        let (_dir, _hcom_dir, _home, _guard) = isolated_test_env();
        let db = HcomDb::open().unwrap();
        apply_snapshot_at(&db, vec![own_event(10, "a"), own_event(11, "b")], 2000);
        crate::relay::backfill::record_gap(&db, "device-1234", "ABCD", 3, 9);

        // The peer's database was recreated: a later snapshot restarts its ids.
        apply_snapshot_at(&db, vec![own_event(3, "fresh")], 2001);

        assert_eq!(
            imported_from_peer(&db),
            1,
            "the old history is dropped and the new one imported"
        );
        assert_eq!(
            safe_kv_get(&db, "relay_events_device-1234").as_deref(),
            Some("3")
        );
        assert!(crate::relay::backfill::load_gaps(&db, "device-1234").is_empty());
    }

    fn membership_created(db: &HcomDb, thread: &str, member: &str) -> Option<f64> {
        let sub_id = crate::db::subscriptions::thread_membership_sub_id(thread, member);
        db.kv_get(&format!("events_sub:{sub_id}"))
            .unwrap()
            .map(|v| {
                serde_json::from_str::<Value>(&v).unwrap()["created"]
                    .as_f64()
                    .unwrap()
            })
    }

    #[test]
    #[serial]
    fn an_imported_thread_message_refreshes_memberships_but_backfill_does_not() {
        let (_dir, _hcom_dir, _home, _guard) = isolated_test_env();
        let db = HcomDb::open().unwrap();
        // A locally seeded thread with a remote member, aged to near expiry.
        db.add_thread_memberships("ops", Some("luna"), &["nova:ABCD".to_string()]);
        db.conn()
            .execute(
                "UPDATE kv SET value = json_set(value, '$.created', 1.0)
                 WHERE key GLOB 'events_sub:*'",
                [],
            )
            .unwrap();

        let thread_event = |id: i64, ts: f64| {
            json!({
                "id": id,
                "ts": chrono::DateTime::from_timestamp(ts as i64, 0).unwrap().to_rfc3339(),
                "type": "message",
                "instance": "nova",
                "data": {
                    "from": "nova", "text": "still here", "thread": "ops",
                    "scope": "mentions", "delivered_to": ["luna:MINE", "kira:MINE"],
                },
            })
        };
        let now = crate::shared::time::now_epoch_f64().floor();

        // Catch-up backfill shares insert_remote_event; history must not refresh.
        let row = insert_remote_event(
            &db,
            "device-1234",
            "ABCD",
            1,
            &thread_event(1, now - 120.0),
            "MINE",
        )
        .unwrap();
        finish_imported_events(&db, vec![row]);
        assert_eq!(membership_created(&db, "ops", "luna"), Some(1.0));
        assert_eq!(membership_created(&db, "ops", "nova:ABCD"), Some(1.0));

        // A live snapshot import refreshes the sender and recipients to the message time.
        assert!(import_remote_events(
            &db,
            "device-1234",
            "ABCD",
            &[thread_event(2, now - 60.0)],
            0.0,
            "MINE"
        ));
        assert_eq!(membership_created(&db, "ops", "luna"), Some(now - 60.0));
        assert_eq!(
            membership_created(&db, "ops", "nova:ABCD"),
            Some(now - 60.0)
        );
        // Refresh only: a recipient without a membership row gains none.
        assert_eq!(membership_created(&db, "ops", "kira"), None);

        // An older message never moves a membership backwards.
        assert!(import_remote_events(
            &db,
            "device-1234",
            "ABCD",
            &[thread_event(3, now - 3600.0)],
            0.0,
            "MINE"
        ));
        assert_eq!(membership_created(&db, "ops", "luna"), Some(now - 60.0));
    }
}
