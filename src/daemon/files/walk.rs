//! Recursive filesystem walkers that never follow a symlink outward — the
//! same discipline as [`crate::daemon::apps::disk::dir_size`] and the
//! backup module's tree walker.

use std::fs;
use std::path::Path;

use super::{FileError, Result};

/// Copy `source` onto `destination` recursively. A symlink is recreated as a
/// symlink pointing at the same raw target — its contents are never read,
/// and the walker never follows one further down. Returns
/// `(files copied, bytes copied)`; directories are not counted as files.
pub fn copy_recursive(source: &Path, destination: &Path) -> Result<(u32, u64)> {
    let meta = fs::symlink_metadata(source).map_err(|e| FileError::io(source, e))?;
    if meta.file_type().is_symlink() {
        let target = fs::read_link(source).map_err(|e| FileError::io(source, e))?;
        std::os::unix::fs::symlink(&target, destination)
            .map_err(|e| FileError::io(destination, e))?;
        return Ok((1, 0));
    }
    if meta.is_dir() {
        fs::create_dir_all(destination).map_err(|e| FileError::io(destination, e))?;
        let mut files = 0u32;
        let mut bytes = 0u64;
        for entry in fs::read_dir(source).map_err(|e| FileError::io(source, e))? {
            let entry = entry.map_err(|e| FileError::io(source, e))?;
            let (f, b) = copy_recursive(&entry.path(), &destination.join(entry.file_name()))?;
            files += f;
            bytes += b;
        }
        return Ok((files, bytes));
    }
    fs::copy(source, destination).map_err(|e| FileError::io(source, e))?;
    Ok((1, meta.len()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copy_recursive_recreates_symlinks_without_following_them() {
        let src = tempfile::tempdir().unwrap();
        let dst = tempfile::tempdir().unwrap();
        fs::write(src.path().join("a.txt"), b"hello").unwrap();
        fs::create_dir(src.path().join("sub")).unwrap();
        fs::write(src.path().join("sub/b.txt"), b"world").unwrap();

        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("secret.bin"), [0u8; 999]).unwrap();
        std::os::unix::fs::symlink(outside.path().join("secret.bin"), src.path().join("link"))
            .unwrap();

        let target = dst.path().join("copy");
        let (files, bytes) = copy_recursive(src.path(), &target).unwrap();
        // a.txt (5) + sub/b.txt (5) counted; the symlink counts as one entry
        // but contributes zero bytes — its target is never read.
        assert_eq!(files, 3);
        assert_eq!(bytes, 10);
        assert_eq!(fs::read(target.join("a.txt")).unwrap(), b"hello");
        assert_eq!(fs::read(target.join("sub/b.txt")).unwrap(), b"world");
        let link_meta = fs::symlink_metadata(target.join("link")).unwrap();
        assert!(link_meta.file_type().is_symlink());
    }
}
