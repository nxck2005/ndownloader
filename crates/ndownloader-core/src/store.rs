//! SQLite persistence for downloads, completed chunk indices, and crash recovery.

use crate::client::DEFAULT_THREADS;
use crate::manager::DEFAULT_MAX_ACTIVE;
use crate::{
    Category, CoreError, DownloadId, DownloadState, DownloadTarget, PackageId, RequestSpec,
};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

/// How the downloads list is drawn.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub enum ListLayout {
    #[default]
    Roomy,
    Compact,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub enum ThemeChoice {
    #[default]
    System,
    Dark,
    Light,
}

/// Persisted application settings stored in SQLite.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct AppSettings {
    pub default_dir: PathBuf,
    pub max_active: usize,
    pub threads_per_download: usize,
    pub global_speed_limit_bps: u64,
    pub force_http1: bool,
    pub minimize_to_tray: bool,
    /// Only used by copies that were installed with the Windows installer.
    pub auto_update: bool,
    pub clipboard_monitor: bool,
    pub list_layout: ListLayout,
    pub theme: ThemeChoice,
    /// The browser extension has reached the app from Firefox.
    pub firefox_connected: bool,
    /// The same for Chrome, Brave, Edge, and Chromium.
    pub chromium_connected: bool,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            default_dir: default_download_dir(),
            max_active: DEFAULT_MAX_ACTIVE,
            threads_per_download: DEFAULT_THREADS,
            global_speed_limit_bps: 0,
            force_http1: true,
            minimize_to_tray: true,
            auto_update: true,
            clipboard_monitor: false,
            list_layout: ListLayout::default(),
            theme: ThemeChoice::default(),
            firefox_connected: false,
            chromium_connected: false,
        }
    }
}

/// Standard OS app-data directory (`~/.local/share/ndownloader` on Linux,
/// `%APPDATA%\ndownloader` on Windows).
pub fn default_data_dir() -> PathBuf {
    dirs::data_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("ndownloader")
}

/// Standard OS downloads directory, falling back to home or `.`.
pub fn default_download_dir() -> PathBuf {
    dirs::download_dir()
        .or_else(dirs::home_dir)
        .unwrap_or_else(|| PathBuf::from("."))
}

/// Current user's home directory, when available from the OS.
pub fn home_dir() -> Option<PathBuf> {
    dirs::home_dir()
}

/// Input used when inserting a new download into the database.
#[derive(Clone, Debug)]
pub struct NewDownloadRecord {
    pub package_id: Option<PackageId>,
    pub category: Category,
    pub request: RequestSpec,
    pub dir: PathBuf,
    pub threads: usize,
    pub chunk_size_override: Option<u64>,
    pub speed_limit_bps: u64,
}

/// Persisted download row loaded from SQLite.
#[derive(Clone, Debug)]
pub struct DownloadRecord {
    pub id: DownloadId,
    pub package_id: Option<PackageId>,
    pub category: Category,
    pub request: RequestSpec,
    pub dir: PathBuf,
    pub threads: usize,
    pub chunk_size_override: Option<u64>,
    pub target: Option<DownloadTarget>,
    pub final_path: Option<PathBuf>,
    pub part_path: Option<PathBuf>,
    pub chunk_size: Option<u64>,
    pub state: DownloadState,
    pub speed_limit_bps: u64,
    pub active_ms: u64,
}

#[derive(Clone)]
pub struct Store {
    conn: Arc<Mutex<Connection>>,
    settings_warning: Arc<Mutex<Option<String>>>,
}

