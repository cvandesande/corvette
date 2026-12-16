use super::*;
use crate::mqtt::fake_broker::FakeBroker;
use crate::mqtt::packet::QoS;
use std::future::pending;
use tokio::net::TcpListener;
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout};

fn settings_for(broker: &FakeBroker) -> Settings {
    Settings {
        broker_addr: broker.addr(),
        ..Default::default()
    }
}

async fn next_event(events: &mut mpsc::Receiver<ClientEvent>) -> ClientEvent {
    timeout(Duration::from_secs(5), events.recv())
        .await
        .expect("no event within 5s")
        .expect("event channel open")
}

async fn wait_event(
    events: &mut mpsc::Receiver<ClientEvent>,
    matching: impl Fn(&ClientEvent) -> bool,
) -> ClientEvent {
    loop {
        let event = next_event(events).await;
        if matching(&event) {
            return event;
        }
    }
}

async fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    for _ in 0..4000 {
        if done() {
            return;
        }
        sleep(Duration::from_millis(10)).await;
    }
    panic!("condition {what} never became true");
}

/// A listener that accepts one client and then never reads or writes: a
/// broker that is silent but connected. The returned task keeps the
/// accepted socket alive until it is aborted.
async fn silent_broker() -> (String, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr").to_string();
    let task = tokio::spawn(async move {
        let (_silent, _peer) = listener.accept().await.expect("accept");
        pending::<()>().await;
    });
    (addr, task)
}

#[tokio::test]
async fn connect_sends_clean_session_and_no_credentials_by_default() {
    let broker = FakeBroker::start().expect("bind");
    let mut client = Client::connect(settings_for(&broker));
    assert_eq!(next_event(&mut client.events).await, ClientEvent::Connected);
    wait_until("one connect recorded", || {
        broker.record().connects.len() == 1
    })
    .await;
    let record = broker.record();
    assert!(record.connects[0].clean_session);
    assert!(record.connects[0].username.is_none());
    assert!(record.connects[0].password.is_none());
    assert!(record.subscribes.is_empty());
    client.handle.stop().await;
}

#[tokio::test]
async fn connect_carries_credentials_and_last_will() {
    let broker = FakeBroker::start().expect("bind");
    let mut settings = settings_for(&broker);
    settings.username = Some("user".to_string());
    settings.password = Some("secret".to_string());
    settings.last_will = Some(LastWill {
        topic: "corvette/available".to_string(),
        payload: b"offline".to_vec(),
        qos: QoS::AtLeastOnce,
        retain: true,
    });
    settings.subscriptions = vec!["cmd/set".into()];
    let mut client = Client::connect(settings);
    assert_eq!(next_event(&mut client.events).await, ClientEvent::Connected);
    wait_until("connect and subscribe recorded", || {
        let r = broker.record();
        !r.connects.is_empty() && !r.subscribes.is_empty()
    })
    .await;
    let record = broker.record();
    assert_eq!(record.connects[0].username.as_deref(), Some("user"));
    assert_eq!(record.connects[0].password.as_deref(), Some("secret"));
    let will = record.connects[0].last_will.clone().expect("will");
    assert_eq!(will.topic, "corvette/available");
    assert!(will.retain && will.qos == QoS::AtLeastOnce);
    assert_eq!(record.subscribes[0].topics[0].topic, "cmd/set");
    client.handle.stop().await;
}

#[tokio::test]
async fn connack_refusal_surfaces_as_an_error_event() {
    let broker = FakeBroker::start().expect("bind");
    broker.set_connack_code(5);
    let mut client = Client::connect(settings_for(&broker));
    assert_eq!(
        next_event(&mut client.events).await,
        ClientEvent::ConnectRefused { return_code: 5 }
    );
    client.handle.stop().await;
}

#[tokio::test]
async fn publishes_flow_at_qos0_and_qos1_answered_with_puback() {
    let broker = FakeBroker::start().expect("bind");
    let client = Client::connect(settings_for(&broker));
    assert_eq!(
        client
            .handle
            .publish("a/0", vec![1], QoS::AtMostOnce, false),
        PublishResult::Queued
    );
    assert_eq!(
        client
            .handle
            .publish("a/1", vec![2], QoS::AtLeastOnce, false),
        PublishResult::Queued
    );
    wait_until("both publishes recorded", || {
        broker.record().publishes.len() == 2
    })
    .await;
    let record = broker.record();
    assert_eq!(record.publishes[0].qos, QoS::AtMostOnce);
    assert_eq!(record.publishes[1].qos, QoS::AtLeastOnce);
    let id = record.publishes[1].packet_id.expect("qos 1 id");
    assert!(record.pubacks.contains(&id));
    client.handle.stop().await;
}

