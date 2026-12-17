use corvette_nvr::detect::{
    Area, CameraConfig, CameraPlan, CameraSource, Config, DEFAULT_POLICY, DEFAULT_RENDER_NODE,
    Decode, FrameClock, FrameOutcome, PipelineCounters, PlanError, SharedLink, StreamSource,
    WorkerLink, stream_address, track_filters,
};
use corvette_nvr::track::{IdSource, ObjectFilter};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

static COUNTER: AtomicU32 = AtomicU32::new(0);

fn temp_dir(tag: &str) -> std::io::Result<PathBuf> {
    let dir = std::env::temp_dir().join(format!(
        "cplan-{tag}-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    fs::create_dir_all(&dir)?;
    Ok(dir)
}

fn labels_in(dir: &Path) -> std::io::Result<PathBuf> {
    let path = dir.join("labels.txt");
    fs::write(&path, "0 person\n")?;
    Ok(path)
}

fn config(labels: &Path) -> Config {
    Config {
        worker_socket: PathBuf::from("/no/such/dir/plan-worker.sock"),
        labels: labels.to_path_buf(),
        deadline: Duration::from_secs(5),
        access: None,
        media: None,
        mqtt: None,
        web: None,
        log: corvette_nvr::detect::LogConfig::default(),
        cameras: vec![front_camera()],
    }
}

fn front_camera() -> CameraConfig {
    CameraConfig {
        track: vec!["person".to_owned()],
        alert_labels: vec!["person".to_owned(), "car".to_owned()],
        name: "front".to_owned(),
        display: "front".to_owned(),
        order: 0,
        width: 640,
        height: 480,
        fps: 10,
        decode: Decode::Cpu,
        render_node: DEFAULT_RENDER_NODE.to_owned(),
        enabled: true,
        confirm_threshold: 0.7,
        source: None,
        area: None,
    }
}

const CANARY: &str = "p@ss:wor/d 1";

type SecretPair = (&'static str, &'static str);
type SecretRow = (&'static str, &'static [SecretPair], &'static str);

const fn no_secret(_: &str) -> Option<String> {
    None
}

fn env_lookup<'a>(pairs: &'a [(&str, &str)]) -> impl Fn(&str) -> Option<String> + 'a {
    move |name| {
        pairs
            .iter()
            .find(|(key, _)| *key == name)
            .map(|(_, value)| (*value).to_owned())
    }
}

fn plain_stream(host: &str, path: &str) -> StreamSource {
    StreamSource {
        host: host.to_owned(),
        port: 554,
        path: path.to_owned(),
        username: String::new(),
        password: None,
        secret_env: None,
        secret_file: None,
    }
}

fn secret_stream(host: &str, path: &str, variable: &str) -> StreamSource {
    StreamSource {
        host: host.to_owned(),
        port: 554,
        path: path.to_owned(),
        username: "u".to_owned(),
        password: None,
        secret_env: Some(variable.to_owned()),
        secret_file: None,
    }
}

fn camera_with_source(main: Option<StreamSource>, sub: Option<StreamSource>) -> CameraConfig {
    CameraConfig {
        track: vec!["person".to_owned()],
        alert_labels: vec!["person".to_owned(), "car".to_owned()],
        source: Some(CameraSource { main, sub }),
        ..front_camera()
    }
}

#[test]
fn the_resolved_dial_never_prints_its_secret() {
    let dir = temp_dir("secret-debug").expect("temp dir");
    let on_disk = dir.join("secret");
    fs::write(&on_disk, CANARY).expect("write secret");
    let forms = [
        StreamSource {
            username: "u".to_owned(),
            password: Some(CANARY.to_owned()),
            ..plain_stream("cam.example", "/live")
        },
        StreamSource {
            username: "u".to_owned(),
            secret_env: Some("CAM_SECRET".to_owned()),
            ..plain_stream("cam.example", "/live")
        },
        StreamSource {
            username: "u".to_owned(),
            secret_file: Some(on_disk.display().to_string()),
            ..plain_stream("cam.example", "/live")
        },
    ];
    for form in &forms {
        let camera = camera_with_source(Some(form.clone()), None);
        let address = stream_address(&camera, "", &|_| Some(CANARY.to_owned())).expect("the dial");
        let shown = format!("{address:?}");
        assert!(shown.contains("redacted"), "the address debug redacts");
        assert!(!shown.contains(CANARY), "canary in {shown}");
    }
}

fn dialed_url(
    plan: &CameraPlan,
    camera: &CameraConfig,
    restream_address: &str,
    lookup: &impl Fn(&str) -> Option<String>,
) -> Result<String, String> {
    let address =
        stream_address(camera, restream_address, lookup).map_err(|error| error.to_string())?;
    let mut factory = plan.command_factory(PathBuf::from("/usr/bin/ffmpeg"), &address);
    let args: Vec<String> = factory()
        .as_std()
        .get_args()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    args.windows(2)
        .find_map(|pair| match pair {
            [flag, url] if flag == "-i" => Some(url.clone()),
            _ => None,
        })
        .ok_or_else(|| "no input url after -i".to_owned())
}

#[test]
fn a_source_with_neither_stream_refuses_the_dial_naming_the_camera() {
    let camera = camera_with_source(None, None);
    let error = stream_address(&camera, "127.0.0.1:8554", &no_secret)
        .expect_err("a source with neither stream is refused");
    assert_eq!(
        error.to_string(),
        "camera front: source main: source: expected main or sub"
    );
}

fn missing_socket_link() -> SharedLink {
    SharedLink::new(WorkerLink::new(
        PathBuf::from("/no/such/dir/plan-worker.sock"),
        Duration::from_secs(5),
        DEFAULT_POLICY,
    ))
}

#[test]
fn a_valid_plan_builds_two_fresh_pipelines_and_steps_one_frame() {
    let dir = temp_dir("valid").expect("temp dir");
    let plan = CameraPlan::new(&config(&labels_in(&dir).expect("labels")), &front_camera())
        .expect("the plan");
    assert_eq!(plan.name(), "front");
    let spec = plan.spec();
    assert_eq!((spec.width(), spec.height(), spec.fps()), (640, 480, 10));
    let link = missing_socket_link();
    let mut first_ids = IdSource::default();
    let mut first = plan
        .pipeline(&mut first_ids, link.infer_handle("front"))
        .expect("the first pipeline");
    let mut second_ids = IdSource::default();
    let second = plan
        .pipeline(&mut second_ids, link.infer_handle("front"))
        .expect("the second pipeline");
    assert_eq!(second.counters(), PipelineCounters::default());
    // The seeded grid gives the startup frame its eight regions, so that frame reaches the worker socket too.
    let frame_bytes = spec.frame_bytes();
    let dark = vec![0u8; frame_bytes];
    let bright = vec![255u8; frame_bytes];
    let startup = first.step(0.0, &dark).expect("the startup frame steps");
    assert!(
        matches!(startup, FrameOutcome::InferenceUnavailable),
        "the startup regions reached the missing worker socket: {startup:?}"
    );
    let outcome = first
        .step(0.1, &bright)
        .expect("the motion frame steps through the missing worker socket");
    assert!(
        matches!(outcome, FrameOutcome::InferenceUnavailable),
        "the motion region reached the missing worker socket: {outcome:?}"
    );
    assert_eq!(
        first.counters(),
        PipelineCounters {
            frames_in: 2,
            frames_tracked: 0,
            frames_inference_failed: 2,
            inferences_run: 9,
            frames_without_region: 0,
        }
    );
    fs::remove_dir_all(&dir).expect("remove temp dir");
}

#[test]
fn the_plan_carries_the_live_clock() {
    let dir = temp_dir("clock").expect("temp dir");
    let plan = CameraPlan::new(&config(&labels_in(&dir).expect("labels")), &front_camera())
        .expect("the plan");
    assert_eq!(plan.clock(), FrameClock::live());
    fs::remove_dir_all(&dir).expect("remove temp dir");
}

#[test]
fn an_unreadable_labels_path_is_a_labels_error_that_names_the_path() {
    let dir = temp_dir("no-labels").expect("temp dir");
    let missing = dir.join("absent.txt");
    let error = CameraPlan::new(&config(&missing), &front_camera())
        .expect_err("a missing labels file fails the plan");
    assert!(matches!(error, PlanError::Labels(_)), "{error}");
    assert!(
        error.to_string().contains("absent.txt"),
        "the error names the path: {error}"
    );
    fs::remove_dir_all(&dir).expect("remove temp dir");
}

#[test]
fn a_malformed_labels_file_is_a_labels_error() {
    let dir = temp_dir("bad-labels").expect("temp dir");
    let labels = dir.join("labels.txt");
    fs::write(&labels, "0 person\nnope person\n").expect("write labels");
    let error = CameraPlan::new(&config(&labels), &front_camera())
        .expect_err("a malformed label list fails the plan");
    assert!(matches!(error, PlanError::Labels(_)), "{error}");
    fs::remove_dir_all(&dir).expect("remove temp dir");
}

#[test]
fn an_area_point_outside_the_pixel_range_is_an_area_error() {
    let dir = temp_dir("bad-area").expect("temp dir");
    let camera = CameraConfig {
        track: vec!["person".to_owned()],
        alert_labels: vec!["person".to_owned(), "car".to_owned()],
        name: "front".to_owned(),
        display: "front".to_owned(),
        order: 0,
        width: 640,
        height: 480,
        fps: 10,
        decode: Decode::Cpu,
        render_node: DEFAULT_RENDER_NODE.to_owned(),
        enabled: true,
        confirm_threshold: 0.7,
        source: None,
        area: Some(Area {
            name: "yard".to_owned(),
            // A point whose scaled pixel leaves i32: Config's own bounds refuse such a polygon, so the camera is built directly.
            polygon: vec![(0.0, 0.0), (1.0, 0.0), (1.0e10, 0.5)],
            pad_pixels: 0,
        }),
    };
    let error = CameraPlan::new(&config(&labels_in(&dir).expect("labels")), &camera)
        .expect_err("the refused polygon fails the plan");
    assert!(matches!(error, PlanError::Area(_)), "{error}");
    fs::remove_dir_all(&dir).expect("remove temp dir");
}

#[test]
fn a_frame_too_narrow_for_the_motion_shape_is_a_stage_error() {
    let dir = temp_dir("narrow").expect("temp dir");
    // Width 2 at height 1600: the motion frame scales the width to zero and the region stage refuses.
    let camera = CameraConfig {
        track: vec!["person".to_owned()],
        alert_labels: vec!["person".to_owned(), "car".to_owned()],
        name: "tall".to_owned(),
        display: "tall".to_owned(),
        order: 0,
        width: 2,
        height: 1600,
        fps: 10,
        decode: Decode::Cpu,
        render_node: DEFAULT_RENDER_NODE.to_owned(),
        enabled: true,
        confirm_threshold: 0.7,
        source: None,
        area: None,
    };
    let error = CameraPlan::new(&config(&labels_in(&dir).expect("labels")), &camera)
        .expect_err("the narrow frame fails the plan");
    assert!(matches!(error, PlanError::Stage("region")), "{error}");
    fs::remove_dir_all(&dir).expect("remove temp dir");
}

#[test]
fn the_decode_command_names_the_sub_stream_url_exactly_once() {
    let dir = temp_dir("command").expect("temp dir");
    let plan = CameraPlan::new(&config(&labels_in(&dir).expect("labels")), &front_camera())
        .expect("the plan");
    let address = stream_address(&front_camera(), "127.0.0.1:8554", &no_secret).expect("the dial");
    let mut factory = plan.command_factory(PathBuf::from("/usr/bin/ffmpeg"), &address);
    let url = "rtsp://127.0.0.1:8554/front_sub";
    let first = factory();
    assert_eq!(first.as_std().get_program(), "/usr/bin/ffmpeg");
    let args: Vec<String> = first
        .as_std()
        .get_args()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    assert_eq!(args.iter().filter(|arg| arg.as_str() == url).count(), 1);
    let second = factory();
    let second_args: Vec<String> = second
        .as_std()
        .get_args()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    assert_eq!(second_args, args);
    fs::remove_dir_all(&dir).expect("remove temp dir");
}

#[test]
fn a_vaapi_camera_plan_builds_the_gpu_command_on_its_render_node() {
    let dir = temp_dir("vaapi").expect("temp dir");
    let camera = CameraConfig {
        track: vec!["person".to_owned()],
        alert_labels: vec!["person".to_owned(), "car".to_owned()],
        decode: Decode::Vaapi,
        render_node: "/dev/dri/renderD129".to_owned(),
        ..front_camera()
    };
    let plan =
        CameraPlan::new(&config(&labels_in(&dir).expect("labels")), &camera).expect("the plan");
    let address = stream_address(&camera, "127.0.0.1:8554", &no_secret).expect("the dial");
    let mut factory = plan.command_factory(PathBuf::from("/usr/bin/ffmpeg"), &address);
    let args: Vec<String> = factory()
        .as_std()
        .get_args()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        args[0..4],
        ["-hide_banner", "-loglevel", "error", "-nostdin"]
    );
    assert_eq!(
        args[4..10],
        [
            "-hwaccel_flags",
            "allow_profile_mismatch",
            "-hwaccel",
            "vaapi",
            "-hwaccel_device",
            "/dev/dri/renderD129"
        ]
    );
    assert!(
        args.iter().any(|arg| arg
            == "fps=10,scale_vaapi=w=640:h=480,hwdownload,format=nv12,eq=gamma=1.4:gamma_weight=0.5"),
        "the plan scales on the GPU at its own size: {args:?}"
    );
    fs::remove_dir_all(&dir).expect("remove temp dir");
}

