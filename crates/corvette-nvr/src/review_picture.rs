//! Draws tracked-object boxes and labels on a detector I420 frame and encodes the frame as a JPEG.

use crate::api_server::range_still::DEFAULT_PROGRAM;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command};

const ENCODE_DEADLINE: Duration = Duration::from_secs(2);
const MAX_ENCODED_BYTES: usize = 16 * 1024 * 1024;
const MAX_DETAIL_BYTES: usize = 200;
const READ_CHUNK_BYTES: usize = 64 * 1024;
const ENCODE_QUALITY: &str = "2";
const SHRINK_QUALITY: &str = "4";
const LUMA_PEAK: u8 = 235; // studio luma range: 235 full white, 16 full black, 128 neutral chroma
const LUMA_BAR: u8 = 16;
const CHROMA_NEUTRAL: u8 = 128;
const BOX_THICKNESS: i64 = 2;
const GLYPH_ROWS: usize = 7; // glyph rows and columns are 7x5, drawn at 2x (see glyph())
const GLYPH_SCALE: i64 = 2;
const CHAR_WIDTH: i64 = 10;
const BAR_HEIGHT: i64 = 14;

/// Why one render call failed; each case carries a short fixed description in its [`Display`] text.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RenderError {
    BadInputLength,      // buffer is not width * height * 3 / 2 bytes
    SpawnFailed(String), // sanitized OS message
    TimedOut,            // child passed its deadline, killed and reaped
    ChildFailed(String), // bounded stderr snippet or a short reason
    OutputTooLarge,      // child answered more than 16 MiB
}

impl std::fmt::Display for RenderError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::BadInputLength => f.write_str("the buffer length is not width * height * 3 / 2"),
            Self::SpawnFailed(reason) => write!(f, "ffmpeg did not start: {reason}"),
            Self::TimedOut => f.write_str("ffmpeg ran past its 2 s deadline"),
            Self::ChildFailed(reason) => write!(f, "ffmpeg failed: {reason}"),
            Self::OutputTooLarge => f.write_str("ffmpeg answered more than 16 MiB"),
        }
    }
}

impl std::error::Error for RenderError {}

/// One tracked object to draw on a detector frame: label, detection score and box edges.
#[derive(Clone, Copy, Debug)]
pub struct Mark<'a> {
    pub label: &'a str,
    pub score: f64,
    pub edges: [i32; 4], // [x1, y1, x2, y2] in frame pixels; either corner first
}

