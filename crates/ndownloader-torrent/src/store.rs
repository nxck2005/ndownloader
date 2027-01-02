//! SQLite persistence for torrents (`<data_dir>/torrents/torrents.sqlite`).
//!
//! Uses three tables (`torrents`, `torrent_metadata`, `torrent_resume_data`)
//! with `ON DELETE CASCADE`, `PRAGMA journal_mode = WAL`, `PRAGMA foreign_keys = ON`,
//! SQLite's default `PRAGMA synchronous = FULL`, and explicit `PRAGMA user_version`.

use crate::TorrentError;
use crate::paths::{
    SanitizedTorrentFile, decode_created_mask, encode_created_mask, join_relative,
    normalize_path_key,
};
use ndownloader_core::store::default_download_dir;
use rusqlite::{Connection, ErrorCode, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

pub const TORRENTS_DB_SCHEMA_VERSION: i32 = 1;

const SETTINGS_RESET_WARNING: &str =
    "Saved torrent settings were unreadable and reset to defaults (a backup was kept)";

/// Unique numeric identifier for one torrent row in `torrents.sqlite`.
///
/// Numeric IDs avoid hybrid v1+v2 infohash ambiguity.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
pub struct TorrentId(pub i64);

/// Sole persisted source of truth for whether a torrent is stopped.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub enum StopReason {
    #[default]
    None,
    User,
    SeedingLimit,
}

impl StopReason {
    pub fn as_db_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::User => "user",
            Self::SeedingLimit => "seeding_limit",
        }
    }

    pub fn from_db_str(s: &str) -> Self {
        match s {
            "user" => Self::User,
            "seeding_limit" => Self::SeedingLimit,
            _ => Self::None,
        }
    }

    pub fn is_stopped(self) -> bool {
        self != Self::None
    }
}

/// BitTorrent peer encryption policy (MSE/PE).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub enum EncryptionMode {
    #[default]
    Prefer,
    Require,
    Disable,
}

/// Persisted settings for the BitTorrent engine, loaded per-field from
/// `torrents.sqlite` (`settings` table, key `'torrent_settings'`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TorrentSettings {
    pub default_dir: PathBuf,
    pub listen_port: u16,
    pub enable_upnp: bool,
    pub enable_natpmp: bool,
    pub enable_dht: bool,
    pub enable_pex: bool,
    pub enable_lsd: bool,
    pub encryption_mode: EncryptionMode,
    pub download_limit_bps: u64,
    pub upload_limit_bps: u64,
    pub max_active_downloads: usize,
    pub max_active_seeds: usize,
    /// Default share ratio stop threshold (`Some(1.0)` by default, `Some(0.0)`
    /// stops immediately at 100%, `None` seeds forever).
    pub default_max_ratio: Option<f64>,
    /// Optional default max seeding duration in minutes (`None` = unlimited).
    pub default_max_seed_minutes: Option<u32>,
}

impl Default for TorrentSettings {
    fn default() -> Self {
        Self {
            default_dir: default_download_dir(),
            listen_port: 6881,
            enable_upnp: false,
            enable_natpmp: false,
            enable_dht: true,
            enable_pex: true,
            enable_lsd: false,
            encryption_mode: EncryptionMode::Prefer,
            download_limit_bps: 0,
            upload_limit_bps: 0,
            max_active_downloads: 3,
            max_active_seeds: 5,
            default_max_ratio: Some(1.0),
            default_max_seed_minutes: None,
        }
    }
}

/// Fields supplied when inserting a new torrent row into `torrents.sqlite`.
#[derive(Clone, Debug)]
pub struct NewTorrentRecord {
    pub infohash_v1: Option<String>,
    pub infohash_v2: Option<String>,
    pub display_name: String,
    pub magnet_uri: Option<String>,
    pub save_dir: PathBuf,
    pub stop_reason: StopReason,
    pub ignore_seeding_limits: bool,
    pub max_ratio: Option<f64>,
    pub max_seed_minutes: Option<u32>,
    pub sanitized_files: Vec<SanitizedTorrentFile>,
    pub created_files_mask: Vec<bool>,
    /// Present for `.torrent` adds and post-preview magnets; `None` for `"Add now"`
    /// magnets waiting for metadata.
    pub torrent_data: Option<Vec<u8>>,
}

/// Persisted metadata row loaded from `torrents` (without eagerly reading large
/// metadata or fast-resume BLOBs unless requested).
#[derive(Clone, Debug)]
pub struct TorrentRecord {
    pub id: TorrentId,
    pub infohash_v1: Option<String>,
    pub infohash_v2: Option<String>,
    pub display_name: String,
    pub magnet_uri: Option<String>,
    pub save_dir: PathBuf,
    pub stop_reason: StopReason,
    pub ignore_seeding_limits: bool,
    pub max_ratio: Option<f64>,
    pub max_seed_minutes: Option<u32>,
    pub sanitized_files: Vec<SanitizedTorrentFile>,
    pub created_files_mask: Vec<bool>,
    pub deleting: bool,
    pub added_at_ms: i64,
    pub has_metadata: bool,
}