#[test]
fn the_plan_dials_the_sub_stream_then_main_then_the_restream_form() {
    let dir = temp_dir("dial").expect("temp dir");
    let plan = CameraPlan::new(&config(&labels_in(&dir).expect("labels")), &front_camera())
        .expect("the plan");
    let lookup = env_lookup(&[("CAM_SECRET", CANARY)]);
    let rows = [
        (
            "a camera without a source keeps today's restream address byte for byte",
            front_camera(),
            "127.0.0.1:8554",
            "rtsp://127.0.0.1:8554/front_sub",
        ),
        (
            "a camera with sub and main dials sub",
            camera_with_source(
                Some(secret_stream("cam-main", "/main", "CAM_SECRET")),
                Some(secret_stream("cam-sub", "/sub", "CAM_SECRET")),
            ),
            "",
            "rtsp://u:p%40ss%3Awor%2Fd%201@cam-sub:554/sub",
        ),
        (
            "a camera with only main dials main",
            camera_with_source(Some(plain_stream("cam-main", "/live")), None),
            "",
            "rtsp://cam-main:554/live",
        ),
    ];
    for (what, camera, restream_address, expected) in rows {
        assert_eq!(
            dialed_url(&plan, &camera, restream_address, &lookup).expect("the dial"),
            expected,
            "{what}"
        );
    }
    fs::remove_dir_all(&dir).expect("remove temp dir");
}

