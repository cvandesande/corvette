//! The only route a finished staged piece takes onto the block volume: copy under `recordings/.part`, sync, rename into the piece tree, sync the directory, insert the row, unlink the staged file — so a crash anywhere leaves the piece staged, on disk with a row, or on disk without one, and repeating the move converges on one row and no staged file.

use crate::gate::StagedPiece;
use crate::index::{Index, IndexError, PieceRow};
use crate::piece_walk;
use crate::utc::utc_parts;
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// A finished piece paired with the staged file holding it: the identity is the piece's, the path is where the staging listing found it.
#[derive(Debug)]
pub struct StagedFile<'piece> {
    pub piece: &'piece StagedPiece,
    pub path: PathBuf,
}

/// What a completed move achieved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MoveOutcome {
    /// The piece reached the block volume and got its row in this call.
    Moved,
    /// This piece's `(camera, seq)` row was already present: only the missing steps ran, and the staged file is gone either way.
    AlreadyPresent,
}

/// One step of a move, in execution order; a test seam stops the move after a named step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    Copy,
    SyncCopy,
    Rename,
    SyncDir,
    InsertRow,
    UnlinkStaged,
}

/// Test seam: records each completed step and stops the move after `stop_after`.
#[derive(Default)]
pub(crate) struct Injector {
    pub(crate) stop_after: Option<Step>,
    pub(crate) completed: Vec<Step>,
}

impl Injector {
    fn note(&mut self, step: Step) -> Option<Step> {
        self.completed.push(step);
        (self.stop_after == Some(step)).then_some(step)
    }
}

/// Why a move did not complete. The staged file survives every failure here, so the caller can log the reason and let a later attempt retry.
#[derive(Debug)]
pub enum MoveError {
    /// The staged file is gone and neither the final file nor its row proves the piece is already stored.
    StagedMissing {
        path: PathBuf,
    },
    ReadPiece {
        path: PathBuf,
        source: io::Error,
    },
    UnreadablePiece {
        path: PathBuf,
        source: piece_walk::WalkError,
    },
    MakePartDir {
        dir: PathBuf,
        source: io::Error,
    },
    Copy {
        path: PathBuf,
        source: io::Error,
    },
    SyncCopy {
        path: PathBuf,
        source: io::Error,
    },
    MakePieceDir {
        dir: PathBuf,
        source: io::Error,
    },
    Rename {
        from: PathBuf,
        to: PathBuf,
        source: io::Error,
    },
    SyncDir {
        dir: PathBuf,
        source: io::Error,
    },
    UnlinkStaged {
        path: PathBuf,
        source: io::Error,
    },
    Index {
        camera: String,
        seq: u64,
        source: Box<IndexError>,
    },
    /// Test seam only: the move stopped after an injected step, leaving a recoverable state.
    StoppedAfter(Step),
}

impl std::fmt::Display for MoveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::StagedMissing { path } => {
                write!(
                    f,
                    "staged piece {} is gone with no stored file or row",
                    path.display()
                )
            }
            Self::ReadPiece { path, source } => {
                write!(f, "read piece {}: {source}", path.display())
            }
            Self::UnreadablePiece { path, source } => {
                write!(
                    f,
                    "piece {} does not declare its own facts: {source}",
                    path.display()
                )
            }
            Self::MakePartDir { dir, source } => {
                write!(f, "create part directory {}: {source}", dir.display())
            }
            Self::Copy { path, source } => {
                write!(f, "write block copy {}: {source}", path.display())
            }
            Self::SyncCopy { path, source } => {
                write!(f, "sync block copy {}: {source}", path.display())
            }
            Self::MakePieceDir { dir, source } => {
                write!(f, "create piece directory {}: {source}", dir.display())
            }
            Self::Rename { from, to, source } => {
                write!(f, "rename {} to {}: {source}", from.display(), to.display())
            }
            Self::SyncDir { dir, source } => {
                write!(f, "sync directory {}: {source}", dir.display())
            }
            Self::UnlinkStaged { path, source } => {
                write!(f, "unlink staged piece {}: {source}", path.display())
            }
            Self::Index {
                camera,
                seq,
                source,
            } => {
                write!(f, "index camera={camera} seq={seq}: {source}")
            }
            Self::StoppedAfter(step) => write!(f, "injected stop after step {step:?}"),
        }
    }
}

