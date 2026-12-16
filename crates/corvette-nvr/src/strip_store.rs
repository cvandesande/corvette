//! Strip minute files: append-only `[wall-clock ms][jpeg length][jpeg bytes]` records, found by hopping their own lengths.

use corvette_media_bridge::utc::utc_parts;
use std::fs::{File, OpenOptions, create_dir_all};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

const RECORD_HEADER_LEN: u64 = 12;
const MS_PER_HOUR: i64 = 3_600_000;
const MS_PER_MINUTE: i64 = 60_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AppendOutcome {
    Written,
    DroppedStale,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StripRecord {
    pub wall_ms: i64,
    pub jpeg: Vec<u8>,
}

fn minute_parts(root: &Path, camera: &str, wall_ms: i64) -> (PathBuf, String) {
    let parts = utc_parts(wall_ms);
    let minute = wall_ms.rem_euclid(MS_PER_HOUR) / MS_PER_MINUTE;
    let date = format!("{:04}-{:02}-{:02}", parts.year, parts.month, parts.day);
    let mut dir = root.join("strip").join(camera);
    dir.push(date);
    dir.push(format!("{:02}", parts.hour));
    (dir, format!("{minute:02}.strip"))
}

#[must_use]
pub fn minute_path(root: &Path, camera: &str, wall_ms: i64) -> PathBuf {
    let (dir, name) = minute_parts(root, camera, wall_ms);
    dir.join(name)
}

/// Appends a record to its minute file, dropping an incomplete tail record first; a record not later than the stored tail is dropped whole, leaving the file bytes identical.
///
/// # Errors
///
/// Any file system failure opening, reading or writing the minute file, or a jpeg
/// too long for a `u32` length prefix.
pub fn append(root: &Path, camera: &str, wall_ms: i64, jpeg: &[u8]) -> io::Result<AppendOutcome> {
    let (dir, name) = minute_parts(root, camera, wall_ms);
    create_dir_all(&dir)?;
    let path = dir.join(name);
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)?;
    let (tail_end, stored) = walk(&mut file)?;
    if stored.last().is_some_and(|last| wall_ms <= last.wall_ms) {
        return Ok(AppendOutcome::DroppedStale);
    }
    let jpeg_len = u32::try_from(jpeg.len()).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "jpeg too long for a record prefix",
        )
    })?;
    file.seek(SeekFrom::Start(tail_end))?;
    file.set_len(tail_end)?;
    file.write_all(&wall_ms.to_le_bytes())?;
    file.write_all(&jpeg_len.to_le_bytes())?;
    file.write_all(jpeg)?;
    Ok(AppendOutcome::Written)
}

/// # Errors
pub fn read_range(
    root: &Path,
    camera: &str,
    start_ms: i64,
    end_ms: i64,
) -> io::Result<Vec<StripRecord>> {
    let mut records = Vec::new();
    let last_minute = end_ms.div_euclid(MS_PER_MINUTE);
    let mut minute = start_ms.div_euclid(MS_PER_MINUTE);
    while minute <= last_minute {
        if let Some(minute_wall) = minute.checked_mul(MS_PER_MINUTE) {
            let opened = match File::open(minute_path(root, camera, minute_wall)) {
                Ok(file) => Some(file),
                Err(missing) if missing.kind() == io::ErrorKind::NotFound => None,
                Err(failed) => return Err(failed),
            };
            if let Some(mut file) = opened {
                let (_, stored) = walk(&mut file)?;
                records.extend(
                    stored
                        .into_iter()
                        .filter(|record| record.wall_ms >= start_ms && record.wall_ms <= end_ms),
                );
            }
        }
        minute = minute.saturating_add(1);
    }
    Ok(records)
}

/// # Errors
pub fn read_nearest(
    root: &Path,
    camera: &str,
    wall_ms: i64,
    within_ms: u64,
) -> io::Result<Option<StripRecord>> {
    let too_large = || io::Error::new(io::ErrorKind::InvalidInput, "lookup beyond i64 range");
    let tolerance = i64::try_from(within_ms).map_err(|_| too_large())?;
    let start = wall_ms.checked_sub(tolerance).ok_or_else(too_large)?;
    let end = wall_ms.checked_add(tolerance).ok_or_else(too_large)?;
    let mut nearest: Option<(u64, StripRecord)> = None;
    for record in read_range(root, camera, start, end)? {
        let distance = record.wall_ms.abs_diff(wall_ms);
        if distance < nearest.as_ref().map_or(u64::MAX, |(best, _)| *best) {
            nearest = Some((distance, record));
        }
    }
    Ok(nearest.map(|(_, record)| record))
}

