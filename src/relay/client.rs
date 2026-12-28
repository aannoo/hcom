//! MQTT client lifecycle — connect, subscribe, LWT, reconnect with backoff.
//!
//! Uses rumqttc v5 blocking Connection polling in a dedicated thread.
//! Manual exponential backoff on connection errors pauses that polling thread
//! so reconnect attempts do not hammer public brokers.

use rumqttc::Packet;
use rumqttc::QoS;
use rumqttc::TlsConfiguration;
use rumqttc::mqttbytes::v5::SubscribeReasonCode;
use rumqttc::{Client, Connection, Event, MqttOptions, PublishOptions};
use rustls::RootCertStore;
use rustls_native_certs::load_native_certs;
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use crate::config::HcomConfig;
use crate::db::HcomDb;
use crate::log;
use serde_json::json;

use super::replay::ReplayGuard;
use super::{
    get_broker_from_config, is_relay_enabled, load_psk, read_device_uuid, set_relay_status,
    state_topic, wildcard_topic,
};

/// Build a TLS config that combines webpki-roots (bundled Mozilla CAs for Android/Termux
/// compatibility) with native system certs (for private broker support).
/// This ensures public brokers work everywhere while preserving user-installed CA support.
pub(super) fn relay_tls_config() -> TlsConfiguration {
    let mut root_store = RootCertStore::empty();

    // Add webpki-roots as the base — fixes Android/Termux where rustls-native-certs fails
    root_store.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());

    // Also add native system certs if available, for private broker support
    let native_certs = load_native_certs();
    for cert in native_certs.certs {
        let _ = root_store.add(cert);
    }
    if !native_certs.errors.is_empty() {
        log::log_warn(
            "relay",
            "relay.native_certs_partial",
            &format!(
                "failed to load {} native cert(s); continuing with bundled roots",
                native_certs.errors.len()
            ),
        );
    }

    TlsConfiguration::Rustls(Arc::new(tls_client_config(root_store)))
}

/// TLS settings for every broker connection, trusting the given roots.
pub(super) fn tls_client_config(roots: rustls::RootCertStore) -> rustls::ClientConfig {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .expect("aws-lc-rs supports rustls' default TLS versions")
        .with_root_certificates(roots)
        .with_no_client_auth()
}

/// Commands sent from the main thread to the relay event loop.
pub enum RelayCommand {
    /// Trigger an immediate push cycle.
    Push,
    /// Shut down gracefully.
    Shutdown,
}

/// Exponential backoff state. Doubles on each error up to max, resets on success.
struct Backoff {
    current: Duration,
    max: Duration,
}

impl Backoff {
    fn new() -> Self {
        Self {
            current: Duration::from_secs(1),
            max: Duration::from_secs(60),
        }
    }

    fn wait_duration(&self) -> Duration {
        self.current
    }

    fn increase(&mut self) {
        self.current = (self.current * 2).min(self.max);
    }

    fn reset(&mut self) {
        self.current = Duration::from_secs(1);
    }
}

/// MQTT relay client. Manages connection, subscriptions, push/pull, and lifecycle.
pub struct MqttRelay {
    client: Client,
    relay_id: String,
    device_uuid: String,
    /// Active sealing key. Guarded by a mutex so future refactors cannot
    /// accidentally make concurrent access compile.
    psk: Mutex<[u8; 32]>,
    /// Replay guard (clock-skew + nonce LRU).
    replay_guard: Mutex<ReplayGuard>,
    /// Channel to receive commands (push, shutdown) from external callers.
    cmd_rx: mpsc::Receiver<RelayCommand>,
    /// Push interval (seconds between automatic push cycles).
    push_interval: Duration,
}

/// Why the broker refused a subscription, if it did.
fn refused_subscription(codes: &[SubscribeReasonCode]) -> Option<String> {
    codes
        .iter()
        .find(|code| !matches!(code, SubscribeReasonCode::Success(_)))
        .map(|code| format!("broker refused the subscription: {code:?}"))
}

impl MqttRelay {
    const INBOUND_PUSH_DEBOUNCE: Duration = Duration::from_millis(150);

    /// If no MQTT event (success or error) arrives within this duration, the
    /// connection is presumed dead and the worker exits. Set to 2x the MQTT
    /// keepalive (30s) to allow for normal idle periods where only PingResp
    /// events flow.
    const LIVENESS_TIMEOUT: Duration = Duration::from_secs(90);

    /// How often the worker advances catch-up backfill for skipped event ranges.
    const BACKFILL_INTERVAL: Duration = Duration::from_secs(2);

    /// Most queued MQTT events handled in one loop iteration.
    const MAX_DRAIN_PER_TICK: u32 = 1024;

    /// Time after which one loop iteration stops draining queued MQTT events,
    /// so the heartbeat, commands and pushes run between them. Well under
    /// HEARTBEAT_STALE_SECS; the first event of an iteration always runs.
    const DRAIN_TIME_BUDGET: Duration = Duration::from_millis(500);

