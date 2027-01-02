//! UI-agnostic BitTorrent engine wrapper backed by statically linked
//! `libtorrent-rasterbar` 2.1.3+ via a thin `cxx` bridge.

mod ffi;
pub mod manager;
pub mod paths;
pub mod store;

use cxx::UniquePtr;
use ffi::bridge;
use paths::RawTorrentFile;
use std::path::{Path, PathBuf};
use store::EncryptionMode;
use thiserror::Error;

pub use ffi::bridge::{AlertKind, DiskIoMode, TorrentFormat};

/// Default alert queue limit (well above `libtorrent`'s 2,000 default so
/// save/delete alerts are never dropped).
pub const DEFAULT_ALERT_QUEUE_SIZE: i32 = 50_000;

/// Default tracker `stopped` announce timeout in seconds (matching our 2 s
/// shutdown budget instead of `libtorrent`'s 5 s default).
pub const DEFAULT_STOP_TRACKER_TIMEOUT_SECS: i32 = 2;

/// BitTorrent file priority values matching `libtorrent::download_priority_t`.
pub mod file_priority {
    pub const SKIP: u8 = 0;
    pub const NORMAL: u8 = 4;
    pub const HIGH: u8 = 6;
    pub const MAX: u8 = 7;
}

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
    pub stop_tracker_timeout: i32,
    pub encryption_mode: EncryptionMode,
    pub active_downloads: i32,
    pub active_seeds: i32,
    pub active_limit: i32,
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
            stop_tracker_timeout: DEFAULT_STOP_TRACKER_TIMEOUT_SECS,
            encryption_mode: EncryptionMode::Prefer,
            active_downloads: 3,
            active_seeds: 5,
            active_limit: 8,
            apply_rate_limits_to_local_network: true,
            allow_multiple_connections_per_ip: false,
        }
    }
}

