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
    let mut stat = std::mem::MaybeUninit::<libc::statvfs>::zeroed();
    // SAFETY: `path` is a valid NUL-terminated C string and `stat` is writable, aligned storage
    // of the exact size `statvfs` fills; the value is read only after the call returned zero.
    let stat = unsafe {
        if libc::statvfs(path.as_ptr(), stat.as_mut_ptr()) != 0 {
            return Err(std::io::Error::last_os_error());
        }
        stat.assume_init()
    };
    Ok(stat.f_bavail.saturating_mul(stat.f_frsize))
}

#[doc = "Total bytes of the filesystem holding `root`: `f_blocks` times `f_frsize`."]
#[doc = "\n# Errors\n[`std::io::ErrorKind::InvalidInput`] when `root` holds an interior NUL byte, otherwise the operating-system error."]
pub fn total_bytes(root: &Path) -> std::io::Result<u64> {
    let path = CString::new(root.as_os_str().as_bytes())
        .map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
    let mut stat = std::mem::MaybeUninit::<libc::statvfs>::zeroed();
    // SAFETY: `path` is a valid NUL-terminated C string and `stat` is writable, aligned storage
    // of the exact size `statvfs` fills; the value is read only after the call returned zero.
    let stat = unsafe {
        if libc::statvfs(path.as_ptr(), stat.as_mut_ptr()) != 0 {
            return Err(std::io::Error::last_os_error());
        }
        stat.assume_init()
    };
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
}
