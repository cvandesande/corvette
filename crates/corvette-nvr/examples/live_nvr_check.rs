//! Phase checker for a live `NVR` run against a real broker: wait for a topic
//! to reach a payload, publish or clear one topic, or dump a subtree to stdout.

use std::env;
use std::fmt::Display;
use std::process::ExitCode;
use std::time::Duration;

use corvette_nvr::mqtt::client::{Client, ClientEvent, InboundMessage, PublishResult, Settings};
use corvette_nvr::mqtt::packet::QoS;
use tokio::time::{Instant, timeout};

const CONNECT_WAIT: Duration = Duration::from_secs(10);
const ECHO_WAIT: Duration = Duration::from_secs(5);
const USAGE: &str =
    "usage: live_nvr_check wait <topic> <want> [retain] | pub <topic> <payload> [retain] | dump";

fn missing(name: &str) -> ! {
    eprintln!("FAIL env: {name} not set");
    std::process::exit(2);
}

fn read_env(name: &str) -> String {
    env::var(name).unwrap_or_else(|_| missing(name))
}

fn env_number(name: &str, default: u64) -> u64 {
    env::var(name)
        .ok()
        .and_then(|raw| raw.parse().ok())
        .unwrap_or(default)
}

fn ok(step: &str) {
    eprintln!("ok {step}");
}

fn fail(step: &str, reason: impl Display) -> ExitCode {
    println!("FAIL {step}: {reason}");
    ExitCode::FAILURE
}

fn event_reason(event: &ClientEvent) -> String {
    match event {
        ClientEvent::Connected => "connected".to_string(),
        ClientEvent::Disconnected { reason } => reason.clone(),
        ClientEvent::ConnectRefused { return_code } => format!("refused with code {return_code}"),
        ClientEvent::SubscriptionRefused { topic } => format!("subscription {topic} refused"),
    }
}

async fn wait_connected(client: &mut Client) -> Result<(), ExitCode> {
    match timeout(CONNECT_WAIT, client.events.recv()).await {
        Ok(Some(ClientEvent::Connected)) => Ok(()),
        Ok(Some(other)) => Err(fail("connect", event_reason(&other))),
        Ok(None) => Err(fail("connect", "client task ended")),
        Err(_elapsed) => Err(fail("connect", "no CONNACK within 10 s")),
    }
}

async fn recv_while(
    client: &mut Client,
    budget: Duration,
    step: &str,
    matches: impl Fn(&InboundMessage) -> bool + Send + Sync,
    miss: impl Display + Send + Sync,
) -> ExitCode {
    let outcome = timeout(budget, async {
        loop {
            match client.messages.recv().await {
                Some(message) if matches(&message) => return ExitCode::SUCCESS,
                Some(_) => {}
                None => return fail(step, "client task ended"),
            }
        }
    })
    .await;
    outcome.unwrap_or_else(|_elapsed| fail(step, miss))
}

async fn wait_mode(client: &mut Client, args: &[String], want_retain: bool) -> ExitCode {
    let topic = args[1].clone();
    let want: Vec<u8> = args
        .get(2)
        .map(|raw| raw.as_bytes().to_vec())
        .unwrap_or_default();
    let budget = Duration::from_millis(env_number("WAIT_TIMEOUT_MS", 5000));
    let miss = format!("no match on {topic} within {budget:?}");
    recv_while(
        client,
        budget,
        "wait",
        move |message| {
            message.topic == topic && message.payload == want && (!want_retain || message.retain)
        },
        miss,
    )
    .await
}

async fn publish_mode(client: &mut Client, args: &[String], want_retain: bool) -> ExitCode {
    let payload: &[u8] = args.get(2).map_or(b"", |raw| raw.as_bytes());
    let publish =
        match client
            .handle
            .publish(&args[1], payload.to_vec(), QoS::AtLeastOnce, want_retain)
        {
            PublishResult::Queued => Ok(()),
            PublishResult::Dropped => Err(fail("publish", "publish queue full")),
            PublishResult::Closed => Err(fail("publish", "client task ended")),
        };
    match publish {
        Ok(()) => {
            recv_while(
                client,
                ECHO_WAIT,
                "publish",
                |message| message.topic == args[1] && message.payload == payload,
                format!("{} was not echoed back within {ECHO_WAIT:?}", args[1]),
            )
            .await
        }
        Err(code) => code,
    }
}

async fn dump_mode(client: &mut Client) -> ExitCode {
    let budget = Duration::from_millis(env_number("DUMP_MS", 3000));
    let end = Instant::now() + budget;
    loop {
        let remaining = end.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return ExitCode::SUCCESS;
        }
        match timeout(remaining, client.messages.recv()).await {
            Ok(Some(message)) => {
                let payload = String::from_utf8_lossy(&message.payload);
                println!("{}\t{}\t{payload}", message.topic, u8::from(message.retain));
            }
            Ok(None) => return fail("dump", "client task ended"),
            Err(_elapsed) => return ExitCode::SUCCESS,
        }
    }
}

fn settings(mode: &str, args: &[String]) -> Settings {
    let topics: Vec<String> = match mode {
        "wait" | "pub" => vec![args[1].clone()],
        _ => read_env("DUMP_TOPICS")
            .split(',')
            .map(str::to_owned)
            .collect(),
    };
    Settings {
        broker_addr: read_env("MQTT_ADDR"),
        client_id: format!("corvette-livetest-check-{}", std::process::id()),
        username: Some(read_env("MQTT_USER")),
        password: Some(read_env("MQTT_PASSWORD")),
        subscriptions: topics.iter().map(|topic| topic.as_str().into()).collect(),
        ..Default::default()
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let Some(mode) = args.first().cloned() else {
        eprintln!("{USAGE}");
        return ExitCode::from(2);
    };
    if (matches!(mode.as_str(), "wait" | "pub") && args.len() < 2)
        || !matches!(mode.as_str(), "wait" | "pub" | "dump")
    {
        eprintln!("{USAGE}");
        return ExitCode::from(2);
    }
    let want_retain = args.get(3).is_some_and(|flag| flag == "retain");
    let mut client = Client::connect(settings(&mode, &args));
    if let Err(code) = wait_connected(&mut client).await {
        return code;
    }
    ok("connect");
    let code = match mode.as_str() {
        "wait" => wait_mode(&mut client, &args, want_retain).await,
        "pub" => publish_mode(&mut client, &args, want_retain).await,
        _ => dump_mode(&mut client).await,
    };
    client.handle.stop().await;
    code
}
