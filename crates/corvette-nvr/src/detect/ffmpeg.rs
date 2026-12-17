//! Builds the `ffmpeg` command that decodes one video input into raw detect frames.

use std::path::PathBuf;
use std::process::Stdio;

use tokio::process::Command;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decode {
    Cpu,
    Vaapi,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Input {
    Live { url: String },
    Segment { path: PathBuf },
}

pub const MAX_FRAME_BYTES: usize = 64 * 1024 * 1024;

pub const DEFAULT_RENDER_NODE: &str = "/dev/dri/renderD128";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SpecError {
    Size,
    Rate,
    TooLarge,
}

impl std::fmt::Display for SpecError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Size => f.write_str("frame size must be non-zero and even in both directions"),
            Self::Rate => f.write_str("frame rate must be non-zero"),
            Self::TooLarge => f.write_str("frame size is over the 67108864 byte limit"),
        }
    }
}

impl std::error::Error for SpecError {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameSpec {
    width: u32,
    height: u32,
    fps: u32,
    decode: Decode,
    frame_bytes: usize,
}

impl FrameSpec {
    /// # Errors
    /// Returns [`SpecError`] naming the first refused part: a size that is zero or odd, else a zero rate, else a frame over [`MAX_FRAME_BYTES`].
    pub fn new(width: u32, height: u32, fps: u32, decode: Decode) -> Result<Self, SpecError> {
        if width == 0 || height == 0 || !width.is_multiple_of(2) || !height.is_multiple_of(2) {
            return Err(SpecError::Size);
        }
        if fps == 0 {
            return Err(SpecError::Rate);
        }
        let half = u64::from(width).saturating_mul(u64::from(height)) / 2;
        let Some(bytes) = half
            .checked_mul(3)
            .and_then(|bytes| usize::try_from(bytes).ok())
        else {
            return Err(SpecError::TooLarge);
        };
        if bytes > MAX_FRAME_BYTES {
            return Err(SpecError::TooLarge);
        }
        Ok(Self {
            width,
            height,
            fps,
            decode,
            frame_bytes: bytes,
        })
    }

    #[must_use]
    pub const fn frame_bytes(self) -> usize {
        self.frame_bytes
    }

    #[must_use]
    pub const fn width(self) -> u32 {
        self.width
    }

    #[must_use]
    pub const fn height(self) -> u32 {
        self.height
    }

    #[must_use]
    pub const fn fps(self) -> u32 {
        self.fps
    }
}

pub fn decode_command(
    program: impl AsRef<std::ffi::OsStr>,
    input: &Input,
    spec: FrameSpec,
) -> Command {
    decode_command_with_render_node(program, input, spec, DEFAULT_RENDER_NODE)
}

/// Builds the command one camera's plan runs; the vaapi arm opens `render_node`.
pub fn decode_command_with_render_node(
    program: impl AsRef<std::ffi::OsStr>,
    input: &Input,
    spec: FrameSpec,
    render_node: &str,
) -> Command {
    let mut command = Command::new(program);
    command.args(["-hide_banner", "-loglevel", "error", "-nostdin"]);
    if spec.decode == Decode::Vaapi {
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
    match input {
        Input::Live { url } => command.args(["-rtsp_transport", "tcp"]).arg("-i").arg(url),
        Input::Segment { path } => command.arg("-i").arg(path),
    };
    let filter = match spec.decode {
        Decode::Cpu => format_args!(
            "fps={},scale={}:{},eq=gamma=1.4:gamma_weight=0.5",
            spec.fps, spec.width, spec.height
        )
        .to_string(),
        Decode::Vaapi => format_args!(
            "fps={},scale_vaapi=w={}:h={},hwdownload,format=nv12,eq=gamma=1.4:gamma_weight=0.5",
            spec.fps, spec.width, spec.height
        )
        .to_string(),
    };
    command
        .arg("-r")
        .arg(spec.fps.to_string())
        .arg("-vf")
        .arg(filter)
        .args(["-f", "rawvideo", "-pix_fmt", "yuv420p", "pipe:1"]);
    command.stdin(Stdio::null());
    command.stdout(Stdio::piped());
    command.stderr(Stdio::null());
    command
}
