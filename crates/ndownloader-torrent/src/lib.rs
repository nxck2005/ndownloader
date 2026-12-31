//! UI-agnostic BitTorrent engine wrapper backed by statically linked
//! `libtorrent-rasterbar` 2.1.3+ via a thin `cxx` bridge.

mod ffi;
pub mod paths;
pub mod store;

use cxx::UniquePtr;
use ffi::bridge;
use std::path::{Path, PathBuf};
use thiserror::Error;

pub use ffi::bridge::{AlertKind, DiskIoMode, TorrentFormat};

/// Default alert queue limit (well above `libtorrent`'s 2,000 default so
/// save/delete alerts are never dropped).
pub const DEFAULT_ALERT_QUEUE_SIZE: i32 = 50_000;

/// Bitflags for [`TorrentSession::save_resume_data`]. `save_info_dict` is
/// intentionally omitted because immutable `.torrent` metadata belongs in its
/// own SQLite table.
pub mod resume_flags {
    pub const FLUSH_DISK_CACHE: u32 = 1 << 0;
    pub const IF_COUNTERS_CHANGED: u32 = 1 << 1;
    pub const IF_DOWNLOAD_PROGRESS: u32 = 1 << 2;
    pub const IF_CONFIG_CHANGED: u32 = 1 << 3;
    pub const IF_STATE_CHANGED: u32 = 1 << 4;
    pub const IF_METADATA_CHANGED: u32 = 1 << 5;

    /// Flags for periodic 5-minute saves: skips idle torrents whose only change
    /// is ticking active-time counters.
    pub const PERIODIC_MODIFIED: u32 =
        IF_DOWNLOAD_PROGRESS | IF_CONFIG_CHANGED | IF_STATE_CHANGED | IF_METADATA_CHANGED;
}

#[derive(Debug, Error)]
pub enum TorrentError {
    #[error("libtorrent error: {0}")]
    Engine(String),
    #[error("I/O error: {0}")]
    Io(String),
    #[error("torrent storage error: {0}")]
    Storage(String),
    #[error("resume data is too large to save in SQLite; run Force Recheck to rebuild progress")]
    ResumeDataTooLarge,
    #[error("torrent is already in the list")]
    Duplicate,
    #[error("torrent not found: {0:?}")]
    NotFound(store::TorrentId),
    #[error("not enough free disk space (need {needed} bytes, {available} bytes available)")]
    NotEnoughSpace { needed: u64, available: u64 },
    #[error("invalid torrent state: {0}")]
    InvalidState(String),
    #[error("{0}")]
    MissingFiles(String),
}

impl From<cxx::Exception> for TorrentError {
    fn from(err: cxx::Exception) -> Self {
        Self::Engine(err.what().to_string())
    }
}

/// Configuration passed into `lt::session` *before* startup so disabled
/// discovery services never emit packets briefly.
#[derive(Clone, Debug)]
pub struct SessionConfig {
    pub disk_io: DiskIoMode,
    pub listen_interfaces: String,
    pub enable_upnp: bool,
    pub enable_natpmp: bool,
    pub enable_dht: bool,
    pub enable_lsd: bool,
    pub alert_queue_size: i32,
    pub download_rate_limit: i32,
    pub upload_rate_limit: i32,
    pub apply_rate_limits_to_local_network: bool,
    pub allow_multiple_connections_per_ip: bool,
}

impl Default for SessionConfig {
    fn default() -> Self {
        Self {
            disk_io: DiskIoMode::Pread,
            listen_interfaces: "0.0.0.0:6881,[::]:6881".into(),
            enable_upnp: false,
            enable_natpmp: false,
            enable_dht: true,
            enable_lsd: false,
            alert_queue_size: DEFAULT_ALERT_QUEUE_SIZE,
            download_rate_limit: 0,
            upload_rate_limit: 0,
            apply_rate_limits_to_local_network: true,
            allow_multiple_connections_per_ip: false,
        }
    }
}

impl SessionConfig {
    /// Quiet localhost-only session for offline loopback tests and benchmarks.
    pub fn loopback(disk_io: DiskIoMode) -> Self {
        Self {
            disk_io,
            listen_interfaces: "127.0.0.1:0".into(),
            enable_upnp: false,
            enable_natpmp: false,
            enable_dht: false,
            enable_lsd: false,
            alert_queue_size: DEFAULT_ALERT_QUEUE_SIZE,
            download_rate_limit: 0,
            upload_rate_limit: 0,
            apply_rate_limits_to_local_network: true,
            allow_multiple_connections_per_ip: true,
        }
    }
}

