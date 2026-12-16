//! The worker binary: command line and serve mode.
#![forbid(unsafe_code)]
#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unreachable,
    clippy::todo,
    clippy::unimplemented,
    clippy::indexing_slicing,
    clippy::string_slice,
    clippy::missing_asserts_for_indexing,
    clippy::let_underscore_must_use,
    clippy::arithmetic_side_effects
)]

use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::Write;
use std::os::unix::fs::{FileTypeExt as _, PermissionsExt as _};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use corvette_detect_worker::{
    NcnnEngine, ProcessExit, ServeEnd, model_load_line, model_name, serve,
};
use corvette_log::{Component, Level};
use corvette_ncnn::Device;

const USAGE: &str = "\
usage: corvette-detect-worker --param PATH --bin PATH --socket PATH
       --max-deadline-ms N [--device VALUE] [--log-level VALUE]
       corvette-detect-worker --help
exit codes:
     0  help
     2  usage error
     3  startup or runtime failure (device selection, model load, socket path refused or bind failed, the serve loop's I/O error)
    20  device lost
    21  request outlived its deadline
";

const EXIT_USAGE: u8 = 2;
const EXIT_STARTUP: u8 = 3;

enum Command {
    Help,
    Serve(ServeConfig),
}

struct ServeConfig {
    param: PathBuf,
    bin: PathBuf,
    socket: PathBuf,
    max_deadline_ms: u32,
    device: Option<String>,
    log_level: Level,
}

#[derive(Default)]
struct FlagSlots {
    param: Option<PathBuf>,
    bin: Option<PathBuf>,
    socket: Option<PathBuf>,
    max_deadline_ms: Option<u32>,
    device: Option<String>,
    log_level: Option<Level>,
}

impl FlagSlots {
    fn set_path(&mut self, name: &'static str, value: &OsStr) -> Result<(), String> {
        let previous = match name {
            "param" => self.param.replace(PathBuf::from(value)),
            "bin" => self.bin.replace(PathBuf::from(value)),
            "socket" => self.socket.replace(PathBuf::from(value)),
            other => return Err(format!("flag --{other} has no path slot")),
        };
        Self::reject(name, previous.as_ref())
    }

    fn set_deadline(&mut self, value: &OsStr) -> Result<(), String> {
        let text = text(value);
        match text.parse::<u32>() {
            Ok(0) | Err(_) => Err(format!(
                "flag --max-deadline-ms has value {text}, expected an integer of at least 1"
            )),
            Ok(number) => {
                let previous = self.max_deadline_ms.replace(number);
                Self::reject("max-deadline-ms", previous.as_ref())
            }
        }
    }

    fn set_device(&mut self, value: &OsStr) -> Result<(), String> {
        let text = text(value);
        if device_spec(&text).is_none() {
            return Err(format!(
                "flag --device has value {text}, expected cpu, default or a device index"
            ));
        }
        let previous = self.device.replace(text);
        Self::reject("device", previous.as_ref())
    }

    fn set_log_level(&mut self, value: &OsStr) -> Result<(), String> {
        let text = text(value);
        let level =
            Level::from_key(&text).map_err(|reason| format!("flag --log-level: {reason}"))?;
        let previous = self.log_level.replace(level);
        Self::reject("log-level", previous.as_ref())
    }

    fn reject<T>(name: &str, previous: Option<&T>) -> Result<(), String> {
        if previous.is_some() {
            return Err(format!("flag --{name} given twice"));
        }
        Ok(())
    }

    fn required_path(&self, name: &'static str) -> Result<PathBuf, String> {
        let slot = match name {
            "param" => &self.param,
            "bin" => &self.bin,
            "socket" => &self.socket,
            other => return Err(format!("flag --{other} has no path slot")),
        };
        slot.clone()
            .ok_or_else(|| format!("missing required flag --{name}"))
    }
}

fn main() -> ExitCode {
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    match parse(&args) {
        Err(message) => usage_error(&message),
        Ok(Command::Help) => {
            std::io::stdout().write_all(USAGE.as_bytes()).ok();
            ExitCode::SUCCESS
        }
        Ok(Command::Serve(config)) => {
            corvette_log::set_level(Component::Worker, config.log_level);
            run_serve(&config)
        }
    }
}

fn usage_error(message: &str) -> ExitCode {
    // stderr is the only channel a usage error has: a failed write has nowhere else to go.
    writeln!(std::io::stderr(), "corvette-detect-worker: {message}").ok();
    std::io::stderr().write_all(USAGE.as_bytes()).ok();
    ExitCode::from(EXIT_USAGE)
}

fn parse(args: &[OsString]) -> Result<Command, String> {
    if args.iter().any(|arg| arg.as_os_str() == "--help") {
        return Ok(Command::Help);
    }
    let mut slots = FlagSlots::default();
    let mut index = 0;
    while let Some(arg) = args.get(index) {
        let flag = text(arg);
        match flag.as_str() {
            "--param" => {
                slots.set_path("param", argument(args, index, &flag)?)?;
                index = index.saturating_add(2);
            }
            "--bin" => {
                slots.set_path("bin", argument(args, index, &flag)?)?;
                index = index.saturating_add(2);
            }
            "--socket" => {
                slots.set_path("socket", argument(args, index, &flag)?)?;
                index = index.saturating_add(2);
            }
            "--max-deadline-ms" => {
                slots.set_deadline(argument(args, index, &flag)?)?;
                index = index.saturating_add(2);
            }
            "--device" => {
                slots.set_device(argument(args, index, &flag)?)?;
                index = index.saturating_add(2);
            }
            "--log-level" => {
                slots.set_log_level(argument(args, index, &flag)?)?;
                index = index.saturating_add(2);
            }
            other => return Err(format!("unknown argument {other}")),
        }
    }
    Ok(Command::Serve(ServeConfig {
        param: slots.required_path("param")?,
        bin: slots.required_path("bin")?,
        socket: slots.required_path("socket")?,
        max_deadline_ms: slots
            .max_deadline_ms
            .ok_or("missing required flag --max-deadline-ms")?,
        device: slots.device,
        log_level: slots.log_level.unwrap_or(Level::Info),
    }))
}

fn argument<'a>(args: &'a [OsString], at: usize, flag: &str) -> Result<&'a OsStr, String> {
    args.get(at.saturating_add(1))
        .map(OsString::as_os_str)
        .ok_or_else(|| format!("flag {flag} needs a value"))
}

