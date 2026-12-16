//! A supervised `MQTT` client task: connect, keep alive, resubscribe and
//! republish unacked publishes across reconnects; [`Handle`] is the caller side.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpStream;
use tokio::sync::mpsc::error::TrySendError;
use tokio::sync::{mpsc, oneshot};
use tokio::time::{Instant, sleep, sleep_until, timeout};

use crate::mqtt::packet::{self, Connect, LastWill, Packet, Publish, QoS, Subscribe, Subscription};

/// Publish queue depth: bounded so an unreachable broker stalls no caller.
const PUBLISH_QUEUE: usize = 1024;
const MESSAGES_QUEUE: usize = 64;
const EVENTS_QUEUE: usize = 64;
const READ_CHUNK: usize = 8192;
const BACKOFF_INITIAL: Duration = Duration::from_secs(1);
const BACKOFF_MAX: Duration = Duration::from_mins(1);
const STABLE_CONNECTION: Duration = Duration::from_mins(1);
const PUBACK_RETRANSMIT: Duration = Duration::from_secs(10);
const WRITE_TIMEOUT: Duration = Duration::from_secs(2);
const STOP_DEADLINE: Duration = Duration::from_secs(2);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PublishResult {
    Queued,
    /// The queue was full, so this newest message was discarded.
    Dropped,
    /// The client task has ended.
    Closed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InboundMessage {
    pub topic: String,
    pub payload: Vec<u8>,
    pub retain: bool,
}

/// Connection state events; dropped while the receiver lags the queue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClientEvent {
    Connected,
    Disconnected {
        reason: String,
    },
    /// The broker refused the `CONNACK`; the code is the return byte.
    ConnectRefused {
        return_code: u8,
    },
    /// A `SUBACK` refused one subscription with `0x80`.
    SubscriptionRefused {
        topic: String,
    },
}

#[derive(Clone)]
pub struct Settings {
    pub broker_addr: String,
    pub client_id: String,
    pub keepalive_secs: u16,
    pub username: Option<String>,
    pub password: Option<String>,
    pub last_will: Option<LastWill>,
    pub subscriptions: Vec<Subscription>,
    pub max_packet_len: usize,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            broker_addr: "127.0.0.1:1883".to_string(),
            client_id: "corvette".to_string(),
            keepalive_secs: 30,
            username: None,
            password: None,
            last_will: None,
            subscriptions: Vec::new(),
            max_packet_len: 1024 * 1024,
        }
    }
}

/// Hand-written so the password never reaches a format string.
impl fmt::Debug for Settings {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Settings")
            .field("broker_addr", &self.broker_addr)
            .field("client_id", &self.client_id)
            .field("keepalive_secs", &self.keepalive_secs)
            .field("username", &self.username)
            .field(
                "password",
                if self.password.is_some() {
                    &"<redacted>"
                } else {
                    &"<none>"
                },
            )
            .field(
                "last_will",
                &self.last_will.as_ref().map(|will| &will.topic),
            )
            .field("subscriptions", &self.subscriptions)
            .field("max_packet_len", &self.max_packet_len)
            .finish()
    }
}

#[derive(Clone, Debug)]
pub struct Handle {
    publish_tx: mpsc::Sender<QueuedPublish>,
    control_tx: mpsc::Sender<Control>,
    dropped: Arc<AtomicU64>,
}

impl Handle {
    /// Queues without blocking; when full the newest message is discarded.
    #[must_use]
    pub fn publish(&self, topic: &str, payload: Vec<u8>, qos: QoS, retain: bool) -> PublishResult {
        let queued = QueuedPublish {
            topic: topic.to_string(),
            payload,
            qos,
            retain,
        };
        match self.publish_tx.try_send(queued) {
            Ok(()) => PublishResult::Queued,
            Err(TrySendError::Full(_)) => {
                self.dropped.fetch_add(1, Ordering::Relaxed);
                PublishResult::Dropped
            }
            Err(TrySendError::Closed(_)) => PublishResult::Closed,
        }
    }

    #[must_use]
    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    /// Flushes queued publishes, sends `DISCONNECT` and ends the task within 2 s.
    pub async fn stop(&self) {
        let _deadline_hit = timeout(STOP_DEADLINE, self.queue_stop()).await;
    }