fn walk(file: &mut File) -> io::Result<(u64, Vec<StripRecord>)> {
    let file_len = file.metadata()?.len();
    let mut cursor = 0u64;
    let mut records = Vec::new();
    let mut ms_bytes = [0u8; 8];
    let mut len_bytes = [0u8; 4];
    while let Some(body_room) = file_len
        .saturating_sub(cursor)
        .checked_sub(RECORD_HEADER_LEN)
    {
        file.seek(SeekFrom::Start(cursor))?;
        file.read_exact(&mut ms_bytes)?;
        file.read_exact(&mut len_bytes)?;
        let jpeg_len = u64::from(u32::from_le_bytes(len_bytes));
        if jpeg_len > body_room {
            break;
        }
        let Ok(body_len) = usize::try_from(jpeg_len) else {
            break;
        };
        let mut jpeg = vec![0u8; body_len];
        file.read_exact(&mut jpeg)?;
        records.push(StripRecord {
            wall_ms: i64::from_le_bytes(ms_bytes),
            jpeg,
        });
        cursor = cursor
            .saturating_add(RECORD_HEADER_LEN)
            .saturating_add(jpeg_len);
    }
    Ok((cursor, records))
}

#[cfg(test)]
mod tests {
    use super::*;
    use corvette_media_bridge::utc::hour_start_ms;