/// Computes `libtorrent`'s hidden partfile name (`"." + hex(get_best()) + ".parts"`),
/// where `get_best()` is the truncated 20-byte v2 hash for v2/hybrid torrents,
/// and v1 otherwise.
pub fn partfile_name_for_hashes(
    infohash_v1: Option<&str>,
    infohash_v2: Option<&str>,
) -> Option<String> {
    if let Some(v2) = infohash_v2
        && v2.len() >= 40
    {
        return Some(format!(".{}.parts", &v2[..40]));
    }
    if let Some(v1) = infohash_v1
        && v1.len() == 40
    {
        return Some(format!(".{v1}.parts"));
    }
    None
}

impl TorrentRecord {
    pub fn partfile_name(&self) -> Option<String> {
        partfile_name_for_hashes(self.infohash_v1.as_deref(), self.infohash_v2.as_deref())
    }
}

/// Returns the default path `<data_dir>/torrents/torrents.sqlite`.
pub fn default_torrents_db_path(data_dir: &Path) -> PathBuf {
    data_dir.join("torrents").join("torrents.sqlite")
}

/// Thread-safe handle to `torrents.sqlite`.
#[derive(Clone)]
pub struct TorrentStore {
    conn: Arc<Mutex<Connection>>,
    settings_warning: Arc<Mutex<Option<String>>>,
}

