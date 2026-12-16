//! Turns one camera's frame stream into the stored-piece tree: fragments land in a `.part` file, and a closed piece is synced and renamed into the visible tree before its index row is offered; with `staging` set that tree is the memory staging directory and no row is offered.

use crate::fmp4::{Fragmenter, InitSegmentTracker};
use crate::index::{IndexSenders, IndexWrite, PieceRow, SeqAllocator};
use crate::rtp_clock::VIDEO_CLOCK_RATE_HZ;
use crate::supervise::log_event;
use crate::utc::utc_parts;
use corvette_rtsp_client::depacketize::Frame as ClientFrame;
use std::fs::{self, File};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[derive(Clone, Debug)]
pub struct RecorderSettings {
    pub camera: String,
    pub root: PathBuf,
    pub piece_seconds: u32,
    /// The events-mode staging tree: the capture file and the finished piece live there and reach no index row.
    pub staging: Option<PathBuf>,
}

struct OpenPiece {
    part_path: PathBuf,
    file: File,
    fragmenter: Fragmenter,
    seq: u64,
    start_ms: i64,
    ticks: u64,
    bytes_written: usize,
    codec: &'static str,
    prev_ts: u32,
    last_step: i64,
}

const DISCONTINUOUS_TICKS: i64 = 2 * VIDEO_CLOCK_RATE_HZ as i64;

/// Writes one camera's pieces from frames handed to it by its owner; `clock` is read at each piece start, and dropping without `finish` leaves the open piece's `.part` file for the startup sweep.
pub struct PieceRecorder {
    settings: RecorderSettings,
    seqs: SeqAllocator,
    rows: IndexSenders,
    clock: Box<dyn Fn() -> i64 + Send>,
    tracker: InitSegmentTracker,
    open: Option<OpenPiece>,
    write_blocked: bool,
    captured: Option<crate::gate_pass::CapturedBytes>,
}

impl std::fmt::Debug for PieceRecorder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PieceRecorder")
            .field("camera", &self.settings.camera)
            .field("open_seq", &self.open.as_ref().map(|piece| piece.seq))
            .finish_non_exhaustive()
    }
}

impl PieceRecorder {
    #[must_use]
    pub fn new(
        settings: RecorderSettings,
        seqs: SeqAllocator,
        rows: IndexSenders,
        clock: Box<dyn Fn() -> i64 + Send>,
    ) -> Self {
        Self {
            settings,
            seqs,
            rows,
            clock,
            tracker: InitSegmentTracker::default(),
            open: None,
            write_blocked: false,
            captured: None,
        }
    }

    /// Routes closed staging pieces' byte counts into `captured` for the gated pressure sizing.
    #[must_use]
    pub fn with_captured(mut self, captured: crate::gate_pass::CapturedBytes) -> Self {
        self.captured = Some(captured);
        self
    }

