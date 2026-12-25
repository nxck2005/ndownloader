//! Cross-platform positioned file I/O for `.ndpart` files.
//!
//! Files are never opened in append mode because positioned concurrent writes
//! (`pwrite` / `seek_write`) require non-append handles.

use crate::filename::{numbered_path, part_path};
use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};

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

/// Atomically reserves a unique `<filename>.ndpart` file in `dir` via
/// `create_new(true)` so concurrent downloads with the same filename never
/// pick or corrupt the same partial file.
pub fn reserve_part_file(dir: &Path, name: &str) -> io::Result<(PathBuf, PathBuf, File)> {
    if !dir.as_os_str().is_empty() {
        fs::create_dir_all(dir)?;
    }
    for i in 0u64.. {
        let final_path = numbered_path(dir, name, i);
        if final_path.exists() {
            continue;
        }
        let part = part_path(&final_path);
        match OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&part)
        {
            Ok(file) => {
                if final_path.exists() {
                    drop(file);
                    let _ = fs::remove_file(&part);
                    continue;
                }
                return Ok((final_path, part, file));
            }
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    }
    unreachable!("u64 counter exhausted")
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

/// Moves `part_path` to `desired_final` (or a numbered sibling if a file
/// already exists there) without ever overwriting an existing file.
///
/// Returns the actual final path written.
pub fn atomic_finish_unique(part: &Path, desired_final: &Path) -> io::Result<PathBuf> {
    let dir = desired_final.parent().unwrap_or_else(|| Path::new("."));
    let base_name = desired_final
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid final filename"))?;

    for i in 0u64.. {
        let candidate = numbered_path(dir, base_name, i);
        // If we had to pick a fallback name (i > 0), avoid stealing a name
        // whose `.ndpart` is already reserved by another active download.
        if i > 0 && part_path(&candidate).exists() {
            continue;
        }
        match fs::hard_link(part, &candidate) {
            Ok(()) => {
                let _ = fs::remove_file(part);
                return Ok(candidate);
            }
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(_) => {
                // Filesystem without hard-link support (e.g. FAT32/exFAT): check
                // existence before renaming to avoid clobbering.
                if candidate.exists() {
                    continue;
                }
                fs::rename(part, &candidate)?;
                return Ok(candidate);
            }
        }
    }
    unreachable!("u64 counter exhausted")
}

#[cfg(test)]
mod tests {
    use super::*;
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
        let written = atomic_finish_unique(&part, &final_path).unwrap();

        assert_eq!(written, final_path);
        assert!(!part.exists());
        assert_eq!(fs::read(&final_path).unwrap(), expected);
    }

    #[test]
    fn reserve_part_file_avoids_both_final_and_ndpart_collisions() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("file.txt");
        fs::write(&first, b"done").unwrap();

        let (p1, part1, f1) = reserve_part_file(dir.path(), "file.txt").unwrap();
        assert_eq!(p1, dir.path().join("file (1).txt"));
        assert_eq!(part1, part_path(&p1));
        assert!(part1.exists());

        // While `file (1).txt.ndpart` exists, reserving again picks `file (2).txt`.
        let (p2, part2, f2) = reserve_part_file(dir.path(), "file.txt").unwrap();
        assert_eq!(p2, dir.path().join("file (2).txt"));
        assert_eq!(part2, part_path(&p2));
        assert!(part2.exists());

        drop(f1);
        drop(f2);
    }
}