impl std::error::Error for MoveError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::ReadPiece { source, .. }
            | Self::MakePartDir { source, .. }
            | Self::Copy { source, .. }
            | Self::SyncCopy { source, .. }
            | Self::MakePieceDir { source, .. }
            | Self::Rename { source, .. }
            | Self::SyncDir { source, .. }
            | Self::UnlinkStaged { source, .. } => Some(source),
            Self::UnreadablePiece { source, .. } => Some(source),
            Self::Index { source, .. } => Some(&**source),
            Self::StagedMissing { .. } | Self::StoppedAfter(_) => None,
        }
    }
}

/// Moves one decided staged piece from its staged file onto `block_root` and gives it the row a mode-all piece would have.
///
/// Copy under `recordings/.part`, sync, rename to `recordings/<camera>/<date>/<hour>/{start_ms}-{seq}.mp4`, sync the directory, insert the row, unlink the staged file. The steps are crash-safe in both directions: a piece whose final file already exists skips the copy and the rename, and a `(camera, seq)` row already in the index makes the move return [`MoveOutcome::AlreadyPresent`] after the staged file is unlinked. The caller is the index writer thread, the only thread that writes piece rows.
///
/// # Errors
/// [`MoveError::StagedMissing`] when the staged file vanished with no stored file and row behind it; a variant carrying an I/O source when staging or the block volume rejected a step; [`MoveError::UnreadablePiece`] when the piece's bytes are not a walkable mp4; [`MoveError::Index`] for any other index failure.
pub fn move_staged_piece(
    staged: &StagedFile<'_>,
    block_root: &Path,
    index: &mut Index,
) -> Result<MoveOutcome, MoveError> {
    attempt(staged, block_root, index, &mut Injector::default())
}

fn attempt(
    staged: &StagedFile<'_>,
    block_root: &Path,
    index: &mut Index,
    injector: &mut Injector,
) -> Result<MoveOutcome, MoveError> {
    let piece = staged.piece;
    let (final_path, row_path) = block_destinations(block_root, piece);
    let final_dir = final_path
        .parent()
        .expect("a piece's final path always names a directory component");

    if !staged.path.is_file() {
        if final_path.is_file() && row_present(index, piece)? {
            return Ok(MoveOutcome::AlreadyPresent);
        }
        return Err(MoveError::StagedMissing {
            path: staged.path.clone(),
        });
    }

    // A crash between rename and unlink left the bytes in place: settle the row and the staged file, copying and renaming nothing.
    if final_path.is_file() {
        let bytes = fs::read(&final_path).map_err(|source| MoveError::ReadPiece {
            path: final_path.clone(),
            source,
        })?;
        let codec = walk_codec(&bytes, &final_path)?;
        sync_dir(final_dir, injector)?;
        let inserted = insert_row(index, piece, &row_path, &bytes, codec)?;
        stop_after(injector, Step::InsertRow)?;
        unlink_staged(&staged.path, injector)?;
        return Ok(if inserted {
            MoveOutcome::Moved
        } else {
            MoveOutcome::AlreadyPresent
        });
    }

    let bytes = fs::read(&staged.path).map_err(|source| MoveError::ReadPiece {
        path: staged.path.clone(),
        source,
    })?;
    let codec = walk_codec(&bytes, &staged.path)?;
    let part_dir = block_root.join("recordings/.part");
    let temp_path = part_dir.join(format!("{}-{}.move.part", piece.camera, piece.seq));
    fs::create_dir_all(&part_dir).map_err(|source| MoveError::MakePartDir {
        dir: part_dir,
        source,
    })?;
    fs::write(&temp_path, &bytes).map_err(|source| MoveError::Copy {
        path: temp_path.clone(),
        source,
    })?;
    stop_after(injector, Step::Copy)?;
    sync_copy(&temp_path, injector)?;
    fs::create_dir_all(final_dir).map_err(|source| MoveError::MakePieceDir {
        dir: final_dir.to_path_buf(),
        source,
    })?;
    fs::rename(&temp_path, &final_path).map_err(|source| MoveError::Rename {
        from: temp_path.clone(),
        to: final_path.clone(),
        source,
    })?;
    stop_after(injector, Step::Rename)?;
    sync_dir(final_dir, injector)?;
    let inserted = insert_row(index, piece, &row_path, &bytes, codec)?;
    stop_after(injector, Step::InsertRow)?;
    unlink_staged(&staged.path, injector)?;
    Ok(if inserted {
        MoveOutcome::Moved
    } else {
        MoveOutcome::AlreadyPresent
    })
}