    /// Returns the system time in milliseconds since the Unix epoch, saturating at both ends rather than failing.
    #[must_use]
    pub fn wall_clock_ms() -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| {
                i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX)
            })
    }

    /// Feeds every frame to the long-lived parameter-set tracker, then to the open piece or a start attempt; frames before the first keyframe of a camera whose parameter sets are known produce nothing.
    pub fn push(&mut self, frame: &ClientFrame) {
        self.tracker.observe(frame);
        let cut_ticks = self.cut_ticks();
        let Some(mut piece) = self.open.take() else {
            self.maybe_start(frame);
            return;
        };
        let Some(fragment) = piece.fragmenter.next(frame) else {
            self.open = Some(piece);
            return;
        };
        let step = i64::from(frame.timestamp.wrapping_sub(piece.prev_ts).cast_signed());
        if step < 0 || step > piece.last_step.saturating_add(DISCONTINUOUS_TICKS) {
            self.close_piece(piece);
            log_event(
                &self.settings.camera,
                "record-discontinuity",
                format_args!("step_ticks={step}"),
            );
            self.maybe_start(frame);
            return;
        }
        piece.prev_ts = frame.timestamp;
        piece.last_step = step.abs();
        if fragment.is_keyframe && piece.ticks >= cut_ticks {
            self.close_piece(piece);
            self.maybe_start(frame);
            return;
        }
        if let Err(error) = piece.file.write_all(&fragment.bytes) {
            let OpenPiece { part_path, .. } = piece;
            abandon_part(&part_path);
            self.note_write_failure(format_args!("write {}: {error}", part_path.display()));
            return;
        }
        piece.ticks = piece
            .ticks
            .saturating_add(u64::from(fragment.duration_ticks));
        piece.bytes_written = piece.bytes_written.saturating_add(fragment.bytes.len());
        self.open = Some(piece);
    }

    /// Closes the open piece the way a cut does; does nothing when none is open.
    pub fn finish(&mut self) {
        self.close_short();
    }

    /// Ends the open piece early with a normal cut's full close sequence; the piece's in-progress fragmenter is discarded with it, so only complete fragments reach disk and the next piece waits for a keyframe. Does nothing when none is open.
    pub fn close_short(&mut self) {
        if let Some(piece) = self.open.take() {
            self.close_piece(piece);
        }
    }

    fn cut_ticks(&self) -> u64 {
        u64::from(self.settings.piece_seconds).saturating_mul(u64::from(VIDEO_CLOCK_RATE_HZ))
    }

    fn maybe_start(&mut self, frame: &ClientFrame) {
        let mut fresh = Fragmenter::stored();
        let Some(fragment) = fresh.next(frame) else {
            return;
        };
        if !fragment.is_keyframe {
            return;
        }
        let Some(init) = self.tracker.current_init() else {
            return;
        };
        let Some(codec) = codec_from_init(&init) else {
            self.note_write_failure("codec");
            return;
        };
        let camera = &self.settings.camera;
        let Ok(seq) = self.seqs.next(camera) else {
            self.note_write_failure("sequence");
            return;
        };
        let start_ms = (self.clock)();
        let part_dir = match &self.settings.staging {
            Some(dir) => dir.join(camera),
            None => self.settings.root.join("recordings/.part"),
        };
        let part_path = part_dir.join(format!("{camera}-{seq}.mp4.part"));
        let opened = (|| -> std::io::Result<File> {
            fs::create_dir_all(&part_dir)?;
            let mut file = File::create_new(&part_path)?;
            file.write_all(&init)?;
            file.write_all(&fragment.bytes)?;
            Ok(file)
        })();
        let file = match opened {
            Ok(file) => file,
            Err(error) => {
                abandon_part(&part_path);
                self.note_write_failure(format_args!("start {}: {error}", part_path.display()));
                return;
            }
        };
        self.open = Some(OpenPiece {
            part_path,
            file,
            fragmenter: fresh,
            seq,
            start_ms,
            ticks: u64::from(fragment.duration_ticks),
            bytes_written: init.len().saturating_add(fragment.bytes.len()),
            codec,
            prev_ts: frame.timestamp,
            last_step: 0,
        });
    }

    fn close_piece(&mut self, piece: OpenPiece) {
        let OpenPiece {
            part_path,
            file,
            seq,
            start_ms,
            ticks,
            bytes_written,
            codec,
            ..
        } = piece;
        let duration_ms = ticks
            .saturating_mul(1_000)
            .div_euclid(u64::from(VIDEO_CLOCK_RATE_HZ));
        // dividing even the saturated span by the clock rate stays under i64::MAX
        let camera = &self.settings.camera;
        let end_ms = start_ms.saturating_add(duration_ms.cast_signed());
        let parts = utc_parts(start_ms);
        let date = format!("{:04}-{:02}-{:02}", parts.year, parts.month, parts.day);
        let hour = format!("{:02}", parts.hour);
        let block_dir = self
            .settings
            .root
            .join("recordings")
            .join(camera)
            .join(&date)
            .join(&hour);
        let (final_dir, final_name, block_tree) = self.settings.staging.as_ref().map_or_else(
            || {
                (
                    block_dir,
                    format!("{start_ms}-{seq}.mp4"),
                    Some((date, hour)),
                )
            },
            |dir| {
                (
                    dir.join(camera),
                    format!("{start_ms}-{seq}-{end_ms}.mp4"),
                    None,
                )
            },
        );
        let final_path = final_dir.join(&final_name);
        if let Err((step, error)) = close_and_move(file, &part_path, &final_dir, &final_path) {
            abandon_part(&part_path);
            self.note_write_failure(format_args!(
                "close {step} {} -> {}: {error}",
                part_path.display(),
                final_path.display()
            ));
            return;
        }
        if self.write_blocked {
            log_event(camera, "record-resumed", "");
            self.write_blocked = false;
        }
        let Some((date, hour)) = block_tree else {
            if let Some(captured) = &self.captured {
                captured.record(camera, end_ms, bytes_written as u64);
            }
            return;
        };
        let row = PieceRow {
            camera: camera.clone(),
            seq,
            start_ms,
            end_ms,
            duration_s: Duration::from_millis(duration_ms).as_secs_f64(),
            path: format!("recordings/{camera}/{date}/{hour}/{start_ms}-{seq}.mp4"),
            size_bytes: bytes_written as u64,
            codec: codec.to_owned(),
        };
        if self
            .rows
            .droppable
            .try_send(IndexWrite::Piece(row))
            .is_err()
        {
            log_event(camera, "record-index-queue-full", format!("seq={seq}"));
        }
    }

    fn note_write_failure(&mut self, detail: impl std::fmt::Display) {
        if self.write_blocked {
            return;
        }
        log_event(&self.settings.camera, "record-write-failed", detail);
        self.write_blocked = true;
    }
}