/// Parameters for adding a torrent to [`TorrentSession`].
#[derive(Clone, Debug)]
pub struct AddTorrentOptions {
    pub torrent_bytes: Vec<u8>,
    pub magnet_uri: String,
    pub resume_data: Vec<u8>,
    pub save_dir: PathBuf,
    /// Preview mode: sets `upload_mode` and clears `auto_managed` and `paused`.
    pub upload_mode: bool,
    pub stop_when_ready: bool,
    pub paused: bool,
    pub disable_pex: bool,
    pub renamed_files: Vec<(i32, String)>,
}

impl AddTorrentOptions {
    pub fn from_torrent_bytes(torrent_bytes: Vec<u8>, save_dir: impl Into<PathBuf>) -> Self {
        Self {
            torrent_bytes,
            magnet_uri: String::new(),
            resume_data: Vec::new(),
            save_dir: save_dir.into(),
            upload_mode: false,
            stop_when_ready: false,
            paused: false,
            disable_pex: false,
            renamed_files: Vec::new(),
        }
    }

    pub fn from_magnet(magnet_uri: impl Into<String>, save_dir: impl Into<PathBuf>) -> Self {
        Self {
            torrent_bytes: Vec::new(),
            magnet_uri: magnet_uri.into(),
            resume_data: Vec::new(),
            save_dir: save_dir.into(),
            upload_mode: false,
            stop_when_ready: false,
            paused: false,
            disable_pex: false,
            renamed_files: Vec::new(),
        }
    }
}

/// Point-in-time status snapshot for one torrent in [`TorrentSession`].
#[derive(Clone, Debug)]
pub struct TorrentStatus {
    pub id: i64,
    pub name: String,
    pub infohash_v1: String,
    pub infohash_v2: String,
    pub partfile_name: String,
    pub save_path: PathBuf,
    pub state: u8,
    pub progress: f32,
    pub total_done: i64,
    pub total_wanted_done: i64,
    pub total_wanted: i64,
    pub num_pieces: i32,
    pub piece_length: i32,
    pub all_time_upload: i64,
    pub all_time_download: i64,
    pub download_payload_rate: i32,
    pub upload_payload_rate: i32,
    pub is_paused: bool,
    pub is_auto_managed: bool,
    pub is_seeding: bool,
    pub is_finished: bool,
    pub has_metadata: bool,
    pub is_private: bool,
    pub pex_disabled: bool,
    pub dht_disabled: bool,
    pub lsd_disabled: bool,
    pub has_download_progress_to_save: bool,
    pub error: String,
}

/// Alert drained from [`TorrentSession::pop_alerts`].
#[derive(Clone, Debug)]
pub struct TorrentAlert {
    pub kind: AlertKind,
    pub torrent_id: i64,
    pub error_code: i32,
    pub is_not_modified: bool,
    pub message: String,
    pub payload: Vec<u8>,
}

/// Wrapper around one `libtorrent::session` instance.
pub struct TorrentSession {
    inner: UniquePtr<bridge::SessionBridge>,
}

impl TorrentSession {
    pub fn new(cfg: &SessionConfig) -> Result<Self, TorrentError> {
        let ffi_cfg = bridge::SessionConfigFfi {
            disk_io: cfg.disk_io,
            listen_interfaces: cfg.listen_interfaces.clone(),
            enable_upnp: cfg.enable_upnp,
            enable_natpmp: cfg.enable_natpmp,
            enable_dht: cfg.enable_dht,
            enable_lsd: cfg.enable_lsd,
            alert_queue_size: cfg.alert_queue_size,
            download_rate_limit: cfg.download_rate_limit,
            upload_rate_limit: cfg.upload_rate_limit,
            apply_rate_limits_to_local_network: cfg.apply_rate_limits_to_local_network,
            allow_multiple_connections_per_ip: cfg.allow_multiple_connections_per_ip,
        };
        Ok(Self {
            inner: bridge::create_session(&ffi_cfg)?,
        })
    }

    pub fn listen_port(&self) -> u16 {
        self.inner.listen_port()
    }