impl TorrentStore {
    /// Opens or creates `torrents.sqlite` at `path`, applying owner-only Unix
    /// permissions, WAL mode, `foreign_keys = ON`, and SQLite default `synchronous = FULL`.
    pub fn open(path: &Path) -> Result<Self, TorrentError> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent).map_err(|e| TorrentError::Io(e.to_string()))?;
            restrict_unix_dir_mode(parent);
        }

        let conn = Connection::open(path).map_err(map_sqlite_err)?;
        init_schema(&conn)?;
        restrict_unix_db_files(path);
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            settings_warning: Arc::new(Mutex::new(None)),
        })
    }

    /// Opens an in-memory SQLite store (for unit tests).
    pub fn open_in_memory() -> Result<Self, TorrentError> {
        let conn = Connection::open_in_memory().map_err(map_sqlite_err)?;
        init_schema(&conn)?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            settings_warning: Arc::new(Mutex::new(None)),
        })
    }

    pub fn take_settings_warning(&self) -> Option<String> {
        self.settings_warning
            .lock()
            .expect("settings_warning mutex poisoned")
            .take()
    }

    /// Inserts a torrent row (and its `torrent_metadata` row when present) in one
    /// atomic SQLite transaction.
    pub fn insert_torrent(&self, rec: &NewTorrentRecord) -> Result<TorrentId, TorrentError> {
        let paths_json = serde_json::to_string(&rec.sanitized_files)
            .map_err(|e| TorrentError::Storage(format!("serialize sanitized_files: {e}")))?;
        let mask = encode_created_mask(&rec.created_files_mask);
        let added_at_ms = now_unix_ms();

        let mut conn = self.conn.lock().expect("torrent store mutex poisoned");
        let tx = conn.transaction().map_err(map_sqlite_err)?;
        tx.execute(
            "INSERT INTO torrents (
                infohash_v1, infohash_v2, display_name, magnet_uri, save_dir,
                stop_reason, ignore_seeding_limits, max_ratio, max_seed_minutes,
                sanitized_paths_json, created_files_mask, deleting, added_at_ms
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, 0, ?12)",
            params![
                rec.infohash_v1,
                rec.infohash_v2,
                rec.display_name,
                rec.magnet_uri,
                rec.save_dir.to_string_lossy().as_ref(),
                rec.stop_reason.as_db_str(),
                i64::from(rec.ignore_seeding_limits),
                rec.max_ratio,
                rec.max_seed_minutes.map(i64::from),
                paths_json,
                mask,
                added_at_ms,
            ],
        )
        .map_err(map_sqlite_err)?;
        let id = TorrentId(tx.last_insert_rowid());

        if let Some(meta) = &rec.torrent_data {
            tx.execute(
                "INSERT INTO torrent_metadata (torrent_id, torrent_data) VALUES (?1, ?2)",
                params![id.0, meta],
            )
            .map_err(map_sqlite_err)?;
        }
        tx.commit().map_err(map_sqlite_err)?;
        Ok(id)
    }

    /// Completes an `"Add now"` magnet row once metadata arrives, writing both
    /// `torrents` updates and `torrent_metadata` in a single transaction.
    #[allow(clippy::too_many_arguments)]
    pub fn attach_metadata(
        &self,
        id: TorrentId,
        infohash_v1: Option<&str>,
        infohash_v2: Option<&str>,
        display_name: &str,
        sanitized_files: &[SanitizedTorrentFile],
        created_files_mask: &[bool],
        stop_reason: StopReason,
        torrent_data: &[u8],
    ) -> Result<(), TorrentError> {
        let paths_json = serde_json::to_string(sanitized_files)
            .map_err(|e| TorrentError::Storage(format!("serialize sanitized_files: {e}")))?;
        let mask = encode_created_mask(created_files_mask);

        let mut conn = self.conn.lock().expect("torrent store mutex poisoned");
        let tx = conn.transaction().map_err(map_sqlite_err)?;
        tx.execute(
            "UPDATE torrents
             SET infohash_v1 = ?2, infohash_v2 = ?3, display_name = ?4,
                 sanitized_paths_json = ?5, created_files_mask = ?6, stop_reason = ?7
             WHERE id = ?1",
            params![
                id.0,
                infohash_v1,
                infohash_v2,
                display_name,
                paths_json,
                mask,
                stop_reason.as_db_str(),
            ],
        )
        .map_err(map_sqlite_err)?;
        tx.execute(
            "INSERT INTO torrent_metadata (torrent_id, torrent_data) VALUES (?1, ?2)
             ON CONFLICT(torrent_id) DO UPDATE SET torrent_data = excluded.torrent_data",
            params![id.0, torrent_data],
        )
        .map_err(map_sqlite_err)?;
        tx.commit().map_err(map_sqlite_err)?;
        Ok(())
    }

    pub fn load_all(&self) -> Result<Vec<TorrentRecord>, TorrentError> {
        let conn = self.conn.lock().expect("torrent store mutex poisoned");
        let mut stmt = conn
            .prepare(
                "SELECT t.id, t.infohash_v1, t.infohash_v2, t.display_name, t.magnet_uri,
                        t.save_dir, t.stop_reason, t.ignore_seeding_limits, t.max_ratio,
                        t.max_seed_minutes, t.sanitized_paths_json, t.created_files_mask,
                        t.deleting, t.added_at_ms,
                        EXISTS(SELECT 1 FROM torrent_metadata m WHERE m.torrent_id = t.id)
                 FROM torrents t
                 ORDER BY t.id ASC",
            )
            .map_err(map_sqlite_err)?;
        let rows = stmt
            .query_map([], row_to_record)
            .map_err(map_sqlite_err)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(map_sqlite_err)?;
        Ok(rows)
    }

    pub fn load_metadata(&self, id: TorrentId) -> Result<Option<Vec<u8>>, TorrentError> {
        let conn = self.conn.lock().expect("torrent store mutex poisoned");
        conn.query_row(
            "SELECT torrent_data FROM torrent_metadata WHERE torrent_id = ?1",
            params![id.0],
            |row| row.get(0),
        )
        .optional()
        .map_err(map_sqlite_err)
    }

    pub fn load_resume_data(&self, id: TorrentId) -> Result<Option<Vec<u8>>, TorrentError> {
        let conn = self.conn.lock().expect("torrent store mutex poisoned");
        conn.query_row(
            "SELECT resume_data FROM torrent_resume_data WHERE torrent_id = ?1",
            params![id.0],
            |row| row.get(0),
        )
        .optional()
        .map_err(map_sqlite_err)
    }

    pub fn save_resume_data(&self, id: TorrentId, blob: &[u8]) -> Result<(), TorrentError> {
        let conn = self.conn.lock().expect("torrent store mutex poisoned");
        conn.execute(
            "INSERT INTO torrent_resume_data (torrent_id, resume_data) VALUES (?1, ?2)
             ON CONFLICT(torrent_id) DO UPDATE SET resume_data = excluded.resume_data",
            params![id.0, blob],
        )
        .map_err(map_sqlite_err)?;
        Ok(())
    }

    pub fn clear_resume_data(&self, id: TorrentId) -> Result<(), TorrentError> {
        let conn = self.conn.lock().expect("torrent store mutex poisoned");
        conn.execute(
            "DELETE FROM torrent_resume_data WHERE torrent_id = ?1",
            params![id.0],
        )
        .map_err(map_sqlite_err)?;
        Ok(())
    }

    pub fn update_stop_reason(
        &self,
        id: TorrentId,
        reason: StopReason,
        ignore_seeding_limits: bool,
    ) -> Result<(), TorrentError> {
        let conn = self.conn.lock().expect("torrent store mutex poisoned");
        conn.execute(
            "UPDATE torrents SET stop_reason = ?2, ignore_seeding_limits = ?3 WHERE id = ?1",
            params![id.0, reason.as_db_str(), i64::from(ignore_seeding_limits)],
        )
        .map_err(map_sqlite_err)?;
        Ok(())
    }

    pub fn update_seeding_limits(
        &self,
        id: TorrentId,
        max_ratio: Option<f64>,
        max_seed_minutes: Option<u32>,
        ignore_seeding_limits: bool,
    ) -> Result<(), TorrentError> {
        let conn = self.conn.lock().expect("torrent store mutex poisoned");
        conn.execute(
            "UPDATE torrents
             SET max_ratio = ?2, max_seed_minutes = ?3, ignore_seeding_limits = ?4
             WHERE id = ?1",
            params![
                id.0,
                max_ratio,
                max_seed_minutes.map(i64::from),
                i64::from(ignore_seeding_limits),
            ],
        )
        .map_err(map_sqlite_err)?;
        Ok(())
    }

    pub fn update_save_dir(
        &self,
        id: TorrentId,
        save_dir: &Path,
        created_files_mask: Option<&[bool]>,
    ) -> Result<(), TorrentError> {
        let conn = self.conn.lock().expect("torrent store mutex poisoned");
        if let Some(mask) = created_files_mask {
            conn.execute(
                "UPDATE torrents SET save_dir = ?2, created_files_mask = ?3 WHERE id = ?1",
                params![
                    id.0,
                    save_dir.to_string_lossy().as_ref(),
                    encode_created_mask(mask),
                ],
            )
            .map_err(map_sqlite_err)?;
        } else {
            conn.execute(
                "UPDATE torrents SET save_dir = ?2 WHERE id = ?1",
                params![id.0, save_dir.to_string_lossy().as_ref()],
            )
            .map_err(map_sqlite_err)?;
        }
        Ok(())
    }

    pub fn update_created_mask(
        &self,
        id: TorrentId,
        created_files_mask: &[bool],
    ) -> Result<(), TorrentError> {
        let conn = self.conn.lock().expect("torrent store mutex poisoned");
        conn.execute(
            "UPDATE torrents SET created_files_mask = ?2 WHERE id = ?1",
            params![id.0, encode_created_mask(created_files_mask)],
        )
        .map_err(map_sqlite_err)?;
        Ok(())
    }

    pub fn mark_deleting(&self, id: TorrentId) -> Result<(), TorrentError> {
        let conn = self.conn.lock().expect("torrent store mutex poisoned");
        conn.execute(
            "UPDATE torrents SET deleting = 1 WHERE id = ?1",
            params![id.0],
        )
        .map_err(map_sqlite_err)?;
        Ok(())
    }

    pub fn delete_torrent(&self, id: TorrentId) -> Result<(), TorrentError> {
        let conn = self.conn.lock().expect("torrent store mutex poisoned");
        conn.execute("DELETE FROM torrents WHERE id = ?1", params![id.0])
            .map_err(map_sqlite_err)?;
        Ok(())
    }

    /// Finds any non-deleting (`deleting = 0`) torrent matching either `v1` or `v2`
    /// infohash (ignoring `exclude_id` if provided).
    pub fn find_duplicate(
        &self,
        infohash_v1: Option<&str>,
        infohash_v2: Option<&str>,
        exclude_id: Option<TorrentId>,
    ) -> Result<Option<TorrentId>, TorrentError> {
        let v1 = infohash_v1.filter(|s| !s.is_empty());
        let v2 = infohash_v2.filter(|s| !s.is_empty());
        if v1.is_none() && v2.is_none() {
            return Ok(None);
        }
        let conn = self.conn.lock().expect("torrent store mutex poisoned");
        let excluded = exclude_id.map(|id| id.0).unwrap_or(-1);
        let found = conn
            .query_row(
                "SELECT id FROM torrents
                 WHERE deleting = 0 AND id != ?1
                   AND ((?2 IS NOT NULL AND infohash_v1 = ?2)
                     OR (?3 IS NOT NULL AND infohash_v2 = ?3))
                 LIMIT 1",
                params![excluded, v1, v2],
                |row| row.get::<_, i64>(0),
            )
            .optional()
            .map_err(map_sqlite_err)?;
        Ok(found.map(TorrentId))
    }

    /// Strips any paths overlapping `(new_save_dir, new_files)` or matching
    /// `new_partfile_name` from all pending `deleting = 1` rows so a retried delete
    /// can never touch newly added files or a live torrent's `.parts` file.
    /// Deletes any `deleting = 1` row that has no remaining created files left.
    pub fn strip_paths_from_deleting_rows(
        &self,
        new_save_dir: &Path,
        new_files: &[SanitizedTorrentFile],
        new_partfile_name: Option<&str>,
    ) -> Result<usize, TorrentError> {
        if new_files.is_empty() && new_partfile_name.is_none() {
            return Ok(0);
        }
        let new_keys: HashSet<String> = new_files
            .iter()
            .map(|f| normalize_path_key(&f.full_path(new_save_dir)))
            .collect();
        let new_pf_key = new_partfile_name
            .filter(|pf| !pf.is_empty())
            .map(|pf| normalize_path_key(&new_save_dir.join(pf)));

        let mut conn = self.conn.lock().expect("torrent store mutex poisoned");
        let tx = conn.transaction().map_err(map_sqlite_err)?;
        struct DeletingRow {
            id: i64,
            save_dir: String,
            paths_json: String,
            mask_str: String,
            infohash_v1: Option<String>,
            infohash_v2: Option<String>,
        }
        let rows: Vec<DeletingRow> = {
            let mut stmt = tx
                .prepare(
                    "SELECT id, save_dir, sanitized_paths_json, created_files_mask,
                            infohash_v1, infohash_v2
                     FROM torrents WHERE deleting = 1",
                )
                .map_err(map_sqlite_err)?;
            stmt.query_map([], |r| {
                Ok(DeletingRow {
                    id: r.get(0)?,
                    save_dir: r.get(1)?,
                    paths_json: r.get(2)?,
                    mask_str: r.get(3)?,
                    infohash_v1: r.get(4)?,
                    infohash_v2: r.get(5)?,
                })
            })
            .map_err(map_sqlite_err)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(map_sqlite_err)?
        };

        let mut stripped_total = 0usize;
        for row in rows {
            let files: Vec<SanitizedTorrentFile> =
                serde_json::from_str(&row.paths_json).unwrap_or_default();
            let mut mask = decode_created_mask(&row.mask_str, files.len());
            let dir = PathBuf::from(&row.save_dir);
            let mut changed = false;
            for (idx, f) in files.iter().enumerate() {
                if mask[idx]
                    && new_keys
                        .contains(&normalize_path_key(&join_relative(&dir, &f.relative_path)))
                {
                    mask[idx] = false;
                    changed = true;
                    stripped_total += 1;
                }
            }
            let pf_matches = new_pf_key.as_ref().is_some_and(|npf| {
                partfile_name_for_hashes(row.infohash_v1.as_deref(), row.infohash_v2.as_deref())
                    .is_some_and(|pf| normalize_path_key(&dir.join(pf)) == *npf)
            });
            if !changed && !(pf_matches && mask.iter().all(|&b| !b)) {
                continue;
            }
            if mask.iter().all(|&b| !b) {
                tx.execute("DELETE FROM torrents WHERE id = ?1", params![row.id])
                    .map_err(map_sqlite_err)?;
            } else {
                tx.execute(
                    "UPDATE torrents SET created_files_mask = ?2 WHERE id = ?1",
                    params![row.id, encode_created_mask(&mask)],
                )
                .map_err(map_sqlite_err)?;
            }
        }
        tx.commit().map_err(map_sqlite_err)?;
        Ok(stripped_total)
    }

    /// Collects normalized path keys (both regular files and hidden `.parts` files)
    /// claimed by all non-deleting (`deleting = 0`) torrents other than `exclude_id`.
    pub fn active_path_keys(&self, exclude_id: TorrentId) -> Result<HashSet<String>, TorrentError> {
        let conn = self.conn.lock().expect("torrent store mutex poisoned");
        let mut stmt = conn
            .prepare(
                "SELECT save_dir, sanitized_paths_json, infohash_v1, infohash_v2 FROM torrents
                 WHERE deleting = 0 AND id != ?1",
            )
            .map_err(map_sqlite_err)?;
        let mut keys = HashSet::new();
        let rows = stmt
            .query_map(params![exclude_id.0], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, Option<String>>(3)?,
                ))
            })
            .map_err(map_sqlite_err)?;
        for row in rows {
            let (save_dir_str, paths_json, v1, v2) = row.map_err(map_sqlite_err)?;
            let dir = PathBuf::from(save_dir_str);
            let files: Vec<SanitizedTorrentFile> =
                serde_json::from_str(&paths_json).unwrap_or_default();
            for f in files {
                keys.insert(normalize_path_key(&join_relative(&dir, &f.relative_path)));
            }
            if let Some(pf) = partfile_name_for_hashes(v1.as_deref(), v2.as_deref()) {
                keys.insert(normalize_path_key(&dir.join(pf)));
            }
        }
        Ok(keys)
    }

    /// Loads `TorrentSettings` per-field, preserving unknown keys and backing up
    /// unreadable JSON / BLOB / invalid UTF-8 values before resetting to defaults.
    pub fn load_settings(&self) -> Result<TorrentSettings, TorrentError> {
        let mut conn = self.conn.lock().expect("torrent store mutex poisoned");
        let map = match read_settings_object(&conn)? {
            None => return Ok(TorrentSettings::default()),
            Some(Some(map)) => map,
            Some(None) => {
                let tx = conn.transaction().map_err(map_sqlite_err)?;
                backup_corrupt_settings(&tx)?;
                tx.execute("DELETE FROM settings WHERE key = 'torrent_settings'", [])
                    .map_err(map_sqlite_err)?;
                tx.commit().map_err(map_sqlite_err)?;
                drop(conn);
                *self
                    .settings_warning
                    .lock()
                    .expect("settings_warning mutex poisoned") =
                    Some(SETTINGS_RESET_WARNING.to_string());
                return Ok(TorrentSettings::default());
            }
        };

        let mut s = TorrentSettings::default();
        take_field(&map, "default_dir", &mut s.default_dir);
        take_field(&map, "listen_port", &mut s.listen_port);
        take_field(&map, "enable_upnp", &mut s.enable_upnp);
        take_field(&map, "enable_natpmp", &mut s.enable_natpmp);
        take_field(&map, "enable_dht", &mut s.enable_dht);
        take_field(&map, "enable_pex", &mut s.enable_pex);
        take_field(&map, "enable_lsd", &mut s.enable_lsd);
        take_field(&map, "encryption_mode", &mut s.encryption_mode);
        take_field(&map, "download_limit_bps", &mut s.download_limit_bps);
        take_field(&map, "upload_limit_bps", &mut s.upload_limit_bps);
        take_field(&map, "max_active_downloads", &mut s.max_active_downloads);
        take_field(&map, "max_active_seeds", &mut s.max_active_seeds);
        take_field(&map, "default_max_ratio", &mut s.default_max_ratio);
        take_field(
            &map,
            "default_max_seed_minutes",
            &mut s.default_max_seed_minutes,
        );
        Ok(s)
    }

    pub fn save_settings(&self, settings: &TorrentSettings) -> Result<(), TorrentError> {
        let mut conn = self.conn.lock().expect("torrent store mutex poisoned");
        let tx = conn.transaction().map_err(map_sqlite_err)?;
        let mut backed_up = false;
        let mut merged = match read_settings_object(&tx)? {
            None => serde_json::Map::new(),
            Some(Some(map)) => map,
            Some(None) => {
                backup_corrupt_settings(&tx)?;
                backed_up = true;
                serde_json::Map::new()
            }
        };
        let serde_json::Value::Object(updated) = serde_json::to_value(settings)
            .map_err(|e| TorrentError::Storage(format!("serialize TorrentSettings: {e}")))?
        else {
            return Err(TorrentError::Storage(
                "serialized TorrentSettings was not a JSON object".into(),
            ));
        };
        merged.extend(updated);
        let json = serde_json::to_string(&merged)
            .map_err(|e| TorrentError::Storage(format!("serialize TorrentSettings: {e}")))?;
        tx.execute(
            "INSERT INTO settings (key, value) VALUES ('torrent_settings', ?1)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![json],
        )
        .map_err(map_sqlite_err)?;
        tx.commit().map_err(map_sqlite_err)?;
        drop(conn);
        if backed_up {
            *self
                .settings_warning
                .lock()
                .expect("settings_warning mutex poisoned") =
                Some(SETTINGS_RESET_WARNING.to_string());
        }
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn conn_for_test(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.conn.lock().expect("torrent store mutex poisoned")
    }
}