    async fn queue_stop(&self) {
        let (ack_tx, ack_rx) = oneshot::channel();
        if self.control_tx.send(Control::Stop(ack_tx)).await.is_err() {
            return;
        }
        let _late_ack = ack_rx.await;
    }
}

#[derive(Debug)]
pub struct Client {
    pub handle: Handle,
    /// Subscribed-topic publishes; slow readers apply read backpressure.
    pub messages: mpsc::Receiver<InboundMessage>,
    pub events: mpsc::Receiver<ClientEvent>,
}

impl Client {
    /// Starts the supervised connection task and hands back its caller side.
    ///
    /// # Panics
    /// Panics when called outside a Tokio runtime, as every `tokio::spawn` does.
    #[must_use]
    pub fn connect(settings: Settings) -> Self {
        Self::start_with_jitter(settings, system_seed)
    }

    fn start_with_jitter(settings: Settings, jitter_seed: fn() -> u64) -> Self {
        let (publish_tx, publish_rx) = mpsc::channel(PUBLISH_QUEUE);
        let (control_tx, control_rx) = mpsc::channel(1);
        let (messages_tx, messages) = mpsc::channel(MESSAGES_QUEUE);
        let (events_tx, events) = mpsc::channel(EVENTS_QUEUE);
        let dropped = Arc::new(AtomicU64::new(0));
        let sinks = Sinks {
            messages: messages_tx,
            events: events_tx,
            dropped: Arc::clone(&dropped),
        };
        tokio::spawn(run(settings, publish_rx, control_rx, sinks, jitter_seed));
        Self {
            handle: Handle {
                publish_tx,
                control_tx,
                dropped,
            },
            messages,
            events,
        }
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        let (ack_tx, _nobody_waits) = oneshot::channel();
        let _stop_sent = self.handle.control_tx.try_send(Control::Stop(ack_tx));
    }
}

#[derive(Clone, Debug)]
struct QueuedPublish {
    topic: String,
    payload: Vec<u8>,
    qos: QoS,
    retain: bool,
}

enum Control {
    Stop(oneshot::Sender<()>),
}

#[derive(Clone)]
struct Sinks {
    messages: mpsc::Sender<InboundMessage>,
    events: mpsc::Sender<ClientEvent>,
    dropped: Arc<AtomicU64>,
}

enum SessionEnd {
    Stopped,
    Lost { reason: String },
    Refused { return_code: u8 },
}

#[derive(Debug)]
struct Inflight {
    publish: QueuedPublish,
    packet_id: u16,
    sent_at: Instant,
    dup_sent: bool,
}

async fn run(
    settings: Settings,
    mut publish_rx: mpsc::Receiver<QueuedPublish>,
    mut control_rx: mpsc::Receiver<Control>,
    sinks: Sinks,
    jitter_seed: fn() -> u64,
) {
    let connect_bytes = match packet::encode(&Packet::Connect(connect_frame(&settings))) {
        Ok(bytes) => bytes,
        Err(err) => {
            let _event_sent = sinks.events.try_send(ClientEvent::Disconnected {
                reason: format!("settings cannot be encoded: {err}"),
            });
            return;
        }
    };
    let subscribed: HashSet<String> = settings
        .subscriptions
        .iter()
        .map(|sub| sub.topic.clone())
        .collect();
    let mut outbox: VecDeque<QueuedPublish> = VecDeque::new();
    let mut backoff = BACKOFF_INITIAL;
    loop {
        let started = Instant::now();
        let dial = Link::dial(
            &settings,
            &connect_bytes,
            &subscribed,
            sinks.clone(),
            &mut outbox,
            &mut control_rx,
        )
        .await;
        match dial {
            Ok(link) => match link.drive(&mut publish_rx, &mut control_rx).await {
                LinkEnd::Stopped => return,
                LinkEnd::Lost { reason } => {
                    let _event_sent = sinks.events.try_send(ClientEvent::Disconnected { reason });
                }
            },
            Err(SessionEnd::Stopped) => return,
            Err(SessionEnd::Refused { return_code }) => {
                let _event_sent = sinks
                    .events
                    .try_send(ClientEvent::ConnectRefused { return_code });
            }
            Err(SessionEnd::Lost { reason }) => {
                let _event_sent = sinks.events.try_send(ClientEvent::Disconnected { reason });
            }
        }
        let attempt = started.elapsed();
        if backoff_or_stop(backoff, jitter_seed, &mut control_rx).await {
            return;
        }
        end_of_attempt(&mut backoff, attempt);
    }
}

