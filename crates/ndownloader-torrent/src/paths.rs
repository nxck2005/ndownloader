//! Single sanitized path list, case-insensitive duplicate & file/folder clash
//! resolution, and crash-safe unshared file deletion for torrents.
//!
//! The exact path list produced by [`sanitize_torrent_paths`] is used for:
//! 1. Pre-add existence checks (warning before overwriting/seeding existing files).
//! 2. Passing `renamed_files` into `libtorrent` so Rust and `libtorrent` never disagree.
//! 3. Capturing `created_files_mask` and persisting `sanitized_paths_json` in SQLite.
//! 4. Deleting only unshared created files on removal.

use ndownloader_core::file::remove_file_checked;
use ndownloader_core::filename::sanitize;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Component, Path, PathBuf};

/// Raw file entry extracted from `.torrent` metadata (excluding v1 pad files).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RawTorrentFile {
    pub index: i32,
    pub raw_path: String,
    pub size: u64,
}

/// One deterministically sanitized file entry in a torrent.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SanitizedTorrentFile {
    pub index: i32,
    /// Relative `/`-separated path strictly inside `save_dir`.
    pub relative_path: String,
    pub size: u64,
}

impl SanitizedTorrentFile {
    /// Joins this relative path onto `save_dir` using native separators.
    pub fn full_path(&self, save_dir: &Path) -> PathBuf {
        join_relative(save_dir, &self.relative_path)
    }
}

/// Outcome of deleting a removed torrent's unshared created files.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct DeleteOutcome {
    pub deleted_files: usize,
    pub kept_preexisting: usize,
    pub kept_shared: usize,
    pub failed_files: Vec<(String, String)>,
}

impl DeleteOutcome {
    pub fn kept_total(&self) -> usize {
        self.kept_preexisting + self.kept_shared
    }

    /// Formats the optional user-facing status banner notice when files were kept.
    pub fn kept_notice(&self) -> Option<String> {
        let kept = self.kept_total();
        if kept == 0 {
            return None;
        }
        Some(format!(
            "Removed torrent; kept {kept} pre-existing or shared file(s)"
        ))
    }
}

/// Joins a sanitized `/`-separated relative path onto `save_dir`.
pub fn join_relative(save_dir: &Path, relative_path: &str) -> PathBuf {
    let mut out = save_dir.to_path_buf();
    for seg in relative_path.split('/').filter(|s| !s.is_empty()) {
        out.push(seg);
    }
    out
}

/// Normalizes a filesystem path into a comparison key for cross-torrent and
/// HTTP shared-path checks (case-insensitive on Windows/macOS, clean separators).
pub fn normalize_path_key(path: &Path) -> String {
    let resolved = fs::canonicalize(path).unwrap_or_else(|_| lexical_normalize(path));
    let s = resolved.to_string_lossy().replace('\\', "/");
    let trimmed = if let Some(rest) = s.strip_prefix("//?/UNC/") {
        std::borrow::Cow::Owned(format!("//{rest}"))
    } else if let Some(rest) = s.strip_prefix("//?/") {
        std::borrow::Cow::Borrowed(rest)
    } else {
        std::borrow::Cow::Borrowed(s.as_str())
    };
    if cfg!(any(windows, target_os = "macos")) {
        trimmed.to_lowercase()
    } else {
        trimmed.into_owned()
    }
}

fn lexical_normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn is_windows_drive_prefix(seg: &str) -> bool {
    let b = seg.as_bytes();
    b.len() == 2 && b[0].is_ascii_alphabetic() && b[1] == b':'
}

fn sanitize_raw_segments(raw_path: &str, index: i32) -> Vec<String> {
    let mut segs = Vec::new();
    for part in raw_path.split(['/', '\\']) {
        if part.is_empty() || part == "." || part == ".." || is_windows_drive_prefix(part) {
            continue;
        }
        let clean = sanitize(part);
        if !clean.is_empty() {
            segs.push(clean);
        }
    }
    if segs.is_empty() {
        segs.push(format!("file_{index}"));
    }
    segs
}

fn numbered_leaf(leaf: &str, n: u64) -> String {
    let suffix = format!(" ({n})");
    let (stem, ext) = match leaf.rfind('.') {
        Some(idx) if idx > 0 && idx + 1 < leaf.len() => (&leaf[..idx], &leaf[idx..]),
        _ => (leaf, ""),
    };
    // Keep within 200 UTF-8 bytes even after appending ` (n)`.
    let max_stem = 200usize.saturating_sub(suffix.len() + ext.len());
    let mut end = stem.len().min(max_stem);
    while end > 0 && !stem.is_char_boundary(end) {
        end -= 1;
    }
    let trimmed_stem = stem[..end].trim_end_matches(['.', ' ']);
    let base = if trimmed_stem.is_empty() {
        "file"
    } else {
        trimmed_stem
    };
    format!("{base}{suffix}{ext}")
}

