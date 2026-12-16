//! A camera's newest picture: one ffmpeg child decodes the newest keyframe; a short-lived cache shares it.

use crate::api_server::decoder_pipe::{
    DECODE_PERMITS, MAX_CACHED_TOTAL_BYTES, PipeError, exit_failure, jpeg_output_args, read_capped,
    stderr_tail,
};
use crate::detect::{DEFAULT_RENDER_NODE, Decode};
use corvette_media_bridge::hls::MultiCameraHlsStore;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};
use tokio::io::{AsyncWrite, AsyncWriteExt};
use tokio::process::Command;
use tokio::sync::Semaphore;

pub const FRESH_WINDOW: Duration = Duration::from_secs(5);

/// The backstop kill for one decode, above every caller's own wait (route 5 s, publisher 2 s).
pub const DECODE_DEADLINE: Duration = Duration::from_secs(10);
const MAX_CACHED_STILLS: usize = 32;

/// The bridge's decodable bytes for one camera: init then newest finished segment, keyframe-start.
pub type PictureBytes = Arc<dyn Fn(&str) -> Option<Vec<u8>> + Send + Sync>;

#[must_use]
pub fn bridge_picture_source(window: Arc<MultiCameraHlsStore>) -> PictureBytes {
    Arc::new(move |camera| {
        window
            .newest_picture(camera)
            .map(|(init, segment)| [&init[..], &segment[..]].concat())
    })
}

#[derive(Clone, Debug)]
pub struct DecodeArm {
    pub decode: Decode,
    pub render_node: String,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct StillKey {
    camera: String,
    height: u32,
}

struct CachedStill {
    jpeg: Vec<u8>,
    at: Instant,
}

#[derive(Default)]
struct Cache {
    entries: HashMap<StillKey, CachedStill>,
    total_bytes: usize,
}

/// Serves one JPEG of each camera's newest keyframe.
///
/// One `picture` call spawns at most one ffmpeg child, killed and reaped on every exit path;
/// the cache and per-key gates are process-wide state shared by every caller of one instance.
pub struct WindowStills {
    program: PathBuf,
    fresh_window: Duration,
    decode_deadline: Duration,
    picture_bytes: PictureBytes,
    decode: HashMap<String, DecodeArm>,
    decode_permits: Semaphore,
    key_gates: Mutex<HashMap<StillKey, Arc<tokio::sync::Mutex<()>>>>,
    cache: Mutex<Cache>,
}

impl std::fmt::Debug for WindowStills {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WindowStills")
            .field("program", &self.program)
            .field("fresh_window", &self.fresh_window)
            .finish_non_exhaustive()
    }
}

impl WindowStills {
    /// `fresh_window` bounds how long a capture answers without re-decoding; zero re-decodes
    /// every call. `decode_deadline` bounds one child: one still running then is killed.
    #[must_use]
    pub fn new(
        program: &Path,
        fresh_window: Duration,
        decode_deadline: Duration,
        decode: HashMap<String, DecodeArm>,
        picture_bytes: PictureBytes,
    ) -> Self {
        Self {
            program: program.to_path_buf(),
            fresh_window,
            decode_deadline,
            picture_bytes,
            decode,
            decode_permits: Semaphore::const_new(DECODE_PERMITS),
            key_gates: Mutex::new(HashMap::new()),
            cache: Mutex::new(Cache::default()),
        }
    }

    pub(crate) async fn picture(&self, camera: &str, height: u32) -> Result<Vec<u8>, String> {
        if let Some(jpeg) = self.fresh(camera, height) {
            return Ok(jpeg);
        }
        let key = StillKey {
            camera: camera.to_owned(),
            height,
        };
        let gate = self.key_gate(&key);
        let _single_flight = gate.lock().await;
        if let Some(jpeg) = self.fresh(camera, height) {
            return Ok(jpeg);
        }
        let permit = self
            .decode_permits
            .acquire()
            .await
            .map_err(|_| "the decode slots are closed")?;
        let outcome = self.capture(camera, height).await;
        if let Ok(jpeg) = &outcome {
            self.store(&key, jpeg);
        }
        drop(permit);
        outcome
    }

    fn fresh(&self, camera: &str, height: u32) -> Option<Vec<u8>> {
        if self.fresh_window.is_zero() {
            return None;
        }
        let key = StillKey {
            camera: camera.to_owned(),
            height,
        };
        let cache = self.cache.lock().unwrap_or_else(PoisonError::into_inner);
        let fresh = cache
            .entries
            .get(&key)
            .filter(|still| still.at.elapsed() < self.fresh_window)
            .map(|still| still.jpeg.clone());
        drop(cache);
        fresh
    }

    fn store(&self, key: &StillKey, jpeg: &[u8]) {
        if jpeg.len() > MAX_CACHED_TOTAL_BYTES {
            return;
        }
        let mut cache = self.cache.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(old) = cache.entries.remove(key) {
            cache.total_bytes = cache.total_bytes.saturating_sub(old.jpeg.len());
        }
        while (cache.entries.len() >= MAX_CACHED_STILLS
            || cache.total_bytes.saturating_add(jpeg.len()) > MAX_CACHED_TOTAL_BYTES)
            && let Some(stalest) = cache
                .entries
                .iter()
                .min_by_key(|(_, still)| still.at)
                .map(|(key, _)| key.clone())
        {
            if let Some(evicted) = cache.entries.remove(&stalest) {
                cache.total_bytes = cache.total_bytes.saturating_sub(evicted.jpeg.len());
            }
        }
        cache.total_bytes = cache.total_bytes.saturating_add(jpeg.len());
        cache.entries.insert(
            key.clone(),
            CachedStill {
                jpeg: jpeg.to_vec(),
                at: Instant::now(),
            },
        );
    }