impl SessionConfig {
    /// Builds a `SessionConfig` from persisted [`store::TorrentSettings`].
    pub fn from_settings(s: &store::TorrentSettings) -> Self {
        let active_downloads = s.max_active_downloads.clamp(1, i32::MAX as usize) as i32;
        let active_seeds = s.max_active_seeds.clamp(1, i32::MAX as usize) as i32;
        let active_limit = active_downloads.saturating_add(active_seeds);
        Self {
            disk_io: DiskIoMode::Pread,
            listen_interfaces: format!("0.0.0.0:{},[::]:{}", s.listen_port, s.listen_port),
            enable_upnp: s.enable_upnp,
            enable_natpmp: s.enable_natpmp,
            enable_dht: s.enable_dht,
            enable_lsd: s.enable_lsd,
            alert_queue_size: DEFAULT_ALERT_QUEUE_SIZE,
            download_rate_limit: s.download_limit_bps.min(i32::MAX as u64) as i32,
            upload_rate_limit: s.upload_limit_bps.min(i32::MAX as u64) as i32,
            stop_tracker_timeout: DEFAULT_STOP_TRACKER_TIMEOUT_SECS,
            encryption_mode: s.encryption_mode,
            active_downloads,
            active_seeds,
            active_limit,
            apply_rate_limits_to_local_network: true,
            allow_multiple_connections_per_ip: false,
        }
    }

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
            stop_tracker_timeout: DEFAULT_STOP_TRACKER_TIMEOUT_SECS,
            encryption_mode: EncryptionMode::Prefer,
            active_downloads: 16,
            active_seeds: 16,
            active_limit: 32,
            apply_rate_limits_to_local_network: true,
            allow_multiple_connections_per_ip: true,
        }
    }

    fn to_ffi(&self) -> bridge::SessionConfigFfi {
        bridge::SessionConfigFfi {
            disk_io: self.disk_io,
            listen_interfaces: self.listen_interfaces.clone(),
            enable_upnp: self.enable_upnp,
            enable_natpmp: self.enable_natpmp,
            enable_dht: self.enable_dht,
            enable_lsd: self.enable_lsd,
            alert_queue_size: self.alert_queue_size,
            download_rate_limit: self.download_rate_limit,
            upload_rate_limit: self.upload_rate_limit,
            stop_tracker_timeout: self.stop_tracker_timeout,
            encryption_mode: match self.encryption_mode {
                EncryptionMode::Prefer => bridge::EncryptionModeFfi::Prefer,
                EncryptionMode::Require => bridge::EncryptionModeFfi::Require,
                EncryptionMode::Disable => bridge::EncryptionModeFfi::Disable,
            },
            active_downloads: self.active_downloads,
            active_seeds: self.active_seeds,
            active_limit: self.active_limit,
            apply_rate_limits_to_local_network: self.apply_rate_limits_to_local_network,
            allow_multiple_connections_per_ip: self.allow_multiple_connections_per_ip,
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
    pub file_priorities: Vec<(i32, u8)>,
    pub extra_trackers: Vec<String>,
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
            file_priorities: Vec::new(),
            extra_trackers: Vec::new(),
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
            file_priorities: Vec::new(),
            extra_trackers: Vec::new(),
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
    pub total_pieces: i32,
    pub piece_length: i32,
    pub all_time_upload: i64,
    pub all_time_download: i64,
    pub download_payload_rate: i32,
    pub upload_payload_rate: i32,
    pub active_duration_secs: i64,
    pub finished_duration_secs: i64,
    pub seeding_duration_secs: i64,
    pub num_seeds: i32,
    pub num_peers: i32,
    pub list_seeds: i32,
    pub list_peers: i32,
    pub queue_position: i32,
    pub is_paused: bool,
    pub is_auto_managed: bool,
    pub is_seeding: bool,
    pub is_finished: bool,
    pub in_upload_mode: bool,
    pub has_metadata: bool,
    pub is_private: bool,
    pub is_v2_or_hybrid: bool,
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
    pub is_missing_file: bool,
    pub message: String,
    pub payload: Vec<u8>,
}

/// Parsed `.torrent` metadata (extracted without starting a session).
#[derive(Clone, Debug)]
pub struct ParsedTorrentInfo {
    pub name: String,
    pub infohash_v1: Option<String>,
    pub infohash_v2: Option<String>,
    pub total_size: u64,
    pub piece_length: i32,
    pub num_pieces: i32,
    pub is_private: bool,
    pub comment: String,
    pub created_by: String,
    pub trackers: Vec<String>,
    pub files: Vec<RawTorrentFile>,
}

/// Parsed `magnet:` URI metadata (extracted without starting a session).
#[derive(Clone, Debug)]
pub struct ParsedMagnetInfo {
    pub display_name: String,
    pub infohash_v1: Option<String>,
    pub infohash_v2: Option<String>,
    pub trackers: Vec<String>,
}

/// One tracker entry for the inspector Trackers tab.
#[derive(Clone, Debug)]
pub struct TrackerInfo {
    pub url: String,
    pub tier: i32,
    pub working: bool,
    pub updating: bool,
    pub seeds: i32,
    pub peers: i32,
    pub fails: i32,
    pub next_announce_secs: i64,
    pub message: String,
}

/// One connected peer entry for the inspector Peers tab.
#[derive(Clone, Debug)]
pub struct PeerInfo {
    pub endpoint: String,
    pub client: String,
    pub flags: u32,
    pub progress: f32,
    pub down_speed: i32,
    pub up_speed: i32,
}

/// Wrapper around one `libtorrent::session` instance.
pub struct TorrentSession {
    inner: UniquePtr<bridge::SessionBridge>,
}

impl TorrentSession {
    pub fn new(cfg: &SessionConfig) -> Result<Self, TorrentError> {
        Ok(Self {
            inner: bridge::create_session(&cfg.to_ffi())?,
        })
    }

    pub fn apply_settings(&mut self, cfg: &SessionConfig, disable_pex: bool) {
        self.inner
            .pin_mut()
            .apply_settings(&cfg.to_ffi(), disable_pex);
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
            file_priorities: opts
                .file_priorities
                .iter()
                .map(|(index, priority)| bridge::FilePriorityFfi {
                    index: *index,
                    priority: *priority,
                })
                .collect(),
            extra_trackers: opts.extra_trackers.clone(),
        };
        Ok(self.inner.pin_mut().add_torrent(&ffi_opts)?)
    }

    pub fn connect_peer(&self, id: i64, ip: &str, port: u16) -> Result<(), TorrentError> {
        Ok(self.inner.connect_peer(id, ip, port)?)
    }

    pub fn status(&self, id: i64) -> Result<TorrentStatus, TorrentError> {
        Ok(map_status_ffi(self.inner.status(id)?))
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

    pub fn set_file_priorities(
        &self,
        id: i64,
        priorities: &[(i32, u8)],
    ) -> Result<(), TorrentError> {
        let ffi: Vec<bridge::FilePriorityFfi> = priorities
            .iter()
            .map(|(index, priority)| bridge::FilePriorityFfi {
                index: *index,
                priority: *priority,
            })
            .collect();
        Ok(self.inner.set_file_priorities(id, &ffi)?)
    }

    pub fn file_progress(&self, id: i64) -> Result<Vec<i64>, TorrentError> {
        Ok(self.inner.file_progress(id)?)
    }

    pub fn file_priorities(&self, id: i64) -> Result<Vec<u8>, TorrentError> {
        Ok(self.inner.file_priorities(id)?)
    }

    pub fn piece_states(&self, id: i64) -> Result<Vec<u8>, TorrentError> {
        Ok(self.inner.piece_states(id)?)
    }

    pub fn trackers(&self, id: i64) -> Result<Vec<TrackerInfo>, TorrentError> {
        Ok(self
            .inner
            .trackers(id)?
            .into_iter()
            .map(|t| TrackerInfo {
                url: t.url,
                tier: t.tier,
                working: t.working,
                updating: t.updating,
                seeds: t.seeds,
                peers: t.peers,
                fails: t.fails,
                next_announce_secs: t.next_announce_secs,
                message: t.message,
            })
            .collect())
    }

    pub fn add_tracker(&self, id: i64, url: &str, tier: i32) -> Result<(), TorrentError> {
        Ok(self.inner.add_tracker(id, url, tier)?)
    }

    pub fn remove_tracker(&self, id: i64, url: &str) -> Result<(), TorrentError> {
        Ok(self.inner.remove_tracker(id, url)?)
    }

    pub fn peers(&self, id: i64) -> Result<Vec<PeerInfo>, TorrentError> {
        Ok(self
            .inner
            .peers(id)?
            .into_iter()
            .map(|p| PeerInfo {
                endpoint: p.endpoint,
                client: p.client,
                flags: p.flags,
                progress: p.progress,
                down_speed: p.down_speed,
                up_speed: p.up_speed,
            })
            .collect())
    }

    pub fn make_magnet_uri(&self, id: i64) -> Result<String, TorrentError> {
        Ok(self.inner.make_magnet_uri(id)?)
    }

    pub fn set_torrent_rate_limits(
        &self,
        id: i64,
        download_bps: i32,
        upload_bps: i32,
    ) -> Result<(), TorrentError> {
        Ok(self
            .inner
            .set_torrent_rate_limits(id, download_bps, upload_bps)?)
    }

    pub fn torrent_rate_limits(&self, id: i64) -> Result<(u64, u64), TorrentError> {
        let lim = self.inner.torrent_rate_limits(id)?;
        Ok((lim.download_bps.max(0) as u64, lim.upload_bps.max(0) as u64))
    }

    pub fn post_torrent_updates(&self) {
        self.inner.post_torrent_updates();
    }

    pub fn pop_alerts_with_updates(&mut self) -> (Vec<TorrentAlert>, Vec<TorrentStatus>, bool) {
        let batch = self.inner.pin_mut().pop_alerts_batch();
        let alerts = batch
            .alerts
            .into_iter()
            .map(|a| TorrentAlert {
                kind: a.kind,
                torrent_id: a.torrent_id,
                error_code: a.error_code,
                is_not_modified: a.is_not_modified,
                is_missing_file: a.is_missing_file,
                message: a.message,
                payload: a.payload,
            })
            .collect();
        let statuses = batch
            .status_updates
            .into_iter()
            .map(map_status_ffi)
            .collect();
        (alerts, statuses, batch.has_state_update)
    }

    pub fn pop_alerts(&mut self) -> Vec<TorrentAlert> {
        self.pop_alerts_with_updates().0
    }
}

fn map_status_ffi(st: bridge::TorrentStatusFfi) -> TorrentStatus {
    TorrentStatus {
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
        total_pieces: st.total_pieces,
        piece_length: st.piece_length,
        all_time_upload: st.all_time_upload,
        all_time_download: st.all_time_download,
        download_payload_rate: st.download_payload_rate,
        upload_payload_rate: st.upload_payload_rate,
        active_duration_secs: st.active_duration_secs,
        finished_duration_secs: st.finished_duration_secs,
        seeding_duration_secs: st.seeding_duration_secs,
        num_seeds: st.num_seeds,
        num_peers: st.num_peers,
        list_seeds: st.list_seeds,
        list_peers: st.list_peers,
        queue_position: st.queue_position,
        is_paused: st.is_paused,
        is_auto_managed: st.is_auto_managed,
        is_seeding: st.is_seeding,
        is_finished: st.is_finished,
        in_upload_mode: st.in_upload_mode,
        has_metadata: st.has_metadata,
        is_private: st.is_private,
        is_v2_or_hybrid: st.is_v2_or_hybrid,
        pex_disabled: st.pex_disabled,
        dht_disabled: st.dht_disabled,
        lsd_disabled: st.lsd_disabled,
        has_download_progress_to_save: st.has_download_progress_to_save,
        error: st.error,
    }
}

/// Parses `.torrent` bytes off the UI thread without starting a session.
pub fn parse_torrent_bytes(bytes: &[u8]) -> Result<ParsedTorrentInfo, TorrentError> {
    let raw = bridge::parse_torrent_bytes(bytes)?;
    Ok(ParsedTorrentInfo {
        name: raw.name,
        infohash_v1: (!raw.infohash_v1.is_empty()).then_some(raw.infohash_v1),
        infohash_v2: (!raw.infohash_v2.is_empty()).then_some(raw.infohash_v2),
        total_size: raw.total_size,
        piece_length: raw.piece_length,
        num_pieces: raw.num_pieces,
        is_private: raw.is_private,
        comment: raw.comment,
        created_by: raw.created_by,
        trackers: raw.trackers,
        files: raw
            .files
            .into_iter()
            .map(|f| RawTorrentFile {
                index: f.index,
                raw_path: f.raw_path,
                size: f.size,
            })
            .collect(),
    })
}

/// Parses a `magnet:` URI without starting a session.
pub fn parse_magnet_uri(uri: &str) -> Result<ParsedMagnetInfo, TorrentError> {
    let raw = bridge::parse_magnet_uri(uri)?;
    Ok(ParsedMagnetInfo {
        display_name: raw.display_name,
        infohash_v1: (!raw.infohash_v1.is_empty()).then_some(raw.infohash_v1),
        infohash_v2: (!raw.infohash_v2.is_empty()).then_some(raw.infohash_v2),
        trackers: raw.trackers,
    })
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