fn init_schema(conn: &Connection) -> Result<(), TorrentError> {
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA foreign_keys = ON;
         PRAGMA busy_timeout = 5000;

         CREATE TABLE IF NOT EXISTS torrents (
             id                    INTEGER PRIMARY KEY AUTOINCREMENT,
             infohash_v1           TEXT,
             infohash_v2           TEXT,
             display_name          TEXT NOT NULL,
             magnet_uri            TEXT,
             save_dir              TEXT NOT NULL,
             stop_reason           TEXT NOT NULL DEFAULT 'none',
             ignore_seeding_limits INTEGER NOT NULL DEFAULT 0,
             max_ratio             REAL,
             max_seed_minutes      INTEGER,
             sanitized_paths_json  TEXT NOT NULL DEFAULT '[]',
             created_files_mask    TEXT NOT NULL DEFAULT '',
             deleting              INTEGER NOT NULL DEFAULT 0,
             added_at_ms           INTEGER NOT NULL
         );

         CREATE INDEX IF NOT EXISTS idx_torrents_v1 ON torrents(infohash_v1);
         CREATE INDEX IF NOT EXISTS idx_torrents_v2 ON torrents(infohash_v2);

         CREATE TABLE IF NOT EXISTS torrent_metadata (
             torrent_id   INTEGER PRIMARY KEY REFERENCES torrents(id) ON DELETE CASCADE,
             torrent_data BLOB NOT NULL
         );

         CREATE TABLE IF NOT EXISTS torrent_resume_data (
             torrent_id  INTEGER PRIMARY KEY REFERENCES torrents(id) ON DELETE CASCADE,
             resume_data BLOB NOT NULL
         );

         CREATE TABLE IF NOT EXISTS settings (
             key   TEXT PRIMARY KEY,
             value TEXT NOT NULL
         );",
    )
    .map_err(map_sqlite_err)?;

    let user_ver: i32 = conn
        .query_row("PRAGMA user_version;", [], |r| r.get(0))
        .map_err(map_sqlite_err)?;
    if user_ver == 0 {
        conn.pragma_update(None, "user_version", TORRENTS_DB_SCHEMA_VERSION)
            .map_err(map_sqlite_err)?;
    } else if user_ver != TORRENTS_DB_SCHEMA_VERSION {
        return Err(TorrentError::Storage(format!(
            "unsupported torrents.sqlite schema version {user_ver} (expected {TORRENTS_DB_SCHEMA_VERSION})"
        )));
    }
    Ok(())
}