#[tokio::test]
async fn unacked_qos1_is_retransmitted_once_with_dup() {
    tokio::time::pause();
    let broker = FakeBroker::start().expect("bind");
    broker.set_withhold_puback(true);
    let mut notes = broker.publish_notes();
    let client = Client::connect(settings_for(&broker));
    let _publish = client
        .handle
        .publish("retry/me", b"payload".to_vec(), QoS::AtLeastOnce, false);
    notes.recv().await.expect("first publish");
    // Advancing past the 10 s PUBACK deadline makes the task retransmit with
    // DUP; awaiting the broker note (no test timer pending) lets the runtime
    // block on the socket and actually deliver those bytes.
    tokio::time::advance(Duration::from_secs(11)).await;
    notes.recv().await.expect("dup retransmit");
    let record = broker.record();
    assert!(!record.publishes[0].dup);
    assert!(record.publishes[1].dup);
    assert_eq!(record.publishes[1].payload, b"payload");
    assert_eq!(record.publishes[0].packet_id, record.publishes[1].packet_id);
    client.handle.stop().await;
}

#[tokio::test]
async fn inbound_qos1_gets_a_puback_and_is_delivered() {
    let broker = FakeBroker::start().expect("bind");
    let mut settings = settings_for(&broker);
    settings.subscriptions = vec!["cmd/set".into()];
    let mut client = Client::connect(settings);
    assert_eq!(next_event(&mut client.events).await, ClientEvent::Connected);
    broker.inject_publish("cmd/set", b"ON", QoS::AtLeastOnce, false);
    let message = tokio::time::timeout(Duration::from_secs(5), client.messages.recv())
        .await
        .expect("message")
        .expect("channel open");
    assert_eq!(message.topic, "cmd/set");
    assert_eq!(message.payload, b"ON");
    wait_until("puback recorded", || !broker.record().pubacks.is_empty()).await;
    client.handle.stop().await;
}

#[tokio::test]
async fn publishes_on_unsubscribed_topics_are_never_delivered() {
    let broker = FakeBroker::start().expect("bind");
    let mut settings = settings_for(&broker);
    settings.subscriptions = vec!["yes/topic".into()];
    let mut client = Client::connect(settings);
    assert_eq!(next_event(&mut client.events).await, ClientEvent::Connected);
    broker.inject_publish("no/topic", b"x", QoS::AtMostOnce, false);
    broker.inject_publish("yes/topic", b"y", QoS::AtMostOnce, false);
    let message = client.messages.recv().await.expect("channel open");
    assert_eq!(message.topic, "yes/topic");
    client.handle.stop().await;
}

#[tokio::test]
async fn retained_inbound_publishes_keep_the_retain_flag() {
    let broker = FakeBroker::start().expect("bind");
    let mut settings = settings_for(&broker);
    settings.subscriptions = vec!["state/thing".into()];
    let mut client = Client::connect(settings);
    assert_eq!(next_event(&mut client.events).await, ClientEvent::Connected);
    broker.inject_publish("state/thing", b"ON", QoS::AtMostOnce, true);
    let message = client.messages.recv().await.expect("channel open");
    assert!(message.retain);
    client.handle.stop().await;
}

#[tokio::test]
async fn a_suback_refusal_names_the_topic_in_an_event() {
    let broker = FakeBroker::start().expect("bind");
    broker.refuse("bad/topic");
    let mut settings = settings_for(&broker);
    settings.subscriptions = vec!["good/topic".into(), "bad/topic".into()];
    let mut client = Client::connect(settings);
    assert_eq!(
        wait_event(&mut client.events, |e| matches!(
            e,
            ClientEvent::SubscriptionRefused { .. }
        ))
        .await,
        ClientEvent::SubscriptionRefused {
            topic: "bad/topic".to_string()
        }
    );
    client.handle.stop().await;
}

#[tokio::test]
async fn subscriptions_are_resent_after_reconnect_and_connected_emitted_twice() {
    let broker = FakeBroker::start().expect("bind");
    broker.set_drop_after_subscribe(true);
    let mut settings = settings_for(&broker);
    settings.subscriptions = vec!["cmd/set".into()];
    let mut client = Client::connect(settings);
    assert_eq!(next_event(&mut client.events).await, ClientEvent::Connected);
    assert!(matches!(
        next_event(&mut client.events).await,
        ClientEvent::Disconnected { .. }
    ));
    assert_eq!(next_event(&mut client.events).await, ClientEvent::Connected);
    wait_until("two subscribes recorded", || {
        broker.record().subscribes.len() >= 2
    })
    .await;
    client.handle.stop().await;
}