    /// Create and connect the MQTT relay client.
    ///
    /// Returns (MqttRelay, Connection, command_sender). The Connection must be
    /// polled in a loop (its iterator drives the network I/O). The command_sender
    /// lets external code trigger pushes or shutdown.
    pub fn connect(
        config: &HcomConfig,
    ) -> Result<(Self, Connection, mpsc::Sender<RelayCommand>), String> {
        if !is_relay_enabled(config) {
            return Err("relay not configured or disabled".into());
        }

        let (host, port, use_tls) = get_broker_from_config(config).ok_or("no broker configured")?;

        let psk = load_psk(config)?;

        let relay_id = config.relay_id.clone();
        let device_uuid =
            read_device_uuid().ok_or_else(|| "failed to create device_id file".to_string())?;
        let client_id = format!("hcom-{}", super::device_id_prefix(&device_uuid));

        let mut mqttoptions = MqttOptions::new(&client_id, (&host, port));
        mqttoptions.set_keep_alive(30);
        mqttoptions.set_clean_start(true);
        mqttoptions.set_max_packet_size(Some(super::MQTT_MAX_PACKET_BYTES as u32));

        // TLS
        if use_tls {
            mqttoptions.set_transport(rumqttc::Transport::tls_with_config(relay_tls_config()));
        }

        // Auth
        if !config.relay_token.is_empty() {
            mqttoptions.set_credentials("hcom", config.relay_token.clone());
        }

        // An LWT cannot be freshly sealed when the broker emits it. Use an
        // empty retained payload to clear the broker snapshot; peers ignore
        // the unauthenticated payload and fall back to stale-device detection.
        let lwt_topic = state_topic(&relay_id, &device_uuid);
        let lwt = rumqttc::LastWill {
            topic: lwt_topic.clone().into(),
            message: bytes::Bytes::new(),
            qos: QoS::AtLeastOnce,
            retain: true,
            properties: None,
        };
        mqttoptions.set_last_will(lwt);

        // Create client + connection (cap=10 for outgoing message buffer)
        let (client, connection) = Client::builder(mqttoptions).capacity(10).build();

        let (cmd_tx, cmd_rx) = mpsc::channel();

        let relay = MqttRelay {
            client,
            relay_id,
            device_uuid,
            psk: Mutex::new(psk),
            replay_guard: Mutex::new(ReplayGuard::default()),
            cmd_rx,
            push_interval: Duration::from_secs(5),
        };

        log::log_info(
            "relay",
            "relay.connect",
            &format!("connecting to {}:{}", host, port),
        );

        Ok((relay, connection, cmd_tx))
    }

    /// Subscribe to relay topics. Called on initial connect and after every reconnect.
    pub fn subscribe(&self) -> Result<(), String> {
        let topic = wildcard_topic(&self.relay_id);
        self.client
            .subscribe(&topic, QoS::AtLeastOnce)
            .map_err(|e| format!("subscribe failed: {}", e))?;
        log::log_info(
            "relay",
            "relay.subscribe",
            &format!("subscribed to {}", topic),
        );
        Ok(())
    }