#[test]
fn two_cameras_in_one_config_dial_their_own_streams() {
    let dir = temp_dir("two-dials").expect("temp dir");
    let mut config = config(&labels_in(&dir).expect("labels"));
    let front = camera_with_source(
        Some(secret_stream("cam-front-main", "/main", "CAM_SECRET")),
        Some(secret_stream("cam-front-sub", "/sub", "CAM_SECRET")),
    );
    let back = camera_with_source(Some(plain_stream("cam-back", "/back")), None);
    config.cameras = vec![front.clone(), back];
    let plan = CameraPlan::new(&config, &front).expect("the plan");
    let lookup = env_lookup(&[("CAM_SECRET", CANARY)]);
    let expected = [
        "rtsp://u:p%40ss%3Awor%2Fd%201@cam-front-sub:554/sub",
        "rtsp://cam-back:554/back",
    ];
    for (camera, expected) in config.cameras.iter().zip(expected) {
        assert_eq!(
            dialed_url(&plan, camera, "", &lookup).expect("the dial"),
            expected
        );
    }
    fs::remove_dir_all(&dir).expect("remove temp dir");
}

#[test]
fn a_tracked_class_missing_from_the_map_is_refused_naming_the_class_and_the_map_names() {
    let dir = temp_dir("missing-class").expect("temp dir");
    let labels = dir.join("labels.txt");
    fs::write(&labels, "0 person\n1 dog\n").expect("write labels");
    let camera = CameraConfig {
        track: vec!["person".to_owned(), "kite".to_owned()],
        ..front_camera()
    };
    let error = CameraPlan::new(&config(&labels), &camera)
        .expect_err("a class the map does not name fails the plan");
    let message = error.to_string();
    assert!(matches!(error, PlanError::Track(_)), "{message}");
    assert!(message.contains("kite"), "names the class: {message}");
    assert!(
        message.contains("person") && message.contains("dog"),
        "the error lists the map's names: {message}"
    );
    fs::remove_dir_all(&dir).expect("remove temp dir");
}

