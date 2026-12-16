//! One stored JPEG per review, under `reviews/` beside `recordings` and `scrub` on the storage root.
//!
//! An absent picture is `None` for a read and `false` for a remove; any other failure names the path and the OS message.

use crate::supervise::log_event;
use crate::utc::utc_parts;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};

const TREE_DIR: &str = "reviews";
const PART_DIR: &str = ".part";

#[derive(Debug)]
pub struct PictureError {
    operation: &'static str,
    path: PathBuf,
    message: String,
}

impl PictureError {
    fn io(operation: &'static str, path: &Path, source: &std::io::Error) -> Self {
        Self {
            operation,
            path: path.to_path_buf(),
            message: source.to_string(),
        }
    }

    fn refused(path: &Path) -> Self {
        Self {
            operation: "picture name",
            path: path.to_path_buf(),
            message: "the camera name could leave the reviews tree".to_owned(),
        }
    }
}

impl std::fmt::Display for PictureError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} at {}: {}",
            self.operation,
            self.path.display(),
            self.message
        )
    }
}

impl std::error::Error for PictureError {}

/// The file a review's picture lives at: `reviews/<camera>/<YYYY-MM-DD>/<HH>/<id>.jpg`, the hour from `start_ms` in UTC.
#[must_use]
pub fn picture_path(root: &Path, camera: &str, start_ms: i64, id: i64) -> PathBuf {
    hour_dir(root, camera, start_ms).join(format!("{id}.jpg"))
}

fn hour_dir(root: &Path, camera: &str, start_ms: i64) -> PathBuf {
    let parts = utc_parts(start_ms);
    root.join(TREE_DIR)
        .join(camera)
        .join(format!(
            "{:04}-{:02}-{:02}",
            parts.year, parts.month, parts.day
        ))
        .join(format!("{:02}", parts.hour))
}

fn located(root: &Path, camera: &str, start_ms: i64, id: i64) -> Result<PathBuf, PictureError> {
    let path = picture_path(root, camera, start_ms, id);
    if camera.contains('/') || camera.contains('\\') || camera.contains("..") {
        return Err(PictureError::refused(&path));
    }
    Ok(path)
}

/// Publishes `jpeg` at the review's picture path: staged under `reviews/.part/`, synced, renamed over any existing file.
///
/// A replace of the same review reuses the staging name; one writer thread per review makes that safe.
///
/// # Errors
pub fn write(
    root: &Path,
    camera: &str,
    start_ms: i64,
    id: i64,
    jpeg: &[u8],
) -> Result<(), PictureError> {
    let final_path = located(root, camera, start_ms, id)?;
    let part_dir = root.join(TREE_DIR).join(PART_DIR);
    let part_path = part_dir.join(format!("{camera}-{id}.jpg.part"));
    let final_dir = hour_dir(root, camera, start_ms);
    fs::create_dir_all(&part_dir)
        .map_err(|source| PictureError::io("mkdir staging", &part_dir, &source))?;
    let mut file = File::create(&part_path)
        .map_err(|source| PictureError::io("create staging", &part_path, &source))?;
    file.write_all(jpeg)
        .map_err(|source| PictureError::io("write staging", &part_path, &source))?;
    file.sync_all()
        .map_err(|source| PictureError::io("sync staging", &part_path, &source))?;
    drop(file);
    fs::create_dir_all(&final_dir)
        .map_err(|source| PictureError::io("mkdir picture", &final_dir, &source))?;
    fs::rename(&part_path, &final_path)
        .map_err(|source| PictureError::io("publish picture", &final_path, &source))
}

/// # Errors
pub fn read(
    root: &Path,
    camera: &str,
    start_ms: i64,
    id: i64,
) -> Result<Option<Vec<u8>>, PictureError> {
    let path = located(root, camera, start_ms, id)?;
    match fs::read(&path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(source) => Err(PictureError::io("read picture", &path, &source)),
    }
}

#[must_use]
pub fn exists(root: &Path, camera: &str, start_ms: i64, id: i64) -> bool {
    located(root, camera, start_ms, id).is_ok_and(|path| path.is_file())
}

/// # Errors
pub fn remove(root: &Path, camera: &str, start_ms: i64, id: i64) -> Result<bool, PictureError> {
    let path = located(root, camera, start_ms, id)?;
    match fs::remove_file(&path) {
        Ok(()) => Ok(true),
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(source) => Err(PictureError::io("remove picture", &path, &source)),
    }
}