    /// Run the main relay event loop. Blocks until shutdown.
    ///
    /// Spawns a throttled thread for the Connection polling and interleaves
    /// MQTT events with commands in the main worker loop.
    /// Uses manual exponential backoff on connection errors.
    pub fn run(self, connection: Connection) {
        // Forward MQTT events from the blocking connection poller to the main
        // loop. Sleeping in this thread after errors throttles rumqttc reconnects
        // while the main worker loop stays responsive and keeps heartbeating.
        let (event_tx, event_rx) = mpsc::channel();

        thread::spawn(move || {
            let mut connection = connection;
            let mut conn_backoff = Backoff::new();
            while let Ok(notification) = connection.recv() {
                let is_error = notification.is_err();
                if event_tx.send(notification).is_err() {
                    break;
                }
                if is_error {
                    thread::sleep(conn_backoff.wait_duration());
                    conn_backoff.increase();
                } else {
                    conn_backoff.reset();
                }
            }
        });

        let mut backoff = Backoff::new();
        let mut backoff_until = Instant::now();
        let mut last_push = Instant::now();
        let mut last_backfill = Instant::now();
        let mut pending_push_at: Option<Instant> = None;
        let mut connected = false;
        // Track last time we received ANY event (success or error) from the
        // connection thread. If this goes stale, the connection thread is dead
        // and we should exit so a fresh worker can spawn.
        let mut last_event_from_conn = Instant::now();
        let mut consecutive_errors: u32 = 0;

        // Heartbeat: write epoch timestamp to KV every ~1s so readers can detect
        // unclean exits (SIGKILL, panic) that leave a stale pidfile behind. Held
        // open across the loop to avoid repeated open() overhead, but reopened
        // on each tick if the previous open failed — otherwise a transient DB
        // open failure at startup would leave the worker forever heartbeat-less,
        // which derive_relay_health would (correctly) report as Starting.
        let mut hb_db: Option<HcomDb> = open_heartbeat_db();
        let mut last_heartbeat: Option<Instant> = None;

        // Initial subscribe
        if let Err(e) = self.subscribe() {
            log::log_warn("relay", "relay.subscribe_err", &e);
        }

        loop {
            if last_heartbeat.is_none_or(|t| t.elapsed() >= Duration::from_secs(1)) {
                if hb_db.is_none() {
                    hb_db = open_heartbeat_db();
                }
                let heartbeat_ok = if let Some(ref mut db) = hb_db {
                    // A reset or schema recovery can atomically replace hcom.db while the
                    // long-lived relay worker still owns this connection.  Without this
                    // check heartbeat writes continue against the unlinked database and
                    // the live worker is reported stale forever.
                    db.reconnect_if_stale();
                    super::write_worker_heartbeat(db)
                } else {
                    false
                };
                if !heartbeat_ok {
                    log::log_warn(
                        "relay",
                        "relay.heartbeat_write_failed",
                        "heartbeat write failed; reopening the database on the next tick",
                    );
                    hb_db = None;
                }
                last_heartbeat = Some(Instant::now());
            }

            // Check for commands (non-blocking, always responsive)
            match self.cmd_rx.try_recv() {
                Ok(RelayCommand::Shutdown) => {
                    log::log_info("relay", "relay.shutdown", "shutdown requested");
                    self.shutdown_graceful(&event_rx, connected);
                    return;
                }
                Ok(RelayCommand::Push) => {
                    // While disconnected the cursor cannot advance, so a push would
                    // only queue duplicate snapshots; ConnAck pushes on reconnect.
                    if connected {
                        self.do_push_cycle();
                        last_push = Instant::now();
                        pending_push_at = None;
                    }
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    log::log_info("relay", "relay.shutdown", "command channel closed");
                    self.shutdown_graceful(&event_rx, connected);
                    return;
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }

            // Periodic push
            if connected && last_push.elapsed() >= self.push_interval {
                self.do_push_cycle();
                last_push = Instant::now();
                pending_push_at = None;
            }

            if connected && pending_push_at.is_some_and(|deadline| Instant::now() >= deadline) {
                self.do_push_cycle();
                last_push = Instant::now();
                pending_push_at = None;
            }

            // Catch-up backfill runs here, never in the inbound handler: its
            // answers arrive through that handler.
            if connected && last_backfill.elapsed() >= Self::BACKFILL_INTERVAL {
                self.do_backfill_cycle();
                last_backfill = Instant::now();
            }

            // During backoff, skip event processing and just sleep.
            // Reset liveness timer so intentional backoff periods don't trigger
            // false alarms — the connection thread may be queuing errors that
            // we'll drain after backoff expires.
            if Instant::now() < backoff_until {
                last_event_from_conn = Instant::now();
                thread::sleep(Duration::from_millis(100));
                continue;
            }

            // Liveness check: if no event (success or error) from the connection
            // thread for well beyond the keepalive interval, the thread is stuck
            // or dead but hasn't closed the channel. Exit so a fresh worker spawns.
            // Only checked outside backoff — during backoff, events queue in the
            // channel and last_event_from_conn is held fresh above.
            if last_event_from_conn.elapsed() > Self::LIVENESS_TIMEOUT {
                log::log_warn(
                    "relay",
                    "relay.liveness_timeout",
                    &format!(
                        "no MQTT events for {}s, connection presumed dead — exiting",
                        last_event_from_conn.elapsed().as_secs()
                    ),
                );
                if let Ok(db) = HcomDb::open() {
                    set_relay_status(&db, "error", Some("liveness timeout"), true);
                }
                // The network is dead; do not enqueue shutdown traffic.
                return;
            }

            // Drain queued MQTT events (up to a cap), then poll once with
            // timeout. This prevents stale error backlogs from burying a
            // ConnAck behind hours of one-error-per-backoff processing,
            // while capping per-tick work so cmd_rx and push timers stay
            // responsive under sustained inbound traffic. The cap is in time
            // as well as count: applying one inbound snapshot can take a
            // second on slow storage, and a peer replaying its history queues
            // hundreds, which would hold off the heartbeat for minutes.
            let mut drained = false;
            let mut channel_disconnected = false;
            let mut trigger_push = false;
            let mut drain_count: u32 = 0;
            let drain_started = Instant::now();

            // Phase 1: drain queued events without blocking (bounded)
            while drain_count < Self::MAX_DRAIN_PER_TICK
                && (drain_count == 0 || drain_started.elapsed() < Self::DRAIN_TIME_BUDGET)
            {
                match event_rx.try_recv() {
                    Ok(Ok(event)) => {
                        drain_count += 1;
                        drained = true;
                        backoff.reset();
                        last_event_from_conn = Instant::now();
                        consecutive_errors = 0;
                        if self.handle_event(event, &mut connected) {
                            trigger_push = true;
                        }
                    }
                    Ok(Err(conn_err)) => {
                        drain_count += 1;
                        drained = true;
                        last_event_from_conn = Instant::now();
                        consecutive_errors += 1;
                        let err_msg = conn_err.to_string();

                        // Log first error, then every 10th
                        if connected
                            || consecutive_errors <= 1
                            || consecutive_errors.is_multiple_of(10)
                        {
                            log::log_warn(
                                "relay",
                                "relay.disconnected",
                                &format!("{} (consecutive={})", err_msg, consecutive_errors),
                            );
                        }

                        // First error of a streak also covers a worker that never
                        // connected (bad password, unreachable broker).
                        if connected || consecutive_errors == 1 {
                            connected = false;
                            if let Ok(db) = HcomDb::open() {
                                set_relay_status(&db, "error", Some(&err_msg), true);
                            }
                        }
                    }
                    Err(mpsc::TryRecvError::Empty) => {
                        // Queue fully drained — safe to apply backoff if needed.
                        break;
                    }
                    Err(mpsc::TryRecvError::Disconnected) => {
                        channel_disconnected = true;
                        break;
                    }
                }
            }
            if channel_disconnected {
                log::log_info("relay", "relay.shutdown", "connection thread ended");
                self.shutdown_graceful(&event_rx, connected);
                return;
            }

            // Apply backoff whenever the latest observed state is an error.
            // The connection thread also throttles actual reconnect polling;
            // this sleep prevents the main loop from hot-draining error bursts.
            if drained && consecutive_errors > 0 {
                backoff_until = Instant::now() + backoff.wait_duration();
                backoff.increase();
            }

            if trigger_push {
                let next_push = last_push + Self::INBOUND_PUSH_DEBOUNCE;
                pending_push_at =
                    Some(pending_push_at.map_or(next_push, |existing| existing.min(next_push)));
            }

            // Phase 2: if nothing was drained, do one blocking poll
            if !drained {
                match event_rx.recv_timeout(Duration::from_millis(100)) {
                    Ok(Ok(event)) => {
                        backoff.reset();
                        last_event_from_conn = Instant::now();
                        consecutive_errors = 0;
                        if self.handle_event(event, &mut connected) {
                            let next_push = last_push + Self::INBOUND_PUSH_DEBOUNCE;
                            pending_push_at = Some(
                                pending_push_at
                                    .map_or(next_push, |existing| existing.min(next_push)),
                            );
                        }
                    }
                    Ok(Err(conn_err)) => {
                        last_event_from_conn = Instant::now();
                        consecutive_errors += 1;
                        let err_msg = conn_err.to_string();

                        if connected
                            || consecutive_errors <= 1
                            || consecutive_errors.is_multiple_of(10)
                        {
                            log::log_warn(
                                "relay",
                                "relay.disconnected",
                                &format!("{} (consecutive={})", err_msg, consecutive_errors),
                            );
                        }

                        // First error of a streak also covers a worker that never
                        // connected (bad password, unreachable broker).
                        if connected || consecutive_errors == 1 {
                            connected = false;
                            if let Ok(db) = HcomDb::open() {
                                set_relay_status(&db, "error", Some(&err_msg), true);
                            }
                        }
                        backoff_until = Instant::now() + backoff.wait_duration();
                        backoff.increase();
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        // No events — loop back to check commands and push timer
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => {
                        log::log_info("relay", "relay.shutdown", "connection thread ended");
                        self.shutdown_graceful(&event_rx, connected);
                        return;
                    }
                }
            }
        }
    }

    /// Handle a single MQTT event.
    fn handle_event(&self, event: Event, connected: &mut bool) -> bool {
        match event {
            Event::Incoming(incoming) => match incoming {
                Packet::ConnAck(connack) => {
                    *connected = true;
                    log::log_info("relay", "relay.connected", "MQTT connected");
                    if let Ok(db) = HcomDb::open() {
                        set_relay_status(&db, "ok", None, true);
                        // The broker refuses anything over its own limit, so a
                        // publish must fit it as well as every peer's.
                        let broker_max = connack
                            .properties
                            .and_then(|p| p.max_packet_size)
                            .map(|n| n.to_string());
                        super::safe_kv_set(
                            &db,
                            super::BROKER_MAX_PACKET_KEY,
                            broker_max.as_deref(),
                        );
                    }
                    // Re-subscribe after reconnect
                    if let Err(e) = self.subscribe() {
                        log::log_warn("relay", "relay.subscribe_err", &e);
                    }
                    // Push immediately on connect to sync state
                    self.do_push_cycle();
                    false
                }
                Packet::Publish(publish) => {
                    // A broker-delivered publish is positive proof that this MQTT session
                    // is live.  Reassert the state here as well as on ConnAck so a
                    // transient/local state loss cannot leave periodic outbound sync
                    // disabled while inbound sync continues normally.
                    if !*connected {
                        log::log_info(
                            "relay",
                            "relay.inbound_reconnected",
                            "inbound MQTT traffic re-established connected state",
                        );
                        *connected = true;
                    }
                    let topic = String::from_utf8_lossy(&publish.topic).to_string();
                    let payload = publish.payload.to_vec();
                    self.handle_incoming_message(&topic, &payload)
                }
                Packet::Disconnect(_) => {
                    *connected = false;
                    log::log_info("relay", "relay.disconnected", "server disconnect");
                    false
                }
                Packet::SubAck(suback) => {
                    // Refused: still connected and pushing, but peers' updates
                    // never arrive.
                    if let Some(refused) = refused_subscription(&suback.return_codes) {
                        log::log_warn("relay", "relay.subscribe_refused", &refused);
                    }
                    false
                }
                _ => false, // PingResp, PubAck — ignore
            },
            Event::Outgoing(_) | Event::Auth(_) => false, // Outgoing/enhanced-auth events — ignore
        }
    }

    /// Handle an incoming MQTT publish message.
    ///
    /// Topic layout: `{relay_id}/{device_uuid}` for state snapshots and
    /// `{relay_id}/control` for control events. Empty state payloads may be an
    /// ungraceful LWT, but are ignored because they are unauthenticated.
    fn handle_incoming_message(&self, topic: &str, payload: &[u8]) -> bool {
        let prefix = format!("{}/", self.relay_id);
        if !topic.starts_with(&prefix) {
            return false; // Not our relay group
        }
        let suffix = &topic[prefix.len()..];
        if !is_device_topic_suffix(suffix) {
            // Once per process and without the text: anyone on the broker can
            // publish these, and they must not be able to fill the log.
            static WARNED: std::sync::Once = std::sync::Once::new();
            WARNED.call_once(|| {
                log::log_warn(
                    "relay",
                    "relay.topic_ignored",
                    "ignored a message on a topic that names no device",
                );
            });
            return false;
        }

        let db = match HcomDb::open() {
            Ok(db) => db,
            Err(e) => {
                log::log_error("relay", "relay.db_err", &format!("{}", e));
                return false;
            }
        };

        if payload.is_empty() {
            if suffix != "control" {
                ignore_unauthenticated_empty_state(&db, suffix);
            }
            return false;
        }

        let psk = match self.psk.lock() {
            Ok(guard) => {
                let psk = *guard;
                drop(guard);
                psk
            }
            Err(e) => {
                log::log_error("relay", "relay.psk_lock_err", &format!("{}", e));
                return false;
            }
        };
        let mut guard = match self.replay_guard.lock() {
            Ok(guard) => guard,
            Err(e) => {
                log::log_error("relay", "relay.replay_lock_err", &format!("{}", e));
                return false;
            }
        };

        let mut ctx = super::pull::InboundContext {
            psk: &psk,
            relay_id: &self.relay_id,
            topic,
            replay_guard: &mut guard,
        };

        if suffix == "control" {
            super::pull::handle_control_message(&db, payload, &self.device_uuid, &mut ctx)
        } else {
            // State message from a remote device
            let device_id = suffix;
            if device_id == self.device_uuid {
                return false; // Ignore own messages
            }
            // MQTT RETAIN is delivery metadata, not authenticated state
            // freshness. State ordering comes from the sealed timestamp.
            super::pull::handle_state_message(&db, device_id, payload, &self.device_uuid, &mut ctx)
        }
    }

    /// Re-read the active PSK from disk. This is a best-effort escape hatch for
    /// same-namespace config changes; full relay resets still restart the worker.
    fn reload_psk_if_changed(&self) {
        let cfg = HcomConfig::load(None);
        if let Ok(new) = load_psk(&cfg) {
            let mut psk = match self.psk.lock() {
                Ok(psk) => psk,
                Err(e) => {
                    log::log_error("relay", "relay.psk_lock_err", &format!("{}", e));
                    return;
                }
            };
            if new != *psk {
                log::log_info(
                    "relay",
                    "relay.psk_reload",
                    &format!(
                        "active key reloaded to fingerprint={}",
                        super::crypto::fingerprint(&new)
                    ),
                );
                *psk = new;
            }
        }
    }

    /// Execute a push cycle: build state + events, publish to MQTT.
    fn do_push_cycle(&self) {
        let db = match HcomDb::open() {
            Ok(db) => db,
            Err(e) => {
                log::log_error("relay", "relay.db_err", &format!("{}", e));
                return;
            }
        };

        self.reload_psk_if_changed();
        let psk = match self.psk.lock() {
            Ok(psk) => *psk,
            Err(e) => {
                log::log_error("relay", "relay.psk_lock_err", &format!("{}", e));
                return;
            }
        };

        // Drain loop with 10s budget
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            match super::push::push(
                &db,
                &self.client,
                &self.relay_id,
                &self.device_uuid,
                &psk,
                true,
            ) {
                Ok((true, has_more)) => {
                    log_push_recovery();
                    if has_more && Instant::now() < deadline {
                        continue; // More events to drain
                    }
                    break;
                }
                Ok((false, _)) => break,
                Err(e) => {
                    log_push_failure(&e);
                    if let Ok(db) = HcomDb::open() {
                        set_relay_status(&db, "error", Some(&e), true);
                    }
                    break;
                }
            }
        }
    }

    /// Advance catch-up backfill for skipped event ranges (see relay::backfill).
    fn do_backfill_cycle(&self) {
        let db = match HcomDb::open() {
            Ok(db) => db,
            Err(e) => {
                log::log_error("relay", "relay.db_err", &format!("{}", e));
                return;
            }
        };
        if super::backfill::devices_with_gaps(&db).is_empty() {
            return;
        }
        let config = HcomConfig::load(None);
        let own_short_id = super::device_short_id_for_db(&db, &self.device_uuid);
        let now = crate::shared::time::now_epoch_f64();
        let summary =
            super::backfill::tick(&db, &own_short_id, now, &mut |short, request_id, params| {
                let Some((topic, payload)) = super::control::build_rpc_control_payload(
                    &db,
                    &config,
                    super::control::rpc_action::EVENTS,
                    short,
                    request_id,
                    params,
                ) else {
                    return false;
                };
                // try_publish never blocks the worker loop on a full request queue.
                self.client
                    .try_publish(topic, payload, PublishOptions::at_least_once())
                    .is_ok()
            });
        if summary.requests_sent > 0 || summary.events_imported > 0 || summary.gaps_abandoned > 0 {
            log::log_with_fields(
                "INFO",
                "relay",
                "relay.backfill_tick",
                "",
                &[
                    ("requests", &summary.requests_sent.to_string()),
                    ("imported", &summary.events_imported.to_string()),
                    ("closed", &summary.gaps_closed.to_string()),
                    ("abandoned", &summary.gaps_abandoned.to_string()),
                ],
            );
        }
    }

    /// Graceful shutdown: publish an authenticated retained tombstone, wait for
    /// PUBACK, then disconnect.
    fn shutdown_graceful(
        &self,
        event_rx: &mpsc::Receiver<Result<Event, rumqttc::ConnectionError>>,
        connected: bool,
    ) {
        let topic = state_topic(&self.relay_id, &self.device_uuid);
        log::log_info(
            "relay",
            "relay.shutdown_graceful",
            "publishing authenticated state tombstone",
        );

        let tombstone = self
            .psk
            .lock()
            .map_err(|e| format!("PSK lock poisoned: {e}"))
            .and_then(|psk| seal_state_tombstone(&psk, &self.relay_id, &topic));

        let publish_result = tombstone.and_then(|payload| {
            if !connected {
                return Err("MQTT connection is not live".to_string());
            }
            self.client
                .try_publish(&topic, payload, PublishOptions::at_least_once().retained())
                .map_err(|e| e.to_string())
        });
        if let Err(e) = publish_result {
            log::log_warn("relay", "relay.shutdown_publish_err", &e);
        } else {
            // Wait for PUBACK (up to 5s) by draining the event channel
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline {
                match event_rx.recv_timeout(Duration::from_millis(100)) {
                    Ok(Ok(Event::Incoming(Packet::PubAck(_)))) => break,
                    Ok(Err(_)) => break, // Connection error
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    _ => continue, // Other events or timeout — keep waiting
                }
            }
        }

        if let Err(e) = self.client.try_disconnect() {
            log::log_warn("relay", "relay.disconnect_err", &format!("{}", e));
        }

        // Update status in DB
        if let Ok(db) = HcomDb::open() {
            set_relay_status(&db, "disconnected", None, true);
        }
    }

    /// Get relay_id.
    pub fn relay_id(&self) -> &str {
        &self.relay_id
    }

    /// Get device_uuid.
    pub fn device_uuid(&self) -> &str {
        &self.device_uuid
    }
}

/// Whether the last topic level can be a device id (or `control`). Ids are
/// UUIDs; the topic is not authenticated, so nothing else gets further.
fn is_device_topic_suffix(suffix: &str) -> bool {
    (1..=64).contains(&suffix.len())
        && suffix
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn ignore_unauthenticated_empty_state(_db: &HcomDb, device_id: &str) {
    log::log_warn(
        "relay",
        "relay.empty_state_ignored",
        &format!(
            "ignored unauthenticated empty retained payload for device={}",
            super::device_id_prefix(device_id)
        ),
    );
}

fn seal_state_tombstone(psk: &[u8; 32], relay_id: &str, topic: &str) -> Result<Vec<u8>, String> {
    let payload = serde_json::to_vec(&json!({
        "state": serde_json::Value::Null,
        "events": [],
    }))
    .map_err(|e| format!("failed to serialize state tombstone: {e}"))?;
    let ts_secs = crate::shared::time::now_epoch_f64() as u64;
    super::crypto::seal(psk, relay_id, topic, &payload, ts_secs)
        .map_err(|e| format!("failed to seal state tombstone: {e}"))
}

/// Tracks PUBACK or connection error for an ephemeral publish.
#[derive(Default)]
struct PubResult {
    acked: bool,
    errored: bool,
}

/// Ephemeral MQTT client for one-shot publishes (CLI callers like stop/kill).
/// Wraps a rumqttc Client with PUBACK tracking so callers can wait for
/// delivery confirmation instead of blindly sleeping.
pub struct EphemeralClient {
    client: Client,
    /// Signaled on PubAck (acked=true) or connection error (errored=true).
    pub_result: Arc<(Mutex<PubResult>, Condvar)>,
}

impl EphemeralClient {
    /// Publish a message and wait for PUBACK (up to `timeout`).
    /// Returns true if the broker acknowledged delivery within the timeout.
    /// Returns false immediately on connection error (no 5s wait).
    pub fn publish_and_wait(
        &self,
        topic: &str,
        qos: QoS,
        retain: bool,
        payload: Vec<u8>,
        timeout: Duration,
    ) -> bool {
        if self
            .client
            .publish(topic, payload, PublishOptions::new(qos).retain(retain))
            .is_err()
        {
            return false;
        }

        let (lock, cvar) = &*self.pub_result;
        let guard = match lock.lock() {
            Ok(g) => g,
            Err(_) => return false,
        };

        // Exit wait on either ack or error
        let (result, _) = cvar
            .wait_timeout_while(guard, timeout, |r| !r.acked && !r.errored)
            .ok()
            .unzip();

        result.map(|r| r.acked).unwrap_or(false)
    }

    /// Get a reference to the underlying rumqttc Client.
    pub fn client_ref(&self) -> &Client {
        &self.client
    }

    /// Disconnect the ephemeral client.
    pub fn disconnect(self) {
        let _ = self.client.disconnect();
    }
}

/// Create an ephemeral MQTT client for one-shot publishes (CLI callers like stop/kill).
/// Connects, waits for CONNACK (up to 5s), disconnects on failure. Returns None on failure.
/// The returned EphemeralClient tracks PUBACK so callers can wait for delivery confirmation.
pub fn create_ephemeral_client(config: &HcomConfig) -> Option<EphemeralClient> {
    let (host, port, use_tls) = super::get_broker_from_config(config)?;
    // Unique on a public broker: a second client with the same ID disconnects
    // the first, and process IDs repeat across machines.
    let client_id = format!("hcom-ephemeral-{}", uuid::Uuid::new_v4());
    let mut mqttoptions = MqttOptions::new(&client_id, (&host, port));
    mqttoptions.set_keep_alive(10);
    mqttoptions.set_clean_start(true);

    if use_tls {
        mqttoptions.set_transport(rumqttc::Transport::tls_with_config(relay_tls_config()));
    }

    if !config.relay_token.is_empty() {
        mqttoptions.set_credentials("hcom", config.relay_token.clone());
    }

    let (client, connection) = Client::builder(mqttoptions).capacity(10).build();

    // Shared state for CONNACK wait
    let connected = Arc::new((Mutex::new(false), Condvar::new()));
    let connected_clone = connected.clone();

    // Shared state for PUBACK tracking (single-shot: any PubAck means our publish was confirmed)
    let pub_result = Arc::new((Mutex::new(PubResult::default()), Condvar::new()));
    let pub_result_clone = pub_result.clone();

    // Spawn a background thread to drive the connection event loop.
    thread::spawn(move || {
        let mut connection = connection;
        for event in connection.iter() {
            match &event {
                Ok(Event::Incoming(Packet::ConnAck(_))) => {
                    let (lock, cvar) = &*connected_clone;
                    if let Ok(mut flag) = lock.lock() {
                        *flag = true;
                        cvar.notify_one();
                    }
                }
                Ok(Event::Incoming(Packet::PubAck(_))) => {
                    let (lock, cvar) = &*pub_result_clone;
                    if let Ok(mut r) = lock.lock() {
                        r.acked = true;
                        cvar.notify_one();
                    }
                }
                Err(_) => {
                    // Signal failure so waiters don't block forever.
                    // Must hold mutex when notifying to avoid lost-wakeup race.
                    // Leave flag=false so waiter knows connection failed.
                    let (lock, cvar) = &*connected_clone;
                    if let Ok(_g) = lock.lock() {
                        cvar.notify_one();
                    }
                    let (lock, cvar) = &*pub_result_clone;
                    if let Ok(mut r) = lock.lock() {
                        r.errored = true;
                        cvar.notify_one();
                    }
                    break;
                }
                _ => {}
            }
        }
    });

    // Wait for CONNACK with 5s timeout
    let (lock, cvar) = &*connected;
    let guard = lock.lock().ok()?;
    let (flag, _) = cvar.wait_timeout(guard, Duration::from_secs(5)).ok()?;

    if !*flag {
        let _ = client.disconnect();
        return None;
    }

    Some(EphemeralClient { client, pub_result })
}

/// Publish an authenticated retained tombstone to clear device state and
/// disconnect an ephemeral client. Literal empty MQTT payloads are ignored.
pub fn clear_retained_state(config: &HcomConfig) -> bool {
    if config.relay_id.is_empty() {
        return false;
    }
    let relay_id = &config.relay_id;

    let device_uuid = match read_device_uuid() {
        Some(uuid) => uuid,
        None => return false,
    };
    let topic = state_topic(relay_id, &device_uuid);
    let psk = match load_psk(config) {
        Ok(psk) => psk,
        Err(_) => return false,
    };
    let sealed = match seal_state_tombstone(&psk, relay_id, &topic) {
        Ok(sealed) => sealed,
        Err(_) => return false,
    };

    let client = match create_ephemeral_client(config) {
        Some(c) => c,
        None => return false,
    };

    let result = client.publish_and_wait(
        &topic,
        QoS::AtLeastOnce,
        true,
        sealed,
        Duration::from_secs(5),
    );

    client.disconnect();
    result
}

/// Consecutive failed pushes and when the streak was last logged. A failure
/// repeats on every push interval, so it is logged when it starts and then at
/// most once a minute, and recovery reports how long it lasted.
static PUSH_FAILURES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static PUSH_FAILURE_LOGGED_AT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
const PUSH_FAILURE_LOG_INTERVAL_SECS: u64 = 60;

/// Heartbeat-only connection: it commits one kv row a second and never a
/// message or cursor, so it skips the per-commit WAL fsync (`synchronous=NORMAL`).
/// A power loss can only roll the heartbeat back to an older value.
fn open_heartbeat_db() -> Option<HcomDb> {
    let mut db = HcomDb::open().ok()?;
    db.relax_commit_sync();
    Some(db)
}

fn log_push_failure(error: &str) {
    use std::sync::atomic::Ordering;
    let failures = PUSH_FAILURES.fetch_add(1, Ordering::Relaxed) + 1;
    let now = crate::shared::time::now_epoch_i64().max(0) as u64;
    let logged_at = PUSH_FAILURE_LOGGED_AT.load(Ordering::Relaxed);
    if failures == 1 || now.saturating_sub(logged_at) >= PUSH_FAILURE_LOG_INTERVAL_SECS {
        PUSH_FAILURE_LOGGED_AT.store(now, Ordering::Relaxed);
        log::log_warn(
            "relay",
            "relay.push_err",
            &format!("{error} (consecutive_failures={failures})"),
        );
    }
}

fn log_push_recovery() {
    use std::sync::atomic::Ordering;
    let failures = PUSH_FAILURES.swap(0, Ordering::Relaxed);
    if failures > 0 {
        log::log_info(
            "relay",
            "relay.push_recovered",
            &format!("after {failures} failed pushes"),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hooks::test_helpers::isolated_test_env;
    use serial_test::serial;

    #[test]
    #[serial]
    fn test_ignore_unauthenticated_empty_state_does_not_delete_peer_instances() {
        let (_dir, _hcom_dir, _home, _guard) = isolated_test_env();
        let db = HcomDb::open().unwrap();
        db.conn()
            .execute(
                "INSERT INTO instances (name, origin_device_id, created_at) VALUES (?1, ?2, ?3)",
                rusqlite::params!["luna:ABCD", "device-1234", 1.0],
            )
            .unwrap();

        ignore_unauthenticated_empty_state(&db, "device-1234");

        assert!(db.get_instance_full("luna:ABCD").unwrap().is_some());
    }

    #[test]
    fn device_topic_suffix_accepts_ids_and_rejects_everything_else() {
        for ok in [
            "0b0ff0b4-9c0e-4f43-a4c5-6d0a8d1b2c3d",
            "device-1234",
            "control",
        ] {
            assert!(is_device_topic_suffix(ok), "{ok}");
        }
        let long = "a".repeat(65);
        for bad in ["", long.as_str(), "1234567\u{e9}9", "a/b", "a b", "a\n"] {
            assert!(!is_device_topic_suffix(bad), "{bad:?}");
        }
    }

    #[test]
    fn test_state_tombstone_is_authenticated_null_state() {
        let psk = [0x42; 32];
        let relay_id = "relay-test";
        let topic = "relay-test/device-1234";
        let sealed = seal_state_tombstone(&psk, relay_id, topic).unwrap();
        let plaintext = crate::relay::crypto::open(&psk, relay_id, topic, &sealed).unwrap();
        let payload: serde_json::Value = serde_json::from_slice(&plaintext).unwrap();

        assert!(payload["state"].is_null());
        assert_eq!(payload["events"], json!([]));
    }

    #[test]
    #[serial]
    fn shutdown_does_not_block_on_a_full_outgoing_queue() {
        let (_dir, _hcom_dir, _home, _guard) = isolated_test_env();
        let options = MqttOptions::new("shutdown-test", ("127.0.0.1", 1883));
        let (client, connection) = Client::builder(options).capacity(1).build();
        client
            .try_publish(
                "shutdown-test/device-a",
                "queued",
                PublishOptions::at_least_once().retained(),
            )
            .unwrap();
        let (_cmd_tx, cmd_rx) = mpsc::channel();
        let (_event_tx, event_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let handle = thread::spawn(move || {
            // Hold the unpolled receiver open: a blocking send would wait forever.
            let _connection = connection;
            let relay = MqttRelay {
                client,
                relay_id: "shutdown-test".to_string(),
                device_uuid: "device-a".to_string(),
                psk: Mutex::new([0x42; 32]),
                replay_guard: Mutex::new(ReplayGuard::default()),
                cmd_rx,
                push_interval: Duration::from_secs(5),
            };
            relay.shutdown_graceful(&event_rx, true);
            done_tx.send(()).unwrap();
        });
        done_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("shutdown blocked on the full MQTT queue");
        handle.join().unwrap();
    }

    #[test]
    fn only_a_refused_subscription_is_reported() {
        assert_eq!(
            refused_subscription(&[SubscribeReasonCode::Success(QoS::AtLeastOnce)]),
            None
        );
        assert!(
            refused_subscription(&[SubscribeReasonCode::QuotaExceeded])
                .unwrap()
                .contains("QuotaExceeded")
        );
    }

    #[test]
    fn inbound_publish_reasserts_connected_state() {
        let options = MqttOptions::new("relay-unit-test", ("127.0.0.1", 1883));
        let (client, _connection) = Client::builder(options).capacity(10).build();
        let (_cmd_tx, cmd_rx) = mpsc::channel();
        let relay = MqttRelay {
            client,
            relay_id: "expected-relay".to_string(),
            device_uuid: "device-a".to_string(),
            psk: Mutex::new([0x42; 32]),
            replay_guard: Mutex::new(ReplayGuard::default()),
            cmd_rx,
            push_interval: Duration::from_secs(5),
        };
        let publish =
            rumqttc::Publish::new("other-relay/device-b", QoS::AtMostOnce, Vec::new(), None);
        let mut connected = false;

        assert!(!relay.handle_event(Event::Incoming(Packet::Publish(publish)), &mut connected));
        assert!(
            connected,
            "broker-delivered traffic proves the session is live"
        );
    }
}
