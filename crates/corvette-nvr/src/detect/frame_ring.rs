//! The recent detector frames of one camera, kept while objects are confirmed so a later thread can fetch a frame by time; the runner writes and the review publisher reads.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

const MAX_AGE_MS: i64 = 15_000;
const MAX_BYTES: usize = 32 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq)]
pub struct RingObject {
    pub label: String,
    pub score: f64,
    pub edges: [i32; 4],
}

/// One kept frame: whole-millisecond time, size, the buffer shared rather than copied, and the objects confirmed and seen in it. Cloning shares the buffer through the `Arc`.
#[derive(Clone, Debug)]
pub struct RingFrame {
    pub time_ms: i64,
    pub width: u32,
    pub height: u32,
    pub data: Arc<Vec<u8>>,
    pub objects: Vec<RingObject>,
}

impl RingFrame {
    fn byte_len(&self) -> usize {
        self.data.len()
    }
}

#[derive(Debug, Default)]
struct RingContents {
    frames: VecDeque<RingFrame>,
    bytes: usize,
}

/// The recent frames of one camera, alive for the process: bounded to [`MAX_AGE_MS`] and [`MAX_BYTES`], oldest dropped first; no method holds the lock beyond its own body and every return shares buffers. The activity stamp is the camera's last motion-or-object second, the strip writer's cadence input.
#[derive(Debug)]
pub struct FrameRing {
    contents: Mutex<RingContents>,
    last_active_s: AtomicI64,
}

impl Default for FrameRing {
    fn default() -> Self {
        Self::new()
    }
}

impl FrameRing {
    #[must_use]
    pub fn new() -> Self {
        Self {
            contents: Mutex::new(RingContents::default()),
            last_active_s: AtomicI64::new(i64::MIN),
        }
    }

    /// A poisoned lock can only have interrupted one of these plain moves, so the contents stay usable.
    fn contents(&self) -> MutexGuard<'_, RingContents> {
        self.contents
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Keeps `frame`, dropping the oldest frames until the age and byte bounds hold again; a frame larger than the whole byte bound is not stored.
    pub fn push(&self, frame: RingFrame) {
        if frame.byte_len() > MAX_BYTES {
            return;
        }
        let mut contents = self.contents();
        prune_age(&mut contents, frame.time_ms);
        // The stored frame alone fits under `MAX_BYTES`, so this empties at most everything older.
        while contents.bytes.saturating_add(frame.byte_len()) > MAX_BYTES {
            if contents.frames.is_empty() {
                break;
            }
            drop_front(&mut contents);
        }
        contents.bytes = contents.bytes.saturating_add(frame.byte_len());
        contents.frames.push_back(frame);
    }

    pub fn prune(&self, now_ms: i64) {
        let mut contents = self.contents();
        prune_age(&mut contents, now_ms);
    }

    pub fn clear(&self) {
        let mut contents = self.contents();
        contents.frames.clear();
        contents.bytes = 0;
    }

    /// The frame whose time is closest to `time_ms` within `tolerance_ms`, the earlier one winning a tie; `None` when no frame qualifies.
    #[must_use]
    pub fn nearest(&self, time_ms: i64, tolerance_ms: i64) -> Option<RingFrame> {
        let Ok(tolerance) = u64::try_from(tolerance_ms) else {
            return None;
        };
        let contents = self.contents();
        contents
            .frames
            .iter()
            .map(|frame| (frame.time_ms.abs_diff(time_ms), frame))
            .filter(|(distance, _)| *distance <= tolerance)
            .min_by_key(|(distance, _)| *distance)
            .map(|(_, frame)| frame.clone())
    }

    #[must_use]
    pub fn since(&self, after_ms: i64) -> Vec<RingFrame> {
        self.contents()
            .frames
            .iter()
            .filter(|frame| frame.time_ms > after_ms)
            .cloned()
            .collect()
    }

    pub fn mark_active(&self, epoch_seconds: i64) {
        self.last_active_s.store(epoch_seconds, Ordering::Relaxed);
    }

    #[must_use]
    pub fn active_within(&self, now_seconds: i64, window_seconds: i64) -> bool {
        let last = self.last_active_s.load(Ordering::Relaxed);
        last != i64::MIN && now_seconds.saturating_sub(last) <= window_seconds
    }

    #[must_use]
    pub fn last_active_seconds(&self) -> i64 {
        self.last_active_s.load(Ordering::Relaxed)
    }
}

/// The only path that removes a frame, so the byte counter follows the stored frames exactly.
fn drop_front(contents: &mut RingContents) {
    if let Some(old) = contents.frames.pop_front() {
        contents.bytes = contents.bytes.saturating_sub(old.byte_len());
    }
}

