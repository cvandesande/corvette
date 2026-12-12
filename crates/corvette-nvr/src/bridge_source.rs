//! The bridge's binds and camera registrations, built in-process from the loaded camera file.

use std::collections::{BTreeMap, HashMap};
use std::net::{IpAddr, SocketAddr, ToSocketAddrs};

use crate::detect::{
    CameraConfig, Config, StreamAddressError, StreamKind, StreamSource, resolve_stream_credentials,
};
use corvette_media_bridge::config::{CameraSpec, Config as BridgeConfig};

/// Says why the camera file cannot build the bridge's binds or registrations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BridgeSourceError(String);

impl std::fmt::Display for BridgeSourceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for BridgeSourceError {}

impl From<StreamAddressError> for BridgeSourceError {
    fn from(error: StreamAddressError) -> Self {
        Self(error.to_string())
    }
}

/// Builds the bridge's three binds and its camera registrations from the loaded file.
///
/// Each camera with a `source` registers `main` under `<name>` and `sub` under
/// `<name>_sub`; cameras without a `source` register nothing. A host name is
/// resolved to an address here, once, before the bridge starts dialling.
///
/// # Errors
/// [`BridgeSourceError`] when a bind is absent, a host cannot be resolved, a port
/// is out of range, a secret cannot be answered, or two registrations claim one name.
pub fn bridge_config(
    file: &Config,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<BridgeConfig, BridgeSourceError> {
    let media = file.media.as_ref();
    let cameras = registrations(&file.cameras, env)?;
    Ok(BridgeConfig {
        rtsp_bind_addr: required_bind("rtsp_bind", media.and_then(|m| m.rtsp_bind))?,
        fmp4_ws_bind_addr: required_bind("fmp4_ws_bind", media.and_then(|m| m.fmp4_ws_bind))?,
        hls_bind_addr: required_bind("hls_bind", media.and_then(|m| m.hls_bind))?,
        cameras,
    })
}

fn required_bind(key: &str, bind: Option<SocketAddr>) -> Result<SocketAddr, BridgeSourceError> {
    bind.ok_or_else(|| BridgeSourceError(format!("camera file [media] is missing {key}")))
}

/// The bridge registrations one camera's enabled switch drives: its main registration and its `<name>_sub`, exactly as [`bridge_config`] registers them.
#[must_use]
pub fn camera_registrations(file: &Config) -> HashMap<String, Vec<String>> {
    let mut registrations = HashMap::new();
    for camera in &file.cameras {
        let Some(source) = &camera.source else {
            continue;
        };
        let mut names = Vec::new();
        if source.main.is_some() {
            names.push(camera.name.clone());
        }
        if source.sub.is_some() {
            names.push(format!("{}_sub", camera.name));
        }
        registrations.insert(camera.name.clone(), names);
    }
    registrations
}

/// The cameras' startup switch values in camera file order: the state file's entry where it has one, else the camera file's `enabled`. `states` is `None` when the state file exists but cannot be read, where every camera starts off, the same fail-closed reading the detection service makes.
#[must_use]
pub fn boot_switches(
    file: &Config,
    states: Option<&BTreeMap<String, bool>>,
) -> (Vec<String>, Vec<String>) {
    let mut on = Vec::new();
    let mut off = Vec::new();
    for camera in &file.cameras {
        if states.is_some_and(|states| states.get(&camera.name).copied().unwrap_or(camera.enabled))
        {
            on.push(camera.name.clone());
        } else {
            off.push(camera.name.clone());
        }
    }
    (on, off)
}

/// The bridge registrations to hold quiet at startup: every camera's startup value off — the state file's entry where it has one, else the camera file's `enabled`. `states` is `None` when the state file exists but cannot be read, where every camera starts off, the same fail-closed reading the detection service makes.
#[must_use]
pub fn off_at_boot(file: &Config, states: Option<&BTreeMap<String, bool>>) -> Vec<String> {
    let (_, off) = boot_switches(file, states);
    let mut quiet = Vec::new();
    for camera in &file.cameras {
        let Some(source) = &camera.source else {
            continue;
        };
        if !off.contains(&camera.name) {
            continue;
        }
        if source.main.is_some() {
            quiet.push(camera.name.clone());
        }
        if source.sub.is_some() {
            quiet.push(format!("{}_sub", camera.name));
        }
    }
    quiet
}

fn registrations(
    cameras: &[CameraConfig],
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<Vec<CameraSpec>, BridgeSourceError> {
    let mut specs = Vec::new();
    let mut producers: HashMap<String, String> = HashMap::new();
    for camera in cameras {
        let Some(source) = &camera.source else {
            continue;
        };
        if let Some(main) = &source.main {
            specs.push(camera_spec(
                &camera.name,
                StreamKind::Main,
                camera.name.clone(),
                main,
                &mut producers,
                env,
            )?);
        }
        if let Some(sub) = &source.sub {
            let name = format!("{}_sub", camera.name);
            specs.push(camera_spec(
                &camera.name,
                StreamKind::Sub,
                name,
                sub,
                &mut producers,
                env,
            )?);
        }
    }
    Ok(specs)
}

fn camera_spec(
    camera: &str,
    kind: StreamKind,
    name: String,
    stream: &StreamSource,
    producers: &mut HashMap<String, String>,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<CameraSpec, BridgeSourceError> {
    let producer = producer_label(camera, kind);
    if let Some(first) = producers.insert(name.clone(), producer.clone()) {
        return Err(BridgeSourceError(format!(
            "camera file names {name} for both {first} and {producer}"
        )));
    }
    let host = dial_address(camera, kind, stream).map_err(BridgeSourceError::from)?;
    let port = u16::try_from(stream.port).map_err(|_| {
        stream_refusal(
            camera,
            kind,
            "port",
            format!("{} is outside 1-65535", stream.port),
        )
    })?;
    let (username, password) = resolve_stream_credentials(camera, kind, stream, env)?;
    Ok(CameraSpec {
        name,
        host,
        port,
        path: stream.path.clone(),
        username: username.unwrap_or_default(),
        password: password.unwrap_or_default(),
        channel_capacity: None,
    })
}

fn dial_address(
    camera: &str,
    kind: StreamKind,
    stream: &StreamSource,
) -> Result<IpAddr, StreamAddressError> {
    if let Ok(address) = stream.host.parse::<IpAddr>() {
        return Ok(address);
    }
    (stream.host.as_str(), 0u16)
        .to_socket_addrs()
        .ok()
        .and_then(|mut addresses| addresses.next())
        .map(|address| address.ip())
        .ok_or_else(|| {
            stream_refusal(
                camera,
                kind,
                "host",
                format!("{} cannot be resolved", stream.host),
            )
        })
}

fn stream_refusal(
    camera: &str,
    kind: StreamKind,
    key: &'static str,
    rule: String,
) -> StreamAddressError {
    StreamAddressError {
        camera: camera.to_owned(),
        kind,
        key,
        rule,
    }
}

fn producer_label(camera: &str, kind: StreamKind) -> String {
    format!("camera {camera} {kind}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::detect::{CameraSource, DEFAULT_RENDER_NODE, Decode, MediaConfig};
    use std::path::PathBuf;
    use std::time::Duration;

    fn media() -> MediaConfig {
        MediaConfig {
            rtsp_bind: Some("127.0.0.1:8554".parse().unwrap()),
            fmp4_ws_bind: Some("127.0.0.1:8555".parse().unwrap()),
            hls_bind: Some("127.0.0.1:8556".parse().unwrap()),
        }
    }

    fn stream(host: &str) -> StreamSource {
        StreamSource {
            host: host.to_owned(),
            port: 554,
            path: "/live".to_owned(),
            username: String::new(),
            password: None,
            secret_env: None,
            secret_file: None,
        }
    }

    fn camera(name: &str, source: Option<CameraSource>) -> CameraConfig {
        CameraConfig {
            track: vec!["person".to_owned()],
            alert_labels: vec!["person".to_owned(), "car".to_owned()],
            name: name.to_owned(),
            display: name.to_owned(),
            order: 0,
            width: 640,
            height: 480,
            fps: 5,
            decode: Decode::Cpu,
            render_node: DEFAULT_RENDER_NODE.to_owned(),
            enabled: true,
            confirm_threshold: 0.7,
            area: None,
            source,
        }
    }

    fn file(media: Option<MediaConfig>, cameras: Vec<CameraConfig>) -> Config {
        Config {
            worker_socket: PathBuf::from("/unused/worker.sock"),
            labels: PathBuf::from("/unused/labels.txt"),
            deadline: Duration::from_secs(1),
            access: None,
            media,
            cameras,
            mqtt: None,
            web: None,
            log: crate::detect::LogConfig::default(),
        }
    }

    fn no_env(_: &str) -> Option<String> {
        None
    }

    const CANARY: &str = "p@ss:wor/d 1";

    fn owned(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| (*name).to_owned()).collect()
    }

    #[test]
    fn boot_switches_reads_the_state_entry_then_the_camera_file_value_and_all_off_when_unreadable()
    {
        let file = file(
            Some(media()),
            vec![
                camera("front", None),
                camera("living", None),
                CameraConfig {
                    track: vec!["person".to_owned()],
                    alert_labels: vec!["person".to_owned(), "car".to_owned()],
                    enabled: false,
                    ..camera("yard", None)
                },
            ],
        );
        let entries = BTreeMap::from([("living".to_owned(), false), ("yard".to_owned(), true)]);
        assert_eq!(
            boot_switches(&file, Some(&BTreeMap::new())),
            (owned(&["front", "living"]), owned(&["yard"])),
            "no entries leaves every camera file value in place"
        );
        assert_eq!(
            boot_switches(&file, Some(&entries)),
            (owned(&["front", "yard"]), owned(&["living"])),
            "an entry outranks the camera file value in both directions"
        );
        assert_eq!(
            boot_switches(&file, None),
            (Vec::new(), owned(&["front", "living", "yard"])),
            "the unreadable reading starts every camera off"
        );
    }

    #[test]
    fn off_at_boot_holds_quiet_both_registrations_of_a_camera_the_switch_leaves_off() {
        let pair = |host: &str| CameraSource {
            main: Some(stream(host)),
            sub: Some(stream(host)),
        };
        let file = file(
            Some(media()),
            vec![
                camera("front", Some(pair("192.0.2.10"))),
                camera("living", Some(pair("192.0.2.12"))),
            ],
        );
        let entries = BTreeMap::from([("living".to_owned(), false)]);
        assert_eq!(
            off_at_boot(&file, Some(&entries)),
            owned(&["living", "living_sub"]),
            "the off camera's main and sub registrations stay quiet"
        );
    }

    #[test]
    fn main_and_sub_register_under_their_names_with_the_media_binds() {
        let file = file(
            Some(media()),
            vec![camera(
                "front",
                Some(CameraSource {
                    main: Some(stream("192.0.2.10")),
                    sub: Some(stream("192.0.2.11")),
                }),
            )],
        );
        let built = bridge_config(&file, &no_env).expect("both streams register");
        assert_eq!(built.rtsp_bind_addr, "127.0.0.1:8554".parse().unwrap());
        assert_eq!(built.fmp4_ws_bind_addr, "127.0.0.1:8555".parse().unwrap());
        assert_eq!(built.hls_bind_addr, "127.0.0.1:8556".parse().unwrap());
        let names: Vec<&str> = built.cameras.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["front", "front_sub"]);
        assert_eq!(built.cameras[0].host.to_string(), "192.0.2.10");
        assert_eq!(built.cameras[0].port, 554);
        assert_eq!(built.cameras[1].host.to_string(), "192.0.2.11");
        assert_eq!(built.cameras[0].path, "/live");
        assert_eq!(built.cameras[0].channel_capacity, None);
    }

    #[test]
    fn username_and_inline_password_reach_the_spec_unchanged() {
        let mut main = stream("192.0.2.10");
        main.username = "admin".to_owned();
        main.password = Some(CANARY.to_owned());
        let file = file(
            Some(media()),
            vec![camera(
                "front",
                Some(CameraSource {
                    main: Some(main),
                    sub: None,
                }),
            )],
        );
        let built = bridge_config(&file, &no_env).expect("inline credentials");
        assert_eq!(built.cameras[0].username, "admin");
        assert_eq!(built.cameras[0].password, CANARY);
    }

    #[test]
    fn secret_env_resolves_through_the_lookup_and_refuses_without_a_value() {
        let mut main = stream("192.0.2.10");
        main.secret_env = Some("FRONT_SECRET".to_owned());
        let file = file(
            Some(media()),
            vec![camera(
                "front",
                Some(CameraSource {
                    main: Some(main),
                    sub: None,
                }),
            )],
        );
        let built = bridge_config(&file, &|name| {
            (name == "FRONT_SECRET").then(|| CANARY.to_owned())
        })
        .expect("the lookup answers");
        assert_eq!(built.cameras[0].password, CANARY);
        let error = bridge_config(&file, &no_env).expect_err("an unset variable refuses");
        let shown = error.to_string();
        assert!(shown.contains("camera front: source main"), "{shown}");
        assert!(shown.contains("secret_env"), "{shown}");
        assert!(!shown.contains(CANARY), "the value must stay out: {shown}");
        assert!(
            !format!("{error:?}").contains(CANARY),
            "Debug must not leak"
        );
    }

    #[test]
    fn a_missing_bind_names_the_key_and_carries_no_address() {
        let mut sparse = media();
        sparse.hls_bind = None;
        let sparse_file = file(
            Some(sparse),
            vec![camera(
                "front",
                Some(CameraSource {
                    main: Some(stream("192.0.2.10")),
                    sub: None,
                }),
            )],
        );
        let error = bridge_config(&sparse_file, &no_env).expect_err("an absent bind refuses");
        assert_eq!(
            error,
            BridgeSourceError("camera file [media] is missing hls_bind".to_owned())
        );
        let no_media = file(
            None,
            vec![camera(
                "front",
                Some(CameraSource {
                    main: Some(stream("192.0.2.10")),
                    sub: None,
                }),
            )],
        );
        assert!(
            bridge_config(&no_media, &no_env)
                .expect_err("no [media] refuses")
                .to_string()
                .contains("rtsp_bind")
        );
    }

    #[test]
    fn a_port_beyond_the_address_range_names_the_camera() {
        let mut main = stream("192.0.2.10");
        main.port = 70_000;
        let file = file(
            Some(media()),
            vec![camera(
                "front",
                Some(CameraSource {
                    main: Some(main),
                    sub: None,
                }),
            )],
        );
        let error = bridge_config(&file, &no_env).expect_err("an out-of-range port refuses");
        let shown = error.to_string();
        assert!(shown.contains("camera front"), "{shown}");
        assert!(shown.contains("port"), "{shown}");
    }

    #[test]
    fn an_unresolvable_host_names_the_camera_and_stream() {
        let file = file(
            Some(media()),
            vec![camera(
                "front",
                Some(CameraSource {
                    main: Some(stream("no-such-host.invalid")),
                    sub: None,
                }),
            )],
        );
        let error = bridge_config(&file, &no_env).expect_err("an unresolvable host aborts");
        let shown = error.to_string();
        assert!(shown.contains("camera front: source main"), "{shown}");
        assert!(shown.contains("host"), "{shown}");
    }

    #[test]
    fn a_host_name_resolves_once_to_a_loopback_address() {
        let file = file(
            Some(media()),
            vec![camera(
                "front",
                Some(CameraSource {
                    main: Some(stream("localhost")),
                    sub: None,
                }),
            )],
        );
        let built = bridge_config(&file, &no_env).expect("localhost resolves");
        assert!(
            built.cameras[0].host.is_loopback(),
            "{}",
            built.cameras[0].host
        );
    }

    #[test]
    fn a_camera_without_a_source_is_not_registered() {
        let file = file(Some(media()), vec![camera("off", None)]);
        let built = bridge_config(&file, &no_env).expect("zero cameras still bind");
        assert!(built.cameras.is_empty());
        assert_eq!(built.hls_bind_addr, "127.0.0.1:8556".parse().unwrap());
    }

    #[test]
    fn a_sub_name_colliding_with_a_camera_name_names_both() {
        let file = file(
            Some(media()),
            vec![
                camera(
                    "front",
                    Some(CameraSource {
                        main: Some(stream("192.0.2.10")),
                        sub: Some(stream("192.0.2.11")),
                    }),
                ),
                camera(
                    "front_sub",
                    Some(CameraSource {
                        main: Some(stream("192.0.2.12")),
                        sub: None,
                    }),
                ),
            ],
        );
        let error = bridge_config(&file, &no_env).expect_err("the collision refuses");
        let shown = error.to_string();
        assert!(shown.contains("front_sub"), "{shown}");
        assert!(shown.contains("camera front sub"), "{shown}");
        assert!(shown.contains("camera front_sub main"), "{shown}");
    }
}