fn text(value: &OsStr) -> String {
    value.to_string_lossy().into_owned()
}

fn run_serve(config: &ServeConfig) -> ExitCode {
    let device = match select_device(config.device.as_deref().unwrap_or("default")) {
        Ok(device) => device,
        Err(reason) => {
            corvette_log::error(
                Component::Worker,
                format_args!("device selection failed: {reason}"),
            );
            return ExitCode::from(EXIT_STARTUP);
        }
    };
    let name = match device {
        Device::Cpu => None,
        Device::Vulkan { index } => Device::enumerate()
            .into_iter()
            .find(|info| info.index == index)
            .map(|info| info.name),
    };
    corvette_log::info(
        Component::Worker,
        format_device_line(device, name.as_deref()),
    );
    let started = std::time::Instant::now();
    let mut engine = match NcnnEngine::load(&config.param, &config.bin, device) {
        Ok(engine) => engine,
        Err(error) => {
            corvette_log::error(
                Component::Worker,
                format_args!("model load failed: {error}"),
            );
            return ExitCode::from(EXIT_STARTUP);
        }
    };
    let device_label = match device {
        Device::Cpu => "cpu".to_owned(),
        Device::Vulkan { index } => {
            format!("{index} {}", name.as_deref().unwrap_or("unknown"))
        }
    };
    let device_text = name.unwrap_or_else(|| "CPU".to_owned());
    corvette_log::info(
        Component::Worker,
        model_load_line(&config.param, &config.bin, &device_label, started.elapsed()),
    );
    let listener = match claim_socket(&config.socket) {
        Ok(listener) => listener,
        Err(reason) => {
            corvette_log::error(
                Component::Worker,
                format_args!("serving socket refused: {reason}"),
            );
            return ExitCode::from(EXIT_STARTUP);
        }
    };
    corvette_log::info(
        Component::Worker,
        format_args!(
            "ready {} {} ms",
            config.socket.display(),
            config.max_deadline_ms
        ),
    );
    let stop = AtomicBool::new(false);
    let _guard = StopOnDrop(&stop);
    let outcome = serve(
        &listener,
        &mut engine,
        &ProcessExit,
        &stop,
        Duration::from_millis(u64::from(config.max_deadline_ms)),
        &model_name(&config.param),
        &device_text,
    );
    match outcome {
        Ok(ServeEnd::Fatal(reason)) => exit_from_i32(reason.exit_code()),
        Ok(ServeEnd::Stopped) => ExitCode::SUCCESS,
        Err(error) => {
            corvette_log::error(Component::Worker, format_args!("serve failed: {error}"));
            ExitCode::from(EXIT_STARTUP)
        }
    }
}

