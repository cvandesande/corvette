use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

/// Free bytes this process may still write on the filesystem holding `root`: `f_bavail` times `f_frsize`.
///
/// # Errors
/// [`std::io::ErrorKind::InvalidInput`] when `root` holds an interior NUL byte, otherwise the operating-system error.
pub fn free_bytes(root: &Path) -> std::io::Result<u64> {
    let path = CString::new(root.as_os_str().as_bytes())
        .map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
    let stat = rustix::fs::statvfs(path.as_c_str())?;
    Ok(stat.f_bavail.saturating_mul(stat.f_frsize))
}

#[doc = "Total bytes of the filesystem holding `root`: `f_blocks` times `f_frsize`."]
#[doc = "\n# Errors\n[`std::io::ErrorKind::InvalidInput`] when `root` holds an interior NUL byte, otherwise the operating-system error."]
pub fn total_bytes(root: &Path) -> std::io::Result<u64> {
    let path = CString::new(root.as_os_str().as_bytes())
        .map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
    let stat = rustix::fs::statvfs(path.as_c_str())?;
    Ok(stat.f_blocks.saturating_mul(stat.f_frsize))
}

#[cfg(test)]
mod tests {
    use super::{free_bytes, total_bytes};

    #[test]
    fn total_covers_free_on_a_real_directory() {
        let dir = std::env::temp_dir();
        let free = free_bytes(&dir).expect("free bytes of the temp dir");
        let total = total_bytes(&dir).expect("total bytes of the temp dir");
        assert!(total >= free, "total {total} is below free {free}");
        assert!(total > 0, "total bytes is zero");
    }

    #[test]
    fn a_missing_path_returns_the_operating_system_error() {
        let error = free_bytes(std::path::Path::new("/corvette-disk-free-missing"))
            .expect_err("a missing path has no free bytes");
        assert_eq!(
            error.kind(),
            std::io::ErrorKind::NotFound,
            "the kind names the missing path"
        );
    }
}