impl Store {
    /// Opens (or creates) a SQLite database at `path`, restricts directory and
    /// database permissions to owner-only on Unix, applies schema, and recovers
    /// rows left active by an unclean shutdown.
    pub fn open(path: &Path) -> Result<Self, CoreError> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
            restrict_dir_permissions(parent);
        }
        let conn = Connection::open(path)?;
        let store = Self::init(conn)?;
        restrict_db_file_permissions(path);
        Ok(store)
    }

    /// Opens an in-memory SQLite database (useful for tests).
    pub fn open_in_memory() -> Result<Self, CoreError> {
        let conn = Connection::open_in_memory()?;
        Self::init(conn)
    }

    fn init(conn: Connection) -> Result<Self, CoreError> {
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA foreign_keys = ON;
             PRAGMA busy_timeout = 5000;

             CREATE TABLE IF NOT EXISTS downloads (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 package_id INTEGER,
                 category TEXT NOT NULL,
                 request_json TEXT NOT NULL,
                 dir TEXT NOT NULL,
                 threads INTEGER NOT NULL,
                 chunk_size_override INTEGER,
                 resolved_url TEXT,
                 filename TEXT,
                 final_path TEXT,
                 part_path TEXT,
                 size INTEGER,
                 resumable INTEGER NOT NULL DEFAULT 0,
                 validator TEXT,
                 chunk_size INTEGER,
                 state TEXT NOT NULL,
                 error_message TEXT,
                 speed_limit_bps INTEGER NOT NULL DEFAULT 0,
                 active_ms INTEGER NOT NULL DEFAULT 0,
                 created_at_ms INTEGER NOT NULL,
                 updated_at_ms INTEGER NOT NULL
             );

             CREATE TABLE IF NOT EXISTS completed_chunks (
                 download_id INTEGER NOT NULL
                     REFERENCES downloads(id) ON DELETE CASCADE,
                 chunk_index INTEGER NOT NULL,
                 PRIMARY KEY (download_id, chunk_index)
             );

             CREATE TABLE IF NOT EXISTS settings (
                 key TEXT PRIMARY KEY,
                 value TEXT NOT NULL
             );",
        )?;

        let has_active_ms: i64 = conn.query_row(
            "SELECT COUNT(*) FROM pragma_table_info('downloads') WHERE name = 'active_ms'",
            [],
            |row| row.get(0),
        )?;
        if has_active_ms == 0 {
            conn.execute(
                "ALTER TABLE downloads ADD COLUMN active_ms INTEGER NOT NULL DEFAULT 0",
                [],
            )?;
        }

        let store = Self {
            conn: Arc::new(Mutex::new(conn)),
            settings_warning: Arc::new(Mutex::new(None)),
        };
        store.recover_unclean_shutdown()?;
        store.scrub_done_rows()?;
        Ok(store)
    }

    /// Removes persisted cookies and stale `.ndpart` paths from rows that are
    /// already `done`, leaving non-done rows untouched so they can still resume.
    fn scrub_done_rows(&self) -> Result<(), CoreError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let mut stmt =
            conn.prepare("SELECT id, request_json, part_path FROM downloads WHERE state = 'done'")?;
        let done_rows: Vec<(i64, String, Option<String>)> = stmt
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
            .collect::<Result<_, _>>()?;
        drop(stmt);

        let now = now_ms();
        for (id, raw_req, part_path) in done_rows {
            let mut cleaned_json: Option<String> = None;
            if let Ok(mut spec) = serde_json::from_str::<RequestSpec>(&raw_req)
                && spec.cookies.take().is_some()
                && let Ok(json) = serde_json::to_string(&spec)
            {
                cleaned_json = Some(json);
            }
            if let Some(json) = cleaned_json {
                conn.execute(
                    "UPDATE downloads
                     SET request_json = ?1, part_path = NULL, updated_at_ms = ?2
                     WHERE id = ?3",
                    params![json, now, id],
                )?;
            } else if part_path.is_some() {
                conn.execute(
                    "UPDATE downloads SET part_path = NULL, updated_at_ms = ?1 WHERE id = ?2",
                    params![now, id],
                )?;
            }
        }
        Ok(())
    }

    /// Transitions rows left `running` or `probing` after a crash:
    /// resumable rows with an intact `.ndpart` become `paused`; others become `failed`.
    fn recover_unclean_shutdown(&self) -> Result<(), CoreError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT id, resumable, part_path FROM downloads WHERE state IN ('running', 'probing')",
        )?;
        let stale: Vec<(i64, bool, Option<String>)> = stmt
            .query_map([], |row| {
                let id: i64 = row.get(0)?;
                let resumable: i64 = row.get(1)?;
                let part_path: Option<String> = row.get(2)?;
                Ok((id, resumable != 0, part_path))
            })?
            .collect::<Result<_, _>>()?;
        drop(stmt);

        let now = now_ms();
        for (id, resumable, part_path) in stale {
            let can_resume =
                resumable && part_path.as_deref().is_some_and(|p| Path::new(p).exists());
            if can_resume {
                conn.execute(
                    "UPDATE downloads SET state = 'paused', error_message = NULL, updated_at_ms = ?1 WHERE id = ?2",
                    params![now, id],
                )?;
            } else {
                conn.execute(
                    "UPDATE downloads SET state = 'failed', error_message = ?1, updated_at_ms = ?2 WHERE id = ?3",
                    params!["interrupted by unexpected shutdown", now, id],
                )?;
            }
        }
        Ok(())
    }

    pub fn insert_download(&self, rec: &NewDownloadRecord) -> Result<DownloadId, CoreError> {
        let request_json = serde_json::to_string(&rec.request)
            .map_err(|e| CoreError::Transfer(format!("serialize RequestSpec: {e}")))?;
        let now = now_ms();
        let conn = self.conn.lock().expect("store mutex poisoned");
        conn.execute(
            "INSERT INTO downloads (
                 package_id, category, request_json, dir, threads, chunk_size_override,
                 state, speed_limit_bps, created_at_ms, updated_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'queued', ?7, ?8, ?8)",
            params![
                rec.package_id.map(|p| p.0),
                rec.category.as_db_str(),
                request_json,
                rec.dir.to_string_lossy().as_ref(),
                rec.threads as i64,
                rec.chunk_size_override.map(|v| v as i64),
                rec.speed_limit_bps as i64,
                now,
            ],
        )?;
        Ok(DownloadId(conn.last_insert_rowid()))
    }

    pub fn load_all(&self) -> Result<Vec<DownloadRecord>, CoreError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT id, package_id, category, request_json, dir, threads, chunk_size_override,
                    resolved_url, filename, final_path, part_path, size, resumable, validator,
                    chunk_size, state, error_message, speed_limit_bps, active_ms
             FROM downloads
             ORDER BY id ASC",
        )?;
        let rows = stmt
            .query_map([], row_to_record)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn load_download(&self, id: DownloadId) -> Result<Option<DownloadRecord>, CoreError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT id, package_id, category, request_json, dir, threads, chunk_size_override,
                    resolved_url, filename, final_path, part_path, size, resumable, validator,
                    chunk_size, state, error_message, speed_limit_bps, active_ms
             FROM downloads
             WHERE id = ?1",
        )?;
        Ok(stmt.query_row(params![id.0], row_to_record).optional()?)
    }

    /// Persists resolved probe metadata and output paths *before* writing chunks
    /// into `<filename>.ndpart` on disk.
    pub fn save_resolved_target(
        &self,
        id: DownloadId,
        target: &DownloadTarget,
        final_path: &Path,
        part_path: &Path,
        chunk_size: Option<u64>,
        category: Category,
    ) -> Result<(), CoreError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        conn.execute(
            "UPDATE downloads
             SET resolved_url = ?1,
                 filename = ?2,
                 final_path = ?3,
                 part_path = ?4,
                 size = ?5,
                 resumable = ?6,
                 validator = ?7,
                 chunk_size = ?8,
                 category = ?9,
                 updated_at_ms = ?10
             WHERE id = ?11",
            params![
                target.resolved_url,
                target.filename,
                final_path.to_string_lossy().as_ref(),
                part_path.to_string_lossy().as_ref(),
                target.size.map(|s| s as i64),
                i64::from(target.resumable),
                target.validator,
                chunk_size.map(|c| c as i64),
                category.as_db_str(),
                now_ms(),
                id.0,
            ],
        )?;
        Ok(())
    }

    pub fn update_state(&self, id: DownloadId, state: &DownloadState) -> Result<(), CoreError> {
        let (tag, err_msg) = encode_state(state);
        let conn = self.conn.lock().expect("store mutex poisoned");
        let now = now_ms();
        if *state == DownloadState::Done {
            // Scrub persisted cookies and clear stale `.ndpart` path once a
            // download finishes.
            let raw_req: Option<String> = conn
                .query_row(
                    "SELECT request_json FROM downloads WHERE id = ?1",
                    params![id.0],
                    |row| row.get(0),
                )
                .optional()?;
            if let Some(raw) = raw_req
                && let Ok(mut spec) = serde_json::from_str::<RequestSpec>(&raw)
                && spec.cookies.take().is_some()
                && let Ok(cleaned) = serde_json::to_string(&spec)
            {
                conn.execute(
                    "UPDATE downloads
                     SET state = ?1, error_message = ?2, request_json = ?3,
                         part_path = NULL, updated_at_ms = ?4
                     WHERE id = ?5",
                    params![tag, err_msg, cleaned, now, id.0],
                )?;
                return Ok(());
            }
            conn.execute(
                "UPDATE downloads
                 SET state = ?1, error_message = ?2, part_path = NULL, updated_at_ms = ?3
                 WHERE id = ?4",
                params![tag, err_msg, now, id.0],
            )?;
            return Ok(());
        }
        conn.execute(
            "UPDATE downloads SET state = ?1, error_message = ?2, updated_at_ms = ?3 WHERE id = ?4",
            params![tag, err_msg, now, id.0],
        )?;
        Ok(())
    }

    pub fn update_final_path(&self, id: DownloadId, final_path: &Path) -> Result<(), CoreError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        conn.execute(
            "UPDATE downloads SET final_path = ?1, updated_at_ms = ?2 WHERE id = ?3",
            params![final_path.to_string_lossy().as_ref(), now_ms(), id.0],
        )?;
        Ok(())
    }

    pub fn update_speed_limit(
        &self,
        id: DownloadId,
        speed_limit_bps: u64,
    ) -> Result<(), CoreError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        conn.execute(
            "UPDATE downloads SET speed_limit_bps = ?1, updated_at_ms = ?2 WHERE id = ?3",
            params![speed_limit_bps as i64, now_ms(), id.0],
        )?;
        Ok(())
    }

    pub fn update_active_ms(&self, id: DownloadId, active_ms: u64) -> Result<(), CoreError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        conn.execute(
            "UPDATE downloads SET active_ms = ?1, updated_at_ms = ?2 WHERE id = ?3",
            params![active_ms as i64, now_ms(), id.0],
        )?;
        Ok(())
    }

    /// Records completed chunks atomically in a single SQLite transaction.
    pub fn mark_chunks_complete(&self, id: DownloadId, indices: &[u32]) -> Result<(), CoreError> {
        if indices.is_empty() {
            return Ok(());
        }
        let mut conn = self.conn.lock().expect("store mutex poisoned");
        let tx = conn.transaction()?;
        {
            let mut stmt = tx.prepare_cached(
                "INSERT OR IGNORE INTO completed_chunks (download_id, chunk_index) VALUES (?1, ?2)",
            )?;
            for &idx in indices {
                stmt.execute(params![id.0, i64::from(idx)])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn load_completed_chunks(&self, id: DownloadId) -> Result<HashSet<u32>, CoreError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let mut stmt =
            conn.prepare("SELECT chunk_index FROM completed_chunks WHERE download_id = ?1")?;
        let chunks = stmt
            .query_map(params![id.0], |row| {
                let idx: i64 = row.get(0)?;
                Ok(idx as u32)
            })?
            .collect::<Result<HashSet<_>, _>>()?;
        Ok(chunks)
    }

    pub fn clear_completed_chunks(&self, id: DownloadId) -> Result<(), CoreError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        conn.execute(
            "DELETE FROM completed_chunks WHERE download_id = ?1",
            params![id.0],
        )?;
        Ok(())
    }

    /// Forgets a deleted unfinished file, whose path another download may now use.
    pub fn clear_unfinished_file(&self, id: DownloadId) -> Result<(), CoreError> {
        self.clear_completed_chunks(id)?;
        let conn = self.conn.lock().expect("store mutex poisoned");
        conn.execute(
            "UPDATE downloads
             SET part_path = NULL, final_path = NULL, updated_at_ms = ?1
             WHERE id = ?2",
            params![now_ms(), id.0],
        )?;
        Ok(())
    }

    /// Clears saved chunks and `final_path` while keeping `part_path`, used on
    /// startup when multiple legacy rows shared one `.ndpart` file so the sole
    /// remaining owner starts fresh on resume yet can still delete the file.
    pub fn reset_ambiguous_part_owner(&self, id: DownloadId) -> Result<(), CoreError> {
        self.clear_completed_chunks(id)?;
        let conn = self.conn.lock().expect("store mutex poisoned");
        conn.execute(
            "UPDATE downloads
             SET final_path = NULL, updated_at_ms = ?1
             WHERE id = ?2",
            params![now_ms(), id.0],
        )?;
        Ok(())
    }

    /// Resets target paths and chunk map when retrying an already-completed
    /// download so the fresh attempt probes again and forks into a new filename.
    pub fn reset_for_fresh_download(&self, id: DownloadId) -> Result<(), CoreError> {
        let mut conn = self.conn.lock().expect("store mutex poisoned");
        let tx = conn.transaction()?;
        tx.execute(
            "DELETE FROM completed_chunks WHERE download_id = ?1",
            params![id.0],
        )?;
        tx.execute(
            "UPDATE downloads
             SET resolved_url = NULL,
                 filename = NULL,
                 final_path = NULL,
                 part_path = NULL,
                 size = NULL,
                 resumable = 0,
                 validator = NULL,
                 chunk_size = NULL,
                 state = 'queued',
                 error_message = NULL,
                 updated_at_ms = ?1
             WHERE id = ?2",
            params![now_ms(), id.0],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn delete_download(&self, id: DownloadId) -> Result<(), CoreError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        conn.execute("DELETE FROM downloads WHERE id = ?1", params![id.0])?;
        Ok(())
    }

    /// Returns and clears any one-time warning from resetting unreadable settings.
    pub fn take_settings_warning(&self) -> Option<String> {
        self.settings_warning
            .lock()
            .expect("settings_warning mutex poisoned")
            .take()
    }

    pub fn load_settings(&self) -> Result<AppSettings, CoreError> {
        let mut conn = self.conn.lock().expect("store mutex poisoned");
        let map = match read_settings_object(&conn)? {
            None => return Ok(AppSettings::default()),
            Some(Some(map)) => map,
            Some(None) => {
                // Back up the raw value and reset so future saves and updates still work.
                let tx = conn.transaction()?;
                backup_corrupt_settings(&tx)?;
                tx.execute("DELETE FROM settings WHERE key = 'app_settings'", [])?;
                tx.commit()?;
                drop(conn);
                *self
                    .settings_warning
                    .lock()
                    .expect("settings_warning mutex poisoned") =
                    Some(SETTINGS_RESET_WARNING.to_string());
                return Ok(AppSettings::default());
            }
        };

        let mut s = AppSettings::default();
        take_field(&map, "default_dir", &mut s.default_dir);
        take_field(&map, "max_active", &mut s.max_active);
        take_field(&map, "threads_per_download", &mut s.threads_per_download);
        take_field(
            &map,
            "global_speed_limit_bps",
            &mut s.global_speed_limit_bps,
        );
        take_field(&map, "force_http1", &mut s.force_http1);
        take_field(&map, "minimize_to_tray", &mut s.minimize_to_tray);
        take_field(&map, "auto_update", &mut s.auto_update);
        take_field(&map, "clipboard_monitor", &mut s.clipboard_monitor);
        take_field(&map, "list_layout", &mut s.list_layout);
        take_field(&map, "theme", &mut s.theme);
        take_field(&map, "firefox_connected", &mut s.firefox_connected);
        take_field(&map, "chromium_connected", &mut s.chromium_connected);

        Ok(s)
    }

    pub fn save_settings(&self, settings: &AppSettings) -> Result<(), CoreError> {
        let mut conn = self.conn.lock().expect("store mutex poisoned");
        let tx = conn.transaction()?;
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
            .map_err(|e| CoreError::Transfer(format!("serialize AppSettings: {e}")))?
        else {
            return Err(CoreError::Transfer(
                "serialized AppSettings was not a JSON object".into(),
            ));
        };
        merged.extend(updated);
        let json = serde_json::to_string(&merged)
            .map_err(|e| CoreError::Transfer(format!("serialize AppSettings: {e}")))?;
        tx.execute(
            "INSERT INTO settings (key, value) VALUES ('app_settings', ?1)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![json],
        )?;
        tx.commit()?;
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
}

const SETTINGS_RESET_WARNING: &str =
    "Saved settings were unreadable and reset to defaults (a backup was kept)";

/// Returns `Ok(None)` when no `app_settings` row exists, `Ok(Some(Some(map)))`
/// for a valid JSON object, or `Ok(Some(None))` for any unreadable value
/// (corrupt JSON, non-object JSON, BLOB, invalid UTF-8, or non-text SQLite cell).
fn read_settings_object(
    conn: &Connection,
) -> Result<Option<Option<serde_json::Map<String, serde_json::Value>>>, CoreError> {
    let raw = conn
        .query_row(
            "SELECT value FROM settings WHERE key = 'app_settings'",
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
        .optional()?;
    Ok(raw)
}

fn backup_corrupt_settings(tx: &rusqlite::Transaction<'_>) -> Result<(), CoreError> {
    tx.execute(
        "INSERT INTO settings (key, value)
         SELECT 'app_settings_backup', value FROM settings WHERE key = 'app_settings'
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        [],
    )?;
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

fn row_to_record(row: &rusqlite::Row<'_>) -> rusqlite::Result<DownloadRecord> {
    let id = DownloadId(row.get(0)?);
    let package_id = row.get::<_, Option<i64>>(1)?.map(PackageId);
    let category = Category::from_db_str(&row.get::<_, String>(2)?);
    let request_json: String = row.get(3)?;
    let request: RequestSpec = serde_json::from_str(&request_json).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(3, rusqlite::types::Type::Text, Box::new(e))
    })?;
    let dir = PathBuf::from(row.get::<_, String>(4)?);
    let threads = row.get::<_, i64>(5)?.max(1) as usize;
    let chunk_size_override = row.get::<_, Option<i64>>(6)?.map(|v| v.max(0) as u64);

    let resolved_url: Option<String> = row.get(7)?;
    let filename: Option<String> = row.get(8)?;
    let final_path = row.get::<_, Option<String>>(9)?.map(PathBuf::from);
    let part_path = row.get::<_, Option<String>>(10)?.map(PathBuf::from);
    let size = row.get::<_, Option<i64>>(11)?.map(|v| v.max(0) as u64);
    let resumable = row.get::<_, i64>(12)? != 0;
    let validator: Option<String> = row.get(13)?;
    let chunk_size = row.get::<_, Option<i64>>(14)?.map(|v| v.max(0) as u64);
    let state_str: String = row.get(15)?;
    let error_message: Option<String> = row.get(16)?;
    let speed_limit_bps = row.get::<_, i64>(17)?.max(0) as u64;
    let active_ms = row.get::<_, i64>(18)?.max(0) as u64;

    let target = match (resolved_url, filename) {
        (Some(resolved_url), Some(filename)) => Some(DownloadTarget {
            resolved_url,
            filename,
            size,
            resumable,
            validator,
        }),
        _ => None,
    };

    Ok(DownloadRecord {
        id,
        package_id,
        category,
        request,
        dir,
        threads,
        chunk_size_override,
        target,
        final_path,
        part_path,
        chunk_size,
        state: decode_state(&state_str, error_message),
        speed_limit_bps,
        active_ms,
    })
}

fn encode_state(state: &DownloadState) -> (&'static str, Option<&str>) {
    match state {
        DownloadState::Queued => ("queued", None),
        DownloadState::Probing => ("probing", None),
        DownloadState::Running => ("running", None),
        DownloadState::Paused => ("paused", None),
        DownloadState::Done => ("done", None),
        DownloadState::Failed { message } => ("failed", Some(message.as_str())),
        DownloadState::Canceled => ("canceled", None),
    }
}

fn decode_state(tag: &str, err: Option<String>) -> DownloadState {
    match tag {
        "queued" => DownloadState::Queued,
        "probing" => DownloadState::Probing,
        "running" => DownloadState::Running,
        "paused" => DownloadState::Paused,
        "done" => DownloadState::Done,
        "canceled" => DownloadState::Canceled,
        _ => DownloadState::Failed {
            message: err.unwrap_or_else(|| "unknown error".to_string()),
        },
    }
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(unix)]
fn restrict_dir_permissions(dir: &Path) {
    use std::os::unix::fs::PermissionsExt;

    // Never touch shared system directories if a caller puts a DB directly inside them.
    if dir == Path::new("/") || dir == Path::new("/tmp") || dir == Path::new("/var/tmp") {
        return;
    }
    let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
}

#[cfg(not(unix))]
fn restrict_dir_permissions(_dir: &Path) {}

#[cfg(unix)]
fn restrict_db_file_permissions(db_path: &Path) {
    use std::os::unix::fs::PermissionsExt;

    let mode = fs::Permissions::from_mode(0o600);
    let _ = fs::set_permissions(db_path, mode.clone());
    for suffix in ["-wal", "-shm"] {
        let mut os = db_path.as_os_str().to_os_string();
        os.push(suffix);
        let sidecar = PathBuf::from(os);
        if sidecar.exists() {
            let _ = fs::set_permissions(&sidecar, mode.clone());
        }
    }
}

#[cfg(not(unix))]
fn restrict_db_file_permissions(_db_path: &Path) {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::filename::part_path;

    #[test]
    fn sqlite_persists_chunks_recovers_crash_and_cascades_delete() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("state.sqlite");
        let final_r = dir.path().join("resumable.bin");
        let part_r = part_path(&final_r);
        fs::write(&part_r, b"partial").unwrap();

        let (id_resumable, id_single);
        {
            let store = Store::open(&db_path).unwrap();
            id_resumable = store
                .insert_download(&NewDownloadRecord {
                    package_id: Some(PackageId(7)),
                    category: Category::Archives,
                    request: RequestSpec::new("https://example.com/resumable.bin"),
                    dir: dir.path().to_path_buf(),
                    threads: 8,
                    chunk_size_override: Some(262_144),
                    speed_limit_bps: 500_000,
                })
                .unwrap();

            store
                .save_resolved_target(
                    id_resumable,
                    &DownloadTarget {
                        resolved_url: "https://cdn.example.com/resumable.bin".into(),
                        filename: "resumable.bin".into(),
                        size: Some(1_048_576),
                        resumable: true,
                        validator: Some("\"v1\"".into()),
                    },
                    &final_r,
                    &part_r,
                    Some(262_144),
                    Category::Archives,
                )
                .unwrap();
            store
                .update_state(id_resumable, &DownloadState::Running)
                .unwrap();
            store.mark_chunks_complete(id_resumable, &[0, 2]).unwrap();

            id_single = store
                .insert_download(&NewDownloadRecord {
                    package_id: None,
                    category: Category::General,
                    request: RequestSpec::new("https://example.com/stream"),
                    dir: dir.path().to_path_buf(),
                    threads: 4,
                    chunk_size_override: None,
                    speed_limit_bps: 0,
                })
                .unwrap();
            store
                .update_state(id_single, &DownloadState::Running)
                .unwrap();
        }

        // Reopen database as if recovering after a crash.
        let reopened = Store::open(&db_path).unwrap();
        let r1 = reopened.load_download(id_resumable).unwrap().unwrap();
        assert_eq!(r1.state, DownloadState::Paused);
        assert_eq!(r1.package_id, Some(PackageId(7)));
        assert_eq!(r1.speed_limit_bps, 500_000);
        assert_eq!(
            reopened.load_completed_chunks(id_resumable).unwrap(),
            HashSet::from([0, 2])
        );

        let r2 = reopened.load_download(id_single).unwrap().unwrap();
        assert!(matches!(r2.state, DownloadState::Failed { .. }));

        reopened.delete_download(id_resumable).unwrap();
        assert!(reopened.load_download(id_resumable).unwrap().is_none());
        assert!(
            reopened
                .load_completed_chunks(id_resumable)
                .unwrap()
                .is_empty()
        );

        let custom = AppSettings {
            default_dir: dir.path().join("custom"),
            max_active: 6,
            threads_per_download: 12,
            global_speed_limit_bps: 2_500_000,
            force_http1: false,
            minimize_to_tray: false,
            auto_update: false,
            clipboard_monitor: true,
            list_layout: ListLayout::Compact,
            theme: ThemeChoice::Dark,
            firefox_connected: true,
            chromium_connected: true,
        };
        reopened.save_settings(&custom).unwrap();
        assert_eq!(reopened.load_settings().unwrap(), custom);
    }

    #[test]
    fn settings_saved_before_list_layout_and_theme_keep_their_values() {
        let store = Store::open_in_memory().unwrap();
        store
            .conn
            .lock()
            .unwrap()
            .execute(
                "INSERT INTO settings (key, value) VALUES ('app_settings', ?1)",
                [
                    r#"{"default_dir":"/srv/dl","max_active":7,"threads_per_download":3,
                    "global_speed_limit_bps":1024,"force_http1":false,"minimize_to_tray":false}"#,
                ],
            )
            .unwrap();

        let loaded = store.load_settings().unwrap();
        assert_eq!(loaded.default_dir, PathBuf::from("/srv/dl"));
        assert_eq!(loaded.max_active, 7);
        assert_eq!(loaded.list_layout, ListLayout::Roomy);
        assert_eq!(loaded.theme, ThemeChoice::System);
        assert!(loaded.auto_update);
    }

    #[test]
    fn bad_setting_field_defaults_only_that_field_and_corrupt_json_backs_up_and_recovers() {
        let store = Store::open_in_memory().unwrap();
        store
            .conn
            .lock()
            .unwrap()
            .execute(
                "INSERT INTO settings (key, value) VALUES ('app_settings', ?1)",
                [r#"{"default_dir":"/srv/keep","max_active":"bad","theme":"FutureTheme","minimize_to_tray":false,"future_section":{"port":6881}}"#],
            )
            .unwrap();

        let mut loaded = store.load_settings().unwrap();
        assert_eq!(loaded.default_dir, PathBuf::from("/srv/keep"));
        assert!(!loaded.minimize_to_tray);
        assert_eq!(loaded.max_active, AppSettings::default().max_active);
        assert_eq!(loaded.theme, ThemeChoice::System);
        assert!(store.take_settings_warning().is_none());

        // Saving preserves unknown keys from newer versions.
        loaded.clipboard_monitor = true;
        store.save_settings(&loaded).unwrap();
        let raw_after: String = store
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT value FROM settings WHERE key = 'app_settings'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&raw_after).unwrap();
        assert_eq!(parsed["future_section"]["port"], 6881);
        assert_eq!(parsed["clipboard_monitor"], true);

        // Unreadable stored JSON is backed up, reset to defaults, surfaces a warning,
        // and still allows subsequent loads (e.g. auto-update check) and saves.
        let corrupt = "{not valid json";
        store
            .conn
            .lock()
            .unwrap()
            .execute(
                "UPDATE settings SET value = ?1 WHERE key = 'app_settings'",
                [corrupt],
            )
            .unwrap();
        let recovered = store.load_settings().unwrap();
        assert_eq!(recovered, AppSettings::default());
        assert!(recovered.auto_update);
        assert!(
            store
                .take_settings_warning()
                .is_some_and(|w| w.contains("reset to defaults")),
            "expected one-time settings reset warning"
        );
        assert!(store.take_settings_warning().is_none());

        let backup: String = store
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT value FROM settings WHERE key = 'app_settings_backup'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(backup, corrupt);

        // Subsequent load (such as main.rs auto_update check on quit) and save succeed.
        assert!(store.load_settings().unwrap().auto_update);
        assert!(store.take_settings_warning().is_none());
        let updated = AppSettings {
            max_active: 6,
            ..AppSettings::default()
        };
        store.save_settings(&updated).unwrap();
        assert_eq!(store.load_settings().unwrap().max_active, 6);

        // Saving directly over corrupt JSON also backs it up and recovers cleanly.
        let corrupt2 = "[1, 2, 3]";
        store
            .conn
            .lock()
            .unwrap()
            .execute(
                "UPDATE settings SET value = ?1 WHERE key = 'app_settings'",
                [corrupt2],
            )
            .unwrap();
        store.save_settings(&updated).unwrap();
        assert!(store.take_settings_warning().is_some());
        let backup2: String = store
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT value FROM settings WHERE key = 'app_settings_backup'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(backup2, corrupt2);
        assert_eq!(store.load_settings().unwrap().max_active, 6);

        // Non-text SQLite BLOB values are also backed up and reset instead of failing forever.
        let blob = vec![0xffu8, 0x00, 0xfe, 0xab];
        store
            .conn
            .lock()
            .unwrap()
            .execute(
                "UPDATE settings SET value = ?1 WHERE key = 'app_settings'",
                params![blob],
            )
            .unwrap();
        assert_eq!(store.load_settings().unwrap(), AppSettings::default());
        assert!(store.take_settings_warning().is_some());
        let backed_up_blob: Vec<u8> = store
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT value FROM settings WHERE key = 'app_settings_backup'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(backed_up_blob, blob);

        // Invalid UTF-8 stored as SQLite TEXT is handled cleanly on save too.
        store
            .conn
            .lock()
            .unwrap()
            .execute(
                "INSERT INTO settings (key, value) VALUES ('app_settings', CAST(X'fffe' AS TEXT))",
                [],
            )
            .unwrap();
        store.save_settings(&updated).unwrap();
        assert!(store.take_settings_warning().is_some());
        let backed_up_bad_utf8: Vec<u8> = store
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT CAST(value AS BLOB) FROM settings WHERE key = 'app_settings_backup'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(backed_up_bad_utf8, vec![0xffu8, 0xfe]);
        assert_eq!(store.load_settings().unwrap().max_active, 6);
    }

    #[test]
    fn store_open_migrates_old_downloads_table_and_saves_active_ms() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("old.sqlite");
        {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE downloads (
                     id INTEGER PRIMARY KEY AUTOINCREMENT,
                     package_id INTEGER,
                     category TEXT NOT NULL,
                     request_json TEXT NOT NULL,
                     dir TEXT NOT NULL,
                     threads INTEGER NOT NULL,
                     chunk_size_override INTEGER,
                     resolved_url TEXT,
                     filename TEXT,
                     final_path TEXT,
                     part_path TEXT,
                     size INTEGER,
                     resumable INTEGER NOT NULL DEFAULT 0,
                     validator TEXT,
                     chunk_size INTEGER,
                     state TEXT NOT NULL,
                     error_message TEXT,
                     speed_limit_bps INTEGER NOT NULL DEFAULT 0,
                     created_at_ms INTEGER NOT NULL,
                     updated_at_ms INTEGER NOT NULL
                 );",
            )
            .unwrap();
            let request =
                serde_json::to_string(&RequestSpec::new("https://example.com/old.bin")).unwrap();
            conn.execute(
                "INSERT INTO downloads
                     (category, request_json, dir, threads, state, created_at_ms, updated_at_ms)
                 VALUES ('general', ?1, ?2, 4, 'paused', 0, 0)",
                rusqlite::params![request, dir.path().to_string_lossy()],
            )
            .unwrap();
        }

        let store = Store::open(&db_path).unwrap();
        let record = store.load_download(DownloadId(1)).unwrap().unwrap();
        assert_eq!(record.active_ms, 0);
        store.update_active_ms(DownloadId(1), 1234).unwrap();
        assert_eq!(
            store
                .load_download(DownloadId(1))
                .unwrap()
                .unwrap()
                .active_ms,
            1234
        );
    }
}