fn select_device(spec: &str) -> Result<Device, String> {
    match spec {
        "cpu" => Ok(Device::Cpu),
        "default" => Device::select(None, false).map_err(|error| error.to_string()),
        raw => match raw.parse::<i32>() {
            Ok(index) if index >= 0 => {
                Device::select(Some(index), false).map_err(|error| error.to_string())
            }
            _ => Err(format!("value {raw} is not cpu, default or a device index")),
        },
    }
}

fn format_device_line(device: Device, name: Option<&str>) -> String {
    match device {
        Device::Cpu => "device cpu".to_string(),
        Device::Vulkan { index } => format!("device {index} {}", name.unwrap_or("unknown")),
    }
}

fn device_spec(text: &str) -> Option<()> {
    match text {
        "cpu" | "default" => Some(()),
        _ => text
            .parse::<i32>()
            .ok()
            .filter(|index| *index >= 0)
            .map(|_| ()),
    }
}

fn claim_socket(path: &Path) -> Result<UnixListener, String> {
    let stale = match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_socket() => true,
        Ok(meta) => {
            return Err(format!(
                "{} exists as {:?}",
                path.display(),
                meta.file_type()
            ));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => {
            return Err(format!(
                "{} could not be inspected: {error}",
                path.display()
            ));
        }
    };
    if stale && let Err(error) = fs::remove_file(path) {
        return Err(format!("{} could not be removed: {error}", path.display()));
    }
    let listener = UnixListener::bind(path)
        .map_err(|error| format!("{} bind failed: {error}", path.display()))?;
    // Chmod after bind as the service ipc socket does; both containers run
    // as one uid, and the deployment owns the socket directory's mode.
    if let Err(error) = fs::set_permissions(path, fs::Permissions::from_mode(0o600)) {
        fs::remove_file(path).ok(); // leave no socket behind the refused mode
        return Err(format!("{} chmod failed: {error}", path.display()));
    }
    Ok(listener)
}

struct StopOnDrop<'a>(&'a AtomicBool);

impl Drop for StopOnDrop<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

fn exit_from_i32(code: i32) -> ExitCode {
    u32::try_from(code).map_or(ExitCode::FAILURE, |wide| {
        u8::try_from(wide).map_or(ExitCode::FAILURE, ExitCode::from)
    })
}

#[cfg(test)]
mod tests {
    use super::{Device, claim_socket, format_device_line, parse};
    use std::ffi::OsString;
    use std::fs;
    use std::os::unix::fs::PermissionsExt as _;
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn args_with(tail: &[&str]) -> Vec<OsString> {
        [
            "--param",
            "p",
            "--bin",
            "b",
            "--socket",
            "s",
            "--max-deadline-ms",
            "1000",
        ]
        .into_iter()
        .chain(tail.iter().copied())
        .map(OsString::from)
        .collect()
    }

    #[test]
    fn parse_takes_the_log_level_flag_and_names_a_bad_level() {
        assert!(parse(&args_with(&[])).is_ok(), "the level flag is optional");
        for level in ["error", "warn", "info", "debug", "trace"] {
            assert!(
                parse(&args_with(&["--log-level", level])).is_ok(),
                "{level} is a level name"
            );
        }
        let Err(refusal) = parse(&args_with(&["--log-level", "loud"])) else {
            panic!("loud is not a level name");
        };
        assert!(refusal.contains("--log-level"), "{refusal}");
    }

    struct TempDir(PathBuf);

    impl Drop for TempDir {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).ok();
        }
    }

    #[test]
    fn the_socket_file_is_bound_at_mode_0600() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock past the unix epoch")
            .subsec_nanos();
        let dir = TempDir(std::env::temp_dir().join(format!(
            "corvette-worker-sock-{}-{nonce}",
            std::process::id()
        )));
        fs::create_dir(&dir.0).expect("temp dir created");
        let socket = dir.0.join("worker.sock");
        let _listener = claim_socket(&socket).expect("socket bound");
        let mode = fs::symlink_metadata(&socket)
            .expect("socket metadata")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600, "socket file mode");
    }

    #[test]
    fn the_startup_line_names_the_selected_device() {
        let cpu = format_device_line(Device::Cpu, None);
        let gpu = format_device_line(Device::Vulkan { index: 1 }, Some("AMD Radeon RX 560"));
        assert_eq!(cpu, "device cpu");
        assert_eq!(gpu, "device 1 AMD Radeon RX 560");
    }
}
