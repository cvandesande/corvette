//! An in-test broker for this crate's own suites: a TCP acceptor that
//! speaks the same packet subset, records the client and answers at will.

use std::collections::HashSet;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};

use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio::task::{AbortHandle, JoinHandle};

use crate::mqtt::packet::{self, Connect, Packet, Publish, QoS, Subscribe};

const MAX_PACKET: usize = 1024 * 1024;
const READ_CHUNK: usize = 8192;

/// What the client sent, newest last.
#[derive(Debug, Clone, Default)]
pub struct Record {
    pub connects: Vec<Connect>,
    pub subscribes: Vec<Subscribe>,
    pub publishes: Vec<Publish>,
    pub pubacks: Vec<u16>,
    pub pingreqs: usize,
    pub disconnects: usize,
}

#[derive(Debug)]
struct Inject {
    topic: String,
    payload: Vec<u8>,
    qos: QoS,
    retain: bool,
}

#[derive(Debug)]
struct State {
    connack_code: AtomicU8,
    withhold_puback: AtomicBool,
    withhold_pingresp: AtomicBool,
    drop_after_subscribe: AtomicBool,
    close_after_publish: AtomicBool,
    refused: Mutex<HashSet<String>>,
    record: Mutex<Record>,
    injects: Mutex<Vec<mpsc::UnboundedSender<Inject>>>,
    conns: Mutex<Vec<AbortHandle>>,
    publish_notes: Mutex<Vec<mpsc::UnboundedSender<()>>>,
}

/// A fake broker listening on loopback; drop it to stop every task it owns.
#[derive(Debug)]
pub struct FakeBroker {
    addr: SocketAddr,
    state: Arc<State>,
    accept: JoinHandle<()>,
}

impl FakeBroker {
    #[must_use]
    pub fn start() -> Option<Self> {
        let std_listener = std::net::TcpListener::bind("127.0.0.1:0").ok()?;
        std_listener.set_nonblocking(true).ok()?;
        let listener = TcpListener::from_std(std_listener).ok()?;
        let addr = listener.local_addr().ok()?;
        let state = Arc::new(State {
            connack_code: AtomicU8::new(0),
            withhold_puback: AtomicBool::new(false),
            withhold_pingresp: AtomicBool::new(false),
            drop_after_subscribe: AtomicBool::new(false),
            close_after_publish: AtomicBool::new(false),
            refused: Mutex::new(HashSet::new()),
            record: Mutex::new(Record::default()),
            injects: Mutex::new(Vec::new()),
            conns: Mutex::new(Vec::new()),
            publish_notes: Mutex::new(Vec::new()),
        });
        let accept = tokio::spawn(accept_loop(listener, Arc::clone(&state)));
        Some(Self {
            addr,
            state,
            accept,
        })
    }

    #[must_use]
    pub fn addr(&self) -> String {
        self.addr.to_string()
    }

    pub fn set_connack_code(&self, code: u8) {
        self.state.connack_code.store(code, Ordering::SeqCst);
    }

    pub fn set_withhold_puback(&self, on: bool) {
        self.state.withhold_puback.store(on, Ordering::SeqCst);
    }

    pub fn set_withhold_pingresp(&self, on: bool) {
        self.state.withhold_pingresp.store(on, Ordering::SeqCst);
    }

    pub fn set_drop_after_subscribe(&self, on: bool) {
        self.state.drop_after_subscribe.store(on, Ordering::SeqCst);
    }

    pub fn set_close_after_publish(&self, on: bool) {
        self.state.close_after_publish.store(on, Ordering::SeqCst);
    }

    pub fn refuse(&self, topic: &str) {
        lock(&self.state.refused).insert(topic.to_string());
    }

    pub fn inject_publish(&self, topic: &str, payload: &[u8], qos: QoS, retain: bool) {
        let senders: Vec<mpsc::UnboundedSender<Inject>> = lock(&self.state.injects).clone();
        for sender in senders {
            let _accepted = sender.send(Inject {
                topic: topic.to_string(),
                payload: payload.to_vec(),
                qos,
                retain,
            });
        }
    }

    #[must_use]
    pub fn record(&self) -> Record {
        lock(&self.state.record).clone()
    }

    /// One token per recorded `PUBLISH`; awaiting tokens beats polling
    /// under paused time, where a test-only timer starves socket reads.
    #[must_use]
    pub fn publish_notes(&self) -> mpsc::UnboundedReceiver<()> {
        let (tx, rx) = mpsc::unbounded_channel();
        lock(&self.state.publish_notes).push(tx);
        rx
    }
}