/// Draws every mark on an I420 frame (Y plane first): a 2 px luma-235 box outline and a label
/// bar of `label NN%` — luma-16 background, luma-235 text, neutral chroma under the bar.
///
/// Never panics: boxes and bars clip to the frame, and a buffer whose length is not
/// `width * height * 3 / 2` is left untouched.
pub fn draw_marks(i420: &mut [u8], width: u32, height: u32, marks: &[Mark<'_>]) {
    let Some(mut frame) = Frame::new(i420, width, height) else {
        return;
    };
    for mark in marks {
        draw_mark(&mut frame, mark);
    }
}

/// Encodes one I420 frame as a JPEG through an ffmpeg `mjpeg` child (2 s deadline, 16 MiB cap).
///
/// # Errors
/// [`RenderError::BadInputLength`] for a wrong buffer length, before any child spawns;
/// [`RenderError::SpawnFailed`], [`RenderError::TimedOut`], [`RenderError::ChildFailed`]
/// or [`RenderError::OutputTooLarge`] for the child's own failures.
pub async fn encode_jpeg(i420: &[u8], width: u32, height: u32) -> Result<Vec<u8>, RenderError> {
    encode_jpeg_with(Path::new(DEFAULT_PROGRAM), i420, width, height).await
}

/// Re-encodes `jpeg` at `1 / divisor` of its width through the same child program and limits.
///
/// # Errors
/// [`RenderError::SpawnFailed`], [`RenderError::TimedOut`], [`RenderError::ChildFailed`]
/// or [`RenderError::OutputTooLarge`] for the child's own failures.
pub async fn shrink_jpeg(jpeg: &[u8], divisor: u32) -> Result<Vec<u8>, RenderError> {
    shrink_jpeg_with(Path::new(DEFAULT_PROGRAM), jpeg, divisor).await
}

async fn encode_jpeg_with(
    program: &Path,
    i420: &[u8],
    width: u32,
    height: u32,
) -> Result<Vec<u8>, RenderError> {
    if frame_byte_len(width, height) != Some(i420.len() as u64) {
        return Err(RenderError::BadInputLength);
    }
    let args = format!(
        "-f rawvideo -pix_fmt yuv420p -s {width}x{height} -i pipe:0 -frames:v 1 \
         -c:v mjpeg -q:v {ENCODE_QUALITY} -f image2pipe pipe:1"
    );
    run_child(program, &args, i420).await
}

async fn shrink_jpeg_with(
    program: &Path,
    jpeg: &[u8],
    divisor: u32,
) -> Result<Vec<u8>, RenderError> {
    let args = format!(
        "-f image2pipe -i pipe:0 -vf scale=iw/{divisor}:-2 -frames:v 1 \
         -c:v mjpeg -q:v {SHRINK_QUALITY} -f image2pipe pipe:1"
    );
    run_child(program, &args, jpeg).await
}

fn frame_byte_len(width: u32, height: u32) -> Option<u64> {
    let area = u64::from(width).checked_mul(u64::from(height))?;
    Some(area.checked_mul(3)?.div_euclid(2))
}

/// Spawns one bounded ffmpeg child: stdin is fed while stdout drains (the two pipes deadlock
/// otherwise), the whole call lives inside a deadline, and the child is waited on every path.
async fn run_child(program: &Path, args: &str, input: &[u8]) -> Result<Vec<u8>, RenderError> {
    let mut command = Command::new(program);
    command.args(["-hide_banner", "-loglevel", "error", "-nostdin"]);
    command.args(args.split_whitespace());
    command.stdin(Stdio::piped());
    command.stdout(Stdio::piped());
    command.stderr(Stdio::piped());
    command.kill_on_drop(true);
    let mut child = command
        .spawn()
        .map_err(|spawn| RenderError::SpawnFailed(sanitize(&spawn.to_string())))?;
    match tokio::time::timeout(ENCODE_DEADLINE, talk_to(&mut child, input)).await {
        Ok(outcome) => outcome,
        Err(_elapsed) => {
            child.start_kill().ok(); // a lost race with exit is fine; the wait follows either way
            child.wait().await.ok(); // the deadline already decided the outcome, so the status is dropped
            Err(RenderError::TimedOut)
        }
    }
}

async fn talk_to(child: &mut Child, input: &[u8]) -> Result<Vec<u8>, RenderError> {
    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| RenderError::SpawnFailed("the child has no stdin".to_owned()))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| RenderError::SpawnFailed("the child has no stdout".to_owned()))?;
    let stderr = child.stderr.take();
    let (fed, output, detail) = tokio::join!(
        pump(stdin, input),
        read_capped(stdout),
        stderr_snippet(stderr)
    );
    let frame = output?;
    fed.map_err(|write| RenderError::ChildFailed(sanitize(&write.to_string())))?;
    let status = child
        .wait()
        .await
        .map_err(|wait| RenderError::ChildFailed(sanitize(&wait.to_string())))?;
    if !status.success() {
        return Err(RenderError::ChildFailed(detail));
    }
    if frame.is_empty() {
        return Err(RenderError::ChildFailed("answered no bytes".to_owned()));
    }
    if !frame.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return Err(RenderError::ChildFailed(
            "answered a body that is not a JPEG".to_owned(),
        ));
    }
    Ok(frame)
}

async fn pump(mut stdin: ChildStdin, bytes: &[u8]) -> std::io::Result<()> {
    stdin.write_all(bytes).await // dropping stdin here closes the pipe so ffmpeg sees EOF
}

async fn read_capped(mut stdout: ChildStdout) -> Result<Vec<u8>, RenderError> {
    let mut body = Vec::new();
    let mut chunk = vec![0_u8; READ_CHUNK_BYTES];
    loop {
        let read = stdout
            .read(&mut chunk)
            .await
            .map_err(|read| RenderError::ChildFailed(sanitize(&read.to_string())))?;
        if read == 0 {
            return Ok(body);
        }
        if body.len().saturating_add(read) > MAX_ENCODED_BYTES {
            return Err(RenderError::OutputTooLarge);
        }
        body.extend(chunk.iter().take(read).copied());
    }
}

