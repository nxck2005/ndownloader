//! Cross-platform positioned file I/O, NTFS sparse handling, and disk-space checks
//! for `.ndpart` files.
//!
//! Files are never opened in append mode because positioned concurrent writes
//! (`pwrite` / `seek_write`) require non-append handles.

use crate::filename::{numbered_path, part_path};
use crate::{CoreError, DownloadId};
use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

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

/// Opens an already-existing `<filename>.ndpart` for random-access read/write
/// without creating a new empty file if it disappeared from disk.
pub fn open_existing_part_file(part_path: &Path) -> io::Result<File> {
    // Never use `.append(true)`: positioned writes ignore or fail on append fds.
    OpenOptions::new()
        .read(true)
        .write(true)
        .truncate(false)
        .open(part_path)
}

/// Atomically reserves a unique `<filename>.ndpart` file in `dir` via
/// `create_new(true)` so concurrent downloads with the same filename never
/// pick or corrupt the same partial file.
pub fn reserve_part_file(dir: &Path, name: &str) -> io::Result<(PathBuf, PathBuf, File)> {
    reserve_part_file_with(dir, name, |_| false)
}

/// Like [`reserve_part_file`], also skipping any candidate `.ndpart` path for
/// which `is_claimed` returns `true` (for example, a path claimed by another
/// running download that is currently probing or waiting to retry).
pub fn reserve_part_file_with(
    dir: &Path,
    name: &str,
    mut is_claimed: impl FnMut(&Path) -> bool,
) -> io::Result<(PathBuf, PathBuf, File)> {
    if !dir.as_os_str().is_empty() {
        fs::create_dir_all(dir)?;
    }
    for i in 0u64.. {
        let final_path = numbered_path(dir, name, i);
        if final_path.exists() {
            continue;
        }
        let part = part_path(&final_path);
        if is_claimed(&part) {
            continue;
        }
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

/// Marks or unmarks `file` as sparse on Windows NTFS/ReFS (`FSCTL_SET_SPARSE`).
///
/// Returns `true` if sparse storage is supported for this file (`true` on Unix
/// where positioned writes leave holes automatically; on Windows `false` for
/// filesystems like FAT32/exFAT that do not support sparse files).
pub fn set_sparse(file: &File, sparse: bool) -> bool {
    #[cfg(windows)]
    {
        use std::ffi::c_void;
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::System::IO::DeviceIoControl;
        use windows_sys::Win32::System::Ioctl::{FILE_SET_SPARSE_BUFFER, FSCTL_SET_SPARSE};

        let buf = FILE_SET_SPARSE_BUFFER { SetSparse: sparse };
        let mut returned = 0u32;
        let ok = unsafe {
            DeviceIoControl(
                file.as_raw_handle(),
                FSCTL_SET_SPARSE,
                (&buf as *const FILE_SET_SPARSE_BUFFER).cast::<c_void>(),
                std::mem::size_of::<FILE_SET_SPARSE_BUFFER>() as u32,
                std::ptr::null_mut(),
                0,
                &mut returned,
                std::ptr::null_mut(),
            )
        };
        ok != 0
    }
    #[cfg(not(windows))]
    {
        let _ = (file, sparse);
        true
    }
}

/// Deletes `path`, treating an already-missing file as `Ok(())` and surfacing
/// real filesystem errors (such as a locked file on Windows or permission error).
pub fn remove_file_checked(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

/// Returns the actual disk space currently occupied by `path` (`0` if missing).
///
/// For sparse files on NTFS and Unix, this reports allocated bytes rather than
/// logical file length so free-space accounting never double-counts sparse holes.
pub fn allocated_size(path: &Path) -> u64 {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Foundation::{ERROR_SUCCESS, GetLastError};
        use windows_sys::Win32::Storage::FileSystem::{GetCompressedFileSizeW, INVALID_FILE_SIZE};

        let wide: Vec<u16> = path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let mut high = 0u32;
        let low = unsafe { GetCompressedFileSizeW(wide.as_ptr(), &mut high) };
        if low == INVALID_FILE_SIZE && unsafe { GetLastError() } != ERROR_SUCCESS {
            return fs::metadata(path).map(|m| m.len()).unwrap_or(0);
        }
        (u64::from(high) << 32) | u64::from(low)
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        fs::metadata(path)
            .map(|m| m.blocks().saturating_mul(512))
            .unwrap_or(0)
    }
    #[cfg(not(any(unix, windows)))]
    {
        fs::metadata(path).map(|m| m.len()).unwrap_or(0)
    }
}

/// Best-effort query of free bytes available to the current user at `dir`.
///
/// Walks up to the nearest existing ancestor when `dir` does not exist yet.
/// Returns `None` if the OS cannot report free space so callers can carry on.
pub fn available_space(dir: &Path) -> Option<u64> {
    let probe = nearest_existing_dir(dir)?;
    #[cfg(unix)]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;

        let c_path = CString::new(probe.as_os_str().as_bytes()).ok()?;
        let mut stat = std::mem::MaybeUninit::<libc::statvfs>::zeroed();
        if unsafe { libc::statvfs(c_path.as_ptr(), stat.as_mut_ptr()) } != 0 {
            return None;
        }
        let stat = unsafe { stat.assume_init() };
        #[allow(clippy::unnecessary_cast)]
        let unit = if stat.f_frsize > 0 {
            stat.f_frsize as u64
        } else {
            stat.f_bsize as u64
        };
        #[allow(clippy::unnecessary_cast)]
        Some((stat.f_bavail as u64).saturating_mul(unit))
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;

        let wide: Vec<u16> = probe
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let mut free_available = 0u64;
        let ok = unsafe {
            GetDiskFreeSpaceExW(
                wide.as_ptr(),
                &mut free_available,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        (ok != 0).then_some(free_available)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = probe;
        None
    }
}

fn nearest_existing_dir(dir: &Path) -> Option<PathBuf> {
    let mut cur = if dir.as_os_str().is_empty() {
        Path::new(".")
    } else {
        dir
    };
    loop {
        if cur.exists() {
            return Some(cur.to_path_buf());
        }
        cur = cur.parent()?;
        if cur.as_os_str().is_empty() {
            return Some(PathBuf::from("."));
        }
    }
}

pub fn same_volume(a: &Path, b: &Path) -> bool {
    let (Some(pa), Some(pb)) = (nearest_existing_dir(a), nearest_existing_dir(b)) else {
        return true;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        match (fs::metadata(&pa), fs::metadata(&pb)) {
            (Ok(ma), Ok(mb)) => ma.dev() == mb.dev(),
            _ => true,
        }
    }
    #[cfg(windows)]
    {
        use std::path::Component;
        let root = |p: &Path| {
            p.canonicalize()
                .ok()
                .or_else(|| Some(p.to_path_buf()))
                .and_then(|p| match p.components().next()? {
                    Component::Prefix(pre) => {
                        Some(pre.as_os_str().to_string_lossy().to_ascii_lowercase())
                    }
                    _ => None,
                })
        };
        match (root(&pa), root(&pb)) {
            (Some(ra), Some(rb)) => ra == rb,
            _ => true,
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (pa, pb);
        true
    }
}

/// Identifies which subsystem owns a [`SpaceReservations`] entry so HTTP
/// `DownloadId(1)` and BitTorrent `TorrentId(1)` never collide in the shared
/// disk-space ledger.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum ReservationKey {
    Http(DownloadId),
    Torrent(i64),
}

#[derive(Clone, Debug)]
struct SpaceEntry {
    dir: PathBuf,
    /// `(path, expected_size)` pairs so each file's allocated credit is clamped
    /// to its own expected size (preventing one oversized or block-rounded file
    /// from cancelling out space needed by other files).
    files: Vec<(PathBuf, u64)>,
    total_size: u64,
    generation: u64,
}

#[derive(Default, Debug)]
struct SpaceLedger {
    entries: HashMap<ReservationKey, SpaceEntry>,
    next_gen: u64,
}

/// Shared best-effort disk-space ledger across concurrent HTTP downloads and
/// BitTorrent transfers so multiple large items cannot together over-commit the
/// free space on one volume.
#[derive(Clone, Default, Debug)]
pub struct SpaceReservations {
    inner: Arc<Mutex<SpaceLedger>>,
    available_cap: Option<u64>,
}

/// RAII release handle for one HTTP download or torrent disk-space reservation.
pub struct SpaceGuard {
    key: ReservationKey,
    generation: u64,
    inner: Arc<Mutex<SpaceLedger>>,
}

impl Drop for SpaceGuard {
    fn drop(&mut self) {
        if let Ok(mut ledger) = self.inner.lock()
            && ledger
                .entries
                .get(&self.key)
                .is_some_and(|entry| entry.generation == self.generation)
        {
            ledger.entries.remove(&self.key);
        }
    }
}

fn total_allocated(files: &[(PathBuf, u64)]) -> u64 {
    files
        .iter()
        .map(|(p, expected)| allocated_size(p).min(*expected))
        .fold(0u64, u64::saturating_add)
}

impl SpaceReservations {
    pub fn new() -> Self {
        Self::default()
    }

    /// Caps the reported free space to `cap` bytes (used by tests to exercise
    /// out-of-space handling without filling a real disk).
    pub fn with_available_cap(cap: u64) -> Self {
        Self {
            inner: Arc::default(),
            available_cap: Some(cap),
        }
    }

    /// Checks that `dir` has enough free space for an HTTP download's
    /// `total_size` minus bytes already allocated in `part` and minus what
    /// other active downloads/torrents on the same volume still need.
    pub fn check_and_reserve(
        &self,
        id: DownloadId,
        dir: &Path,
        part: &Path,
        total_size: u64,
    ) -> Result<SpaceGuard, CoreError> {
        self.check_and_reserve_many(
            ReservationKey::Http(id),
            dir,
            &[(part.to_path_buf(), total_size)],
            total_size,
        )
    }

    /// Checks that `dir` has at least `needed` bytes available after subtracting
    /// reservations held by other entries on the same volume, without creating
    /// or altering a ledger entry (used before cross-volume moves).
    pub fn check_available_for(
        &self,
        key: ReservationKey,
        dir: &Path,
        needed: u64,
    ) -> Result<(), CoreError> {
        let ledger = self
            .inner
            .lock()
            .expect("space reservations mutex poisoned");
        let free = available_space(dir).map(|real| match self.available_cap {
            Some(cap) => real.min(cap),
            None => real,
        });
        if let Some(free) = free {
            let other_reserved: u64 = ledger
                .entries
                .iter()
                .filter(|&(&other_key, entry)| other_key != key && same_volume(dir, &entry.dir))
                .map(|(_, entry)| {
                    entry
                        .total_size
                        .saturating_sub(total_allocated(&entry.files))
                })
                .fold(0u64, u64::saturating_add);
            let remaining_free = free.saturating_sub(other_reserved);
            if needed > remaining_free {
                return Err(CoreError::NotEnoughSpace {
                    needed,
                    available: remaining_free,
                });
            }
        }
        Ok(())
    }

    /// Checks that `dir` has enough free space for `total_size` minus bytes
    /// already allocated across `files` (each clamped to its expected size)
    /// and minus what every other active HTTP download or torrent on the same
    /// volume still needs, then records this reservation until the returned
    /// guard drops.
    ///
    /// If the OS cannot report free space, this succeeds and still tracks the
    /// reservation so subsequent checks stay conservative.
    pub fn check_and_reserve_many(
        &self,
        key: ReservationKey,
        dir: &Path,
        files: &[(PathBuf, u64)],
        total_size: u64,
    ) -> Result<SpaceGuard, CoreError> {
        let mut ledger = self
            .inner
            .lock()
            .expect("space reservations mutex poisoned");
        let already = total_allocated(files);
        let needed = total_size.saturating_sub(already);

        let free = available_space(dir).map(|real| match self.available_cap {
            Some(cap) => real.min(cap),
            None => real,
        });

        if let Some(free) = free {
            let other_reserved: u64 = ledger
                .entries
                .iter()
                .filter(|&(&other_key, entry)| other_key != key && same_volume(dir, &entry.dir))
                .map(|(_, entry)| {
                    entry
                        .total_size
                        .saturating_sub(total_allocated(&entry.files))
                })
                .fold(0u64, u64::saturating_add);
            let remaining_free = free.saturating_sub(other_reserved);
            if needed > remaining_free {
                return Err(CoreError::NotEnoughSpace {
                    needed,
                    available: remaining_free,
                });
            }
        }

        ledger.next_gen = ledger.next_gen.wrapping_add(1);
        let generation = ledger.next_gen;
        ledger.entries.insert(
            key,
            SpaceEntry {
                dir: dir.to_path_buf(),
                files: files.to_vec(),
                total_size,
                generation,
            },
        );
        Ok(SpaceGuard {
            key,
            generation,
            inner: Arc::clone(&self.inner),
        })
    }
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
        let _ = set_sparse(&file, true);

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
        assert_eq!(file.metadata().unwrap().len(), expected.len() as u64);
        let _ = set_sparse(&file, false);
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

    #[test]
    fn space_reservations_count_concurrent_downloads_and_already_allocated_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let part_a = dir.path().join("a.bin.ndpart");
        let part_b = dir.path().join("b.bin.ndpart");
        let budget = SpaceReservations::with_available_cap(40 * 1024 * 1024);

        // First 30 MiB download fits in 40 MiB cap.
        let guard_a = budget
            .check_and_reserve(DownloadId(1), dir.path(), &part_a, 30 * 1024 * 1024)
            .unwrap();

        // Second 30 MiB download sees only 10 MiB left and is refused.
        let err = budget
            .check_and_reserve(DownloadId(2), dir.path(), &part_b, 30 * 1024 * 1024)
            .err()
            .expect("second 30 MiB download should not fit");
        assert!(matches!(
            err,
            CoreError::NotEnoughSpace {
                needed: 31_457_280,
                available: 10_485_760
            }
        ));

        // Once the first finishes/drops, the second fits.
        drop(guard_a);
        let _guard_b = budget
            .check_and_reserve(DownloadId(2), dir.path(), &part_b, 30 * 1024 * 1024)
            .unwrap();
    }

    #[test]
    fn space_reservations_share_budget_between_http_and_multi_file_torrents_without_id_clash() {
        let dir = tempfile::tempdir().unwrap();
        let http_part = dir.path().join("http.bin.ndpart");
        let t_file1 = dir.path().join("t1.bin");
        let t_file2 = dir.path().join("t2.bin");
        // Pre-write 1 MiB on disk for t_file1 so already-allocated bytes are credited.
        fs::write(&t_file1, vec![0xAB; 1024 * 1024]).unwrap();
        let already = allocated_size(&t_file1);
        assert!(already >= 1024 * 1024);

        let budget = SpaceReservations::with_available_cap(20 * 1024 * 1024);

        // HTTP DownloadId(1) reserves 12 MiB.
        let http_guard = budget
            .check_and_reserve(DownloadId(1), dir.path(), &http_part, 12 * 1024 * 1024)
            .unwrap();

        // Torrent(1) shares ID 1 with HTTP DownloadId(1) — must NOT overwrite HTTP(1)!
        // Needs 10 MiB total across two files, minus 1 MiB already on disk = ~9 MiB > 8 MiB left -> refused.
        let err = budget
            .check_and_reserve_many(
                ReservationKey::Torrent(1),
                dir.path(),
                &[
                    (t_file1.clone(), 5 * 1024 * 1024),
                    (t_file2.clone(), 5 * 1024 * 1024),
                ],
                10 * 1024 * 1024,
            )
            .err()
            .expect("HTTP(1) + Torrent(1) should share the 20 MiB volume budget");
        assert!(matches!(err, CoreError::NotEnoughSpace { .. }));

        // A 7 MiB wanted total (minus >=1 MiB already allocated = <=6 MiB needed) fits alongside HTTP(1).
        let t_guard_old = budget
            .check_and_reserve_many(
                ReservationKey::Torrent(1),
                dir.path(),
                &[
                    (t_file1.clone(), 3 * 1024 * 1024),
                    (t_file2.clone(), 4 * 1024 * 1024),
                ],
                7 * 1024 * 1024,
            )
            .unwrap();

        // Replacing Torrent(1)'s reservation before dropping the old guard keeps the new reservation live.
        let t_guard_new = budget
            .check_and_reserve_many(
                ReservationKey::Torrent(1),
                dir.path(),
                &[
                    (t_file1.clone(), 4 * 1024 * 1024),
                    (t_file2.clone(), 4 * 1024 * 1024),
                ],
                8 * 1024 * 1024,
            )
            .unwrap();
        drop(t_guard_old);

        // HTTP(2) asking for 5 MiB must still see HTTP(1) (12 MiB) + Torrent(1) (~7 MiB) = ~19 MiB reserved.
        assert!(
            budget
                .check_and_reserve(
                    DownloadId(2),
                    dir.path(),
                    &dir.path().join("other.ndpart"),
                    5 * 1024 * 1024,
                )
                .is_err()
        );

        drop(http_guard);
        drop(t_guard_new);
    }

    #[test]
    fn space_reservations_clamp_per_file_allocation_and_check_available_for() {
        let dir = tempfile::tempdir().unwrap();
        let budget = SpaceReservations::with_available_cap(10 * 1024 * 1024);

        // File A is 6 MiB on disk even though torrent only expects 1 MiB for it;
        // File B needs 8 MiB (0 on disk). Clamping per file ensures A's excess
        // never masks B's 8 MiB requirement (total remaining needed = 8 MiB).
        let file_a = dir.path().join("oversized_a.bin");
        let file_b = dir.path().join("missing_b.bin");
        fs::write(&file_a, vec![0xAA; 6 * 1024 * 1024]).unwrap();

        let other = budget
            .check_and_reserve(
                DownloadId(1),
                dir.path(),
                &dir.path().join("other.ndpart"),
                4 * 1024 * 1024,
            )
            .unwrap();
        // Remaining free is 6 MiB; File B needs 8 MiB -> must fail despite File A being 6 MiB.
        assert!(
            budget
                .check_and_reserve_many(
                    ReservationKey::Torrent(1),
                    dir.path(),
                    &[
                        (file_a.clone(), 1024 * 1024),
                        (file_b.clone(), 8 * 1024 * 1024)
                    ],
                    9 * 1024 * 1024,
                )
                .is_err()
        );

        // `check_available_for` excludes its own key while respecting other reservations.
        assert!(
            budget
                .check_available_for(ReservationKey::Torrent(1), dir.path(), 7 * 1024 * 1024)
                .is_err()
        );
        assert!(
            budget
                .check_available_for(ReservationKey::Torrent(1), dir.path(), 5 * 1024 * 1024)
                .is_ok()
        );
        assert!(
            budget
                .check_available_for(
                    ReservationKey::Http(DownloadId(1)),
                    dir.path(),
                    9 * 1024 * 1024
                )
                .is_ok()
        );
        drop(other);
    }

    #[cfg(windows)]
    #[test]
    fn windows_sparse_part_avoids_zero_fill_and_clears_attribute_on_finish() {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_ATTRIBUTE_SPARSE_FILE, GetFileAttributesW, INVALID_FILE_ATTRIBUTES,
        };

        let attrs = |p: &Path| {
            let wide: Vec<u16> = p
                .as_os_str()
                .encode_wide()
                .chain(std::iter::once(0))
                .collect();
            let a = unsafe { GetFileAttributesW(wide.as_ptr()) };
            assert_ne!(a, INVALID_FILE_ATTRIBUTES);
            a
        };

        let dir = tempfile::tempdir().unwrap();
        let (_final_p, part_sparse, f_sparse) = reserve_part_file(dir.path(), "huge.bin").unwrap();
        assert!(
            set_sparse(&f_sparse, true),
            "NTFS temp volume should support FSCTL_SET_SPARSE"
        );
        assert_ne!(attrs(&part_sparse) & FILE_ATTRIBUTE_SPARSE_FILE, 0);

        // Writing 4 KiB at 64 MiB must not allocate 64 MiB of zeros on disk.
        write_all_at(&f_sparse, &[0xAB; 4096], 64 * 1024 * 1024).unwrap();
        f_sparse.sync_all().unwrap();
        let on_disk = allocated_size(&part_sparse);
        assert!(
            on_disk < 1024 * 1024,
            "sparse file allocated {on_disk} bytes for a 4 KiB far-offset write"
        );
        drop(f_sparse);

        // A fully written file clears the sparse attribute cleanly.
        let (final_full, part_full, f_full) = reserve_part_file(dir.path(), "full.bin").unwrap();
        assert!(set_sparse(&f_full, true));
        write_all_at(&f_full, &[0xCD; 128 * 1024], 0).unwrap();
        f_full.sync_all().unwrap();
        assert!(set_sparse(&f_full, false));
        drop(f_full);
        let done = atomic_finish_unique(&part_full, &final_full).unwrap();
        assert_eq!(attrs(&done) & FILE_ATTRIBUTE_SPARSE_FILE, 0);
    }
}