/// The tree path and the row's relative path, mirroring what the recorder builds in mode `all`.
fn block_destinations(block_root: &Path, piece: &StagedPiece) -> (PathBuf, String) {
    let parts = utc_parts(piece.start_ms);
    let date = format!("{:04}-{:02}-{:02}", parts.year, parts.month, parts.day);
    let hour = format!("{:02}", parts.hour);
    let name = format!("{}-{}.mp4", piece.start_ms, piece.seq);
    let final_path = block_root
        .join("recordings")
        .join(&piece.camera)
        .join(&date)
        .join(&hour)
        .join(&name);
    let row_path = format!("recordings/{}/{}/{}/{}", piece.camera, date, hour, name);
    (final_path, row_path)
}

fn stop_after(injector: &mut Injector, step: Step) -> Result<(), MoveError> {
    injector
        .note(step)
        .map_or(Ok(()), |stopped| Err(MoveError::StoppedAfter(stopped)))
}

/// Reads the codec from the piece's own boxes, the same source the startup reindex uses.
fn walk_codec(bytes: &[u8], path: &Path) -> Result<&'static str, MoveError> {
    piece_walk::walk(bytes)
        .map(|facts| facts.codec)
        .map_err(|source| MoveError::UnreadablePiece {
            path: path.to_path_buf(),
            source,
        })
}

/// A rename leaves durable bytes only once the copy is synced; the injector records the sync inside the call that makes it, so a skipped sync is a missing step in the recorded order.
fn sync_copy(path: &Path, injector: &mut Injector) -> Result<(), MoveError> {
    let copy = File::open(path).map_err(|source| MoveError::SyncCopy {
        path: path.to_path_buf(),
        source,
    })?;
    copy.sync_all()
        .map_err(|source| MoveError::SyncCopy {
            path: path.to_path_buf(),
            source,
        })
        .and_then(|()| stop_after(injector, Step::SyncCopy))
}

/// A rename only lands durably once the directory holding the entry is synced; the injector records the sync here, so a skipped sync is a missing step in the recorded order.
fn sync_dir(dir: &Path, injector: &mut Injector) -> Result<(), MoveError> {
    let opened = File::open(dir).map_err(|source| MoveError::SyncDir {
        dir: dir.to_path_buf(),
        source,
    })?;
    opened.sync_all().map_err(|source| MoveError::SyncDir {
        dir: dir.to_path_buf(),
        source,
    })?;
    stop_after(injector, Step::SyncDir)
}

/// Inserts the row; false only when a failed insert finds this `(camera, seq)` already stored.
fn insert_row(
    index: &mut Index,
    piece: &StagedPiece,
    row_path: &str,
    bytes: &[u8],
    codec: &'static str,
) -> Result<bool, MoveError> {
    let duration_ms = piece.end_ms.saturating_sub(piece.start_ms);
    let row = PieceRow {
        camera: piece.camera.clone(),
        seq: piece.seq,
        start_ms: piece.start_ms,
        end_ms: piece.end_ms,
        duration_s: Duration::from_millis(
            u64::try_from(duration_ms).expect("a piece's end never precedes its start"),
        )
        .as_secs_f64(),
        path: row_path.to_owned(),
        size_bytes: u64::try_from(bytes.len()).expect("a byte count this process read fits u64"),
        codec: codec.to_owned(),
    };
    match index.insert(&row) {
        Ok(()) => Ok(true),
        Err(source) => {
            if is_row_conflict(&source) && row_present(index, piece)? {
                Ok(false)
            } else {
                Err(MoveError::Index {
                    camera: piece.camera.clone(),
                    seq: piece.seq,
                    source: Box::new(source),
                })
            }
        }
    }
}

/// `SQLite` shares this code across constraint kinds, so only a re-read of the `(camera, seq)` row counts as presence.
fn is_row_conflict(error: &IndexError) -> bool {
    matches!(
        error,
        IndexError::Query { source, .. }
            if source.sqlite_error().is_some_and(|detail| detail.code == rusqlite::ErrorCode::ConstraintViolation)
    )
}

fn row_present(index: &Index, piece: &StagedPiece) -> Result<bool, MoveError> {
    let camera = piece.camera.as_str();
    let seq = piece.seq;
    let rows = index.all_pieces().map_err(|source| MoveError::Index {
        camera: piece.camera.clone(),
        seq: piece.seq,
        source: Box::new(source),
    })?;
    Ok(rows
        .iter()
        .any(|row| row.camera == camera && row.seq == seq))
}