/// Sanitizes every file path in `raw_files` and deterministically resolves both
/// case-insensitive duplicate filenames and file-vs-folder path clashes.
///
/// The returned list preserves the input order and `index` values so it maps
/// 1:1 to `libtorrent`'s `add_torrent_params::renamed_files`.
pub fn sanitize_torrent_paths(raw_files: &[RawTorrentFile]) -> Vec<SanitizedTorrentFile> {
    let cleaned: Vec<(i32, Vec<String>, u64)> = raw_files
        .iter()
        .map(|f| (f.index, sanitize_raw_segments(&f.raw_path, f.index), f.size))
        .collect();

    // Pass 1: collect every directory prefix needed by any file (case-folded) and
    // lock in the first-seen casing of each directory so Linux/macOS/Windows agree.
    let mut reserved_dirs: HashSet<String> = HashSet::new();
    let mut canonical_dir_seg: HashMap<String, String> = HashMap::new();
    for (_, segs, _) in &cleaned {
        if segs.len() < 2 {
            continue;
        }
        let mut lower_prefix = String::new();
        for seg in &segs[..segs.len() - 1] {
            if !lower_prefix.is_empty() {
                lower_prefix.push('/');
            }
            lower_prefix.push_str(&seg.to_lowercase());
            reserved_dirs.insert(lower_prefix.clone());
            canonical_dir_seg
                .entry(lower_prefix.clone())
                .or_insert_with(|| seg.clone());
        }
    }

    // Pass 2: assign every file a unique relative path that clashes neither with
    // another file (ignoring case) nor with any directory prefix.
    let mut used_files: HashSet<String> = HashSet::new();
    let mut out = Vec::with_capacity(cleaned.len());

    for (index, segs, size) in cleaned {
        let (parent_segs, leaf) = segs.split_at(segs.len() - 1);
        let leaf = &leaf[0];

        let mut canonical_parent = Vec::with_capacity(parent_segs.len());
        let mut lower_prefix = String::new();
        for seg in parent_segs {
            if !lower_prefix.is_empty() {
                lower_prefix.push('/');
            }
            lower_prefix.push_str(&seg.to_lowercase());
            let canon = canonical_dir_seg
                .get(&lower_prefix)
                .cloned()
                .unwrap_or_else(|| seg.clone());
            canonical_parent.push(canon);
        }

        let parent_str = canonical_parent.join("/");
        let mut chosen_rel = String::new();
        for attempt in 0u64.. {
            let candidate_leaf = if attempt == 0 {
                leaf.clone()
            } else {
                numbered_leaf(leaf, attempt)
            };
            let rel = if parent_str.is_empty() {
                candidate_leaf
            } else {
                format!("{parent_str}/{candidate_leaf}")
            };
            let rel_lower = rel.to_lowercase();
            if !used_files.contains(&rel_lower) && !reserved_dirs.contains(&rel_lower) {
                used_files.insert(rel_lower);
                chosen_rel = rel;
                break;
            }
        }

        out.push(SanitizedTorrentFile {
            index,
            relative_path: chosen_rel,
            size,
        });
    }

    out
}

/// Returns the indices of files from `files` that already exist on disk under
/// `save_dir` (used to warn before adding and to build `created_files_mask`).
pub fn existing_files_at(save_dir: &Path, files: &[SanitizedTorrentFile]) -> Vec<bool> {
    files
        .iter()
        .map(|f| f.full_path(save_dir).exists())
        .collect()
}

/// Encodes `created_files_mask` (`true` = created by this torrent, `false` = pre-existed)
/// as a compact `'1'`/`'0'` string for SQLite storage.
pub fn encode_created_mask(mask: &[bool]) -> String {
    mask.iter().map(|&b| if b { '1' } else { '0' }).collect()
}

/// Decodes a `'1'`/`'0'` mask string, padding missing entries as `false` (safe default:
/// never delete a file whose creation provenance is unknown).
pub fn decode_created_mask(encoded: &str, expected_len: usize) -> Vec<bool> {
    let mut out = vec![false; expected_len];
    for (slot, ch) in out.iter_mut().zip(encoded.chars()) {
        *slot = ch == '1';
    }
    out
}