impl Drop for FakeBroker {
    fn drop(&mut self) {
        self.accept.abort();
        let conns: Vec<AbortHandle> = lock(&self.state.conns).drain(..).collect();
        for conn in conns {
            conn.abort();
        }
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

async fn accept_loop(listener: TcpListener, state: Arc<State>) {
    loop {
        let Ok((stream, _peer)) = listener.accept().await else {
            return;
        };
        let state = Arc::clone(&state);
        let task = tokio::spawn(serve_connection(stream, Arc::clone(&state)));
        lock(&state.conns).push(task.abort_handle());
    }
}

async fn serve_connection(mut stream: TcpStream, state: Arc<State>) {
    let (inject_tx, mut inject_rx) = mpsc::unbounded_channel::<Inject>();
    lock(&state.injects).push(inject_tx);
    let mut body = Vec::new();
    let mut scratch = vec![0u8; READ_CHUNK];
    let mut broker_id: u16 = 0;
    let mut closed = false;
    while !closed {
        tokio::select! {
            read = stream.read(&mut scratch) => {
                let Ok(n) = read else { closed = true; continue; };
                if n == 0 {
                    closed = true;
                    continue;
                }
                body.extend_from_slice(&scratch[..n]);
                loop {
                    let Ok(decoded) = packet::decode(&body, MAX_PACKET) else {
                        closed = true;
                        break;
                    };
                    let packet::Decoded::Complete { packet, used } = decoded else { break };
                    body.drain(..used);
                    let keep = answer(&mut stream, &state, &packet).await;
                    if matches!(packet, Packet::Disconnect) || !keep {
                        closed = true;
                        break;
                    }
                }
            }
            Some(inject) = inject_rx.recv() => {
                broker_id = broker_id % 65535 + 1;
                let frame = Packet::Publish(Publish {
                    topic: inject.topic,
                    payload: inject.payload,
                    qos: inject.qos,
                    retain: inject.retain,
                    dup: false,
                    packet_id: (inject.qos == QoS::AtLeastOnce).then_some(broker_id),
                });
                if let Ok(bytes) = packet::encode(&frame)
                    && stream.write_all(&bytes).await.is_err()
                {
                    closed = true;
                }
            }
        }
    }
    state
        .injects
        .lock()
        .expect("injects")
        .retain(|s| !s.is_closed());
}

async fn answer(stream: &mut TcpStream, state: &State, packet: &Packet) -> bool {
    match packet {
        Packet::Connect(connect) => {
            state
                .record
                .lock()
                .expect("record")
                .connects
                .push(connect.clone());
            // Replies are literal bytes so a codec bug cannot cancel out on
            // both ends: CONNACK type 2 flags 0, remaining 2, session 0, code.
            let code = state.connack_code.load(Ordering::SeqCst);
            reply(stream, &[0x20, 0x02, 0x00, code]).await.is_ok()
        }
        Packet::Subscribe(sub) => {
            state
                .record
                .lock()
                .expect("record")
                .subscribes
                .push(sub.clone());
            let codes: Vec<u8> = sub
                .topics
                .iter()
                .map(|topic| {
                    if state
                        .refused
                        .lock()
                        .expect("refused")
                        .contains(&topic.topic)
                    {
                        0x80
                    } else {
                        topic.qos.bits()
                    }
                })
                .collect();
            let mut ack = vec![0x90];
            let remaining = u8::try_from(2 + codes.len()).unwrap_or(u8::MAX);
            ack.push(remaining);
            ack.extend(sub.packet_id.to_be_bytes());
            ack.extend(codes);
            let ok = reply(stream, &ack).await.is_ok();
            if state.drop_after_subscribe.load(Ordering::SeqCst) {
                return false;
            }
            ok
        }
        Packet::Publish(publish) => {
            {
                let mut record = lock(&state.record);
                record.publishes.push(publish.clone());
            }
            let notes: Vec<mpsc::UnboundedSender<()>> =
                state.publish_notes.lock().expect("notes").clone();
            for note in notes {
                let _noted = note.send(());
            }
            let keep = if let Some(id) = publish.packet_id
                && !state.withhold_puback.load(Ordering::SeqCst)
            {
                lock(&state.record).pubacks.push(id);
                let id_bytes = id.to_be_bytes();
                let ack = [0x40, 0x02, id_bytes[0], id_bytes[1]];
                reply(stream, &ack).await.is_ok()
            } else {
                true
            };
            if state.close_after_publish.load(Ordering::SeqCst) {
                return false;
            }
            keep
        }
        Packet::PingReq => {
            lock(&state.record).pingreqs += 1;
            if state.withhold_pingresp.load(Ordering::SeqCst) {
                return true;
            }
            reply(stream, &[0xD0, 0x00]).await.is_ok()
        }
        Packet::PubAck { packet_id } => {
            state
                .record
                .lock()
                .expect("record")
                .pubacks
                .push(*packet_id);
            true
        }
        Packet::Disconnect => {
            lock(&state.record).disconnects += 1;
            true
        }
        Packet::ConnAck { .. } | Packet::SubAck { .. } | Packet::PingResp => true,
    }
}

async fn reply(stream: &mut TcpStream, bytes: &[u8]) -> Result<(), std::io::Error> {
    stream.write_all(bytes).await
}