#[tokio::test]
async fn unacked_publishes_are_republished_after_reconnect() {
    let broker = FakeBroker::start().expect("bind");
    broker.set_withhold_puback(true);
    broker.set_close_after_publish(true);
    let mut client = Client::connect(settings_for(&broker));
    assert_eq!(next_event(&mut client.events).await, ClientEvent::Connected);
    let _publish = client
        .handle
        .publish("keep/me", b"data".to_vec(), QoS::AtLeastOnce, false);
    wait_until("original plus republish", || {
        broker.record().publishes.len() >= 2
    })
    .await;
    let record = broker.record();
    assert!(!record.publishes[0].dup);
    assert!(record.publishes[1].dup);
    assert_eq!(record.publishes[1].payload, b"data");
    client.handle.stop().await;
}

#[tokio::test]
async fn missing_pingresp_tears_down_and_reconnects() {
    let broker = FakeBroker::start().expect("bind");
    broker.set_withhold_pingresp(true);
    let mut settings = settings_for(&broker);
    settings.keepalive_secs = 2;
    let mut client = Client::connect(settings);
    assert_eq!(next_event(&mut client.events).await, ClientEvent::Connected);
    let down = next_event(&mut client.events).await;
    match down {
        ClientEvent::Disconnected { reason } => {
            assert!(reason.contains("keepalive"), "reason was {reason}");
        }
        other => panic!("expected a disconnect, got {other:?}"),
    }
    assert_eq!(next_event(&mut client.events).await, ClientEvent::Connected);
    client.handle.stop().await;
}

#[tokio::test]
async fn an_idle_link_sends_a_pingreq_before_giving_up() {
    let broker = FakeBroker::start().expect("bind");
    let mut settings = settings_for(&broker);
    settings.keepalive_secs = 2;
    let mut client = Client::connect(settings);
    assert_eq!(next_event(&mut client.events).await, ClientEvent::Connected);
    sleep(Duration::from_millis(2_500)).await;
    assert!(broker.record().pingreqs >= 1, "idle link sent no pingreq");
    while let Ok(event) = client.events.try_recv() {
        assert!(!matches!(event, ClientEvent::Disconnected { .. }));
    }
    client.handle.stop().await;
}

#[tokio::test]
async fn a_full_queue_drops_the_newest_and_counts() {
    let (addr, guard) = silent_broker().await;
    let settings = Settings {
        broker_addr: addr,
        ..Default::default()
    };
    let client = Client::connect(settings);
    let mut queued = 0;
    let mut dropped = 0;
    for _ in 0..(PUBLISH_QUEUE + 6) {
        match client.handle.publish("q", vec![], QoS::AtMostOnce, false) {
            PublishResult::Queued => queued += 1,
            PublishResult::Dropped => dropped += 1,
            PublishResult::Closed => panic!("task already closed"),
        }
    }
    assert_eq!(queued, PUBLISH_QUEUE);
    assert_eq!(dropped, 6);
    assert_eq!(client.handle.dropped(), 6);
    client.handle.stop().await;
    guard.abort();
}

#[tokio::test]
async fn stop_returns_within_two_seconds_against_a_silent_broker() {
    let (addr, guard) = silent_broker().await;
    let settings = Settings {
        broker_addr: addr,
        ..Default::default()
    };
    let client = Client::connect(settings);
    timeout(Duration::from_secs(2), client.handle.stop())
        .await
        .expect("stop did not return within 2s");
    assert_eq!(
        client
            .handle
            .publish("late", vec![], QoS::AtMostOnce, false),
        PublishResult::Closed
    );
    guard.abort();
}

async fn wait_closed(handle: &Handle) {
    for _ in 0..1000 {
        let closed =
            handle.publish("late", vec![], QoS::AtMostOnce, false) == PublishResult::Closed;
        if closed {
            return;
        }
        tokio::task::yield_now().await;
    }
    panic!("client task is still accepting publishes");
}

/// A broker that answers the handshake then never reads again: writes park.
async fn connack_then_deaf_broker() -> (String, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr").to_string();
    let task = tokio::spawn(async move {
        let (mut connack, _peer) = listener.accept().await.expect("accept");
        let mut first = [0u8; 64];
        let _read = connack.read(&mut first).await.expect("connect read");
        connack
            .write_all(&[0x20, 0x02, 0x00, 0x00])
            .await
            .expect("connack");
        pending::<()>().await;
    });
    (addr, task)
}