enum LinkEnd {
    Stopped,
    Lost { reason: String },
}

/// The sleep is the current delay; doubling happens only afterwards.
fn end_of_attempt(backoff: &mut Duration, attempt: Duration) {
    *backoff = if attempt >= STABLE_CONNECTION {
        BACKOFF_INITIAL
    } else {
        backoff.saturating_mul(2).min(BACKOFF_MAX)
    };
}

/// Pauses between reconnects; true when the owner stopped during the pause.
async fn backoff_or_stop(
    delay: Duration,
    jitter_seed: fn() -> u64,
    control_rx: &mut mpsc::Receiver<Control>,
) -> bool {
    let pause = jittered_delay(delay, jitter_seed());
    tokio::select! {
        () = sleep(pause) => false,
        Some(Control::Stop(ack_tx)) = control_rx.recv() => {
            let _done = ack_tx.send(());
            true
        }
    }
}

/// Spreads reconnect storms by at most a fifth of the delay.
fn jittered_delay(delay: Duration, seed: u64) -> Duration {
    let spread = delay.as_nanos() / 5;
    let extra =
        u64::try_from(u128::from(seed).rem_euclid(spread.saturating_add(1))).unwrap_or(u64::MAX);
    delay.saturating_add(Duration::from_nanos(extra))
}

fn system_seed() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since_epoch| u64::from(since_epoch.subsec_nanos()))
}

fn connect_frame(settings: &Settings) -> Connect {
    Connect {
        client_id: settings.client_id.clone(),
        keepalive_secs: settings.keepalive_secs,
        clean_session: true,
        last_will: settings.last_will.clone(),
        username: settings.username.clone(),
        password: settings.password.clone(),
    }
}

/// One live broker session; `drive` owns the loop until the link dies or stop.
struct Link<'a> {
    settings: &'a Settings,
    subscribed: &'a HashSet<String>,
    sinks: Sinks,
    outbox: &'a mut VecDeque<QueuedPublish>,
    stream: TcpStream,
    body: Vec<u8>,
    scratch: Vec<u8>,
    inflight: HashMap<u16, Inflight>,
    id_counter: u16,
    last_subscribe_id: Option<u16>,
    ping_pending: bool,
    ping_sent: Instant,
    last_activity: Instant,
}