async fn stderr_snippet(stderr: Option<ChildStderr>) -> String {
    let Some(mut stderr) = stderr else {
        return String::new();
    };
    let mut tail = Vec::new();
    let mut chunk = vec![0_u8; 1024];
    while tail.len() < MAX_DETAIL_BYTES {
        let Ok(read) = stderr.read(&mut chunk).await else {
            break;
        };
        if read == 0 {
            break;
        }
        tail.extend(chunk.iter().take(read).copied());
    }
    sanitize(&String::from_utf8_lossy(&tail))
}

fn sanitize(snippet: &str) -> String {
    let mut text = String::new();
    for ch in snippet.chars() {
        if text.len() >= MAX_DETAIL_BYTES {
            break;
        }
        let clean = if ch.is_ascii_graphic() || ch == ' ' {
            ch
        } else {
            '?'
        };
        text.push(clean);
    }
    text.trim().to_owned()
}

fn label_text(label: &str, score: f64) -> String {
    let clamped = if score.is_nan() {
        0.0
    } else {
        score.clamp(0.0, 1.0)
    }; // NaN slips past clamp
    let percent = (clamped * 100.0).floor();
    format!("{label} {percent:.0}%")
}

#[derive(Clone, Copy)]
struct Rect {
    x0: i64,
    y0: i64,
    x1: i64,
    y1: i64,
}

impl Rect {
    const fn new(x0: i64, y0: i64, x1: i64, y1: i64) -> Self {
        Self { x0, y0, x1, y1 }
    }

    fn span_x(self, width: usize) -> Option<(usize, usize)> {
        Self::clip(self.x0, self.x1, width)
    }

    fn span_y(self, height: usize) -> Option<(usize, usize)> {
        Self::clip(self.y0, self.y1, height)
    }

    fn clip(lo: i64, hi: i64, limit: usize) -> Option<(usize, usize)> {
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let start = usize::try_from(lo.clamp(0, limit)).unwrap_or(usize::MAX);
        let end = usize::try_from(hi.clamp(0, limit)).unwrap_or(usize::MAX);
        (start < end).then_some((start, end))
    }
}

struct Frame<'a> {
    y: &'a mut [u8],
    u: &'a mut [u8],
    v: &'a mut [u8],
    width: usize,
    height: usize,
}

impl<'a> Frame<'a> {
    fn new(buffer: &'a mut [u8], width: u32, height: u32) -> Option<Self> {
        if frame_byte_len(width, height) != Some(u64::try_from(buffer.len()).ok()?) {
            return None;
        }
        let width = usize::try_from(width).ok()?;
        let height = usize::try_from(height).ok()?;
        let y_len = width.checked_mul(height)?;
        let uv_len = (width / 2).checked_mul(height / 2)?;
        let (y, rest) = buffer.split_at_mut_checked(y_len)?;
        let (u, v) = rest.split_at_mut_checked(uv_len)?;
        let v = v.split_at_mut_checked(uv_len)?.0;
        Some(Self {
            y,
            u,
            v,
            width,
            height,
        })
    }

    fn fill_luma(&mut self, area: Rect, value: u8) {
        let Some((left, right)) = area.span_x(self.width) else {
            return;
        };
        let Some((top, bottom)) = area.span_y(self.height) else {
            return;
        };
        for row in top..bottom {
            let start = row.saturating_mul(self.width).saturating_add(left);
            let line_end = start.saturating_add(right.saturating_sub(left));
            if let Some(line) = self.y.get_mut(start..line_end) {
                line.fill(value);
            }
        }
    }

    fn neutralize_chroma(&mut self, area: Rect) {
        let Some((left, right)) = area.span_x(self.width) else {
            return;
        };
        let Some((top, bottom)) = area.span_y(self.height) else {
            return;
        };
        let half_width = self.width / 2;
        if half_width == 0 {
            return;
        }
        for pixel_y in top..bottom {
            for pixel_x in left..right {
                let offset = (pixel_y / 2)
                    .saturating_mul(half_width)
                    .saturating_add(pixel_x / 2);
                if let Some(sample) = self.u.get_mut(offset) {
                    *sample = CHROMA_NEUTRAL;
                }
                if let Some(sample) = self.v.get_mut(offset) {
                    *sample = CHROMA_NEUTRAL;
                }
            }
        }
    }
}