#[tokio::test]
async fn the_first_reconnect_sleeps_the_current_one_second_delay() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr").to_string();
    let stamps = std::sync::Arc::new(std::sync::Mutex::new(Vec::<Instant>::new()));
    let task_stamps = std::sync::Arc::clone(&stamps);
    tokio::spawn(async move {
        for _ in 0..2 {
            let (sock, _peer) = listener.accept().await.expect("accept");
            task_stamps.lock().expect("stamps").push(Instant::now());
            drop(sock);
        }
    });
    let settings = Settings {
        broker_addr: addr,
        ..Default::default()
    };
    let client = Client::start_with_jitter(settings, || 0);
    wait_until("two accepted connects", || {
        stamps.lock().expect("stamps").len() == 2
    })
    .await;
    let gap = {
        let at = stamps.lock().expect("stamps");
        at[1] - at[0]
    };
    assert!(
        gap >= Duration::from_millis(950),
        "first backoff slept {gap:?}"
    );
    assert!(
        gap <= Duration::from_millis(1500),
        "first backoff slept {gap:?}: it doubled before sleeping"
    );
    client.handle.stop().await;
}

#[test]
fn backoff_doubles_to_a_sixty_second_ceiling_and_resets_after_a_stable_session() {
    let mut backoff = BACKOFF_INITIAL;
    for _ in 0..10 {
        end_of_attempt(&mut backoff, Duration::from_secs(10));
    }
    assert_eq!(backoff, BACKOFF_MAX);
    end_of_attempt(&mut backoff, Duration::from_mins(1));
    assert_eq!(backoff, BACKOFF_INITIAL);
}

#[test]
fn jitter_adds_at_most_a_fifth_of_the_delay() {
    assert_eq!(
        jittered_delay(Duration::from_secs(1), 0),
        Duration::from_secs(1)
    );
    assert_eq!(
        jittered_delay(Duration::from_secs(1), 200_000_000),
        Duration::from_millis(1200)
    );
    assert!(jittered_delay(Duration::from_mins(1), u64::MAX) <= Duration::from_secs(72));
}

fn held_publish(id: u16) -> Inflight {
    Inflight {
        publish: QueuedPublish {
            topic: "t".to_string(),
            payload: vec![],
            qos: QoS::AtLeastOnce,
            retain: false,
        },
        packet_id: id,
        sent_at: Instant::now(),
        dup_sent: false,
    }
}

#[test]
fn packet_id_allocation_skips_held_ids_across_the_wrap() {
    let mut held: HashMap<u16, Inflight> = HashMap::new();
    for id in [u16::MAX, 1, 2] {
        held.insert(id, held_publish(id));
    }
    let mut counter = u16::MAX - 1;
    assert_eq!(next_packet_id(&held, &mut counter), 3);
    assert_eq!(next_packet_id(&held, &mut counter), 4);
    assert!(held.contains_key(&u16::MAX) && held.contains_key(&1) && held.contains_key(&2));
}

#[test]
fn packet_ids_wrap_at_the_ceiling_and_never_reuse_zero() {
    let inflight: HashMap<u16, Inflight> = HashMap::new();
    let mut counter = 65_534u16;
    assert_eq!(next_packet_id(&inflight, &mut counter), 65_535);
    assert_eq!(next_packet_id(&inflight, &mut counter), 1);
}

#[tokio::test]
async fn a_broker_that_never_acks_cannot_fill_inflight_past_the_queue_bound() {
    let broker = FakeBroker::start().expect("bind");
    broker.set_withhold_puback(true);
    let client = Client::connect(settings_for(&broker));
    let attempts = 65_536;
    for _ in 0..attempts {
        let _queued = client
            .handle
            .publish("bound", b"b".to_vec(), QoS::AtLeastOnce, false);
    }
    wait_until("inflight reaches the bound", || {
        broker.record().publishes.len() == PUBLISH_QUEUE
    })
    .await;
    wait_until("every attempt accounted", || {
        client.handle.dropped() == (attempts - PUBLISH_QUEUE) as u64
    })
    .await;
    assert_eq!(broker.record().publishes.len(), PUBLISH_QUEUE);
    let ids: Vec<u16> = broker
        .record()
        .publishes
        .iter()
        .map(|p| p.packet_id.unwrap_or(0))
        .collect();
    assert_eq!(ids.len(), PUBLISH_QUEUE);
    let unique: std::collections::HashSet<u16> = ids.iter().copied().collect();
    assert_eq!(unique.len(), PUBLISH_QUEUE, "a held id was overwritten");
    client.handle.stop().await;
}