/// Deletes only files created by this torrent that are NOT claimed by any other
/// non-deleting torrent or HTTP download, plus any leftover hidden `.parts` file
/// during startup recovery and empty subdirectories strictly inside `save_dir`.
///
/// Never deletes `save_dir` itself or any sibling/pre-existing/shared file.
pub fn delete_created_files(
    save_dir: &Path,
    sanitized_paths: &[String],
    created_mask: &[bool],
    protected_keys: &HashSet<String>,
    partfile_name: Option<&str>,
) -> DeleteOutcome {
    let mut outcome = DeleteOutcome::default();
    let mut candidate_dirs: HashSet<PathBuf> = HashSet::new();

    for (idx, rel) in sanitized_paths.iter().enumerate() {
        let was_created = created_mask.get(idx).copied().unwrap_or(false);
        let full = join_relative(save_dir, rel);
        if !was_created {
            if full.exists() {
                outcome.kept_preexisting += 1;
            }
            continue;
        }
        if !is_strictly_inside(save_dir, &full) {
            outcome
                .failed_files
                .push((rel.clone(), "refused path outside save_dir".into()));
            continue;
        }
        if has_symlink_component_under(save_dir, rel) {
            outcome
                .failed_files
                .push((rel.clone(), "refused symlink inside save_dir".into()));
            continue;
        }
        let key = normalize_path_key(&full);
        if protected_keys.contains(&key) {
            if full.exists() {
                outcome.kept_shared += 1;
            }
            continue;
        }

        let existed = full.exists();
        match remove_file_checked(&full) {
            Ok(()) => {
                if existed {
                    outcome.deleted_files += 1;
                }
                let mut cur = full.parent();
                while let Some(dir) = cur {
                    if dir == save_dir || !dir.starts_with(save_dir) {
                        break;
                    }
                    candidate_dirs.insert(dir.to_path_buf());
                    cur = dir.parent();
                }
            }
            Err(err) => {
                outcome.failed_files.push((rel.clone(), err.to_string()));
            }
        }
    }

    if let Some(pf) = partfile_name
        && !pf.is_empty()
        && !pf.contains(['/', '\\'])
    {
        let pf_path = save_dir.join(pf);
        let key = normalize_path_key(&pf_path);
        if !protected_keys.contains(&key)
            && let Err(err) = remove_file_checked(&pf_path)
        {
            outcome.failed_files.push((pf.to_string(), err.to_string()));
        }
    }

    // Remove empty subdirectories deepest-first, never touching `save_dir` itself
    // or traversing any symlinked directory component inside `save_dir`.
    let mut dirs: Vec<PathBuf> = candidate_dirs.into_iter().collect();
    dirs.sort_by_key(|d| std::cmp::Reverse(d.components().count()));
    for dir in dirs {
        if dir != save_dir && dir.starts_with(save_dir) && !path_has_symlink_under(save_dir, &dir) {
            let _ = fs::remove_dir(&dir);
        }
    }

    outcome
}

fn has_symlink_component_under(base: &Path, relative_path: &str) -> bool {
    let mut cur = base.to_path_buf();
    for seg in relative_path.split('/').filter(|s| !s.is_empty()) {
        cur.push(seg);
        if let Ok(meta) = fs::symlink_metadata(&cur)
            && meta.file_type().is_symlink()
        {
            return true;
        }
    }
    false
}

fn path_has_symlink_under(base: &Path, target: &Path) -> bool {
    let Ok(rel) = target.strip_prefix(base) else {
        return true;
    };
    let mut cur = base.to_path_buf();
    for comp in rel.components() {
        cur.push(comp.as_os_str());
        if let Ok(meta) = fs::symlink_metadata(&cur)
            && meta.file_type().is_symlink()
        {
            return true;
        }
    }
    false
}