    fn store_dir(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!("corvette-strip-test-{}-{tag}", std::process::id()))
    }

    fn put(dir: &Path, camera: &str, wall_ms: i64, len: usize) -> StripRecord {
        let record = StripRecord {
            wall_ms,
            jpeg: vec![0xA7u8; len],
        };
        let outcome = append(dir, camera, wall_ms, &record.jpeg).unwrap();
        assert_eq!(outcome, AppendOutcome::Written);
        record
    }

    fn append_torn(dir: &Path, camera: &str, wall_ms: i64) {
        let path = minute_path(dir, camera, wall_ms);
        let mut file = OpenOptions::new().append(true).open(&path).unwrap();
        file.write_all(&wall_ms.to_le_bytes()).unwrap();
        file.write_all(&900u32.to_le_bytes()).unwrap();
        file.write_all(&[0u8; 400]).unwrap();
    }

    #[test]
    fn records_round_trip_across_minute_hour_and_day_boundaries() {
        let tail = minute_path(Path::new("/m"), "cam", 1_795_510_890_000);
        assert!(tail.ends_with("strip/cam/2026-11-24/09/01.strip"));
        let dir = store_dir("round-trip");
        let day = hour_start_ms(2026, 12, 11, 0).expect("day start");
        let m34 = day + 34 * MS_PER_MINUTE;
        let m35 = day + 35 * MS_PER_MINUTE;
        let h9_59 = day + 9 * MS_PER_HOUR + 59 * MS_PER_MINUTE;
        let last_minute_of_day = day + 23 * MS_PER_HOUR + 59 * MS_PER_MINUTE;
        let next_day = day + 24 * MS_PER_HOUR;
        let rows: [(&str, [i64; 2]); 4] = [
            ("same minute", [m34 + 10_000, m34 + 55_000]),
            ("minute edge", [m34 + 55_000, m35 + 15_000]),
            ("hour edge", [h9_59, h9_59 + MS_PER_MINUTE + 5_000]),
            ("day edge", [last_minute_of_day, next_day + 10_000]),
        ];
        for (cam, t) in rows {
            let mut expected = Vec::new();
            for (i, wall_ms) in t.iter().enumerate() {
                expected.push(put(&dir, cam, *wall_ms, 300 + i * 500));
            }
            assert_eq!(read_range(&dir, cam, t[0], t[1]).unwrap(), expected);
        }
        std::fs::remove_dir_all(&dir).expect("leave no temp dir");
    }

    #[test]
    fn the_nearest_lookup_holds_at_tolerance_boundaries_and_earlier_wins_ties() {
        let dir = store_dir("nearest");
        let minute = hour_start_ms(2026, 12, 11, 9).expect("hour start") + 30 * MS_PER_MINUTE;
        for offset in [10_000, 30_000, 59_000, 63_000] {
            put(&dir, "cam", minute + offset, 900);
        }
        let rows: [(i64, u64, Option<i64>); 9] = [
            (10, 0, Some(10)),
            (30, 0, Some(30)),
            (59, 0, Some(59)),
            (63, 0, Some(63)),
            (26, 10, Some(30)),
            (20, 10, Some(10)),
            (61, 2, Some(59)),
            (62, 1, Some(63)),
            (45, 5, None),
        ];
        for (ask, tolerance, want) in rows {
            let hit = read_nearest(&dir, "cam", minute + ask * 1000, tolerance * 1000).unwrap();
            assert_eq!(hit.map(|r| r.wall_ms), want.map(|o| minute + o * 1000));
        }
        std::fs::remove_dir_all(&dir).expect("leave no temp dir");
    }

    #[test]
    fn an_incomplete_tail_reads_as_a_shorter_span_and_is_dropped_on_reopen() {
        let dir = store_dir("torn-tail");
        let minute = hour_start_ms(2026, 12, 11, 9).expect("hour start") + 30 * MS_PER_MINUTE;
        let first = put(&dir, "cam", minute, 900);
        let second = put(&dir, "cam", minute + 1000, 900);
        append_torn(&dir, "cam", minute + 2000);
        let live = read_range(&dir, "cam", minute, minute + 2000).unwrap();
        assert_eq!(
            read_range(&dir, "cam", minute, minute + 1000).unwrap(),
            live
        );
        assert_eq!(live, vec![first.clone(), second.clone()]);
        let third = put(&dir, "cam", minute + 3000, 900);
        let reopened = read_range(&dir, "cam", minute, minute + 3000).unwrap();
        assert_eq!(reopened, vec![first, second, third]);
        std::fs::remove_dir_all(&dir).expect("leave no temp dir");
    }

    #[test]
    fn a_backward_clock_step_is_dropped_and_earlier_bytes_stay_identical() {
        let dir = store_dir("backward-step");
        let minute = hour_start_ms(2026, 12, 11, 9).expect("hour start") + 30 * MS_PER_MINUTE;
        put(&dir, "cam", minute, 900);
        put(&dir, "cam", minute + 1000, 900);
        let path = minute_path(&dir, "cam", minute);
        let before = std::fs::read(&path).unwrap();
        let behind = append(&dir, "cam", minute + 500, &[0xA7u8; 900]).unwrap();
        assert_eq!(behind, AppendOutcome::DroppedStale);
        assert_eq!(std::fs::read(&path).unwrap(), before);
        std::fs::remove_dir_all(&dir).expect("leave no temp dir");
    }
    #[test]
    fn an_equal_timestamp_is_dropped_and_the_file_stays_identical() {
        let dir = store_dir("equal-stamp");
        let minute = hour_start_ms(2026, 12, 11, 9).expect("hour start") + 30 * MS_PER_MINUTE;
        put(&dir, "cam", minute, 900);
        let path = minute_path(&dir, "cam", minute);
        let before = std::fs::read(&path).unwrap();
        let same = append(&dir, "cam", minute, &[0xA7u8; 900]).unwrap();
        assert_eq!(same, AppendOutcome::DroppedStale);
        assert_eq!(std::fs::read(&path).unwrap(), before);
        std::fs::remove_dir_all(&dir).expect("leave no temp dir");
    }

    #[test]
    fn a_jpeg_too_long_for_the_length_prefix_is_refused_and_nothing_is_written() {
        let dir = store_dir("oversized-jpeg");
        let minute = hour_start_ms(2026, 12, 11, 9).expect("hour start") + 30 * MS_PER_MINUTE;
        let too_big = vec![0u8; 4_294_967_297];
        let refused = append(&dir, "cam", minute, &too_big);
        drop(too_big);
        assert!(matches!(
            refused.err().map(|err| err.kind()),
            Some(io::ErrorKind::InvalidInput)
        ));
        let path = minute_path(&dir, "cam", minute);
        assert_eq!(
            std::fs::metadata(&path).map(|meta| meta.len()).ok(),
            Some(0u64)
        );
        std::fs::remove_dir_all(&dir).expect("leave no temp dir");
    }
}
