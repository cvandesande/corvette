//! Live check for a running broker: `QoS` 1 round trips, retained state and
//! refusal, with credentials supplied through the environment.

use std::env;
use std::fmt::Display;
use std::process::ExitCode;
use std::time::Duration;

use corvette_nvr::mqtt::client::{Client, ClientEvent, PublishResult, Settings};
use corvette_nvr::mqtt::packet::{LastWill, QoS};
use tokio::time::timeout;

const AVAILABILITY: &str = "corvette-livecheck/availability";
const ECHO: &str = "corvette-livecheck/echo";
const RETAINED: &str = "corvette-livecheck/retained";
const ONLINE: &[u8] = b"online";
const HELLO: &[u8] = b"hello";
const CONNECT_WAIT: Duration = Duration::from_secs(10);
const ROUNDTRIP_WAIT: Duration = Duration::from_secs(5);
const STOP_WAIT: Duration = Duration::from_secs(2);

fn missing(name: &str) -> ! {
    eprintln!("FAIL env: {name} not set");
    std::process::exit(2);
}

fn read_env(name: &str) -> String {
    env::var(name).unwrap_or_else(|_| missing(name))
}
fn ok(step: &str) {
    println!("ok {step}");
}
fn fail(step: &str, reason: impl Display) -> ExitCode {
    println!("FAIL {step}: {reason}");
    ExitCode::from(1)
}
fn event_reason(event: &ClientEvent) -> String {
    match event {
        ClientEvent::Connected => "connection dropped and reconnected".to_string(),
        ClientEvent::Disconnected { reason } => reason.clone(),
        ClientEvent::ConnectRefused { return_code } => format!("refused with code {return_code}"),
        ClientEvent::SubscriptionRefused { topic } => format!("subscription {topic} refused"),
    }
}
async fn wait_for(
    client: &mut Client,
    step: &str,
    topic: &str,
    want: &[u8],
) -> Result<(), ExitCode> {
    loop {
        let arrived = timeout(ROUNDTRIP_WAIT, client.messages.recv()).await;
        let Some(message) = arrived.unwrap_or_default() else {
            return Err(fail(step, "no matching publish echoed within 5 s"));
        };
        if message.topic == topic && message.payload.as_slice() == want {
            return Ok(());
        }
    }
}

fn publish(
    client: &Client,
    step: &str,
    topic: &str,
    payload: &[u8],
    retain: bool,
) -> Result<(), ExitCode> {
    let outcome = client
        .handle
        .publish(topic, payload.to_vec(), QoS::AtLeastOnce, retain);
    match outcome {
        PublishResult::Queued => Ok(()),
        PublishResult::Dropped => Err(fail(step, "publish queue full")),
        PublishResult::Closed => Err(fail(step, "client task ended")),
    }
}

#[tokio::main]
async fn main() -> Result<(), ExitCode> {
    let password = read_env("MQTT_PASSWORD");
    let expect_refused = env::var("MQTT_EXPECT_REFUSED").is_ok_and(|value| value == "1");
    let settings = Settings {
        broker_addr: read_env("MQTT_ADDR"),
        client_id: "corvette-livecheck".to_string(),
        username: Some(read_env("MQTT_USER")),
        password: Some(if expect_refused {
            format!("{password}-wrong")
        } else {
            password
        }),
        last_will: Some(LastWill {
            topic: AVAILABILITY.to_string(),
            payload: b"offline".to_vec(),
            qos: QoS::AtLeastOnce,
            retain: true,
        }),
        subscriptions: vec![ECHO.into(), AVAILABILITY.into()],
        ..Default::default()
    };
    let mut client = Client::connect(settings);
    if expect_refused {
        let outcome: Result<(), ExitCode> = match timeout(CONNECT_WAIT, client.events.recv()).await
        {
            Ok(Some(ClientEvent::ConnectRefused { return_code: 4 | 5 })) => {
                ok("refused");
                Ok(())
            }
            Ok(Some(ClientEvent::Connected)) => {
                Err(fail("refused", "broker accepted the wrong password"))
            }
            Ok(Some(other)) => Err(fail("refused", event_reason(&other))),
            Ok(None) => Err(fail("refused", "client task ended")),
            Err(_elapsed) => Err(fail("refused", "no CONNACK refusal within 10 s")),
        };
        client.handle.stop().await;
        return outcome;
    }
    match timeout(CONNECT_WAIT, client.events.recv()).await {
        Ok(Some(ClientEvent::Connected)) => ok("connect"),
        Ok(Some(other)) => return Err(fail("connect", event_reason(&other))),
        Ok(None) => return Err(fail("connect", "client task ended")),
        Err(_elapsed) => return Err(fail("connect", "no CONNACK within 10 s")),
    }
    // No PUBACK reaches callers, so the subscriptions loop the publishes back;
    // the stale retained clear makes the online echo below this run's.
    publish(&client, "availability", AVAILABILITY, &[], true)?;
    wait_for(&mut client, "availability", AVAILABILITY, &[]).await?;
    publish(&client, "availability", AVAILABILITY, ONLINE, true)?;
    wait_for(&mut client, "availability", AVAILABILITY, ONLINE).await?;
    ok("availability");
    publish(&client, "echo", ECHO, HELLO, false)?;
    wait_for(&mut client, "echo", ECHO, HELLO).await?;
    ok("echo");
    publish(&client, "clear", RETAINED, b"retained-check", true)?;
    publish(&client, "clear", RETAINED, &[], true)?;
    publish(&client, "clear", AVAILABILITY, &[], true)?;
    ok("clear");
    if timeout(STOP_WAIT, client.handle.stop()).await.is_err() {
        return Err(fail("stop", "stop did not return within 2 s"));
    }
    ok("stop");
    Ok(())
}