/// Removes an abandoned piece's own part file, the only file this recorder ever deletes.
fn abandon_part(part_path: &Path) {
    fs::remove_file(part_path).ok();
}

fn close_and_move(
    mut file: File,
    part_path: &Path,
    final_dir: &Path,
    final_path: &Path,
) -> Result<(), (&'static str, std::io::Error)> {
    file.flush().map_err(|source| ("flush", source))?;
    file.sync_all().map_err(|source| ("sync", source))?;
    drop(file);
    fs::create_dir_all(final_dir).map_err(|source| ("mkdir", source))?;
    fs::rename(part_path, final_path).map_err(|source| ("rename", source))
}

/// Reads the `stsd` sample-entry fourcc, the same field `crate::piece_walk::walk` reads, so a row's codec matches what the stored file itself declares.
fn codec_from_init(init: &[u8]) -> Option<&'static str> {
    // The fourcc sits 16 bytes after the `stsd` type field: version and flags, entry count, and the sample entry's own size come first.
    let fourcc = init
        .windows(4)
        .position(|window| window == *b"stsd")
        .and_then(|marker| init.get(marker.saturating_add(16)..marker.saturating_add(20)));
    match fourcc {
        Some(b"avc1") => Some("h264"),
        Some(b"hvc1" | b"hev1") => Some("h265"),
        Some(_) | None => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::Index;
    use corvette_rtsp_client::depacketize::Codec;
    use std::sync::atomic::{AtomicI64, Ordering};

    fn annex_b(nal: &[u8]) -> bytes::Bytes {
        let mut payload = Vec::with_capacity(nal.len().saturating_add(4));
        payload.extend_from_slice(&[0, 0, 0, 1]);
        payload.extend_from_slice(nal);
        bytes::Bytes::from(payload)
    }

    fn frame(codec: Codec, nal: &[u8]) -> ClientFrame {
        ClientFrame {
            codec,
            timestamp: 0,
            payload: annex_b(nal),
        }
    }

    const H265_VPS: &[u8] = &[
        0x40, 0x01, 0x0c, 0x01, 0xff, 0xff, 0x02, 0x20, 0x21, 0x42, 0x01, 0xf9,
    ];
    const H265_SPS: &[u8] = &[
        0x42, 0x01, 0x01, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0x60, 0x00, 0x00, 0x03, 0x00, 0x00,
        0x03, 0x00, 0x78,
    ];
    const H265_PPS: &[u8] = &[0x44, 0x01, 0xc0, 0xf0, 0x96, 0xc5];

    #[test]
    fn codec_reads_the_sample_entry_the_init_segment_carries() {
        let mut tracker = InitSegmentTracker::default();
        tracker.observe(&frame(Codec::H264, &[0x67, 0x42, 0xc0, 0x1f]));
        tracker.observe(&frame(Codec::H264, &[0x68, 0xce, 0x3c, 0x80]));
        let init = tracker.current_init().expect("SPS+PPS complete the set");
        assert_eq!(codec_from_init(&init), Some("h264"));

        let mut h265 = InitSegmentTracker::default();
        h265.observe(&frame(Codec::H265, H265_VPS));
        h265.observe(&frame(Codec::H265, H265_SPS));
        h265.observe(&frame(Codec::H265, H265_PPS));
        let init = h265.current_init().expect("VPS+SPS+PPS complete the set");
        assert_eq!(codec_from_init(&init), Some("h265"));

        assert_eq!(codec_from_init(b"no sample entry here"), None);
    }

    #[test]
    fn wall_clock_is_positive_now() {
        assert!(PieceRecorder::wall_clock_ms() > 0);
    }

    #[test]
    fn a_write_failure_streak_reports_only_its_first_entry() {
        let dir =
            std::env::temp_dir().join(format!("corvette-recorder-streak-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp directory created");
        let index = Index::open(&dir.join("index.sqlite"), &[("streak".to_owned(), 4)])
            .expect("index opens");
        let (droppable, _rx) = std::sync::mpsc::sync_channel(1);
        let (guaranteed, _guaranteed_rx) = std::sync::mpsc::channel();
        let rows = IndexSenders::from_parts(droppable, guaranteed);
        let counter = AtomicI64::new(0);
        let mut recorder = PieceRecorder::new(
            RecorderSettings {
                camera: "streak".to_owned(),
                root: dir.clone(),
                piece_seconds: 4,
                staging: None,
            },
            index.allocator(),
            rows,
            Box::new(move || counter.load(Ordering::SeqCst)),
        );
        recorder.note_write_failure("write");
        assert!(recorder.write_blocked);
        recorder.note_write_failure("close");
        assert!(recorder.write_blocked);
        std::fs::remove_dir_all(&dir).expect("temp directory removed");
    }
}