fn prune_age(contents: &mut RingContents, now_ms: i64) {
    let cutoff = now_ms.saturating_sub(MAX_AGE_MS);
    while contents
        .frames
        .front()
        .is_some_and(|frame| frame.time_ms < cutoff)
    {
        drop_front(contents);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame_at(time_ms: i64, len: usize) -> RingFrame {
        RingFrame {
            time_ms,
            width: 160,
            height: 120,
            data: Arc::new(vec![0x80; len]),
            objects: Vec::new(),
        }
    }

    #[test]
    fn a_frame_older_than_the_age_bound_is_dropped_on_prune() {
        let ring = FrameRing::new();
        ring.push(frame_at(1_000, 160 * 120 * 3 / 2));
        ring.push(frame_at(20_000, 160 * 120 * 3 / 2));
        ring.prune(20_000);
        let kept: Vec<i64> = ring.since(i64::MIN).iter().map(|f| f.time_ms).collect();
        assert_eq!(kept, [20_000]);
    }

    #[test]
    fn the_byte_bound_drops_the_oldest_and_keeps_the_newest() {
        let ring = FrameRing::new();
        let each = 14 * 1024 * 1024;
        ring.push(frame_at(1, each));
        ring.push(frame_at(2, each));
        ring.push(frame_at(3, each));
        let kept: Vec<i64> = ring.since(i64::MIN).iter().map(|f| f.time_ms).collect();
        assert_eq!(kept, [2, 3]);
    }

    #[test]
    fn age_drops_free_bytes_so_a_normal_run_after_an_age_gap_is_kept_whole() {
        let ring = FrameRing::new();
        let big = 14 * 1024 * 1024;
        ring.push(frame_at(0, big));
        ring.push(frame_at(20_000, big));
        ring.push(frame_at(40_000, big));
        ring.push(frame_at(60_000, big));
        let small = 160 * 120 * 3 / 2;
        for step in 1..=50 {
            ring.push(frame_at(60_000 + step * 100, small));
        }
        let kept = ring.since(60_000);
        assert_eq!(
            kept.len(),
            50,
            "age drops free their bytes, so the byte bound does not evict a whole fresh run"
        );
        let stored_bytes: usize = kept.iter().map(RingFrame::byte_len).sum();
        assert_eq!(stored_bytes, 50 * small);
        assert!(stored_bytes <= MAX_BYTES);
    }

    #[test]
    fn a_frame_larger_than_the_whole_byte_bound_is_not_stored() {
        let ring = FrameRing::new();
        ring.push(frame_at(1, MAX_BYTES + 1));
        assert!(ring.since(i64::MIN).is_empty());
        ring.push(frame_at(2, 160 * 120 * 3 / 2));
        assert_eq!(ring.since(i64::MIN).len(), 1);
    }

    #[test]
    fn nearest_returns_nothing_outside_tolerance_and_the_earlier_frame_wins_a_tie() {
        let ring = FrameRing::new();
        ring.push(frame_at(1_000, 96));
        ring.push(frame_at(3_000, 96));
        assert_eq!(ring.nearest(2_000, 1_000).map(|f| f.time_ms), Some(1_000));
        assert_eq!(ring.nearest(2_500, 500).map(|f| f.time_ms), Some(3_000));
        assert!(ring.nearest(2_500, 100).is_none());
    }

    #[test]
    fn since_returns_newer_frames_oldest_first() {
        let ring = FrameRing::new();
        for time_ms in [100, 200, 300] {
            ring.push(frame_at(time_ms, 96));
        }
        let kept: Vec<i64> = ring.since(100).iter().map(|f| f.time_ms).collect();
        assert_eq!(kept, [200, 300]);
    }

    #[test]
    fn clear_empties_the_ring_and_frees_the_bytes() {
        let ring = FrameRing::new();
        ring.push(frame_at(1, 16 * 120 * 3 / 2));
        ring.clear();
        assert!(ring.since(i64::MIN).is_empty());
        ring.push(frame_at(2, 16 * 120 * 3 / 2));
        assert_eq!(ring.since(i64::MIN).len(), 1);
    }

    #[test]
    fn a_reader_alongside_a_fast_writer_never_sees_a_frame_whose_buffer_mismatches_its_size() {
        let ring = Arc::new(FrameRing::new());
        let writer_ring = Arc::clone(&ring);
        let writer = std::thread::spawn(move || {
            for time_ms in 0..3_000i64 {
                let (width, height): (u32, u32) = if time_ms % 2 == 0 {
                    (160, 120)
                } else {
                    (320, 240)
                };
                let len = width as usize * height as usize * 3 / 2;
                writer_ring.push(RingFrame {
                    time_ms,
                    width,
                    height,
                    data: Arc::new(vec![0x40; len]),
                    objects: Vec::new(),
                });
                writer_ring.prune(time_ms);
            }
        });
        let mut calls = 0;
        while calls < 10_000 {
            if let Some(frame) = ring.nearest(1_500, 60_000) {
                assert_eq!(
                    frame.data.len(),
                    frame.width as usize * frame.height as usize * 3 / 2
                );
            }
            for frame in ring.since(-1) {
                assert_eq!(
                    frame.data.len(),
                    frame.width as usize * frame.height as usize * 3 / 2
                );
            }
            calls += 1;
        }
        assert!(writer.join().is_ok(), "the writer thread ends");
    }
}