#[must_use]
pub fn sweep_parts(root: &Path) -> usize {
    let part_dir = root.join(TREE_DIR).join(PART_DIR);
    let entries = match fs::read_dir(&part_dir) {
        Ok(entries) => entries,
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => return 0,
        Err(source) => {
            log_event(
                "reviews",
                "picture-sweep",
                format!("{}: {source}", part_dir.display()),
            );
            return 0;
        }
    };
    let mut removed = 0usize;
    for entry in entries {
        let path = match entry {
            Ok(entry) => entry.path(),
            Err(source) => {
                log_event(
                    "reviews",
                    "picture-sweep",
                    format!("{}: {source}", part_dir.display()),
                );
                continue;
            }
        };
        match fs::remove_file(&path) {
            Ok(()) => removed = removed.saturating_add(1),
            Err(source) => log_event(
                "reviews",
                "picture-sweep",
                format!("{}: {source}", path.display()),
            ),
        }
    }
    removed
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_root(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "corvette-review-picture-{name}-{}",
            std::process::id()
        ));
        fs::remove_dir_all(&dir).ok();
        fs::create_dir_all(&dir).expect("temp root created");
        dir
    }

    #[test]
    fn a_written_picture_reads_back_the_same_bytes() {
        let root = temp_root("roundtrip");
        super::write(&root, "front", 1_000, 7, b"a small jpeg").expect("the write lands");
        assert_eq!(
            super::read(&root, "front", 1_000, 7).expect("the read succeeds"),
            Some(b"a small jpeg".to_vec())
        );
        assert!(super::exists(&root, "front", 1_000, 7));
        fs::remove_dir_all(&root).expect("temp root removed");
    }

    #[test]
    fn a_replaced_picture_leaves_one_file_at_the_new_bytes_and_no_part() {
        let root = temp_root("replace");
        super::write(&root, "front", 1_000, 7, b"old bytes").expect("the first write lands");
        super::write(&root, "front", 1_000, 7, b"new bytes").expect("the replace lands");
        assert_eq!(
            super::read(&root, "front", 1_000, 7).expect("the read succeeds"),
            Some(b"new bytes".to_vec())
        );
        let hour = super::hour_dir(&root, "front", 1_000);
        assert_eq!(
            fs::read_dir(&hour).expect("the hour dir exists").count(),
            1,
            "the review keeps exactly one picture file"
        );
        assert_eq!(
            fs::read_dir(root.join("reviews").join(".part"))
                .expect("the staging dir exists")
                .count(),
            0,
            "the staging name is gone after the replace"
        );
        fs::remove_dir_all(&root).expect("temp root removed");
    }

    #[test]
    fn a_reader_during_two_hundred_replaces_never_sees_a_mixed_picture() {
        let root = temp_root("atomic");
        let payloads = std::sync::Arc::new((vec![0xA5_u8; 1 << 20], vec![0x5A_u8; 1 << 20]));
        super::write(&root, "front", 0, 1, &payloads.0).expect("the first picture lands");
        let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let reader_done = std::sync::Arc::clone(&done);
        let reader_root = root.clone();
        let reader_payloads = std::sync::Arc::clone(&payloads);
        let reader = std::thread::spawn(move || {
            let mut whole = 0usize;
            while !reader_done.load(std::sync::atomic::Ordering::Relaxed) {
                if let Ok(Some(bytes)) = super::read(&reader_root, "front", 0, 1) {
                    assert!(
                        bytes.as_slice() == reader_payloads.0.as_slice()
                            || bytes.as_slice() == reader_payloads.1.as_slice(),
                        "the reader caught a picture that is neither whole payload"
                    );
                    whole += 1;
                }
            }
            whole
        });
        for round in 0..200 {
            let payload = if round % 2 == 0 {
                &payloads.1
            } else {
                &payloads.0
            };
            super::write(&root, "front", 0, 1, payload).expect("a replace lands");
        }
        done.store(true, std::sync::atomic::Ordering::Relaxed);
        let whole = reader.join().expect("the reader ends");
        assert!(whole > 0, "the reader must have observed the picture");
        fs::remove_dir_all(&root).expect("temp root removed");
    }

    #[test]
    fn reading_an_absent_picture_answers_none_not_an_error() {
        let root = temp_root("absent");
        assert_eq!(
            super::read(&root, "front", 0, 1).expect("the read succeeds"),
            None
        );
        assert!(!super::exists(&root, "front", 0, 1));
        fs::remove_dir_all(&root).expect("temp root removed");
    }

    #[test]
    fn removing_a_picture_twice_answers_true_then_false() {
        let root = temp_root("remove");
        super::write(&root, "front", 0, 1, b"bytes").expect("the write lands");
        assert!(super::remove(&root, "front", 0, 1).expect("the first remove succeeds"));
        assert!(!super::remove(&root, "front", 0, 1).expect("the second remove succeeds"));
        assert_eq!(
            super::read(&root, "front", 0, 1).expect("the read succeeds"),
            None
        );
        fs::remove_dir_all(&root).expect("temp root removed");
    }

    #[test]
    fn picture_paths_differ_by_camera_start_and_id_and_land_on_the_utc_hour() {
        let root = temp_root("paths");
        let base = super::picture_path(&root, "front", 0, 1);
        let cases = [
            ("back", 0_i64, 1_i64),
            ("front", 3_600_000, 1),
            ("front", 86_400_000, 1),
            ("front", 0, 2),
        ];
        let mut paths = vec![base.clone()];
        for (camera, start_ms, id) in cases {
            let other = super::picture_path(&root, camera, start_ms, id);
            assert_ne!(
                other, base,
                "camera {camera} start {start_ms} id {id} names a distinct file"
            );
            paths.push(other);
        }
        let unique: std::collections::HashSet<_> = paths.iter().collect();
        assert_eq!(unique.len(), 5, "every row names its own file");
        assert!(
            base.ends_with(std::path::Path::new("front/1970-01-01/00/1.jpg")),
            "{base:?}"
        );
        let last_minute = super::picture_path(&root, "front", 86_399_999, 3);
        assert!(
            last_minute.ends_with(std::path::Path::new("front/1970-01-01/23/3.jpg")),
            "{last_minute:?}"
        );
        let first_minute = super::picture_path(&root, "front", 86_400_000, 3);
        assert!(
            first_minute.ends_with(std::path::Path::new("front/1970-01-02/00/3.jpg")),
            "{first_minute:?}"
        );
        fs::remove_dir_all(&root).expect("temp root removed");
    }

    #[test]
    fn the_sweep_removes_part_files_and_leaves_pictures_and_strip_alone() {
        let root = temp_root("sweep");
        let part_dir = root.join("reviews").join(".part");
        fs::create_dir_all(&part_dir).expect("the staging dir is made");
        fs::write(part_dir.join("front-1.jpg.part"), b"half").expect("a part is planted");
        fs::write(part_dir.join("back-2.jpg.part"), b"half").expect("a second part is planted");
        super::write(&root, "front", 0, 9, b"whole").expect("a picture is planted");
        fs::create_dir_all(root.join("strip")).expect("the strip tree is made");
        fs::write(root.join("strip").join("keep.strip"), b"strip body")
            .expect("a strip file is planted");
        assert_eq!(super::sweep_parts(&root), 2);
        assert_eq!(
            fs::read_dir(&part_dir)
                .expect("the staging dir exists")
                .count(),
            0
        );
        assert!(super::exists(&root, "front", 0, 9));
        assert!(root.join("strip").join("keep.strip").is_file());
        fs::remove_dir_all(&root).expect("temp root removed");
    }

    #[test]
    fn a_camera_name_that_could_leave_the_reviews_tree_is_refused() {
        let root = temp_root("traversal");
        for camera in ["../escaped", "a/b", "a\\b", ".."] {
            assert!(
                super::write(&root, camera, 0, 1, b"nope").is_err(),
                "camera {camera} is refused"
            );
            assert!(super::read(&root, camera, 0, 1).is_err());
            assert!(!super::exists(&root, camera, 0, 1));
            assert!(super::remove(&root, camera, 0, 1).is_err());
        }
        let outside = root
            .parent()
            .expect("the temp root has a parent")
            .join("escaped");
        assert!(
            fs::metadata(&outside).is_err(),
            "nothing landed outside the root"
        );
        fs::remove_dir_all(&root).expect("temp root removed");
    }
}