    pub fn add_torrent(&mut self, opts: &AddTorrentOptions) -> Result<i64, TorrentError> {
        let ffi_opts = bridge::AddTorrentParamsFfi {
            torrent_bytes: opts.torrent_bytes.clone(),
            magnet_uri: opts.magnet_uri.clone(),
            resume_data: opts.resume_data.clone(),
            save_dir: opts.save_dir.to_string_lossy().into_owned(),
            upload_mode: opts.upload_mode,
            stop_when_ready: opts.stop_when_ready,
            paused: opts.paused,
            disable_pex: opts.disable_pex,
            renamed_files: opts
                .renamed_files
                .iter()
                .map(|(index, path)| bridge::RenamedFileFfi {
                    index: *index,
                    path: path.clone(),
                })
                .collect(),
        };
        Ok(self.inner.pin_mut().add_torrent(&ffi_opts)?)
    }

    pub fn connect_peer(&self, id: i64, ip: &str, port: u16) -> Result<(), TorrentError> {
        Ok(self.inner.connect_peer(id, ip, port)?)
    }

    pub fn status(&self, id: i64) -> Result<TorrentStatus, TorrentError> {
        let st = self.inner.status(id)?;
        Ok(TorrentStatus {
            id: st.id,
            name: st.name,
            infohash_v1: st.infohash_v1,
            infohash_v2: st.infohash_v2,
            partfile_name: st.partfile_name,
            save_path: PathBuf::from(st.save_path),
            state: st.state,
            progress: st.progress,
            total_done: st.total_done,
            total_wanted_done: st.total_wanted_done,
            total_wanted: st.total_wanted,
            num_pieces: st.num_pieces,
            piece_length: st.piece_length,
            all_time_upload: st.all_time_upload,
            all_time_download: st.all_time_download,
            download_payload_rate: st.download_payload_rate,
            upload_payload_rate: st.upload_payload_rate,
            is_paused: st.is_paused,
            is_auto_managed: st.is_auto_managed,
            is_seeding: st.is_seeding,
            is_finished: st.is_finished,
            has_metadata: st.has_metadata,
            is_private: st.is_private,
            pex_disabled: st.pex_disabled,
            dht_disabled: st.dht_disabled,
            lsd_disabled: st.lsd_disabled,
            has_download_progress_to_save: st.has_download_progress_to_save,
            error: st.error,
        })
    }

    pub fn pause_session(&mut self) {
        self.inner.pin_mut().pause_session();
    }

    pub fn resume_session(&mut self) {
        self.inner.pin_mut().resume_session();
    }

    pub fn pause_torrent(&self, id: i64) -> Result<(), TorrentError> {
        Ok(self.inner.pause_torrent(id)?)
    }

    pub fn resume_torrent(&self, id: i64) -> Result<(), TorrentError> {
        Ok(self.inner.resume_torrent(id)?)
    }

    pub fn force_recheck(&self, id: i64, keep_stopped: bool) -> Result<(), TorrentError> {
        Ok(self.inner.force_recheck(id, keep_stopped)?)
    }

    pub fn move_storage(&self, id: i64, new_dir: &Path) -> Result<(), TorrentError> {
        let dir = new_dir.to_string_lossy();
        Ok(self.inner.move_storage(id, &dir)?)
    }

    pub fn save_resume_data(&self, id: i64, flags: u32) -> Result<(), TorrentError> {
        Ok(self.inner.save_resume_data(id, flags)?)
    }

    pub fn remove_torrent(&mut self, id: i64, delete_partfile: bool) -> Result<(), TorrentError> {
        Ok(self.inner.pin_mut().remove_torrent(id, delete_partfile)?)
    }

    pub fn pop_alerts(&mut self) -> Vec<TorrentAlert> {
        self.inner
            .pin_mut()
            .pop_alerts()
            .into_iter()
            .map(|a| TorrentAlert {
                kind: a.kind,
                torrent_id: a.torrent_id,
                error_code: a.error_code,
                is_not_modified: a.is_not_modified,
                message: a.message,
                payload: a.payload,
            })
            .collect()
    }
}

/// Builds a `.torrent` file from `root_path` (file or directory) using
/// `libtorrent::create_torrent`.
pub fn create_torrent_bytes(
    root_path: &Path,
    piece_size: i32,
    format: TorrentFormat,
    is_private: bool,
) -> Result<Vec<u8>, TorrentError> {
    let path = root_path.to_string_lossy();
    Ok(bridge::create_torrent_bytes(
        &path, piece_size, format, is_private,
    )?)
}