fn draw_mark(frame: &mut Frame<'_>, mark: &Mark<'_>) {
    let [x1, y1, x2, y2] = mark.edges;
    let (xa, xb) = (i64::from(x1.min(x2)), i64::from(x1.max(x2)));
    let (ya, yb) = (i64::from(y1.min(y2)), i64::from(y1.max(y2)));
    frame.fill_luma(
        Rect::new(
            xa,
            ya,
            xb.saturating_add(1),
            ya.saturating_add(BOX_THICKNESS),
        ),
        LUMA_PEAK,
    );
    frame.fill_luma(
        Rect::new(
            xa,
            yb.saturating_sub(1),
            xb.saturating_add(1),
            yb.saturating_add(1),
        ),
        LUMA_PEAK,
    );
    frame.fill_luma(
        Rect::new(
            xa,
            ya,
            xa.saturating_add(BOX_THICKNESS),
            yb.saturating_add(1),
        ),
        LUMA_PEAK,
    );
    frame.fill_luma(
        Rect::new(
            xb.saturating_sub(1),
            ya,
            xb.saturating_add(1),
            yb.saturating_add(1),
        ),
        LUMA_PEAK,
    );

    let text = label_text(mark.label, mark.score);
    let bar_width = i64::try_from(text.chars().count())
        .unwrap_or(i64::MAX)
        .saturating_mul(CHAR_WIDTH);
    let bar_top = if ya >= BAR_HEIGHT {
        ya.saturating_sub(BAR_HEIGHT)
    } else if ya >= 0 {
        ya
    } else if yb >= 0 {
        0 // top edge off-frame: the bar sits on the frame's top row inside the box
    } else {
        ya // whole box above the frame: the clipped bar draws nothing
    };
    let bar = Rect::new(
        xa,
        bar_top,
        xa.saturating_add(bar_width),
        bar_top.saturating_add(BAR_HEIGHT),
    );
    frame.fill_luma(bar, LUMA_BAR);
    frame.neutralize_chroma(bar);
    for (column, letter) in text.chars().enumerate() {
        let origin_x = xa.saturating_add(
            i64::try_from(column)
                .unwrap_or(i64::MAX / CHAR_WIDTH)
                .saturating_mul(CHAR_WIDTH),
        );
        for (row, bits) in glyph(letter).iter().enumerate() {
            let origin_y =
                bar_top.saturating_add(i64::try_from(row).unwrap_or(0).saturating_mul(GLYPH_SCALE));
            for bit in 0..5_u32 {
                if bits & (0x10_u8 >> bit) != 0 {
                    let x = origin_x.saturating_add(i64::from(bit).saturating_mul(GLYPH_SCALE));
                    frame.fill_luma(
                        Rect::new(
                            x,
                            origin_y,
                            x.saturating_add(GLYPH_SCALE),
                            origin_y.saturating_add(GLYPH_SCALE),
                        ),
                        LUMA_PEAK,
                    );
                }
            }
        }
    }
}