fn row_to_record(row: &rusqlite::Row<'_>) -> rusqlite::Result<TorrentRecord> {
    let paths_json: String = row.get(10)?;
    let sanitized_files: Vec<SanitizedTorrentFile> =
        serde_json::from_str(&paths_json).unwrap_or_default();
    let mask_str: String = row.get(11)?;
    let created_files_mask = decode_created_mask(&mask_str, sanitized_files.len());
    let stop_str: String = row.get(6)?;
    let max_seed: Option<i64> = row.get(9)?;

    Ok(TorrentRecord {
        id: TorrentId(row.get(0)?),
        infohash_v1: row.get(1)?,
        infohash_v2: row.get(2)?,
        display_name: row.get(3)?,
        magnet_uri: row.get(4)?,
        save_dir: PathBuf::from(row.get::<_, String>(5)?),
        stop_reason: StopReason::from_db_str(&stop_str),
        ignore_seeding_limits: row.get::<_, i64>(7)? != 0,
        max_ratio: row.get(8)?,
        max_seed_minutes: max_seed.and_then(|v| u32::try_from(v).ok()),
        sanitized_files,
        created_files_mask,
        deleting: row.get::<_, i64>(12)? != 0,
        added_at_ms: row.get(13)?,
        has_metadata: row.get::<_, i64>(14)? != 0,
    })
}