    /// One gate per camera and height, bounded by the camera set and heights up to 576.
    fn key_gate(&self, key: &StillKey) -> Arc<tokio::sync::Mutex<()>> {
        let mut gates = self
            .key_gates
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        Arc::clone(
            gates
                .entry(key.clone())
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))),
        )
    }

    async fn capture(&self, camera: &str, height: u32) -> Result<Vec<u8>, String> {
        let Some(bytes) = (self.picture_bytes)(camera) else {
            return Err(format!(
                "the live window holds no finished segment for camera {camera}"
            ));
        };
        let arm = self.decode.get(camera);
        let decode = arm.map_or(Decode::Cpu, |arm| arm.decode);
        let render_node = arm.map_or(DEFAULT_RENDER_NODE, |arm| arm.render_node.as_str());
        let program = self.program.clone();
        tokio::time::timeout(
            self.decode_deadline,
            decode_picture(&program, &bytes, decode, render_node, height),
        )
        .await
        .map_err(|_elapsed| {
            format!(
                "the decoder for {camera} ran past its {} s bound",
                self.decode_deadline.as_secs()
            )
        })?
    }
}

async fn decode_picture(
    program: &Path,
    bytes: &[u8],
    decode: Decode,
    render_node: &str,
    height: u32,
) -> Result<Vec<u8>, String> {
    let mut command = Command::new(program);
    command.args(["-hide_banner", "-loglevel", "error", "-nostdin"]);
    if decode == Decode::Vaapi {
        command.args([
            "-hwaccel_flags",
            "allow_profile_mismatch",
            "-hwaccel",
            "vaapi",
            "-hwaccel_device",
            render_node,
            "-hwaccel_output_format",
            "vaapi",
        ]);
    }
    command.arg("-i").arg("pipe:0");
    command.args(["-frames:v", "1"]);
    let filter = match decode {
        Decode::Vaapi => format!("hwdownload,format=nv12,scale=-2:{height}"),
        Decode::Cpu => format!("scale=-2:{height}"),
    };
    command.arg("-vf").arg(filter);
    command.args(jpeg_output_args());
    command.stdin(Stdio::piped());
    command.stdout(Stdio::piped());
    command.stderr(Stdio::piped());
    command.kill_on_drop(true);
    let mut child = command
        .spawn()
        .map_err(|err| format!("decoder did not start: {err}"))?;
    let stdin = child
        .stdin
        .take()
        .ok_or("the decoder child handed out no stdin pipe")?;
    let stdout = child
        .stdout
        .take()
        .ok_or("the decoder child handed out no stdout pipe")?;
    let stderr = child.stderr.take();
    let (fed, frame, detail) =
        tokio::join!(feed(stdin, bytes), read_capped(stdout), stderr_tail(stderr));
    let status = child
        .wait()
        .await
        .map_err(|err| format!("waiting for the decoder failed: {err}"))?;
    if let Err(err) = fed {
        let pipe_closed_after_one_frame = err.kind() == std::io::ErrorKind::BrokenPipe
            && status.success()
            && frame.as_ref().is_ok_and(|body| !body.is_empty());
        if !pipe_closed_after_one_frame {
            return Err(format!("feeding the decoder failed: {err}"));
        }
    }
    let frame = frame.map_err(|err| match err {
        PipeError::Io(detail) => format!("reading the decoder failed: {detail}"),
        PipeError::Overflow => "decoder answered more than 16 MiB".to_owned(),
    })?;
    if let Some(message) = exit_failure(status, &detail, &frame) {
        return Err(message);
    }
    Ok(frame)
}

async fn feed<W: AsyncWrite + Unpin>(mut stdin: W, bytes: &[u8]) -> std::io::Result<()> {
    stdin.write_all(bytes).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[tokio::test]
    async fn a_broken_pipe_without_a_frame_keeps_the_feed_failure() {
        let dir = std::env::temp_dir().join(format!("corvette-still-pipe-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("test directory");
        let stub = dir.join("exits-silent.sh");
        std::fs::write(&stub, "#!/bin/sh\nexit 0\n").expect("write stub");
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755))
            .expect("chmod stub");
        let window = vec![0_u8; 128 * 1024];
        let picture_bytes: PictureBytes = Arc::new(move |_camera| Some(window.clone()));
        let stills = WindowStills::new(
            &stub,
            Duration::ZERO,
            DECODE_DEADLINE,
            HashMap::new(),
            picture_bytes,
        );
        let outcome = stills.picture("front", 270).await;
        std::fs::remove_dir_all(&dir).ok();
        let Err(message) = outcome else {
            panic!("a silent early exit must fail the capture");
        };
        assert!(
            message.starts_with("feeding the decoder failed: "),
            "unexpected failure: {message}"
        );
    }
}