#[test]
fn every_tracked_class_gets_exactly_one_filter_entry() {
    let dir = temp_dir("filter-entries").expect("temp dir");
    let labels = dir.join("labels.txt");
    fs::write(&labels, "0 person\n1 dog\n").expect("write labels");
    let camera = CameraConfig {
        track: vec!["person".to_owned(), "dog".to_owned()],
        ..front_camera()
    };
    CameraPlan::new(&config(&labels), &camera).expect("two tracked classes plan");
    let filters = track_filters(&camera.track);
    assert_eq!(
        filters.len(),
        camera.track.len(),
        "one entry per tracked class"
    );
    assert_eq!(
        filters.keys().collect::<Vec<_>>(),
        ["dog", "person"],
        "the entries are exactly the tracked classes"
    );
    let is_default = |filter: &ObjectFilter| *filter == ObjectFilter::default();
    assert!(
        filters.values().all(is_default),
        "every entry is the default filter"
    );
    fs::remove_dir_all(&dir).expect("remove temp dir");
}

#[test]
fn an_unset_or_empty_secret_variable_refuses_the_dial_naming_camera_and_key() {
    let rows: [SecretRow; 2] = [
        ("unset", &[("OTHER_SECRET", CANARY)], "variable is not set"),
        (
            "empty",
            &[("OTHER_SECRET", CANARY), ("CAM_SECRET", "")],
            "variable is empty",
        ),
    ];
    for (what, pairs, rule) in rows {
        let lookup = env_lookup(pairs);
        let camera =
            camera_with_source(Some(secret_stream("cam-main", "/live", "CAM_SECRET")), None);
        let error = stream_address(&camera, "", &lookup).expect_err("the refusal");
        assert_eq!(
            error.to_string(),
            format!("camera front: source main: secret_env: {rule}"),
            "{what}"
        );
        assert!(!error.to_string().contains(CANARY), "{what}");
    }
}