fn read_settings_object(
    conn: &Connection,
) -> Result<Option<Option<serde_json::Map<String, serde_json::Value>>>, TorrentError> {
    let raw = conn
        .query_row(
            "SELECT value FROM settings WHERE key = 'torrent_settings'",
            [],
            |row| {
                let parsed = match row.get_ref(0)? {
                    rusqlite::types::ValueRef::Text(bytes) => std::str::from_utf8(bytes)
                        .ok()
                        .and_then(|s| serde_json::from_str::<serde_json::Value>(s).ok())
                        .and_then(|v| match v {
                            serde_json::Value::Object(map) => Some(map),
                            _ => None,
                        }),
                    _ => None,
                };
                Ok(parsed)
            },
        )
        .optional()
        .map_err(map_sqlite_err)?;
    Ok(raw)
}

fn backup_corrupt_settings(tx: &rusqlite::Transaction<'_>) -> Result<(), TorrentError> {
    tx.execute(
        "INSERT INTO settings (key, value)
         SELECT 'torrent_settings_backup', value FROM settings WHERE key = 'torrent_settings'
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        [],
    )
    .map_err(map_sqlite_err)?;
    Ok(())
}

fn take_field<T: serde::de::DeserializeOwned>(
    map: &serde_json::Map<String, serde_json::Value>,
    key: &str,
    slot: &mut T,
) {
    if let Some(val) = map.get(key)
        && let Ok(parsed) = serde_json::from_value(val.clone())
    {
        *slot = parsed;
    }
}