impl<'a> Link<'a> {
    async fn dial(
        settings: &'a Settings,
        connect_bytes: &[u8],
        subscribed: &'a HashSet<String>,
        sinks: Sinks,
        outbox: &'a mut VecDeque<QueuedPublish>,
        control_rx: &mut mpsc::Receiver<Control>,
    ) -> Result<Self, SessionEnd> {
        let lost = |reason: String| SessionEnd::Lost { reason };
        let mut stream = tokio::select! {
            outcome = timeout(CONNECT_TIMEOUT, TcpStream::connect(&settings.broker_addr)) => {
                match outcome {
                    Ok(Ok(stream)) => stream,
                    Ok(Err(err)) => {
                        return Err(lost(format!("connect {}: {err}", settings.broker_addr)));
                    }
                    Err(_elapsed) => {
                        return Err(lost(format!(
                            "connect {} timed out",
                            settings.broker_addr
                        )));
                    }
                }
            }
            Some(Control::Stop(ack_tx)) = control_rx.recv() => {
                let _done = ack_tx.send(());
                return Err(SessionEnd::Stopped);
            }
        };
        if let Err(err) = write_timed(&mut stream, connect_bytes).await {
            return Err(lost(format!("connect write: {err}")));
        }
        let mut body = Vec::new();
        let mut scratch = vec![0u8; READ_CHUNK];
        loop {
            let read = tokio::select! {
                read = stream.read(&mut scratch) => read,
                Some(Control::Stop(ack_tx)) = control_rx.recv() => {
                    let _done = ack_tx.send(());
                    return Err(SessionEnd::Stopped);
                }
            };
            let read = match read {
                Ok(0) => return Err(lost("broker closed during handshake".to_string())),
                Ok(n) => n,
                Err(err) => return Err(lost(format!("handshake read: {err}"))),
            };
            body.extend(scratch.iter().take(read));
            match packet::decode(&body, settings.max_packet_len) {
                Ok(packet::Decoded::NeedMore) => {}
                Ok(packet::Decoded::Complete {
                    packet: Packet::ConnAck(ack),
                    used,
                }) => {
                    body.drain(..used);
                    if ack.return_code != 0 {
                        return Err(SessionEnd::Refused {
                            return_code: ack.return_code,
                        });
                    }
                    let _event_sent = sinks.events.try_send(ClientEvent::Connected);
                    let mut link = Self {
                        settings,
                        subscribed,
                        sinks,
                        outbox,
                        stream,
                        body,
                        scratch,
                        inflight: HashMap::new(),
                        id_counter: 0,
                        last_subscribe_id: None,
                        ping_pending: false,
                        ping_sent: Instant::now(),
                        last_activity: Instant::now(),
                    };
                    link.send_subscriptions(control_rx).await?;
                    link.resend_outbox(control_rx).await?;
                    return Ok(link);
                }
                Ok(packet::Decoded::Complete { packet, .. }) => {
                    return Err(lost(format!("unexpected {packet:?} before connack")));
                }
                Err(err) => return Err(lost(format!("handshake: {err}"))),
            }
        }
    }

    async fn drive(
        mut self,
        publish_rx: &mut mpsc::Receiver<QueuedPublish>,
        control_rx: &mut mpsc::Receiver<Control>,
    ) -> LinkEnd {
        loop {
            let keepalive = Duration::from_secs(u64::from(self.settings.keepalive_secs));
            let half_keepalive =
                Duration::from_millis(u64::from(self.settings.keepalive_secs).saturating_mul(500));
            let ping_due = (self.settings.keepalive_secs > 0 && !self.ping_pending)
                .then(|| self.last_activity.checked_add(half_keepalive))
                .flatten();
            let pong_deadline = self
                .ping_pending
                .then(|| self.ping_sent.checked_add(keepalive))
                .flatten();
            let retransmit_due = self
                .inflight
                .values()
                .filter(|held| !held.dup_sent)
                .filter_map(|held| held.sent_at.checked_add(PUBACK_RETRANSMIT))
                .min();
            tokio::select! {
                read = self.stream.read(&mut self.scratch) => {
                    let end = match read {
                        Ok(0) => Err("broker closed the connection".to_string()),
                        Ok(n) => { self.last_activity = Instant::now(); self.on_bytes(n).await }
                        Err(err) => Err(format!("read: {err}")),
                    };
                    match end {
                        Ok(()) => {}
                        Err(reason) => { self.retain_unacked(); return LinkEnd::Lost { reason }; }
                    }
                }
                Some(queued) = publish_rx.recv() => {
                    if queued.qos == QoS::AtLeastOnce && self.inflight.len() >= PUBLISH_QUEUE {
                        self.sinks.dropped.fetch_add(1, Ordering::Relaxed);
                    } else if let Err(reason) = self.publish_frame(queued).await {
                        self.retain_unacked();
                        return LinkEnd::Lost { reason };
                    }
                    self.last_activity = Instant::now();
                }
                Some(Control::Stop(ack_tx)) = control_rx.recv() => {
                    let _flushed =
                        timeout(STOP_DEADLINE, self.finish_stop(publish_rx)).await;
                    self.retain_unacked();
                    let _done = ack_tx.send(());
                    return LinkEnd::Stopped;
                }
                () = sleep_at(ping_due) => {
                    if let Err(reason) = self.write_packet(&Packet::PingReq).await {
                        self.retain_unacked();
                        return LinkEnd::Lost { reason: format!("pingreq: {reason}") };
                    }
                    self.ping_pending = true;
                    self.ping_sent = Instant::now();
                    self.last_activity = self.ping_sent;
                }
                () = sleep_at(pong_deadline) => {
                    self.retain_unacked();
                    return LinkEnd::Lost { reason: "keepalive expired without a pingresp".to_string() };
                }
                () = sleep_at(retransmit_due) => {
                    if let Err(reason) = self.retransmit().await {
                        self.retain_unacked();
                        return LinkEnd::Lost { reason };
                    }
                    self.last_activity = Instant::now();
                }
            }
        }
    }