/// A 5x7 glyph as seven rows, bit `0x10` the leftmost pixel; unknown characters are a block.
const fn glyph(letter: char) -> [u8; GLYPH_ROWS] {
    match letter {
        'A' => [0x0E, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        'B' => [0x1E, 0x11, 0x11, 0x1E, 0x11, 0x11, 0x1E],
        'C' => [0x0E, 0x11, 0x10, 0x10, 0x10, 0x11, 0x0E],
        'D' => [0x1E, 0x11, 0x11, 0x11, 0x11, 0x11, 0x1E],
        'E' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x1F],
        'F' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x10],
        'G' => [0x0F, 0x10, 0x10, 0x17, 0x11, 0x11, 0x0F],
        'H' => [0x11, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        'I' => [0x0E, 0x04, 0x04, 0x04, 0x04, 0x04, 0x0E],
        'J' => [0x07, 0x02, 0x02, 0x02, 0x02, 0x12, 0x0C],
        'K' => [0x11, 0x12, 0x14, 0x18, 0x14, 0x12, 0x11],
        'L' => [0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x1F],
        'M' => [0x11, 0x1B, 0x15, 0x15, 0x11, 0x11, 0x11],
        'N' => [0x11, 0x19, 0x15, 0x13, 0x11, 0x11, 0x11],
        'O' => [0x0E, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        'P' => [0x1E, 0x11, 0x11, 0x1E, 0x10, 0x10, 0x10],
        'Q' => [0x0E, 0x11, 0x11, 0x11, 0x15, 0x12, 0x0D],
        'R' => [0x1E, 0x11, 0x11, 0x1E, 0x14, 0x12, 0x11],
        'S' => [0x0F, 0x10, 0x10, 0x0E, 0x01, 0x01, 0x1E],
        'T' => [0x1F, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04],
        'U' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        'V' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x0A, 0x04],
        'W' => [0x11, 0x11, 0x11, 0x15, 0x15, 0x1B, 0x11],
        'X' => [0x11, 0x11, 0x0A, 0x04, 0x0A, 0x11, 0x11],
        'Y' => [0x11, 0x11, 0x0A, 0x04, 0x04, 0x04, 0x04],
        'Z' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x10, 0x1F],
        'a' => [0x00, 0x00, 0x0E, 0x01, 0x0F, 0x11, 0x0F],
        'b' => [0x08, 0x08, 0x0E, 0x11, 0x11, 0x11, 0x1E],
        'c' => [0x00, 0x00, 0x0E, 0x10, 0x10, 0x11, 0x0E],
        'd' => [0x01, 0x01, 0x0F, 0x11, 0x11, 0x11, 0x0F],
        'e' => [0x00, 0x00, 0x0E, 0x11, 0x1F, 0x10, 0x0E],
        'f' => [0x06, 0x09, 0x08, 0x1C, 0x08, 0x08, 0x08],
        'g' => [0x00, 0x0F, 0x11, 0x11, 0x0F, 0x01, 0x0E],
        'h' => [0x08, 0x08, 0x0E, 0x11, 0x11, 0x11, 0x11],
        'i' => [0x04, 0x00, 0x0C, 0x04, 0x04, 0x04, 0x0E],
        'j' => [0x02, 0x00, 0x06, 0x02, 0x02, 0x12, 0x0C],
        'k' => [0x08, 0x08, 0x09, 0x0A, 0x1C, 0x0A, 0x09],
        'l' => [0x08, 0x08, 0x08, 0x08, 0x08, 0x08, 0x08],
        'm' => [0x00, 0x00, 0x1A, 0x15, 0x15, 0x11, 0x11],
        'n' => [0x00, 0x00, 0x1E, 0x11, 0x11, 0x11, 0x11],
        'o' => [0x00, 0x00, 0x0E, 0x11, 0x11, 0x11, 0x0E],
        'p' => [0x00, 0x00, 0x1E, 0x11, 0x1E, 0x10, 0x10],
        'q' => [0x00, 0x00, 0x0F, 0x11, 0x0F, 0x01, 0x01],
        'r' => [0x00, 0x00, 0x16, 0x19, 0x10, 0x10, 0x10],
        's' => [0x00, 0x00, 0x0F, 0x10, 0x0E, 0x01, 0x1E],
        't' => [0x08, 0x08, 0x1C, 0x08, 0x08, 0x09, 0x06],
        'u' => [0x00, 0x00, 0x11, 0x11, 0x11, 0x13, 0x0D],
        'v' => [0x00, 0x00, 0x11, 0x11, 0x11, 0x0A, 0x04],
        'w' => [0x00, 0x00, 0x11, 0x11, 0x15, 0x1B, 0x11],
        'x' => [0x00, 0x00, 0x11, 0x0A, 0x04, 0x0A, 0x11],
        'y' => [0x00, 0x00, 0x11, 0x11, 0x0F, 0x01, 0x0E],
        'z' => [0x00, 0x00, 0x1F, 0x02, 0x04, 0x08, 0x1F],
        '0' => [0x0E, 0x11, 0x13, 0x15, 0x19, 0x11, 0x0E],
        '1' => [0x04, 0x0C, 0x04, 0x04, 0x04, 0x04, 0x0E],
        '2' => [0x0E, 0x11, 0x01, 0x02, 0x04, 0x08, 0x1F],
        '3' => [0x1F, 0x02, 0x04, 0x02, 0x01, 0x11, 0x0E],
        '4' => [0x02, 0x06, 0x0A, 0x12, 0x1F, 0x02, 0x02],
        '5' => [0x1F, 0x10, 0x1E, 0x01, 0x01, 0x11, 0x0E],
        '6' => [0x06, 0x08, 0x10, 0x1E, 0x11, 0x11, 0x0E],
        '7' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x08, 0x08],
        '8' => [0x0E, 0x11, 0x11, 0x0E, 0x11, 0x11, 0x0E],
        '9' => [0x0E, 0x11, 0x11, 0x0F, 0x01, 0x02, 0x0C],
        ' ' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00],
        '%' => [0x18, 0x18, 0x02, 0x04, 0x08, 0x03, 0x03],
        '_' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x1F],
        '-' => [0x00, 0x00, 0x00, 0x1F, 0x00, 0x00, 0x00],
        '.' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x0C, 0x0C],
        _ => [0x1F; GLYPH_ROWS],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    const W: u32 = 64;
    const H: u32 = 48;
    const Y_PLANE: usize = (W as usize) * (H as usize);
    const UV_PLANE: usize = (W as usize / 2) * (H as usize / 2);

    fn grey_frame() -> Vec<u8> {
        let mut frame = vec![128_u8; Y_PLANE + 2 * UV_PLANE];
        frame[Y_PLANE..].fill(200);
        frame
    }

    fn luma(frame: &[u8], x: usize, y: usize) -> u8 {
        frame[y.saturating_mul(W as usize).saturating_add(x)]
    }

    fn chroma(frame: &[u8], x: usize, y: usize) -> (u8, u8) {
        let offset = (y / 2).saturating_mul(W as usize / 2).saturating_add(x / 2);
        (
            frame[Y_PLANE.saturating_add(offset)],
            frame[Y_PLANE.saturating_add(UV_PLANE).saturating_add(offset)],
        )
    }

    fn mark(label: &'static str, score: f64, edges: [i32; 4]) -> Mark<'static> {
        Mark {
            label,
            score,
            edges,
        }
    }

    #[test]
    fn draws_box_edges_bar_and_neutralized_chroma_on_exact_pixels() {
        let mut frame = grey_frame();
        draw_marks(&mut frame, W, H, &[mark("a", 0.5, [10, 16, 50, 40])]);
        assert_eq!(luma(&frame, 10, 16), 235);
        assert_eq!(luma(&frame, 50, 16), 235);
        assert_eq!(luma(&frame, 30, 17), 235);
        assert_eq!(luma(&frame, 30, 39), 235);
        assert_eq!(luma(&frame, 30, 40), 235);
        assert_eq!(luma(&frame, 11, 30), 235);
        assert_eq!(luma(&frame, 49, 30), 235);
        assert_eq!(luma(&frame, 50, 30), 235);
        assert_eq!(luma(&frame, 30, 28), 128);
        assert_eq!(luma(&frame, 5, 14), 128);
        assert_eq!(luma(&frame, 25, 5), 16);
        assert_eq!(luma(&frame, 12, 2), 16);
        assert_eq!(luma(&frame, 32, 2), 235);
        assert_eq!(luma(&frame, 39, 3), 235);
        assert_eq!(chroma(&frame, 24, 6), (128, 128));
        assert_eq!(chroma(&frame, 30, 30), (200, 200));
    }

    #[test]
    fn boxes_clip_at_every_frame_edge_without_panicking() {
        let cases: [([i32; 4], usize, usize); 6] = [
            ([-5, 20, 20, 40], 0, 20),
            ([-5, 20, 20, 40], 0, 40),
            ([40, -40, 80, 20], 63, 20),
            ([10, -10, 40, 30], 10, 20), // below the top-row label bar
            ([10, 30, 40, 80], 10, 47),
            ([20, 20, 20, 20], 20, 20),
        ];
        for (edges, x, y) in cases {
            let mut frame = grey_frame();
            draw_marks(&mut frame, W, H, &[mark("", 0.0, edges)]);
            assert_eq!(luma(&frame, x, y), 235, "box {edges:?} pixel ({x},{y})");
        }
    }

    #[test]
    fn a_box_fully_outside_leaves_the_frame_untouched() {
        let frame = grey_frame();
        let mut drawn = frame.clone();
        draw_marks(
            &mut drawn,
            W,
            H,
            &[mark("car", 0.9, [-100, -100, -50, -50])],
        );
        assert_eq!(drawn, frame);
    }

    #[test]
    fn reversed_edges_draw_the_same_box() {
        let mut frame_a = grey_frame();
        let mut frame_b = grey_frame();
        draw_marks(&mut frame_a, W, H, &[mark("car", 0.75, [10, 20, 50, 40])]);
        draw_marks(&mut frame_b, W, H, &[mark("car", 0.75, [50, 40, 10, 20])]);
        assert_eq!(frame_a, frame_b);
        assert_eq!(luma(&frame_a, 50, 40), 235);
    }

    #[test]
    fn tiny_frames_draw_without_panicking() {
        let mut one = vec![128_u8; 1];
        draw_marks(&mut one, 1, 1, &[mark("5", 1.0, [0, 0, 0, 0])]);
        assert_eq!(one, vec![235]);
        let mut two = vec![128_u8; 6];
        two[4] = 200;
        two[5] = 200;
        draw_marks(&mut two, 2, 2, &[mark("5", 1.0, [0, 0, 1, 1])]);
        assert_eq!(&two[..4], &[235, 235, 235, 235]);
        assert_eq!(two[4], 128);
        assert_eq!(two[5], 128);
    }

    #[test]
    fn wrong_length_buffer_is_left_untouched() {
        for len in [0, 23, 25] {
            let mut buffer = vec![7_u8; len];
            draw_marks(&mut buffer, 4, 4, &[mark("x", 0.5, [0, 0, 3, 3])]);
            assert!(buffer.iter().all(|&byte| byte == 7), "len {len} changed");
        }
    }

    #[test]
    fn unknown_label_characters_draw_a_filled_block() {
        let mut frame = grey_frame();
        draw_marks(&mut frame, W, H, &[mark("é", 0.5, [10, 16, 50, 40])]);
        assert_eq!(luma(&frame, 12, 4), 235);
        assert_eq!(luma(&frame, 19, 15), 235);
        assert_eq!(luma(&frame, 25, 5), 16);
    }

    #[test]
    fn a_box_top_above_the_frame_labels_on_the_frame_top_row() {
        // straddling the top, and fully above with the bottom still visible
        for edges in [[10_i32, -10, 50, 40], [10, -40, 50, 8]] {
            let mut frame = grey_frame();
            draw_marks(&mut frame, W, H, &[mark("car", 0.5, edges)]);
            assert_eq!(luma(&frame, 12, 4), 235, "text for {edges:?}");
            assert_eq!(luma(&frame, 45, 5), 16, "bar background for {edges:?}");
            assert_eq!(
                chroma(&frame, 21, 2),
                (128, 128),
                "chroma under bar {edges:?}"
            );
        }
    }

    #[test]
    fn label_text_reports_whole_clamped_percent() {
        let cases = [
            (0.0_f64, "car 0%"),
            (0.924, "car 92%"),
            (1.0, "car 100%"),
            (1.7, "car 100%"),
            (-0.2, "car 0%"),
            (f64::NAN, "car 0%"),
            (f64::INFINITY, "car 100%"),
            (f64::NEG_INFINITY, "car 0%"),
        ];
        for (score, expected) in cases {
            assert_eq!(label_text("car", score), expected, "score {score}");
        }
    }

    fn tool_available(name: &str) -> bool {
        std::process::Command::new(name)
            .arg("-version")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok()
    }

    fn probe_size(path: &Path) -> (u32, u32) {
        let out = std::process::Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-select_streams",
                "v:0",
                "-show_entries",
                "stream=width,height",
                "-of",
                "csv=p=0",
            ])
            .arg(path)
            .output()
            .expect("ffprobe runs");
        assert!(
            out.status.success(),
            "ffprobe: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let line = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        let (width, height) = line.split_once(',').expect("width,height");
        (
            width.parse().expect("width"),
            height.parse().expect("height"),
        )
    }

    fn write_sleep_stub(seconds: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = std::env::temp_dir().join(format!("corvette-render-stub-{seconds}.sh"));
        std::fs::write(&path, format!("#!/bin/sh\nexec sleep {seconds}\n")).expect("write stub");
        let mut perms = std::fs::metadata(&path).expect("stub meta").permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&path, perms).expect("chmod stub");
        path
    }

    fn stub_running(seconds: &str) -> bool {
        let out = std::process::Command::new("ps")
            .args(["-eo", "args"])
            .output()
            .expect("ps runs");
        String::from_utf8_lossy(&out.stdout).contains(&format!("sleep {seconds}"))
    }

    #[tokio::test]
    async fn encode_rejects_wrong_length_before_spawning() {
        let buffer = vec![0_u8; 23];
        let error = encode_jpeg_with(Path::new("/nonexistent/render-stub"), &buffer, 4, 4)
            .await
            .expect_err("a wrong length is rejected");
        assert_eq!(error, RenderError::BadInputLength);
    }

    #[tokio::test]
    async fn missing_program_reports_spawn_failure() {
        let error = encode_jpeg_with(Path::new("/nonexistent/render-stub"), &[0_u8; 24], 4, 4)
            .await
            .expect_err("no such program");
        assert!(matches!(error, RenderError::SpawnFailed(_)), "{error}");
    }

    #[tokio::test]
    async fn child_past_the_deadline_is_killed_and_reaped() {
        let stub = write_sleep_stub("123456781");
        let started = std::time::Instant::now();
        let error = encode_jpeg_with(&stub, &[0_u8; 24], 4, 4)
            .await
            .expect_err("the stub never answers");
        assert_eq!(error, RenderError::TimedOut);
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "the deadline took {:?}",
            started.elapsed()
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(
            !stub_running("123456781"),
            "the timed-out child is still listed"
        );
        std::fs::remove_file(&stub).expect("remove stub");
    }

    #[tokio::test]
    async fn dropped_render_future_kills_its_child() {
        let stub = write_sleep_stub("123456782");
        let stub_arg = stub.clone();
        let task =
            tokio::spawn(async move { encode_jpeg_with(&stub_arg, &[0_u8; 24], 4, 4).await });
        let seen = std::time::Instant::now();
        while !stub_running("123456782") {
            assert!(
                seen.elapsed() <= Duration::from_secs(5),
                "the stub child did not start within 5 s"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        task.abort();
        let outcome = task.await.expect_err("the task was aborted");
        assert!(outcome.is_cancelled());
        let gone = std::time::Instant::now();
        while stub_running("123456782") {
            assert!(
                gone.elapsed() <= Duration::from_secs(5),
                "the dropped future left its child"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        std::fs::remove_file(&stub).expect("remove stub");
    }

    #[tokio::test]
    async fn encode_jpeg_answers_a_jpeg_that_decodes_at_the_frame_size() {
        if !tool_available("ffmpeg") || !tool_available("ffprobe") {
            eprintln!("skipping: ffmpeg or ffprobe is not on the PATH");
            return;
        }
        let frame = grey_frame();
        let jpeg = encode_jpeg(&frame, W, H).await.expect("encode");
        assert_eq!(&jpeg[..2], &[0xFF, 0xD8]);
        assert_eq!(&jpeg[jpeg.len() - 2..], &[0xFF, 0xD9]);
        let path = std::env::temp_dir().join("corvette-render-encode.jpg");
        std::fs::write(&path, &jpeg).expect("write jpeg");
        assert_eq!(probe_size(&path), (64, 48));
        std::fs::remove_file(&path).expect("remove jpeg");
    }

    #[tokio::test]
    async fn shrink_jpeg_halves_a_jpeg() {
        if !tool_available("ffmpeg") || !tool_available("ffprobe") {
            eprintln!("skipping: ffmpeg or ffprobe is not on the PATH");
            return;
        }
        let frame = grey_frame();
        let jpeg = encode_jpeg(&frame, W, H).await.expect("encode");
        let half = shrink_jpeg(&jpeg, 2).await.expect("shrink");
        let path = std::env::temp_dir().join("corvette-render-shrink.jpg");
        std::fs::write(&path, &half).expect("write shrunk jpeg");
        assert_eq!(probe_size(&path), (32, 24));
        std::fs::remove_file(&path).expect("remove jpeg");
    }

    #[tokio::test]
    async fn cap_boundary_accepts_exactly_16_mib_and_refuses_one_more() {
        for n in [MAX_ENCODED_BYTES, MAX_ENCODED_BYTES.saturating_add(1)] {
            let mut child = Command::new("sh")
                .args(["-c", &format!("head -c {n} /dev/zero")])
                .stdout(Stdio::piped())
                .spawn()
                .expect("head spawns");
            let stdout = child.stdout.take().expect("stdout is piped");
            let ok = read_capped(stdout).await.is_ok();
            assert_eq!(ok, n == MAX_ENCODED_BYTES, "n {n}");
            child.wait().await.ok();
        }
    }
}