fn map_sqlite_err(err: rusqlite::Error) -> TorrentError {
    if let rusqlite::Error::SqliteFailure(ref f, _) = err
        && f.code == ErrorCode::TooBig
    {
        return TorrentError::ResumeDataTooLarge;
    }
    TorrentError::Storage(err.to_string())
}

fn now_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(unix)]
fn restrict_unix_dir_mode(dir: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
}

#[cfg(not(unix))]
fn restrict_unix_dir_mode(_dir: &Path) {}

#[cfg(unix)]
fn restrict_unix_db_files(db_path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let mode = fs::Permissions::from_mode(0o600);
    let _ = fs::set_permissions(db_path, mode.clone());
    let base = db_path.as_os_str();
    for suffix in ["-wal", "-shm"] {
        let mut p = base.to_os_string();
        p.push(suffix);
        let sidecar = PathBuf::from(p);
        if sidecar.exists() {
            let _ = fs::set_permissions(&sidecar, mode.clone());
        }
    }
}

#[cfg(not(unix))]
fn restrict_unix_db_files(_db_path: &Path) {}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_new_record(save_dir: &Path) -> NewTorrentRecord {
        NewTorrentRecord {
            infohash_v1: Some("a".repeat(40)),
            infohash_v2: Some("b".repeat(64)),
            display_name: "sample".into(),
            magnet_uri: None,
            save_dir: save_dir.to_path_buf(),
            stop_reason: StopReason::None,
            ignore_seeding_limits: false,
            max_ratio: None,
            max_seed_minutes: None,
            sanitized_files: vec![
                SanitizedTorrentFile {
                    index: 0,
                    relative_path: "pack/a.bin".into(),
                    size: 1024,
                },
                SanitizedTorrentFile {
                    index: 1,
                    relative_path: "pack/b.bin".into(),
                    size: 2048,
                },
            ],
            created_files_mask: vec![true, true],
            torrent_data: Some(b"fake-torrent-metadata".to_vec()),
        }
    }

    #[test]
    fn schema_pragmas_three_table_cascade_and_duplicate_matching_work() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = default_torrents_db_path(dir.path());
        let store = TorrentStore::open(&db_path).unwrap();

        {
            let conn = store.conn_for_test();
            let jm: String = conn
                .query_row("PRAGMA journal_mode;", [], |r| r.get(0))
                .unwrap();
            let sync: i64 = conn
                .query_row("PRAGMA synchronous;", [], |r| r.get(0))
                .unwrap();
            let fk: i64 = conn
                .query_row("PRAGMA foreign_keys;", [], |r| r.get(0))
                .unwrap();
            let uv: i32 = conn
                .query_row("PRAGMA user_version;", [], |r| r.get(0))
                .unwrap();
            assert_eq!(jm.to_ascii_lowercase(), "wal");
            assert_eq!(sync, 2, "PRAGMA synchronous must stay FULL (2)");
            assert_eq!(fk, 1);
            assert_eq!(uv, TORRENTS_DB_SCHEMA_VERSION);
        }

        let id = store
            .insert_torrent(&sample_new_record(dir.path()))
            .unwrap();
        store.save_resume_data(id, b"resume-blob").unwrap();

        assert_eq!(
            store.load_metadata(id).unwrap().as_deref(),
            Some(b"fake-torrent-metadata".as_slice())
        );
        assert_eq!(
            store.load_resume_data(id).unwrap().as_deref(),
            Some(b"resume-blob".as_slice())
        );

        // Matches by either v1 or v2 infohash.
        assert_eq!(
            store
                .find_duplicate(Some(&"a".repeat(40)), None, None)
                .unwrap(),
            Some(id)
        );
        assert_eq!(
            store
                .find_duplicate(None, Some(&"b".repeat(64)), None)
                .unwrap(),
            Some(id)
        );

        // Deleting row cascades to both metadata and resume tables.
        store.delete_torrent(id).unwrap();
        assert!(store.load_metadata(id).unwrap().is_none());
        assert!(store.load_resume_data(id).unwrap().is_none());
    }

    #[test]
    fn strip_paths_from_deleting_rows_protects_readded_files() {
        let dir = tempfile::tempdir().unwrap();
        let store = TorrentStore::open_in_memory().unwrap();
        let id = store
            .insert_torrent(&sample_new_record(dir.path()))
            .unwrap();
        store.mark_deleting(id).unwrap();

        // Deleting rows are ignored by duplicate detection.
        assert_eq!(
            store
                .find_duplicate(Some(&"a".repeat(40)), None, None)
                .unwrap(),
            None
        );

        // Re-adding only `pack/a.bin` clears bit 0 while keeping bit 1 for deletion.
        let stripped = store
            .strip_paths_from_deleting_rows(
                dir.path(),
                &[SanitizedTorrentFile {
                    index: 0,
                    relative_path: "pack/a.bin".into(),
                    size: 1024,
                }],
                None,
            )
            .unwrap();
        assert_eq!(stripped, 1);
        let rows = store.load_all().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].created_files_mask, vec![false, true]);

        // Re-adding `pack/b.bin` too removes the now-empty `deleting = 1` row completely.
        let stripped2 = store
            .strip_paths_from_deleting_rows(
                dir.path(),
                &[SanitizedTorrentFile {
                    index: 1,
                    relative_path: "pack/b.bin".into(),
                    size: 2048,
                }],
                None,
            )
            .unwrap();
        assert_eq!(stripped2, 1);
        assert!(store.load_all().unwrap().is_empty());

        // Opening a database with a newer schema `user_version` must fail cleanly.
        let future_db = dir.path().join("future.sqlite");
        {
            let conn = Connection::open(&future_db).unwrap();
            conn.execute_batch("PRAGMA user_version = 999;").unwrap();
        }
        let err = TorrentStore::open(&future_db).err();
        assert!(
            matches!(err, Some(TorrentError::Storage(_))),
            "newer schema user_version must be rejected, got {err:?}"
        );
    }

    #[test]
    fn torrent_settings_loads_per_field_and_backs_up_corrupt_or_blob_values() {
        let store = TorrentStore::open_in_memory().unwrap();

        // One bad field only resets that field; unknown future keys are preserved.
        {
            let conn = store.conn_for_test();
            conn.execute(
                "INSERT INTO settings (key, value) VALUES ('torrent_settings', ?1)",
                params![r#"{"listen_port":7777,"enable_dht":"not-a-bool","future_flag":42}"#],
            )
            .unwrap();
        }
        let loaded = store.load_settings().unwrap();
        assert_eq!(loaded.listen_port, 7777);
        assert!(
            loaded.enable_dht,
            "bad bool field falls back to default true"
        );
        assert_eq!(loaded.default_max_ratio, Some(1.0));
        assert!(store.take_settings_warning().is_none());

        store.save_settings(&loaded).unwrap();
        let saved_json: String = store
            .conn_for_test()
            .query_row(
                "SELECT value FROM settings WHERE key = 'torrent_settings'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(saved_json.contains("\"future_flag\":42"));

        // Corrupt raw BLOB value backs up losslessly, resets to defaults, warns, and allows saving.
        {
            let conn = store.conn_for_test();
            conn.execute(
                "UPDATE settings SET value = ?1 WHERE key = 'torrent_settings'",
                params![vec![0xffu8, 0xfe, 0x00, 0x01]],
            )
            .unwrap();
        }
        let recovered = store.load_settings().unwrap();
        assert_eq!(recovered, TorrentSettings::default());
        assert!(store.take_settings_warning().is_some());
        let backup: Vec<u8> = store
            .conn_for_test()
            .query_row(
                "SELECT value FROM settings WHERE key = 'torrent_settings_backup'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(backup, vec![0xffu8, 0xfe, 0x00, 0x01]);
        store.save_settings(&recovered).unwrap();
    }
}