fn unlink_staged(path: &Path, injector: &mut Injector) -> Result<(), MoveError> {
    fs::remove_file(path).map_err(|source| MoveError::UnlinkStaged {
        path: path.to_path_buf(),
        source,
    })?;
    injector.note(Step::UnlinkStaged);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fmp4::{Fragmenter, InitSegmentTracker};
    use bytes::Bytes;
    use corvette_rtsp_client::depacketize::{Codec, Frame};

    const CAMERA: &str = "front";
    const SEQ: u64 = 3;
    const START: i64 = 1_767_225_600_000;
    const DURATION_MS: i64 = 60_000;

    fn annex_b(nal: &[u8]) -> Bytes {
        let mut payload = Vec::with_capacity(nal.len() + 4);
        payload.extend_from_slice(&[0, 0, 0, 1]);
        payload.extend_from_slice(nal);
        Bytes::from(payload)
    }

    fn frame(timestamp: u32, nal: &[u8]) -> Frame {
        Frame {
            codec: Codec::H264,
            timestamp,
            payload: annex_b(nal),
        }
    }

    fn piece_bytes() -> Vec<u8> {
        let mut tracker = InitSegmentTracker::default();
        tracker.observe(&frame(0, &[0x67, 0x42, 0xc0, 0x1f, 0xda, 0x01]));
        let mut piece = tracker
            .observe(&frame(0, &[0x68, 0xce, 0x3c, 0x80]))
            .expect("SPS and PPS complete the init segment")
            .to_vec();
        let mut fragmenter = Fragmenter::default();
        for (index, timestamp) in [0u32, 3000].iter().enumerate() {
            let nal: &[u8] = if index == 0 {
                &[0x65, 0x88, 0x84, 0x21]
            } else {
                &[0x41, 0x9a, 0x24, 0x6c]
            };
            piece.extend_from_slice(
                &fragmenter
                    .next(&frame(*timestamp, nal))
                    .expect("each VCL slice yields one fragment")
                    .bytes,
            );
        }
        piece
    }

    struct Field {
        root: PathBuf,
        staging: PathBuf,
        block: PathBuf,
        index: Index,
    }

    fn field(name: &str) -> Field {
        let root = std::env::temp_dir().join(format!("corvette-staging-move-{name}"));
        let _ = fs::remove_dir_all(&root);
        let staging = root.join("staging");
        fs::create_dir_all(&staging).expect("staging directory created");
        let index = Index::open(&root.join("index.sqlite"), &[(CAMERA.to_owned(), 0)])
            .expect("index opens");
        Field {
            staging,
            block: root.join("block"),
            root,
            index,
        }
    }

    fn piece() -> StagedPiece {
        StagedPiece {
            camera: CAMERA.to_owned(),
            seq: SEQ,
            start_ms: START,
            end_ms: START + DURATION_MS,
        }
    }

    fn stage<'a>(field: &Field, piece: &'a StagedPiece) -> StagedFile<'a> {
        let dir = field.staging.join(CAMERA);
        fs::create_dir_all(&dir).expect("camera staging directory created");
        let path = dir.join(format!("{START}-{SEQ}-{}.mp4", START + DURATION_MS));
        fs::write(&path, piece_bytes()).expect("staged piece written");
        StagedFile { piece, path }
    }

    fn row_values() -> PieceRow {
        PieceRow {
            camera: CAMERA.to_owned(),
            seq: SEQ,
            start_ms: START,
            end_ms: START + DURATION_MS,
            duration_s: Duration::from_mins(1).as_secs_f64(),
            path: format!("recordings/{CAMERA}/2026-01-01/00/{START}-{SEQ}.mp4"),
            size_bytes: 0,
            codec: "h264".to_owned(),
        }
    }

    fn row_count(f: &Field) -> usize {
        f.index.all_pieces().expect("rows read").len()
    }

    #[test]
    fn a_staged_piece_lands_at_the_block_tree_path_with_its_row_and_unlinks() {
        let mut f = field("happy");
        let piece = piece();
        let staged = stage(&f, &piece);
        let staged_bytes = fs::read(&staged.path).expect("staged piece readable");
        let outcome =
            move_staged_piece(&staged, &f.block, &mut f.index).expect("the move completes");
        assert_eq!(outcome, MoveOutcome::Moved);
        let (final_path, relative) = block_destinations(&f.block, &piece);
        assert_eq!(relative, row_values().path);
        assert_eq!(
            fs::read(&final_path).expect("final piece readable"),
            staged_bytes
        );
        assert!(!staged.path.exists());
        let rows = f.index.all_pieces().expect("rows read");
        assert_eq!(rows.len(), 1);
        let row = &rows[0];
        assert_eq!(row.camera, CAMERA);
        assert_eq!(row.seq, SEQ);
        assert_eq!(row.start_ms, START);
        assert_eq!(row.end_ms, START + DURATION_MS);
        assert!((row.duration_s - Duration::from_mins(1).as_secs_f64()).abs() < f64::EPSILON);
        assert_eq!(row.size_bytes, staged_bytes.len() as u64);
        assert_eq!(row.path, row_values().path);
        assert_eq!(row.codec, "h264");
        let _ = fs::remove_dir_all(&f.root);
    }

    #[test]
    fn the_steps_run_in_order_with_the_directory_sync_before_the_row_insert() {
        let mut f = field("order");
        let piece = piece();
        let staged = stage(&f, &piece);
        let mut injector = Injector::default();
        let outcome =
            attempt(&staged, &f.block, &mut f.index, &mut injector).expect("the move runs");
        assert_eq!(outcome, MoveOutcome::Moved);
        assert_eq!(
            injector.completed,
            [
                Step::Copy,
                Step::SyncCopy,
                Step::Rename,
                Step::SyncDir,
                Step::InsertRow,
                Step::UnlinkStaged
            ]
        );
        let sync_at = injector
            .completed
            .iter()
            .position(|step| *step == Step::SyncCopy)
            .expect("the copy sync was recorded");
        let rename_at = injector
            .completed
            .iter()
            .position(|step| *step == Step::Rename)
            .expect("the rename was recorded");
        assert!(sync_at < rename_at);
        let _ = fs::remove_dir_all(&f.root);
    }

    #[test]
    fn every_injected_stop_leaves_a_rerun_completing_with_exactly_one_row() {
        for stop in [
            Step::Copy,
            Step::SyncCopy,
            Step::Rename,
            Step::SyncDir,
            Step::InsertRow,
        ] {
            let mut f = field(&format!("stop-{stop:?}"));
            let piece = piece();
            let staged = stage(&f, &piece);
            let mut injector = Injector {
                stop_after: Some(stop),
                completed: Vec::new(),
            };
            let error = attempt(&staged, &f.block, &mut f.index, &mut injector)
                .expect_err("the injected stop ends the attempt");
            assert!(matches!(error, MoveError::StoppedAfter(s) if s == stop));
            let staged_present = staged.path.is_file();
            let final_present = block_destinations(&f.block, &piece).0.is_file();
            let rows = row_count(&f);
            match stop {
                Step::Copy | Step::SyncCopy => {
                    assert!(staged_present && !final_present && rows == 0);
                }
                Step::Rename | Step::SyncDir => {
                    assert!(staged_present && final_present && rows == 0);
                }
                Step::InsertRow => assert!(staged_present && final_present && rows == 1),
                Step::UnlinkStaged => unreachable!("the loop stops earlier"),
            }
            let outcome =
                move_staged_piece(&staged, &f.block, &mut f.index).expect("the re-run completes");
            assert!(matches!(
                outcome,
                MoveOutcome::Moved | MoveOutcome::AlreadyPresent
            ));
            assert_eq!(row_count(&f), 1);
            assert!(!staged.path.exists());
            let _ = fs::remove_dir_all(&f.root);
        }
    }

    #[test]
    fn a_row_already_written_for_the_camera_and_seq_counts_as_done() {
        let mut f = field("row-present");
        let piece = piece();
        let staged = stage(&f, &piece);
        f.index.insert(&row_values()).expect("row inserted");
        let outcome =
            move_staged_piece(&staged, &f.block, &mut f.index).expect("the move completes");
        assert_eq!(outcome, MoveOutcome::AlreadyPresent);
        assert!(block_destinations(&f.block, &piece).0.is_file());
        assert!(!staged.path.exists());
        assert_eq!(row_count(&f), 1);
        let _ = fs::remove_dir_all(&f.root);
    }

    #[test]
    fn an_insert_refused_by_a_non_presence_constraint_errors_and_keeps_the_staged_file() {
        let mut f = field("other-constraint");
        let piece = piece();
        let staged = stage(&f, &piece);
        let staged_bytes = fs::read(&staged.path).expect("staged piece readable");
        let other = rusqlite::Connection::open(f.root.join("index.sqlite"))
            .expect("second connection opens");
        other
            .execute_batch(concat!(
                "CREATE TRIGGER pieces_refused BEFORE INSERT ON pieces",
                " BEGIN SELECT RAISE(ABORT, 'refused'); END;"
            ))
            .expect("trigger created");
        drop(other);
        let error = move_staged_piece(&staged, &f.block, &mut f.index)
            .expect_err("a refused insert is not an already-present row");
        assert!(matches!(error, MoveError::Index { .. }));
        assert_eq!(fs::read(&staged.path).expect("staged intact"), staged_bytes);
        assert_eq!(row_count(&f), 0);
        let _ = fs::remove_dir_all(&f.root);
    }

    #[test]
    fn a_final_file_left_by_a_crash_skips_the_copy_and_the_rename() {
        let mut f = field("final-present");
        let piece = piece();
        let staged = stage(&f, &piece);
        let (final_path, _relative) = block_destinations(&f.block, &piece);
        fs::create_dir_all(final_path.parent().expect("final directory named"))
            .expect("final directory created");
        fs::write(&final_path, piece_bytes()).expect("leftover final file written");
        let mut injector = Injector::default();
        let outcome =
            attempt(&staged, &f.block, &mut f.index, &mut injector).expect("the move completes");
        assert_eq!(outcome, MoveOutcome::Moved);
        assert_eq!(
            injector.completed,
            [Step::SyncDir, Step::InsertRow, Step::UnlinkStaged]
        );
        assert!(!staged.path.exists());
        assert_eq!(row_count(&f), 1);
        let _ = fs::remove_dir_all(&f.root);
    }

    #[test]
    fn a_vanished_staged_file_with_nothing_stored_is_a_logged_error() {
        let mut f = field("vanished");
        let piece = piece();
        let staged = stage(&f, &piece);
        fs::remove_file(&staged.path).expect("staged file removed");
        let error =
            move_staged_piece(&staged, &f.block, &mut f.index).expect_err("nothing was stored");
        assert!(matches!(error, MoveError::StagedMissing { .. }));
        assert_eq!(row_count(&f), 0);
        let _ = fs::remove_dir_all(&f.root);
    }

    #[test]
    fn a_vanished_staged_file_with_file_and_row_is_already_present() {
        let mut f = field("vanished-done");
        let piece = piece();
        let staged = stage(&f, &piece);
        let (final_path, _relative) = block_destinations(&f.block, &piece);
        fs::create_dir_all(final_path.parent().expect("final directory named"))
            .expect("final directory created");
        fs::write(&final_path, piece_bytes()).expect("final file written");
        fs::remove_file(&staged.path).expect("staged file removed");
        f.index.insert(&row_values()).expect("row inserted");
        let outcome = move_staged_piece(&staged, &f.block, &mut f.index)
            .expect("the completed state is recognized");
        assert_eq!(outcome, MoveOutcome::AlreadyPresent);
        assert_eq!(row_count(&f), 1);
        let _ = fs::remove_dir_all(&f.root);
    }

    #[test]
    fn an_unwritable_destination_errors_with_the_staged_piece_untouched() {
        let mut f = field("unwritable");
        let piece = piece();
        let staged = stage(&f, &piece);
        let staged_bytes = fs::read(&staged.path).expect("staged piece readable");
        fs::write(&f.block, b"not a directory").expect("block root taken by a file");
        let error =
            move_staged_piece(&staged, &f.block, &mut f.index).expect_err("copy cannot be made");
        assert!(matches!(error, MoveError::MakePartDir { .. }));
        assert_eq!(fs::read(&staged.path).expect("staged intact"), staged_bytes);
        assert_eq!(row_count(&f), 0);
        let _ = fs::remove_dir_all(&f.root);
    }

    #[test]
    fn bytes_that_fail_the_piece_walk_leave_the_block_root_empty_and_the_staged_file_in_place() {
        let mut f = field("corrupt");
        let piece = piece();
        let staged = stage(&f, &piece);
        fs::write(&staged.path, b"an mp4 this is not").expect("staged bytes replaced");
        fs::create_dir_all(&f.block).expect("block root created");
        let error = move_staged_piece(&staged, &f.block, &mut f.index)
            .expect_err("the walk rejects the bytes");
        assert!(matches!(error, MoveError::UnreadablePiece { .. }));
        assert_eq!(
            fs::read(&staged.path).expect("staged intact"),
            b"an mp4 this is not"
        );
        assert_eq!(
            fs::read_dir(&f.block).expect("block root listed").count(),
            0
        );
        assert_eq!(row_count(&f), 0);
        let _ = fs::remove_dir_all(&f.root);
    }
}