#[tokio::test]
async fn stop_during_a_hung_connect_ends_the_task() {
    tokio::time::pause();
    // TEST-NET-1 (RFC 5737) answers nothing; if the host refuses rather
    // than drops, the task sits in the backoff pause and stop cuts it short.
    let settings = Settings {
        broker_addr: "192.0.2.1:1883".to_string(),
        ..Default::default()
    };
    let client = Client::connect(settings);
    timeout(Duration::from_secs(2), client.handle.stop())
        .await
        .expect("stop outlived its 2s deadline");
    wait_closed(&client.handle).await;
}

#[tokio::test]
async fn stop_while_the_broker_never_reads_ends_the_task() {
    let (addr, guard) = connack_then_deaf_broker().await;
    let settings = Settings {
        broker_addr: addr,
        ..Default::default()
    };
    let client = Client::connect(settings);
    let _publish = client
        .handle
        .publish("block", vec![7u8; 512 * 1024], QoS::AtMostOnce, false);
    let started = Instant::now();
    timeout(Duration::from_millis(2100), client.handle.stop())
        .await
        .expect("stop outlived its 2s deadline");
    wait_closed(&client.handle).await;
    assert!(started.elapsed() <= Duration::from_millis(2500));
    guard.abort();
}

/// A broker that answers the handshake then reads a trickle: large writes
/// park for a fraction of a second each instead of erroring out.
async fn trickle_broker() -> (String, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr").to_string();
    let task = tokio::spawn(async move {
        while let Ok((mut conn, _peer)) = listener.accept().await {
            tokio::spawn(async move {
                let mut first = [0u8; 64];
                let _read = conn.read(&mut first).await;
                let _ack = conn.write_all(&[0x20, 0x02, 0x00, 0x00]).await;
                let mut drip = vec![0u8; 32 * 1024];
                loop {
                    sleep(Duration::from_millis(10)).await;
                    let Ok(n) = conn.read(&mut drip).await else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                }
            });
        }
    });
    (addr, task)
}

#[tokio::test]
async fn stop_bounds_a_full_queue_against_a_broker_that_never_reads() {
    let (addr, guard) = connack_then_deaf_broker().await;
    let mut client = Client::connect(Settings {
        broker_addr: addr,
        ..Default::default()
    });
    wait_event(&mut client.events, |event| {
        matches!(event, ClientEvent::Connected)
    })
    .await;
    for _ in 0..(PUBLISH_QUEUE + 8) {
        let _queued = client
            .handle
            .publish("q", vec![0u8; 64 * 1024], QoS::AtMostOnce, false);
    }
    let started = Instant::now();
    timeout(Duration::from_millis(2100), client.handle.stop())
        .await
        .expect("stop outlived its 2s deadline");
    assert!(started.elapsed() <= Duration::from_millis(2100));
    wait_closed_async(&client.handle).await;
    guard.abort();
}

#[tokio::test]
async fn stop_flushes_a_full_queue_ahead_of_a_slow_broker_within_two_seconds() {
    let (addr, guard) = trickle_broker().await;
    let mut client = Client::connect(Settings {
        broker_addr: addr,
        ..Default::default()
    });
    wait_event(&mut client.events, |event| {
        matches!(event, ClientEvent::Connected)
    })
    .await;
    for _ in 0..(PUBLISH_QUEUE + 64) {
        let _queued = client
            .handle
            .publish("f", vec![9u8; 256 * 1024], QoS::AtMostOnce, false);
    }
    let started = Instant::now();
    timeout(Duration::from_millis(2100), client.handle.stop())
        .await
        .expect("stop outlived its 2s deadline");
    assert!(started.elapsed() <= Duration::from_millis(2100));
    wait_closed_async(&client.handle).await;
    guard.abort();
}

/// Like `wait_closed`, but wall-clock: the task may still be finishing its flush.
async fn wait_closed_async(handle: &Handle) {
    for _ in 0..400 {
        let closed =
            handle.publish("late", vec![], QoS::AtMostOnce, false) == PublishResult::Closed;
        if closed {
            return;
        }
        sleep(Duration::from_millis(10)).await;
    }
    panic!("client task is still accepting publishes");
}

#[test]
fn debug_output_never_contains_the_password() {
    let settings = Settings {
        password: Some("canary-4f2e".to_string()),
        ..Default::default()
    };
    let shown = format!("{settings:?}");
    assert!(!shown.contains("canary-4f2e"), "{shown}");
    assert!(shown.contains("<redacted>"));
}
