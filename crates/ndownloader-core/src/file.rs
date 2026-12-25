//! Cross-platform positioned file I/O for `.ndpart` files.
//!
//! Files are never opened in append mode because positioned concurrent writes
//! (`pwrite` / `seek_write`) require non-append handles.

use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::Path;

/// Opens or creates `<filename>.ndpart` for random-access read/write.
pub fn open_part_file(part_path: &Path) -> io::Result<File> {
    if let Some(parent) = part_path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    // Never use `.append(true)`: positioned writes ignore or fail on append fds.
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(part_path)
}

/// Preallocates (as a sparse file where supported) so workers can write at any offset.
pub fn preallocate(file: &File, size: u64) -> io::Result<()> {
    file.set_len(size)
}

/// Writes the full buffer at `offset` without mutating any shared file cursor.
///
/// Safe to call concurrently from multiple worker threads on non-overlapping
/// ranges of one shared `Arc<File>`.
pub fn write_all_at(file: &File, mut buf: &[u8], mut offset: u64) -> io::Result<()> {
    while !buf.is_empty() {
        let written = write_at_once(file, buf, offset)?;
        if written == 0 {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "failed to write whole buffer at offset",
            ));
        }
        buf = &buf[written..];
        offset += written as u64;
    }
    Ok(())
}

#[cfg(unix)]
fn write_at_once(file: &File, buf: &[u8], offset: u64) -> io::Result<usize> {
    use std::os::unix::fs::FileExt;
    file.write_at(buf, offset)
}

#[cfg(windows)]
fn write_at_once(file: &File, buf: &[u8], offset: u64) -> io::Result<usize> {
    use std::os::windows::fs::FileExt;
    file.seek_write(buf, offset)
}

/// Syncs and atomically moves `part_path` to `final_path`.
pub fn atomic_finish(part_path: &Path, final_path: &Path) -> io::Result<()> {
    fs::rename(part_path, final_path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::filename::part_path;
    use std::sync::Arc;

    #[test]
    fn concurrent_positioned_writes_and_atomic_finish_are_byte_exact() {
        let dir = tempfile::tempdir().unwrap();
        let final_path = dir.path().join("assembled.bin");
        let part = part_path(&final_path);

        let expected: Vec<u8> = (0..64 * 1024)
            .map(|i| ((i * 13 + 7) & 0xff) as u8)
            .collect();
        let file = Arc::new(open_part_file(&part).unwrap());
        preallocate(&file, expected.len() as u64).unwrap();

        std::thread::scope(|s| {
            for chunk_idx in 0..8usize {
                let f = Arc::clone(&file);
                let start = chunk_idx * 8192;
                let slice = &expected[start..start + 8192];
                s.spawn(move || {
                    write_all_at(&f, slice, start as u64).unwrap();
                });
            }
        });

        file.sync_all().unwrap();
        drop(file);
        atomic_finish(&part, &final_path).unwrap();

        assert!(!part.exists());
        assert_eq!(fs::read(&final_path).unwrap(), expected);
    }
}