fn is_strictly_inside(base: &Path, candidate: &Path) -> bool {
    let norm_base = lexical_normalize(base);
    let norm_cand = lexical_normalize(candidate);
    norm_cand != norm_base && norm_cand.starts_with(&norm_base)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raw(index: i32, path: &str) -> RawTorrentFile {
        RawTorrentFile {
            index,
            raw_path: path.into(),
            size: 1024,
        }
    }

    #[test]
    fn sanitize_strips_traversal_drive_prefixes_and_windows_reserved_names() {
        let files = sanitize_torrent_paths(&[
            raw(0, "../../../etc/passwd"),
            raw(1, r"C:\Windows\System32\CON.txt"),
            raw(2, "dir/nul"),
            raw(3, "dir/trailing. . "),
            raw(4, "../../.."),
        ]);
        let rels: Vec<&str> = files.iter().map(|f| f.relative_path.as_str()).collect();
        assert_eq!(
            rels,
            vec![
                "etc/passwd",
                "Windows/System32/_CON.txt",
                "dir/_nul",
                "dir/trailing",
                "file_4",
            ]
        );
    }

    #[test]
    fn sanitize_resolves_case_insensitive_duplicates_and_file_folder_clashes() {
        let files = sanitize_torrent_paths(&[
            raw(0, "pack/ReadMe.txt"),
            raw(1, "pack/readme.txt"),
            raw(2, "PACK/README.TXT"),
            raw(3, "foo"),
            raw(4, "foo/bar.txt"),
            raw(5, "sub/item/child.bin"),
            raw(6, "sub/ITEM"),
        ]);
        let rels: Vec<&str> = files.iter().map(|f| f.relative_path.as_str()).collect();
        assert_eq!(
            rels,
            vec![
                "pack/ReadMe.txt",
                "pack/readme (1).txt",
                "pack/README (2).TXT",
                "foo (1)",
                "foo/bar.txt",
                "sub/item/child.bin",
                "sub/ITEM (1)",
            ]
        );
    }

    #[test]
    fn delete_created_files_preserves_preexisting_shared_and_sibling_files_and_cleans_parts() {
        let dir = tempfile::tempdir().unwrap();
        let save_dir = dir.path();

        fs::create_dir_all(save_dir.join("pack/sub")).unwrap();
        fs::write(save_dir.join("pack/created.bin"), b"created").unwrap();
        fs::write(save_dir.join("pack/sub/created2.bin"), b"created2").unwrap();
        fs::write(save_dir.join("pack/preexisting.bin"), b"keep-me").unwrap();
        fs::write(save_dir.join("pack/shared.bin"), b"shared-with-other").unwrap();
        fs::write(save_dir.join("sibling.txt"), b"user-sibling").unwrap();
        fs::write(
            save_dir.join(".abcdef0123456789abcdef0123456789abcdef01.parts"),
            b"parts",
        )
        .unwrap();

        let paths = vec![
            "pack/created.bin".to_string(),
            "pack/sub/created2.bin".to_string(),
            "pack/preexisting.bin".to_string(),
            "pack/shared.bin".to_string(),
        ];
        let created_mask = vec![true, true, false, true];
        let mut protected = HashSet::new();
        protected.insert(normalize_path_key(&save_dir.join("pack/shared.bin")));

        let out = delete_created_files(
            save_dir,
            &paths,
            &created_mask,
            &protected,
            Some(".abcdef0123456789abcdef0123456789abcdef01.parts"),
        );

        assert_eq!(out.deleted_files, 2);
        assert_eq!(out.kept_preexisting, 1);
        assert_eq!(out.kept_shared, 1);
        assert!(out.failed_files.is_empty());
        assert_eq!(
            out.kept_notice().as_deref(),
            Some("Removed torrent; kept 2 pre-existing or shared file(s)")
        );

        assert!(!save_dir.join("pack/created.bin").exists());
        assert!(!save_dir.join("pack/sub/created2.bin").exists());
        assert!(
            !save_dir.join("pack/sub").exists(),
            "empty subdir should be removed"
        );
        assert!(
            !save_dir
                .join(".abcdef0123456789abcdef0123456789abcdef01.parts")
                .exists()
        );
        assert!(save_dir.join("pack/preexisting.bin").exists());
        assert!(save_dir.join("pack/shared.bin").exists());
        assert!(save_dir.join("sibling.txt").exists());
        assert!(save_dir.exists());
    }

    #[test]
    fn normalize_path_key_handles_unc_prefixes_and_delete_refuses_symlinks() {
        assert_eq!(
            normalize_path_key(Path::new(r"\\?\UNC\server\share\folder\file.bin")),
            normalize_path_key(Path::new(r"\\server\share\folder\file.bin"))
        );
        assert_eq!(
            normalize_path_key(Path::new(r"\\?\C:\Downloads\A.bin")),
            normalize_path_key(Path::new(r"C:/Downloads/A.bin"))
        );
        #[cfg(any(windows, target_os = "macos"))]
        assert_eq!(
            normalize_path_key(Path::new(r"\\?\UNC\Server\Share\Folder\file.bin")),
            normalize_path_key(Path::new(r"\\server\share\folder\file.bin"))
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let outer = tempfile::tempdir().unwrap();
            let save_dir = outer.path().join("save");
            let outside_dir = outer.path().join("outside");
            fs::create_dir_all(&save_dir).unwrap();
            fs::create_dir_all(&outside_dir).unwrap();
            let victim = outside_dir.join("victim.bin");
            fs::write(&victim, b"do-not-delete").unwrap();
            symlink(&outside_dir, save_dir.join("escape")).unwrap();

            let out = delete_created_files(
                &save_dir,
                &["escape/victim.bin".to_string()],
                &[true],
                &HashSet::new(),
                None,
            );
            assert_eq!(out.deleted_files, 0);
            assert!(!out.failed_files.is_empty());
            assert!(
                victim.exists(),
                "symlink traversal inside save_dir must never delete outside files"
            );
        }
    }
}
