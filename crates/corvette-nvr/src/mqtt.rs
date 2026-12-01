//! `MQTT` 3.1.1 client: a hand-written `packet` codec and a supervised,
//! reconnecting `client` task over plain TCP that resubscribes and
//! republishes unacknowledged messages across reconnects.

pub mod client;
pub mod discovery;
pub mod packet;
pub mod service;

#[cfg(any(test, feature = "fake-broker"))]
pub mod fake_broker;