    async fn send_subscriptions(
        &mut self,
        control_rx: &mut mpsc::Receiver<Control>,
    ) -> Result<(), SessionEnd> {
        if self.settings.subscriptions.is_empty() {
            return Ok(());
        }
        let id = next_packet_id(&self.inflight, &mut self.id_counter);
        self.last_subscribe_id = Some(id);
        let subscribe = Packet::Subscribe(Subscribe {
            packet_id: id,
            topics: self.settings.subscriptions.clone(),
        });
        self.write_setup(&subscribe, control_rx).await
    }

    async fn resend_outbox(
        &mut self,
        control_rx: &mut mpsc::Receiver<Control>,
    ) -> Result<(), SessionEnd> {
        while let Some(queued) = self.outbox.pop_front() {
            if self.inflight.len() >= PUBLISH_QUEUE {
                self.outbox.push_front(queued);
                break;
            }
            let id = next_packet_id(&self.inflight, &mut self.id_counter);
            let frame = Packet::Publish(Publish {
                topic: queued.topic.clone(),
                payload: queued.payload.clone(),
                qos: queued.qos,
                retain: queued.retain,
                dup: true,
                packet_id: Some(id),
            });
            self.write_setup(&frame, control_rx).await?;
            self.inflight.insert(
                id,
                Inflight {
                    publish: queued,
                    packet_id: id,
                    sent_at: Instant::now(),
                    dup_sent: true,
                },
            );
        }
        Ok(())
    }

    /// One setup-phase write, cut short when the owner stops mid-write.
    async fn write_setup(
        &mut self,
        frame: &Packet,
        control_rx: &mut mpsc::Receiver<Control>,
    ) -> Result<(), SessionEnd> {
        let bytes = packet::encode(frame).map_err(|err| SessionEnd::Lost {
            reason: err.to_string(),
        })?;
        tokio::select! {
            written = write_timed(&mut self.stream, &bytes) => {
                written.map_err(|err| SessionEnd::Lost { reason: err.to_string() })
            }
            Some(Control::Stop(ack_tx)) = control_rx.recv() => {
                let _done = ack_tx.send(());
                Err(SessionEnd::Stopped)
            }
        }
    }

    async fn on_bytes(&mut self, n: usize) -> Result<(), String> {
        self.body.extend(self.scratch.iter().take(n));
        loop {
            let decoded = packet::decode(&self.body, self.settings.max_packet_len)
                .map_err(|err| format!("protocol: {err}"))?;
            let packet::Decoded::Complete { packet, used } = decoded else {
                return Ok(());
            };
            self.body.drain(..used);
            self.handle_packet(packet).await?;
        }
    }

    async fn handle_packet(&mut self, packet: Packet) -> Result<(), String> {
        match packet {
            Packet::Publish(publish) => self.deliver_publish(publish).await,
            Packet::PubAck { packet_id } => {
                self.inflight.remove(&packet_id);
                Ok(())
            }
            Packet::SubAck(ack) => {
                if Some(ack.packet_id) == self.last_subscribe_id {
                    for (sub, code) in self.settings.subscriptions.iter().zip(&ack.return_codes) {
                        if *code == 0x80 {
                            let _event_sent =
                                self.sinks
                                    .events
                                    .try_send(ClientEvent::SubscriptionRefused {
                                        topic: sub.topic.clone(),
                                    });
                        }
                    }
                }
                Ok(())
            }
            Packet::PingResp => {
                self.ping_pending = false;
                Ok(())
            }
            Packet::Disconnect => Err("broker sent a disconnect".to_string()),
            other => Err(format!("unexpected packet {other:?}")),
        }
    }

    async fn deliver_publish(&mut self, publish: Publish) -> Result<(), String> {
        if publish.qos == QoS::AtLeastOnce {
            let id = publish
                .packet_id
                .ok_or_else(|| "qos 1 publish without packet id".to_string())?;
            self.write_packet(&Packet::PubAck { packet_id: id }).await?;
        }
        if self.subscribed.contains(&publish.topic) {
            self.sinks
                .messages
                .send(InboundMessage {
                    topic: publish.topic,
                    payload: publish.payload,
                    retain: publish.retain,
                })
                .await
                .map_err(|_| "message consumer is gone".to_string())?;
        }
        Ok(())
    }

    async fn publish_frame(&mut self, queued: QueuedPublish) -> Result<(), String> {
        let id = (queued.qos == QoS::AtLeastOnce)
            .then(|| next_packet_id(&self.inflight, &mut self.id_counter));
        let frame = Packet::Publish(Publish {
            topic: queued.topic.clone(),
            payload: queued.payload.clone(),
            qos: queued.qos,
            retain: queued.retain,
            dup: false,
            packet_id: id,
        });
        self.write_packet(&frame).await?;
        if let Some(id) = id {
            self.inflight.insert(
                id,
                Inflight {
                    publish: queued,
                    packet_id: id,
                    sent_at: Instant::now(),
                    dup_sent: false,
                },
            );
        }
        Ok(())
    }

    async fn retransmit(&mut self) -> Result<(), String> {
        let due: Vec<u16> = self
            .inflight
            .iter()
            .filter(|(_, held)| !held.dup_sent && held.sent_at.elapsed() >= PUBACK_RETRANSMIT)
            .map(|(id, _)| *id)
            .collect();
        for id in due {
            let Some(held) = self.inflight.get(&id) else {
                continue;
            };
            let frame = Packet::Publish(Publish {
                topic: held.publish.topic.clone(),
                payload: held.publish.payload.clone(),
                qos: held.publish.qos,
                retain: held.publish.retain,
                dup: true,
                packet_id: Some(held.packet_id),
            });
            self.write_packet(&frame).await?;
            if let Some(entry) = self.inflight.get_mut(&id) {
                entry.dup_sent = true;
                entry.sent_at = Instant::now();
            }
        }
        Ok(())
    }

    async fn write_packet(&mut self, packet: &Packet) -> Result<(), String> {
        let bytes = packet::encode(packet).map_err(|err| err.to_string())?;
        write_timed(&mut self.stream, &bytes)
            .await
            .map_err(|err| err.to_string())
    }

    async fn finish_stop(&mut self, publish_rx: &mut mpsc::Receiver<QueuedPublish>) {
        while let Ok(queued) = publish_rx.try_recv() {
            if self.publish_frame(queued).await.is_err() {
                return;
            }
        }
        if let Ok(disconnect) = packet::encode(&Packet::Disconnect) {
            // Best-effort goodbye: a silent broker must not delay stop.
            let _goodbye = write_timed(&mut self.stream, &disconnect).await;
        }
    }

    fn retain_unacked(&mut self) {
        for entry in self.inflight.drain().map(|(_id, held)| held.publish) {
            self.outbox.push_back(entry);
        }
    }
}

/// Next `QoS` 1 id; skips ids held in `inflight` so a wrap never reissues one.
/// Intake stops at `PUBLISH_QUEUE`, far below 65535, so a free id exists.
fn next_packet_id(inflight: &HashMap<u16, Inflight>, counter: &mut u16) -> u16 {
    loop {
        *counter = if *counter == u16::MAX {
            1
        } else {
            counter.saturating_add(1)
        };
        if !inflight.contains_key(counter) {
            return *counter;
        }
    }
}

async fn write_timed(stream: &mut TcpStream, bytes: &[u8]) -> Result<(), std::io::Error> {
    match timeout(WRITE_TIMEOUT, stream.write_all(bytes)).await {
        Ok(result) => result,
        Err(_elapsed) => Err(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "broker did not drain the write within 2s",
        )),
    }
}

async fn sleep_at(at: Option<Instant>) {
    match at {
        Some(deadline) => sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

#[cfg(test)]
mod tests;
